//! Tool identity established once, then checked per call by file metadata.
//!
//! Sealing hashes every staged bundle file and every Rust payload file, checks
//! them against the embedded pins and records each file's kernel metadata.
//! A later check walks both trees, compares the exact path set and each file's
//! device, inode, size, mode and modification and change times, and rehashes
//! only files whose metadata differs. See ADR 0186 for the trust argument.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};

use serde::{Deserialize, Serialize};
use sha2::Digest as _;

use super::stage::expected;
use super::{
    BTreeMap, BTreeSet, File, MAX_GENERATED_BYTES, Path, Payload, Sha256, Stage,
    generated_metadata, host_pins, walk,
};

const KIND: &str = "sail-kani-tool-manifest";
const MAX_MANIFEST_BYTES: u64 = 16 * 1024 * 1024;

/// A tool-manifest refusal. Callers fall back to full authentication.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "error[SAIL6311]: Kani tool manifest: {}", self.0)
    }
}

impl std::error::Error for Error {}

fn refuse(reason: impl std::fmt::Display) -> Error {
    Error(reason.to_string())
}

/// Kernel metadata that changes whenever a file's bytes, mode or identity do.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Stamp {
    dev: u64,
    ino: u64,
    bytes: u64,
    mode: u32,
    mtime: (i64, i64),
    ctime: (i64, i64),
}

impl Stamp {
    fn of(metadata: &std::fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            bytes: metadata.size(),
            mode: metadata.mode(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    /// `None` only for generated Rustup metadata, which never authenticates tools.
    sha256: Option<String>,
    executable: bool,
    stamp: Stamp,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    kind: String,
    version: u32,
    bundle_pin_sha256: String,
    rust_tree_sha256: String,
    stage: String,
    rust: String,
    stage_files: BTreeMap<String, Entry>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    compiler_files: BTreeMap<String, Entry>,
    rust_files: BTreeMap<String, Entry>,
}

/// SHA-256 of the embedded original bundle pin; part of the target identity.
#[must_use]
pub fn bundle_pin_sha256() -> String {
    // A host without pins authenticates nothing, so its identity is never used.
    let pin = crate::host::pins().map_or("", |pins| pins.fork_bundle);
    format!("{:x}", Sha256::digest(pin.as_bytes()))
}

fn text(path: &Path) -> Result<String, Error> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| refuse("tool paths must be valid UTF-8"))
}

/// Hash an open file and require that its metadata did not change meanwhile.
fn hash_stamped(path: &Path, length: u64) -> Result<(String, Stamp), Error> {
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(refuse)?;
    let file = File::from(fd);
    let before = file.metadata().map_err(refuse)?;
    if !before.is_file() || before.len() != length {
        return Err(refuse("tool file changed before hashing"));
    }
    let mut input = (&file).take(length + 1);
    let mut digest = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 16];
    let mut total = 0_u64;
    loop {
        let count = input.read(&mut buffer).map_err(refuse)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        digest.update(&buffer[..count]);
    }
    let after = file.metadata().map_err(refuse)?;
    if total != length || Stamp::of(&before) != Stamp::of(&after) {
        return Err(refuse("tool file changed during hashing"));
    }
    Ok((format!("{:x}", digest.finalize()), Stamp::of(&before)))
}

/// Hash every file of one tree and record its metadata.
fn seal_tree(
    root: &Path,
    toolchain: Option<&Path>,
    generated: &BTreeSet<String>,
) -> Result<BTreeMap<String, Entry>, Error> {
    let mut files = BTreeMap::new();
    walk(root, toolchain, &mut |relative, path, metadata| {
        let executable = metadata.permissions().mode() & 0o111 != 0;
        let (sha256, stamp) = hash_stamped(path, metadata.len()).map_err(super::refuse)?;
        let sha256 = if generated.contains(relative) {
            if executable || metadata.len() > MAX_GENERATED_BYTES {
                return Err(super::refuse("unsupported generated tool metadata"));
            }
            None
        } else {
            Some(sha256)
        };
        files.insert(
            relative.to_owned(),
            Entry {
                sha256,
                executable,
                stamp,
            },
        );
        Ok(())
    })
    .map_err(refuse)?;
    Ok(files)
}

/// Check one tree against its recorded entries by metadata. A file whose
/// metadata differs is rehashed; its entry is updated only if its bytes are
/// unchanged. Returns whether any entry was updated.
fn check_tree(
    root: &Path,
    toolchain: Option<&Path>,
    files: &mut BTreeMap<String, Entry>,
) -> Result<bool, Error> {
    let mut seen = 0_usize;
    let mut updated = false;
    walk(root, toolchain, &mut |relative, path, metadata| {
        let entry = files
            .get_mut(relative)
            .ok_or_else(|| super::refuse("unlisted tool file"))?;
        seen += 1;
        let executable = metadata.permissions().mode() & 0o111 != 0;
        if executable != entry.executable {
            return Err(super::refuse("tool file mode differs"));
        }
        let stamp = Stamp::of(metadata);
        if stamp == entry.stamp {
            return Ok(());
        }
        if let Some(expected) = &entry.sha256 {
            if metadata.len() != entry.stamp.bytes {
                return Err(super::refuse("tool file size differs"));
            }
            let (actual, stamp) = hash_stamped(path, metadata.len()).map_err(super::refuse)?;
            if &actual != expected {
                return Err(super::refuse("tool file bytes differ"));
            }
            entry.stamp = stamp;
        } else {
            if metadata.len() > MAX_GENERATED_BYTES {
                return Err(super::refuse("unsupported generated tool metadata"));
            }
            entry.stamp = stamp;
        }
        updated = true;
        Ok(())
    })
    .map_err(refuse)?;
    if seen != files.len() {
        return Err(refuse("a recorded tool file is missing"));
    }
    Ok(updated)
}

impl Manifest {
    fn payload(entries: &BTreeMap<String, Entry>) -> Result<BTreeMap<String, Payload>, Error> {
        let mut payload = BTreeMap::new();
        for (name, entry) in entries {
            let sha256 = entry
                .sha256
                .clone()
                .ok_or_else(|| refuse("unhashed staged bundle file"))?;
            payload.insert(
                name.clone(),
                Payload {
                    bytes: entry.stamp.bytes,
                    executable: entry.executable,
                    sha256,
                },
            );
        }
        Ok(payload)
    }

    /// The recorded hashes must be exactly the embedded pins.
    fn validate(&self, stage: &Stage) -> Result<(), Error> {
        let pins = host_pins().map_err(refuse)?;
        if self.kind != KIND
            || self.version != 1
            || self.bundle_pin_sha256 != bundle_pin_sha256()
            || self.rust_tree_sha256 != pins.rust_tree
            || self.stage != text(&stage.root)?
            || self.rust != text(&stage.rust)?
        {
            return Err(refuse("manifest identity differs"));
        }
        let bundle = Self::payload(&self.stage_files)?;
        if stage.compiler.is_some() {
            super::compiler::validate(&Self::payload(&self.compiler_files)?).map_err(refuse)?;
        } else if !self.compiler_files.is_empty() {
            return Err(refuse("unexpected fallback compiler in manifest"));
        }
        if bundle != expected().map_err(refuse)? {
            return Err(refuse("manifest bundle inventory differs from the pin"));
        }
        let generated = generated_metadata();
        let mut rust = BTreeMap::new();
        for (name, entry) in &self.rust_files {
            match &entry.sha256 {
                Some(sha256) => {
                    rust.insert(
                        name.clone(),
                        Payload {
                            bytes: entry.stamp.bytes,
                            executable: entry.executable,
                            sha256: sha256.clone(),
                        },
                    );
                }
                None if generated.contains(name) => {}
                None => return Err(refuse("unhashed Rust payload file")),
            }
        }
        let encoded = serde_json::to_vec(&rust).map_err(refuse)?;
        if rust.len() != pins.rust_files
            || rust.values().map(|file| file.bytes).sum::<u64>() != pins.rust_bytes
            || format!("{:x}", Sha256::digest(encoded)) != pins.rust_tree
        {
            return Err(refuse("manifest Rust inventory differs from the pin"));
        }
        Ok(())
    }
}

fn private_file(path: &Path) -> Result<(), Error> {
    let metadata = std::fs::symlink_metadata(path).map_err(refuse)?;
    let parent = std::fs::symlink_metadata(
        path.parent()
            .ok_or_else(|| refuse("missing manifest parent"))?,
    )
    .map_err(refuse)?;
    if !metadata.is_file()
        || metadata.permissions().mode() & 0o077 != 0
        || metadata.len() > MAX_MANIFEST_BYTES
        || !parent.is_dir()
        || parent.permissions().mode() & 0o077 != 0
    {
        return Err(refuse("manifest must be a private regular file"));
    }
    Ok(())
}

/// Write `manifest` and return the bytes written.
fn write(path: &Path, manifest: &Manifest) -> Result<Vec<u8>, Error> {
    let bytes = serde_json::to_vec(manifest).map_err(refuse)?;
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let _ = std::fs::remove_file(&temporary);
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(refuse)?;
    output.write_all(&bytes).map_err(refuse)?;
    output.sync_all().map_err(refuse)?;
    std::fs::rename(&temporary, path).map_err(refuse)?;
    Ok(bytes)
}

/// Manifest bytes that were read, validated against the pins and confirmed
/// by a full tree check, with their parse.
#[derive(Debug)]
pub(super) struct Confirmed {
    bytes: Vec<u8>,
    manifest: Manifest,
}

#[cfg(test)]
fn read(path: &Path) -> Result<Manifest, Error> {
    serde_json::from_slice(&read_bytes(path)?).map_err(refuse)
}

fn read_bytes(path: &Path) -> Result<Vec<u8>, Error> {
    private_file(path)?;
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(refuse)?;
    let mut bytes = Vec::new();
    File::from(fd)
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(refuse)?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(refuse("manifest exceeds its bound"));
    }
    Ok(bytes)
}

impl Stage {
    /// Hash the staged bundle and the Rust payload once, check both against the
    /// embedded pins and record every file's metadata in a private manifest.
    ///
    /// # Errors
    /// `SAIL6311` if any byte differs from the pins, a file changes while it is
    /// hashed, or the manifest cannot be written.
    pub fn seal(&self, manifest: &Path) -> Result<(), Error> {
        let stage_files = seal_tree(&self.root, Some(&self.rust), &BTreeSet::new())?;
        let rust_files = seal_tree(&self.rust, None, &generated_metadata())?;
        let record = Manifest {
            kind: KIND.into(),
            version: 1,
            bundle_pin_sha256: bundle_pin_sha256(),
            rust_tree_sha256: host_pins().map_err(refuse)?.rust_tree.into(),
            stage: text(&self.root)?,
            rust: text(&self.rust)?,
            compiler_files: self
                .compiler
                .as_ref()
                .map(|dir| seal_tree(dir, None, &BTreeSet::new()))
                .transpose()?
                .unwrap_or_default(),
            stage_files,
            rust_files,
        };
        record.validate(self)?;
        self.route()?;
        write(manifest, &record)?;
        Ok(())
    }

    /// Open a sealed stage with the per-call metadata check. The original
    /// bundle prefix is not reread: the driver runs only from the stage.
    ///
    /// # Errors
    /// `SAIL6311` if the manifest is missing, unreadable or differs from the
    /// pins, or a tool file was added, removed or changed. Callers fall back to
    /// full authentication, which refuses changed bytes with `SAIL6303`.
    pub fn open(root: &Path, original: &Path, rust: &Path, manifest: &Path) -> Result<Self, Error> {
        let stage = Self {
            compiler: super::compiler::for_stage(root),
            root: root.canonicalize().map_err(refuse)?,
            original: original.canonicalize().map_err(refuse)?,
            rust: rust.canonicalize().map_err(refuse)?,
            confirmed: std::sync::Mutex::default(),
        };
        stage.confirm(manifest)?;
        Ok(stage)
    }

    /// The per-call metadata check of a sealed stage, also used after a run.
    /// Both trees are walked and checked every time. Only manifest bytes
    /// identical to the ones this stage last confirmed skip their reparse and
    /// revalidation against the pins, which depend on nothing else.
    ///
    /// # Errors
    /// As for [`Stage::open`].
    pub fn confirm(&self, manifest: &Path) -> Result<(), Error> {
        self.confirm_with(manifest, &|record| record.validate(self))
    }

    fn confirm_with(
        &self,
        manifest: &Path,
        validate: &dyn Fn(&Manifest) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let parent = self
            .root
            .parent()
            .ok_or_else(|| refuse("missing stage parent"))?;
        for directory in [self.root.as_path(), parent] {
            let metadata = std::fs::symlink_metadata(directory).map_err(refuse)?;
            if !metadata.is_dir() || metadata.permissions().mode() & 0o077 != 0 {
                return Err(refuse("tool stage privacy or directory type changed"));
            }
        }
        let bytes = read_bytes(manifest)?;
        let mut confirmed = self
            .confirmed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let known = confirmed.take().filter(|known| known.bytes == bytes);
        let mut record = if let Some(known) = known {
            known.manifest
        } else {
            let record: Manifest = serde_json::from_slice(&bytes).map_err(refuse)?;
            validate(&record)?;
            record
        };
        let stage_updated = check_tree(&self.root, Some(&self.rust), &mut record.stage_files)?;
        let rust_updated = check_tree(&self.rust, None, &mut record.rust_files)?;
        self.route()?;
        let compiler_updated = if let Some(directory) = &self.compiler {
            check_tree(directory, None, &mut record.compiler_files)?
        } else {
            false
        };
        let bytes = if stage_updated || rust_updated || compiler_updated {
            write(manifest, &record)?
        } else {
            bytes
        };
        *confirmed = Some(Confirmed {
            bytes,
            manifest: record,
        });
        Ok(())
    }

    fn route(&self) -> Result<(), Error> {
        if std::fs::read_link(self.root.join("toolchain"))
            .map_err(refuse)?
            .as_os_str()
            != self.rust.as_os_str()
        {
            return Err(refuse("staged Rust toolchain route unavailable"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::DirBuilderExt as _;

    fn private(name: &str) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("sail-kani-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::DirBuilder::new().mode(0o700).create(&root)?;
        Ok(root)
    }

    #[test]
    fn metadata_check_rehashes_only_changed_stamps_and_refuses_changed_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = private("manifest-tree")?;
        std::fs::write(root.join("tool"), b"original")?;
        std::fs::create_dir(root.join("lib"))?;
        std::fs::write(root.join("lib/data"), b"data")?;
        let mut files = seal_tree(&root, None, &BTreeSet::new())?;
        assert_eq!(files.len(), 2);
        assert!(!check_tree(&root, None, &mut files)?);
        // Same bytes, new inode: rehashed and accepted, entry updated.
        std::fs::write(root.join("copy"), b"original")?;
        std::fs::rename(root.join("copy"), root.join("tool"))?;
        assert!(check_tree(&root, None, &mut files)?);
        assert!(!check_tree(&root, None, &mut files)?);
        // Same size, different bytes: refused.
        std::fs::write(root.join("tool"), b"modified")?;
        assert!(check_tree(&root, None, &mut files.clone()).is_err());
        std::fs::write(root.join("tool"), b"original")?;
        assert!(check_tree(&root, None, &mut files)?);
        // Added, removed and linked files are refused.
        std::fs::write(root.join("extra"), b"x")?;
        assert!(check_tree(&root, None, &mut files.clone()).is_err());
        std::fs::remove_file(root.join("extra"))?;
        std::fs::remove_file(root.join("lib/data"))?;
        assert!(check_tree(&root, None, &mut files.clone()).is_err());
        std::os::unix::fs::symlink(root.join("tool"), root.join("lib/data"))?;
        assert!(check_tree(&root, None, &mut files.clone()).is_err());
        std::fs::remove_file(root.join("lib/data"))?;
        std::fs::write(root.join("lib/data"), b"data")?;
        // Mode change of the executable bit is refused even with equal bytes.
        std::fs::set_permissions(root.join("tool"), std::fs::Permissions::from_mode(0o755))?;
        assert!(check_tree(&root, None, &mut files.clone()).is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn manifest_must_match_the_embedded_pins() -> Result<(), Box<dyn std::error::Error>> {
        let root = private("manifest-pins")?;
        let stage = Stage {
            compiler: None,
            root: root.clone(),
            original: root.clone(),
            rust: root.clone(),
            confirmed: std::sync::Mutex::default(),
        };
        let record = Manifest {
            kind: KIND.into(),
            version: 1,
            bundle_pin_sha256: bundle_pin_sha256(),
            rust_tree_sha256: crate::host::pins().map_or("", |pins| pins.rust_tree).into(),
            stage: text(&root)?,
            rust: text(&root)?,
            stage_files: BTreeMap::new(),
            compiler_files: BTreeMap::new(),
            rust_files: BTreeMap::new(),
        };
        assert!(record.validate(&stage).is_err());
        let path = root.join("manifest.json");
        write(&path, &record)?;
        assert!(read(&path).is_ok());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        assert!(read(&path).is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn a_repeat_confirmation_skips_only_revalidating_identical_manifest_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let parent = private("manifest-memo")?;
        let (root, rust) = (parent.join("stage"), parent.join("rust"));
        std::fs::DirBuilder::new().mode(0o700).create(&root)?;
        std::fs::DirBuilder::new().mode(0o700).create(&rust)?;
        std::fs::write(root.join("tool"), b"original")?;
        std::fs::write(rust.join("lib"), b"library")?;
        std::os::unix::fs::symlink(&rust, root.join("toolchain"))?;
        let stage = Stage {
            compiler: None,
            root: root.clone(),
            original: root.clone(),
            rust: rust.clone(),
            confirmed: std::sync::Mutex::default(),
        };
        let record = Manifest {
            kind: KIND.into(),
            version: 1,
            bundle_pin_sha256: bundle_pin_sha256(),
            rust_tree_sha256: crate::host::pins().map_or("", |pins| pins.rust_tree).into(),
            stage: text(&root)?,
            rust: text(&rust)?,
            stage_files: seal_tree(&root, Some(&rust), &BTreeSet::new())?,
            compiler_files: BTreeMap::new(),
            rust_files: seal_tree(&rust, None, &BTreeSet::new())?,
        };
        let path = parent.join("manifest.json");
        write(&path, &record)?;
        let validations = std::cell::Cell::new(0);
        let validate = |_: &Manifest| {
            validations.set(validations.get() + 1);
            Ok(())
        };
        stage.confirm_with(&path, &validate)?;
        stage.confirm_with(&path, &validate)?;
        assert_eq!(validations.get(), 1);
        // The trees are still checked on every call.
        std::fs::write(root.join("tool"), b"modified")?;
        assert!(stage.confirm_with(&path, &validate).is_err());
        std::fs::write(root.join("tool"), b"original")?;
        // A refusal forgets the confirmed bytes, so the next call revalidates.
        stage.confirm_with(&path, &validate)?;
        assert_eq!(validations.get(), 2);
        // Different manifest bytes are parsed and validated again.
        std::fs::write(&path, serde_json::to_vec_pretty(&read(&path)?)?)?;
        stage.confirm_with(&path, &validate)?;
        assert_eq!(validations.get(), 3);
        // A validation refusal is never skipped for new bytes.
        write(&path, &read(&path)?)?;
        assert!(
            stage
                .confirm_with(&path, &|_| Err(refuse("pins differ")))
                .is_err()
        );
        std::fs::remove_dir_all(parent)?;
        Ok(())
    }
}
