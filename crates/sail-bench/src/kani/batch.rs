//! Native batch benchmark samples and their retained evidence.

use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, symlink};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use sail_conformance::kani::batch::{BatchSide, compare};
use sail_conformance::kani::runner::{copy_tree, prepare_cargo_home, spawn};

use super::{Arm, Row, Setup, git, sample, workspace_root};

struct Capture {
    wall: f64,
    exit: Option<i32>,
    stdout: String,
    stderr: String,
}

fn execute(command: &mut Command, directory: &Path, limit: Duration) -> Result<Capture, String> {
    fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    let started = Instant::now();
    let (exit, signal, stdout, stderr) = match spawn(command, limit) {
        Ok(result) => result,
        Err(error) => (None, None, String::new(), error.to_string()),
    };
    let wall = started.elapsed().as_secs_f64();
    fs::write(directory.join("stdout"), &stdout).map_err(|error| error.to_string())?;
    fs::write(directory.join("stderr"), &stderr).map_err(|error| error.to_string())?;
    fs::write(directory.join("time"), format!("{wall}\n")).map_err(|error| error.to_string())?;
    fs::write(
        directory.join("exit"),
        format!("exit {exit:?}, signal {signal:?}\n"),
    )
    .map_err(|error| error.to_string())?;
    Ok(Capture {
        wall,
        exit,
        stdout,
        stderr,
    })
}

struct Runner<'a, 'b> {
    setup: &'a Setup<'b>,
    cache: PathBuf,
    direct_target: PathBuf,
}

impl<'a, 'b> Runner<'a, 'b> {
    fn new(setup: &'a Setup<'b>) -> Self {
        Self {
            setup,
            cache: setup.scratch.join("sail-cache"),
            direct_target: setup.scratch.join("stock"),
        }
    }

    fn stage(&self) -> PathBuf {
        self.cache
            .join("kani")
            .join(sail_conformance::kani::stage_name())
    }

    fn sail_command(&self, package: &Path, cargo_home: &Path, jobs: usize) -> Command {
        let cli = self.setup.sail;
        let mut command = Command::new(&cli.sail);
        command
            .args(["verify", "--backend", "kani", "--project"])
            .arg(package)
            .arg("--cargo-home")
            .arg(cargo_home)
            .args(["--jobs", &jobs.to_string(), "--output", "json"])
            .args(["--timeout-ms", &cli.timeout_ms.to_string()])
            .current_dir(package)
            .env_clear()
            .envs(&cli.environment)
            .env("SAIL_CACHE_DIR", &self.cache);
        command
    }

    fn prepare_sail(&self) -> Result<(), String> {
        let kani = self.cache.join("kani");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&kani)
            .map_err(|error| error.to_string())?;
        let runtime = sail_conformance::kani::runtime_name();
        let original = self
            .setup
            .sail
            .kani_root
            .join(&runtime)
            .canonicalize()
            .map_err(|error| error.to_string())?;
        // Only the pinned payload is shared. Sail authenticates it itself and
        // seals a new stage in this benchmark's private cache.
        symlink(original, kani.join(runtime)).map_err(|error| error.to_string())?;

        let smoke = self.setup.scratch.join("stage-probe");
        fs::create_dir_all(smoke.join("src")).map_err(|error| error.to_string())?;
        fs::create_dir(smoke.join("cargo-home")).map_err(|error| error.to_string())?;
        fs::write(
            smoke.join("Cargo.toml"),
            "[package]\nname = \"sail_bench_stage_probe\"\nversion = \"0.0.0\"\nedition = \"2024\"\n[workspace]\n",
        )
        .map_err(|error| error.to_string())?;
        fs::write(
            smoke.join("src/lib.rs"),
            "#[kani::proof]\nfn proof() { let value: u8 = kani::any(); assert!(value.wrapping_add(1) != value); }\n",
        )
        .map_err(|error| error.to_string())?;
        let result = execute(
            &mut self.sail_command(&smoke, &smoke.join("cargo-home"), 1),
            &smoke.join("capture"),
            Duration::from_mins(3),
        )?;
        if result.exit != Some(0) {
            return Err(format!(
                "Kani benchmark stage probe failed in {}: {}",
                smoke.display(),
                result.stderr.trim()
            ));
        }
        self.reset()
    }

    fn reset(&self) -> Result<(), String> {
        for path in [
            self.direct_target.clone(),
            self.cache.join("kani/targets"),
            self.cache.join("kani/cbmc-store"),
            self.cache.join("kani/receipts"),
        ] {
            match fs::remove_dir_all(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("{}: {error}", path.display())),
            }
        }
        Ok(())
    }

    fn stock(&self, package: &Path, directory: &Path) -> Result<Capture, String> {
        self.stock_with_home(package, directory, &self.setup.slot.cargo_home)
    }

    fn stock_with_home(
        &self,
        package: &Path,
        directory: &Path,
        cargo_home: &Path,
    ) -> Result<Capture, String> {
        for path in [
            directory.join("home"),
            directory.join("tmp"),
            self.direct_target.join("target"),
        ] {
            fs::create_dir_all(path).map_err(|error| error.to_string())?;
        }
        let mut command = Command::new(self.setup.direct.stage.join("bin/kani-driver"));
        command.args([
            "kani",
            "-Z",
            "unstable-options",
            "-j",
            &self.setup.jobs.to_string(),
        ]);
        command.args(&self.setup.project.ci_args);
        command
            .args(["--output-format", "terse", "--manifest-path"])
            .arg(package.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(self.direct_target.join("target"))
            .arg("--export-json")
            .arg(directory.join("export.json"))
            .current_dir(package)
            .env_clear()
            .envs(self.setup.direct.environment(directory, cargo_home));
        execute(&mut command, directory, self.setup.direct.deadline)
    }

    fn sail(&self, package: &Path, directory: &Path) -> Result<Capture, String> {
        let mut command = self.sail_command(package, &self.setup.slot.cargo_home, self.setup.jobs);
        command.args(&self.setup.project.ci_args);
        let limit = Duration::from_millis(self.setup.sail.timeout_ms) + Duration::from_secs(30);
        execute(&mut command, directory, limit)
    }

    fn pair(
        &self,
        package: &Path,
        label: &str,
        sail_first: bool,
        rows: Option<(&mut Row, &mut Row)>,
    ) -> Result<bool, String> {
        let directory = self.setup.scratch.join("samples").join(label);
        let stock_evidence = directory.join("direct");
        let sail_evidence = directory.join("sail");
        let (direct, sail) = if sail_first {
            let sail = self.sail(package, &sail_evidence)?;
            (self.stock(package, &stock_evidence)?, sail)
        } else {
            (
                self.stock(package, &stock_evidence)?,
                self.sail(package, &sail_evidence)?,
            )
        };
        let parity = self.parity(package, &stock_evidence, &direct, &sail);
        let (complete, outcome) = match parity {
            Ok(outcome) => (true, outcome),
            Err(error) => (false, error),
        };
        fs::write(directory.join("parity"), &outcome).map_err(|error| error.to_string())?;
        if let Some((direct_row, sail_row)) = rows {
            sample(direct_row, label, direct.wall, outcome.clone(), complete);
            sample(sail_row, label, sail.wall, outcome, complete);
        }
        Ok(complete)
    }

    fn parity(
        &self,
        package: &Path,
        directory: &Path,
        direct: &Capture,
        sail: &Capture,
    ) -> Result<String, String> {
        let report: serde_json::Value = serde_json::from_str(&sail.stdout).map_err(|error| {
            format!(
                "Sail did not produce a batch report: {error}; {}",
                sail.stderr.trim()
            )
        })?;
        let capture = report["capture"]
            .as_str()
            .ok_or("Sail did not record a capture directory")?;
        let capture = Path::new(capture)
            .canonicalize()
            .map_err(|error| error.to_string())?;
        if !capture.starts_with(self.cache.join("kani")) {
            return Err("Sail capture is outside the private benchmark cache".into());
        }
        let evidence = compare(
            &BatchSide {
                export: &directory.join("export.json"),
                stage: &self.setup.direct.stage,
                package,
                exit: direct.exit,
            },
            &BatchSide {
                export: &capture.join("export.json"),
                stage: &self.stage(),
                package,
                exit: sail.exit,
            },
            &sail.stdout,
        )?;
        let replayed = report["result_store"]["replayed"]
            .as_u64()
            .unwrap_or_default();
        let receipt = report["receipt"]["status"].as_str().unwrap_or("unreported");
        Ok(format!(
            "matched {} harnesses and {} checks, CBMC replays: {replayed}, receipt: {receipt}",
            evidence.outcomes.len(),
            evidence.checks,
        ))
    }
}

fn package_copy(s: &Setup<'_>, destination: &Path) -> Result<PathBuf, String> {
    let root = workspace_root(s.package);
    let parent = destination
        .parent()
        .ok_or("benchmark copy needs a parent")?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    copy_tree(&root, destination).map_err(|error| error.to_string())?;
    let package = s
        .package
        .strip_prefix(root)
        .map_err(|error| error.to_string())?;
    Ok(destination.join(package))
}

fn history(runner: &Runner<'_, '_>, direct: &mut Row, sail: &mut Row) -> Result<(), String> {
    let setup = runner.setup;
    if setup.project.commit.is_empty() {
        return Err("history replay requires a corpus project pinned to a Git commit".into());
    }
    let root = PathBuf::from(git(setup.package, &["rev-parse", "--show-toplevel"])?);
    let checkout = setup.scratch.join("history");
    copy_tree(&root, &checkout).map_err(|error| error.to_string())?;
    let depth = setup
        .commits
        .checked_add(1)
        .ok_or("too many history commits")?;
    git(
        &checkout,
        &[
            "fetch",
            "-q",
            "--depth",
            &depth.to_string(),
            "origin",
            &setup.project.commit,
        ],
    )?;
    let list = git(
        &checkout,
        &[
            "rev-list",
            "--first-parent",
            "-n",
            &depth.to_string(),
            &setup.project.commit,
        ],
    )?;
    if list.lines().count() != depth {
        return Err(format!(
            "history lacks the seed and {} measured commits",
            setup.commits
        ));
    }
    let package = checkout.join(
        setup
            .package
            .strip_prefix(&root)
            .map_err(|error| error.to_string())?,
    );
    for (index, commit) in list.lines().rev().enumerate() {
        let evidence = setup.scratch.join("samples").join(commit);
        fs::create_dir_all(&evidence).map_err(|error| error.to_string())?;
        let prepared = git(
            &checkout,
            &["checkout", "-q", "--force", "--detach", commit],
        )
        .and_then(|_| prepare_history(runner, &checkout, &package, commit, &evidence));
        if let Err(error) = prepared {
            let note = format!("dependencies not fetched: {error}");
            fs::write(evidence.join("parity"), &note).map_err(|error| error.to_string())?;
            if index == 0 {
                direct.seed_passed = Some(false);
                sail.seed_passed = Some(false);
                continue;
            }
            sample(direct, commit, 0.0, note.clone(), false);
            sample(sail, commit, 0.0, note, false);
            continue;
        }
        let rows = (index != 0).then_some((&mut *direct, &mut *sail));
        let passed = runner.pair(&package, commit, index % 2 == 0, rows)?;
        if index == 0 {
            direct.seed_passed = Some(passed);
            sail.seed_passed = Some(passed);
        }
    }
    Ok(())
}

fn prepare_history(
    runner: &Runner<'_, '_>,
    checkout: &Path,
    package: &Path,
    commit: &str,
    evidence: &Path,
) -> Result<(), String> {
    let setup = runner.setup;
    let lock = workspace_root(package).join("Cargo.lock");
    let relative = lock
        .strip_prefix(checkout)
        .map_err(|error| error.to_string())?;
    let relative = relative
        .to_str()
        .ok_or("history Cargo lock path is not UTF-8")?;
    let tracked = !git(checkout, &["ls-files", "--", relative])?.is_empty();
    let frozen = setup
        .history_locks
        .map(|root| root.join(commit).join("Cargo.lock"));
    let recorded = (commit == setup.project.commit && setup.project.lock.is_some())
        .then(|| workspace_root(setup.package).join("Cargo.lock"));
    let supplied = frozen.as_ref().filter(|path| path.exists());
    if let (Some(supplied), Some(recorded)) = (supplied, &recorded)
        && fs::read(supplied).map_err(|error| error.to_string())?
            != fs::read(recorded).map_err(|error| error.to_string())?
    {
        return Err(format!(
            "{} differs from the corpus pin",
            supplied.display()
        ));
    }

    let source = if tracked {
        if let Some(supplied) = supplied.or(recorded.as_ref())
            && fs::read(supplied).map_err(|error| error.to_string())?
                != fs::read(&lock).map_err(|error| error.to_string())?
        {
            return Err(format!(
                "{} differs from the tracked lock",
                supplied.display()
            ));
        }
        "tracked"
    } else {
        if lock.exists() {
            fs::remove_file(&lock).map_err(|error| error.to_string())?;
        }
        if let Some(source) = supplied.or(recorded.as_ref()) {
            fs::copy(source, &lock).map_err(|error| format!("{}: {error}", source.display()))?;
            if supplied.is_some() {
                "frozen"
            } else {
                "corpus pin"
            }
        } else {
            if let Some(path) = frozen {
                return Err(format!("missing frozen Cargo lock at {}", path.display()));
            }
            generate_lock(runner, package, evidence)?;
            "generated"
        }
    };
    fs::copy(&lock, evidence.join("Cargo.lock")).map_err(|error| error.to_string())?;
    fs::write(evidence.join("lock-source"), source).map_err(|error| error.to_string())?;
    prepare_cargo_home(setup.direct, package, &setup.slot.cargo_home)
        .map_err(|error| error.to_string())
}

fn generate_lock(runner: &Runner<'_, '_>, package: &Path, evidence: &Path) -> Result<(), String> {
    let setup = runner.setup;
    let mut environment = setup.direct.environment(evidence, &setup.slot.cargo_home);
    environment.remove("CARGO_NET_OFFLINE");
    environment.remove("TMPDIR");
    environment.insert(
        "HOME".into(),
        setup.slot.cargo_home.to_string_lossy().into_owned(),
    );
    let result = execute(
        Command::new(setup.direct.stage.join("toolchain/bin/cargo"))
            .args(["generate-lockfile", "--manifest-path"])
            .arg(package.join("Cargo.toml"))
            .current_dir(package)
            .env_clear()
            .envs(environment),
        &evidence.join("generate-lockfile"),
        Duration::from_mins(30),
    )?;
    if result.exit == Some(0) {
        Ok(())
    } else {
        Err(format!("cargo generate-lockfile: {}", result.stderr.trim()))
    }
}

fn unsigned_ci_rerun(runner: &Runner<'_, '_>, direct: &mut Row) -> Result<(), String> {
    let setup = runner.setup;
    direct.note = "a fresh checkout and target, with registry already prepared".into();
    for round in 0..setup.rounds {
        runner.reset()?;
        let label = format!("round-{round}");
        let directory = setup.scratch.join("samples").join(&label);
        let package = package_copy(setup, &directory.join("project"))?;
        prepare_cargo_home(setup.direct, &package, &setup.slot.cargo_home)
            .map_err(|error| error.to_string())?;
        let result = runner.stock(&package, &directory.join("direct"))?;
        let summary = result
            .stdout
            .lines()
            .rev()
            .find(|line| line.starts_with("Complete - "));
        sample(
            direct,
            &label,
            result.wall,
            summary.unwrap_or("stock Kani did not complete").to_owned(),
            matches!(result.exit, Some(0 | 1)) && summary.is_some(),
        );
    }
    Ok(())
}

const CI_ENV: [&str; 3] = [
    "SAIL_KANI_CI_BUNDLE",
    "SAIL_KANI_CI_PUBLIC_KEY",
    "SAIL_KANI_CI_SCOPE",
];

fn ci_rerun(mut runner: Runner<'_, '_>, direct: &mut Row, sail: &mut Row) -> Result<(), String> {
    let environment: Vec<(&str, OsString)> = CI_ENV
        .into_iter()
        .filter_map(|key| std::env::var_os(key).map(|value| (key, value)))
        .collect();
    let Some(cargo_home) = runner
        .setup
        .ci_cargo_home
        .filter(|_| environment.len() == CI_ENV.len())
    else {
        sail.status = "not-configured";
        sail.note = "set SAIL_KANI_CI_BUNDLE, SAIL_KANI_CI_PUBLIC_KEY, SAIL_KANI_CI_SCOPE and --ci-cargo-home for the fixed writer layout".into();
        return unsigned_ci_rerun(&runner, direct);
    };
    runner.cache = runner
        .setup
        .sail
        .kani_root
        .parent()
        .ok_or("missing fixed Sail cache")?
        .canonicalize()
        .map_err(|error| error.to_string())?;
    direct.note = "unchanged fixed-path checkout with a fresh stock target each round".into();
    sail.note = "configured signed receipt at the writer's fixed paths, CBMC store disabled".into();
    for round in 0..runner.setup.rounds {
        signed_ci_sample(&runner, cargo_home, &environment, round, direct, sail)?;
    }
    Ok(())
}

fn signed_ci_sample(
    runner: &Runner<'_, '_>,
    cargo_home: &Path,
    environment: &[(&str, OsString)],
    round: usize,
    direct_row: &mut Row,
    sail_row: &mut Row,
) -> Result<(), String> {
    let setup = runner.setup;
    let label = format!("round-{round}");
    let directory = setup.scratch.join("samples").join(&label);
    let stock_evidence = directory.join("direct");
    let package = setup.package;
    let mut command = runner.sail_command(package, cargo_home, setup.jobs);
    command.args(&setup.project.ci_args).arg("--no-store");
    if let Some(memory_max) = setup.ci_memory_max {
        command.args(["--memory-max", memory_max]);
    }
    command.envs(environment.iter().map(|(key, value)| (*key, value)));
    let limit = Duration::from_millis(setup.sail.timeout_ms) + Duration::from_secs(30);
    let sail = execute(&mut command, &directory.join("sail"), limit)?;
    let stock = Runner {
        direct_target: directory.join("stock-target"),
        setup,
        cache: runner.cache.clone(),
    };
    let direct = stock.stock_with_home(package, &stock_evidence, cargo_home)?;
    let parity = runner.parity(package, &stock_evidence, &direct, &sail);
    let receipt = serde_json::from_str::<serde_json::Value>(&sail.stdout)
        .ok()
        .map(|report| report["receipt"].clone())
        .unwrap_or_default();
    let signed = receipt["status"] == "hit" && receipt["signer"].as_str().is_some();
    let outcome = match &parity {
        Ok(outcome) => outcome.clone(),
        Err(error) => error.clone(),
    };
    let signed_outcome = if signed {
        format!("{outcome}, CI signer: {}", receipt["signer"])
    } else {
        format!("{outcome}; signed CI receipt was not used: {receipt}")
    };
    fs::write(directory.join("parity"), &signed_outcome).map_err(|error| error.to_string())?;
    sample(direct_row, &label, direct.wall, outcome, parity.is_ok());
    sample(
        sail_row,
        &label,
        sail.wall,
        signed_outcome,
        parity.is_ok() && signed,
    );
    Ok(())
}

pub(super) fn run(
    arm: Arm,
    setup: &Setup<'_>,
    direct: &mut Row,
    sail: &mut Row,
) -> Result<(), String> {
    let runner = Runner::new(setup);
    if arm == Arm::CiRerun {
        return ci_rerun(runner, direct, sail);
    }
    runner.prepare_sail()?;
    let description = match arm {
        Arm::Cold => "fresh targets and replay state before each sample",
        Arm::Warm => "one seed per arm, sources unchanged",
        Arm::Edit => "one seed per arm, a distinct comment appended to src/lib.rs each round",
        Arm::HistoryReplay => "an unmeasured seed and first-parent commits with kept targets",
        Arm::CiRerun => return Err("CI rerun handled separately".into()),
    };
    description.clone_into(&mut direct.note);
    description.clone_into(&mut sail.note);
    if arm == Arm::HistoryReplay {
        return history(&runner, direct, sail);
    }
    let package = package_copy(setup, &setup.scratch.join("project"))?;
    prepare_cargo_home(setup.direct, &package, &setup.slot.cargo_home)
        .map_err(|error| error.to_string())?;
    if arm != Arm::Cold {
        let passed = runner.pair(&package, "seed", false, None)?;
        direct.seed_passed = Some(passed);
        sail.seed_passed = Some(passed);
    }
    let edit = if arm == Arm::Edit {
        let path = package.join("src/lib.rs");
        let original = fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        Some((path, original))
    } else {
        None
    };
    for round in 0..setup.rounds {
        if arm == Arm::Cold {
            runner.reset()?;
        }
        if let Some((path, original)) = &edit {
            let mut bytes = original.clone();
            bytes.extend_from_slice(format!("\n// sail-bench kani edit {round}\n").as_bytes());
            fs::write(path, bytes).map_err(|error| error.to_string())?;
        }
        runner.pair(
            &package,
            &format!("round-{round}"),
            round % 2 != 0,
            Some((direct, sail)),
        )?;
    }
    Ok(())
}
