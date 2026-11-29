//! What the stand-in saw of `cbmc --json-ui` standard output.
//!
//! The bytes are forwarded unchanged. A separate process parses the private
//! copy so a parser failure cannot interrupt forwarding or change tool exit.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
#[cfg(test)]
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde::de::{Deserializer, SeqAccess, Visitor};
use serde::{Deserialize, Serialize};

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
struct Element {
    #[serde(rename = "cProverStatus")]
    status: Option<String>,
    #[serde(rename = "messageType")]
    message_type: Option<String>,
    #[serde(rename = "messageText")]
    message_text: Option<serde_json::Value>,
    result: Option<Vec<Property>>,
}

#[derive(Deserialize)]
struct Property {
    property: String,
    status: String,
}

#[derive(Default)]
pub(super) struct Summary {
    statuses: Vec<String>,
    results: Vec<Vec<Property>>,
    errors: Vec<String>,
    elements: u64,
    status_last: bool,
}

impl<'de> Deserialize<'de> for Summary {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(SummaryVisitor)
    }
}

struct SummaryVisitor;

impl<'de> Visitor<'de> for SummaryVisitor {
    type Value = Summary;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("CBMC's JSON-UI array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Summary, A::Error> {
        let mut summary = Summary::default();
        while let Some(element) = seq.next_element::<Element>()? {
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

fn hidden(property: &Property) -> bool {
    let class = class(&property.property);
    class == "reachability_check"
        || (class == "sanity_check" && property.status == "SUCCESS")
        || class.contains("pointer_arithmetic")
        || class.contains("pointer_primitives")
}

/// The result of parsing one `cbmc` output stream.
pub(super) struct Parsed(Result<Summary, String>);

/// Parse a whole `cbmc --json-ui` stream: one JSON array and nothing after it.
pub(super) fn parse(reader: impl std::io::Read) -> Parsed {
    parse_json(serde_json::Deserializer::from_reader(reader))
}

fn parse_json<'de, R: serde_json::de::Read<'de>>(
    mut deserializer: serde_json::Deserializer<R>,
) -> Parsed {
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

/// Analyse captured CBMC output in a separate instance of the supervisor.
pub(super) fn isolated(input: impl Into<Stdio>, deadline: Instant) -> Result<Output, String> {
    if Instant::now() >= deadline {
        return Err("the output parser reached its deadline".into());
    }
    let program = std::env::current_exe()
        .map_err(|error| format!("cannot locate the output parser: {error}"))?;
    let mut worker = Command::new(program)
        .arg0(super::BINARY)
        .arg("parse-cbmc-output")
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
pub(super) fn worker() -> ExitCode {
    #[cfg(target_os = "linux")]
    if std::fs::write("/proc/self/oom_score_adj", "1000").is_err() {
        return ExitCode::FAILURE;
    }
    let mut output = Output {
        forwarded: true,
        ended: true,
        ..Output::default()
    };
    let stdin = std::io::stdin();
    let input = stdin.lock();
    let small_size = rustix::fs::fstat(&stdin)
        .ok()
        .filter(|stat| {
            rustix::fs::FileType::from_raw_mode(stat.st_mode) == rustix::fs::FileType::RegularFile
        })
        .and_then(|stat| usize::try_from(stat.st_size).ok())
        .filter(|size| *size <= SMALL_CAPTURE_LIMIT);
    let mut bytes = Vec::new();
    let parsed = if small_size.is_some_and(|size| bytes.try_reserve_exact(size + 1).is_ok()) {
        // A capture is complete before the worker opens it. Cap even a file
        // that grows after fstat. Borrowing the bytes is faster than serde's
        // reader path and the whole allocation lives in the worker.
        if input
            .take((SMALL_CAPTURE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() > SMALL_CAPTURE_LIMIT
        {
            return ExitCode::FAILURE;
        }
        parse_json(serde_json::Deserializer::from_slice(&bytes))
    } else {
        parse(input)
    };
    output.apply(parsed);
    if let Ok(bytes) = serde_json::to_vec(&output)
        && bytes.len() <= SUMMARY_LIMIT
        && std::io::stdout().lock().write_all(&bytes).is_ok()
    {
        return ExitCode::SUCCESS;
    }
    ExitCode::FAILURE
}

impl Output {
    /// Parse the private copy at `path` into this record.
    #[cfg(test)]
    pub(super) fn parse(&mut self, path: &Path) {
        match std::fs::File::open(path) {
            Ok(file) => {
                let parsed = parse(std::io::BufReader::with_capacity(1 << 16, file));
                self.apply(parsed);
            }
            Err(error) => self
                .problems
                .push(format!("output copy unreadable: {error}")),
        }
    }

    /// Record a parse of the stream.
    pub(super) fn apply(&mut self, parsed: Parsed) {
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
