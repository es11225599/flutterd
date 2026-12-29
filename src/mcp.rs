//! `flutterd mcp` — MCP server over stdio (newline-delimited JSON-RPC).
//! Protocol version implemented: 2024-11-05.
//!
//! stdout is the protocol channel — nothing but JSON-RPC messages may be
//! written there. All diagnostics go to stderr. The MCP process is a thin
//! forwarder: it ensures the shared daemon (`flutterd serve`) is running and
//! forwards tool calls to it over TCP. It never spawns a second language
//! server, and exits on stdin EOF without stopping the daemon.

use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::sync::atomic::{AtomicU64, Ordering};

pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const SERVER_NAME: &str = "flutterd";
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Encode one NDJSON message (single line). Extracted for tests.
pub fn encode_line(msg: &Value) -> String {
    serde_json::to_string(msg).unwrap_or_default()
}

/// Parse one NDJSON line. Extracted for tests; Err on malformed input.
pub fn decode_line(line: &str) -> Result<Value, String> {
    serde_json::from_str(line.trim()).map_err(|e| format!("malformed JSON: {e}"))
}

pub fn tools_list() -> Value {
    json!([
        {
            "name": "flutterd_status",
            "description": "Daemon status: pid/uptime, Dart SDK discovery (or the exact error), language-server state (cold/warming/ready), last analyze stats (duration, cold_start_ms vs analysis_ms, diagnostics count), cache dir.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "flutterd_analyze",
            "description": "Analyze Dart code with the warm `dart language-server` kept alive by the flutterd daemon. Returns diagnostics (severity, message, file, line, column), counts, and cold_start_ms vs analysis_ms. isError=true when any error-severity diagnostic exists. If no Dart SDK is discoverable, returns the honest discovery error instead of fabricated diagnostics.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "File or directory to analyze (default: current project \".\")."},
                    "forceCold": {"type": "boolean", "description": "Restart the language server first (cold start). Default false."},
                    "fatalWarnings": {"type": "boolean", "description": "Treat warnings as errors (mirrors flutter --fatal-warnings). Default false."},
                    "fatalInfos": {"type": "boolean", "description": "Treat infos as errors (mirrors flutter --fatal-infos). Default false."}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "flutterd_analyze_changed",
            "description": "Re-analyze only files changed since the last analyze call (daemon tracks content hashes). If `paths` is given, only those files are (re)opened and diagnostics for them are returned; the other stored diagnostics are replayed so the result reflects the whole last-known state. If `paths` is omitted, the daemon re-analyzes its tracked changed files. Honest scope: this is per-file diagnostics from didOpen/didChange + publishDiagnostics, not a full `flutter analyze` run.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Changed .dart files. Omit to let the daemon use its own hash tracking."},
                    "path": {"type": "string", "description": "Project/directory scope when `paths` is omitted (default \".\")."}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "flutterd_test",
            "description": "Run the real `flutter test` toolchain via the daemon (requires a bootstrapped Flutter SDK). Returns exit code, duration_ms, and an output tail capped to the last 200 lines. If the SDK is not bootstrapped, returns isError with the honest explanation (engine artifacts only come from the one-time bootstrap) — never faked results.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {"type": "array", "items": {"type": "string"}, "description": "Test files/directories to run."},
                    "timeoutSec": {"type": "integer", "description": "Accepted for forward compatibility; the daemon bounds the call itself (TCP read timeout 900s)."}
                },
                "additionalProperties": false
            }
        },
        {
            "name": "flutterd_test_affected",
            "description": "Map changed .dart files to likely test files by convention (same dir, test/ prefix, *_test.dart sibling, widget_test.dart) and run `flutter test` on those. Heuristic, not a dependency graph. If no mapping is found, falls back to the full test suite and says so. Returns which test files were selected and why.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "changedFiles": {"type": "array", "items": {"type": "string"}, "description": "Changed .dart files. If empty, the daemon falls back to the full test suite."},
                    "path": {"type": "string", "description": "Project root for the mapping convention (default \".\")."}
                },
                "additionalProperties": false
            }
        }
    ])
}

fn tool_result_text(value: &Value) -> Value {
    let text = serde_json::to_string(value).unwrap_or_default();
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": value.clone()
    })
}

fn tool_error_text(message: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": message}],
        "structuredContent": {"ok": false, "error": message},
        "isError": true
    })
}

/// Compact an analyze/analyze_changed daemon result for MCP transport.
///
/// The daemon result carries every diagnostic in full (~1KB each with
/// multi-line messages). On a 148-issue tree that's a 139KB tool result —
/// it floods the calling agent's context on every edit-loop check.
/// MCP consumers need: counts, fatal/error flags, timings, and the
/// diagnostics ONLY for the files the caller asked about (or errors
/// first when no file filter was given), capped at 50. Everything else
/// stays available via the structuredContent summary fields below and
/// via `flutterd analyze --json` on the CLI (full fidelity there).
fn compact_analyze(r: &Value, scope_paths: &[String]) -> Value {
    let diags = r.get("diagnostics").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let total = diags.len();
    let in_scope = |d: &Value| -> bool {
        if scope_paths.is_empty() { return false; }
        let f = d.get("file").and_then(|v| v.as_str()).unwrap_or("");
        scope_paths.iter().any(|sp| f == sp.as_str() || f.contains(sp.as_str()))
    };
    let mut scoped: Vec<Value> = diags.iter().filter(|d| in_scope(d)).cloned().collect();
    if scope_paths.is_empty() {
        // No file filter: errors first, then warnings, then the rest.
        let rank = |d: &Value| match d.get("severity").and_then(|v| v.as_str()) {
            Some("error") => 0,
            Some("warning") => 1,
            _ => 2,
        };
        let mut sorted = diags.clone();
        sorted.sort_by_key(|d| rank(d));
        scoped = sorted;
    }
    let cap = 50usize;
    let kept = scoped.len().min(cap);
    let kept_diags: Vec<Value> = scoped.into_iter().take(cap).collect();
    json!({
        "ok": r.get("ok").cloned().unwrap_or(json!(true)),
        "fatal": r.get("fatal").cloned().unwrap_or(json!(false)),
        "diagnostics_count": r.get("diagnostics_count").cloned().unwrap_or(json!(total)),
        "error_count": r.get("error_count").cloned().unwrap_or(json!(0)),
        "duration_ms": r.get("duration_ms").cloned().unwrap_or(json!(0)),
        "cold_start_ms": r.get("cold_start_ms").cloned().unwrap_or(json!(0)),
        "analysis_ms": r.get("analysis_ms").cloned().unwrap_or(json!(0)),
        "files_analyzed_count": r.get("files_analyzed_count").cloned().unwrap_or(json!(0)),
        "replayed_stored": r.get("replayed_stored").cloned().unwrap_or(json!(false)),
        "note": r.get("note").cloned().unwrap_or(Value::Null),
        "diagnostics_shown": kept,
        "diagnostics_truncated": total.saturating_sub(kept),
        "diagnostics": kept_diags,
    })
}

fn cap_output_tail(s: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= max_lines {
        return s.to_string();
    }
    let kept = &lines[lines.len() - max_lines..];
    format!("... [{} earlier line(s) truncated] ...\n{}", lines.len() - max_lines, kept.join("\n"))
}

/// Forward one tool call to the daemon via the same TCP/JSON-lines protocol
/// the CLI uses (ensure-daemon + request). Shared core: the daemon handlers
/// in daemon.rs are the single implementation for status/analyze/test.
fn daemon_call(method: &str, params: Value) -> Result<Value, String> {
    // Reuse the CLI's ensure/transport by reaching into daemon pidfile logic.
    let port = ensure_port()?;
    crate::call_daemon(port, method, params)
}

fn ensure_port() -> Result<u16, String> {
    crate::ensure_daemon_port()
}

/// Dispatch a tools/call. `backend` is injectable for tests.
fn dispatch_tool(backend: &dyn Fn(&str, Value) -> Result<Value, String>, name: &str, args: &Value) -> Value {
    let arg = |k: &str| args.get(k).cloned().unwrap_or(Value::Null);
    match name {
        "flutterd_status" => match backend("status", json!({})) {
            Ok(r) => tool_result_text(&r),
            Err(e) => tool_error_text(&e),
        },
        "flutterd_analyze" => {
            // NOTE: no early discovery pre-check here — the daemon's analyze is
            // the single source of truth, and its deterministic error (the
            // discovery message naming where it looked + how to bootstrap) is
            // what MCP clients must see. Do NOT add a shortcut here: a stray
            // probe race previously surfaced as a raw TCP abort instead.
            let path = arg("path").as_str().map(|s| crate::abs_path_pub(s)).unwrap_or_else(|| crate::abs_path_pub("."));
            let params = json!({
                "path": path,
                "force_cold": arg("forceCold").as_bool().unwrap_or(false),
                "fatal_warnings": arg("fatalWarnings").as_bool().unwrap_or(false),
                "fatal_infos": arg("fatalInfos").as_bool().unwrap_or(false),
            });
            match backend("analyze", params) {
                Ok(r) => {
                    let is_err = r["fatal"].as_bool().unwrap_or(false)
                        || r["error_count"].as_i64().unwrap_or(0) > 0;
                    let path_arg = arg("path").as_str().map(|s| s.to_string());
                    let scope: Vec<String> = path_arg.map(|p| vec![p]).unwrap_or_default();
                    let compact = compact_analyze(&r, &scope);
                    let mut out = tool_result_text(&compact);
                    if is_err { out["isError"] = json!(true); }
                    out
                }
                Err(e) => tool_error_text(&e),
            }
        }
        "flutterd_analyze_changed" => {
            let paths = arg("paths");
            let (method, params) = if paths.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
                // analyze the given files through the daemon's changed-file path:
                // daemon re-opens changed URIs and returns stored diagnostics otherwise.
                ("analyze_changed", json!({
                    "path": arg("path").as_str().map(|s| crate::abs_path_pub(s)).unwrap_or_else(|| crate::abs_path_pub(".")),
                    "files": paths
                }))
            } else {
                ("analyze_changed", json!({
                    "path": arg("path").as_str().map(|s| crate::abs_path_pub(s)).unwrap_or_else(|| crate::abs_path_pub("."))
                }))
            };
            match backend(method, params) {
                Ok(r) => {
                    let is_err = r["fatal"].as_bool().unwrap_or(false) || r["error_count"].as_i64().unwrap_or(0) > 0;
                    let scope: Vec<String> = paths.as_array()
                        .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                        .unwrap_or_default();
                    let compact = compact_analyze(&r, &scope);
                    let mut out = tool_result_text(&compact);
                    if is_err {
                        out["isError"] = json!(true);
                    }
                    out
                }
                Err(e) => tool_error_text(&e),
            }
        }
        "flutterd_test" => {
            let paths = arg("paths");
            let args: Vec<String> = paths.as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| crate::abs_path_pub(s))).collect())
                .unwrap_or_default();
            match backend("test", json!({"args": args})) {
                Ok(mut r) => {
                    if let Some(o) = r["output"].as_str().map(|s| s.to_string()) {
                        r["output"] = json!(cap_output_tail(&o, 200));
                    }
                    let mut out = tool_result_text(&r);
                    if r["exit_code"].as_i64().unwrap_or(1) != 0 { out["isError"] = json!(true); }
                    out
                }
                Err(e) => tool_error_text(&e),
            }
        }
        "flutterd_test_affected" => {
            let files = arg("changedFiles");
            let params = json!({
                "files": files,
                "path": arg("path").as_str().map(|s| crate::abs_path_pub(s)).unwrap_or_else(|| crate::abs_path_pub("."))
            });
            match backend("test_affected", params) {
                Ok(mut r) => {
                    if let Some(o) = r["output"].as_str().map(|s| s.to_string()) {
                        r["output"] = json!(cap_output_tail(&o, 200));
                    }
                    let mut out = tool_result_text(&r);
                    if r["exit_code"].as_i64().unwrap_or(1) != 0 { out["isError"] = json!(true); }
                    out
                }
                Err(e) => tool_error_text(&e),
            }
        }
        _ => tool_error_text(&format!("unknown tool: {name}")),
    }
}

/// Handle one raw NDJSON line; returns the response Value to write (None = no reply, e.g. notifications).
pub fn handle_line(line: &str, backend: &dyn Fn(&str, Value) -> Result<Value, String>) -> Option<Value> {
    let req = match decode_line(line) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[flutterd mcp] {e}: {line}");
            return Some(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":format!("Parse error: {e}")}}));
        }
    };
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(json!({}));

    let ok = |result: Value| Some(json!({"jsonrpc":"2.0","id":id.clone(),"result":result}));
    let err = |code: i64, message: String| Some(json!({"jsonrpc":"2.0","id":id.clone(),"error":{"code":code,"message":message}}));

    match method {
        "initialize" => ok(json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {"tools": {}},
            "serverInfo": {"name": SERVER_NAME, "version": SERVER_VERSION}
        })),
        "notifications/initialized" => None,
        "ping" => ok(json!({})),
        "tools/list" => ok(json!({"tools": tools_list()})),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("");
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            if name.is_empty() {
                return err(-32602, "tools/call requires params.name".to_string());
            }
            ok(dispatch_tool(backend, name, &arguments))
        }
        _ if id.is_null() => None, // unknown notification: ignore silently
        _ => err(-32601, format!("Method not found: {method}")),
    }
}

pub fn run() -> i32 {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();
    let backend = |method: &str, params: Value| daemon_call(method, params);
    eprintln!("[flutterd mcp] serving MCP {PROTOCOL_VERSION} over stdio (stdout = protocol, logs on stderr)");
    for line in stdin.lock().lines() {
        let line = match line { Ok(l) => l, Err(_) => break };
        if line.trim().is_empty() { continue; }
        if let Some(resp) = handle_line(&line, &backend) {
            let _ = writeln!(stdout, "{}", encode_line(&resp));
            let _ = stdout.flush();
        }
    }
    eprintln!("[flutterd mcp] stdin EOF, exiting (daemon left running)");
    0
}

#[allow(dead_code)]
fn _unused_id() -> u64 { NEXT_ID.fetch_add(1, Ordering::SeqCst) }

#[cfg(test)]
mod tests {
    use super::*;

    fn stub(_method: &str, _params: Value) -> Result<Value, String> {
        Ok(json!({"daemon": {"pid": 4242, "version": "0.1.0"}, "dart": null, "language_server": "cold"}))
    }

    #[test]
    fn ndjson_roundtrip() {
        let v = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
        let line = encode_line(&v);
        assert!(!line.contains('\n'));
        assert_eq!(decode_line(&line).unwrap(), v);
    }

    #[test]
    fn malformed_line_is_parse_error_not_crash() {
        let r = handle_line("{not json", &stub).unwrap();
        assert_eq!(r["error"]["code"], -32700);
    }

    #[test]
    fn initialize_shape() {
        let r = handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#, &stub).unwrap();
        assert_eq!(r["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(r["result"]["serverInfo"]["name"], "flutterd");
        assert!(r["result"]["capabilities"]["tools"].is_object());
    }

    #[test]
    fn tools_list_schemas_valid() {
        let r = handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#, &stub).unwrap();
        let tools = r["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 5);
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for expected in ["flutterd_status", "flutterd_analyze", "flutterd_analyze_changed", "flutterd_test", "flutterd_test_affected"] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
        for t in tools {
            assert!(!t["description"].as_str().unwrap().is_empty());
            assert_eq!(t["inputSchema"]["type"], "object");
            assert!(t["inputSchema"]["properties"].is_object());
        }
    }

    #[test]
    fn tools_call_status_via_stub() {
        let line = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"flutterd_status","arguments":{}}}"#;
        let r = handle_line(line, &stub).unwrap();
        assert_eq!(r["result"]["content"][0]["type"], "text");
        let text = r["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("4242"));
        assert!(r["result"].get("isError").is_none());
    }

    #[test]
    fn unknown_method_and_notification() {
        let r = handle_line(r#"{"jsonrpc":"2.0","id":9,"method":"nope"}"#, &stub).unwrap();
        assert_eq!(r["error"]["code"], -32601);
        assert!(handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#, &stub).is_none());
        let p = handle_line(r#"{"jsonrpc":"2.0","id":5,"method":"ping"}"#, &stub).unwrap();
        assert!(p["result"].is_object());
    }

    #[test]
    fn output_tail_capping() {
        let s: String = (0..300).map(|i| format!("line{i}\n")).collect();
        let capped = cap_output_tail(&s, 200);
        assert!(capped.contains("truncated"));
        assert!(capped.contains("line299"));
        assert!(!capped.contains("line0\n"));
    }
}
