//! Kani benchmark arms (ADR 0183): cold, warm, edit, history replay and CI
//! rerun, on the Kani corpus (`corpus/kani-corpus.toml`).
//!
//! The baseline is always one original Kani driver over every harness with
//! `-j N` (ADR 0180), using the pinned original Kani tools. Cold, warm,
//! edit and history measure the public Sail batch CLI in a private cache.
//! Each pair retains raw outputs and an independently checked native export.
//! An opted-in CI rerun measures a signed receipt against fresh stock Kani (ADR 0190).
use std::collections::BTreeMap;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sail_conformance::kani::corpus::{Corpus, Project, workspace_root};
use sail_conformance::kani::runner::{Cli, Direct, Slot, copy_tree};
use serde::Serialize;

mod batch;

/// The arms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Arm {
    /// Removed target before every sample.
    Cold,
    /// Unchanged project, target kept.
    Warm,
    /// One edit to the package's sources, target kept.
    Edit,
    /// The last N commits in order, target kept.
    HistoryReplay,
    /// A fresh checkout and target, unchanged commit (a CI rerun).
    CiRerun,
}

impl std::str::FromStr for Arm {
    type Err = String;
    fn from_str(text: &str) -> Result<Self, String> {
        Ok(match text {
            "cold" => Self::Cold,
            "warm" => Self::Warm,
            "edit" => Self::Edit,
            "history-replay" => Self::HistoryReplay,
            "ci-rerun" => Self::CiRerun,
            _ => return Err(format!("unknown Kani bench arm `{text}`")),
        })
    }
}

/// One report row.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    /// Arm.
    pub arm: Arm,
    /// Project.
    pub project: String,
    /// `direct-kani-jN` or the Sail adapter's name.
    pub side: String,
    /// `measured`, `failed` (a sample's driver did not complete; every
    /// sample is still recorded) or `not-configured` for signed CI.
    pub status: &'static str,
    /// Samples whose driver printed no `Complete -` summary, or whose
    /// commit's dependencies could not be fetched.
    pub failed_samples: usize,
    /// Whether the unmeasured seed completed and agreed in both arms.
    pub seed_passed: Option<bool>,
    /// Wall seconds of every sample, in order.
    pub samples_s: Vec<f64>,
    /// Median of `samples_s`.
    pub median_s: Option<f64>,
    /// Per-sample label (commit for history replay).
    pub labels: Vec<String>,
    /// Verdict summary or refusal for each sample.
    pub outcomes: BTreeMap<String, String>,
    /// Why a row is not measured, or what it measures.
    pub note: String,
}

/// The report file.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// Schema.
    pub kind: &'static str,
    /// Host description supplied by the caller.
    pub host: String,
    /// Private directory holding the native input and result captures.
    pub evidence_directory: PathBuf,
    /// Rows.
    pub rows: Vec<Row>,
}

/// Inputs to one arm.
pub struct Setup<'a> {
    /// The corpus project.
    pub project: &'a Project,
    /// Canonical package directory.
    pub package: &'a Path,
    /// The direct driver.
    pub direct: &'a Direct,
    /// The Sail CLI.
    pub sail: &'a Cli,
    /// A prepared Cargo home.
    pub slot: &'a Slot,
    /// Scratch directory for targets and copies.
    pub scratch: &'a Path,
    /// Samples.
    pub rounds: usize,
    /// Kani's `-j`.
    pub jobs: usize,
    /// Commits for history replay.
    pub commits: usize,
    /// Optional directory of frozen per-commit lockfiles.
    pub history_locks: Option<&'a Path>,
    /// The fixed Cargo home the CI receipt was issued for.
    pub ci_cargo_home: Option<&'a Path>,
    /// Optional fixed memory budget configured by the CI receipt writer.
    pub ci_memory_max: Option<&'a str>,
}

fn median(samples: &[f64]) -> Option<f64> {
    let mut s = samples.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    match n {
        0 => None,
        _ if n % 2 == 1 => s.get(n / 2).copied(),
        _ => Some(f64::midpoint(s[n / 2 - 1], s[n / 2])),
    }
}

fn sample(row: &mut Row, label: &str, wall: f64, outcome: String, complete: bool) {
    row.samples_s.push(wall);
    row.labels.push(label.to_owned());
    row.outcomes.insert(label.to_owned(), outcome);
    row.failed_samples += usize::from(!complete);
}

fn row(arm: Arm, project: &str, side: String, status: &'static str, note: &str) -> Row {
    Row {
        arm,
        project: project.to_owned(),
        side,
        status,
        samples_s: Vec::new(),
        failed_samples: 0,
        seed_passed: None,
        median_s: None,
        labels: Vec::new(),
        outcomes: BTreeMap::new(),
        note: note.to_owned(),
    }
}

/// Runs `arm` and returns its rows. All measurements use a private suite
/// directory with no compiled targets or replay state from earlier runs.
///
/// # Errors
/// On a setup failure or when raw evidence could not be written.
pub fn run(arm: Arm, s: &Setup<'_>) -> Result<Vec<Row>, String> {
    let name = &s.project.name;
    let mut direct = row(
        arm,
        name,
        format!("direct-kani-j{}", s.jobs),
        "measured",
        "",
    );
    let mut sail = row(arm, name, format!("sail-kani-j{}", s.jobs), "measured", "");
    batch::run(arm, s, &mut direct, &mut sail)?;
    for row in [&mut direct, &mut sail] {
        row.median_s = median(&row.samples_s);
        if row.failed_samples > 0 || row.seed_passed == Some(false) {
            row.status = "failed";
        }
    }
    Ok(vec![direct, sail])
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    } else {
        Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

fn tools(
    sail: Option<PathBuf>,
    sail_cache: &Path,
    repo_root: &Path,
    cache: &Path,
    stock_runtime: Option<PathBuf>,
) -> Result<(Direct, Cli), String> {
    let kani_root = sail_cache.join("kani");
    let runtime_name = sail_conformance::kani::runtime_name();
    let rust = kani_root
        .join(runtime_name)
        .join("rust")
        .canonicalize()
        .map_err(|error| format!("install Sail's Kani runtime before benchmarking: {error}"))?;
    let stock_runtime = stock_runtime
        .unwrap_or_else(|| sail_cache.join(sail_conformance::kani::stock_runtime_name()));
    let stage = sail_conformance::kani::stock::stage(
        &repo_root.join(sail_conformance::kani::stock_pin()),
        &stock_runtime,
        &rust,
        &cache.join(sail_conformance::kani::stock_stage_name()),
    )
    .map_err(|error| error.to_string())?;
    let direct = Direct {
        stage,
        deadline: Duration::from_hours(4),
    };
    let mut environment = BTreeMap::new();
    // The user manager's session lets Sail make its delegated scope (ADR 0182).
    for key in [
        "HOME",
        "PATH",
        "SAIL_CACHE_DIR",
        "XDG_CACHE_HOME",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
    ] {
        if let Ok(v) = std::env::var(key) {
            environment.insert(key.to_owned(), v);
        }
    }
    let cli = Cli {
        sail: match sail {
            Some(p) => p,
            None => std::env::current_exe()
                .map_err(|e| e.to_string())?
                .with_file_name("sail"),
        },
        kani_root,
        environment,
        timeout_ms: 14_400_000,
        extra: Vec::new(),
    };
    Ok((direct, cli))
}

fn scratch(cache: &Path, name: &str) -> Result<(PathBuf, Slot), String> {
    let seed = cache.join("cargo-home");
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| error.to_string())?
        .as_nanos();
    let scratch = cache.join(format!("bench-{name}-{}-{stamp}", std::process::id()));
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&scratch)
        .map_err(|error| error.to_string())?;
    let scratch = scratch.canonicalize().map_err(|error| error.to_string())?;
    let cargo_home = scratch.join("cargo-home");
    if seed.exists() {
        copy_tree(&seed, &cargo_home).map_err(|error| error.to_string())?;
    } else {
        std::fs::create_dir(&cargo_home).map_err(|error| error.to_string())?;
    }
    Ok((scratch, Slot { cargo_home }))
}

/// `sail-bench kani ARM ...`.
///
/// # Errors
/// On usage, setup or run errors.
pub fn main(args: &[String]) -> Result<(), String> {
    let usage = "usage: sail-bench kani cold|warm|edit|history-replay|ci-rerun --project NAME
       [--rounds N] [--jobs N] [--commits N] [--out FILE] [--corpus PATH] [--cache DIR]
       [--sail PATH] [--stock-runtime PATH] [--history-locks PATH] [--ci-cargo-home PATH]
       [--ci-memory-max SIZE] [--host TEXT]";
    let mut it = args.iter();
    let arm: Arm = it.next().ok_or(usage)?.parse()?;
    let (mut project, mut rounds, mut jobs, mut commits) = (None, 3, 8, 10);
    let mut out = PathBuf::from("kani-bench.json");
    let mut corpus = PathBuf::from("corpus/kani-corpus.toml");
    let (mut cache, mut sail, mut stock_runtime) = (None, None, None);
    let mut history_locks = None;
    let (mut ci_cargo_home, mut ci_memory_max) = (None, None);
    let mut host = String::from("unspecified");
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or(format!("{flag} needs a value\n{usage}"))
        };
        let number = |v: String| v.parse::<usize>().map_err(|e| format!("{flag}: {e}"));
        match flag.as_str() {
            "--project" => project = Some(value()?),
            "--rounds" => rounds = number(value()?)?.max(1),
            "--jobs" => jobs = number(value()?)?.max(1),
            "--commits" => commits = number(value()?)?.max(1),
            "--out" => out = value()?.into(),
            "--corpus" => corpus = value()?.into(),
            "--cache" => cache = Some(PathBuf::from(value()?)),
            "--sail" => sail = Some(PathBuf::from(value()?)),
            "--stock-runtime" => stock_runtime = Some(PathBuf::from(value()?)),
            "--history-locks" => history_locks = Some(PathBuf::from(value()?)),
            "--ci-cargo-home" => ci_cargo_home = Some(PathBuf::from(value()?)),
            "--ci-memory-max" => ci_memory_max = Some(value()?),
            "--host" => host = value()?,
            _ => return Err(format!("unknown option {flag}\n{usage}")),
        }
    }
    let name = project.ok_or(usage)?;
    let corpus_file = Corpus::load(&corpus).map_err(|e| e.to_string())?;
    let project = corpus_file
        .projects
        .iter()
        .find(|p| p.name == name)
        .ok_or(format!("unknown Kani project {name}"))?;
    let sail_cache = sail_verus::cache_dir().map_err(|error| error.to_string())?;
    let cache = cache.unwrap_or_else(|| sail_cache.join("kani-corpus"));
    std::fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
    let repo_root = corpus
        .canonicalize()
        .ok()
        .and_then(|p| p.parent().and_then(Path::parent).map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let (direct, cli) = tools(sail, &sail_cache, &repo_root, &cache, stock_runtime)?;
    let package = project
        .fetch(&cache, &repo_root)
        .map_err(|e| e.to_string())?
        .canonicalize()
        .map_err(|e| e.to_string())?;
    let (scratch, slot) = scratch(&cache, &name)?;
    let rows = run(
        arm,
        &Setup {
            project,
            package: &package,
            direct: &direct,
            sail: &cli,
            slot: &slot,
            scratch: &scratch,
            rounds,
            jobs,
            commits,
            history_locks: history_locks.as_deref(),
            ci_cargo_home: ci_cargo_home.as_deref(),
            ci_memory_max: ci_memory_max.as_deref(),
        },
    )?;
    for r in &rows {
        println!(
            "{:?} {} {}: {} median {:?} s over {} samples ({} failed). {}",
            r.arm,
            r.project,
            r.side,
            r.status,
            r.median_s,
            r.samples_s.len(),
            r.failed_samples,
            r.note
        );
    }
    let report = Report {
        kind: "sail-kani-bench",
        host,
        evidence_directory: scratch,
        rows,
    };
    std::fs::write(
        &out,
        serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{Arm, median};

    #[test]
    fn arms_parse_and_medians_are_middle_values() {
        for (text, arm) in [
            ("cold", Arm::Cold),
            ("warm", Arm::Warm),
            ("edit", Arm::Edit),
            ("history-replay", Arm::HistoryReplay),
            ("ci-rerun", Arm::CiRerun),
        ] {
            assert_eq!(text.parse::<Arm>(), Ok(arm));
        }
        assert!("hot".parse::<Arm>().is_err());
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), Some(2.5));
        assert_eq!(median(&[]), None);
    }
}
