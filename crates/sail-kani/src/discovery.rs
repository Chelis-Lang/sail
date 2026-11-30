//! Harness discovery from the codegen's own `kani-metadata.json` files.
//!
//! `cargo kani list` in 0.68.0 refuses Cargo arguments and ignores project
//! metadata flags (S2), so it cannot enumerate harnesses. The compiler writes
//! one `<crate>-<hash>.kani-metadata.json` beside each crate's GOTO files,
//! listing every proof harness with the attributes the export omits.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;

pub use crate::{Attributes, HarnessId, Stub};
use crate::{Error, refuse};

const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_DIRECTORY_ENTRIES: usize = 200_000;

fn text_list(value: &Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|item| {
            item.as_str()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
        })
        .collect()
}

fn stubs(value: &Value) -> Option<Vec<Stub>> {
    value
        .as_array()?
        .iter()
        .map(|stub| {
            Some(Stub {
                original: stub["original"]
                    .as_str()
                    .filter(|t| !t.is_empty())?
                    .to_owned(),
                replacement: stub["replacement"]
                    .as_str()
                    .filter(|t| !t.is_empty())?
                    .to_owned(),
            })
        })
        .collect()
}

/// Every proof harness the codegen of this run recorded, by exact name and
/// crate.
#[derive(Debug, Default, Serialize)]
pub struct Discovered {
    /// Harnesses with their codegen attributes. Reports carry each harness's
    /// attributes with the harness, so this map is not serialized.
    #[serde(skip)]
    pub harnesses: BTreeMap<HarnessId, Attributes>,
    /// The metadata files they came from.
    pub files: Vec<PathBuf>,
}

fn read(path: &Path) -> Result<Value, Error> {
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|error| refuse(error.to_string()))?;
    let file = std::fs::File::from(fd);
    let metadata = file.metadata().map_err(|error| refuse(error.to_string()))?;
    if !metadata.is_file() || metadata.len() > MAX_METADATA_BYTES {
        return Err(refuse("unsupported or excessive codegen metadata"));
    }
    let mut bytes = Vec::new();
    file.take(MAX_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| refuse(error.to_string()))?;
    crate::strict_json::parse(&bytes)
}

/// Kani calls the linked and instrumented GOTO model `.out`, while the
/// compiler metadata often names the precursor `.symtab.out`.
pub(crate) fn instrumented(goto_file: &Path) -> PathBuf {
    let text = goto_file.to_string_lossy();
    text.strip_suffix(".symtab.out").map_or_else(
        || goto_file.to_path_buf(),
        |stem| PathBuf::from(format!("{stem}.out")),
    )
}

/// Find one matching codegen record before CBMC runs. Missing, malformed
/// or ambiguous metadata leaves the driver's original choice in effect.
pub(crate) fn is_unpinned(goto: &Path, deadline: Instant) -> bool {
    fn find(goto: &Path, deadline: Instant) -> Option<bool> {
        let name = goto.file_name()?.to_str()?;
        let mut unpinned = None;
        for (index, entry) in std::fs::read_dir(goto.parent()?).ok()?.enumerate() {
            if index >= MAX_DIRECTORY_ENTRIES || Instant::now() >= deadline {
                return None;
            }
            let path = entry.ok()?.path();
            if !path.file_name()?.to_str()?.ends_with(".kani-metadata.json") {
                continue;
            }
            let document = read(&path).ok()?;
            for harness in document["proof_harnesses"].as_array()? {
                let Some(file) = harness["goto_file"].as_str() else {
                    continue;
                };
                if instrumented(Path::new(file)).file_name()?.to_str()? == name {
                    if unpinned.is_some() {
                        return None;
                    }
                    unpinned = Some(harness.get("attributes")?.get("solver")?.is_null());
                }
            }
        }
        unpinned
    }
    find(goto, deadline) == Some(true) && Instant::now() < deadline
}

/// Discover the harnesses of one run from the metadata files beside the GOTO
/// files its export names. Only files under `target` are read. A metadata
/// file belongs to this run when one of its harnesses has a GOTO path the
/// export names; stale files of earlier builds in the same directory carry
/// other paths and are ignored.
///
/// With `complete`, every harness in those files must be one the export
/// reports, so a run over all harnesses cannot silently drop one.
///
/// # Errors
/// `SAIL6313` when a GOTO path lies outside the target, a harness has no
/// metadata or two records, or the inventories disagree.
pub fn discover(
    target: &Path,
    goto_files: &BTreeMap<HarnessId, String>,
    complete: bool,
) -> Result<Discovered, Error> {
    let target = target
        .canonicalize()
        .map_err(|error| discovery(error.to_string()))?;
    let mut directories = BTreeSet::new();
    let mut wanted = BTreeMap::new();
    for (harness, goto) in goto_files {
        let path = PathBuf::from(goto);
        let directory = path
            .parent()
            .ok_or_else(|| discovery("GOTO path has no directory"))?
            .canonicalize()
            .map_err(|error| discovery(error.to_string()))?;
        if !directory.starts_with(&target) {
            return Err(discovery("GOTO path lies outside the kept target"));
        }
        let goto = directory.join(
            path.file_name()
                .ok_or_else(|| discovery("GOTO path has no name"))?,
        );
        directories.insert(directory);
        wanted.insert(goto, harness);
    }
    let mut found = Discovered::default();
    for directory in directories {
        let mut entries = 0_usize;
        for entry in std::fs::read_dir(&directory).map_err(|error| discovery(error.to_string()))? {
            entries += 1;
            if entries > MAX_DIRECTORY_ENTRIES {
                return Err(discovery("codegen directory exceeds its entry bound"));
            }
            let path = entry.map_err(|error| discovery(error.to_string()))?.path();
            if !path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".kani-metadata.json"))
            {
                continue;
            }
            let document = read(&path).map_err(|error| discovery(error.to_string()))?;
            admit(&mut found, &wanted, &directory, path, &document)?;
        }
    }
    finish(found, goto_files, complete)
}

/// Discover a replayed run's harnesses from the metadata documents its
/// receipt kept, by their original paths (ADR 0189), with the same rules as
/// [`discover`].
///
/// # Errors
/// `SAIL6313` when a document is malformed, a harness has no metadata or two
/// records, or the inventories disagree.
pub fn discover_recorded(
    recorded: &[(PathBuf, Vec<u8>)],
    goto_files: &BTreeMap<HarnessId, String>,
    complete: bool,
) -> Result<Discovered, Error> {
    let mut wanted = BTreeMap::new();
    for (harness, goto) in goto_files {
        let path = PathBuf::from(goto);
        let directory = path
            .parent()
            .ok_or_else(|| discovery("GOTO path has no directory"))?;
        let directory = directory
            .canonicalize()
            .unwrap_or_else(|_| directory.to_path_buf());
        let goto = directory.join(
            path.file_name()
                .ok_or_else(|| discovery("GOTO path has no name"))?,
        );
        wanted.insert(goto, harness);
    }
    let mut found = Discovered::default();
    for (path, bytes) in recorded {
        let directory = path
            .parent()
            .ok_or_else(|| discovery("recorded metadata has no directory"))?;
        let document =
            crate::strict_json::parse(bytes).map_err(|error| discovery(error.to_string()))?;
        admit(&mut found, &wanted, directory, path.clone(), &document)?;
    }
    finish(found, goto_files, complete)
}

/// Add one metadata document's harnesses when it belongs to this run.
fn admit(
    found: &mut Discovered,
    wanted: &BTreeMap<PathBuf, &HarnessId>,
    directory: &Path,
    path: PathBuf,
    document: &Value,
) -> Result<(), Error> {
    let harnesses = document["proof_harnesses"]
        .as_array()
        .ok_or_else(|| discovery("codegen metadata lacks proof harnesses"))?;
    let ours = harnesses.iter().any(|harness| {
        harness["goto_file"]
            .as_str()
            .is_some_and(|goto| wanted.contains_key(&directory.join(goto_name(goto))))
    });
    if !ours {
        return Ok(());
    }
    for harness in harnesses {
        let name = harness["pretty_name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .ok_or_else(|| discovery("codegen harness lacks its name"))?;
        // Kani records the crate on each harness and on the document.
        let crate_name = harness["crate_name"]
            .as_str()
            .or_else(|| document["crate_name"].as_str())
            .filter(|name| !name.is_empty())
            .ok_or_else(|| discovery("codegen harness lacks its crate"))?;
        let attributes = &harness["attributes"];
        let unwind = &attributes["unwind_value"];
        let record = Attributes {
            unwind: if unwind.is_null() {
                None
            } else {
                Some(
                    unwind
                        .as_u64()
                        .ok_or_else(|| discovery("codegen unwind value is not a count"))?,
                )
            },
            solver: Some(attributes["solver"].clone()).filter(|value| !value.is_null()),
            stubs: stubs(&attributes["stubs"])
                .ok_or_else(|| discovery("codegen stubs are malformed"))?,
            verified_stubs: text_list(&attributes["verified_stubs"])
                .ok_or_else(|| discovery("codegen verified stubs are malformed"))?,
        };
        let id = HarnessId {
            name: name.to_owned(),
            crate_name: crate_name.to_owned(),
        };
        if found.harnesses.insert(id, record).is_some() {
            return Err(discovery("a harness has two codegen records"));
        }
    }
    found.files.push(path);
    Ok(())
}

fn finish(
    found: Discovered,
    goto_files: &BTreeMap<HarnessId, String>,
    complete: bool,
) -> Result<Discovered, Error> {
    let reported: BTreeSet<&HarnessId> = goto_files.keys().collect();
    let discovered: BTreeSet<&HarnessId> = found.harnesses.keys().collect();
    if !reported.is_subset(&discovered) {
        return Err(discovery("a reported harness has no codegen metadata"));
    }
    if complete && reported != discovered {
        return Err(discovery(
            "codegen metadata lists a harness the run did not report",
        ));
    }
    Ok(found)
}

fn goto_name(goto: &str) -> &str {
    goto.rsplit('/').next().unwrap_or(goto)
}

fn discovery(reason: impl std::fmt::Display) -> Error {
    refuse(format!("SAIL6313: harness discovery: {reason}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::DirBuilderExt as _;

    fn id(crate_name: &str, name: &str) -> HarnessId {
        HarnessId {
            name: name.into(),
            crate_name: crate_name.into(),
        }
    }

    fn deps(label: &str) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!(
            "sail-kani-discovery-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let deps = root.join("kani/x86_64-unknown-linux-gnu/debug/deps");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&deps)?;
        Ok((root, deps))
    }

    #[test]
    fn metadata_of_this_run_lists_every_harness_and_stale_files_are_ignored()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, deps) = deps("stale")?;
        let goto = |hash: &str, name: &str| format!("{}/pilot-{hash}__{name}.out", deps.display());
        let record = |hash: &str, name: &str, unwind: Option<u64>| {
            json!({"pretty_name": name, "crate_name": "pilot", "goto_file": goto(hash, name),
                "attributes": {"unwind_value": unwind, "solver": null, "stubs": [], "verified_stubs": []}})
        };
        std::fs::write(
            deps.join("pilot-a.kani-metadata.json"),
            serde_json::to_vec(&json!({"proof_harnesses": [
                record("a", "h::one", Some(6)), record("a", "h::two", None)]}))?,
        )?;
        std::fs::write(
            deps.join("pilot-old.kani-metadata.json"),
            serde_json::to_vec(&json!({"proof_harnesses": [record("old", "h::gone", None)]}))?,
        )?;
        let both = BTreeMap::from([
            (id("pilot", "h::one"), goto("a", "h::one")),
            (id("pilot", "h::two"), goto("a", "h::two")),
        ]);
        let found = discover(&root, &both, true)?;
        assert_eq!(found.harnesses.len(), 2);
        assert_eq!(found.harnesses[&id("pilot", "h::one")].unwind, Some(6));
        assert_eq!(found.files.len(), 1);
        let one = BTreeMap::from([(id("pilot", "h::one"), goto("a", "h::one"))]);
        assert!(discover(&root, &one, true).is_err());
        assert!(discover(&root, &one, false).is_ok());
        let outside = BTreeMap::from([(id("pilot", "h::one"), "/tmp/elsewhere/x.out".to_owned())]);
        assert!(discover(&root, &outside, false).is_err());
        // The same name in another crate is another harness.
        let elsewhere = BTreeMap::from([(id("other", "h::one"), goto("a", "h::one"))]);
        assert!(discover(&root, &elsewhere, false).is_err());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    /// Two workspace crates that each define `proofs::check` write their
    /// metadata beside each other; each harness keeps its own attributes.
    #[test]
    fn same_named_harnesses_of_two_crates_are_two_harnesses()
    -> Result<(), Box<dyn std::error::Error>> {
        let (root, deps) = deps("crates")?;
        let goto = |krate: &str| format!("{}/{krate}-0000__proofs__check.out", deps.display());
        for (krate, unwind, per_harness) in [("alpha", 3, true), ("beta", 7, false)] {
            // Kani records the crate on each harness and on the document;
            // either one names it.
            let mut harness = json!({"pretty_name": "proofs::check", "goto_file": goto(krate),
                "attributes": {"unwind_value": unwind, "solver": null, "stubs": [], "verified_stubs": []}});
            if per_harness {
                harness["crate_name"] = json!(krate);
            }
            std::fs::write(
                deps.join(format!("{krate}-0000.kani-metadata.json")),
                serde_json::to_vec(&json!({"crate_name": krate, "proof_harnesses": [harness]}))?,
            )?;
        }
        let both = BTreeMap::from([
            (id("alpha", "proofs::check"), goto("alpha")),
            (id("beta", "proofs::check"), goto("beta")),
        ]);
        let found = discover(&root, &both, true)?;
        assert_eq!(found.harnesses.len(), 2);
        assert_eq!(
            found.harnesses[&id("alpha", "proofs::check")].unwind,
            Some(3)
        );
        assert_eq!(
            found.harnesses[&id("beta", "proofs::check")].unwind,
            Some(7)
        );
        // A run over one crate's harness reads only that crate's metadata.
        let alpha = BTreeMap::from([(id("alpha", "proofs::check"), goto("alpha"))]);
        let found = discover(&root, &alpha, true)?;
        assert_eq!(found.harnesses.len(), 1);
        assert_eq!(found.files.len(), 1);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
