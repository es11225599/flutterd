//! Daemon (`flutterd serve`): TCP JSON-lines server on 127.0.0.1.
//! Request  {id, method, params}  ->  Response {id, ok, result|error}
//! Keeps one `dart language-server` child warm across analyze calls.

use crate::discovery;
use crate::lsp_client::{is_fatal, simple_hash, Diagnostic, LspClient};
use crate::test_runner;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct PidInfo {
    pub pid: u32,
    pub port: u16,
    pub started_at: u64,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn pidfile_path() -> PathBuf {
    discovery::state_dir().join("pid.json")
}

pub fn log_path() -> PathBuf {
    discovery::state_dir().join("flutterd.log")
}

pub fn is_pid_alive(pid: u32) -> bool {
    if pid == 0 { return false; }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("tasklist");
        cmd.args(["/FI", &format!("PID eq {pid}"), "/NH"]).creation_flags(0x0800_0000);
        return match cmd.output() {
            Ok(o) => {
                let s = String::from_utf8_lossy(&o.stdout);
                s.contains(&pid.to_string()) && !s.to_lowercase().contains("no tasks")
            }
            Err(_) => false,
        };
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

/// Returns Some(info) if a live daemon pidfile exists; cleans up stale pidfiles.
pub fn read_live_pid() -> Option<PidInfo> {
    let p = pidfile_path();
    let text = std::fs::read_to_string(&p).ok()?;
    let info: PidInfo = serde_json::from_str(&text).ok()?;
    if is_pid_alive(info.pid) {
        Some(info)
    } else {
        let _ = std::fs::remove_file(&p);
        None
    }
}

pub fn write_pid(port: u16) {
    let dir = discovery::state_dir();
    let _ = std::fs::create_dir_all(&dir);
    let info = PidInfo { pid: std::process::id(), port, started_at: now_ms() };
    if let Ok(s) = serde_json::to_string(&info) {
        let _ = std::fs::write(pidfile_path(), s);
    }
}

pub fn remove_pid() {
    let _ = std::fs::remove_file(pidfile_path());
}

#[derive(Default, Clone, Serialize)]
pub struct LastAnalyze {
    pub duration_ms: u64,
    pub cold_start_ms: u64,
    pub analysis_ms: u64,
    pub diagnostics_count: usize,
    pub error_count: usize,
    pub finished_at: u64,
}

#[derive(Default, Clone, Serialize)]
pub struct LastTest {
    pub duration_ms: u64,
    pub exit_code: i32,
    pub finished_at: u64,
}

pub struct DaemonState {
    pub started_at: Instant,
    pub started_at_ms: u64,
    pub discovery: discovery::Discovery,
    pub lsp: Option<LspClient>,
    pub lsp_state: String, // cold | warming | ready
    pub lsp_spawn_ms: u64,
    pub last_analyze: Option<LastAnalyze>,
    pub last_test: Option<LastTest>,
    pub file_hashes: HashMap<PathBuf, String>,
    pub diagnostics: HashMap<String, Vec<DiagnosticSerde>>,
    pub shutdown: Arc<AtomicBool>,
}

#[derive(Clone, Serialize)]
pub struct DiagnosticSerde {
    pub file: String,
    pub line: u32,
    pub col: u32,
    pub severity: String,
    pub message: String,
    pub code: Option<String>,
}

impl From<&Diagnostic> for DiagnosticSerde {
    fn from(d: &Diagnostic) -> Self {
        Self { file: d.file.clone(), line: d.line, col: d.col, severity: d.severity.clone(), message: d.message.clone(), code: d.code.clone() }
    }
}

#[derive(Deserialize)]
pub struct Request {
    pub id: Value,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}


/// Replace raw control newlines inside JSON strings with their escaped form,
/// tracking string/escape state. Newlines OUTSIDE strings (pretty-printing)
/// are untouched. Needed because the CLI<->daemon protocol is one JSON value
/// per line: a single raw `\n` inside a diagnostic message (or test output)
/// would split the frame and the client would parse a truncated line.
pub fn strip_raw_newlines_in_strings(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_str = false;
    let mut esc = false;
    for ch in s.chars() {
        if esc {
            out.push(ch);
            esc = false;
            continue;
        }
        match ch {
            '\\' if in_str => { out.push(ch); esc = true; }
            '"' => { in_str = !in_str; out.push(ch); }
            '\n' if in_str => out.push_str("\\n"),
            '\r' if in_str => out.push_str("\\r"),
            '\t' if in_str => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

fn log(msg: &str) {
    let line = format!("[{}] {}\n", now_ms(), msg);
    eprint!("{line}");
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(log_path())
        .map(|mut f| { let _ = f.write_all(line.as_bytes()); });
}

fn diag_to_json(d: &DiagnosticSerde) -> Value {
    json!({"severity":d.severity,"message":d.message,"file":d.file,"line":d.line,"col":d.col,"code":d.code})
}

fn collect_dart_files(path: &Path) -> Vec<PathBuf> {
    if path.is_file() {
        return if path.extension().map(|e| e.eq_ignore_ascii_case("dart")).unwrap_or(false) {
            vec![path.to_path_buf()]
        } else { vec![] };
    }
    let mut out = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>, depth: u32) {
        if depth > 12 { return; }
        if let Ok(rd) = std::fs::read_dir(dir) {
            for e in rd.flatten() {
                let p = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || name == "build" || name == ".dart_tool" { continue; }
                if p.is_dir() { walk(&p, out, depth + 1); }
                else if p.extension().map(|x| x.eq_ignore_ascii_case("dart")).unwrap_or(false) { out.push(p); }
            }
        }
    }
    walk(path, &mut out, 0);
    out.sort();
    out
}

fn project_root_for(path: &Path) -> PathBuf {
    let mut cur: Option<&Path> = if path.is_file() { path.parent() } else { Some(path) };
    while let Some(p) = cur {
        if p.join("pubspec.yaml").is_file() || p.join("pubspec.yml").is_file() {
            return p.to_path_buf();
        }
        cur = p.parent();
    }
    if path.is_file() {
        path.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| PathBuf::from("."))
    } else {
        path.to_path_buf()
    }
}

impl DaemonState {
    fn ensure_lsp(&mut self, root: &Path) -> Result<u64, String> {
        if self.lsp.is_some() {
            return Ok(0);
        }
        let disc = &self.discovery;
        let dart = disc.dart_path.clone().ok_or_else(|| {
            disc.error.clone().unwrap_or_else(|| "Dart SDK not found".to_string())
        })?;
        let sdk = disc.dart_sdk.clone().unwrap_or_else(|| PathBuf::from("."));
        self.lsp_state = "warming".to_string();
        let t0 = Instant::now();
        let client = LspClient::spawn(&dart, &sdk, root)
            .map_err(|e| { self.lsp_state = "cold".to_string(); e })?;
        let ms = t0.elapsed().as_millis() as u64;
        self.lsp_spawn_ms = ms;
        self.lsp = Some(client);
        self.lsp_state = "ready".to_string();
        log(&format!("language-server ready in {ms}ms (pid {})", self.lsp.as_ref().unwrap().child_pid()));
        Ok(ms)
    }

    fn do_analyze(&mut self, params: &Value, changed_only: bool) -> Result<Value, String> {
        let fatal_warnings = params["fatal_warnings"].as_bool().unwrap_or(false);
        let fatal_infos = params["fatal_infos"].as_bool().unwrap_or(false);
        let force_cold = params["force_cold"].as_bool().unwrap_or(false);
        let path_str = params["path"].as_str().unwrap_or(".");
        let target = PathBuf::from(path_str);
        let root = project_root_for(&target);

        if force_cold {
            if let Some(mut c) = self.lsp.take() { c.shutdown(); }
            self.lsp_state = "cold".to_string();
        }

        // Decide files: explicit `files` param (MCP flutterd_analyze_changed) wins.
        let mut files = match params["files"].as_array() {
            Some(arr) if !arr.is_empty() => arr.iter()
                .filter_map(|v| v.as_str().map(PathBuf::from))
                .filter(|p| p.is_file())
                .collect::<Vec<_>>(),
            _ => collect_dart_files(&target),
        };
        // `analyze` (not just `analyze-changed`) must treat unchanged files
        // as already-analyzed: re-didOpen'ing an unchanged file does not make
        // the server re-publish workspace diagnostics, so a warm full
        // analyze returned the server's silence as a false clean. Filter to
        // changed files for both modes; the no-progress replay below then
        // returns the stored set when nothing was actually re-analyzed.
        {
            files.retain(|f| {
                let cur = std::fs::read_to_string(f).map(|t| simple_hash(&t)).unwrap_or_default();
                self.file_hashes.get(f).map(|h| h != &cur).unwrap_or(true)
            });
        }
        let _ = changed_only;
        if files.is_empty() {
            // Nothing changed: return stored diagnostics for the target scope.
            let target_abs = if target.is_absolute() { target.clone() } else { std::env::current_dir().unwrap_or_default().join(&target) };
            let target_canon = std::fs::canonicalize(&target_abs).unwrap_or(target_abs);
            let in_scope = |dfile: &str| -> bool {
                let p = PathBuf::from(dfile);
                let pc = std::fs::canonicalize(&p).unwrap_or(p);
                pc == target_canon || pc.starts_with(&target_canon)
            };
            let all: Vec<Diagnostic> = self.diagnostics.values().flatten().filter(|d| in_scope(&d.file)).map(|d| Diagnostic {
                file: d.file.clone(), line: d.line, col: d.col, severity: d.severity.clone(), message: d.message.clone(), code: d.code.clone(),
            }).collect();
            let err = all.iter().filter(|d| d.severity == "error").count();
            return Ok(json!({
                "ok": true, "changed_files": [], "diagnostics": all.iter().map(|d| diag_to_json(&DiagnosticSerde::from(d))).collect::<Vec<_>>(),
                "diagnostics_count": all.len(), "error_count": err, "fatal": is_fatal(&all, fatal_warnings, fatal_infos),
                "duration_ms": 0, "cold_start_ms": self.lsp_spawn_ms, "analysis_ms": 0, "note": "no files changed since last analyze"
            }));
        }

        let cold_ms = self.ensure_lsp(&root)?;
        let timeout = Duration::from_millis(discovery::analyze_timeout_ms());
        let t0 = Instant::now();
        let results = {
            let client = self.lsp.as_mut().unwrap();
            client.analyze_files(&files, timeout, Duration::from_millis(300))
        };
        let analysis_ms = t0.elapsed().as_millis() as u64;
        let results = results?;

        // Empty results means EITHER a genuinely clean tree OR the server
        // never re-analyzed (see analyze_files progress tracking). Distinguish
        // by stored diagnostics: if we hold stored diagnostics for these
        // files, returning empty would fabricate a clean result — replay the
        // stored set instead and say so. Only a truly empty store with an
        // empty result may be reported clean.
        // Stored diagnostics are keyed by the URI the SERVER published,
        // which is not guaranteed to string-equal path_to_uri(fs path)
        // (percent-encoding, symlink resolution, case). Match by decoded
        // file path instead: DiagnosticSerde.file is uri_to_path(server_uri),
        // so compare canonicalized file paths.
        let scope_files: std::collections::HashSet<PathBuf> = files.iter()
            .map(|f| std::fs::canonicalize(f).unwrap_or_else(|_| f.clone())).collect();
        let mut stored_for_scope: Vec<DiagnosticSerde> = Vec::new();
        for (uri, diags) in &self.diagnostics {
            let srv_path = PathBuf::from(crate::lsp_client::uri_to_path(uri));
            let srv_canon = std::fs::canonicalize(&srv_path).unwrap_or(srv_path);
            if scope_files.contains(&srv_canon) {
                stored_for_scope.extend(diags.iter().cloned());
                continue;
            }
            // Fallback: display path match (uri_to_path is identity on unix).
            if files.iter().any(|f| f.to_string_lossy() == srv_canon.to_string_lossy()) {
                stored_for_scope.extend(diags.iter().cloned());
            }
        }
        // changed_only with an empty result and no stored hits for the
        // touched files still means "server published nothing"; if the
        // daemon holds ANY stored diagnostics from a prior wider analyze,
        // replaying the whole stored set is safer than fabricating clean.
        // (Single-file scope whose own file is clean correctly has empty
        // stored_for_scope AND empty results -> clean is genuine.)
        let any_stored_scope = !stored_for_scope.is_empty();
        let nothing_sent = files.is_empty();
        let no_progress_replay = results.is_empty()
            && (any_stored_scope || nothing_sent);
        if no_progress_replay {
            log(&format!("analyze: server published nothing new; replaying {} stored diagnostics for scope", stored_for_scope.len()));
        }

        for f in &files {
            if let Ok(t) = std::fs::read_to_string(f) {
                self.file_hashes.insert(f.clone(), simple_hash(&t));
            }
        }
        let mut all: Vec<DiagnosticSerde> = Vec::new();
        if no_progress_replay {
            all = stored_for_scope.clone();
        } else {
            for (uri, diags) in &results {
                let ser: Vec<DiagnosticSerde> = diags.iter().map(DiagnosticSerde::from).collect();
                self.diagnostics.insert(uri.clone(), ser.clone());
                all.extend(ser);
            }
            // Scope-external stored entries are intentionally NOT merged
            // here: response diagnostics = this scope's fresh publish +
            // (for changed_only) the daemon's stored set is available via a
            // no-op replay call. Merging externals double-counted in
            // benchmarks and made single-file scope misleading.
        }
        // Files with no diagnostics entry: clear stale entries.
        // Only clear stale entries for files actually sent this call. Files
        // whose hash matched (sent_any==false path) never reach here, but on a
        // full analyze the server may only publish diagnostics for files WITH
        // issues — absent entry then means "clean", which is correct. The
        // danger case is a full-analyze timeout returning a partial map:
        // clearing everything else would fabricate a clean tree. Guard: only
        // clear when analysis settled before the deadline.
        let settled = analysis_ms < timeout.as_millis() as u64 && !no_progress_replay;
        let timed_out = analysis_ms >= timeout.as_millis() as u64;
        if settled {
            for f in &files {
                let uri = crate::lsp_client::path_to_uri(f);
                if !results.contains_key(&uri) {
                    self.diagnostics.insert(uri, Vec::new());
                }
            }
        } else if timed_out {
            log(&format!("analyze hit timeout after {analysis_ms}ms with partial results; keeping stored diagnostics for untouched files"));
        }
        // no_progress_replay: keep ALL stored entries untouched (they are the
        // answer for this call). Clearing them is exactly the false-clean bug.
        let error_count = all.iter().filter(|d| d.severity == "error").count();
        let plain: Vec<Diagnostic> = all.iter().map(|d| Diagnostic {
            file: d.file.clone(), line: d.line, col: d.col, severity: d.severity.clone(), message: d.message.clone(), code: d.code.clone(),
        }).collect();
        let fatal = is_fatal(&plain, fatal_warnings, fatal_infos);
        let total = cold_ms + analysis_ms;
        self.last_analyze = Some(LastAnalyze {
            duration_ms: total, cold_start_ms: cold_ms, analysis_ms,
            diagnostics_count: all.len(), error_count, finished_at: now_ms(),
        });
        log(&format!("analyze done: {} files, {} diagnostics ({} errors), cold {cold_ms}ms analysis {analysis_ms}ms", files.len(), all.len(), error_count));
        Ok(json!({
            "ok": true,
            "diagnostics": all.iter().map(diag_to_json).collect::<Vec<_>>(),
            "diagnostics_count": all.len(),
            "error_count": error_count,
            "fatal": fatal,
            "duration_ms": total,
            "cold_start_ms": cold_ms,
            "analysis_ms": analysis_ms,
            "files_analyzed_count": files.len(),
            "replayed_stored": no_progress_replay,
        }))
    }

    fn status(&self) -> Value {
        let dart = self.discovery.dart_path.as_ref().map(|p| p.to_string_lossy().to_string());
        json!({
            "daemon": {"pid": std::process::id(), "uptime_ms": self.started_at.elapsed().as_millis() as u64, "version": VERSION},
            "dart": dart,
            "dart_error": self.discovery.error,
            "dart_sdk": self.discovery.dart_sdk.as_ref().map(|p| p.to_string_lossy().to_string()),
            "flutter_root": self.discovery.flutter_root.as_ref().map(|p| p.to_string_lossy().to_string()),
            "bootstrapped": self.discovery.bootstrapped,
            "language_server": self.lsp_state,
            "language_server_pid": self.lsp.as_ref().map(|c| c.child_pid()),
            "last_analyze": self.last_analyze,
            "last_test": self.last_test,
            "cache_dir": discovery::state_dir().to_string_lossy(),
            "tracked_files": self.file_hashes.len(),
        })
    }

    fn do_test(&mut self, params: &Value) -> Result<Value, String> {
        let disc = &self.discovery;
        let root = match &disc.flutter_root {
            Some(r) if disc.bootstrapped => r.clone(),
            _ => return Err(test_runner::NOT_BOOTSTRAPPED_MSG.to_string()),
        };
        let bat = discovery::flutter_bat(&root);
        let args: Vec<String> = params["args"].as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
        // Project root for cwd: explicit `path` param, else derive from the
        // first path arg, else the daemon cwd (where the old code silently
        // failed with "No pubspec.yaml file found").
        let proj = params["path"].as_str().map(PathBuf::from)
            .or_else(|| args.iter().find(|a| !a.starts_with('-')).map(|a| project_root_for(&PathBuf::from(a))))
            .unwrap_or_else(|| PathBuf::from("."));
        let outcome = test_runner::run_flutter_test(&bat, &args, Some(&proj))?;
        self.last_test = Some(LastTest { duration_ms: outcome.duration_ms, exit_code: outcome.exit_code, finished_at: now_ms() });
        Ok(json!({"ok": outcome.exit_code == 0, "exit_code": outcome.exit_code, "duration_ms": outcome.duration_ms, "output": outcome.output_tail}))
    }

    fn do_test_affected(&mut self, params: &Value) -> Result<Value, String> {
        let files: Vec<PathBuf> = params["files"].as_array()
            .map(|a| a.iter().filter_map(|v| v.as_str().map(PathBuf::from)).collect())
            .unwrap_or_default();
        let root_str = params["path"].as_str().unwrap_or(".");
        let root = project_root_for(&PathBuf::from(root_str));
        let mapped = test_runner::affected_tests(&files, &root);
        if mapped.is_empty() {
            log("test-affected: no mapping found, falling back to full test suite");
            let mut p = params.clone();
            p["args"] = json!([]);
            return self.do_test(&p);
        }
        let args: Vec<String> = mapped.iter().map(|p| p.to_string_lossy().to_string()).collect();
        let mut p = params.clone();
        p["args"] = json!(args);
        let mut r = self.do_test(&p)?;
        r["affected_mapped"] = json!(mapped.iter().map(|x| x.to_string_lossy().to_string()).collect::<Vec<_>>());
        r["heuristic"] = json!("changed .dart files mapped to test files by convention; not a dependency graph");
        Ok(r)
    }

    fn handle(&mut self, req: &Request) -> Result<Value, String> {
        match req.method.as_str() {
            "ping" => Ok(json!({"ok": true, "pid": std::process::id(), "version": VERSION})),
            "status" => Ok(self.status()),
            "analyze" => self.do_analyze(&req.params, false),
            "analyze_changed" => self.do_analyze(&req.params, true),
            "test" => self.do_test(&req.params),
            "test_affected" => self.do_test_affected(&req.params),
            "stop" => {
                self.shutdown.store(true, Ordering::SeqCst);
                Ok(json!({"ok": true, "stopping": true}))
            }
            "logs" => {
                let tail = params_tail(&req.params);
                let text = std::fs::read_to_string(log_path()).unwrap_or_default();
                let lines: Vec<&str> = text.lines().collect();
                let n = lines.len();
                let take = if tail >= n { lines } else { lines[n - tail..].to_vec() };
                Ok(json!({"ok": true, "lines": take}))
            }
            "bootstrap" => self.do_bootstrap(),
            _ => Err(format!("unknown method: {}", req.method)),
        }
    }

    fn do_bootstrap(&mut self) -> Result<Value, String> {
        let root = self.discovery.flutter_root.clone()
            .ok_or("Flutter root not discovered; set FLUTTERD_FLUTTER_ROOT")?;
        let bat = discovery::flutter_bat(&root);
        log(&format!("bootstrap: running {} --version (first run downloads the Dart SDK + engine)", bat.display()));
        let out = std::process::Command::new(&bat)
            .arg("--version")
            .output()
            .map_err(|e| format!("failed to spawn {}: {e}", bat.display()))?;
        let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        // Refresh discovery now that cache may exist.
        self.discovery = discovery::resolve();
        Ok(json!({"ok": out.status.success(), "exit_code": out.status.code().unwrap_or(-1), "output": text, "bootstrapped": self.discovery.bootstrapped}))
    }
}

fn params_tail(params: &Value) -> usize {
    params["tail"].as_u64().unwrap_or(100) as usize
}

pub fn serve() -> i32 {
    let port = discovery::port();
    let dir = discovery::state_dir();
    let _ = std::fs::create_dir_all(&dir);
    write_pid(port);
    log(&format!("flutterd serving on 127.0.0.1:{port} pid {}", std::process::id()));

    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            log(&format!("bind failed on port {port}: {e}"));
            eprintln!("flutterd: cannot bind 127.0.0.1:{port}: {e}");
            return 1;
        }
    };
    listener.set_nonblocking(true).ok();

    let shutdown = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(DaemonState {
        started_at: Instant::now(),
        started_at_ms: now_ms(),
        discovery: discovery::resolve(),
        lsp: None,
        lsp_state: "cold".to_string(),
        lsp_spawn_ms: 0,
        last_analyze: None,
        last_test: None,
        file_hashes: HashMap::new(),
        diagnostics: HashMap::new(),
        shutdown: shutdown.clone(),
    }));

    // Accept loop spawns one thread per connection. State is still a single
    // Mutex, BUT cheap methods (ping/status/logs/stop) must NOT queue behind
    // a 120s analyze: they are answered from lock-free snapshots / atomic
    // flags. Heavy methods (analyze/test/bootstrap) take the state lock and
    // serialize among themselves — that part is intentional, the LSP client
    // and stored diagnostics are shared state.
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let state2 = state.clone();
                let shutdown2 = shutdown.clone();
                std::thread::spawn(move || handle_conn(stream, state2, shutdown2));
                continue;
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                log(&format!("accept error: {e}"));
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    {
        let mut st = state.lock().unwrap();
        if let Some(mut c) = st.lsp.take() { c.shutdown(); }
    }
    remove_pid();
    log("flutterd stopped");
    0
}

fn handle_conn(mut stream: std::net::TcpStream, state: Arc<Mutex<DaemonState>>, shutdown: Arc<AtomicBool>) {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
                let reader = BufReader::new(match stream.try_clone() { Ok(s) => s, Err(_) => return });
                for line in reader.lines() {
                    let line = match line { Ok(l) => l, Err(_) => break };
                    if line.trim().is_empty() { continue; }
                    // Fast path: ping/status/logs/stop without the state lock.
                    // A hung analyze holds the lock for up to timeout; these
                    // must stay responsive (measured 0.04-0.15s idle, minutes
                    // when queued behind analyze — the bug this fixes).
                    let resp = match serde_json::from_str::<Request>(&line) {
                        Ok(req) if is_fast_method(&req.method) => {
                            let id = req.id.clone();
                            match fast_handle(&req, &state, &shutdown) {
                                Ok(result) => json!({"id": id, "ok": true, "result": result}),
                                Err(e) => json!({"id": id, "ok": false, "error": e}),
                            }
                        }
                        Ok(req) => {
                            let mut st = state.lock().unwrap();
                            let id = req.id.clone();
                            match st.handle(&req) {
                                Ok(result) => json!({"id": id, "ok": true, "result": result}),
                                Err(e) => {
                                    log(&format!("error on {}: {e}", req.method));
                                    json!({"id": id, "ok": false, "error": e})
                                }
                            }
                        }
                        Err(e) => json!({"id": null, "ok": false, "error": format!("bad request: {e}")}),
                    };
                    // serde_json already escapes control chars; this guard is
                    // belt-and-braces against any future hand-built payload
                    // containing a literal newline inside a string value,
                    // which would split the one-line frame and corrupt the
                    // client's read_line parse at a fixed column.
                    let mut out = strip_raw_newlines_in_strings(&serde_json::to_string(&resp).unwrap_or_default());
                    out.push('\n');
                    if stream.write_all(out.as_bytes()).is_err() { break; }
                    let _ = stream.flush();
                    if shutdown.load(Ordering::SeqCst) { break; }
                }
}

fn is_fast_method(m: &str) -> bool {
    matches!(m, "ping" | "status" | "logs" | "stop")
}

/// Lock-free fast path. `status` uses try_lock: during a long analyze it
/// returns a snapshot whose mutable counters may lag — honest degradation,
/// never a 120s queue. `ping`/`stop` need no state at all.
fn fast_handle(req: &Request, state: &Arc<Mutex<DaemonState>>, shutdown: &Arc<AtomicBool>) -> Result<Value, String> {
    match req.method.as_str() {
        "ping" => Ok(json!({"ok": true, "pid": std::process::id(), "version": VERSION})),
        "stop" => {
            shutdown.store(true, Ordering::SeqCst);
            Ok(json!({"ok": true, "stopping": true}))
        }
        "logs" => {
            let tail = params_tail(&req.params);
            let text = std::fs::read_to_string(log_path()).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            let n = lines.len();
            let take = if tail >= n { lines } else { lines[n - tail..].to_vec() };
            Ok(json!({"ok": true, "lines": take}))
        }
        "status" => {
            match state.try_lock() {
                Ok(st) => Ok(st.status()),
                Err(_) => Ok(json!({
                    "daemon": {"pid": std::process::id(), "version": VERSION},
                    "busy": true,
                    "busy_note": "an analyze/test is holding the state lock; counters lag until it finishes",
                    "language_server": "busy",
                })),
            }
        }
        _ => Err(format!("unknown fast method: {}", req.method)),
    }
}
