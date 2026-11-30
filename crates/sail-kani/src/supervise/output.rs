//! What the stand-in saw of `cbmc --json-ui` standard output.
//!
//! The bytes are forwarded unchanged. A separate process parses a large
//! private copy so a parser failure cannot interrupt forwarding or change
//! tool exit. A small copy (up to [`IN_PROCESS_LIMIT`]) is parsed in the
//! stand-in, after every byte is forwarded and the tool is reaped, by the
//! same bounded parse the worker uses for small captures.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
#[cfg(test)]
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde::de::{Deserializer, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Observed standard output of one `cbmc` process.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "a flat evidence record: each flag is a separate observation"
)]
pub struct Output {
    /// Bytes read from `cbmc`.
    pub bytes: u64,
    /// SHA-256 of those bytes.
    pub sha256: String,
    /// Every byte read was written to the driver.
    pub forwarded: bool,
    /// The stream reached end of file.
    pub ended: bool,
    /// The private copy was written completely and parsed.
    pub parsed: bool,
    /// One JSON array with one `result` array and one final `cProverStatus`.
    pub complete: bool,
    /// The final `cProverStatus`.
    pub cprover_status: Option<String>,
    /// Number of CBMC results.
    pub results: Option<u64>,
    /// Results by CBMC status.
    pub statuses: BTreeMap<String, u64>,
    /// Exact property, description and status multiset plus completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks_sha256: Option<String>,
    /// Results Kani 0.68.0 shows by default: all but reachability checks,
    /// successful sanity checks and the pointer arithmetic and pointer
    /// primitive classes (`cbmc_property_renderer.rs`).
    pub shown: Option<u64>,
    /// The first `ERROR` messages, shortened.
    pub errors: Vec<String>,
    /// Why the stream is not complete.
    pub problems: Vec<String>,
}

#[derive(Deserialize)]
struct Element<D> {
    #[serde(rename = "cProverStatus")]
    status: Option<String>,
    #[serde(rename = "messageType")]
    message_type: Option<String>,
    #[serde(rename = "messageText")]
    message_text: Option<serde_json::Value>,
    result: Option<Vec<Property<D>>>,
}

#[derive(Deserialize)]
struct Property<D> {
    #[serde(rename = "property")]
    id: String,
    description: Option<D>,
    status: String,
}

struct Summary<D> {
    statuses: Vec<String>,
    results: Vec<Vec<Property<D>>>,
    errors: Vec<String>,
    elements: u64,
    status_last: bool,
}

impl<'de, D: Deserialize<'de>> Deserialize<'de> for Summary<D> {
    fn deserialize<S: Deserializer<'de>>(deserializer: S) -> Result<Self, S::Error> {
        deserializer.deserialize_seq(SummaryVisitor(std::marker::PhantomData))
    }
}

struct SummaryVisitor<D>(std::marker::PhantomData<D>);

impl<'de, D: Deserialize<'de>> Visitor<'de> for SummaryVisitor<D> {
    type Value = Summary<D>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CBMC's JSON-UI array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut summary = Summary {
            statuses: Vec::new(),
            results: Vec::new(),
            errors: Vec::new(),
            elements: 0,
            status_last: false,
        };
        while let Some(element) = seq.next_element::<Element<D>>()? {
            summary.elements += 1;
            summary.status_last = false;
            if let Some(status) = element.status {
                summary.statuses.push(status);
                summary.status_last = true;
            }
            if element.message_type.as_deref() == Some("ERROR") && summary.errors.len() < 4 {
                let text = match element.message_text {
                    Some(serde_json::Value::String(text)) => text,
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                summary.errors.push(text.chars().take(200).collect());
            }
            if let Some(result) = element.result {
                summary.results.push(result);
            }
        }
        Ok(summary)
    }
}

/// The property class Kani derives from a CBMC property identifier
/// (`<function>.<class>.<counter>`, as `cbmc_output_parser.rs` parses it).
fn class(property: &str) -> &str {
    if property.ends_with(".recursion") {
        return "recursion";
    }
    let mut parts = property.rsplitn(3, '.');
    let _counter = parts.next();
    match parts.next() {
        Some(class)
            if !class.is_empty()
                && class
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_' || byte == b'-') =>
        {
            class
        }
        _ => "",
    }
}

fn hidden<D>(property: &Property<D>) -> bool {
    let class = class(&property.id);
    class == "reachability_check"
        || (class == "sanity_check" && property.status == "SUCCESS")
        || class.contains("pointer_arithmetic")
        || class.contains("pointer_primitives")
}

/// The result of parsing one `cbmc` output stream.
struct Parsed<D>(Result<Summary<D>, String>);

/// Parse a whole `cbmc --json-ui` stream: one JSON array and nothing after it.
fn parse<D: serde::de::DeserializeOwned>(reader: impl std::io::Read) -> Parsed<D> {
    parse_json(serde_json::Deserializer::from_reader(reader))
}

fn parse_json<'de, R: serde_json::de::Read<'de>, D: Deserialize<'de>>(
    mut deserializer: serde_json::Deserializer<R>,
) -> Parsed<D> {
    Parsed(
        Summary::deserialize(&mut deserializer)
            .and_then(|summary| {
                deserializer.end()?;
                Ok(summary)
            })
            .map_err(|error| format!("output is not one JSON array: {error}")),
    )
}

const SUMMARY_LIMIT: usize = 64 * 1024;
const SMALL_CAPTURE_LIMIT: usize = 32 * 1024 * 1024;
/// Captures up to this size are parsed in the stand-in instead of a separate
/// parser process: starting the worker costs more than parsing them, and the
/// bounded buffer is too small to matter to the driver's memory.
pub(super) const IN_PROCESS_LIMIT: u64 = 4 * 1024 * 1024;

/// The observation of a whole capture held in memory, as the worker makes it
/// for a small capture.
fn from_slice(bytes: &[u8], detailed: bool) -> Output {
    let mut output = Output {
        forwarded: true,
        ended: true,
        ..Output::default()
    };
    if detailed {
        output.apply(
            parse_json(serde_json::Deserializer::from_slice(bytes)),
            fingerprint,
        );
    } else {
        let parsed: Parsed<IgnoredAny> = parse_json(serde_json::Deserializer::from_slice(bytes));
        output.apply(parsed, |_, _| None);
    }
    output
}

/// Analyse a capture of at most [`IN_PROCESS_LIMIT`] bytes in this process,
/// with the worker's parse. Called only after forwarding ended and the tool
/// was reaped; any failure is a missing observation, never a changed stream.
pub(super) fn in_process(
    mut input: std::fs::File,
    deadline: Instant,
    detailed: bool,
) -> Result<Output, String> {
    if Instant::now() >= deadline {
        return Err("the output parser reached its deadline".into());
    }
    let size = input
        .metadata()
        .map_err(|error| format!("cannot read the private output copy: {error}"))?
        .len();
    if size > IN_PROCESS_LIMIT {
        return Err("the output copy exceeds the in-process parse bound".into());
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(
            usize::try_from(size)
                .unwrap_or(usize::MAX)
                .saturating_add(1),
        )
        .map_err(|_| "cannot reserve the output parse buffer".to_owned())?;
    (&mut input)
        .take(IN_PROCESS_LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read the private output copy: {error}"))?;
    if bytes.len() as u64 > IN_PROCESS_LIMIT {
        return Err("the output copy exceeds the in-process parse bound".into());
    }
    Ok(from_slice(&bytes, detailed))
}

/// Analyse captured CBMC output in a separate instance of the supervisor.
pub(super) fn isolated(
    input: impl Into<Stdio>,
    deadline: Instant,
    detailed: bool,
) -> Result<Output, String> {
    if Instant::now() >= deadline {
        return Err("the output parser reached its deadline".into());
    }
    let program = std::env::current_exe()
        .map_err(|error| format!("cannot locate the output parser: {error}"))?;
    let mut worker = Command::new(program)
        .arg0(super::BINARY)
        .arg(if detailed {
            "parse-cbmc-checks"
        } else {
            "parse-cbmc-output"
        })
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start the output parser: {error}"))?;
    let read_summary = worker.stdout.take().and_then(|stdout| {
        std::thread::Builder::new()
            .name("parse-summary".into())
            .spawn(move || {
                let mut bytes = Vec::new();
                stdout
                    .take((SUMMARY_LIMIT + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map(|_| bytes)
            })
            .ok()
    });
    let Some(read_summary) = read_summary else {
        stop(&mut worker);
        return Err("cannot read the output parser summary".into());
    };
    loop {
        match worker.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(status)) => return Err(format!("the output parser failed ({status})")),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(None) => {
                stop(&mut worker);
                return Err("the output parser reached its deadline".into());
            }
            Err(error) => {
                stop(&mut worker);
                return Err(format!("cannot wait for the output parser: {error}"));
            }
        }
    }
    let bytes = read_summary
        .join()
        .map_err(|_| "the output parser reader failed".to_owned())?
        .map_err(|error| format!("unreadable output parser summary: {error}"))?;
    if bytes.len() > SUMMARY_LIMIT {
        return Err("the output parser summary exceeds its bound".into());
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| format!("unreadable output parser summary: {error}"))
}

fn stop(worker: &mut std::process::Child) {
    if worker.kill().is_ok() {
        let _ = worker.wait();
    }
}

/// Process stdin and report a bounded observation on stdout.
pub(super) fn worker(detailed: bool) -> ExitCode {
    #[cfg(target_os = "linux")]
    if std::fs::write("/proc/self/oom_score_adj", "1000").is_err() {
        return ExitCode::FAILURE;
    }
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let small_size = rustix::fs::fstat(&stdin)
        .ok()
        .filter(|stat| {
            rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::RegularFile
        })
        .and_then(|stat| usize::try_from(stat.st_size).ok())
        .filter(|size| *size <= SMALL_CAPTURE_LIMIT);
    let mut bytes = Vec::new();
    let buffer = if small_size.is_some_and(|size| bytes.try_reserve_exact(size + 1).is_ok()) {
        // A capture is complete before the worker opens it. Cap even a file
        // that grows after fstat. Borrowing the bytes is faster than serde's
        // reader path and the whole allocation lives in the worker.
        if (&mut input)
            .take((SMALL_CAPTURE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() > SMALL_CAPTURE_LIMIT
        {
            return ExitCode::FAILURE;
        }
        Some(bytes.as_slice())
    } else {
        None
    };
    let output = buffer.map_or_else(
        || streamed(input, detailed),
        |bytes| from_slice(bytes, detailed),
    );
    if let Ok(bytes) = serde_json::to_vec(&output)
        && bytes.len() <= SUMMARY_LIMIT
        && std::io::stdout().lock().write_all(&bytes).is_ok()
    {
        return ExitCode::SUCCESS;
    }
    ExitCode::FAILURE
}

/// The observation of a capture too large to hold, parsed as it is read.
fn streamed(input: impl std::io::Read, detailed: bool) -> Output {
    let mut output = Output {
        forwarded: true,
        ended: true,
        ..Output::default()
    };
    if detailed {
        output.apply(parse(input), fingerprint);
    } else {
        output.apply(parse::<IgnoredAny>(input), |_, _| None);
    }
    output
}

impl Output {
    /// Parse the private copy at `path` into this record.
    #[cfg(test)]
    pub(super) fn parse(&mut self, path: &Path) {
        match std::fs::File::open(path) {
            Ok(file) => {
                let parsed = parse(std::io::BufReader::with_capacity(1 << 16, file));
                self.apply(parsed, |_: &[Property<IgnoredAny>], _| None);
            }
            Err(error) => self
                .problems
                .push(format!("output copy unreadable: {error}")),
        }
    }

    /// Record a parse of the stream.
    fn apply<D>(
        &mut self,
        parsed: Parsed<D>,
        checks: impl FnOnce(&[Property<D>], &str) -> Option<String>,
    ) {
        let summary = match parsed.0 {
            Ok(summary) => summary,
            Err(problem) => {
                self.problems.push(problem);
                return;
            }
        };
        self.parsed = true;
        self.errors = summary.errors;
        if let [status] = summary.statuses.as_slice() {
            self.cprover_status = Some(status.clone());
        }
        if let [results] = summary.results.as_slice() {
            self.results = Some(results.len() as u64);
            let mut statuses = BTreeMap::new();
            for result in results {
                *statuses.entry(result.status.clone()).or_insert(0) += 1;
            }
            self.statuses = statuses;
            if let [status] = summary.statuses.as_slice() {
                self.checks_sha256 = checks(results, status);
            }
            self.shown = Some(results.iter().filter(|result| !hidden(result)).count() as u64);
        }
        if summary.statuses.len() != 1 || !summary.status_last {
            self.problems
                .push("no single final cProverStatus".to_owned());
        }
        if summary.results.len() != 1 {
            self.problems.push(format!(
                "{} result arrays instead of one",
                summary.results.len()
            ));
        }
        if !self.errors.is_empty() {
            self.problems
                .push(format!("CBMC error: {}", self.errors[0]));
        }
        self.complete = self.problems.is_empty() && self.forwarded && self.ended;
    }
}

fn fingerprint(results: &[Property<serde_json::Value>], completion: &str) -> Option<String> {
    let mut entries = results
        .iter()
        .map(|result| {
            if result.id.is_empty()
                || !matches!(
                    result.status.as_str(),
                    "SUCCESS"
                        | "FAILURE"
                        | "UNKNOWN"
                        | "UNREACHABLE"
                        | "UNDETERMINED"
                        | "SATISFIED"
                        | "UNSATISFIABLE"
                        | "COVERED"
                        | "UNCOVERED"
                )
            {
                return None;
            }
            Some((
                result.id.as_str(),
                result.description.as_ref()?.as_str()?,
                result.status.as_str(),
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    entries.sort_unstable();
    let mut digest = Sha256::new();
    let mut field = |text: &str| {
        digest.update((text.len() as u64).to_le_bytes());
        digest.update(text);
    };
    field(completion);
    for (property, description, status) in entries {
        field(property);
        field(description);
        field(status);
    }
    Some(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(text: &str) -> Output {
        let path = std::env::temp_dir().join(format!(
            "sail-kani-output-{}-{}",
            std::process::id(),
            text.len()
        ));
        let _ = std::fs::write(&path, text);
        let mut output = Output {
            forwarded: true,
            ended: true,
            ..Output::default()
        };
        output.parse(&path);
        let _ = std::fs::remove_file(path);
        output
    }

    const COMPLETE: &str = r#"[
  {"program": "CBMC 6.11.0 (cbmc-6.11.0)"},
  {"messageText": "Starting", "messageType": "STATUS-MESSAGE"},
  {"result": [
    {"description": "a", "property": "f.assertion.1", "status": "SUCCESS", "trace": [{"x": 1}]},
    {"description": "r", "property": "f.reachability_check.1", "status": "FAILURE"},
    {"description": "s", "property": "f.sanity_check.1", "status": "SUCCESS"},
    {"description": "p", "property": "f.pointer_arithmetic.2", "status": "SUCCESS"},
    {"description": "q", "property": "f.pointer_primitives.3", "status": "SUCCESS"},
    {"description": "u", "property": "f.unwind.0", "status": "SUCCESS"}
  ]},
  {"cProverStatus": "success"}
]
"#;

    #[test]
    fn check_fingerprint_preserves_descriptions_status_and_multiplicity() {
        let capture = |checks| {
            let text = format!(r#"[{{"result":[{checks}]}},{{"cProverStatus":"failure"}}]"#);
            let mut output = Output {
                forwarded: true,
                ended: true,
                ..Output::default()
            };
            output.apply(parse(text.as_bytes()), fingerprint);
            output.checks_sha256
        };
        let a = r#"{"property":"a","description":"desc","status":"FAILURE"}"#;
        let b = r#"{"property":"b","description":"other","status":"SUCCESS"}"#;
        let original = capture(format!("{a},{b}"));
        assert!(original.is_some());
        assert_eq!(original, capture(format!("{b},{a}")));
        assert!(capture(format!("{a},{}", b.replace("SUCCESS", "ERROR"))).is_none());
        assert_ne!(original, capture(format!("{a},{b},{b}")));
        assert_ne!(
            original,
            capture(format!("{a},{}", b.replace("other", "different")))
        );
        assert_ne!(
            original,
            capture(format!("{a},{}", b.replace("SUCCESS", "FAILURE")))
        );
    }

    #[test]
    fn complete_output_is_counted_with_kanis_display_filter() {
        let output = parsed(COMPLETE);
        assert!(output.complete, "{output:?}");
        assert_eq!(output.cprover_status.as_deref(), Some("success"));
        assert_eq!(output.results, Some(6));
        assert_eq!(output.shown, Some(2));
        assert_eq!(output.statuses.get("FAILURE"), Some(&1));
    }

    #[test]
    fn truncated_erroneous_or_unended_output_is_incomplete() {
        // S6's way 2: results cut, then CBMC's out-of-memory error, no status.
        let cut = r#"[{"program": "CBMC"}, {"result": []}, {"messageText": "Out of memory", "messageType": "ERROR"}]"#;
        let output = parsed(cut);
        assert!(!output.complete);
        assert!(output.problems.iter().any(|p| p.contains("cProverStatus")));
        assert!(output.problems.iter().any(|p| p.contains("Out of memory")));
        assert!(!parsed(&COMPLETE[..COMPLETE.len() / 2]).complete);
        assert!(!parsed("").complete);
        assert!(!parsed(&format!("{COMPLETE}[]")).complete);
        let twice = COMPLETE.replace(
            r#"{"cProverStatus": "success"}"#,
            r#"{"cProverStatus": "success"}, {"cProverStatus": "success"}"#,
        );
        assert!(!parsed(&twice).complete);
        let status_first = r#"[{"cProverStatus": "success"}, {"result": []}]"#;
        assert!(!parsed(status_first).complete);
    }

    /// The in-process parse of a small capture is the worker's own parse of
    /// it, for complete, cut, doubled, misordered, erroneous and too deeply
    /// nested output, with and without the fingerprint, and matches the
    /// streaming parse in everything but an error's position.
    #[test]
    fn the_in_process_parse_equals_the_worker_parse() -> Result<(), Box<dyn std::error::Error>> {
        let cut = r#"[{"program": "CBMC"}, {"result": []}, {"messageText": "Out of memory", "messageType": "ERROR"}]"#;
        let twice = COMPLETE.replace(
            r#"{"cProverStatus": "success"}"#,
            r#"{"cProverStatus": "success"}, {"cProverStatus": "success"}"#,
        );
        let failure = r#"[{"result":[{"property":"a","description":"d","status":"FAILURE"}]},{"cProverStatus":"failure"}]"#;
        let inputs = [
            COMPLETE.to_owned(),
            COMPLETE[..COMPLETE.len() / 2].to_owned(),
            String::new(),
            format!("{COMPLETE}[]"),
            twice,
            r#"[{"cProverStatus": "success"}, {"result": []}]"#.to_owned(),
            cut.to_owned(),
            failure.to_owned(),
            "[".repeat(4096),
        ];
        let path =
            std::env::temp_dir().join(format!("sail-kani-in-process-{}", std::process::id()));
        let deadline = Instant::now() + Duration::from_secs(60);
        for text in &inputs {
            std::fs::write(&path, text)?;
            for detailed in [false, true] {
                // The worker parses every capture of this size from a slice.
                let worker = from_slice(text.as_bytes(), detailed);
                let parsed = in_process(std::fs::File::open(&path)?, deadline, detailed)?;
                assert_eq!(parsed, worker, "{text:.40}");
                // The streaming parse differs only in an error's position.
                let without_text = |output: &Output| Output {
                    problems: Vec::new(),
                    ..output.clone()
                };
                let streamed = streamed(text.as_bytes(), detailed);
                assert_eq!(without_text(&parsed), without_text(&streamed), "{text:.40}");
                assert_eq!(parsed.problems.len(), streamed.problems.len(), "{text:.40}");
            }
        }
        assert!(in_process(std::fs::File::open(&path)?, Instant::now(), false).is_err());
        let large = vec![b' '; usize::try_from(IN_PROCESS_LIMIT)? + 1];
        std::fs::write(&path, large)?;
        assert!(in_process(std::fs::File::open(&path)?, deadline, false).is_err());
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[test]
    fn classes_follow_kanis_property_identifier_rules() {
        assert_eq!(class("foo.assertion.3"), "assertion");
        assert_eq!(
            class("a.b::c.pointer_dereference.12"),
            "pointer_dereference"
        );
        assert_eq!(class("sanity_check.4"), "sanity_check");
        assert_eq!(class("f.recursion"), "recursion");
        assert_eq!(class("f.Foo.1"), "");
    }
}
