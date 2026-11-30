//! Experimental Kani entry points, outside the Verus run and evidence stores.
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;
use std::sync::Mutex;

use sail_api::bounded::{Backend, Evidence, Integrity, Outcome, SubjectKind};
use serde::Deserialize as _;
use serde_json::{Map, Value, json};

use crate::run::{self, Cancel};
use crate::tools::{Context, ToolResult, project_dir};

const MAX_CAPTURES: usize = 32;
const MAX_HEALTH_BYTES: usize = 2 * 1024 * 1024;
const MAX_SELECTION: usize = 256;

#[derive(Debug, Default)]
pub(super) struct History(Mutex<VecDeque<(String, Vec<u8>)>>);

impl History {
    fn remember(&self, capture: &str, health: &Value) -> bool {
        let (Ok(bytes), Ok(mut records)) = (serde_json::to_vec(health), self.0.lock()) else {
            return false;
        };
        if bytes.len() > MAX_HEALTH_BYTES {
            return false;
        }
        records.retain(|(key, _)| key != capture);
        records.push_back((capture.to_owned(), bytes));
        let mut size = records.iter().map(|(_, bytes)| bytes.len()).sum::<usize>();
        while records.len() > MAX_CAPTURES || size > MAX_HEALTH_BYTES {
            if let Some((_, bytes)) = records.pop_front() {
                size -= bytes.len();
            }
        }
        true
    }

    fn get(&self, capture: &str) -> Option<Value> {
        let records = self.0.lock().ok()?;
        let (_, bytes) = records.iter().find(|(key, _)| key == capture)?;
        serde_json::from_slice(bytes).ok()
    }
}

pub(super) fn definitions() -> [Value; 2] {
    let selection = || json!({"type":"array","maxItems":MAX_SELECTION,"items":{"type":"string","minLength":1,"maxLength":4096}});
    [
        json!({
            "name": "kani_verify",
            "title": "Kani bounded verification",
            "description": "Experimental: run Sail's bounded Kani candidate over a Cargo project. Returns the original per-harness bounded evidence, native outcomes, solver, assumptions, bounds and provenance. No ordinary verification or currentness claim. Requires the pinned Kani runtime and supported host.",
            "inputSchema": {"type":"object","additionalProperties":false,"properties":{
                "project_dir": {"type":"string","description":"Cargo project directory; defaults to the server working directory."},
                "harnesses": selection(),
                "jobs": {"type":"integer","minimum":1,"maximum":u32::MAX},
                "unwind": {"type":"integer","minimum":1,"maximum":u32::MAX},
                "timeout_ms": {"type":"integer","minimum":1,"maximum":86_400_000},
                "solver": {"type":"string"},
                "solver_policy": {"type":"string","enum":["remembered-best"],
                    "description":"Opt in to selecting a solver from applicable matching prior measurements."},
                "harness_timeout": {"type":"string"},
                "memory_max": {"type":"string"},
                "harness_memory_max": {"type":"string"},
                "packages": selection(),
                "features": selection(),
                "unstable": selection(),
                "workspace": {"type":"boolean"},
                "all_features": {"type":"boolean"},
                "no_default_features": {"type":"boolean"},
                "no_receipts": {"type":"boolean"},
                "no_store": {"type":"boolean"}
            }},
            "annotations": {"readOnlyHint":false,"destructiveHint":false,"openWorldHint":false}
        }),
        json!({
            "name": "kani_health",
            "title": "Recorded Kani harness health",
            "description": "Experimental: return recorded bounded Kani harness costs and available limit observations for a capture from kani_verify in this server session. Reads historical measurements without running Kani or checking currentness. Missing measurements are null.",
            "inputSchema": {"type":"object","additionalProperties":false,"required":["capture"],"properties":{
                "capture":{"type":"string","description":"Exact capture identifier returned by kani_verify."}
            }},
            "annotations": {"readOnlyHint":true,"openWorldHint":false}
        }),
    ]
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
enum SolverPolicy {
    RememberedBest,
}

#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag maps independently to a CLI switch"
)]
struct Request {
    project_dir: Option<String>,
    harnesses: Vec<String>,
    jobs: Option<u32>,
    unwind: Option<u32>,
    timeout_ms: Option<u64>,
    solver: Option<String>,
    solver_policy: Option<SolverPolicy>,
    harness_timeout: Option<String>,
    memory_max: Option<String>,
    harness_memory_max: Option<String>,
    packages: Vec<String>,
    features: Vec<String>,
    unstable: Vec<String>,
    workspace: bool,
    all_features: bool,
    no_default_features: bool,
    no_receipts: bool,
    no_store: bool,
}

impl Request {
    fn command(&self) -> Result<Vec<String>, &'static str> {
        let mut args = ["verify", "--backend", "kani", "--output", "json"]
            .map(String::from)
            .to_vec();
        if let Some(SolverPolicy::RememberedBest) = self.solver_policy {
            args.extend(["--solver-policy".to_owned(), "remembered-best".to_owned()]);
        }
        for (flag, value) in [
            ("--jobs", self.jobs.map(u64::from)),
            ("--unwind", self.unwind.map(u64::from)),
            ("--timeout-ms", self.timeout_ms),
        ] {
            if let Some(value) = value {
                if value == 0 || (flag == "--timeout-ms" && value > 86_400_000) {
                    return Err("invalid jobs, unwind or timeout_ms");
                }
                args.extend([flag.to_owned(), value.to_string()]);
            }
        }
        for (flag, values) in [
            ("--harness", self.harnesses.as_slice()),
            ("--package", self.packages.as_slice()),
            ("--features", self.features.as_slice()),
            ("-Z", self.unstable.as_slice()),
            ("--solver", self.solver.as_slice()),
            ("--harness-timeout", self.harness_timeout.as_slice()),
            ("--memory-max", self.memory_max.as_slice()),
            ("--harness-memory-max", self.harness_memory_max.as_slice()),
        ] {
            if values.len() > MAX_SELECTION {
                return Err("too many values for one option");
            }
            for value in values {
                if value.is_empty()
                    || value.len() > 4096
                    || value.starts_with('-')
                    || value.chars().any(char::is_control)
                {
                    return Err("options must be nonempty literal values");
                }
                args.extend([flag.to_owned(), value.clone()]);
            }
        }
        for (flag, set) in [
            ("--workspace", self.workspace),
            ("--all-features", self.all_features),
            ("--no-default-features", self.no_default_features),
            ("--no-receipts", self.no_receipts),
            ("--no-store", self.no_store),
        ] {
            if set {
                args.push(flag.to_owned());
            }
        }
        Ok(args)
    }
}

pub(super) fn verify(ctx: &Context, args: &Map<String, Value>, cancel: &Cancel) -> ToolResult {
    if args.values().any(Value::is_null) {
        return failure(
            "SAIL6390",
            "omit unspecified options instead of passing null",
            None,
        );
    }
    let request = match Request::deserialize(serde::de::value::MapDeserializer::new(
        args.iter().map(|(key, value)| (key.as_str(), value)),
    )) {
        Ok(request) => request,
        Err(error) => return failure("SAIL6390", &error.to_string(), None),
    };
    let command = match request.command() {
        Ok(command) => command,
        Err(error) => return failure("SAIL6390", error, None),
    };
    let project = match project_dir(ctx, request.project_dir.as_deref()) {
        Ok(project) => project,
        Err(error) => return failure("SAIL6390", &error.text, None),
    };
    let run = match run::run_kani(&ctx.config.sail, &command, &project, cancel) {
        Ok(run) => run,
        Err(error) => return failure("SAIL6390", &error.to_string(), None),
    };
    let Some((report, capture_health)) =
        serde_json::from_slice(&run.stdout).ok().and_then(|report| {
            checked_report(&report, run.exit_code, &request).map(|health| (report, health))
        })
    else {
        return failure("SAIL6390", "no admissible bounded Kani report", Some(&run));
    };
    let capture = report["capture"].as_str().unwrap_or_default();
    let retained = !cancel.is_cancelled() && ctx.kani_history.remember(capture, &capture_health);
    let text = match run.exit_code {
        Some(0) => "Experimental Kani bounded success for the selected harnesses.",
        Some(1) => {
            "Experimental Kani reported a counterexample, another completed bounded outcome or a construct Kani cannot model (no claim)."
        }
        _ => "Experimental Kani reported at least one harness without an admitted claim.",
    };
    ToolResult::ok(
        text.to_owned(),
        json!({
            "project_dir": project, "capture": capture, "duration_ms": wall_ms(&run),
            "exit_code": run.exit_code, "health_retained": retained, "report": report
        }),
    )
}

fn wall_ms(run: &run::Outcome) -> u64 {
    u64::try_from(run.duration.as_millis()).unwrap_or(u64::MAX)
}

fn failure(code: &str, detail: &str, run: Option<&run::Outcome>) -> ToolResult {
    ToolResult::error(
        format!("{code}: {detail}. No bounded claim."),
        json!({
            "code": code, "error": detail, "claim": null,
            "exit_code": run.and_then(|run| run.exit_code),
            "duration_ms": run.map(wall_ms),
            "stderr": run.map(|run| run.stderr_tail.as_str())
        }),
    )
}

pub(super) fn health(ctx: &Context, args: &Map<String, Value>) -> ToolResult {
    let capture = args
        .get("capture")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    if args.len() != 1 || capture.is_none() {
        return failure(
            "SAIL6391",
            "supply the exact capture returned by kani_verify",
            None,
        );
    }
    if let Some(health) = capture.and_then(|capture| ctx.kani_history.get(capture)) {
        return ToolResult::ok(
            "Recorded experimental Kani health. Source currentness is unassessed.".to_owned(),
            health,
        );
    }
    failure(
        "SAIL6391",
        "capture health is unavailable in this server session",
        None,
    )
}

fn checked_report(report: &Value, exit: Option<i32>, request: &Request) -> Option<Value> {
    let capture = report["capture"].as_str()?;
    if report["version"] != 1
        || report["backend"] != "kani"
        || report["experimental"] != true
        || report["proof_authority"] != false
        || report["currentness_authority"] != false
        || !report["input_closure_authenticated"].is_boolean()
        || !report["receipt"]["status"].is_string()
        || !Path::new(capture).is_absolute()
    {
        return None;
    }
    let single = request.harnesses.len() == 1 && request.jobs.is_none();
    let rows = match (single, report["kind"].as_str()?) {
        (true, "sail-kani-bounded-result") => std::slice::from_ref(report),
        (false, "sail-kani-bounded-batch") => {
            let selection = if request.harnesses.is_empty() {
                json!("all")
            } else {
                json!(request.harnesses)
            };
            if report["selection"] != selection {
                return None;
            }
            report["harnesses"].as_array()?.as_slice()
        }
        _ => return None,
    };

    // A harness is its name and crate: two crates may define the same name.
    let mut ids = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut counts = BTreeMap::from([
        ("bounded_success", 0),
        ("counterexample", 0),
        ("bound_insufficient", 0),
        ("expected_panic_missing", 0),
        ("unsupported", 0),
        ("refused", 0),
    ]);
    let mut harnesses = Vec::with_capacity(rows.len());
    for row in rows {
        let (name, krate, outcome, item) = checked_harness(row, single)?;
        if !ids.insert((name, krate)) {
            return None;
        }
        names.insert(name);
        *counts.get_mut(outcome)? += 1;
        harnesses.push(item);
    }
    if names.is_empty()
        || (!request.harnesses.is_empty()
            && names != request.harnesses.iter().map(String::as_str).collect())
        || (!single && report["counts"] != json!(counts))
    {
        return None;
    }
    let expected_exit = if counts["refused"] > 0 {
        2
    } else {
        i32::from(counts["bounded_success"] != rows.len())
    };
    if exit != Some(expected_exit) {
        return None;
    }
    Some(json!({
        "kind": "sail-kani-health", "version": 1, "experimental": true,
        "capture": capture, "backend": "kani", "proof_authority": false,
        "currentness_authority": false, "memory_supervision": report["memory_supervision"],
        "input_closure_authenticated": report["input_closure_authenticated"],
        "receipt": report["receipt"], "harnesses": harnesses
    }))
}

fn checked_harness(row: &Value, single: bool) -> Option<(&str, &str, &str, Value)> {
    let name = row["harness"].as_str()?;
    let krate = row["crate"].as_str().filter(|krate| !krate.is_empty())?;
    let evidence = Evidence::deserialize(&row["evidence"]).ok()?;
    let tier = evidence.tier.map_or(Value::Null, |_| json!("bounded"));
    if row["backend"] != "kani"
        || row.get("evidence_tier")? != &tier
        || evidence.subject.backend != Backend::Kani
        || evidence.subject.kind != SubjectKind::Harness
        || evidence.subject.id != name
        || evidence.subject.namespace.as_deref() != Some(krate)
        || !row["health"].is_object()
    {
        return None;
    }
    let native = row["observation"]["outcome"].as_str();
    if !single && row.get("outcome")?.as_str() != native {
        return None;
    }
    let outcome = match native {
        Some("bounded_success") if evidence.outcome == Outcome::Success => "bounded_success",
        Some("counterexample") if evidence.outcome == Outcome::Counterexample => "counterexample",
        Some("expected_panic_missing") if evidence.outcome == Outcome::Counterexample => {
            "expected_panic_missing"
        }
        Some("bound_insufficient") if evidence.outcome == Outcome::BoundInsufficient => {
            "bound_insufficient"
        }
        // Kani reached something it cannot model: a supervised run with no
        // claim and no tier.
        Some("unsupported")
            if evidence.outcome == Outcome::Unsupported && evidence.tier.is_none() =>
        {
            "unsupported"
        }
        None if !single
            && row.get("observation")?.is_null()
            && row["refusal"].is_string()
            && !evidence.outcome.completed() =>
        {
            "refused"
        }
        _ => return None,
    };
    if outcome != "refused"
        && (row["supervision"]["verdict"] != "clean"
            || evidence.integrity != Integrity::Supervised
            || row["observation"]["harness"] != name
            || row["observation"]["crate"] != krate)
    {
        return None;
    }
    Some((
        name,
        krate,
        outcome,
        json!({
            "harness": name, "crate": krate, "outcome": native, "evidence_outcome": evidence.outcome,
            "evidence_tier": tier, "integrity": evidence.integrity, "provenance": row["evidence"]["provenance"],
            "solver": row["solver"], "health": row["health"], "refusal": row["refusal"]
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn success() -> Value {
        json!({
            "kind": "sail-kani-bounded-result", "version": 1, "backend": "kani",
            "experimental": true, "capture": "/captures/1", "harness": "proof::one", "crate": "pkg",
            "proof_authority": false, "currentness_authority": false,
            "input_closure_authenticated": true,
            "receipt": {"status": "hit", "signer": "1234567890abcdef"},
            "evidence_tier": "bounded",
            "observation": {"outcome": "bounded_success", "harness": "proof::one", "crate": "pkg"},
            "evidence": {
                "subject": {"backend":"kani","kind":"harness","id":"proof::one","namespace":"pkg"},
                "tier":"bounded","outcome":"success","strength":"bounded",
                "sufficiency":"not_established","bounds":[],"assumptions":[],"modes":[],
                "checks":{},"witness":null,"tools":[{"name":"kani","version":null,"sha256":null}],
                "integrity":"supervised","provenance":"receipt_local","cost":{}
            },
            "solver":{"name":"kissat","source":"remembered_best"},
            "supervision":{"verdict":"clean"},
            "health":{"cbmc_ms": 5, "cbmc_source":"receipt_original"}
        })
    }

    #[test]
    fn preserves_provenance_and_refuses_contradictory_success() {
        let request = Request {
            harnesses: vec!["proof::one".to_owned()],
            ..Request::default()
        };
        let report = success();
        let health = checked_report(&report, Some(0), &request);
        assert!(health.is_some(), "{report}");
        let health = health.unwrap_or(Value::Null);
        assert_eq!(health["receipt"]["signer"], "1234567890abcdef");
        assert_eq!(health["harnesses"][0]["provenance"], "receipt_local");
        assert_eq!(
            health["harnesses"][0]["solver"]["source"],
            "remembered_best"
        );
        assert_eq!(health["harnesses"][0]["health"], report["health"]);
        assert!(checked_report(&report, Some(1), &request).is_none());
        for (field, value) in [
            ("proof_authority", json!(true)),
            ("currentness_authority", json!(true)),
            ("evidence_tier", json!("verified")),
            ("harness", json!("wrong")),
            ("crate", json!("other")),
            ("crate", Value::Null),
            ("version", json!(2)),
            ("observation", json!({"outcome":"counterexample"})),
        ] {
            let mut altered = report.clone();
            altered[field] = value;
            assert!(
                checked_report(&altered, Some(0), &request).is_none(),
                "{field}"
            );
        }
    }

    #[test]
    fn refuses_to_turn_partial_batch_into_a_claim() {
        let mut report = success();
        let mut refused = report.clone();
        refused["harness"] = json!("proof::two");
        refused["evidence_tier"] = Value::Null;
        refused["observation"] = Value::Null;
        refused["outcome"] = Value::Null;
        refused["refusal"] = json!("SAIL6340: timed out");
        refused["supervision"] = json!({"verdict":"no_claim","outcome":"timeout"});
        refused["evidence"]["subject"]["id"] = json!("proof::two");
        refused["evidence"]["outcome"] = json!("timeout");
        refused["evidence"]["tier"] = Value::Null;
        refused["evidence"]["strength"] = Value::Null;
        refused["evidence"]["integrity"] = json!("not_established");
        refused["evidence"]["provenance"] = json!("fresh");
        let mut good = report.clone();
        good["outcome"] = json!("bounded_success");
        report["kind"] = json!("sail-kani-bounded-batch");
        report["selection"] = json!(["proof::one", "proof::two"]);
        report["counts"] = json!({"bounded_success":1,"refused":1,"counterexample":0,
            "bound_insufficient":0,"expected_panic_missing":0,"unsupported":0});
        report["harnesses"] = json!([good, refused]);
        let request = Request {
            harnesses: vec!["proof::one".to_owned(), "proof::two".to_owned()],
            ..Request::default()
        };
        let health = checked_report(&report, Some(2), &request).unwrap_or(Value::Null);
        assert_eq!(health["harnesses"][1]["evidence_outcome"], "timeout");
        assert!(health["harnesses"][1]["evidence_tier"].is_null());
        assert!(checked_report(&report, Some(0), &request).is_none());
        report["counts"]["refused"] = json!(0);
        assert!(checked_report(&report, Some(2), &request).is_none());
    }

    /// Two crates that each define `proof::one` give two harnesses, each
    /// with its crate; one crate's harness twice is a contradiction (#853).
    #[test]
    fn same_named_harnesses_of_two_crates_are_two_rows() {
        let refused = |krate: &str| {
            let mut row = success();
            row["crate"] = json!(krate);
            row["evidence_tier"] = Value::Null;
            row["observation"] = Value::Null;
            row["outcome"] = Value::Null;
            row["refusal"] =
                json!("SAIL6314: harness `proof::one` is defined in more than one selected crate");
            row["supervision"] = json!({"verdict":"clean"});
            row["evidence"]["subject"]["namespace"] = json!(krate);
            row["evidence"]["outcome"] = json!("unsupported");
            row["evidence"]["tier"] = Value::Null;
            row["evidence"]["strength"] = Value::Null;
            row["evidence"]["integrity"] = json!("not_established");
            row["evidence"]["provenance"] = json!("fresh");
            row
        };
        let mut report = success();
        report["kind"] = json!("sail-kani-bounded-batch");
        report["selection"] = json!("all");
        report["counts"] = json!({"bounded_success":0,"refused":2,"counterexample":0,
            "bound_insufficient":0,"expected_panic_missing":0,"unsupported":0});
        report["harnesses"] = json!([refused("alpha"), refused("beta")]);
        let request = Request::default();
        let health = checked_report(&report, Some(2), &request);
        assert!(health.is_some(), "{report}");
        let health = health.unwrap_or(Value::Null);
        assert_eq!(health["harnesses"][0]["crate"], "alpha");
        assert_eq!(health["harnesses"][1]["crate"], "beta");
        // Selected by name, as Kani's `--harness` selects both.
        let named = Request {
            harnesses: vec!["proof::one".to_owned()],
            jobs: Some(2),
            ..Request::default()
        };
        report["selection"] = json!(["proof::one"]);
        assert!(checked_report(&report, Some(2), &named).is_some());
        report["harnesses"] = json!([refused("alpha"), refused("alpha")]);
        assert!(checked_report(&report, Some(2), &named).is_none());
        // The evidence must name the row's crate.
        let mut mismatched = refused("beta");
        mismatched["evidence"]["subject"]["namespace"] = json!("alpha");
        report["harnesses"] = json!([refused("alpha"), mismatched]);
        assert!(checked_report(&report, Some(2), &named).is_none());
    }

    /// A batch row for a harness that reached a construct Kani cannot model.
    fn unsupported(name: &str) -> Value {
        let mut row = success();
        row["harness"] = json!(name);
        row["outcome"] = json!("unsupported");
        row["evidence_tier"] = Value::Null;
        row["observation"] = json!({"outcome": "unsupported", "harness": name, "crate": "pkg"});
        row["evidence"]["subject"]["id"] = json!(name);
        row["evidence"]["outcome"] = json!("unsupported");
        row["evidence"]["tier"] = Value::Null;
        row["evidence"]["strength"] = Value::Null;
        row["evidence"]["provenance"] = json!("fresh");
        row
    }

    #[test]
    fn health_counts_an_unsupported_harness_as_no_claim() {
        let mut report = success();
        let mut good = report.clone();
        good["outcome"] = json!("bounded_success");
        report["kind"] = json!("sail-kani-bounded-batch");
        report["selection"] = json!("all");
        report["counts"] = json!({"bounded_success":1,"unsupported":1,"refused":0,
            "counterexample":0,"bound_insufficient":0,"expected_panic_missing":0});
        report["harnesses"] = json!([good, unsupported("proof::two")]);
        let request = Request::default();
        let health = checked_report(&report, Some(1), &request);
        assert!(health.is_some(), "{report}");
        let health = health.unwrap_or(Value::Null);
        assert_eq!(health["harnesses"][1]["outcome"], "unsupported");
        assert_eq!(health["harnesses"][1]["evidence_outcome"], "unsupported");
        assert!(health["harnesses"][1]["evidence_tier"].is_null());
        // Not a success, and never a refusal: the exit status is 1.
        assert!(checked_report(&report, Some(0), &request).is_none());
        assert!(checked_report(&report, Some(2), &request).is_none());
        // Counts that omit or misplace it are refused.
        let mut miscounted = report.clone();
        miscounted["counts"]["unsupported"] = json!(0);
        miscounted["counts"]["counterexample"] = json!(1);
        assert!(checked_report(&miscounted, Some(1), &request).is_none());
        // An unsupported row may not carry a tier or a completed evidence outcome.
        for (field, value) in [
            ("evidence_tier", json!("bounded")),
            ("evidence", {
                let mut evidence = unsupported("proof::two")["evidence"].clone();
                evidence["outcome"] = json!("counterexample");
                evidence
            }),
        ] {
            let mut altered = report.clone();
            altered["harnesses"][1][field] = value;
            assert!(
                checked_report(&altered, Some(1), &request).is_none(),
                "{field}"
            );
        }
        // A single harness run reports it the same way.
        let mut single = unsupported("proof::one");
        single["kind"] = json!("sail-kani-bounded-result");
        let request = Request {
            harnesses: vec!["proof::one".to_owned()],
            ..Request::default()
        };
        let health = checked_report(&single, Some(1), &request).unwrap_or(Value::Null);
        assert_eq!(health["harnesses"][0]["evidence_outcome"], "unsupported");
    }

    #[test]
    fn remembered_best_requires_an_explicit_typed_opt_in() -> Result<(), Box<dyn std::error::Error>>
    {
        let ordinary = Request::deserialize(&json!({}))?.command()?;
        assert_eq!(
            ordinary,
            ["verify", "--backend", "kani", "--output", "json"]
        );

        let policy =
            Request::deserialize(&json!({"solver_policy":"remembered-best","solver":"kissat"}))?
                .command()?;
        assert_eq!(
            policy,
            [
                "verify",
                "--backend",
                "kani",
                "--output",
                "json",
                "--solver-policy",
                "remembered-best",
                "--solver",
                "kissat"
            ]
        );

        for invalid in [
            json!("remembered_best"),
            json!("default"),
            json!(true),
            json!(1),
        ] {
            assert!(Request::deserialize(&json!({"solver_policy": invalid})).is_err());
        }
        Ok(())
    }

    #[test]
    fn retains_only_bounded_session_history() {
        let history = History::default();
        for item in 0..=MAX_CAPTURES {
            assert!(history.remember(&format!("/capture/{item}"), &json!(item)));
        }
        assert!(history.get("/capture/0").is_none());
        assert_eq!(history.get("/capture/1"), Some(json!(1)));
        assert!(history.get("/different/path").is_none());
        assert!(!history.remember("/large", &json!("x".repeat(MAX_HEALTH_BYTES))));
        assert!(history.get("/large").is_none());
    }
}
