//! The local `kani-v1` receipt store (ADR 0189), following ADR 0175's store
//! discipline: a private namespace owned by this user, every entry published
//! complete by one atomic rename, and every read checked against the digests
//! the entry records. A damaged or foreign entry is a miss, never a result.

use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::closure::Entry;

/// The store namespace and receipt document kind.
pub(super) const NAMESPACE: &str = "kani-v1";
pub(super) const KIND: &str = "sail-kani-receipt";
/// The current document schema binds the supervised solver route and names
/// each harness with its crate.
pub(super) const VERSION: u32 = 3;
const DOCUMENT: &str = "receipt.json";
/// Receipts kept per request key: the newest, so a revert can still hit.
pub(super) const KEPT: usize = 8;
/// Largest receipt document.
const MAX_DOCUMENT_BYTES: u64 = 128 * 1024 * 1024;
/// Largest stored capture file.
const MAX_BLOB_BYTES: u64 = crate::execution::MAX_BATCH_CAPTURE_BYTES as u64;
/// Largest number of stored capture files.
pub(super) const MAX_BLOBS: usize = 100_000;

/// One stored capture file.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Blob {
    /// Path relative to the capture directory.
    pub(super) name: String,
    pub(super) sha256: String,
    pub(super) bytes: u64,
}

/// One receipt: the closure it binds and the run's complete captures.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Receipt {
    pub(super) kind: String,
    pub(super) version: u32,
    pub(super) namespace: String,
    /// The request key: everything but the file closure.
    pub(super) key: String,
    /// SHA-256 of the closure entries; names the receipt.
    pub(super) closure_sha256: String,
    pub(super) closure: Vec<Entry>,
    /// The original run's capture directory, which its records name.
    pub(super) capture: String,
    pub(super) created_unix_ms: u64,
    /// Every harness the run reported, by name and crate, each with a
    /// completed, supervised result.
    pub(super) harnesses: Vec<crate::HarnessId>,
    /// The original paths of the codegen metadata the harnesses were
    /// discovered from, stored as `discovered/<index>.kani-metadata.json`.
    pub(super) discovered: Vec<String>,
    pub(super) files: Vec<Blob>,
}

pub(super) fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The closure digest a receipt is named by.
pub(super) fn closure_sha256(closure: &[Entry]) -> Result<String, String> {
    serde_json::to_vec(closure)
        .map(|bytes| sha256(&bytes))
        .map_err(|e| e.to_string())
}

/// A capture file name the store accepts: relative, plain components.
pub(super) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 512
        && name
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != ".." && !part.starts_with('.'))
        && !name.chars().any(char::is_control)
}

pub(super) fn hex(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// A private directory owned by this user, created if missing.
fn private(path: &Path) -> Result<(), String> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(format!("{}: {error}", path.display())),
    }
    owned(path, true)
}

fn owned(path: &Path, directory: bool) -> Result<(), String> {
    let metadata =
        std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let kind = if directory {
        metadata.is_dir()
    } else {
        metadata.is_file()
    };
    if !kind
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(format!(
            "{} must be private and owned by this user",
            path.display()
        ));
    }
    Ok(())
}

fn read_bounded(path: &Path, bound: u64) -> Result<Vec<u8>, String> {
    owned(path, false)?;
    let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(bound + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if bytes.len() as u64 > bound {
        return Err(format!("{} exceeds its bound", path.display()));
    }
    Ok(bytes)
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // This is regenerable state. A machine interruption may lose an entry;
    // every recovered capture still has to match its stored length and hash.
    file.write_all(bytes)
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The local receipt store under Sail's Kani state directory.
#[derive(Debug)]
pub struct Store {
    root: PathBuf,
    pub(super) ci: Option<super::signed::Configuration>,
}

impl Store {
    /// Open (creating if needed) the store below the private `parent`.
    ///
    /// # Errors
    /// `SAIL6360` when the store directory is not private to this user.
    pub fn open(parent: &Path) -> Result<Self, super::Error> {
        let fail = super::Error;
        owned(parent, true).map_err(fail)?;
        let base = parent.join("receipts");
        private(&base).map_err(fail)?;
        let root = base.join(NAMESPACE);
        private(&root).map_err(fail)?;
        Ok(Self { root, ci: None })
    }

    /// Enable the explicitly configured signed CI reader. An unconfigured
    /// caller keeps the ordinary local lookup path.
    #[must_use]
    pub fn with_ci_environment(mut self) -> Self {
        self.ci = super::signed::Configuration::environment();
        self
    }

    /// Sign one exact local receipt into a new CI bundle. CI hits are never
    /// installed in this namespace and cannot be republished by this method.
    ///
    /// # Errors
    /// The named local receipt is absent, damaged, or cannot be signed.
    pub fn sign_ci(
        &self,
        request: &str,
        closure: &str,
        scope: &str,
        secret: &Path,
        destination: &Path,
    ) -> Result<String, String> {
        let parent = self
            .directory(request)
            .filter(|_| hex(closure))
            .ok_or("invalid request or closure digest")?;
        owned(&parent, true)?;
        let directory = parent.join(closure);
        let receipt = Self::read_document(
            &directory,
            request,
            closure,
            super::signed::MAX_HEADER as u64,
        )
        .ok_or("no admissible matching local Kani receipt")?;
        super::signed::pack(receipt, &directory, scope, secret, destination)
    }

    fn directory(&self, key: &str) -> Option<PathBuf> {
        hex(key).then(|| self.root.join(key))
    }

    /// Up to [`KEPT`] receipts for `key`, newest first. Unreadable or foreign
    /// entries are skipped.
    pub(super) fn candidates(&self, key: &str) -> Vec<(PathBuf, Receipt)> {
        let mut found = self.all(key);
        found.truncate(KEPT);
        found
    }

    fn all(&self, key: &str) -> Vec<(PathBuf, Receipt)> {
        let Some(directory) = self.directory(key) else {
            return Vec::new();
        };
        if owned(&directory, true).is_err() {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            return Vec::new();
        };
        let mut found: Vec<(PathBuf, Receipt)> = entries
            .flatten()
            .filter(|entry| hex(&entry.file_name().to_string_lossy()))
            .take(KEPT * 8)
            .filter_map(|entry| {
                let path = entry.path();
                let name = entry.file_name();
                let receipt = Self::read_document(&path, key, name.to_str()?, MAX_DOCUMENT_BYTES)?;
                Some((path, receipt))
            })
            .collect();
        found.sort_by_key(|(_, receipt)| std::cmp::Reverse(receipt.created_unix_ms));
        found
    }

    fn read_document(path: &Path, key: &str, name: &str, bound: u64) -> Option<Receipt> {
        owned(path, true).ok()?;
        let bytes = read_bounded(&path.join(DOCUMENT), bound).ok()?;
        let receipt: Receipt = serde_json::from_slice(&bytes).ok()?;
        (receipt.kind == KIND
            && receipt.version == VERSION
            && receipt.namespace == NAMESPACE
            && receipt.key == key
            && name == receipt.closure_sha256
            && closure_sha256(&receipt.closure).ok()? == receipt.closure_sha256
            && receipt.files.len() <= MAX_BLOBS
            && receipt.files.iter().all(|blob| valid_name(&blob.name)))
        .then_some(receipt)
    }

    /// The stored capture files of one receipt, each checked against its
    /// recorded digest and size.
    pub(super) fn blobs(
        directory: &Path,
        receipt: &Receipt,
    ) -> Result<Vec<(String, Vec<u8>)>, String> {
        receipt
            .files
            .iter()
            .enumerate()
            .map(|(index, blob)| {
                let bound = blob.bytes.min(MAX_BLOB_BYTES);
                let bytes = read_bounded(&directory.join(format!("blob-{index}")), bound)?;
                if bytes.len() as u64 != blob.bytes || sha256(&bytes) != blob.sha256 {
                    return Err(format!("stored capture {} is damaged", blob.name));
                }
                Ok((blob.name.clone(), bytes))
            })
            .collect()
    }

    /// Publish `receipt` with its capture files by one atomic rename, then
    /// keep only the newest [`KEPT`] receipts of its key.
    ///
    /// # Errors
    /// The reason the receipt could not be written; nothing partial remains.
    pub(super) fn publish(
        &self,
        receipt: &Receipt,
        blobs: &[(String, Vec<u8>)],
    ) -> Result<(), String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = self
            .directory(&receipt.key)
            .ok_or_else(|| "invalid receipt key".to_owned())?;
        private(&directory)?;
        let temporary = directory.join(format!(
            ".tmp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&temporary)
                .map_err(|e| e.to_string())?;
            for (index, (_, bytes)) in blobs.iter().enumerate() {
                write_new(&temporary.join(format!("blob-{index}")), bytes)?;
            }
            let document = serde_json::to_vec(receipt).map_err(|e| e.to_string())?;
            write_new(&temporary.join(DOCUMENT), &document)?;
            let target = directory.join(&receipt.closure_sha256);
            if std::fs::symlink_metadata(&target).is_ok() {
                // The same closure again: the newer complete entry replaces it.
                std::fs::remove_dir_all(&target).map_err(|e| e.to_string())?;
            }
            std::fs::rename(&temporary, &target).map_err(|e| e.to_string())
        })();
        if result.is_err() {
            let _ = std::fs::remove_dir_all(&temporary);
        }
        result?;
        for (stale, _) in self.all(&receipt.key).into_iter().skip(KEPT) {
            let _ = std::fs::remove_dir_all(stale);
        }
        Ok(())
    }
}
