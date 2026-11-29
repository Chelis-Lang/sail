//! Per-harness, per-check comparison and the verdict rules (ADR 0181).
#![allow(
    clippy::many_single_char_names,
    reason = "each function compares a left and a right run; a/b and x/y name the two sides"
)]
use std::collections::{BTreeMap, BTreeSet};

use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use super::record::{Arm, Claim, KaniRunRecord};

/// Every field allowed to differ between two runs, each named individually,
/// with where the variation comes from. A named field may differ only in the
/// way its rule states (a finite nonnegative number, a timestamp, or the same
/// path below each run's own directory), and only once two direct runs of the
/// same project have been seen to differ on it ([`witness`]). The first eleven
/// are ADR 0156's export fields.
pub const VARIANCE: &[(&str, &str)] = &[
    ("export:metadata.timestamp", "wall-clock time of the run"),
    (
        "export:verification_results.summary.duration_ms",
        "wall time",
    ),
    (
        "export:verification_results.results[].duration_ms",
        "wall time",
    ),
    (
        "export:cbmc[].cbmc_stats.runtime_convert_ssa_s",
        "CBMC timing",
    ),
    (
        "export:cbmc[].cbmc_stats.runtime_decision_procedure_s",
        "CBMC timing",
    ),
    (
        "export:cbmc[].cbmc_stats.runtime_post_process_s",
        "CBMC timing",
    ),
    (
        "export:cbmc[].cbmc_stats.runtime_postprocess_equation_s",
        "CBMC timing",
    ),
    ("export:cbmc[].cbmc_stats.runtime_solver_s", "CBMC timing"),
    ("export:cbmc[].cbmc_stats.runtime_symex_s", "CBMC timing"),
    (
        "export:project.output_dir",
        "below each run's own target directory",
    ),
    (
        "export:harness_metadata[].goto_file",
        "below each run's own target directory",
    ),
    ("stream:Runtime Symex", "CBMC timing line"),
    ("stream:Runtime Postprocess Equation", "CBMC timing line"),
    ("stream:Runtime Convert SSA", "CBMC timing line"),
    ("stream:Runtime Post-process", "CBMC timing line"),
    ("stream:Runtime Solver", "CBMC timing line"),
    ("stream:Runtime decision procedure", "CBMC timing line"),
    ("stream:Verification Time", "Kani timing line"),
    ("stream:Cargo Finished", "Cargo's build-time line"),
    (
        "stream:Cargo Compiling order",
        "order and interleaving of Cargo's `Compiling` lines (parallel build scheduling); compared as a multiset",
    ),
    (
        "stream:Reading GOTO program",
        "path below each run's own target directory",
    ),
    (
        "check:vtable-size description",
        "rustc table indices (`id: N`) printed in the vtable-size sanity check (S3 cause 2)",
    ),
    (
        "fork:stage path",
        "the stock oracle's stage directory against Sail's fork stage, mapped to one token in every compared string",
    ),
    (
        "fork:check order",
        "the order in which Kani lists checks, and so their export ids and printed numbers: the fork writes the GOTO symbol table sorted by name (ADR 0187); every check is matched to one with identical fields",
    ),
    (
        "fork:build directory hash",
        "Cargo's build-directory hash for the harness crate, which covers the compiler: stock's and the fork's `kani-compiler` differ",
    ),
    (
        "stream:build diagnostics order",
        "order of the compiler diagnostics Cargo's parallel build prints before Kani checks a harness; compared as a multiset",
    ),
    (
        "sail:kept-target build",
        "Cargo build output Sail's warm kept target (ADR 0186) omits: `Compiling` lines and compiler diagnostics of crates a fresh direct build compiles; only omission is admitted",
    ),
    (
        "fork:solver rounds",
        "the number and sizes of CBMC's solver rounds, which follow the order in which it decides properties; the checks they decide stay compared",
    ),
    (
        "sail:integrity supervision",
        "Sail's supervisor links first on the driver's `PATH` (`<capture>/supervision/bin`) and its two variables, the run's supervision directory and the stage's `bin` (ADR 0182); only those exact entries are removed from Sail's environment",
    ),
    (
        "fork:vtable-size description",
        "the one admitted stock-versus-fork text difference (ADR 0187): stock prints the vtable-size check's MIR type with `Debug`, the fork with `Display`; status, location and property stay compared",
    ),
];

/// The token both sides' Kani stage paths become when stock (the oracle) is
/// compared with Sail's fork bundle at another path.
pub const STAGE_TOKEN: &str = "<kani-stage>";

/// Whether `a` and `b` ran from different stages: stock against the fork.
fn across_stages(a: &KaniRunRecord, b: &KaniRunRecord) -> bool {
    a.stage != b.stage && !a.stage.as_os_str().is_empty() && !b.stage.as_os_str().is_empty()
}

/// Every string in `value`, rewritten by `text`.
fn walk(value: &mut Value, text: &dyn Fn(&str) -> String) {
    match value {
        Value::String(string) => *string = text(string),
        Value::Array(items) => items.iter_mut().for_each(|item| walk(item, text)),
        Value::Object(map) => map.values_mut().for_each(|item| walk(item, text)),
        _ => {}
    }
}

/// `record` with its stage path replaced by [`STAGE_TOKEN`] everywhere.
fn staged(record: &KaniRunRecord) -> KaniRunRecord {
    let Some(stage) = record.stage.to_str().filter(|stage| stage.len() > 1) else {
        return record.clone();
    };
    let hashes = build_hashes(record);
    // Kani prints locations relative to the package directory, its working
    // directory, as well as absolute.
    let package = record
        .argv
        .windows(2)
        .find(|pair| pair[0] == "--manifest-path")
        .and_then(|pair| Path::new(&pair[1]).parent().map(Path::to_path_buf));
    let from_package = package.and_then(|package| relative_path(&package, &record.stage));
    let text = |value: &str| {
        let mut value = value.replace(stage, STAGE_TOKEN);
        if let Some(from_package) = &from_package {
            value = value.replace(from_package.as_str(), STAGE_TOKEN);
        }
        for hash in &hashes {
            value = value.replace(hash.as_str(), "<build-hash>");
        }
        value
    };
    let mut out = record.clone();
    out.argv = out.argv.iter().map(|value| text(value)).collect();
    out.environment = out
        .environment
        .iter()
        .map(|(key, value)| (key.clone(), text(value)))
        .collect();
    out.stdout = text(&out.stdout);
    out.stderr = text(&out.stderr);
    if let Some(export) = out.export.as_mut() {
        walk(export, &text);
    }
    out
}

/// `to` written relative to the directory `from` (`../../x/y`), both absolute.
pub(super) fn relative_path(from: &Path, to: &Path) -> Option<String> {
    let (from, to): (Vec<_>, Vec<_>) = (from.components().collect(), to.components().collect());
    let common = from.iter().zip(&to).take_while(|(x, y)| x == y).count();
    if common == 0 || common == to.len() {
        return None;
    }
    let mut parts = vec![".."; from.len() - common];
    let rest: Vec<&str> = to[common..]
        .iter()
        .map(|part| part.as_os_str().to_str())
        .collect::<Option<_>>()?;
    parts.extend(rest);
    Some(parts.join("/"))
}

/// The 16-hex Cargo build-directory hashes in `record`'s GOTO file paths and
/// project output directory (`…/build/<package>/<hash>/out…`).
fn build_hashes(record: &KaniRunRecord) -> BTreeSet<String> {
    let mut found = BTreeSet::new();
    let export = record.export.as_ref();
    let files = export
        .and_then(|e| e["harness_metadata"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|h| h["goto_file"].as_str())
        .chain(export.and_then(|e| e["project"]["output_dir"].as_str()));
    for file in files {
        let parts: Vec<&str> = file.split('/').collect();
        for window in parts.windows(4) {
            if window[0] == "build"
                && window[3] == "out"
                && window[2].len() == 16
                && window[2].bytes().all(|b| b.is_ascii_hexdigit())
            {
                found.insert(window[2].to_owned());
            }
        }
    }
    found
}

/// The comparison key of a check across stages: every field but the
/// position-assigned `id`, with the vtable-size description cut at its
/// admitted difference.
pub(super) fn check_key(check: &Value) -> String {
    let mut check = check.clone();
    if let Some(map) = check.as_object_mut() {
        map.remove("id");
        if let Some(Value::String(text)) = map.get_mut("description")
            && let Some(at) = text.find(VTABLE_CHECK)
        {
            text.truncate(at);
        }
    }
    check.to_string()
}

/// The text of each `Check N: …` block of a regular-output `RESULTS:` section,
/// without its number, and where the section starts and ends.
fn result_blocks(stdout: &str) -> Option<(usize, usize, Vec<String>)> {
    let start = stdout.find("\nRESULTS:\n")? + "\nRESULTS:\n".len();
    let end = start + stdout[start..].find("\nSUMMARY:\n")? + 1;
    let mut blocks: Vec<String> = Vec::new();
    for line in stdout[start..end].split_inclusive('\n') {
        let numbered = line
            .strip_prefix("Check ")
            .and_then(|rest| rest.split_once(": "))
            .filter(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
        match (numbered, blocks.last_mut()) {
            (Some((_, rest)), _) => blocks.push(rest.to_owned()),
            (None, Some(block)) => block.push_str(line),
            (None, None) => return None,
        }
    }
    Some((start, end, blocks))
}

/// The `Failed Checks: …` entries of the `SUMMARY:` section (each with the
/// lines after it), in Kani's check order, and where they start and end.
fn failed_entries(stdout: &str) -> Option<(usize, usize, Vec<String>)> {
    let summary = stdout.find("\nSUMMARY:\n")?;
    let start = summary + stdout[summary..].find("\nFailed Checks: ")? + 1;
    let end = start + stdout[start..].find("\n\n")? + 1;
    let mut entries: Vec<String> = Vec::new();
    for line in stdout[start..end].split_inclusive('\n') {
        match entries.last_mut() {
            Some(entry) if !line.starts_with("Failed Checks: ") => entry.push_str(line),
            _ => entries.push(line.to_owned()),
        }
    }
    Some((start, end, entries))
}

fn block_key(block: &str) -> String {
    block
        .split_inclusive('\n')
        .map(|line| match line.find(VTABLE_CHECK) {
            Some(at) if line.starts_with("\t - Description: ") => &line[..at],
            _ => line,
        })
        .collect()
}

/// The permutation taking `ours` into the order of `theirs` by key, when one
/// list is a rearrangement of the other.
fn permutation<T>(theirs: &[T], ours: &[T], key: impl Fn(&T) -> String) -> Option<Vec<usize>> {
    if theirs.len() != ours.len() {
        return None;
    }
    let mut free: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, item) in ours.iter().enumerate().rev() {
        free.entry(key(item)).or_default().push(index);
    }
    theirs
        .iter()
        .map(|item| free.get_mut(&key(item))?.pop())
        .collect()
}

/// Reorders `b`'s checks and printed check blocks into `a`'s order, renumbered
/// as `a` numbers them, when each is a rearrangement of `a`'s. Returns whether
/// anything moved. Fields are compared afterwards as usual.
fn align(a: &KaniRunRecord, b: &mut KaniRunRecord) -> bool {
    let mut moved = false;
    if let (Some(x), Some(y)) = (a.export.as_ref(), b.export.as_mut()) {
        let theirs = x["verification_results"]["results"].as_array();
        let ours = y["verification_results"]["results"].as_array_mut();
        if let (Some(theirs), Some(ours)) = (theirs, ours)
            && theirs.len() == ours.len()
        {
            for (t, o) in theirs.iter().zip(ours.iter_mut()) {
                let (Some(tc), Some(oc)) = (t["checks"].as_array(), o["checks"].as_array()) else {
                    continue;
                };
                let Some(order) = permutation(tc, oc, check_key) else {
                    continue;
                };
                let reordered: Vec<Value> = order
                    .iter()
                    .zip(tc)
                    .map(|(&index, theirs)| {
                        let mut check = oc[index].clone();
                        check["id"] = theirs["id"].clone();
                        check
                    })
                    .collect();
                moved |= order.iter().enumerate().any(|(i, &j)| i != j);
                o["checks"] = Value::Array(reordered);
            }
        }
    }
    if let (Some((_, _, theirs)), Some((start, end, ours))) =
        (result_blocks(&a.stdout), result_blocks(&b.stdout))
        && let Some(order) = permutation(&theirs, &ours, |block| block_key(block))
    {
        let mut text = String::new();
        for (n, &index) in order.iter().enumerate() {
            text.push_str("Check ");
            text.push_str(&(n + 1).to_string());
            text.push_str(": ");
            text.push_str(&ours[index]);
        }
        moved |= order.iter().enumerate().any(|(i, &j)| i != j);
        b.stdout.replace_range(start..end, &text);
    }
    if let (Some((_, _, theirs)), Some((start, end, ours))) =
        (failed_entries(&a.stdout), failed_entries(&b.stdout))
        && let Some(order) = permutation(&theirs, &ours, Clone::clone)
    {
        let text: String = order.iter().map(|&index| ours[index].as_str()).collect();
        moved |= order.iter().enumerate().any(|(i, &j)| i != j);
        b.stdout.replace_range(start..end, &text);
    }
    moved
}

const VTABLE_CHECK: &str = "Correct CBMC vtable size";

/// A line of one CBMC solver round in its regular output.
fn solver_round(line: &str) -> bool {
    let line = line.trim_end_matches('\n');
    // CBMC's built-in solvers, then an external one (Kissat).
    matches!(
        line,
        "Running propositional reduction" | "Writing temporary CNF" | "Invoking SAT solver"
    ) || line.starts_with("Solving with ")
        || line.starts_with("Solver returned code: ")
        || line.starts_with("result:")
        || line.starts_with("SAT checker: instance is ")
        || line.starts_with("Runtime Solver: ")
        || line.starts_with("Runtime decision procedure: ")
        || line
            .strip_suffix(" clauses")
            .and_then(|rest| rest.split_once(" variables, "))
            .is_some_and(|(v, k)| {
                [v, k]
                    .iter()
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
}

/// The admitted stock-versus-fork description: both sides are the vtable
/// sanity check.
fn fork_vtable(x: &str, y: &str) -> bool {
    match (x.find(VTABLE_CHECK), y.find(VTABLE_CHECK)) {
        (Some(p), Some(q)) => x[..p] == y[..q],
        _ => false,
    }
}

const RUNTIME_LABELS: &[&str] = &[
    "Symex",
    "Postprocess Equation",
    "Convert SSA",
    "Post-process",
    "Solver",
    "decision procedure",
];

const CHECK_FIELDS: &[&str] = &[
    "id",
    "function",
    "category",
    "description",
    "location",
    "status",
];
const MAX_LISTED: usize = 20;

/// What differed between two runs of one harness.
#[derive(Debug, Clone, Default, Serialize)]
pub struct KaniComparison {
    /// Differences outside [`VARIANCE`], one line each (the first
    /// `MAX_LISTED` per section, then a count).
    pub differences: Vec<String>,
    /// Named fields that differed, with how many values.
    pub variances: BTreeMap<String, usize>,
    /// Checks compared.
    pub checks: usize,
}

impl KaniComparison {
    /// No difference outside the named fields.
    #[must_use]
    pub fn clean(&self) -> bool {
        self.differences.is_empty()
    }
    fn vary(&mut self, name: &str) {
        *self.variances.entry(name.to_owned()).or_insert(0) += 1;
    }
}

/// The outcome for one harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum KaniVerdict {
    /// Sail's claim and every compared field match a direct run.
    Same,
    /// The direct runs differ outside the named fields and Sail matches one
    /// of them. Reported, not counted as a Sail difference.
    Unstable,
    /// At least one difference.
    Different,
    /// Sail made no claim where direct Kani made one: a downgrade, never a
    /// wrong answer, counted on its own and never as `same`.
    NoClaim,
    /// A direct run could not run (not a conformance result).
    InfraError,
}

/// One harness's records and verdict.
#[derive(Debug, Clone, Serialize)]
pub struct HarnessResult {
    /// Corpus project.
    pub project: String,
    /// Harness.
    pub harness: String,
    /// Verdict.
    pub verdict: KaniVerdict,
    /// The direct claim (first direct run).
    pub direct: Claim,
    /// Sail's claim.
    pub sail: Claim,
    /// Direct run 1 against direct run 2.
    pub direct_pair: KaniComparison,
    /// Sail against each direct run, in order, as far as needed.
    pub sail_against: Vec<KaniComparison>,
    /// Why the verdict is not `same`, in words.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// Compares run `b` with run `a` of the same harness.
#[must_use]
pub fn compare(a: &KaniRunRecord, b: &KaniRunRecord) -> KaniComparison {
    let (a, a_supervised) = unsupervised(a);
    let (b, b_supervised) = unsupervised(b);
    let (a, b) = (&a, &b);
    let fork = across_stages(a, b);
    let (mut x, mut y) = if fork {
        (staged(a), staged(b))
    } else {
        (a.clone(), b.clone())
    };
    let moved = fork && align(&x, &mut y);
    let mapped = match (x.arm, y.arm) {
        (Arm::Sail, Arm::Direct) => build_output(&mut y, &x, true),
        (_, arm) => build_output(&mut x, &y, arm == Arm::Sail),
    };
    let mut c = compare_within(&x, &y, fork);
    if moved {
        c.vary("fork:check order");
    }
    for name in mapped {
        c.vary(name);
    }
    if a_supervised || b_supervised {
        c.vary("sail:integrity supervision");
    }
    if fork {
        c.vary("fork:stage path");
        if [a, b].iter().any(|r| !build_hashes(r).is_empty()) {
            c.vary("fork:build directory hash");
        }
    }
    c
}

/// Sail's record without the entries its integrity supervisor adds to the
/// driver's environment (ADR 0182), and whether it had all of them: the first
/// `PATH` entry `<capture>/supervision/bin`, `SAIL_KANI_SUPERVISE` naming
/// `<capture>/supervision` and `SAIL_KANI_REAL_BIN` naming the stage's `bin`.
/// Anything else, and every direct record, is returned unchanged.
fn unsupervised(record: &KaniRunRecord) -> (KaniRunRecord, bool) {
    let mut out = record.clone();
    if record.arm != Arm::Sail {
        return (out, false);
    }
    let supervision = record.capture.join("supervision");
    let (Some(directory), Some(links), Some(real)) = (
        supervision.to_str(),
        supervision.join("bin").to_str().map(str::to_owned),
        record.stage.join("bin").to_str().map(str::to_owned),
    ) else {
        return (out, false);
    };
    let env = &record.environment;
    let path = env
        .get("PATH")
        .and_then(|path| path.strip_prefix(links.as_str())?.strip_prefix(':'));
    let matches = record.capture.is_absolute()
        && record.stage.is_absolute()
        && env
            .get(sail_kani::supervise::ENV_DIRECTORY)
            .map(String::as_str)
            == Some(directory)
        && env.get(sail_kani::supervise::ENV_REAL_BIN) == Some(&real);
    match path {
        Some(path) if matches => {
            out.environment.insert("PATH".into(), path.to_owned());
            out.environment.remove(sail_kani::supervise::ENV_DIRECTORY);
            out.environment.remove(sail_kani::supervise::ENV_REAL_BIN);
            (out, true)
        }
        _ => (out, false),
    }
}

/// Cargo's output before Kani's first `Checking harness` line, and the rest.
fn build_phase(stdout: &str) -> (&str, &str) {
    let at = stdout
        .match_indices("Checking harness ")
        .find(|(at, _)| *at == 0 || stdout.as_bytes()[at - 1] == b'\n')
        .map_or(0, |(at, _)| at);
    stdout.split_at(at)
}

/// Whether every item of `inner` is in `outer`, counting repeats.
fn sub_multiset(outer: &[String], inner: &[String]) -> bool {
    let mut free = outer.to_vec();
    inner.iter().all(|item| {
        free.iter()
            .position(|other| other == item)
            .map(|at| free.remove(at))
            .is_some()
    })
}

/// Cargo's build output: the compiler diagnostics Kani prints before its
/// first `Checking harness` line, one item per diagnostic, and the
/// `Compiling` lines of stderr. Parallel builds print both in job order, so
/// two direct runs may list them in another order (named
/// `stream:build diagnostics order`, which needs its witness).
///
/// Sail's kept target (ADR 0186) also lets Cargo skip crates a fresh direct
/// build compiles, so a warm Sail build prints only some of them, as a warm
/// `cargo kani` does. When Sail's build output is exactly such an omission,
/// `direct`'s is replaced by Sail's and everything else is compared as usual.
///
/// Returns the names of what was mapped; `sail` is false between two direct
/// runs, which may differ in order only.
fn build_output(
    direct: &mut KaniRunRecord,
    other: &KaniRunRecord,
    sail: bool,
) -> Vec<&'static str> {
    let mut mapped = Vec::new();
    // One item per compiler diagnostic, starting at its `warning`/`error`
    // line; Kani's banner lines before the first one are an item too.
    let blocks = |text: &str| -> Vec<String> {
        let mut items: Vec<String> = Vec::new();
        for line in text.split_inclusive('\n') {
            let starts = line.starts_with("warning") || line.starts_with("error");
            match items.last_mut() {
                Some(item) if !starts => item.push_str(line),
                _ => items.push(line.to_owned()),
            }
        }
        items
    };
    let (ours, rest) = build_phase(&direct.stdout);
    let (theirs, _) = build_phase(&other.stdout);
    if ours != theirs {
        let (mut p, mut q) = (blocks(ours), blocks(theirs));
        p.sort_unstable();
        q.sort_unstable();
        let replace = if p == q {
            mapped.push("stream:build diagnostics order");
            true
        } else if sail && sub_multiset(&p, &q) {
            mapped.push("sail:kept-target build");
            true
        } else {
            false
        };
        if replace {
            direct.stdout = format!("{theirs}{rest}");
        }
    }
    let compiling = |text: &str| -> Vec<String> {
        let mut lines: Vec<String> = text
            .split_inclusive('\n')
            .filter(|line| line.starts_with("   Compiling "))
            .map(str::to_owned)
            .collect();
        lines.sort_unstable();
        lines
    };
    let (mut p, q) = (compiling(&direct.stderr), compiling(&other.stderr));
    if sail && p != q {
        let mut kept = Vec::new();
        for line in &q {
            if let Some(at) = p.iter().position(|other| other == line) {
                kept.push(p.remove(at));
            }
        }
        if kept.len() == q.len() {
            // Sail's lines are a sub-multiset: drop the rest from `direct`.
            let mut drop = p;
            direct.stderr = direct
                .stderr
                .split_inclusive('\n')
                .filter(|line| match drop.iter().position(|other| other == line) {
                    Some(at) => {
                        drop.remove(at);
                        false
                    }
                    None => true,
                })
                .collect();
            if !mapped.contains(&"sail:kept-target build") {
                mapped.push("sail:kept-target build");
            }
        }
    }
    mapped
}

fn compare_within(a: &KaniRunRecord, b: &KaniRunRecord, fork: bool) -> KaniComparison {
    let mut c = KaniComparison::default();
    if a.harness != b.harness || a.unwind != b.unwind {
        c.differences.push(format!(
            "request: {}@{:?} / {}@{:?}",
            a.harness, a.unwind, b.harness, b.unwind
        ));
    }
    invocation(a, b, &mut c);
    if (a.exit, a.signal) != (b.exit, b.signal) {
        c.differences.push(format!(
            "driver exit: {:?}/{:?} / {:?}/{:?}",
            a.exit, a.signal, b.exit, b.signal
        ));
    }
    match (&a.export, &b.export) {
        (Some(x), Some(y)) => {
            let mut walk = Walk {
                a,
                b,
                c: &mut c,
                listed: 0,
            };
            walk.value(x, y, "");
            checks(a, x, y, fork, &mut c);
        }
        (None, None) => {}
        (x, y) => c
            .differences
            .push(format!("export present: {} / {}", x.is_some(), y.is_some())),
    }
    streams("stdout", a, b, &a.stdout, &b.stdout, fork, &mut c);
    streams("stderr", a, b, &a.stderr, &b.stderr, fork, &mut c);
    c
}

/// Classifies one harness from its direct runs (at least two) and Sail's run.
#[must_use]
pub fn classify(direct: &[KaniRunRecord], sail: &KaniRunRecord) -> HarnessResult {
    let mut result = HarnessResult {
        project: sail.project.clone(),
        harness: sail.harness.clone(),
        verdict: KaniVerdict::InfraError,
        direct: direct
            .first()
            .map_or(Claim::NoClaim(super::NoClaim::Refused), |d| d.claim),
        sail: sail.claim,
        direct_pair: KaniComparison::default(),
        sail_against: Vec::new(),
        notes: Vec::new(),
    };
    let [first, second, ..] = direct else {
        result.notes.push("fewer than two direct runs".into());
        return result;
    };
    if first.exit.is_none() && first.signal.is_none() {
        result.notes.push("direct run did not complete".into());
        return result;
    }
    result.direct_pair = compare(first, second);
    if first.claim != second.claim {
        result.direct_pair.differences.push(format!(
            "direct claim: {:?} / {:?}",
            first.claim, second.claim
        ));
    }
    if !sail.claim.is_claim() && first.claim.is_claim() {
        result.verdict = KaniVerdict::NoClaim;
        result.notes.push(format!(
            "Sail made no claim ({:?}): {}",
            sail.claim,
            sail.refusal.as_deref().unwrap_or("no message")
        ));
        // When the driver ran to completion under Sail, its raw output must
        // still match: an unadmitted harness is no excuse for different bytes.
        if sail.exit.is_some() {
            let raw = compare(first, sail);
            if !raw.clean() {
                result.verdict = KaniVerdict::Different;
                result.notes.push("raw driver output differs".into());
            }
            result.sail_against.push(raw);
        }
        return result;
    }
    for (index, run) in direct.iter().enumerate() {
        let mut against = compare(run, sail);
        if run.claim != sail.claim {
            against.differences.push(format!(
                "claim: direct {:?} / sail {:?}",
                run.claim, sail.claim
            ));
        }
        let clean = against.clean();
        result.sail_against.push(against);
        if clean {
            result.verdict = if index == 0 && result.direct_pair.clean() {
                KaniVerdict::Same
            } else {
                KaniVerdict::Unstable
            };
            return result;
        }
    }
    result.verdict = KaniVerdict::Different;
    result
}

/// Applies the witness rule over one project's results (every round): a named
/// field may differ against Sail only if it differed between two direct runs
/// of that project. Returns the named fields seen only against Sail; each
/// affected harness becomes `different`.
pub fn witness(results: &mut [HarnessResult]) -> BTreeSet<String> {
    let mut witnessed: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for r in results.iter() {
        witnessed
            .entry(r.project.as_str())
            .or_default()
            .extend(r.direct_pair.variances.keys().cloned());
    }
    let witnessed: BTreeMap<String, BTreeSet<String>> = witnessed
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
    let mut unwitnessed = BTreeSet::new();
    for r in results.iter_mut() {
        let seen = witnessed.get(&r.project).cloned().unwrap_or_default();
        let Some(last) = r.sail_against.last() else {
            continue;
        };
        // The stock-versus-fork mappings and Sail's kept-target omissions
        // never occur between two direct runs; ADR 0184 admits them instead.
        let missing: Vec<String> = last
            .variances
            .keys()
            .filter(|name| {
                !seen.contains(*name) && !name.starts_with("fork:") && !name.starts_with("sail:")
            })
            .cloned()
            .collect();
        if !missing.is_empty() && matches!(r.verdict, KaniVerdict::Same | KaniVerdict::Unstable) {
            r.verdict = KaniVerdict::Different;
            r.notes.push(format!(
                "named fields differ only against Sail: {}",
                missing.join(", ")
            ));
        }
        unwitnessed.extend(missing);
    }
    unwitnessed
}

/// `path` below the run's own directory: its `--target-dir` (Sail's kept
/// target, or `target` in the direct capture) as `target/…`, else the capture.
fn relative(path: &str, record: &KaniRunRecord) -> Option<String> {
    let below = |root: &str| -> Option<String> {
        let rest = path.strip_prefix(root)?.strip_prefix('/')?;
        rest.split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
            .then(|| rest.to_owned())
    };
    let target = record
        .argv
        .windows(2)
        .find(|pair| pair[0] == "--target-dir")
        .map(|pair| pair[1].as_str());
    if let Some(target) = target {
        if path == target {
            return Some("target".into());
        }
        if let Some(rest) = below(target) {
            return Some(format!("target/{rest}"));
        }
    }
    below(record.capture.to_str()?)
}

fn same_relative(x: &str, a: &KaniRunRecord, y: &str, b: &KaniRunRecord) -> bool {
    matches!((relative(x, a), relative(y, b)), (Some(p), Some(q)) if p == q)
}

fn invocation(a: &KaniRunRecord, b: &KaniRunRecord, c: &mut KaniComparison) {
    let map = |value: &str, r: &KaniRunRecord| -> String {
        relative(value, r).map_or_else(|| value.to_owned(), |rest| format!("<run>/{rest}"))
    };
    let argv = |r: &KaniRunRecord| r.argv.iter().map(|v| map(v, r)).collect::<Vec<_>>();
    if argv(a) != argv(b) {
        c.differences
            .push(format!("driver argv: {:?} / {:?}", argv(a), argv(b)));
    }
    let env = |r: &KaniRunRecord| {
        r.environment
            .iter()
            .map(|(k, v)| (k.clone(), map(v, r)))
            .collect::<BTreeMap<_, _>>()
    };
    if env(a) != env(b) {
        c.differences
            .push(format!("driver environment: {:?} / {:?}", env(a), env(b)));
    }
}

struct Walk<'a, 'c> {
    a: &'a KaniRunRecord,
    b: &'a KaniRunRecord,
    c: &'c mut KaniComparison,
    listed: usize,
}

impl Walk<'_, '_> {
    fn differ(&mut self, path: &str, x: &Value, y: &Value) {
        let name = format!("export:{path}");
        if self.allowed(&name, x, y) {
            self.c.vary(&name);
            return;
        }
        self.listed += 1;
        if self.listed <= MAX_LISTED {
            let show = |v: &Value| {
                let text = v.to_string();
                if text.len() > 160 {
                    format!("{}…", &text[..text.floor_char_boundary(160)])
                } else {
                    text
                }
            };
            self.c
                .differences
                .push(format!("export {path}: {} / {}", show(x), show(y)));
        } else if self.listed == MAX_LISTED + 1 {
            self.c.differences.push("export: more differences".into());
        }
    }

    fn allowed(&self, name: &str, x: &Value, y: &Value) -> bool {
        if !VARIANCE.iter().any(|(n, _)| *n == name) {
            return false;
        }
        let number = |v: &Value| v.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0);
        match name {
            "export:metadata.timestamp" => [x, y].iter().all(|v| {
                v.as_str().is_some_and(|s| {
                    s.len() >= 20 && s.ends_with('Z') && s.as_bytes().get(4) == Some(&b'-')
                })
            }),
            "export:project.output_dir" | "export:harness_metadata[].goto_file" => {
                matches!((x.as_str(), y.as_str()), (Some(p), Some(q)) if same_relative(p, self.a, q, self.b))
            }
            n if n.ends_with("duration_ms") => x.as_u64().is_some() && y.as_u64().is_some(),
            _ => number(x) && number(y),
        }
    }

    fn value(&mut self, x: &Value, y: &Value, path: &str) {
        match (x, y) {
            (Value::Object(p), Value::Object(q)) => {
                let keys: BTreeSet<&String> = p.keys().chain(q.keys()).collect();
                for key in keys {
                    let sub = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    if sub == "verification_results.results[].checks" {
                        continue;
                    }
                    match (p.get(key), q.get(key)) {
                        (Some(v), Some(w)) => self.value(v, w, &sub),
                        (v, w) => {
                            self.differ(&sub, v.unwrap_or(&Value::Null), w.unwrap_or(&Value::Null));
                        }
                    }
                }
            }
            (Value::Array(p), Value::Array(q)) if p.len() == q.len() => {
                let sub = format!("{path}[]");
                for (v, w) in p.iter().zip(q) {
                    self.value(v, w, &sub);
                }
            }
            _ if x == y => {}
            _ => self.differ(path, x, y),
        }
    }
}

/// `Check N: property` from Kani's regular output, by check number.
fn property_ids(stdout: &str) -> BTreeMap<u64, &str> {
    stdout
        .lines()
        .filter_map(|line| {
            let (number, property) = line.strip_prefix("Check ")?.split_once(": ")?;
            Some((number.parse().ok()?, property))
        })
        .collect()
}

fn vtable_masked(text: &str) -> Option<String> {
    if !text.contains("Correct CBMC vtable size") {
        return None;
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("id: ") {
        out.push_str(&rest[..at + 4]);
        rest = rest[at + 4..].trim_start_matches(|ch: char| ch.is_ascii_digit());
        out.push('N');
    }
    out.push_str(rest);
    Some(out)
}

fn checks(a: &KaniRunRecord, x: &Value, y: &Value, fork: bool, c: &mut KaniComparison) {
    let list = |v: &Value| -> Vec<Value> {
        v["verification_results"]["results"]
            .as_array()
            .map(|r| {
                r.iter()
                    .flat_map(|h| h["checks"].as_array().cloned().unwrap_or_default())
                    .collect()
            })
            .unwrap_or_default()
    };
    let (p, q) = (list(x), list(y));
    let ids = property_ids(&a.stdout);
    c.checks = p.len();
    if p.len() != q.len() {
        c.differences
            .push(format!("check count: {} / {}", p.len(), q.len()));
    }
    let failed = |v: &[Value]| -> Vec<String> {
        v.iter()
            .filter(|ch| ch["status"] == "Failure")
            .map(|ch| format!("{} {}", ch["id"], ch["description"]))
            .collect()
    };
    if failed(&p) != failed(&q) {
        c.differences.push(format!(
            "failed checks: {:?} / {:?}",
            failed(&p),
            failed(&q)
        ));
    }
    let mut listed = 0;
    for (v, w) in p.iter().zip(&q) {
        if v == w {
            continue;
        }
        let mut fields: BTreeSet<&str> = CHECK_FIELDS.iter().copied().collect();
        if let (Some(m), Some(n)) = (v.as_object(), w.as_object()) {
            fields.extend(m.keys().chain(n.keys()).map(String::as_str));
        }
        for field in fields {
            let (s, t) = (&v[field], &w[field]);
            if s == t {
                continue;
            }
            let masked = |z: &Value| z.as_str().and_then(vtable_masked);
            if field == "description" && masked(s).is_some() && masked(s) == masked(t) {
                c.vary("check:vtable-size description");
                continue;
            }
            if field == "description"
                && fork
                && matches!((s.as_str(), t.as_str()), (Some(p), Some(q)) if fork_vtable(p, q))
            {
                c.vary("fork:vtable-size description");
                continue;
            }
            listed += 1;
            if listed <= MAX_LISTED {
                let id = v["id"].as_u64().unwrap_or(0);
                c.differences.push(format!(
                    "check {id} ({}) {field}: {s} / {t}",
                    ids.get(&id).copied().unwrap_or("?")
                ));
            }
        }
    }
    if listed > MAX_LISTED {
        c.differences.push(format!(
            "checks: {} more field differences",
            listed - MAX_LISTED
        ));
    }
}

/// Cargo's build time: `0.37s`, or `1m 22s` from one minute on.
fn cargo_time(text: &str) -> bool {
    let digits = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    number_s(text)
        || text
            .strip_suffix('s')
            .and_then(|rest| rest.split_once("m "))
            .is_some_and(|(m, s)| digits(m) && digits(s))
}

fn number_s(text: &str) -> bool {
    text.strip_suffix('s')
        .and_then(|n| n.parse::<f64>().ok())
        .is_some_and(|f| f.is_finite() && f >= 0.0)
}

/// The named stream variance two differing lines share, if any.
fn stream_variance(x: &str, a: &KaniRunRecord, y: &str, b: &KaniRunRecord) -> Option<String> {
    let (x, y) = (x.trim_end_matches('\n'), y.trim_end_matches('\n'));
    for label in RUNTIME_LABELS {
        let prefix = format!("Runtime {label}: ");
        if let (Some(p), Some(q)) = (x.strip_prefix(&prefix), y.strip_prefix(&prefix)) {
            return (number_s(p) && number_s(q)).then(|| format!("stream:Runtime {label}"));
        }
    }
    if let (Some(p), Some(q)) = (
        x.strip_prefix("Verification Time: "),
        y.strip_prefix("Verification Time: "),
    ) {
        return (number_s(p) && number_s(q)).then(|| "stream:Verification Time".into());
    }
    if let (Some(p), Some(q)) = (
        x.strip_prefix("Reading GOTO program from file "),
        y.strip_prefix("Reading GOTO program from file "),
    ) {
        return same_relative(p, a, q, b).then(|| "stream:Reading GOTO program".into());
    }
    let finished = |line: &str| -> Option<(String, bool)> {
        let trimmed = line.trim_start();
        let (head, time) = trimmed.rsplit_once(" target(s) in ")?;
        let ok =
            trimmed.starts_with("Finished `") && head.contains("` profile [") && cargo_time(time);
        Some((format!("{}{head}", &line[..line.len() - trimmed.len()]), ok))
    };
    if let (Some((p, true)), Some((q, true))) = (finished(x), finished(y)) {
        return (p == q).then(|| "stream:Cargo Finished".into());
    }
    match (vtable_masked(x), vtable_masked(y)) {
        (Some(p), Some(q)) if p == q => Some("check:vtable-size description".into()),
        _ => None,
    }
}

fn streams(
    name: &str,
    a: &KaniRunRecord,
    b: &KaniRunRecord,
    x: &str,
    y: &str,
    fork: bool,
    c: &mut KaniComparison,
) {
    // Cargo's `Compiling` status lines follow its parallel job order, which
    // two direct runs do not repeat. They are compared as a multiset; every
    // other line is compared in order.
    let compiling = |line: &&str| line.starts_with("   Compiling ");
    let (mut pc, p): (Vec<&str>, Vec<&str>) = x.split_inclusive('\n').partition(compiling);
    let (mut qc, q): (Vec<&str>, Vec<&str>) = y.split_inclusive('\n').partition(compiling);
    if pc != qc {
        pc.sort_unstable();
        qc.sort_unstable();
        if pc == qc {
            c.vary("stream:Cargo Compiling order");
        } else {
            c.differences.push(format!(
                "{name}: Cargo `Compiling` lines differ as a multiset ({} / {})",
                pc.len(),
                qc.len()
            ));
        }
    }
    // Stock against the fork, CBMC may take another number of solver rounds
    // to decide the same properties in another order (ADR 0184). Those
    // lines are compared apart; everything else stays in order.
    let (p, q) = if fork {
        let (pr, p): (Vec<&str>, Vec<&str>) = p.into_iter().partition(|line| solver_round(line));
        let (qr, q): (Vec<&str>, Vec<&str>) = q.into_iter().partition(|line| solver_round(line));
        let shape = |rounds: &[&str]| -> Vec<String> {
            rounds
                .iter()
                .filter(|line| !line.starts_with("Runtime "))
                .map(|line| (*line).to_owned())
                .collect()
        };
        if shape(&pr) != shape(&qr) {
            c.vary("fork:solver rounds");
        } else if pr.len() != qr.len() {
            c.differences.push(format!(
                "{name}: solver timing lines {} / {}",
                pr.len(),
                qr.len()
            ));
        } else {
            for (v, w) in pr.iter().zip(&qr) {
                if v != w && stream_variance(v, a, w, b).is_none() {
                    c.differences.push(format!("{name}: {v:?} / {w:?}"));
                } else if v != w {
                    c.vary(&stream_variance(v, a, w, b).unwrap_or_default());
                }
            }
        }
        (p, q)
    } else {
        (p, q)
    };
    if p.len() != q.len() {
        let at = p
            .iter()
            .zip(&q)
            .position(|(v, w)| v != w)
            .unwrap_or(p.len().min(q.len()));
        c.differences.push(format!(
            "{name}: {} / {} lines; first difference at line {}: {:?} / {:?}",
            p.len(),
            q.len(),
            at + 1,
            p.get(at).unwrap_or(&"<end>"),
            q.get(at).unwrap_or(&"<end>")
        ));
        return;
    }
    let mut listed = 0;
    for (index, (v, w)) in p.iter().zip(&q).enumerate() {
        if v == w {
            continue;
        }
        if let Some(variance) = stream_variance(v, a, w, b) {
            c.vary(&variance);
            continue;
        }
        if fork && fork_vtable(v, w) {
            c.vary("fork:vtable-size description");
            continue;
        }
        listed += 1;
        if listed <= MAX_LISTED {
            c.differences.push(format!(
                "{name} line {} (Compiling lines aside): {v:?} / {w:?}",
                index + 1
            ));
        }
    }
    if listed > MAX_LISTED {
        c.differences.push(format!(
            "{name}: {} more differing lines",
            listed - MAX_LISTED
        ));
    }
}

#[cfg(test)]
mod tests;
