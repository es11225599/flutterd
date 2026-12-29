//! Minimal LSP client for `dart language-server`.
//!
//! Framing verified against flutter_tools `packages/flutter_tools/lib/src/dart/analysis.dart`:
//! `Content-Length: N\r\n\r\n` + UTF-8 JSON body, byte-counted reads with partial-read handling.
//! Server flags (analysis.dart:89-106):
//!   dart language-server --dart-sdk <sdk> --disable-server-feature-completion
//!     --disable-server-feature-search --no-with-fine-dependencies
//! initialize params (analysis.dart:117-126): processId, rootUri, workspaceFolders,
//!   capabilities { window: { workDoneProgress: true } } then `initialized` notification.

use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub struct Diagnostic {
    pub file: String,
    pub line: u32,   // 1-based, for display
    pub col: u32,    // 1-based, for display
    pub severity: String, // error|warning|information|hint|unknown
    pub message: String,
    pub code: Option<String>,
}

/// Mirror of flutter_tools `analyze_once.dart` `_isFatal` (lines 157-170 approx):
/// fatal iff any error-severity diagnostic. Warnings/infos are fatal only with
/// --fatal-warnings/--fatal-infos, which flutterd mirrors via params/env opt-in flags.
pub fn is_fatal(diags: &[Diagnostic], fatal_warnings: bool, fatal_infos: bool) -> bool {
    diags.iter().any(|d| match d.severity.as_str() {
        "error" => true,
        "warning" => fatal_warnings,
        "information" | "info" => fatal_infos,
        _ => false,
    })
}

pub fn encode_message(body: &[u8]) -> Vec<u8> {
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(body);
    out
}

/// Incremental frame parser: tolerates partial reads (feed chunks, drain complete frames).
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn feed(&mut self, chunk: &[u8]) {
        self.buf.extend_from_slice(chunk);
    }

    /// Returns the next complete JSON body, if available.
    pub fn next_message(&mut self) -> Option<Vec<u8>> {
        let header_end = find_subslice(&self.buf, b"\r\n\r\n")?;
        let headers = String::from_utf8_lossy(&self.buf[..header_end]).to_string();
        let mut content_length: Option<usize> = None;
        for line in headers.lines() {
            let mut parts = line.splitn(2, ':');
            if let (Some(k), Some(v)) = (parts.next(), parts.next()) {
                if k.trim().eq_ignore_ascii_case("Content-Length") {
                    content_length = v.trim().parse().ok();
                }
            }
        }
        let len = content_length?;
        let start = header_end + 4;
        if self.buf.len() < start + len {
            return None; // partial body: wait for more
        }
        let body = self.buf[start..start + len].to_vec();
        self.buf.drain(..start + len);
        Some(body)
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

#[derive(Debug, Deserialize)]
struct Incoming {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
}

pub fn path_to_uri(p: &Path) -> String {
    let s = p.to_string_lossy().replace('\\', "/");
    if s.starts_with("//") {
        format!("file:{s}")
    } else {
        format!("file:///{s}")
    }
}

pub fn uri_to_path(uri: &str) -> String {
    let mut s = uri.strip_prefix("file://").unwrap_or(uri).to_string();
    #[cfg(windows)]
    {
        if s.starts_with('/') && s.len() > 1 && s.as_bytes().get(2) == Some(&b':') {
            s.remove(0);
        }
        s.replace('/', "\\")
    }
    #[cfg(not(windows))]
    {
        // "file:///Users/x" -> strip "file://" leaves "/Users/x" (correct).
        // Percent-escapes (%20) are left as-is: display-only, never re-opened.
        s
    }
}

fn severity_name(n: i64) -> &'static str {
    match n {
        1 => "error",
        2 => "warning",
        3 => "information",
        4 => "hint",
        _ => "unknown",
    }
}

enum Event {
    Response { id: i64, ok: bool },
    Diagnostics { uri: String, diags: Vec<Diagnostic> },
    ProgressBegin,
    ProgressEnd,
    Other,
}

pub struct LspClient {
    child: Child,
    writer_tx: std::sync::mpsc::Sender<Vec<u8>>,
    events: Receiver<Event>,
    next_id: i64,
    pub opened: HashMap<PathBuf, String>, // path -> last content hash/text sent
    pub stderr_tail: Vec<String>,
}

impl LspClient {
    /// Spawn `dart language-server ...` and run initialize/initialized.
    pub fn spawn(dart: &Path, dart_sdk: &Path, root_dir: &Path) -> Result<LspClient, String> {
        let mut cmd = Command::new(dart);
        cmd.arg("language-server")
            .arg("--dart-sdk")
            .arg(dart_sdk)
            .arg("--disable-server-feature-completion")
            .arg("--disable-server-feature-search")
            .arg("--no-with-fine-dependencies")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn dart language-server ({}): {e}", dart.display()))?;

        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let mut stdout = child.stdout.take().ok_or("no stdout")?;
        let mut stderr = child.stderr.take().ok_or("no stderr")?;

        let (wtx, wrx) = channel::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Ok(bytes) = wrx.recv() {
                if stdin.write_all(&bytes).is_err() {
                    break;
                }
                let _ = stdin.flush();
            }
        });

        let (etx, erx) = channel::<Event>();
        let etx2 = etx.clone();
        // Server->client REQUESTS (e.g. window/workDoneProgress/create) must
        // be answered, exactly as flutter_tools does (_sendResponse(id,
        // null)). Without a reply the Dart server never starts workDone
        // progress, so no begin/end ever arrives for a changed-but-clean
        // file and analyze_files waits out the full timeout (120s).
        let wtx_reply = wtx.clone();
        std::thread::spawn(move || {
            let mut dec = FrameDecoder::default();
            let mut buf = [0u8; 8192];
            loop {
                match stdout.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        dec.feed(&buf[..n]);
                        while let Some(body) = dec.next_message() {
                            let text = String::from_utf8_lossy(&body).to_string();
                            if let Ok(msg) = serde_json::from_str::<Incoming>(&text) {
                                if let Some(method) = &msg.method {
                                    match method.as_str() {
                                        "textDocument/publishDiagnostics" => {
                                            if let Some(p) = &msg.params {
                                                let uri = p["uri"].as_str().unwrap_or("").to_string();
                                                let mut diags = Vec::new();
                                                if let Some(arr) = p["diagnostics"].as_array() {
                                                    for d in arr {
                                                        let start = &d["range"]["start"];
                                                        diags.push(Diagnostic {
                                                            file: uri_to_path(&uri),
                                                            line: start["line"].as_u64().unwrap_or(0) as u32 + 1,
                                                            col: start["character"].as_u64().unwrap_or(0) as u32 + 1,
                                                            severity: severity_name(d["severity"].as_i64().unwrap_or(0)).to_string(),
                                                            message: d["message"].as_str().unwrap_or("").to_string(),
                                                            code: d["code"].as_str().map(|s| s.to_string()),
                                                        });
                                                    }
                                                }
                                                let _ = etx2.send(Event::Diagnostics { uri, diags });
                                            }
                                        }
                                        "window/workDoneProgress" => {
                                            let kind = msg.params.as_ref().and_then(|p| p["value"]["kind"].as_str());
                                            match kind {
                                                Some("begin") => { let _ = etx2.send(Event::ProgressBegin); }
                                                Some("end") => { let _ = etx2.send(Event::ProgressEnd); }
                                                _ => { let _ = etx2.send(Event::Other); }
                                            }
                                        }
                                        "$/progress" => {
                                            // flutter_tools listens here (analysis.dart
                                            // _handleProgress): tokens carry begin/end.
                                            let kind = msg.params.as_ref().and_then(|p| p["value"]["kind"].as_str());
                                            match kind {
                                                Some("begin") => { let _ = etx2.send(Event::ProgressBegin); }
                                                Some("end") => { let _ = etx2.send(Event::ProgressEnd); }
                                                _ => { let _ = etx2.send(Event::Other); }
                                            }
                                        }
                                        "window/workDoneProgress/create" => {
                                            if let Some(rid) = &msg.id {
                                                let resp = json!({"jsonrpc":"2.0","id":rid,"result":null});
                                                if let Ok(body) = serde_json::to_vec(&resp) {
                                                    let _ = wtx_reply.send(encode_message(&body));
                                                }
                                            }
                                            let _ = etx2.send(Event::Other);
                                        }
                                        _ => {
                                            // Any other server->client request:
                                            // reply null instead of hanging the
                                            // server on a request we ignore.
                                            if msg.id.is_some() {
                                                let resp = json!({"jsonrpc":"2.0","id":msg.id.clone().unwrap(),"result":null});
                                                if let Ok(body) = serde_json::to_vec(&resp) {
                                                    let _ = wtx_reply.send(encode_message(&body));
                                                }
                                            }
                                            let _ = etx2.send(Event::Other);
                                        }
                                    }
                                } else if let Some(id) = &msg.id {
                                    if let Some(i) = id.as_i64() {
                                        let _ = etx2.send(Event::Response { id: i, ok: msg.error.is_none() });
                                    }
                                }
                            }
                        }
                    }
                }
            }
        });

        // stderr drain (kept bounded)
        std::thread::spawn(move || {
            let mut buf = String::new();
            let mut b = [0u8; 4096];
            loop {
                match stderr.read(&mut b) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.push_str(&String::from_utf8_lossy(&b[..n]));
                        if buf.len() > 64 * 1024 {
                            buf.drain(..buf.len() - 32 * 1024);
                        }
                    }
                }
            }
        });

        let mut client = LspClient {
            child,
            writer_tx: wtx,
            events: erx,
            next_id: 0,
            opened: HashMap::new(),
            stderr_tail: Vec::new(),
        };
        client.initialize(root_dir)?;
        Ok(client)
    }

    fn send_raw(&self, v: &Value) -> Result<(), String> {
        let body = serde_json::to_vec(v).map_err(|e| e.to_string())?;
        self.writer_tx
            .send(encode_message(&body))
            .map_err(|_| "language server stdin closed".to_string())
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<(), String> {
        self.next_id += 1;
        let id = self.next_id;
        self.send_raw(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remain = deadline.checked_duration_since(Instant::now()).ok_or("LSP initialize timeout")?;
            match self.events.recv_timeout(remain) {
                Ok(Event::Response { id: rid, ok }) if rid == id => {
                    return if ok { Ok(()) } else { Err(format!("LSP {method} returned an error")) }
                }
                Ok(_) => continue,
                Err(RecvTimeoutError::Timeout) => return Err(format!("timeout waiting for {method} response")),
                Err(RecvTimeoutError::Disconnected) => return Err("language server exited".to_string()),
            }
        }
    }

    fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        self.send_raw(&json!({"jsonrpc":"2.0","method":method,"params":params}))
    }

    fn initialize(&mut self, root_dir: &Path) -> Result<(), String> {
        let root_uri = path_to_uri(root_dir);
        // capabilities mirror flutter_tools (analysis.dart:123-125)
        let params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "rootPath": root_dir.to_string_lossy(),
            "workspaceFolders": [{"name": root_dir.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), "uri": root_uri}],
            "capabilities": {
                "window": {"workDoneProgress": true},
                "textDocument": {"publishDiagnostics": {"relatedInformation": true}}
            },
            "initializationOptions": {"dart": {}}
        });
        self.request("initialize", params, Duration::from_secs(60))?;
        self.notify("initialized", json!({}))?;
        Ok(())
    }

    /// Open (or change) files and collect diagnostics until workDoneProgress `end`
    /// or a quiet period. Overall bounded by `timeout`.
    ///
    /// Completion rules (all three needed, otherwise a clean project waits out
    /// the full timeout and its stored diagnostics are then wrongly cleared):
    /// 1. `ProgressEnd` with NO diagnostics yet still finishes the wait — after
    ///    a short grace drain for trailing `publishDiagnostics`. The dart
    ///    server sends no diagnostic batch for error-free files, so "no batch
    ///    ever" must not mean "keep waiting".
    /// 2. If NO file content changed (nothing sent), there is nothing to wait
    ///    for: return immediately with an empty result.
    /// 3. Stale events from previous analyzes are drained before the wait, so a
    ///    late `ProgressEnd`/batch from the last call cannot end this one early.
    pub fn analyze_files(
        &mut self,
        files: &[PathBuf],
        timeout: Duration,
        quiet: Duration,
    ) -> Result<HashMap<String, Vec<Diagnostic>>, String> {
        self.next_id += 1;
        let mut sent_any = false;
        for f in files {
            let text = std::fs::read_to_string(f).unwrap_or_default();
            let hash = simple_hash(&text);
            let uri = path_to_uri(f);
            if let Some(prev) = self.opened.get(f) {
                if *prev == hash {
                    continue;
                }
                let version = self.opened.len() as i64 + 1;
                let _ = self.notify(
                    "textDocument/didChange",
                    json!({
                        "textDocument": {"uri": uri, "version": version},
                        "contentChanges": [{"text": text}]
                    }),
                );
                self.opened.insert(f.clone(), hash);
                sent_any = true;
            } else {
                let _ = self.notify(
                    "textDocument/didOpen",
                    json!({
                        "textDocument": {"uri": uri, "languageId": "dart", "version": 1, "text": text}
                    }),
                );
                self.opened.insert(f.clone(), hash);
                sent_any = true;
            }
        }

        // Always drain events queued by earlier analyzes before waiting, so
        // a stale ProgressEnd or diagnostic batch cannot complete this call
        // early — including the no-change case (which must not resurrect a
        // previous call's batch as its own result).
        while self.events.try_recv().is_ok() {}

        if !sent_any {
            // Nothing changed on the server side. Return empty AND signal
            // "no progress": the daemon replays stored diagnostics for the
            // scope instead of fabricating a clean result. (Previously this
            // returned empty and the daemon cleared stored diagnostics,
            // turning a 148-issue tree into a false "No issues found!".)
            return Ok(HashMap::new());
        }

        let mut results: HashMap<String, Vec<Diagnostic>> = HashMap::new();
        let deadline = Instant::now() + timeout;
        // Anchor for the quiet/completion exit: first diagnostic batch, else
        // the ProgressEnd that says analysis finished with nothing to report.
        let mut settled_at: Option<Instant> = None;
        let mut saw_diag = false;
        // flutter analyze (analyze_once.dart) completes on the first
        // analyzing==false AFTER analysis started. Track whether analysis
        // actually started this call: a stray End with no Begin means the
        // server considered the workspace already analyzed (no didChange
        // sent) and will publish nothing new — complete immediately with
        // the stored diagnostics, never fabricate a clean result.
        let mut saw_begin = false;
        let mut last_event_at = Some(Instant::now());
        loop {
            let now = Instant::now();
            if now > deadline {
                break;
            }
            if let Some(t) = settled_at {
                if now.duration_since(t) >= quiet {
                    break;
                }
            }
            let wait = match settled_at {
                Some(t) => std::cmp::min(quiet.saturating_sub(now.duration_since(t)), deadline - now),
                // Cap to `quiet` once analysis started, so the idle-break in
                // the Timeout arm can fire long before the deadline.
                None if saw_begin => std::cmp::min(quiet, deadline - now),
                None => deadline - now,
            };
            match self.events.recv_timeout(wait) {
                Ok(ev) => {
                    last_event_at = Some(Instant::now());
                    match ev {
                        Event::ProgressBegin => {
                            saw_begin = true;
                        }
                        Event::Diagnostics { uri, diags } => {
                            results.insert(uri, diags);
                            saw_diag = true;
                            settled_at = Some(Instant::now());
                        }
                        Event::ProgressEnd => {
                            if !saw_begin && !saw_diag {
                                // Analysis never (re)started for this call. Nothing
                                // new will arrive; break now. The daemon decides
                                // clean-vs-stored diagnostics, not this empty map.
                                break;
                            }
                            // Analysis finished. Break after the quiet grace period
                            // (loop head) so trailing publishDiagnostics still land —
                            // including the clean-project case with zero batches.
                            if settled_at.is_none() {
                                settled_at = Some(Instant::now());
                            }
                            if saw_diag {
                                break;
                            }
                        }
                        _ => continue,
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if settled_at.is_some() {
                        break;
                    }
                    // Idle-break guard: a clean edit can settle with NO event
                    // at all (server decides nothing changed). Previously
                    // this waited the full 120s deadline — the exact
                    // `analysis 120005ms` symptom. If analysis started
                    // (saw_begin) and then nothing arrived for `quiet`,
                    // treat as settled: end-of-analysis whitespace is
                    // indistinguishable from silence, and waiting longer
                    // only blocks the shared daemon.
                    if saw_begin && last_event_at.map(|t| t.elapsed() >= quiet).unwrap_or(false) {
                        break;
                    }
                    // Nothing reported yet: keep waiting until the deadline,
                    // then return whatever was collected (possibly empty).
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("language server exited during analysis".to_string())
                }
            }
        }
        Ok(results)
    }

    pub fn shutdown(&mut self) {
        let _ = self.send_raw(&json!({"jsonrpc":"2.0","id":999999,"method":"shutdown","params":null}));
        let _ = self.notify("exit", json!(null));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub fn child_pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn simple_hash(s: &str) -> String {
    // FNV-1a 64 — content fingerprint for didChange decisions (not crypto).
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}:{len}", len = s.len())
}
