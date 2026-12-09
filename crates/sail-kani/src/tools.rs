//! Authenticate original Kani and Rust tool bytes without executing them.
//!
//! The Kani bundle is the pinned release of Sail's fork (ADR 0187); "original"
//! means the published bytes, unmodified. Stock Kani is the conformance oracle.
//!
//! Prefixes must be caller-owned and immutable while inspected and used. This
//! is a bounded observation of original payloads, never a filesystem snapshot,
//! execution, source closure, proof receipt or permission to reuse a result.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

pub mod compiler;
mod manifest;
mod stage;
pub use manifest::{Error as ManifestError, bundle_pin_sha256};
pub use stage::Stage;

/// The pinned tool identity a kept build target is keyed by: the embedded
/// bundle pin and the complete Rust payload inventory digest.
#[must_use]
pub fn identity() -> String {
    selected_identity(compiler::needed())
}

pub(crate) fn selected_identity(fallback: bool) -> String {
    let tree = crate::host::pins().map_or("", |pins| pins.rust_tree);
    let mut id = format!("bundle:{} rust:{tree}", bundle_pin_sha256());
    if fallback {
        id.push_str(" cc:");
        id.push_str(compiler::TREE);
    }
    id
}

/// The pinned sha256 of one file of the fork bundle, such as `bin/kissat`.
/// Every staged file is checked against this pin before and after a run.
#[must_use]
pub fn bundle_file_sha256(name: &str) -> Option<String> {
    stage::expected()
        .ok()?
        .remove(name)
        .map(|payload| payload.sha256)
}

const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;

/// Release of Sail's Kani fork whose bundle is this host's runtime (ADR 0187,
/// ADR 0196). Stock Kani 0.68.0 is the conformance oracle and is never staged
/// by this crate.
pub const RUNTIME_RELEASE: &str = match crate::host::CURRENT {
    Some(host) => host.runtime_release,
    None => crate::host::LINUX_X86_64.runtime_release,
};

/// The embedded fork bundle pin of this host.
pub(crate) fn host_pins() -> Result<crate::host::Pins, Error> {
    crate::host::pins().ok_or_else(|| {
        refuse(format!(
            "no pinned Kani runtime for this host ({}); Sail supports native Linux x86-64 \
             and macOS arm64",
            crate::host::CURRENT.map_or("unsupported", |host| host.triple)
        ))
    })
}

/// A tool-payload refusal; no backend outcome follows.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            output,
            "error[SAIL6303]: tool payload authentication: {}",
            self.0
        )
    }
}

impl std::error::Error for Error {}

fn refuse(reason: impl std::fmt::Display) -> Error {
    Error(reason.to_string())
}

// Field order is part of the canonical inventory encoding: sorted ASCII paths,
// compact UTF-8 JSON and these lexicographically sorted record fields.
#[derive(Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    bytes: u64,
    executable: bool,
    sha256: String,
}

/// Exact tool prefixes whose original payloads matched at inspection time.
/// The caller must preserve their ownership and immutability throughout use.
#[derive(Debug)]
pub struct Tools {
    bundle: PathBuf,
    rust: PathBuf,
    rust_tree_sha256: String,
}

impl Tools {
    /// Inspect every original bundle and Rust payload file against this host's
    /// pins. No program is executed and no toolchain setup or symlink is created.
    ///
    /// # Errors
    /// `SAIL6303` on unsupported hosts, mismatched, excessive or unreadable trees.
    pub fn authenticate(bundle: &Path, rust: &Path) -> Result<Self, Error> {
        let pins = host_pins()?;
        let bundle = bundle.canonicalize().map_err(refuse)?;
        let rust = rust.canonicalize().map_err(refuse)?;
        let pin: serde_json::Value = serde_json::from_str(pins.fork_bundle).map_err(refuse)?;
        let expected: BTreeMap<String, Payload> = serde_json::from_value(
            pin.get("files")
                .cloned()
                .ok_or_else(|| refuse("missing embedded bundle files"))?,
        )
        .map_err(refuse)?;
        let (actual, _) = inventory(&bundle, &BTreeSet::new())?;
        if actual != expected {
            return Err(refuse("pinned Kani fork bundle inventory differs"));
        }
        let generated = generated_metadata();
        let (actual, _) = inventory(&rust, &generated)?;
        if actual.len() != pins.rust_files
            || actual.values().map(|file| file.bytes).sum::<u64>() != pins.rust_bytes
        {
            return Err(refuse("original Rust payload counts differ"));
        }
        let encoded = serde_json::to_vec(&actual).map_err(refuse)?;
        let rust_tree_sha256 = format!("{:x}", Sha256::digest(encoded));
        if rust_tree_sha256 != pins.rust_tree {
            return Err(refuse("original Rust payload inventory differs"));
        }
        Ok(Self {
            bundle,
            rust,
            rust_tree_sha256,
        })
    }

    /// Canonical original Kani bundle prefix, without an injected Rustup link.
    #[must_use]
    pub fn bundle(&self) -> &Path {
        &self.bundle
    }

    /// Canonical original Rust prefix; generated Rustup metadata is untrusted.
    #[must_use]
    pub fn rust(&self) -> &Path {
        &self.rust
    }

    /// Complete original Rust file inventory digest, not a printed version.
    #[must_use]
    pub fn rust_tree_sha256(&self) -> &str {
        &self.rust_tree_sha256
    }

    /// Reinspect original bytes before using a prior observation.
    ///
    /// # Errors
    /// `SAIL6303` when either complete payload no longer matches.
    pub fn recheck(&self) -> Result<(), Error> {
        Self::authenticate(&self.bundle, &self.rust).map(|_| ())
    }
}

fn generated_metadata() -> BTreeSet<String> {
    let triple = crate::host::CURRENT.map_or("", |host| host.triple);
    let mut names: BTreeSet<String> = [
        "components",
        "rust-installer-version",
        "multirust-channel-manifest.toml",
        "multirust-config.toml",
    ]
    .into_iter()
    .map(|name| format!("lib/rustlib/{name}"))
    .collect();
    for name in [
        "cargo",
        "rustc",
        "rust-std",
        "rustc-dev",
        "llvm-tools-preview",
    ] {
        names.insert(format!("lib/rustlib/manifest-{name}-{triple}"));
    }
    names.insert("lib/rustlib/manifest-rust-src".into());
    names
}

fn inventory(
    root: &Path,
    generated: &BTreeSet<String>,
) -> Result<(BTreeMap<String, Payload>, usize), Error> {
    inventory_with_toolchain(root, generated, None)
}

fn inventory_with_toolchain(
    root: &Path,
    generated: &BTreeSet<String>,
    toolchain: Option<&Path>,
) -> Result<(BTreeMap<String, Payload>, usize), Error> {
    let mut files = BTreeMap::new();
    let mut total = 0_u64;
    let entries = walk(root, toolchain, &mut |relative, path, metadata| {
        total = total
            .checked_add(metadata.len())
            .ok_or_else(|| refuse("tool size overflow"))?;
        if total > MAX_BYTES {
            return Err(refuse("tool payload exceeds its byte bound"));
        }
        let executable = metadata.permissions().mode() & 0o111 != 0;
        if generated.contains(relative) {
            if executable || metadata.len() > MAX_GENERATED_BYTES {
                return Err(refuse("unsupported generated tool metadata"));
            }
            // Validate readability too; these bytes never authenticate tools.
            hash_file(path, metadata.len())?;
            return Ok(());
        }
        let sha256 = hash_file(path, metadata.len())?;
        files.insert(
            relative.to_owned(),
            Payload {
                bytes: metadata.len(),
                executable,
                sha256,
            },
        );
        Ok(())
    })?;
    Ok((files, entries))
}

const MAX_GENERATED_BYTES: u64 = 4 * 1024 * 1024;

/// Visit every regular file below `root` with its link-free metadata.
/// Refuses links, special files, deep or oversized trees and non-ASCII paths.
/// The only admitted link is a top-level `toolchain` with the exact target.
///
/// Directories are listed and their entries' metadata read on a few
/// threads ([`scan`]); `visit` then sees every file on this thread. The
/// order of visits is unspecified, and every refusal of the sequential walk
/// is still a refusal.
fn walk(
    root: &Path,
    toolchain: Option<&Path>,
    visit: &mut dyn FnMut(&str, &Path, &std::fs::Metadata) -> Result<(), Error>,
) -> Result<usize, Error> {
    let (files, entries) = scan(root, toolchain)?;
    for file in &files {
        visit(&file.relative, &file.path, &file.metadata)?;
    }
    Ok(entries)
}

/// A regular file the walk found.
struct Found {
    relative: String,
    path: PathBuf,
    metadata: std::fs::Metadata,
}

/// Directories not yet listed, listings in progress and the first refusal.
struct Pending {
    directories: Vec<(PathBuf, usize)>,
    active: usize,
    refused: Option<Error>,
}

/// Threads that list a tree. Listing is metadata system calls, which run in
/// parallel; a few threads cover a toolchain-sized tree.
const SCAN_THREADS: usize = 8;

/// Every regular file below `root` and the number of entries seen, listing
/// directories on up to [`SCAN_THREADS`] threads.
fn scan(root: &Path, toolchain: Option<&Path>) -> Result<(Vec<Found>, usize), Error> {
    let pending = std::sync::Mutex::new(Pending {
        directories: vec![(root.to_path_buf(), 0)],
        active: 0,
        refused: None,
    });
    let changed = std::sync::Condvar::new();
    let entries = std::sync::atomic::AtomicUsize::new(0);
    let shared = (&pending, &changed, &entries);
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .clamp(1, SCAN_THREADS);
    let mut files = std::thread::scope(|scope| {
        let helpers: Vec<_> = (1..threads)
            .filter_map(|_| {
                std::thread::Builder::new()
                    .name("tool-walk".into())
                    .spawn_scoped(scope, move || scan_worker(root, toolchain, shared))
                    .ok()
            })
            .collect();
        let mut files = scan_worker(root, toolchain, shared);
        for helper in helpers {
            if let Ok(found) = helper.join() {
                files.extend(found);
            } else {
                pending
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .refused
                    .get_or_insert_with(|| refuse("the tool walk failed"));
            }
        }
        files
    });
    let state = pending
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(error) = state.refused {
        return Err(error);
    }
    if !state.directories.is_empty() || state.active != 0 {
        return Err(refuse("the tool walk did not finish"));
    }
    files.sort_unstable_by(|left, right| left.relative.cmp(&right.relative));
    Ok((files, entries.into_inner()))
}

/// Take directories until none is pending or being listed, or one is refused.
fn scan_worker(
    root: &Path,
    toolchain: Option<&Path>,
    (pending, changed, entries): (
        &std::sync::Mutex<Pending>,
        &std::sync::Condvar,
        &std::sync::atomic::AtomicUsize,
    ),
) -> Vec<Found> {
    let mut files = Vec::new();
    let mut found = Vec::new();
    loop {
        let (directory, depth) = {
            let mut state = pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            loop {
                if state.refused.is_some() {
                    return files;
                }
                if let Some(next) = state.directories.pop() {
                    state.active += 1;
                    break next;
                }
                if state.active == 0 {
                    changed.notify_all();
                    return files;
                }
                state = changed
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let listed = list(
            root, toolchain, &directory, depth, entries, &mut files, &mut found,
        );
        let mut state = pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active -= 1;
        match listed {
            Ok(()) => state.directories.append(&mut found),
            Err(error) => {
                found.clear();
                state.refused.get_or_insert(error);
            }
        }
        changed.notify_all();
    }
}

/// List one directory: its files into `files`, its subdirectories into
/// `directories`, with the sequential walk's checks.
fn list(
    root: &Path,
    toolchain: Option<&Path>,
    directory: &Path,
    depth: usize,
    entries: &std::sync::atomic::AtomicUsize,
    files: &mut Vec<Found>,
    directories: &mut Vec<(PathBuf, usize)>,
) -> Result<(), Error> {
    if depth > 64
        || !std::fs::symlink_metadata(directory)
            .map_err(refuse)?
            .is_dir()
    {
        return Err(refuse("unsupported tool directory"));
    }
    for entry in std::fs::read_dir(directory).map_err(refuse)? {
        let entry = entry.map_err(refuse)?;
        let path = entry.path();
        if entries.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= MAX_ENTRIES {
            return Err(refuse("tool inventory exceeds its entry bound"));
        }
        let relative = path
            .strip_prefix(root)
            .map_err(refuse)?
            .to_str()
            .ok_or_else(|| refuse("non-UTF-8 tool path"))?
            .to_owned();
        if relative.len() > 4096 || !relative.is_ascii() || relative.contains('\\') {
            return Err(refuse("unsupported tool path"));
        }
        // Relative to the open directory and never following a link.
        let metadata = entry.metadata().map_err(refuse)?;
        if relative == "toolchain"
            && depth == 0
            && let Some(expected) = toolchain
        {
            if !metadata.is_symlink()
                || std::fs::read_link(&path).map_err(refuse)?.as_os_str() != expected.as_os_str()
            {
                return Err(refuse("staged Rust toolchain route differs"));
            }
            continue;
        }
        if metadata.is_dir() {
            directories.push((path, depth + 1));
            continue;
        }
        if !metadata.is_file() {
            return Err(refuse("linked or special tool file"));
        }
        files.push(Found {
            relative,
            path,
            metadata,
        });
    }
    Ok(())
}

fn hash_file(path: &Path, length: u64) -> Result<String, Error> {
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
    let metadata = file.metadata().map_err(refuse)?;
    if !metadata.is_file() || metadata.len() != length || length > MAX_BYTES {
        return Err(refuse("tool file changed or exceeds its bound"));
    }
    let mut input = file.take(length + 1);
    let mut total = 0_u64;
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let count = input.read(&mut buffer).map_err(refuse)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        digest.update(&buffer[..count]);
    }
    if total != length {
        return Err(refuse("tool file changed during inspection"));
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_release_names_the_embedded_fork_pin() -> Result<(), Box<dyn std::error::Error>> {
        let Some(pins) = crate::host::pins() else {
            assert!(host_pins().is_err());
            assert_eq!(bundle_file_sha256("bin/kissat"), None);
            return Ok(());
        };
        let pin: serde_json::Value = serde_json::from_str(pins.fork_bundle)?;
        assert_eq!(pin["release_tag"], RUNTIME_RELEASE);
        assert_eq!(
            bundle_file_sha256("bin/kissat").as_deref(),
            pin["files"]["bin/kissat"]["sha256"].as_str()
        );
        assert_eq!(bundle_file_sha256("bin/none"), None);
        assert_eq!(pin["fork_repo"], "Chelis-Lang/kani");
        Ok(())
    }

    #[test]
    fn canonical_record_encoding_matches_original_archive_inventory_contract()
    -> Result<(), Box<dyn std::error::Error>> {
        let files = BTreeMap::from([(
            "bin/tool",
            Payload {
                bytes: 7,
                executable: true,
                sha256: "a".repeat(64),
            },
        )]);
        assert_eq!(
            serde_json::to_string(&files)?,
            "{\"bin/tool\":{\"bytes\":7,\"executable\":true,\"sha256\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}}"
        );
        Ok(())
    }

    #[test]
    fn payload_observation_refuses_links_and_detects_changed_original_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("sail-kani-payload-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("tool"), b"original")?;
        let (before, _) = inventory(&root, &BTreeSet::new())?;
        std::fs::write(root.join("tool"), b"modified")?;
        let (after, _) = inventory(&root, &BTreeSet::new())?;
        assert_ne!(before, after);
        std::os::unix::fs::symlink(root.join("tool"), root.join("alias"))?;
        assert!(inventory(&root, &BTreeSet::new()).is_err());
        std::fs::remove_file(root.join("alias"))?;
        let status = std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(root.join("fifo"))
            .status()?;
        assert!(status.success(), "mkfifo failed: {status}");
        assert!(inventory(&root, &BTreeSet::new()).is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn parallel_walk_visits_every_file_once_and_keeps_every_refusal()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("sail-kani-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut expected = BTreeSet::new();
        for top in 0..12 {
            for middle in 0..5 {
                let directory = root.join(format!("d{top}/m{middle}/leaf"));
                std::fs::create_dir_all(&directory)?;
                for file in 0..3 {
                    std::fs::write(directory.join(format!("f{file}")), [top, middle, file])?;
                    expected.insert(format!("d{top}/m{middle}/leaf/f{file}"));
                }
            }
            std::fs::write(root.join(format!("d{top}/top")), b"t")?;
            expected.insert(format!("d{top}/top"));
        }
        std::fs::create_dir(root.join("empty"))?;
        let mut seen = Vec::new();
        let entries = walk(&root, None, &mut |relative, path, metadata| {
            assert!(metadata.is_file());
            assert_eq!(path, root.join(relative));
            seen.push(relative.to_owned());
            Ok(())
        })?;
        // Every file once, in path order; entries count directories too.
        assert_eq!(seen, expected.iter().cloned().collect::<Vec<_>>());
        assert_eq!(entries, expected.len() + 12 * (1 + 5 * 2) + 1);
        // A refusal by the visitor stops the walk with that refusal.
        let refused = walk(&root, None, &mut |_, _, _| Err(refuse("visitor")));
        assert!(refused.is_err_and(|error| error.to_string().contains("visitor")));
        // A link or special file deep in any branch is still refused.
        std::os::unix::fs::symlink(root.join("d7/top"), root.join("d7/m3/leaf/alias"))?;
        assert!(walk(&root, None, &mut |_, _, _| Ok(())).is_err());
        std::fs::remove_file(root.join("d7/m3/leaf/alias"))?;
        assert!(walk(&root, None, &mut |_, _, _| Ok(())).is_ok());
        // An unexpected top-level toolchain link is a refusal; the expected one is skipped.
        std::os::unix::fs::symlink(root.join("d1"), root.join("toolchain"))?;
        assert!(walk(&root, Some(&root.join("d2")), &mut |_, _, _| Ok(())).is_err());
        let mut linked = 0;
        walk(&root, Some(&root.join("d1")), &mut |_, _, _| {
            linked += 1;
            Ok(())
        })?;
        assert_eq!(linked, expected.len());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
