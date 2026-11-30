//! Reachability in the kept target's pinned Cargo fingerprint layout.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::Deserialize;
use serde_json::Value;

use super::{Refusal, compiler_observation, read_text, suffixed};

struct Unit {
    digest: u64,
    fingerprint: PathBuf,
    observed: SystemTime,
}

#[derive(Deserialize)]
struct Fingerprint {
    deps: Vec<(u64, String, bool, u64)>,
    local: Vec<Value>,
}

fn unrecognized(path: &Path) -> Refusal {
    Refusal::Ineligible(format!(
        "unrecognized Cargo fingerprint graph at {}",
        path.display()
    ))
}

fn entry(dep_info: &Path) -> Result<Option<Unit>, Refusal> {
    let Some((directory, observed)) = compiler_observation(dep_info)? else {
        return Ok(None);
    };
    let mut fingerprint = None;
    for child in std::fs::read_dir(&directory).map_err(|_| unrecognized(&directory))? {
        let child = child.map_err(|_| unrecognized(&directory))?;
        let kind = child.file_type().map_err(|_| unrecognized(&directory))?;
        let path = child.path();
        let name = child.file_name();
        let Some(name) = name.to_str() else {
            return Err(unrecognized(&path));
        };
        if !suffixed(name, "json")
            || !["lib-", "bin-", "test-", "example-", "bench-"]
                .iter()
                .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        if !kind.is_file() || fingerprint.replace(path).is_some() {
            return Err(unrecognized(&directory));
        }
    }
    let fingerprint = fingerprint.ok_or_else(|| unrecognized(&directory))?;
    let marker = fingerprint.with_extension("");
    let bytes = read_text(&marker)?;
    let value = bytes.trim();
    if value.len() != 16 {
        return Err(unrecognized(&marker));
    }
    // Cargo writes this fingerprint as the hexadecimal bytes of its native
    // little-endian digest on both supported architectures.
    let digest = u64::from_str_radix(value, 16)
        .map_err(|_| unrecognized(&marker))?
        .swap_bytes();
    Ok(Some(Unit {
        digest,
        fingerprint,
        observed,
    }))
}

fn dependencies(target: &Path, unit: &Unit) -> Result<Vec<u64>, Refusal> {
    let fingerprint = &unit.fingerprint;
    let parsed: Fingerprint =
        serde_json::from_str(&read_text(fingerprint)?).map_err(|_| unrecognized(fingerprint))?;
    let stem = fingerprint
        .file_stem()
        .and_then(|name| name.to_str())
        .ok_or_else(|| unrecognized(fingerprint))?;
    let expected = fingerprint.with_file_name(format!("dep-{stem}"));
    let relative = expected
        .strip_prefix(target.join("kani"))
        .map_err(|_| unrecognized(fingerprint))?;
    if !parsed.local.iter().any(|item| {
        item["CheckDepInfo"]["dep_info"]
            .as_str()
            .is_some_and(|path| Path::new(path) == relative)
    }) || !std::fs::symlink_metadata(expected).is_ok_and(|metadata| metadata.is_file())
    {
        return Err(unrecognized(fingerprint));
    }
    Ok(parsed
        .deps
        .into_iter()
        .map(|(_, _, _, digest)| digest)
        .collect())
}

/// Whether Cargo checks the unit's inputs by checksum. Such a unit stays
/// fresh when an input's modification time moves on with its content.
fn checksummed(unit: &Unit) -> Result<bool, Refusal> {
    let fingerprint = &unit.fingerprint;
    let parsed: Fingerprint =
        serde_json::from_str(&read_text(fingerprint)?).map_err(|_| unrecognized(fingerprint))?;
    let mut checksum = false;
    for item in &parsed.local {
        match &item["CheckDepInfo"]["checksum"] {
            Value::Bool(value) => checksum |= *value,
            Value::Null => {}
            _ => return Err(unrecognized(fingerprint)),
        }
    }
    Ok(checksum)
}

/// How a workspace member's unit relates to the run that just finished.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Freshness {
    /// Cargo would find the unit fresh, so its dep-info describes the
    /// current sources. It may or may not have been part of the run.
    Fresh,
    /// An input is absent or newer than the unit's own invocation, before the
    /// run started. Cargo rebuilds such a unit, so the run did not use it.
    Stale,
}

/// The kept target's units, indexed by Cargo's fingerprint identity.
struct Graph<'a> {
    target: &'a Path,
    units: BTreeMap<PathBuf, Unit>,
    identities: BTreeMap<u64, Vec<PathBuf>>,
}

impl Graph<'_> {
    /// The unique unit Cargo's fingerprint names, `None` when it has none.
    fn dependency(&self, digest: u64, unit: &Unit) -> Result<Option<&PathBuf>, Refusal> {
        match self.identities.get(&digest).map(Vec::as_slice) {
            None => Ok(None),
            Some([dependency]) => Ok(Some(dependency)),
            Some(_) => Err(Refusal::Ineligible(format!(
                "ambiguous Cargo dependency {digest:016x} named by {}",
                unit.fingerprint.display()
            ))),
        }
    }

    fn unit(&self, path: &Path) -> Result<&Unit, Refusal> {
        self.units.get(path).ok_or_else(|| unrecognized(path))
    }

    /// Add `root` and everything it depends on to `selected`. A missing or
    /// ambiguous reachable fingerprint cannot establish currentness.
    fn require(
        &self,
        root: PathBuf,
        selected: &mut BTreeMap<PathBuf, SystemTime>,
    ) -> Result<(), Refusal> {
        let mut pending = vec![root];
        while let Some(path) = pending.pop() {
            if selected.contains_key(&path) {
                continue;
            }
            let unit = self.unit(&path)?;
            for digest in dependencies(self.target, unit)? {
                let dependency = self.dependency(digest, unit)?.ok_or_else(|| {
                    Refusal::Ineligible(format!(
                        "missing Cargo dependency {digest:016x} named by {}",
                        unit.fingerprint.display()
                    ))
                })?;
                pending.push(dependency.clone());
            }
            selected.insert(path, unit.observed);
        }
        Ok(())
    }

    /// Whether the unit at `path` and everything it depends on is fresh. A
    /// unit with a stale or missing dependency was not part of the run,
    /// because every unit of the run has its dependencies' fingerprints.
    fn fresh(
        &self,
        path: &Path,
        classify: &mut dyn FnMut(&Path, SystemTime, bool) -> Result<Freshness, Refusal>,
        memo: &mut BTreeMap<PathBuf, Option<Freshness>>,
    ) -> Result<Freshness, Refusal> {
        match memo.get(path) {
            Some(Some(known)) => return Ok(*known),
            Some(None) => return Err(unrecognized(path)),
            None => {}
        }
        memo.insert(path.to_path_buf(), None);
        let unit = self.unit(path)?;
        let mut freshness = classify(path, unit.observed, checksummed(unit)?)?;
        if freshness == Freshness::Fresh {
            for digest in dependencies(self.target, unit)? {
                let dependency = match self.dependency(digest, unit)? {
                    Some(dependency) => self.fresh(dependency, classify, memo)?,
                    None => Freshness::Stale,
                };
                if dependency == Freshness::Stale {
                    freshness = Freshness::Stale;
                    break;
                }
            }
        }
        memo.insert(path.to_path_buf(), Some(freshness));
        Ok(freshness)
    }
}

/// The package build directory name of a unit in the pinned layout
/// (`build/<package>/<hash>/out/<crate>.d`).
fn package_directory(dep_info: &Path) -> Option<&str> {
    dep_info.ancestors().nth(3)?.file_name()?.to_str()
}

fn member(members: &BTreeSet<String>, dep_info: &Path) -> bool {
    package_directory(dep_info).is_some_and(|name| members.contains(name))
}

/// The units whose dep-info binds the run: the exact transitive graph of
/// every observed harness root, and every fresh unit of a workspace member
/// with its graph. Stock Kani compiles every library and binary target of
/// each verified package whether or not it holds a selected harness, so a
/// harness-less target's sources are as much an input as the harnesses'.
/// Which members and targets a request compiles is not recomputed here: a
/// member unit Cargo would find fresh is bound whether or not the run used
/// it, and only a unit the run cannot have used (`classify` finds it
/// [`Freshness::Stale`]) is left out.
pub(super) fn reachable(
    target: &Path,
    dep_infos: Vec<PathBuf>,
    roots: BTreeSet<PathBuf>,
    members: &BTreeSet<String>,
    classify: &mut dyn FnMut(&Path, SystemTime, bool) -> Result<Freshness, Refusal>,
) -> Result<BTreeMap<PathBuf, SystemTime>, Refusal> {
    let mut graph = Graph {
        target,
        units: BTreeMap::new(),
        identities: BTreeMap::new(),
    };
    for dep_info in dep_infos {
        if let Some(unit) = entry(&dep_info)? {
            graph
                .identities
                .entry(unit.digest)
                .or_default()
                .push(dep_info.clone());
            graph.units.insert(dep_info, unit);
        }
    }
    let mut selected = BTreeMap::new();
    for root in roots {
        // The member units below are found by their package's build
        // directory. A harness unit outside them means the layout is not the
        // one this reads, so the member units cannot be found either.
        if !member(members, &root) {
            return Err(Refusal::Ineligible(format!(
                "the harness unit {} is not in a workspace member's build directory",
                root.display()
            )));
        }
        graph.require(root, &mut selected)?;
    }
    let candidates: Vec<PathBuf> = graph
        .units
        .keys()
        .filter(|path| member(members, path) && !selected.contains_key(*path))
        .cloned()
        .collect();
    let mut memo = BTreeMap::new();
    for candidate in candidates {
        if graph.fresh(&candidate, classify, &mut memo)? == Freshness::Fresh {
            graph.require(candidate, &mut selected)?;
        }
    }
    Ok(selected)
}
