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
//! Each entry is one file, `<root>/v2/<k0k1>/<key>`: the header digest and
//! JSON header each occupy one line, then stdout and stderr. Writes are
//! atomic (a private temporary file, then a rename), so concurrent runs see a
//! whole record from one original run. A
//! read checks the key, lengths and all three digests; any problem is a miss
//! and the entry is removed. A hit updates the entry's modification time, and
//! the store is kept under its size bound by removing the least recently used
//! entries. Only the stand-in reads or writes entries, and only for `cbmc`.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::Memory;

/// Store layout and key version.
pub const VERSION: u32 = 2;
/// Entry header kind.
const ENTRY_KIND: &str = "sail-kani-cbmc-entry";
/// The largest entry the store keeps: standard output and error together.
pub const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// What the run was and how it ended.
    pub header: Header,
    /// Its exact standard output.
    pub stdout: Vec<u8>,
    /// Its exact standard error.
    pub stderr: Vec<u8>,
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Options that make CBMC use an SMT solver instead of a SAT solver. The
/// store keeps SAT runs only.
const SMT: [&str; 12] = [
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
];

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
        if SMT.contains(&text) {
            return Err(format!("CBMC runs an SMT backend ({text})"));
        }
        match text {
            "--sat-solver" => match args.next().and_then(|name| name.to_str()) {
                Some(name) => found.push(format!("builtin:{name}")),
                None => return Err("--sat-solver has no name".into()),
            },
            "--external-sat-solver" => match args.next() {
                Some(name) => {
                    let binary = resolve(name, path).ok_or_else(|| {
                        format!("external SAT solver {} not found", name.display())
                    })?;
                    let digest = file_sha256(&binary)
                        .ok_or_else(|| format!("cannot hash {}", binary.display()))?;
                    found.push(format!("external:{}:{digest}", name.to_string_lossy()));
                }
                None => return Err("--external-sat-solver has no name".into()),
            },
            _ => {}
        }
    }
    match found.as_slice() {
        [] => Ok("builtin:default".into()),
        [one] => Ok(one.clone()),
        _ => Err("more than one SAT solver named".into()),
    }
}

/// Find `name` as `cbmc` would: as given when it contains a `/`, otherwise
/// the first regular file of that name on `PATH`.
fn resolve(name: &OsStr, path: Option<&OsStr>) -> Option<PathBuf> {
    if name.as_encoded_bytes().contains(&b'/') {
        return Some(PathBuf::from(name));
    }
    std::env::split_paths(path?)
        .map(|directory| directory.join(name))
        .find(|candidate| std::fs::metadata(candidate).is_ok_and(|metadata| metadata.is_file()))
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
    pub fn get(&self, key: &str) -> Option<Entry> {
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
        if let Ok(entry) = read_entry(&file, key) {
            // Least recently used is by modification time; best effort.
            let _ = file.set_modified(std::time::SystemTime::now());
            Some(entry)
        } else {
            let _ = std::fs::remove_file(&path);
            None
        }
    }

    /// Store `entry` under its key, replacing any entry of that key, then
    /// keep the store within its bound.
    ///
    /// # Errors
    /// When the entry is too large or cannot be written.
    pub fn put(&self, entry: &Entry) -> Result<(), String> {
        let key = &entry.header.key;
        if !valid_key(key) {
            return Err("invalid key".into());
        }
        let body = entry.stdout.len() as u64 + entry.stderr.len() as u64;
        if body > MAX_ENTRY_BYTES || body > self.max_bytes / 4 {
            return Err("the run's output exceeds the store's entry bound".into());
        }
        let mut header = serde_json::to_vec(&entry.header).map_err(|e| e.to_string())?;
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
                .and_then(|()| file.write_all(&entry.stdout))
                .and_then(|()| file.write_all(&entry.stderr))
                .map_err(|error| error.to_string())?;
            let bytes = HEADER_DIGEST_BYTES as u64 + header.len() as u64 + body;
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
        let previous = std::fs::symlink_metadata(path)
            .ok()
            .filter(std::fs::Metadata::is_file)
            .map_or(0, |metadata| metadata.len());
        std::fs::rename(temporary, path).map_err(|error| error.to_string())?;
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
        let usage = match recorded {
            Some(usage) => usage.saturating_sub(previous).saturating_add(bytes),
            None => self.scan().iter().map(|(_, size, _)| size).sum(),
        };
        let usage = if usage > self.max_bytes {
            self.evict()
        } else {
            usage
        };
        let _ = super::replace(&usage_path, usage.to_string().as_bytes());
        Ok(())
    }

    /// Every entry with its size and modification time.
    fn scan(&self) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        let mut found = Vec::new();
        let Ok(shards) = std::fs::read_dir(&self.directory) else {
            return found;
        };
        for shard in shards.flatten() {
            let name = shard.file_name();
            if name.len() != 2 || !shard.path().is_dir() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(shard.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                if let Ok(metadata) = entry.metadata()
                    && metadata.is_file()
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
        let mut usage: u64 = entries.iter().map(|(_, size, _)| size).sum();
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
}

fn read_entry(file: &File, key: &str) -> Result<Entry, String> {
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
    let body = header
        .stdout_bytes
        .checked_add(header.stderr_bytes)
        .ok_or("entry length overflow")?;
    if body > MAX_ENTRY_BYTES || body + bytes.len() as u64 + HEADER_DIGEST_BYTES as u64 != length {
        return Err("entry length does not match its header".into());
    }
    let mut read_stream = |size: u64| -> Result<Vec<u8>, String> {
        let size = usize::try_from(size).map_err(|e| e.to_string())?;
        let mut stream = Vec::new();
        stream.try_reserve_exact(size).map_err(|e| e.to_string())?;
        stream.resize(size, 0);
        reader.read_exact(&mut stream).map_err(|e| e.to_string())?;
        Ok(stream)
    };
    let stdout = read_stream(header.stdout_bytes)?;
    let stderr = read_stream(header.stderr_bytes)?;
    if !reader.fill_buf().map_err(|e| e.to_string())?.is_empty()
        || sha256(&stdout) != header.stdout_sha256
        || sha256(&stderr) != header.stderr_sha256
    {
        return Err("entry digest does not match its header".into());
    }
    Ok(Entry {
        header,
        stdout,
        stderr,
    })
}

/// A new entry for a completed run.
#[must_use]
pub fn entry(
    key: String,
    exit_code: i32,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    cbmc_ms: u64,
    peak_bytes: u64,
    memory: Memory,
) -> Entry {
    Entry {
        header: Header {
            kind: ENTRY_KIND.into(),
            version: VERSION,
            key,
            exit_code,
            stdout_bytes: stdout.len() as u64,
            stdout_sha256: sha256(&stdout),
            stderr_bytes: stderr.len() as u64,
            stderr_sha256: sha256(&stderr),
            created_unix_ms: super::unix_ms(),
            cbmc_ms,
            peak_bytes,
            memory,
        },
        stdout,
        stderr,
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
