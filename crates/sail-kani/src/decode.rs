//! Closed producer and exact single-harness admission.
use std::collections::{BTreeMap, BTreeSet};

use sail_api::assurance::EvidenceTier;
use serde_json::Value;

use crate::{
    CBMC_VERSION, Error, HarnessId, KANI_VERSION, MAX_CAPTURE_BYTES, Observation, Outcome, refuse,
};

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a [Value], Error> {
    value[key]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| refuse(format!("missing {key} inventory")))
}

fn one<'a>(values: &'a [Value], key: &str, harness: &str) -> Result<&'a Value, Error> {
    let [value] = values else {
        return Err(refuse("expected exactly one selected harness record"));
    };
    if value[key].as_str() != Some(harness) {
        return Err(refuse("selected harness identity differs"));
    }
    Ok(value)
}

fn producer(document: &Value) -> Result<(), Error> {
    if document["metadata"]["version"] != "1.0"
        || document["metadata"]["kani_version"] != KANI_VERSION
        || document["tools"]["kani"] != KANI_VERSION
        || document["tools"]["cbmc"] != format!("{CBMC_VERSION} (cbmc-{CBMC_VERSION})")
    {
        return Err(refuse("unsupported Kani export or backend producer"));
    }
    Ok(())
}

/// The record for `harness` among several: exactly one entry must carry it.
fn find<'a>(values: &'a [Value], key: &str, harness: &str) -> Result<&'a Value, Error> {
    let mut matching = values
        .iter()
        .filter(|value| value[key].as_str() == Some(harness));
    match (matching.next(), matching.next()) {
        (Some(value), None) => Ok(value),
        _ => Err(refuse(
            "expected exactly one record for the selected harness",
        )),
    }
}

pub(super) fn decode(
    harness: &str,
    exit: i32,
    stdout: &[u8],
    export: &[u8],
) -> Result<Observation, Error> {
    if harness.is_empty()
        || harness.len() > 4096
        || stdout.len() > MAX_CAPTURE_BYTES
        || export.len() > MAX_CAPTURE_BYTES
    {
        return Err(refuse("invalid harness or excessive capture"));
    }
    let document = crate::strict_json::parse(export)?;
    producer(&document)?;
    let inventory = array(&document, "harness_metadata")?;
    if let Some(refusal) = shared(inventory, harness) {
        return Err(refusal);
    }
    let metadata = one(inventory, "pretty_name", harness)?;
    let id = identity(metadata)?;
    one(array(&document, "cbmc")?, "harness_id", harness)?;
    let result = one(
        array(&document["verification_results"], "results")?,
        "harness_id",
        harness,
    )?;
    one(array(&document, "error_details")?, "harness_id", harness)?;
    one(array(&document, "property_details")?, "harness_id", harness)?;
    let text = std::str::from_utf8(stdout).map_err(|error| refuse(error.to_string()))?;
    let verdicts: Vec<_> = text
        .lines()
        .filter_map(|line| line.strip_prefix("VERIFICATION:- "))
        .collect();
    match (exit, result["status"].as_str()) {
        (0, Some("Success")) | (1, Some("Failure")) => {}
        _ => {
            return Err(refuse(
                "process and native result disagree or did not complete",
            ));
        }
    }
    let observation = admit(&document, metadata, &id)?;
    if verdicts != [verdict_text(&observation).as_str()] {
        return Err(refuse(
            "textual verdict and selected native result disagree",
        ));
    }
    summary(&document, 1, usize::from(observation.mode.native_success))?;
    Ok(observation)
}

/// The exact `VERIFICATION:-` text Kani prints for an admitted harness:
/// its verdict, and for a `should_panic` harness the reason Kani appends.
fn verdict_text(observation: &Observation) -> String {
    let verdict = if observation.mode.native_success {
        "SUCCESSFUL"
    } else {
        "FAILED"
    };
    if !observation.mode.should_panic {
        return verdict.to_owned();
    }
    let reason = match failed_kind(&observation.failed_checks) {
        FailedKind::None => "encountered no panics, but at least one was expected",
        FailedKind::PanicsOnly => "encountered one or more panics as expected",
        FailedKind::Other => "encountered failures other than panics, which were unexpected",
    };
    format!("{verdict} ({reason})")
}

/// Kani's classification of a harness's failed checks (`FailedProperties`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum FailedKind {
    None,
    PanicsOnly,
    Other,
}

fn failed_kind(failed: &[Value]) -> FailedKind {
    if failed.is_empty() {
        FailedKind::None
    } else if failed.iter().all(|check| check["category"] == "assertion") {
        FailedKind::PanicsOnly
    } else {
        FailedKind::Other
    }
}

/// A failed check that records a limit of Kani itself, not a refuted
/// property: a reached unsupported construct (class `unsupported_construct`,
/// or Kani's own marker text, which its driver matches), a reached function
/// with no definition (Kani rewrites CBMC's check to this text, class
/// `assertion`), or a failed self-check of Kani's code generation (class
/// `sanity_check`). Kani 0.68.0 treats the first two as fundamental failures
/// that leave every other check undetermined. A user message that happens to
/// read the same only loses the claim, never gains one.
fn tool_limitation(check: &Value) -> bool {
    let description = check["description"].as_str().unwrap_or_default();
    matches!(
        check["category"].as_str(),
        Some("unsupported_construct" | "sanity_check")
    ) || description.contains("is not currently supported by Kani")
        || (description.starts_with("Function `")
            && description.ends_with("` with missing definition is unreachable"))
}

/// The verdict forms Kani 0.68.0 prints, with a `should_panic` reason or not.
fn known_verdict(verdict: &str) -> Option<bool> {
    let (head, reason) = match verdict.split_once(" (") {
        Some((head, rest)) => (head, Some(rest.strip_suffix(')')?)),
        None => (verdict, None),
    };
    let success = match head {
        "SUCCESSFUL" => true,
        "FAILED" => false,
        _ => return None,
    };
    match reason {
        None
        | Some(
            "encountered no panics, but at least one was expected"
            | "encountered one or more panics as expected"
            | "encountered failures other than panics, which were unexpected",
        ) => Some(success),
        Some(_) => None,
    }
}

/// One harness of an admitted run, decoded on its own. A refusal applies to
/// this harness only and is never a backend outcome.
#[derive(Debug)]
pub struct Harness {
    /// Exact harness name from the run's own records.
    pub name: String,
    /// The crate that defines the harness, from the run's own records.
    pub crate_name: String,
    /// Kani's native status for this harness: `Success` or `Failure`.
    pub native_status: String,
    /// Kani's reported exit status for a failed harness, such as `timeout`.
    pub native_exit_status: Option<String>,
    /// Kani's own per-harness duration.
    pub duration_ms: Option<u64>,
    /// Kani's GOTO path for this harness, used to find its codegen metadata.
    pub goto_file: Option<String>,
    /// The strict per-harness observation, or why it is not admitted.
    pub observation: Result<Observation, Error>,
}

impl Harness {
    /// The harness's identity: its name and crate.
    #[must_use]
    pub fn id(&self) -> HarnessId {
        HarnessId {
            name: self.name.clone(),
            crate_name: self.crate_name.clone(),
        }
    }
}

/// A harness metadata record's identity: its `pretty_name` and `crate_name`.
fn identity(record: &Value) -> Result<HarnessId, Error> {
    let text = |key: &str| {
        record[key]
            .as_str()
            .filter(|text| !text.is_empty() && text.len() <= 4096)
            .map(str::to_owned)
            .ok_or_else(|| refuse("missing harness identity"))
    };
    Ok(HarnessId {
        name: text("pretty_name")?,
        crate_name: text("crate_name")?,
    })
}

/// The refusal of a harness whose name another crate's harness in the same
/// run shares, naming every crate in `inventory` that defines it. Kani 0.68.0
/// keys its per-harness results, CBMC, error and property records by name
/// alone, so they cannot be attributed to either.
fn ambiguous(name: &str, inventory: &[Value]) -> Error {
    let crates: BTreeSet<_> = inventory
        .iter()
        .filter(|record| record["pretty_name"] == name)
        .filter_map(|record| record["crate_name"].as_str())
        .map(|crate_name| format!("`{crate_name}`"))
        .collect();
    let crates = crates.into_iter().collect::<Vec<_>>().join(", ");
    refuse(format!(
        "SAIL6314: harness `{name}` is defined in more than one selected crate ({crates}), and \
         Kani's export keys its per-harness records by name alone; select one crate with -p for \
         a result"
    ))
}

/// The refusal of a single-harness run whose inventory holds several
/// harnesses all named `harness`: one per crate that defines it.
fn shared(inventory: &[Value], harness: &str) -> Option<Error> {
    (inventory.len() > 1
        && inventory
            .iter()
            .all(|record| record["pretty_name"].as_str() == Some(harness)))
    .then(|| ambiguous(harness, inventory))
}

/// The `SAIL6314` refusal of a single-harness export in which several crates
/// define `harness`, checked on the export alone so that it is reported even
/// when the rest of the run cannot be decoded.
pub(super) fn collision(harness: &str, export: &[u8]) -> Option<Error> {
    let document = crate::strict_json::parse(export).ok()?;
    shared(array(&document, "harness_metadata").ok()?, harness)
}

/// Decode a multi-harness run. Run-level records (producer, summary, exit,
/// textual verdict counts, harness inventory) must all agree, or the whole run
/// is refused. Each harness is then admitted or refused on its own.
pub(super) fn decode_batch(
    selected: Option<&[String]>,
    exit: i32,
    stdout: &[u8],
    export: &[u8],
    max_bytes: usize,
) -> Result<Vec<Harness>, Error> {
    if stdout.len() > max_bytes || export.len() > max_bytes {
        return Err(refuse("excessive capture"));
    }
    let document = crate::strict_json::parse(export)?;
    producer(&document)?;
    let metadata = array(&document, "harness_metadata")?;
    // Each harness is identified by its name and crate; the other records
    // name it only, so each name must occur in them as often as in the
    // inventory.
    let mut ids = BTreeMap::new();
    let mut names: BTreeMap<&str, usize> = BTreeMap::new();
    for record in metadata {
        let id = identity(record)?;
        let name = record["pretty_name"].as_str().unwrap_or_default();
        *names.entry(name).or_insert(0) += 1;
        if ids.insert(id, record).is_some() {
            return Err(refuse("duplicate harness identity"));
        }
    }
    if ids.is_empty() {
        return Err(refuse("the run selected no harness"));
    }
    if let Some(selected) = selected
        && names.keys().copied().collect::<BTreeSet<_>>()
            != selected.iter().map(String::as_str).collect()
    {
        return Err(refuse("selected harnesses differ from the run's harnesses"));
    }
    let results = array(&document["verification_results"], "results")?;
    for (key, values) in [
        ("cbmc", array(&document, "cbmc")?),
        ("error_details", array(&document, "error_details")?),
        ("property_details", array(&document, "property_details")?),
        ("results", results),
    ] {
        let mut counted: BTreeMap<&str, usize> = BTreeMap::new();
        for value in values {
            let id = value["harness_id"].as_str().ok_or_else(|| {
                refuse(format!("{key} records differ from the harness inventory"))
            })?;
            *counted.entry(id).or_insert(0) += 1;
        }
        if counted != names {
            return Err(refuse(format!(
                "{key} records differ from the harness inventory"
            )));
        }
    }
    let successful = results
        .iter()
        .filter(|result| result["status"] == "Success")
        .count();
    let failed = results
        .iter()
        .filter(|result| result["status"] == "Failure")
        .count();
    if successful + failed != ids.len() {
        return Err(refuse("unsupported native harness status"));
    }
    summary(&document, ids.len(), successful)?;
    match (exit, failed) {
        (0, 0) => {}
        (1, failed) if failed > 0 => {}
        _ => return Err(refuse("process exit and native results disagree")),
    }
    let (textual_success, textual_failure) = textual_verdicts(stdout)?;
    if (textual_success, textual_failure) != (successful, failed) {
        return Err(refuse("textual verdicts and native results disagree"));
    }
    ids.into_iter()
        .map(|(id, record)| batch_harness(&document, results, &names, id, record))
        .collect()
}

/// Successful and failed `VERIFICATION:-` lines of a run's output.
fn textual_verdicts(stdout: &[u8]) -> Result<(usize, usize), Error> {
    let text = std::str::from_utf8(stdout).map_err(|error| refuse(error.to_string()))?;
    let (mut success, mut failure) = (0_usize, 0_usize);
    for line in text.lines() {
        let line = thread_prefix(line);
        if let Some(verdict) = line.strip_prefix("VERIFICATION:- ") {
            match known_verdict(verdict) {
                Some(true) => success += 1,
                Some(false) => failure += 1,
                None => return Err(refuse("unsupported textual verdict")),
            }
        }
    }
    Ok((success, failure))
}

/// One harness of a batch whose run-level records agree. A harness whose
/// name another crate's harness shares is reported with no result.
fn batch_harness(
    document: &Value,
    results: &[Value],
    names: &BTreeMap<&str, usize>,
    id: HarnessId,
    record: &Value,
) -> Result<Harness, Error> {
    let goto_file = record["goto_file"].as_str().map(str::to_owned);
    if names.get(id.name.as_str()).copied().unwrap_or(0) != 1 {
        // Every record under this name belongs to one of the crates'
        // harnesses, and none says which.
        let statuses: BTreeSet<_> = results
            .iter()
            .filter(|result| result["harness_id"] == id.name.as_str())
            .filter_map(|result| result["status"].as_str())
            .collect();
        let native_status = match statuses.into_iter().collect::<Vec<_>>().as_slice() {
            [status] => (*status).to_owned(),
            _ => "Ambiguous".to_owned(),
        };
        return Ok(Harness {
            observation: Err(ambiguous(&id.name, array(document, "harness_metadata")?)),
            name: id.name,
            crate_name: id.crate_name,
            native_status,
            native_exit_status: None,
            duration_ms: None,
            goto_file,
        });
    }
    let name = id.name.as_str();
    let result = find(results, "harness_id", name)?;
    let errors = find(array(document, "error_details")?, "harness_id", name)?;
    Ok(Harness {
        native_status: result["status"].as_str().unwrap_or_default().to_owned(),
        native_exit_status: errors["exit_status"].as_str().map(str::to_owned),
        duration_ms: result["duration_ms"].as_u64(),
        goto_file,
        observation: admit(document, record, &id),
        name: id.name,
        crate_name: id.crate_name,
    })
}

/// Strip Kani's `Thread N: ` prefix from a parallel run's output line.
fn thread_prefix(line: &str) -> &str {
    line.strip_prefix("Thread ")
        .and_then(|rest| rest.split_once(": "))
        .filter(|(index, _)| !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(line, |(_, rest)| rest)
}

/// The harness kind Kani 0.68.0 records: a plain proof, or a proof of the
/// named function's contract (`ProofForContract { target_fn: "name" }`, the
/// `Debug` form of the export).
fn harness_kind(kind: &Value) -> Result<Option<String>, Error> {
    match kind.as_str() {
        Some("Proof") => Ok(None),
        Some(text) => text
            .strip_prefix("ProofForContract { target_fn: ")
            .and_then(|rest| rest.strip_suffix(" }"))
            .and_then(|quoted| serde_json::from_str::<String>(quoted).ok())
            .filter(|target| !target.is_empty() && target.len() <= 4096)
            .map(Some)
            .ok_or_else(|| refuse("unsupported harness kind; only proof and proof_for_contract harnesses are admitted")),
        None => Err(refuse("missing harness kind")),
    }
}

/// The solvers of the pinned bundle; any other solver refuses.
fn solver(document: &Value, configuration: &Value) -> Result<(String, Option<String>), Error> {
    let name = configuration["solver"]
        .as_str()
        .filter(|name| matches!(*name, "cadical" | "kissat" | "minisat"))
        .ok_or_else(|| refuse("unsupported or missing SAT solver; the bundle's CaDiCaL, Kissat and MiniSat are admitted"))?;
    // External solvers report their own version; built-in ones report none.
    let reported = document["tools"]["solvers"]
        .as_array()
        .ok_or_else(|| refuse("missing solver inventory"))?
        .iter()
        .filter(|entry| entry["name"] == name)
        .collect::<Vec<_>>();
    let version = match (name, reported.as_slice()) {
        ("kissat", [entry]) => Some(
            entry["version"]
                .as_str()
                .filter(|version| !version.is_empty())
                .ok_or_else(|| refuse("external solver reported no version"))?
                .to_owned(),
        ),
        ("cadical" | "minisat", [entry]) if entry["version"].is_null() => None,
        _ => {
            return Err(refuse(
                "solver inventory contradicts the harness configuration",
            ));
        }
    };
    Ok((name.to_owned(), version))
}

/// Admit one harness, whose name no other harness of the run shares, from a
/// document whose run-level records already agree.
fn admit(document: &Value, metadata: &Value, id: &HarnessId) -> Result<Observation, Error> {
    let harness = id.name.as_str();
    let contract_target = harness_kind(&metadata["attributes"]["kind"])?;
    let should_panic = metadata["attributes"]["should_panic"]
        .as_bool()
        .ok_or_else(|| refuse("missing should_panic attribute"))?;
    let loop_contracts = metadata["has_loop_contracts"]
        .as_bool()
        .ok_or_else(|| refuse("missing loop-contract attribute"))?;
    let contract = metadata["contract"]
        .as_object()
        .filter(|contract| contract.len() == 2)
        .ok_or_else(|| refuse("missing contract record"))?;
    let enforced = contract.get("contracted_function_name");
    let tracker = contract.get("recursion_tracker");
    let recursion = match (&contract_target, enforced, tracker) {
        (None, Some(Value::Null), Some(Value::Null)) => false,
        (Some(_), Some(Value::String(name)), Some(tracker))
            if !name.is_empty() && (tracker.is_null() || tracker.is_string()) =>
        {
            tracker.is_string()
        }
        _ => return Err(refuse("contract record contradicts the harness kind")),
    };
    if metadata["is_automatically_generated"] != false
        || metadata
            .get("is_bounded")
            .is_some_and(|value| value != false)
        || metadata
            .get("is_ctor_based")
            .is_some_and(|value| value != false)
    {
        return Err(refuse(
            "only hand-written proof harnesses are admitted; generated harnesses are not",
        ));
    }
    let cbmc = find(array(document, "cbmc")?, "harness_id", harness)?;
    if cbmc["cbmc_metadata"]["version"] != CBMC_VERSION
        || cbmc["configuration"]["object_bits"].as_u64().is_none()
    {
        return Err(refuse("unsupported or missing CBMC configuration"));
    }
    let (solver, solver_version) = solver(document, &cbmc["configuration"])?;
    let result = find(
        array(&document["verification_results"], "results")?,
        "harness_id",
        harness,
    )?;
    let native_success = match result["status"].as_str() {
        Some("Success") => true,
        Some("Failure") => false,
        _ => return Err(refuse("native result did not complete")),
    };
    let (counts, failed, covers) = inventory(result)?;
    let outcome = outcome(native_success, should_panic, &counts, &failed)?;
    completion(document, harness, native_success, &failed)?;
    let properties = property_counts(document, harness, &counts, checks_len(&counts)?)?;
    Ok(Observation {
        harness: harness.into(),
        crate_name: id.crate_name.clone(),
        outcome,
        evidence_tier: matches!(
            outcome,
            Outcome::BoundedSuccess | Outcome::Counterexample | Outcome::ExpectedPanicMissing
        )
        .then_some(EvidenceTier::Bounded),
        check_counts: counts,
        failed_checks: failed,
        cover_checks: covers,
        mode: crate::Mode {
            native_success,
            should_panic,
            contract_target,
            recursive_contract: recursion,
            loop_contracts,
            solver,
            solver_version,
        },
        harness_metadata: metadata.clone(),
        backend_configuration: cbmc["configuration"].clone(),
        property_details: properties.clone(),
    })
}

fn summary(document: &Value, total: usize, successful: usize) -> Result<(), Error> {
    let summary = &document["verification_results"]["summary"];
    if summary["total_harnesses"] != total
        || summary["executed"] != total
        || summary["status"] != "completed"
        || summary["successful"] != successful
        || summary["failed"] != total - successful
    {
        return Err(refuse(
            "incomplete or contradictory native execution summary",
        ));
    }
    Ok(())
}

fn completion(
    document: &Value,
    harness: &str,
    native_success: bool,
    failed: &[Value],
) -> Result<(), Error> {
    let errors = find(array(document, "error_details")?, "harness_id", harness)?;
    let fields = errors
        .as_object()
        .ok_or_else(|| refuse("missing native error object"))?;
    if errors["has_errors"] != !native_success {
        return Err(refuse(
            "native error status contradicts the selected outcome",
        ));
    }
    if native_success {
        if fields.len() != 2
            || !fields.contains_key("has_errors")
            || !fields.contains_key("harness_id")
        {
            return Err(refuse(
                "successful result has contradictory native error fields",
            ));
        }
        return Ok(());
    }
    // Kani's `FailedProperties` of the failed checks, and its error type.
    let (expected_type, expected_properties) = match failed_kind(failed) {
        FailedKind::None => ("unknown_failure", "None"),
        FailedKind::PanicsOnly => ("assertion_failure", "PanicsOnly"),
        FailedKind::Other => ("verification_failure", "Other"),
    };
    if fields.len() != 5
        || errors["error_type"] != expected_type
        || errors["failed_properties_type"] != expected_properties
        || errors["exit_status"] != "properties_failed"
    {
        return Err(refuse(
            "native error details contradict the failed property categories",
        ));
    }
    Ok(())
}

fn checks_len(counts: &BTreeMap<String, usize>) -> Result<u64, Error> {
    counts.values().try_fold(0_u64, |total, count| {
        total
            .checked_add(u64::try_from(*count).map_err(|error| refuse(error.to_string()))?)
            .ok_or_else(|| refuse("native property inventory overflow"))
    })
}

fn property_counts<'a>(
    document: &'a Value,
    harness: &str,
    counts: &BTreeMap<String, usize>,
    total: u64,
) -> Result<&'a Value, Error> {
    let record = find(array(document, "property_details")?, "harness_id", harness)?;
    let values = &record["property_details"];
    let fields = values
        .as_object()
        .ok_or_else(|| refuse("missing property count object"))?;
    if fields.len() != 10 || values["total_properties"].as_u64() != Some(total) || total == 0 {
        return Err(refuse(
            "native property total differs from its complete check inventory",
        ));
    }
    for (field, status) in [
        ("passed", "Success"),
        ("failed", "Failure"),
        ("unreachable", "Unreachable"),
        ("undetermined", "Undetermined"),
        ("satisfied", "Satisfied"),
        ("unsatisfiable", "Unsatisfiable"),
    ] {
        let count = u64::try_from(counts.get(status).copied().unwrap_or(0))
            .map_err(|error| refuse(error.to_string()))?;
        if values[field].as_u64() != Some(count) {
            return Err(refuse(
                "native property status counts contradict the check inventory",
            ));
        }
    }
    // Code coverage (`-Z source-coverage`) and solver errors are not admitted.
    for field in ["covered", "uncovered", "solver_error"] {
        if values[field].as_u64() != Some(0) {
            return Err(refuse("unsupported or erroneous native property outcome"));
        }
    }
    Ok(values)
}

type Inventory = (BTreeMap<String, usize>, Vec<Value>, Vec<Value>);

/// Check counts by status, the failed checks and the cover checks, each
/// exactly as Kani reports them.
fn inventory(result: &Value) -> Result<Inventory, Error> {
    let checks = array(result, "checks")?;
    if checks.is_empty() {
        return Err(refuse("empty native check inventory"));
    }
    let mut ids = BTreeSet::new();
    let mut counts = BTreeMap::new();
    let mut failed = Vec::new();
    let mut covers = Vec::new();
    for check in checks {
        let id = check["id"]
            .as_u64()
            .filter(|id| *id > 0)
            .ok_or_else(|| refuse("missing native check identity"))?;
        if !ids.insert(id) {
            return Err(refuse("duplicate native check identity"));
        }
        let category = check["category"]
            .as_str()
            .filter(|category| !category.is_empty())
            .ok_or_else(|| refuse("native check lacks its property class"))?;
        let cover = category == "cover";
        // Kani turns a cover property's `SUCCESS` into `UNSATISFIABLE` and its
        // `FAILURE` into `SATISFIED`; those two belong to covers only.
        let status = check["status"]
            .as_str()
            .filter(|status| match *status {
                "Success" | "Failure" => !cover,
                "Satisfied" | "Unsatisfiable" => cover,
                "Unreachable" | "Undetermined" => true,
                _ => false,
            })
            .ok_or_else(|| refuse("unsupported, missing or erroneous native check status"))?;
        *counts.entry(status.to_owned()).or_insert(0) += 1;
        if cover {
            covers.push(check.clone());
        }
        if status == "Failure" {
            if check["description"].as_str().is_none() {
                return Err(refuse("failed native check lacks its original diagnostic"));
            }
            failed.push(check.clone());
        }
    }
    Ok((counts, failed, covers))
}

/// The bounded outcome of Kani's own verdict. Kani decides success from the
/// failed checks and `should_panic`; every combination it can report maps to
/// one outcome, and any other refuses.
fn outcome(
    native_success: bool,
    should_panic: bool,
    counts: &BTreeMap<String, usize>,
    failed: &[Value],
) -> Result<Outcome, Error> {
    let undetermined = counts.get("Undetermined").copied().unwrap_or(0);
    let kind = failed_kind(failed);
    if native_success {
        let decided = counts
            .iter()
            .any(|(status, count)| status != "Unreachable" && *count > 0);
        let expected = if should_panic {
            kind == FailedKind::PanicsOnly
        } else {
            kind == FailedKind::None
        };
        if !expected || undetermined != 0 || !decided {
            return Err(refuse(
                "successful verdict has unresolved or contradictory checks",
            ));
        }
        return Ok(Outcome::BoundedSuccess);
    }
    match kind {
        FailedKind::None if should_panic && undetermined == 0 => Ok(Outcome::ExpectedPanicMissing),
        FailedKind::None => Err(refuse("failed verdict has no failed native property")),
        FailedKind::PanicsOnly if should_panic => Err(refuse(
            "a should_panic harness failed although every failure is a panic",
        )),
        _ if failed.iter().all(|check| check["category"] == "unwind") => {
            Ok(Outcome::BoundInsufficient)
        }
        // Kani reached something it cannot model and refuted nothing else:
        // every other failure is an unwinding check or, for a `should_panic`
        // harness, an expected panic. No claim (Kani still reports failure).
        _ if failed.iter().any(tool_limitation)
            && failed.iter().all(|check| {
                tool_limitation(check)
                    || check["category"] == "unwind"
                    || (should_panic && check["category"] == "assertion")
            }) =>
        {
            Ok(Outcome::Unsupported)
        }
        // A non-unwinding check failed: a counterexample, whatever else
        // failed with it or is undetermined because of it.
        _ => Ok(Outcome::Counterexample),
    }
}

#[cfg(test)]
mod tests;
