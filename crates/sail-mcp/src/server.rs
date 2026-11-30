//! The MCP server loop over stdio.
//!
//! The server is dual-era (MCP revision 2026-07-28, "Versioning and
//! Compatibility"):
//! - a legacy client opens with `initialize` (revisions 2024-11-05 to
//!   2025-11-25) and the server answers with the client's revision if it
//!   knows it, else its newest legacy one;
//! - a modern client sends `_meta["io.modelcontextprotocol/protocolVersion"]`
//!   on every request (and may call `server/discover`); a request naming an
//!   unknown version gets `UnsupportedProtocolVersionError`.
//!
//! Requests are read one line at a time. `tools/call` runs on its own
//! thread, so `ping` and `notifications/cancelled` are served while a
//! verification runs. A cancelled call's process group is killed and the
//! call gets no response, as the specification asks. At end of input the
//! server cancels Kani runs in flight (no client remains to receive them,
//! and they can hold a project's Kani target for hours), waits for every
//! call in flight, then returns.

use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};

use crate::jsonrpc::{self, Message};
use crate::run::Cancel;
use crate::tools::{self, Config, Context};

/// Modern protocol revisions (per-request `_meta`), newest first.
pub const MODERN_VERSIONS: &[&str] = &["2026-07-28"];
/// Legacy protocol revisions (`initialize` handshake), newest first.
pub const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";

/// Caching hints (revision 2026-07-28, "Caching") for `server/discover` and
/// `tools/list`. Both are fixed for the life of the server process and the
/// same for every caller, so they are `public`; legacy clients ignore them.
const CACHE_TTL_MS: u64 = 300_000;
const CACHE_SCOPE: &str = "public";

const INSTRUCTIONS: &str = "sail verifies Verus crates with the same verdicts as `cargo verus verify`, serving unchanged solver work from a cache. After each edit, call `start_verification` and inspect `verification_status`/`verification_result`, or call blocking `verify` (optionally with `module` or `function`) for per-function verdicts; `provisional` and `unknown` are never `verified`. Use `counterexample` for the models behind a failure and `cached_result` to recall verdicts without re-running (it says whether sources changed since).";

/// Every revision the server speaks.
fn supported() -> Vec<&'static str> {
    MODERN_VERSIONS
        .iter()
        .chain(LEGACY_VERSIONS)
        .copied()
        .collect()
}

type Out = Arc<Mutex<Box<dyn Write + Send>>>;

fn send(out: &Out, message: &Value) {
    send_checked(out, message, || false);
}

// Encoding owns no output lock. Publication remains one complete framed write,
// with cancellation checked again after any output-lock wait.
fn send_checked(out: &Out, message: &impl serde::Serialize, cancelled: impl Fn() -> bool) {
    if cancelled() {
        return;
    }
    let mut encoded = serde_json::to_vec(message).unwrap_or_default();
    encoded.push(b'\n');
    if let Ok(mut w) = out.lock() {
        if cancelled() {
            return;
        }
        let _ = w.write_all(&encoded);
        let _ = w.flush();
    }
}

struct InflightCleanup {
    inflight: Arc<Mutex<HashMap<String, Arc<Cancel>>>>,
    key: String,
    cancel: Arc<Cancel>,
}
impl Drop for InflightCleanup {
    fn drop(&mut self) {
        if let Ok(mut inflight) = self.inflight.lock()
            && inflight
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.cancel))
        {
            inflight.remove(&self.key);
        }
    }
}

struct Server {
    ctx: Arc<Context>,
    out: Out,
    inflight: Arc<Mutex<HashMap<String, Arc<Cancel>>>>,
    workers: Vec<std::thread::JoinHandle<()>>,
    /// Calls that end with the client: Kani runs, cancelled at end of input.
    client_bound: Vec<Arc<Cancel>>,
    /// Whether the legacy revision this process negotiated has
    /// `structuredContent` (2025-06-18 and later). Modern requests always do.
    legacy_structured: bool,
}

/// The first legacy revision with `structuredContent` in tool results.
const FIRST_STRUCTURED: &str = "2025-06-18";

/// A `tools/call` response frame.
#[derive(serde::Serialize)]
struct CallFrame {
    jsonrpc: &'static str,
    id: Value,
    result: tools::CallToolResult,
}

fn capabilities() -> Value {
    json!({"tools": {"listChanged": false}})
}

fn server_info() -> Value {
    json!({"name": "sail", "title": "sail (S.A.I.L.)", "version": sail_api::VERSION})
}

impl Server {
    fn notification(&self, method: &str, params: &Map<String, Value>) {
        if method == "notifications/cancelled"
            && let Some(id) = params.get("requestId")
            && let Ok(inflight) = self.inflight.lock()
            && let Some(cancel) = inflight.get(&id.to_string())
        {
            cancel.cancel();
        }
        // `notifications/initialized` and anything else need no action.
    }

    fn request(&mut self, id: &Value, method: &str, params: &Map<String, Value>) {
        if let Some(requested) = params.get("_meta").and_then(|m| m.get(VERSION_KEY)) {
            let known = requested.as_str().is_some_and(|v| supported().contains(&v));
            if !known {
                send(
                    &self.out,
                    &jsonrpc::error(
                        id,
                        jsonrpc::UNSUPPORTED_PROTOCOL_VERSION,
                        "Unsupported protocol version",
                        Some(json!({"supported": supported(), "requested": requested})),
                    ),
                );
                return;
            }
        }
        let result = match method {
            "initialize" => {
                let asked = params.get("protocolVersion").and_then(Value::as_str);
                let version = asked
                    .filter(|v| LEGACY_VERSIONS.contains(v))
                    .unwrap_or(LEGACY_VERSIONS[0]);
                // ISO dates order as strings.
                self.legacy_structured = version >= FIRST_STRUCTURED;
                json!({
                    "protocolVersion": version,
                    "capabilities": capabilities(),
                    "serverInfo": server_info(),
                    "instructions": INSTRUCTIONS,
                })
            }
            "server/discover" => json!({
                "resultType": "complete",
                "supportedVersions": supported(),
                "capabilities": capabilities(),
                "_meta": {"io.modelcontextprotocol/serverInfo": server_info()},
                "instructions": INSTRUCTIONS,
                "ttlMs": CACHE_TTL_MS,
                "cacheScope": CACHE_SCOPE,
            }),
            "ping" => json!({"resultType": "complete"}),
            "tools/list" => json!({
                "resultType": "complete",
                "tools": tools::definitions(),
                "ttlMs": CACHE_TTL_MS,
                "cacheScope": CACHE_SCOPE,
            }),
            "tools/call" => {
                let structured = self.legacy_structured || params.contains_key("_meta");
                return self.call(id, params, structured);
            }
            _ => {
                send(
                    &self.out,
                    &jsonrpc::error(
                        id,
                        jsonrpc::METHOD_NOT_FOUND,
                        &format!("Method not found: {method}"),
                        None,
                    ),
                );
                return;
            }
        };
        send(&self.out, &jsonrpc::ok(id, &result));
    }

    fn call(&mut self, id: &Value, params: &Map<String, Value>, structured: bool) {
        let invalid = |message: &str| jsonrpc::error(id, jsonrpc::INVALID_PARAMS, message, None);
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            send(&self.out, &invalid("tools/call needs a string `name`"));
            return;
        };
        let args = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(a)) => a.clone(),
            Some(_) => {
                send(&self.out, &invalid("`arguments` must be an object"));
                return;
            }
        };
        let known = tools::definitions()
            .as_array()
            .is_some_and(|t| t.iter().any(|t| t["name"] == name));
        if !known {
            send(&self.out, &invalid(&format!("Unknown tool: {name}")));
            return;
        }
        let key = id.to_string();
        let cancel = Arc::new(Cancel::default());
        if name == "kani_verify" {
            // Pruned once the worker drops its handle.
            self.client_bound
                .retain(|bound| Arc::strong_count(bound) > 1);
            self.client_bound.push(Arc::clone(&cancel));
        }
        if let Ok(mut inflight) = self.inflight.lock() {
            inflight.insert(key.clone(), Arc::clone(&cancel));
        }
        let (ctx, out, inflight) = (
            Arc::clone(&self.ctx),
            Arc::clone(&self.out),
            Arc::clone(&self.inflight),
        );
        let (id, name) = (id.clone(), name.to_owned());
        let cleanup = InflightCleanup {
            inflight,
            key,
            cancel: Arc::clone(&cancel),
        };
        self.workers.push(std::thread::spawn(move || {
            let _cleanup = cleanup;
            let result = tools::call(&ctx, &name, &args, &cancel);
            if cancel.is_cancelled() {
                return;
            }
            if let Some(r) = result {
                let frame = CallFrame {
                    jsonrpc: "2.0",
                    id,
                    result: r.into_result(structured),
                };
                send_checked(&out, &frame, || cancel.is_cancelled());
            } else {
                let message = jsonrpc::error(
                    &id,
                    jsonrpc::INVALID_PARAMS,
                    &format!("Unknown tool: {name}"),
                    None,
                );
                send_checked(&out, &message, || cancel.is_cancelled());
            }
        }));
        self.workers.retain(|w| !w.is_finished());
    }
}

/// Serves MCP on `input`/`output` until `input` ends, then cancels Kani runs
/// in flight, waits for the tool calls in flight and returns.
///
/// # Errors
///
/// Only an error reading `input`.
pub fn serve(
    config: Config,
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
) -> std::io::Result<()> {
    serve_context(Context::new(config), &mut input, output)
}

/// Serves MCP with persistent decoding clients for durable read-only job tools.
/// Each call still reads a fresh service frame; writes retain cancellable CLI children.
///
/// # Errors
/// Returns an error reading the MCP input.
pub fn serve_with_job_clients(
    config: Config,
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
) -> std::io::Result<()> {
    serve_context(Context::with_job_clients(config), &mut input, output)
}

fn serve_context(
    context: Context,
    mut input: impl BufRead,
    output: impl Write + Send + 'static,
) -> std::io::Result<()> {
    let mut server = Server {
        ctx: Arc::new(context),
        out: Arc::new(Mutex::new(Box::new(output))),
        inflight: Arc::new(Mutex::new(HashMap::new())),
        workers: Vec::new(),
        client_bound: Vec::new(),
        legacy_structured: true,
    };
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }
        match jsonrpc::parse(trimmed) {
            Err(response) => send(&server.out, &response),
            Ok(Message::Response) => {}
            Ok(Message::Notification { method, params }) => server.notification(&method, &params),
            Ok(Message::Request { id, method, params }) => server.request(&id, &method, &params),
        }
    }
    for cancel in server.client_bound.drain(..) {
        cancel.cancel();
    }
    for worker in server.workers.drain(..) {
        let _ = worker.join();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A writer the test can read back.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| std::io::Error::other("poisoned"))?
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn exchange(input: &str) -> Vec<Value> {
        let out = Shared::default();
        let config = Config {
            sail: "/nonexistent/sail".into(),
            store_dir: None,
            cwd: std::env::temp_dir(),
        };
        assert!(serve(config, input.as_bytes(), out.clone()).is_ok());
        let bytes = out.0.lock().map(|b| b.clone()).unwrap_or_default();
        String::from_utf8_lossy(&bytes)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap_or_default())
            .collect()
    }

    fn by_id(responses: &[Value], id: i64) -> Value {
        responses
            .iter()
            .find(|r| r["id"] == json!(id))
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(unix)]
    #[test]
    fn cancelled_notification_closes_direct_read_without_a_tool_response() {
        use std::io::{BufReader, Read as _};
        use std::os::unix::net::{UnixListener, UnixStream};
        use std::time::Duration;
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let socket = std::env::temp_dir().join(format!(
            "sail-mcp-notify-{}-{}.sock",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let listener = UnixListener::bind(&socket).unwrap_or_else(|error| unreachable!("{error}"));
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let endpoint = crate::test_io::Server::spawn(listener, 1, move |stream| {
            let _: sail_api::jobs::Request =
                sail_api::jobs::read_frame(stream).unwrap_or_else(|error| unreachable!("{error}"));
            assert!(ready_tx.send(()).is_ok());
            assert_eq!(stream.read(&mut [0]).ok(), Some(0));
        })
        .unwrap_or_else(|error| unreachable!("{error}"));
        let mut context = Context::new(Config {
            sail: "/nonexistent/sail".into(),
            store_dir: None,
            cwd: std::env::temp_dir(),
        });
        context.jobs = Some(crate::job_clients::ReadClients::at(socket.clone()));
        let (mut caller, input) =
            UnixStream::pair().unwrap_or_else(|error| unreachable!("{error}"));
        assert!(input.set_read_timeout(Some(Duration::from_secs(2))).is_ok());
        let retire_input = caller
            .try_clone()
            .unwrap_or_else(|error| unreachable!("{error}"));
        let output = Shared::default();
        let observed = output.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let server = crate::test_io::Thread::spawn(
            move || {
                let result = serve_context(context, BufReader::new(input), output);
                let _ = done_tx.send(result);
            },
            move || {
                let _ = retire_input.shutdown(std::net::Shutdown::Both);
            },
        );
        assert!(writeln!(caller, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verification_result","arguments":{"job_id":"owned"}}})).is_ok());
        assert!(ready_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(
            writeln!(
                caller,
                "{}",
                json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}})
            )
            .is_ok()
        );
        assert!(
            writeln!(
                caller,
                "{}",
                json!({"jsonrpc":"2.0","id":2,"method":"ping"})
            )
            .is_ok()
        );
        assert!(caller.shutdown(std::net::Shutdown::Write).is_ok());
        assert!(
            done_rx
                .recv_timeout(Duration::from_secs(1))
                .is_ok_and(|result| result.is_ok())
        );
        assert!(server.finish());
        assert!(endpoint.finish());
        let bytes = observed
            .0
            .lock()
            .map(|bytes| bytes.clone())
            .unwrap_or_default();
        let responses: Vec<Value> = String::from_utf8_lossy(&bytes)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap_or_default())
            .collect();
        assert!(
            by_id(&responses, 1).is_null(),
            "cancelled tool must have no response"
        );
        assert!(by_id(&responses, 2)["result"].is_object());
        assert!(std::fs::remove_file(socket).is_ok());
    }

    /// A client that goes away must not leave a Kani run holding its project
    /// for up to `timeout_ms`: end of input cancels it (SIGINT at the CLI).
    #[cfg(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "macos", target_arch = "aarch64")
    ))]
    #[test]
    fn end_of_input_cancels_a_kani_run_in_flight() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::time::{Duration, Instant};
        let root = std::env::temp_dir().join(format!(
            "sail-mcp-kani-eof-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        assert!(std::fs::create_dir_all(&root).is_ok());
        let (started, stopped) = (root.join("started"), root.join("stopped"));
        let sail = root.join("sail");
        // Stands in for `sail verify --backend kani`: runs for 30 s unless
        // interrupted.
        let script = format!(
            "#!/bin/sh\ntrap 'touch \"{stopped}\"; exit 130' INT\ntouch \"{started}\"\n\
             n=0; while [ \"$n\" -lt 600 ]; do sleep .05; n=$((n + 1)); done\n",
            stopped = stopped.display(),
            started = started.display()
        );
        assert!(std::fs::write(&sail, script).is_ok());
        assert!(std::fs::set_permissions(&sail, std::fs::Permissions::from_mode(0o755)).is_ok());
        let (mut caller, input) =
            std::os::unix::net::UnixStream::pair().unwrap_or_else(|error| unreachable!("{error}"));
        let config = Config {
            sail,
            store_dir: None,
            cwd: root.clone(),
        };
        let server = std::thread::spawn(move || {
            serve(config, std::io::BufReader::new(input), Shared::default())
        });
        assert!(writeln!(caller, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"kani_verify","arguments":{}}})).is_ok());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !started.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(started.exists(), "the Kani run never started");
        let closed = Instant::now();
        assert!(caller.shutdown(std::net::Shutdown::Write).is_ok());
        let outcome = server.join().ok();
        assert!(outcome.is_some_and(|result| result.is_ok()));
        assert!(
            closed.elapsed() < Duration::from_secs(10),
            "the server waited for the Kani run instead of cancelling it"
        );
        assert!(stopped.exists(), "the Kani run was not interrupted");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_handshake_and_tools_list() {
        let r = exchange(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#,
            "\n",
        ));
        assert_eq!(r.len(), 4, "{r:?}");
        let init = by_id(&r, 1);
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], "sail");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        let list = by_id(&r, 2);
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(
            names,
            [
                "verify",
                "counterexample",
                "cached_result",
                "fragility",
                "start_verification",
                "verification_status",
                "verification_result",
                "cancel_verification",
                "proof_health",
                "verification_events",
                "explain_failure",
                "compare_verification",
                "save_baseline",
                "list_baselines",
                "get_baseline",
                "start_repair_validation",
                #[cfg(unix)]
                "runtime_capabilities",
                #[cfg(unix)]
                "runtime_execute",
                #[cfg(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_os = "macos", target_arch = "aarch64")
                ))]
                "kani_verify",
                #[cfg(any(
                    all(target_os = "linux", target_arch = "x86_64"),
                    all(target_os = "macos", target_arch = "aarch64")
                ))]
                "kani_health",
            ]
        );
        assert!(by_id(&r, 3)["result"].is_object());
        assert_eq!(
            by_id(&r, 4)["result"]["protocolVersion"],
            LEGACY_VERSIONS[0]
        );
    }

    #[test]
    fn modern_requests_and_version_errors() {
        let r = exchange(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"1900-01-01"}}}"#,
            "\n",
        ));
        let discover = by_id(&r, 1);
        assert_eq!(discover["result"]["supportedVersions"][0], "2026-07-28");
        let e = by_id(&r, 2);
        assert_eq!(e["error"]["code"], jsonrpc::UNSUPPORTED_PROTOCOL_VERSION);
        assert_eq!(e["error"]["data"]["requested"], "1900-01-01");
    }

    /// Claude Code 2.1.299's opening requests, captured verbatim: it probes
    /// with `server/discover` on 2026-07-28, then lists tools, and rejects
    /// list results without the revision's caching hints.
    #[test]
    fn claude_code_listing_transcript() {
        let r = exchange(include_str!("../fixtures/claude-code-2.1.299-list.jsonl"));
        assert_eq!(r.len(), 2, "{r:?}");
        let discover = r
            .iter()
            .find(|m| m["id"] == "server-discover-probe-1")
            .cloned()
            .unwrap_or_default();
        let list = by_id(&r, 0);
        for result in [&discover["result"], &list["result"]] {
            assert_eq!(result["resultType"], "complete", "{result}");
            assert!(result["ttlMs"].as_u64().is_some(), "{result}");
            assert!(
                result["cacheScope"] == "public" || result["cacheScope"] == "private",
                "{result}"
            );
        }
        assert!(
            list["result"]["tools"]
                .as_array()
                .is_some_and(|t| !t.is_empty())
        );
    }

    #[test]
    fn protocol_errors() {
        let r = exchange(concat!(
            "not json\n",
            r#"{"jsonrpc":"2.0","id":1,"method":"nope"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"nope"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"verify","arguments":[]}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"unknown/notification"}"#,
            "\n",
        ));
        assert_eq!(r.len(), 5, "{r:?}");
        assert!(
            r.iter()
                .any(|m| m["id"].is_null() && m["error"]["code"] == jsonrpc::PARSE_ERROR)
        );
        assert_eq!(by_id(&r, 1)["error"]["code"], jsonrpc::METHOD_NOT_FOUND);
        for id in [2, 3, 4] {
            assert_eq!(
                by_id(&r, id)["error"]["code"],
                jsonrpc::INVALID_PARAMS,
                "{id}"
            );
        }
    }

    #[test]
    fn tool_argument_errors_are_tool_results() {
        let r = exchange(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"verify","arguments":{"modul":"x"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"counterexample","arguments":{}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"cached_result","arguments":{"project_dir":"/nonexistent/sail-project"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"fragility"}}"#,
            "\n",
        ));
        for id in 1..=4 {
            let result = &by_id(&r, id)["result"];
            assert_eq!(result["isError"], true, "{id}: {result}");
            assert_eq!(result["resultType"], "complete");
            assert!(result["content"][0]["text"].is_string());
        }
        assert!(
            by_id(&r, 1)["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("unknown argument `modul`")
        );
        assert_eq!(
            by_id(&r, 4)["result"]["structuredContent"]["available"],
            false
        );
    }

    #[test]
    fn json_is_sent_once_in_the_form_the_revision_supports() {
        let call = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"verify","arguments":{"modul":"x"}}}"#;
        for (version, structured) in [("2025-06-18", true), ("2025-03-26", false)] {
            let r = exchange(&format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":\"{version}\"}}}}\n{call}\n"
            ));
            let result = &by_id(&r, 2)["result"];
            let content = result["content"].as_array().cloned().unwrap_or_default();
            if structured {
                assert_eq!(content.len(), 1, "{result}");
                assert_eq!(result["structuredContent"]["summary"], content[0]["text"]);
            } else {
                assert!(result.get("structuredContent").is_none(), "{result}");
                let json: Value =
                    serde_json::from_str(content[1]["text"].as_str().unwrap_or_default())
                        .unwrap_or_default();
                assert_eq!(json["summary"], content[0]["text"]);
            }
        }
    }

    #[test]
    fn lookups_without_runs_say_so() {
        let dir = std::env::temp_dir().join(format!("sail-mcp-empty-{}", std::process::id()));
        assert!(std::fs::create_dir_all(&dir).is_ok());
        let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"cached_result","arguments":{"project_dir": dir}}});
        let r = exchange(&format!("{req}\n"));
        assert_eq!(
            by_id(&r, 1)["result"]["structuredContent"]["error"],
            "no_results"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
#[path = "output_tests.rs"]
mod output_tests;
