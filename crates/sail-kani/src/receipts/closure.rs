//! The authenticated input closure of one Kani run (ADR 0189).
//!
//! The closure is read after the run from what Cargo and the compiler wrote
//! into the kept target, while the target lock is still held: every input the
//! compiler's dep-info names, the manifest of each package those inputs belong to, the lockfile, every Cargo
//! configuration file Cargo would read, the source directory listings module
//! and target discovery depend on, and the codegen metadata the harnesses were
//! discovered from. Each is probed as a file digest, a directory listing or
//! absence. Nothing outside the kept target may have changed since the run
//! started, so the closure the receipt binds is the one the run read.

mod cargo_graph;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Largest number of probes one closure may hold.
pub(super) const MAX_PROBES: usize = 200_000;
/// Largest dep-info, build-script output or probed file.
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Largest number of entries walked in the kept target or one directory.
const MAX_WALK: usize = 400_000;

/// How one closure path is observed.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Probe {
    /// The file's SHA-256, or its absence.
    File,
    /// The sorted names and kinds of the directory's subdirectories and `.rs`
    /// files, or its absence.
    Directory,
}

/// One observed closure path.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) probe: Probe,
    pub(super) path: String,
    pub(super) digest: String,
}

/// Why a run's results cannot be bound to a receipt.
#[derive(Debug)]
pub(super) enum Refusal {
    /// The run's inputs fall outside what Kani-v1 can authenticate.
    Ineligible(String),
    /// An input changed while the run was in progress.
    Changed(String),
}

/// The absent digest, shared by both probes.
pub(super) const ABSENT: &str = "absent";

/// Probe `path` now. Unreadable and unsupported paths are never equal to a
/// recorded digest.
pub(super) fn observe(probe: Probe, path: &Path) -> String {
    match probe {
        Probe::File => file_digest(path),
        Probe::Directory => directory_digest(path),
    }
}

fn file_digest(path: &Path) -> String {
    use rustix::fs::{Mode, OFlags};
    let file = match rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOFOLLOW,
        Mode::empty(),
    ) {
        Ok(file) => std::fs::File::from(file),
        Err(rustix::io::Errno::NOENT) => return ABSENT.into(),
        Err(error) => return format!("unreadable:{error}"),
    };
    let Ok(metadata) = file.metadata() else {
        return "unreadable".into();
    };
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return "unsupported".into();
    }
    let mut digest = Sha256::new();
    let mut reader = file.take(MAX_FILE_BYTES + 1);
    match std::io::copy(&mut reader, &mut digest) {
        Ok(bytes) if bytes == metadata.len() => {}
        Ok(_) => return "unsupported".into(),
        Err(_) => return "unreadable".into(),
    }
    format!("sha256:{:x}", digest.finalize())
}

fn directory_digest(path: &Path) -> String {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_dir() => return "unsupported".into(),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ABSENT.into(),
        Err(error) => return format!("unreadable:{}", error.kind()),
    }
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return ABSENT.into(),
        Err(error) => return format!("unreadable:{}", error.kind()),
    };
    let mut names = BTreeSet::new();
    for entry in entries {
        let Ok(entry) = entry else {
            return "unreadable".into();
        };
        if names.len() >= MAX_WALK {
            return "unsupported".into();
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            return "unsupported".into();
        };
        let Ok(kind) = entry.file_type() else {
            return "unreadable".into();
        };
        // Module and Cargo target discovery look only at directories and
        // `.rs` files, so an editor's swap file is not a change.
        if kind.is_dir() {
            names.insert(format!("d {name}"));
        } else if suffixed(name, "rs") {
            names.insert(format!("f {name}"));
        }
    }
    let mut digest = Sha256::new();
    for name in &names {
        digest.update(name.as_bytes());
        digest.update(b"\0");
    }
    format!("listing:{:x}", digest.finalize())
}

/// Whether `name` has exactly the extension `extension`; rustc and Cargo
/// match these case-sensitively.
pub(super) fn suffixed(name: &str, extension: &str) -> bool {
    Path::new(name).extension() == Some(std::ffi::OsStr::new(extension))
}

/// The inputs and outputs named by one compiler dep-info file.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct DepInfo {
    pub(super) inputs: BTreeSet<String>,
    pub(super) environment: BTreeSet<String>,
}

/// Parse rustc's Makefile-style dep-info: `output: input…` rules, then one
/// `input:` rule per input, and `# env-dep:` comments. Spaces in paths are
/// escaped as `\ `. Rustc also records environment reads, including absent
/// values observed by `option_env!`.
pub(super) fn parse_dep_info(text: &str) -> DepInfo {
    let mut info = DepInfo::default();
    for line in text.lines() {
        if let Some(read) = line.strip_prefix("# env-dep:") {
            let name = read.split_once('=').map_or(read, |(name, _)| name);
            info.environment.insert(name.to_owned());
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let tokens = split_escaped(line);
        let Some(colon) = tokens.iter().position(|token| token.ends_with(':')) else {
            continue;
        };
        let rhs = &tokens[colon + 1..];
        if rhs.is_empty() {
            for token in &tokens[..=colon] {
                let name = token.strip_suffix(':').unwrap_or(token);
                if !name.is_empty() {
                    info.inputs.insert(name.to_owned());
                }
            }
        } else {
            info.inputs.extend(rhs.iter().cloned());
        }
    }
    info
}

fn split_escaped(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&' ') => {
                current.push(' ');
                chars.next();
            }
            ' ' => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// What the closure is collected from.
pub(super) struct Sources<'a> {
    /// The kept target directory (`--target-dir`).
    pub(super) target: &'a Path,
    /// The canonical project directory the driver ran in.
    pub(super) project: &'a Path,
    /// The canonical Cargo home.
    pub(super) cargo_home: &'a Path,
    /// The workspace root from `cargo metadata`.
    pub(super) workspace_root: &'a Path,
    /// Every workspace member's manifest path from `cargo metadata`.
    pub(super) manifests: &'a [PathBuf],
    /// Every workspace member's package name from `cargo metadata`.
    pub(super) members: &'a [String],
    /// Codegen metadata selected by the run's observed GOTO outputs.
    pub(super) discovered: &'a [PathBuf],
    /// When the run started; nothing outside the target may be newer.
    pub(super) started: SystemTime,
}

fn target_directory_error(path: &Path, reason: impl std::fmt::Display) -> Refusal {
    Refusal::Ineligible(format!("{}: {reason}", path.display()))
}

fn owned_directory(metadata: &std::fs::Metadata) -> bool {
    metadata.is_dir() && metadata.uid() == rustix::process::geteuid().as_raw()
}

/// Every file of `kind` below `root/kani` whose parent is named `parent`.
fn walk(root: &Path, parent: &str, name: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>, Refusal> {
    let mut found = Vec::new();
    let root_metadata =
        std::fs::symlink_metadata(root).map_err(|error| target_directory_error(root, error))?;
    if !owned_directory(&root_metadata) || root_metadata.mode() & 0o077 != 0 {
        return Err(target_directory_error(
            root,
            "expected a private owned directory",
        ));
    }
    let kani = root.join("kani");
    match std::fs::symlink_metadata(&kani) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(error) => return Err(target_directory_error(&kani, error)),
        Ok(_) => {}
    }
    let mut pending = vec![kani];
    let mut seen = 0_usize;
    while let Some(directory) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&directory)
            .map_err(|error| target_directory_error(&directory, error))?;
        if !owned_directory(&metadata) {
            return Err(target_directory_error(
                &directory,
                "expected an owned directory",
            ));
        }
        let entries = std::fs::read_dir(&directory)
            .map_err(|e| Refusal::Ineligible(format!("{}: {e}", directory.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| Refusal::Ineligible(e.to_string()))?;
            seen += 1;
            if seen > MAX_WALK {
                return Err(Refusal::Ineligible(
                    "the kept target has too many entries to read its closure".into(),
                ));
            }
            let kind = entry
                .file_type()
                .map_err(|e| Refusal::Ineligible(e.to_string()))?;
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && directory.file_name().is_some_and(|dir| dir == parent)
                && name(&entry.file_name().to_string_lossy())
            {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

fn read_text(path: &Path) -> Result<String, Refusal> {
    let unreadable =
        |error: &dyn std::fmt::Display| Refusal::Ineligible(format!("{}: {error}", path.display()));
    let metadata = std::fs::symlink_metadata(path).map_err(|e| unreadable(&e))?;
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
        return Err(unreadable(&"not a bounded regular file"));
    }
    let bytes = std::fs::read(path).map_err(|e| unreadable(&e))?;
    String::from_utf8(bytes).map_err(|e| unreadable(&e))
}

/// The nearest ancestor of `path` (exclusive) holding a `Cargo.toml`.
fn package_root(path: &Path, cache: &mut BTreeMap<PathBuf, Option<PathBuf>>) -> Option<PathBuf> {
    let mut visited = Vec::new();
    let mut current = path.parent();
    let mut found = None;
    while let Some(directory) = current {
        if let Some(known) = cache.get(directory) {
            found.clone_from(known);
            break;
        }
        visited.push(directory.to_path_buf());
        if directory.join("Cargo.toml").is_file() {
            found = Some(directory.to_path_buf());
            break;
        }
        current = directory.parent();
    }
    for directory in visited {
        cache.insert(directory, found.clone());
    }
    found
}

fn absolute(path: &str, base: &Path) -> PathBuf {
    let path = Path::new(path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// Invalidate only owned Cargo units whose dep-info names an input newer by
/// ctime with an mtime Cargo could have treated as unchanged. The caller holds
/// the private target lock throughout. Ordinary edits stay on Cargo's path.
pub(super) fn invalidate_stale(target: &Path, workspace_root: &Path) -> Result<(), String> {
    let report = |reason: Refusal| match reason {
        Refusal::Ineligible(reason) | Refusal::Changed(reason) => reason,
    };
    let mut stale = BTreeSet::new();
    for dep_info in walk(target, "out", |name| suffixed(name, "d")).map_err(report)? {
        let Some((fingerprint, observed)) = compiler_observation(&dep_info).map_err(report)? else {
            // A deliberately invalidated unit cannot be fresh. Cargo will
            // create its fingerprint if the next run actually needs it.
            continue;
        };
        let info = parse_dep_info(&read_text(&dep_info).map_err(report)?);
        if info.inputs.is_empty() {
            return Err(format!("{} has no compiler inputs", dep_info.display()));
        }
        for input in info.inputs {
            let path = absolute(&input, workspace_root);
            if path.starts_with(target) {
                continue;
            }
            if let Ok(metadata) = std::fs::metadata(&path)
                && metadata.modified().is_ok_and(|mtime| mtime <= observed)
                && modified_or_changed_after(&metadata, observed)
            {
                stale.insert(fingerprint.clone());
                break;
            }
        }
    }
    for path in stale {
        remove_fingerprint(target, &path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(())
}

// Open each component relative to an already opened directory. Checking paths
// before a recursive deletion would still let an ancestor symlink redirect it.
fn open_owned_directory(
    parent: impl AsFd,
    name: impl rustix::path::Arg,
) -> rustix::io::Result<OwnedFd> {
    let directory = fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let stat = fs::fstat(&directory)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() {
        return Err(rustix::io::Errno::PERM);
    }
    Ok(directory)
}

fn remove_fingerprint(target: &Path, path: &Path) -> rustix::io::Result<()> {
    let parent = path
        .parent()
        .and_then(|parent| parent.strip_prefix(target).ok())
        .ok_or(rustix::io::Errno::INVAL)?;
    if path.file_name() != Some(std::ffi::OsStr::new("fingerprint")) || !parent.starts_with("kani")
    {
        return Err(rustix::io::Errno::INVAL);
    }
    let mut unit = open_owned_directory(fs::CWD, target)?;
    // The enclosing target is private even when Cargo creates descendants
    // with group write access under the process's ordinary umask.
    if fs::fstat(&unit)?.st_mode & 0o077 != 0 {
        return Err(rustix::io::Errno::PERM);
    }
    for component in parent.components() {
        let Component::Normal(name) = component else {
            return Err(rustix::io::Errno::INVAL);
        };
        unit = open_owned_directory(&unit, name)?;
    }
    let fingerprint = open_owned_directory(&unit, "fingerprint")?;
    let mut files = Vec::new();
    for entry in fs::Dir::read_from(&fingerprint)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let stat = fs::statat(&fingerprint, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
            || stat.st_uid != rustix::process::geteuid().as_raw()
            || files.len() == MAX_WALK
        {
            return Err(rustix::io::Errno::PERM);
        }
        files.push(name.to_owned());
    }
    for name in files {
        fs::unlinkat(&fingerprint, &name, AtFlags::empty())?;
    }
    fs::unlinkat(&unit, "fingerprint", AtFlags::REMOVEDIR)
}

/// The original Cargo invocation and its private fingerprint directory for
/// the pinned Cargo layout. This is positive evidence even on a first receipt
/// recorded over a pre-existing kept target.
fn compiler_observation(dep_info: &Path) -> Result<Option<(PathBuf, SystemTime)>, Refusal> {
    let refuse = || {
        Refusal::Ineligible(format!(
            "unrecognized Cargo compiler observation: {}",
            dep_info.display()
        ))
    };
    let out = dep_info.parent().ok_or_else(refuse)?;
    let unit = out.parent().ok_or_else(refuse)?;
    let hash = unit
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(refuse)?;
    if hash.len() != 16
        || !hash
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
        || unit.ancestors().nth(2).and_then(Path::file_name) != Some(std::ffi::OsStr::new("build"))
    {
        return Err(refuse());
    }
    let uid = rustix::process::geteuid().as_raw();
    let fingerprint = unit.join("fingerprint");
    for path in [unit, out] {
        let meta = std::fs::symlink_metadata(path).map_err(|_| refuse())?;
        if !owned_directory(&meta) {
            return Err(refuse());
        }
    }
    let meta = match std::fs::symlink_metadata(&fingerprint) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(refuse()),
    };
    if !owned_directory(&meta) {
        return Err(refuse());
    }
    let invocation =
        std::fs::symlink_metadata(fingerprint.join("invoked.timestamp")).map_err(|_| refuse())?;
    let record = std::fs::symlink_metadata(dep_info).map_err(|_| refuse())?;
    if !invocation.is_file() || invocation.uid() != uid || !record.is_file() || record.uid() != uid
    {
        return Err(refuse());
    }
    let observed = invocation.modified().map_err(|_| refuse())?;
    if record.modified().map_err(|_| refuse())? < observed {
        return Err(refuse());
    }
    Ok(Some((fingerprint, observed)))
}

/// Collect and observe the closure of the run that just finished.
///
/// # Errors
/// [`Refusal::Ineligible`] when the run used an unobserved custom build
/// executable or native compiler plug-in, or its compiler observations
/// are incomplete.
/// [`Refusal::Changed`] when an input outside the kept target changed after
/// the run started.
pub(super) fn collect(sources: &Sources<'_>) -> Result<Vec<Entry>, Refusal> {
    if let Some(path) = walk(sources.target, "out", |name| {
        suffixed(name, "so") || suffixed(name, "dylib")
    })?
    .first()
    {
        return Err(Refusal::Ineligible(format!(
            "compiler-loaded native code has no authenticated read closure: {}",
            path.display()
        )));
    }
    if let Some(path) = walk(sources.target, "run", |name| name == "stdout")?.first() {
        return Err(Refusal::Ineligible(format!(
            "the custom build script has no authenticated read closure: {}",
            path.display()
        )));
    }
    Paths::configuration(sources)?;
    let mut paths = Paths::default();
    paths.compiler_inputs(sources)?;
    paths.packages(sources);
    paths.observe(sources)
}

/// The closure paths gathered so far.
#[derive(Default)]
struct Paths {
    files: BTreeSet<PathBuf>,
    /// Inputs a compiler or build script read: they existed during the run.
    required: BTreeSet<PathBuf>,
    directories: BTreeSet<PathBuf>,
    roots: BTreeMap<PathBuf, Option<PathBuf>>,
}

impl Paths {
    /// Compiler inputs of the units reachable from observed harnesses and
    /// of every workspace member unit the run may have compiled.
    fn compiler_inputs(&mut self, sources: &Sources<'_>) -> Result<(), Refusal> {
        let selected = selected_dep_info(sources)?;
        let members: BTreeSet<String> = sources
            .members
            .iter()
            .flat_map(|name| [name.clone(), name.replace('-', "_")])
            .collect();
        let records = walk(sources.target, "out", |name| suffixed(name, "d"))?;
        if let Some(script) = records.iter().find(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("build_script_"))
        }) {
            return Err(Refusal::Ineligible(format!(
                "the custom build script has no authenticated read closure: {}",
                script.display()
            )));
        }
        let mut project_read = false;
        let mut classify = |dep_info: &Path, observed: SystemTime, checksummed: bool| {
            classify(dep_info, observed, checksummed, sources)
        };
        for (dep_info, observed) in
            cargo_graph::reachable(sources.target, records, selected, &members, &mut classify)?
        {
            let info = parse_dep_info(&read_text(&dep_info)?);
            if let Some(variable) = info
                .environment
                .iter()
                .find(|name| !keyed_environment(name))
            {
                return Err(Refusal::Ineligible(format!(
                    "compiler dep-info reads an environment variable outside the authenticated request: {variable}"
                )));
            }
            for input in &info.inputs {
                let path = absolute(input, sources.workspace_root);
                // Cargo treats some registry sources as immutable and may skip
                // their checksum. Do not bind a newer file to old compiler output.
                if path.starts_with(sources.target) {
                    return Err(Refusal::Ineligible(format!(
                        "compiler input {} is generated in the kept target without an independent read observation",
                        path.display()
                    )));
                }
                compiler_input_fresh(&path, observed)?;
                if path.starts_with(sources.project) {
                    project_read = true;
                }
                self.files.insert(path.clone());
                self.required.insert(path);
            }
        }
        if project_read {
            Ok(())
        } else {
            Err(Refusal::Ineligible(
                "no compiler dep-info names the project's sources".into(),
            ))
        }
    }

    /// Manifests and source directories of every package with an input,
    /// the lockfile and Cargo's configuration files.
    fn packages(&mut self, sources: &Sources<'_>) {
        let outside: Vec<PathBuf> = self
            .files
            .iter()
            .filter(|path| !path.starts_with(sources.target))
            .cloned()
            .collect();
        let mut packages = BTreeSet::new();
        for path in &outside {
            let Some(root) = package_root(path, &mut self.roots) else {
                // Outside every package (a `#[path]` module, say), rustc's
                // alternatives for a module file differ only in its parent
                // and grandparent: `dir/name.rs` against `dir/name/mod.rs`.
                if !path.starts_with(sources.cargo_home) {
                    self.directories
                        .extend(path.ancestors().skip(1).take(2).map(Path::to_path_buf));
                }
                continue;
            };
            if !path.starts_with(sources.cargo_home) {
                for directory in path.ancestors().skip(1) {
                    self.directories.insert(directory.to_path_buf());
                    if directory == root {
                        break;
                    }
                }
            }
            packages.insert(root);
        }
        for manifest in sources.manifests {
            if let Some(root) = manifest.parent() {
                packages.insert(root.to_path_buf());
            }
        }
        for root in &packages {
            self.files.insert(root.join("Cargo.toml"));
            if !root.starts_with(sources.cargo_home) {
                for conventional in ["src", "src/bin", "examples", "tests", "benches"] {
                    self.directories.insert(root.join(conventional));
                }
                self.directories.insert(root.clone());
            }
        }
        self.files.insert(sources.workspace_root.join("Cargo.toml"));
        self.files.insert(sources.workspace_root.join("Cargo.lock"));
        for directory in sources.project.ancestors() {
            self.files.insert(directory.join(".cargo/config.toml"));
            self.files.insert(directory.join(".cargo/config"));
            self.files.insert(directory.join("Cargo.toml"));
        }
        self.files.insert(sources.cargo_home.join("config.toml"));
        self.files.insert(sources.cargo_home.join("config"));
    }

    /// Cargo configuration can pull in further files through `include`,
    /// which the closure does not follow: refuse such a configuration.
    fn configuration(sources: &Sources<'_>) -> Result<(), Refusal> {
        let mut candidates: Vec<PathBuf> = sources
            .project
            .ancestors()
            .flat_map(|directory| {
                [
                    directory.join(".cargo/config.toml"),
                    directory.join(".cargo/config"),
                ]
            })
            .collect();
        candidates.push(sources.cargo_home.join("config.toml"));
        candidates.push(sources.cargo_home.join("config"));
        for path in candidates {
            match std::fs::symlink_metadata(&path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(Refusal::Ineligible(format!("{}: {error}", path.display())));
                }
                Ok(_) => {}
            }
            let document = read_text(&path)?
                .parse::<toml::Table>()
                .map_err(|error| Refusal::Ineligible(format!("{}: {error}", path.display())))?;
            if document.contains_key("include") {
                return Err(Refusal::Ineligible(format!(
                    "the Cargo configuration {} includes other files",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    /// Probe every path, refusing a closure that changed during the run.
    fn observe(&self, sources: &Sources<'_>) -> Result<Vec<Entry>, Refusal> {
        let target = sources.target;
        let total = self.files.len() + self.directories.len();
        if total > MAX_PROBES {
            return Err(Refusal::Ineligible(format!(
                "the input closure has {total} paths, more than {MAX_PROBES}"
            )));
        }
        let mut entries = Vec::with_capacity(total);
        for (probe, set) in [
            (Probe::Directory, &self.directories),
            (Probe::File, &self.files),
        ] {
            for path in set {
                let text = path
                    .to_str()
                    .ok_or_else(|| Refusal::Ineligible("a closure path is not UTF-8".into()))?;
                let digest = observe(probe, path);
                if digest.starts_with("unreadable") || digest == "unsupported" {
                    return Err(Refusal::Ineligible(format!(
                        "the closure path {text} is {digest}"
                    )));
                }
                if !path.starts_with(target) {
                    // A removed compiler input changes its directory: an input
                    // of an earlier configuration removed long ago is only an
                    // absent probe.
                    if digest == ABSENT
                        && self.required.contains(path)
                        && let Some(parent) = path.ancestors().skip(1).find(|dir| dir.exists())
                    {
                        unchanged_since(parent, "present", sources.started)?;
                    }
                    unchanged_since(path, &digest, sources.started)?;
                }
                entries.push(Entry {
                    probe,
                    path: text.to_owned(),
                    digest,
                });
            }
        }
        order(&mut entries, sources.workspace_root);
        Ok(entries)
    }
}

fn keyed_environment(name: &str) -> bool {
    matches!(
        name,
        "CARGO_HOME"
            | "CARGO_NET_OFFLINE"
            | "LC_ALL"
            | "CARGO_MANIFEST_DIR"
            | "CARGO_MANIFEST_PATH"
            | "CARGO_CRATE_NAME"
            | "CARGO_PKG_AUTHORS"
            | "CARGO_PKG_DESCRIPTION"
            | "CARGO_PKG_HOMEPAGE"
            | "CARGO_PKG_LICENSE"
            | "CARGO_PKG_LICENSE_FILE"
            | "CARGO_PKG_NAME"
            | "CARGO_PKG_README"
            | "CARGO_PKG_REPOSITORY"
            | "CARGO_PKG_RUST_VERSION"
            | "CARGO_PKG_VERSION"
            | "CARGO_PKG_VERSION_MAJOR"
            | "CARGO_PKG_VERSION_MINOR"
            | "CARGO_PKG_VERSION_PATCH"
            | "CARGO_PKG_VERSION_PRE"
    )
}

fn selected_dep_info(sources: &Sources<'_>) -> Result<BTreeSet<PathBuf>, Refusal> {
    if sources.discovered.is_empty() {
        return Err(Refusal::Ineligible(
            "no observed harness codegen units".into(),
        ));
    }
    sources
        .discovered
        .iter()
        .map(|path| {
            let stem = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".kani-metadata.json"))
                .filter(|_| path.starts_with(sources.target))
                .ok_or_else(|| {
                    Refusal::Ineligible(format!("unrecognized codegen unit {}", path.display()))
                })?;
            Ok(path.with_file_name(format!("{stem}.d")))
        })
        .collect()
}

/// Whether Cargo would find a member unit fresh. A unit with an input that
/// is absent, or newer than the unit's invocation, was rebuilt by any run
/// that used it, so it is stale only when that change predates the run. An
/// input whose status changed without a newer modification time is one
/// Cargo would miss, and a change during the run cannot be placed before or
/// after Cargo's check: both refuse.
///
/// Cargo compares modification times only for the inputs of path packages
/// it checks by time. A unit it checks by checksum (`checksummed`), or an
/// input outside every workspace member (a registry, git or vendored
/// source Cargo treats as immutable), may stay fresh after its time moves
/// on, so such an input that looks stale cannot show the run did not use
/// the unit: it refuses.
fn classify(
    dep_info: &Path,
    observed: SystemTime,
    checksummed: bool,
    sources: &Sources<'_>,
) -> Result<cargo_graph::Freshness, Refusal> {
    let info = parse_dep_info(&read_text(dep_info)?);
    if info.inputs.is_empty() {
        return Err(Refusal::Ineligible(format!(
            "{} has no compiler inputs",
            dep_info.display()
        )));
    }
    let members: BTreeSet<&Path> = sources
        .manifests
        .iter()
        .filter_map(|manifest| manifest.parent())
        .collect();
    let mut roots = BTreeMap::new();
    let mut time_checked = |path: &Path| {
        !checksummed
            && package_root(path, &mut roots).is_some_and(|root| members.contains(root.as_path()))
    };
    let unplaced = |path: &Path| {
        Refusal::Ineligible(format!(
            "the compiler input {} looks stale, but Cargo may not check it by modification time",
            path.display()
        ))
    };
    let mut stale = false;
    let mut contradicted = None;
    for input in &info.inputs {
        let path = absolute(input, sources.workspace_root);
        match std::fs::metadata(&path) {
            Ok(metadata) => {
                if modified_or_changed_after(&metadata, sources.started) {
                    return Err(Refusal::Changed(format!(
                        "{} changed after the run started",
                        path.display()
                    )));
                }
                let modified = metadata
                    .modified()
                    .map_err(|error| Refusal::Ineligible(format!("{}: {error}", path.display())))?;
                if modified > observed {
                    if !time_checked(&path) {
                        return Err(unplaced(&path));
                    }
                    stale = true;
                } else if modified_or_changed_after(&metadata, observed) {
                    contradicted = Some(path);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if let Some(parent) = path.ancestors().skip(1).find(|dir| dir.exists()) {
                    unchanged_since(parent, "present", sources.started)?;
                }
                if !time_checked(&path) {
                    return Err(unplaced(&path));
                }
                stale = true;
            }
            Err(error) => {
                return Err(Refusal::Ineligible(format!("{}: {error}", path.display())));
            }
        }
    }
    if stale {
        return Ok(cargo_graph::Freshness::Stale);
    }
    if let Some(path) = contradicted {
        return Err(Refusal::Ineligible(format!(
            "the compiler input {} changed without a newer modification time",
            path.display()
        )));
    }
    Ok(cargo_graph::Freshness::Fresh)
}

fn compiler_input_fresh(path: &Path, observed: SystemTime) -> Result<(), Refusal> {
    let metadata = std::fs::metadata(path)
        .map_err(|e| Refusal::Ineligible(format!("{}: {e}", path.display())))?;
    if !metadata.is_file() || modified_or_changed_after(&metadata, observed) {
        return Err(Refusal::Ineligible(format!(
            "the compiler input {} is unsupported or newer than its dep-info observation",
            path.display()
        )));
    }
    Ok(())
}

/// A present path outside the kept target must not have changed since
/// `started`. An absent optional path (a configuration file, a conventional
/// target directory) needs no time: creating it later is a change the next
/// lookup observes.
fn unchanged_since(path: &Path, digest: &str, started: SystemTime) -> Result<(), Refusal> {
    if digest == ABSENT {
        return Ok(());
    }
    let metadata = std::fs::metadata(path)
        .map_err(|e| Refusal::Changed(format!("{}: {e}", path.display())))?;
    if modified_or_changed_after(&metadata, started) {
        return Err(Refusal::Changed(format!(
            "{} changed after the run started",
            path.display()
        )));
    }
    Ok(())
}

fn modified_or_changed_after(metadata: &std::fs::Metadata, time: SystemTime) -> bool {
    let timestamp = |seconds: i64, nanos: i64| -> Option<SystemTime> {
        let seconds = u64::try_from(seconds).ok()?;
        let nanos = u32::try_from(nanos).ok()?;
        Some(SystemTime::UNIX_EPOCH + std::time::Duration::new(seconds, nanos))
    };
    [
        timestamp(metadata.mtime(), metadata.mtime_nsec()),
        timestamp(metadata.ctime(), metadata.ctime_nsec()),
    ]
    .iter()
    .any(|stamp| stamp.is_none_or(|stamp| stamp > time))
}

/// Workspace paths first, so an edit is found after few probes.
fn order(entries: &mut [Entry], workspace_root: &Path) {
    let root = workspace_root.to_string_lossy();
    entries.sort_by(|a, b| {
        let rank = |entry: &Entry| u8::from(!entry.path.starts_with(root.as_ref()));
        (rank(a), a.probe, &a.path).cmp(&(rank(b), b.probe, &b.path))
    });
}

/// Whether every entry still observes its recorded digest. `memo` holds the
/// probes already made by this lookup.
pub(super) fn current(entries: &[Entry], memo: &mut BTreeMap<(Probe, String), String>) -> bool {
    entries.iter().all(|entry| {
        let digest = memo
            .entry((entry.probe, entry.path.clone()))
            .or_insert_with(|| observe(entry.probe, Path::new(&entry.path)));
        *digest == entry.digest
    })
}
