//! The exact-bytes CBMC result store (ADR 0188).
//!
//! An entry maps one `cbmc` call to the exact standard output and standard
//! error bytes and the exit status of a completed, integrity-clean run of it.
//! The key binds the exact bytes of the GOTO file `cbmc` is started on, its
//! complete argv (which carries that file's path), the pinned tool identity,
//! the SAT solver's identity and the store's namespace and version. Nothing in
//! the key is normalized: two calls share an entry only when CBMC would read
//! the same bytes with the same arguments from the same binaries.
//!
//! Each entry is one file, `<root>/v4/<k0k1>/<key>`: the header digest and
//! JSON header each occupy one line, then bounded, losslessly packed streams. Writes are
//! atomic (a private temporary file, then a rename), so concurrent runs see a
//! whole record from one original run. A
//! read checks the key, lengths and all three digests; any problem is a miss
//! and the entry is removed. A hit updates the entry's modification time, and
//! the store is kept under its size bound by removing the least recently used
//! entries. Only the stand-in reads or writes entries, and only for `cbmc`.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read, Seek as _, Write};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{Memory, Record};

/// Store layout and key version.
pub const VERSION: u32 = 4;
/// Entry header kind.
const ENTRY_KIND: &str = "sail-kani-cbmc-entry";
/// Maximum expanded output of one entry, stdout and stderr together.
pub const MAX_ENTRY_BYTES: u64 = 2 << 30;
const BLOCK_SIZE: usize = 256 << 10;
const MAX_HEADER_BYTES: u64 = 64 * 1024;
const HEADER_DIGEST_BYTES: usize = 65;
const USAGE: &str = "usage";
const LOCK: &str = "lock";
/// Eviction removes entries until the store is this share of its bound.
const EVICT_TO_PERCENT: u64 = 75;

/// What the executor fixes for the store in one run.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// The store's private root directory.
    pub root: String,
    /// The key namespace: `default` for default-mode runs.
    pub namespace: String,
    /// The pinned tool identity of the run's stage.
    pub tools: String,
    /// The store's size bound in bytes.
    pub max_bytes: u64,
    /// Kani's own `--harness-timeout`, when the run passes one: a stored
    /// run is replayed only when it took at most half of it.
    pub harness_timeout_ms: Option<u64>,
}

/// The header line of one entry.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Header {
    /// Entry kind.
    pub kind: String,
    /// Store version.
    pub version: u32,
    /// The entry's key.
    pub key: String,
    /// `cbmc`'s exit status: 0 or 10.
    pub exit_code: i32,
    /// Standard output length.
    pub stdout_bytes: u64,
    /// SHA-256 of standard output.
    pub stdout_sha256: String,
    /// Standard error length.
    pub stderr_bytes: u64,
    /// SHA-256 of standard error.
    pub stderr_sha256: String,
    /// When the original run ended, Unix milliseconds.
    pub created_unix_ms: u64,
    /// The original run's CBMC wall time, milliseconds.
    pub cbmc_ms: u64,
    /// The original run's peak memory.
    pub peak_bytes: u64,
    /// How the original run's memory was supervised.
    pub memory: Memory,
}

/// One stored run.
#[derive(Debug)]
pub struct Entry {
    /// What the run was and how it ended.
    pub header: Header,
    /// Its exact standard output.
    pub stdout: File,
    /// Its exact standard error.
    pub stderr: File,
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Options that make CBMC use an SMT solver instead of a SAT solver. The
/// store keeps SAT runs only.
const NON_SAT: &[&str] = &[
    "--smt1",
    "--smt2",
    "--z3",
    "--cvc3",
    "--cvc4",
    "--cvc5",
    "--bitwuzla",
    "--boolector",
    "--mathsat",
    "--yices",
    "--external-smt2-solver",
    "--incremental-smt2-solver",
    "--cprover-smt2",
    "--dimacs",
    "--refine",
    "--refine-arrays",
    "--refine-arithmetic",
    "--refine-strings",
];

/// Whether an option spelling can select a CBMC backend.
pub(crate) fn solver_option(option: &str) -> bool {
    let name = option.split_once('=').map_or(option, |(name, _)| name);
    let Some(name) = name.strip_prefix('-') else {
        return false;
    };
    let name = name.trim_start_matches('-');
    matches!(name, "sat-solver" | "external-sat-solver")
        || NON_SAT
            .iter()
            .any(|flag| flag.strip_prefix("--") == Some(name))
}

/// The SAT solver a `cbmc` call uses: a built-in one by name, CBMC's default
/// built-in solver, or an external binary by name and the SHA-256 of the file
/// `PATH` resolves it to.
///
/// # Errors
/// When the call uses an SMT backend, names more than one solver, or names an
/// external solver that cannot be found and hashed.
pub fn solver(args: &[OsString], path: Option<&OsStr>) -> Result<String, String> {
    let mut found = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let text = arg.to_str().unwrap_or_default();
        match text {
            "--sat-solver" => match args.next().and_then(|name| name.to_str()) {
                Some(name) => found.push(format!("builtin:{name}")),
                None => return Err("--sat-solver has no name".into()),
            },
            "--external-sat-solver" => match args.next() {
                Some(name) => {
                    let binary = resolve(name, path)?;
                    let digest = file_sha256(&binary)
                        .ok_or_else(|| format!("cannot hash {}", binary.display()))?;
                    found.push(format!(
                        "external-unique:{}:{digest}",
                        name.to_string_lossy()
                    ));
                }
                None => return Err("--external-sat-solver has no name".into()),
            },
            option if solver_option(option) => {
                return Err(format!(
                    "CBMC backend option {option} is outside the SAT store profile"
                ));
            }
            _ => {}
        }
    }
    match found.as_slice() {
        [] => Ok("builtin:default".into()),
        [one] => Ok(one.clone()),
        _ => Err("more than one SAT solver named".into()),
    }
}

/// Identify the only permitted `execvp` candidate. Reuse declines an
/// ambiguous search rather than guessing where CBMC will fall through.
pub(crate) fn resolve(name: &OsStr, path: Option<&OsStr>) -> Result<PathBuf, String> {
    let unavailable = || {
        format!(
            "external SAT solver {} has no unique executable route",
            name.display()
        )
    };
    let candidate = if name.as_encoded_bytes().contains(&b'/') {
        PathBuf::from(name)
    } else {
        let mut candidate = None;
        for directory in std::env::split_paths(path.ok_or_else(unavailable)?) {
            let path = directory.join(name);
            match std::fs::symlink_metadata(&path) {
                Ok(_) if candidate.is_none() => candidate = Some(path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(unavailable()),
            }
        }
        candidate.ok_or_else(unavailable)?
    };
    if !std::fs::metadata(&candidate).is_ok_and(|metadata| metadata.is_file())
        || rustix::fs::access(&candidate, rustix::fs::Access::EXEC_OK).is_err()
    {
        return Err(unavailable());
    }
    Ok(candidate)
}

fn file_sha256(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 16];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => digest.update(&buffer[..count]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    Some(format!("{:x}", digest.finalize()))
}

/// The key of one `cbmc` call.
#[must_use]
pub fn key(settings: &Settings, args: &[OsString], goto_sha256: &str, solver: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(format!("sail-kani-cbmc-store\nversion {VERSION}\n"));
    for (name, value) in [
        ("namespace", settings.namespace.as_str()),
        ("tools", settings.tools.as_str()),
        ("solver", solver),
        ("goto", goto_sha256),
    ] {
        digest.update(format!("{name} {}\n", value.len()));
        digest.update(value);
        digest.update(b"\n");
    }
    digest.update(format!("argv {}\n", args.len()));
    for arg in args {
        let bytes = arg.as_encoded_bytes();
        digest.update(format!("{}\n", bytes.len()));
        digest.update(bytes);
        digest.update([0]);
    }
    format!("{:x}", digest.finalize())
}

/// The store at one root.
pub struct Store {
    directory: PathBuf,
    max_bytes: u64,
}

fn private(path: &Path) -> Result<(), String> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !metadata.is_dir()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(format!(
            "{} must be a private directory owned by this user",
            path.display()
        ));
    }
    Ok(())
}

fn create_private(path: &Path) -> Result<(), String> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => private(path),
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

fn valid_key(key: &str) -> bool {
    key.len() == 64
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl Store {
    /// Open (creating when needed) the store under `root`, which must be a
    /// private directory owned by this user.
    ///
    /// # Errors
    /// When the root is not private or a directory cannot be made.
    pub fn open(settings: &Settings) -> Result<Self, String> {
        let root = Path::new(&settings.root);
        create_private(root)?;
        let directory = root.join(format!("v{VERSION}"));
        create_private(&directory)?;
        create_private(&directory.join("tmp"))?;
        Ok(Self {
            directory,
            max_bytes: settings.max_bytes,
        })
    }

    fn path(&self, key: &str) -> PathBuf {
        self.directory.join(&key[..2]).join(key)
    }

    /// The entry for `key`, when one is stored whole and unchanged. A damaged
    /// entry is removed and is a miss.
    #[must_use]
    pub fn get(
        &self,
        key: &str,
        deadline: Instant,
        accepts: impl FnOnce(&Header) -> bool,
    ) -> Option<Entry> {
        if !valid_key(key) {
            return None;
        }
        let shard = self.directory.join(&key[..2]);
        private(&shard).ok()?;
        let path = shard.join(key);
        let file = rustix::fs::open(
            &path,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .ok()?;
        let file = File::from(file);
        match self.read_entry(&file, key, deadline, accepts) {
            Ok(Some(entry)) => {
                let _ = file.set_modified(std::time::SystemTime::now());
                Some(entry)
            }
            Ok(None) => None,
            Err(_) => {
                if Instant::now() < deadline {
                    let _ = std::fs::remove_file(&path);
                }
                None
            }
        }
    }

    /// Store `entry` under its key, replacing any entry of that key, then
    /// keep the store within its bound.
    ///
    /// # Errors
    /// When the entry is too large or cannot be written.
    pub fn put(
        &self,
        header: &Header,
        mut stdout: impl Read,
        mut stderr: impl Read,
        deadline: Instant,
    ) -> Result<(), String> {
        let key = &header.key;
        if !valid_key(key) {
            return Err("invalid key".into());
        }
        check_sizes(header)?;
        let [stdout_stream, stderr_stream] = header.streams();
        let mut header = serde_json::to_vec(header).map_err(|e| e.to_string())?;
        header.push(b'\n');
        let digest = sha256(&header);
        let shard = self.directory.join(&key[..2]);
        create_private(&shard)?;
        let temporary = self.directory.join("tmp").join(format!(
            "{key}.{}.{}",
            std::process::id(),
            super::unix_ms()
        ));
        let written = (|| -> Result<(), String> {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits().cast_signed())
                .open(&temporary)
                .map_err(|error| error.to_string())?;
            file.write_all(digest.as_bytes())
                .and_then(|()| file.write_all(b"\n"))
                .and_then(|()| file.write_all(&header))
                .map_err(|error| error.to_string())?;
            let prefix = HEADER_DIGEST_BYTES as u64 + header.len() as u64;
            let mut remaining = (self.max_bytes / 4)
                .checked_sub(prefix)
                .ok_or("the packed header exceeds the store's entry bound")?;
            let mut codec = Blocks::new(deadline)?;
            codec.encode(&mut stdout, &mut file, stdout_stream, &mut remaining)?;
            codec.encode(&mut stderr, &mut file, stderr_stream, &mut remaining)?;
            let bytes = file.metadata().map_err(|error| error.to_string())?.len();
            self.publish(&temporary, &self.path(key), bytes)
        })();
        if let Err(error) = written {
            let _ = std::fs::remove_file(&temporary);
            return Err(format!("store entry: {error}"));
        }
        Ok(())
    }

    /// Serialize publication and accounting without waiting behind any other
    /// writer. A busy or damaged cache never delays a completed solver.
    fn publish(&self, temporary: &Path, path: &Path, bytes: u64) -> Result<(), String> {
        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(flags.bits().cast_signed())
            .open(self.directory.join(LOCK))
            .map_err(|error| error.to_string())?;
        if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
            return Err("invalid store accounting lock".into());
        }
        lock.try_lock().map_err(|error| error.to_string())?;
        let usage_path = self.directory.join(USAGE);
        let recorded = File::options()
            .read(true)
            .custom_flags(flags.bits().cast_signed())
            .open(&usage_path)
            .ok()
            .filter(|file| file.metadata().is_ok_and(|metadata| metadata.is_file()))
            .and_then(|file| {
                let mut text = String::new();
                file.take(32).read_to_string(&mut text).ok()?;
                text.trim().parse::<u64>().ok()
            });
        let usage = recorded.unwrap_or_else(|| {
            self.scan()
                .iter()
                .map(|(_, size, _)| *size)
                .fold(0, u64::saturating_add)
        });
        let usage = if usage.saturating_add(bytes) > self.max_bytes {
            self.evict()
        } else {
            usage
        };
        // Record the full new entry before publication. An old entry stays
        // charged even if the rename will replace it, so either a failed
        // rename or an interrupted writer can only overcount.
        let reserved = usage
            .checked_add(bytes)
            .filter(|reserved| *reserved <= self.max_bytes)
            .ok_or("the store has no available space for this entry")?;
        super::replace(&usage_path, reserved.to_string().as_bytes())
            .map_err(|error| format!("store accounting: {error}"))?;
        std::fs::rename(temporary, path).map_err(|error| error.to_string())
    }

    /// Every entry with its size and modification time.
    fn scan(&self) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        let mut found = Vec::new();
        let Ok(shards) = std::fs::read_dir(&self.directory) else {
            return found;
        };
        for shard in shards.flatten() {
            let name = shard.file_name();
            if name.len() != 2 || private(&shard.path()).is_err() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(shard.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                if entry.file_type().is_ok_and(|kind| kind.is_file())
                    && let Ok(metadata) = entry.metadata()
                {
                    found.push((
                        entry.path(),
                        metadata.len(),
                        metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
                    ));
                }
            }
        }
        // Temporary files left by a run that died are not entries.
        if let Ok(stale) = std::fs::read_dir(self.directory.join("tmp")) {
            let hour = std::time::Duration::from_secs(3600);
            for file in stale.flatten() {
                if file
                    .metadata()
                    .and_then(|metadata| metadata.modified())
                    .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age > hour))
                {
                    let _ = std::fs::remove_file(file.path());
                }
            }
        }
        found
    }

    /// Remove the least recently used entries until the store is at most
    /// three quarters of its bound. Returns the usage left.
    fn evict(&self) -> u64 {
        let mut entries = self.scan();
        entries.sort_by_key(|(_, _, modified)| *modified);
        let mut usage = entries
            .iter()
            .map(|(_, size, _)| *size)
            .fold(0, u64::saturating_add);
        let goal = self.max_bytes / 100 * EVICT_TO_PERCENT;
        for (path, size, _) in entries {
            if usage <= goal {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                usage = usage.saturating_sub(size);
            }
        }
        usage
    }

    fn read_entry(
        &self,
        file: &File,
        key: &str,
        deadline: Instant,
        accepts: impl FnOnce(&Header) -> bool,
    ) -> Result<Option<Entry>, String> {
        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file()
            || metadata.mode() & 0o077 != 0
            || metadata.uid() != rustix::process::geteuid().as_raw()
        {
            return Err("entry is not a private regular file".into());
        }
        let length = metadata.len();
        if length > MAX_ENTRY_BYTES + MAX_HEADER_BYTES + HEADER_DIGEST_BYTES as u64 {
            return Err("entry exceeds its bound".into());
        }
        let mut reader = BufReader::new(file);
        let mut digest = [0; HEADER_DIGEST_BYTES];
        reader.read_exact(&mut digest).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(usize::try_from(MAX_HEADER_BYTES).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let Some(b'\n') = (&mut reader)
            .take(MAX_HEADER_BYTES)
            .read_until(b'\n', &mut bytes)
            .map_err(|e| e.to_string())
            .map(|_| bytes.last().copied())?
        else {
            return Err("entry has no header line".into());
        };
        let digest_end = HEADER_DIGEST_BYTES - 1;
        if digest[digest_end] != b'\n' || &digest[..digest_end] != sha256(&bytes).as_bytes() {
            return Err("entry header digest does not match".into());
        }
        let header: Header = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if header.kind != ENTRY_KIND
            || header.version != VERSION
            || header.key != key
            || header.memory != Memory::Cgroup
            || !matches!(header.exit_code, 0 | 10)
        {
            return Err("entry header does not match".into());
        }
        check_sizes(&header)?;
        if !accepts(&header) {
            return Ok(None);
        }
        let mut codec = Blocks::new(deadline)?;
        let [stdout, stderr] = header.streams();
        let stdout = self.decode_stream(&mut reader, &mut codec, key, stdout)?;
        let stderr = self.decode_stream(&mut reader, &mut codec, key, stderr)?;
        if !reader.fill_buf().map_err(|e| e.to_string())?.is_empty() {
            return Err("entry has trailing bytes".into());
        }
        Ok(Some(Entry {
            header,
            stdout,
            stderr,
        }))
    }

    fn decode_stream(
        &self,
        reader: &mut impl Read,
        codec: &mut Blocks,
        key: &str,
        stream: Stream<'_>,
    ) -> Result<File, String> {
        let path = self.directory.join("tmp").join(format!(
            "{key}-{}.{}.{}",
            stream.name,
            std::process::id(),
            super::unix_ms()
        ));
        let mut spool = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| e.to_string())?;
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        codec.decode(reader, &mut spool, stream)?;
        spool.rewind().map_err(|e| e.to_string())?;
        Ok(spool)
    }
}

fn check_sizes(header: &Header) -> Result<(), String> {
    if header.stdout_bytes.saturating_add(header.stderr_bytes) > MAX_ENTRY_BYTES {
        return Err("the run's output exceeds the store's entry bound".into());
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct Stream<'a> {
    name: &'static str,
    bytes: u64,
    sha: &'a str,
}

/// Two reusable bounded buffers. Each block is encoded as a little-endian
/// packed size followed by bytes. Equal packed and expanded size denotes a
/// literal block. The checked header determines exactly how much to expand.
struct Blocks {
    raw: Vec<u8>,
    packed: Vec<u8>,
    deadline: Instant,
}

impl Blocks {
    fn new(deadline: Instant) -> Result<Self, String> {
        fn buffer(size: usize) -> Result<Vec<u8>, String> {
            let mut bytes = Vec::new();
            bytes
                .try_reserve_exact(size)
                .map_err(|error| error.to_string())?;
            bytes.resize(size, 0);
            Ok(bytes)
        }
        Ok(Self {
            raw: buffer(BLOCK_SIZE)?,
            packed: buffer(lz4_flex::block::get_maximum_output_size(BLOCK_SIZE))?,
            deadline,
        })
    }

    fn encode(
        &mut self,
        source: &mut impl Read,
        sink: &mut impl Write,
        stream: Stream<'_>,
        remaining: &mut u64,
    ) -> Result<(), String> {
        let mut digest = Sha256::new();
        let mut total = stream.bytes;
        while total > 0 {
            if Instant::now() >= self.deadline {
                return Err("result-store deadline reached".into());
            }
            let count = usize::try_from(total.min(BLOCK_SIZE as u64)).map_err(|e| e.to_string())?;
            let data = &mut self.raw[..count];
            source.read_exact(data).map_err(|e| e.to_string())?;
            digest.update(&*data);
            let packed = lz4_flex::block::compress_into(&*data, &mut self.packed)
                .map_err(|e| e.to_string())?;
            let block = if packed < count {
                &self.packed[..packed]
            } else {
                &*data
            };
            let length = u32::try_from(block.len()).map_err(|e| e.to_string())?;
            *remaining = remaining
                .checked_sub(u64::from(length) + 4)
                .ok_or("the packed output exceeds the store's entry bound")?;
            sink.write_all(&length.to_le_bytes())
                .and_then(|()| sink.write_all(block))
                .map_err(|e| e.to_string())?;
            total -= count as u64;
        }
        if source.read(&mut [0]).map_err(|e| e.to_string())? != 0
            || format!("{:x}", digest.finalize()) != stream.sha
        {
            return Err("capture size or digest changed".into());
        }
        Ok(())
    }

    fn decode(
        &mut self,
        source: &mut impl Read,
        sink: &mut impl Write,
        stream: Stream<'_>,
    ) -> Result<(), String> {
        let mut digest = Sha256::new();
        let mut total = stream.bytes;
        while total > 0 {
            if Instant::now() >= self.deadline {
                return Err("result-store deadline reached".into());
            }
            let count = usize::try_from(total.min(BLOCK_SIZE as u64)).map_err(|e| e.to_string())?;
            let mut size = [0; 4];
            source.read_exact(&mut size).map_err(|e| e.to_string())?;
            let size = usize::try_from(u32::from_le_bytes(size)).map_err(|e| e.to_string())?;
            if size == 0 || size > count {
                return Err("encoded block length is invalid".into());
            }
            let data = &mut self.raw[..count];
            if size == count {
                source.read_exact(data).map_err(|e| e.to_string())?;
            } else {
                let packed = &mut self.packed[..size];
                source.read_exact(packed).map_err(|e| e.to_string())?;
                let expanded =
                    lz4_flex::block::decompress_into(packed, data).map_err(|e| e.to_string())?;
                if expanded != count {
                    return Err("decoded block length does not match".into());
                }
            }
            digest.update(&*data);
            sink.write_all(data).map_err(|e| e.to_string())?;
            total -= count as u64;
        }
        if format!("{:x}", digest.finalize()) != stream.sha {
            return Err("entry digest does not match its header".into());
        }
        Ok(())
    }
}

impl Header {
    fn streams(&self) -> [Stream<'_>; 2] {
        [
            Stream {
                name: "stdout",
                bytes: self.stdout_bytes,
                sha: &self.stdout_sha256,
            },
            Stream {
                name: "stderr",
                bytes: self.stderr_bytes,
                sha: &self.stderr_sha256,
            },
        ]
    }

    pub(super) fn completed(key: String, record: &Record, stderr: &[u8]) -> Option<Self> {
        let output = record.output.as_ref()?;
        Some(Self {
            kind: ENTRY_KIND.into(),
            version: VERSION,
            key,
            exit_code: record.exit_code?,
            stdout_bytes: output.bytes,
            stdout_sha256: output.sha256.clone(),
            stderr_bytes: stderr.len() as u64,
            stderr_sha256: sha256(stderr),
            created_unix_ms: super::unix_ms(),
            cbmc_ms: record
                .ended_unix_ms?
                .saturating_sub(record.started_unix_ms)
                .saturating_sub(record.admission_wait_ms),
            peak_bytes: record.memory_peak_bytes?,
            memory: record.memory?,
        })
    }
}

/// Parse Kani's `--harness-timeout` value (a whole number of seconds,
/// minutes or hours; seconds when it has no unit) into milliseconds.
#[must_use]
pub fn harness_timeout_ms(value: &str) -> Option<u64> {
    let (number, unit) = match value.as_bytes().last() {
        Some(b's') => (&value[..value.len() - 1], 1_000),
        Some(b'm') => (&value[..value.len() - 1], 60_000),
        Some(b'h') => (&value[..value.len() - 1], 3_600_000),
        _ => (value, 1_000),
    };
    number.parse::<u64>().ok()?.checked_mul(unit)
}

/// Whether a stored run may stand for a run under this run's limits: it
/// fits the per-process memory limit, finishes well before Sail's deadline,
/// and took at most half of Kani's harness timeout when there is one.
/// Otherwise the real tool runs and the limits decide.
///
/// # Errors
/// Why the stored run does not fit.
pub fn fits(
    header: &Header,
    memory_max: u64,
    remaining_ms: u64,
    harness_timeout_ms: Option<u64>,
) -> Result<(), String> {
    if header.peak_bytes > memory_max {
        return Err(format!(
            "the stored run peaked at {} bytes, over this run's limit {memory_max}",
            header.peak_bytes
        ));
    }
    if header.cbmc_ms.saturating_mul(2) >= remaining_ms {
        return Err(format!(
            "the stored run took {} ms, too close to Sail's deadline",
            header.cbmc_ms
        ));
    }
    if let Some(timeout) = harness_timeout_ms
        && header.cbmc_ms.saturating_mul(2) > timeout
    {
        return Err(format!(
            "the stored run took {} ms, over half of Kani's harness timeout",
            header.cbmc_ms
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
