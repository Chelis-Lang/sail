//! The authenticated input closure of one Kani run (ADR 0189).
//!
//! The closure is read after the run from what Cargo and the compiler wrote
//! into the kept target, while the target lock is still held: every input the
//! compiler's dep-info names, every input a build script declared, the
//! manifest of each package those inputs belong to, the lockfile, every Cargo
//! configuration file Cargo would read, the source directory listings module
//! and target discovery depend on, and the codegen metadata the harnesses were
//! discovered from. Each is probed as a file digest, a directory listing or
//! absence. Nothing outside the kept target may have changed since the run
//! started, so the closure the receipt binds is the one the run read.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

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
    /// The exact names and kinds of all entries in a declared input directory.
    InputDirectory,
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
        Probe::Directory => directory_digest(path, false),
        Probe::InputDirectory => directory_digest(path, true),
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

fn directory_digest(path: &Path, complete: bool) -> String {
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
        } else if complete {
            if !kind.is_file() {
                return "unsupported".into();
            }
            names.insert(format!("f {name}"));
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
    pub(super) checksummed: BTreeSet<String>,
}

/// Parse rustc's Makefile-style dep-info: `output: input…` rules, then one
/// `input:` rule per input, and `# env-dep:` comments. Spaces in paths are
/// escaped as `\ `. Keep the pinned compiler's source checksum observations.
pub(super) fn parse_dep_info(text: &str) -> DepInfo {
    let mut info = DepInfo::default();
    for line in text.lines() {
        if let Some(checksum) = line.strip_prefix("# checksum:blake3=") {
            let mut fields = checksum.splitn(3, ' ');
            if let (Some(hash), Some(size), Some(path)) =
                (fields.next(), fields.next(), fields.next())
                && hash.len() == 64
                && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                && size
                    .strip_prefix("file_len:")
                    .is_some_and(|len| len.parse::<u64>().is_ok())
            {
                let path = path.replace("\\ ", " ");
                info.checksummed.insert(path);
            }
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

/// One build script's declarations from its run output.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct BuildScript {
    /// `rerun-if-changed` paths, relative to the package root.
    pub(super) changed: Vec<String>,
    /// Environment variables declared as build-script inputs.
    pub(super) environment: Vec<String>,
    /// Native linking directives, which name inputs outside the closure.
    pub(super) native: bool,
}

/// Parse a build script's directives (`cargo:` and `cargo::` forms).
pub(super) fn parse_build_script(text: &str) -> BuildScript {
    let mut script = BuildScript::default();
    for line in text.lines() {
        let Some(rest) = line
            .strip_prefix("cargo::")
            .or_else(|| line.strip_prefix("cargo:"))
        else {
            continue;
        };
        let (key, value) = rest.split_once('=').unwrap_or((rest, ""));
        match key {
            "rerun-if-changed" => script.changed.push(value.to_owned()),
            "rerun-if-env-changed" => script.environment.push(value.to_owned()),
            "rustc-link-lib"
            | "rustc-link-search"
            | "rustc-link-arg"
            | "rustc-cdylib-link-arg"
            | "rustc-link-arg-bins"
            | "rustc-link-arg-bin"
            | "rustc-link-arg-tests"
            | "rustc-link-arg-examples"
            | "rustc-link-arg-benches"
            | "rustc-flags" => script.native = true,
            _ => {}
        }
    }
    script
}

/// A path relative to its package that stays inside it.
pub(super) fn contained(relative: &str) -> bool {
    let path = Path::new(relative);
    !relative.is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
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
    /// When the run started; nothing outside the target may be newer.
    pub(super) started: SystemTime,
}

/// Every file of `kind` below `root/kani` whose parent is named `parent`.
fn walk(root: &Path, parent: &str, name: impl Fn(&str) -> bool) -> Result<Vec<PathBuf>, Refusal> {
    let mut found = Vec::new();
    let mut pending = vec![root.join("kani")];
    let mut seen = 0_usize;
    while let Some(directory) = pending.pop() {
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

/// Collect and observe the closure of the run that just finished.
///
/// # Errors
/// [`Refusal::Ineligible`] when an input cannot be authenticated (a build
/// script that declares no inputs, declares one outside its package or links
/// native code, no dep-info for the project, an unreadable record);
/// [`Refusal::Changed`] when an input outside the kept target changed after
/// the run started.
pub(super) fn collect(sources: &Sources<'_>) -> Result<Vec<Entry>, Refusal> {
    let native_macros = walk(sources.target, "out", |name| {
        suffixed(name, "so") || suffixed(name, "dylib")
    })?;
    if let Some(path) = native_macros.first() {
        return Err(Refusal::Ineligible(format!(
            "compiler-loaded native code has no authenticated read closure: {}",
            path.display()
        )));
    }
    let mut paths = Paths::default();
    let script_sources = paths.compiler_inputs(sources)?;
    paths.build_scripts(sources, &script_sources)?;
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
    input_directories: BTreeSet<PathBuf>,
    roots: BTreeMap<PathBuf, Option<PathBuf>>,
}

impl Paths {
    /// Compiler inputs of every unit in the kept target. Units of earlier
    /// configurations only add probes, which can cause a miss, never a hit.
    /// Returns each package's build-script sources, by package name.
    fn compiler_inputs(
        &mut self,
        sources: &Sources<'_>,
    ) -> Result<BTreeMap<String, BTreeSet<PathBuf>>, Refusal> {
        let mut script_sources: BTreeMap<String, BTreeSet<PathBuf>> = BTreeMap::new();
        let mut project_read = false;
        for dep_info in walk(sources.target, "out", |name| suffixed(name, "d"))? {
            let info = parse_dep_info(&read_text(&dep_info)?);
            let observed = std::fs::metadata(&dep_info)
                .and_then(|metadata| metadata.modified())
                .map_err(|e| Refusal::Ineligible(format!("{}: {e}", dep_info.display())))?;
            // `build/<package>/<unit>/out/<file>.d`
            let package = dep_info
                .ancestors()
                .nth(3)
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned());
            let script = dep_info
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with("build_script_"));
            for input in &info.inputs {
                let path = absolute(input, sources.workspace_root);
                // Cargo treats some registry sources as immutable and may skip
                // their checksum. Do not bind a newer file to old compiler output.
                if !path.starts_with(sources.target) {
                    compiler_input_fresh(&path, observed)?;
                }
                if path.starts_with(sources.project) {
                    if !info.checksummed.contains(input) {
                        return Err(Refusal::Ineligible(format!(
                            "compiler dep-info lacks a freshness checksum for {}",
                            path.display()
                        )));
                    }
                    project_read = true;
                }
                if script && let Some(package) = &package {
                    script_sources
                        .entry(package.clone())
                        .or_default()
                        .insert(path.clone());
                }
                self.files.insert(path.clone());
                self.required.insert(path);
            }
        }
        if project_read {
            Ok(script_sources)
        } else {
            Err(Refusal::Ineligible(
                "no compiler dep-info names the project's sources".into(),
            ))
        }
    }

    /// Build scripts: their declared inputs, inside their own package.
    fn build_scripts(
        &mut self,
        sources: &Sources<'_>,
        script_sources: &BTreeMap<String, BTreeSet<PathBuf>>,
    ) -> Result<(), Refusal> {
        for output in walk(sources.target, "run", |name| name == "stdout")? {
            // `build/<package>/<unit>/run/stdout`
            let package = output
                .ancestors()
                .nth(3)
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            let script = parse_build_script(&read_text(&output)?);
            if script.native {
                return Err(Refusal::Ineligible(format!(
                    "the build script of {package} links native code"
                )));
            }
            if script.changed.is_empty() {
                return Err(Refusal::Ineligible(format!(
                    "the build script of {package} declares no inputs"
                )));
            }
            if let Some(variable) = script.environment.iter().find(|variable| {
                !matches!(
                    variable.as_str(),
                    "CARGO_HOME" | "CARGO_NET_OFFLINE" | "LC_ALL"
                )
            }) {
                return Err(Refusal::Ineligible(format!(
                    "the build script of {package} declares an input outside the authenticated environment: {variable}"
                )));
            }
            if let Some(outside) = script.changed.iter().find(|path| !contained(path)) {
                return Err(Refusal::Ineligible(format!(
                    "the build script of {package} declares the input {outside} outside its package"
                )));
            }
            let package_roots: BTreeSet<PathBuf> = script_sources
                .get(&package)
                .into_iter()
                .flatten()
                .filter(|path| !path.starts_with(sources.target))
                .filter_map(|path| package_root(path, &mut self.roots))
                .collect();
            if package_roots.is_empty() {
                return Err(Refusal::Ineligible(format!(
                    "the package of the build script of {package} is not known"
                )));
            }
            let output_time = std::fs::metadata(&output)
                .and_then(|metadata| metadata.modified())
                .map_err(|e| Refusal::Ineligible(format!("{}: {e}", output.display())))?;
            for root in &package_roots {
                for changed in &script.changed {
                    let path = root.join(changed);
                    let canonical = path
                        .canonicalize()
                        .map_err(|e| Refusal::Ineligible(format!("{}: {e}", path.display())))?;
                    if !canonical.starts_with(root) {
                        return Err(Refusal::Ineligible(format!(
                            "declared build-script input {} resolves outside its package",
                            path.display()
                        )));
                    }
                    build_input_fresh(&path, output_time)?;
                    if canonical.is_dir() {
                        tree(
                            &path,
                            output_time,
                            &mut self.files,
                            &mut self.input_directories,
                        )?;
                    } else {
                        self.files.insert(path.clone());
                        self.required.insert(path);
                    }
                }
            }
        }
        Ok(())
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

    /// Probe every path, refusing a closure that changed during the run.
    fn observe(&self, sources: &Sources<'_>) -> Result<Vec<Entry>, Refusal> {
        let target = sources.target;
        let total = self.files.len() + self.directories.len() + self.input_directories.len();
        if total > MAX_PROBES {
            return Err(Refusal::Ineligible(format!(
                "the input closure has {total} paths, more than {MAX_PROBES}"
            )));
        }
        let mut entries = Vec::with_capacity(total);
        for (probe, set) in [
            (Probe::Directory, &self.directories),
            (Probe::InputDirectory, &self.input_directories),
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

/// Add every file and directory below `root` (a declared directory input).
fn tree(
    root: &Path,
    output_time: SystemTime,
    files: &mut BTreeSet<PathBuf>,
    directories: &mut BTreeSet<PathBuf>,
) -> Result<(), Refusal> {
    let mut pending = vec![root.to_path_buf()];
    let mut seen = 0_usize;
    while let Some(directory) = pending.pop() {
        directories.insert(directory.clone());
        let entries = std::fs::read_dir(&directory)
            .map_err(|e| Refusal::Ineligible(format!("{}: {e}", directory.display())))?;
        for entry in entries {
            let entry = entry.map_err(|e| Refusal::Ineligible(e.to_string()))?;
            seen += 1;
            if seen > MAX_WALK {
                return Err(Refusal::Ineligible(format!(
                    "the declared input {} is too large",
                    root.display()
                )));
            }
            let path = entry.path();
            build_input_fresh(&path, output_time)?;
            let kind = entry
                .file_type()
                .map_err(|e| Refusal::Ineligible(e.to_string()))?;
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                files.insert(path);
            } else {
                return Err(Refusal::Ineligible(format!(
                    "declared build-script directory contains an unsupported input: {}",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

/// Cargo's build-script watch dates may miss an edit which preserves mtime.
/// Bind only outputs whose declared inputs have older observation stamps.
fn build_input_fresh(path: &Path, output_time: SystemTime) -> Result<(), Refusal> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|e| Refusal::Ineligible(format!("{}: {e}", path.display())))?;
    if metadata.is_symlink() || modified_or_changed_after(&metadata, output_time) {
        return Err(Refusal::Ineligible(format!(
            "the declared input {} is linked or newer than the build-script observation",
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
