//! Selection from clean, comparable CBMC measurements (ADR 0192).

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::time::{Duration, Instant};

use super::store::{self, Header, Settings, Store};
use super::{Config, Record, SolverChoice, SolverPolicy, unix_ms};

const MAX_AGE_MS: u64 = 30 * 24 * 60 * 60 * 1_000;
const SELECTION_BUDGET: Duration = Duration::from_secs(2);
const CADICAL: &[&str] = &["--sat-solver", "cadical"];
const KISSAT: &[&str] = &["--external-sat-solver", "kissat"];
const MINISAT: &[&str] = &[];
/// A candidate replaces the original solver only when its measurement is at
/// most this percentage of the original's, so run-to-run noise between two
/// single samples cannot switch a harness to an equal or slower solver.
const MAX_CANDIDATE_PERCENT: u64 = 90;

/// Whether `candidate_ms` beats `baseline_ms` by the required margin.
fn improves(candidate_ms: u64, baseline_ms: u64) -> bool {
    u128::from(candidate_ms) * 100 <= u128::from(baseline_ms) * u128::from(MAX_CANDIDATE_PERCENT)
}

/// The measurement namespace has the same resource scope as the policy
/// namespace, but its entries are never replayed by selection runs.
pub(crate) fn measurement_namespace(scope: &str) -> String {
    format!("{scope}:measurement")
}

pub(super) fn fresh(header: &Header, now: u64) -> bool {
    header.cbmc_ms > 0
        && header.created_unix_ms > 0
        && now
            .checked_sub(header.created_unix_ms)
            .is_some_and(|age| age <= MAX_AGE_MS)
        && header.checks_sha256.as_deref().is_some_and(|digest| {
            digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// Replace just the driver-owned SAT argument pair, checking the exact old
/// pair and restricting every candidate to the pinned suite.
fn candidate_args(args: &[OsString], replacement: &[&str]) -> Option<Vec<OsString>> {
    let start = args
        .windows(CADICAL.len())
        .position(|pair| pair == CADICAL)?;
    let mut candidate = args[..start].to_vec();
    candidate.extend(replacement.iter().map(OsString::from));
    candidate.extend_from_slice(&args[start + CADICAL.len()..]);
    Some(candidate)
}

/// Identify a solver from its command and the current pinned binary. Closed
/// even for the same external binary reached under a different name.
pub(super) fn pinned_solver(
    name: &str,
    args: &[OsString],
    bundle_bin: &Path,
    path: Option<&OsStr>,
) -> Option<String> {
    let identity = store::solver(args, path).ok()?;
    let expected = match name {
        "cadical" => "builtin:cadical".into(),
        "minisat" => "builtin:default".into(),
        "kissat" => store::bundle_kissat(bundle_bin, path).ok()?,
        _ => return None,
    };
    (identity == expected).then_some(identity)
}

pub(super) fn choose(
    config: &Config,
    args: &[OsString],
    record: &Record,
    bundle_bin: &Path,
    deadline: Instant,
) -> Option<(Vec<OsString>, SolverChoice)> {
    if config.solver_policy != Some(SolverPolicy::Select) || record.fault_substituted {
        return None;
    }
    let mut settings: Settings = config.store.clone()?;
    settings.namespace = measurement_namespace(&settings.namespace);
    let goto = record.goto_sha256.as_deref()?;
    let path = std::env::var_os("PATH");
    let solver = pinned_solver("cadical", args, bundle_bin, path.as_deref())?;
    let store = Store::open(&settings).ok()?;
    let now = unix_ms();
    let start = Instant::now();
    let lookup_deadline =
        start + (deadline.saturating_duration_since(start) / 10).min(SELECTION_BUDGET);
    let remaining = || {
        u64::try_from(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis(),
        )
        .unwrap_or(u64::MAX)
    };
    let suitable = |header: &Header| {
        fresh(header, now)
            && store::fits(
                header,
                config.harness_memory_max.min(config.budget),
                remaining(),
                settings.harness_timeout_ms,
            )
            .is_ok()
    };
    let baseline_key = store::key(&settings, args, goto, &solver);
    let baseline = store.get(&baseline_key, lookup_deadline, suitable)?.header;
    let checks = baseline.checks_sha256.as_deref()?;
    let mut best_ms = baseline.cbmc_ms;
    let mut choice = None;
    for (name, flags) in [("kissat", KISSAT), ("minisat", MINISAT)] {
        let Some(candidate) = candidate_args(args, flags) else {
            continue;
        };
        let Some(identity) = pinned_solver(name, &candidate, bundle_bin, path.as_deref()) else {
            continue;
        };
        let key = store::key(&settings, &candidate, goto, &identity);
        let candidate_is_better = |header: &Header| {
            suitable(header)
                && header.exit_code == baseline.exit_code
                && header.checks_sha256.as_deref() == Some(checks)
                && improves(header.cbmc_ms, baseline.cbmc_ms)
                && header.cbmc_ms < best_ms
        };
        if let Some(measured) = store.get(&key, lookup_deadline, candidate_is_better) {
            best_ms = measured.header.cbmc_ms;
            choice = Some((
                candidate,
                SolverChoice {
                    name: name.into(),
                    identity,
                    measurement_key: key,
                    baseline_key: baseline_key.clone(),
                    checks_sha256: checks.into(),
                },
            ));
        }
    }
    choice.filter(|_| crate::discovery::is_unpinned(Path::new(&record.goto_file), lookup_deadline))
}

pub(super) fn checks_agree(record: &Record) -> bool {
    record.solver_choice.as_ref().is_none_or(|choice| {
        record
            .output
            .as_ref()
            .and_then(|output| output.checks_sha256.as_deref())
            == Some(&choice.checks_sha256)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervise::Memory;
    use sha2::{Digest as _, Sha256};

    fn private_directory_named(name: &str) -> std::io::Result<std::path::PathBuf> {
        use std::os::unix::fs::DirBuilderExt as _;
        let root = std::env::temp_dir().join(format!(
            "sail-kani-solver-selection-{name}-{}",
            std::process::id()
        ));
        std::fs::DirBuilder::new().mode(0o700).create(&root)?;
        Ok(root)
    }

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn measurement(key: String, when: u64, ms: u64, fingerprint: &str) -> Header {
        Header {
            kind: "sail-kani-cbmc-entry".into(),
            version: store::VERSION,
            key,
            exit_code: 0,
            stdout_bytes: 2,
            stdout_sha256: format!("{:x}", Sha256::digest(b"[]")),
            stderr_bytes: 0,
            stderr_sha256: format!("{:x}", Sha256::digest(b"")),
            created_unix_ms: when,
            cbmc_ms: ms,
            checks_sha256: Some(fingerprint.into()),
            peak_bytes: 1 << 26,
            memory: Memory::Cgroup,
        }
    }

    #[test]
    fn a_candidate_must_beat_the_original_by_the_margin() {
        assert!(improves(900, 1000));
        assert!(!improves(901, 1000));
        assert!(!improves(1000, 1000));
        assert!(!improves(1, 0));
        assert!(improves(u64::MAX / 2, u64::MAX));
    }

    #[test]
    fn ordinary_routes_ignore_path_but_an_external_candidate_needs_the_bundle()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let root = private_directory_named("route")?;
        let unrelated = root.join("unrelated");
        std::fs::create_dir(&unrelated)?;
        let executable = unrelated.join("kissat");
        std::fs::write(&executable, b"wrong binary")?;
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700))?;
        let path = std::env::join_paths([&unrelated])?;
        let original = args(CADICAL);
        let candidate = args(KISSAT);
        assert_eq!(
            pinned_solver("cadical", &original, &root, Some(&path)).as_deref(),
            Some("builtin:cadical")
        );
        assert!(store::solver(&candidate, Some(&path)).is_ok());
        assert!(pinned_solver("kissat", &candidate, &root, Some(&path)).is_none());
        assert!(pinned_solver("kissat", &candidate, &unrelated, Some(&path)).is_none());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn selection_requires_exact_fresh_compatible_runs_and_an_unpinned_harness()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = private_directory_named("measurements")?;
        let goto_file = root.join("harness.out");
        let metadata = root.join("case.kani-metadata.json");
        let set_pin = |value: serde_json::Value| {
            std::fs::write(
                &metadata,
                serde_json::to_vec(&serde_json::json!({
                    "proof_harnesses": [{
                        "goto_file": "harness.symtab.out",
                        "attributes": { "solver": value },
                    }],
                }))?,
            )
        };
        set_pin(serde_json::Value::Null)?;
        let now = unix_ms();
        let fingerprint = "a".repeat(64);
        let record = Record {
            goto_file: goto_file.to_string_lossy().into_owned(),
            goto_sha256: Some("goto1".into()),
            ..Record::default()
        };
        let policy = Settings {
            root: root.join("store").to_string_lossy().into_owned(),
            namespace: "remembered-best-v1:scope".into(),
            tools: "pinned-tools".into(),
            max_bytes: 1 << 30,
            harness_timeout_ms: Some(30_000),
        };
        let mut config = Config {
            kind: super::super::CONFIG_KIND.into(),
            version: 1,
            deadline_unix_ms: now + 30_000,
            harness_memory_max: 1 << 30,
            budget: 2 << 30,
            headroom_percent: 115,
            priors: std::collections::BTreeMap::new(),
            fault_substitute: None,
            store: Some(policy.clone()),
            solver_policy: Some(SolverPolicy::Select),
            capture_checks: false,
            harness_timeout_ms: None,
        };
        let mut training = policy.clone();
        training.namespace = measurement_namespace(&policy.namespace);
        let store = Store::open(&training)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let original = args(&["--sat-solver", "cadical", &record.goto_file, "--json-ui"]);
        let alternate = args(&[&record.goto_file, "--json-ui"]);
        let baseline = store::key(&training, &original, "goto1", "builtin:cadical");
        let candidate = store::key(&training, &alternate, "goto1", "builtin:default");
        assert_ne!(
            candidate,
            store::key(&policy, &alternate, "goto1", "builtin:default")
        );
        let put = |key, when, ms, fingerprint| {
            store.put(
                &measurement(key, when, ms, fingerprint),
                &b"[]"[..],
                &b""[..],
                deadline,
            )
        };
        assert!(choose(&config, &original, &record, &root, deadline).is_none());
        put(baseline, now, 1000, &fingerprint)?;
        let different = "b".repeat(64);
        put(candidate.clone(), now, 300, &different)?;
        assert!(choose(&config, &original, &record, &root, deadline).is_none());
        put(
            candidate.clone(),
            now.saturating_sub(MAX_AGE_MS + 1),
            300,
            &fingerprint,
        )?;
        assert!(choose(&config, &original, &record, &root, deadline).is_none());
        // Faster, but within the noise margin of one sample each.
        put(candidate.clone(), now, 950, &fingerprint)?;
        assert!(choose(&config, &original, &record, &root, deadline).is_none());
        put(candidate.clone(), now, 901, &fingerprint)?;
        assert!(choose(&config, &original, &record, &root, deadline).is_none());
        put(candidate, now, 300, &fingerprint)?;
        let (actual, choice) =
            choose(&config, &original, &record, &root, deadline).ok_or("no candidate")?;
        assert_eq!(actual, alternate);
        assert_eq!(choice.name, "minisat");
        assert_eq!(choice.identity, "builtin:default");
        assert_eq!(choice.checks_sha256, fingerprint);
        let changed = Record {
            goto_sha256: Some("goto2".into()),
            ..record.clone()
        };
        assert!(choose(&config, &original, &changed, &root, deadline).is_none());
        config.solver_policy = Some(SolverPolicy::Measure);
        assert!(choose(&config, &original, &record, &root, deadline).is_none());
        config.solver_policy = Some(SolverPolicy::Select);
        set_pin(serde_json::json!("cadical"))?;
        assert!(choose(&config, &original, &record, &root, deadline).is_none());
        std::fs::remove_dir_all(root)?;
        Ok(())
    }
}
