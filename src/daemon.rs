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
        if changed_only {
            files.retain(|f| {
                let cur = std::fs::read_to_string(f).map(|t| simple_hash(&t)).unwrap_or_default();
                self.file_hashes.get(f).map(|h| h != &cur).unwrap_or(true)
            });
        }
        if files.is_empty() && changed_only {
            // Nothing changed: return stored diagnostics for the target scope.
            let all: Vec<Diagnostic> = self.diagnostics.values().flatten().map(|d| Diagnostic {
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

        for f in &files {
            if let Ok(t) = std::fs::read_to_string(f) {
                self.file_hashes.insert(f.clone(), simple_hash(&t));
            }
        }
        let mut all: Vec<DiagnosticSerde> = Vec::new();
        for (uri, diags) in &results {
            let ser: Vec<DiagnosticSerde> = diags.iter().map(DiagnosticSerde::from).collect();
            self.diagnostics.insert(uri.clone(), ser.clone());
            all.extend(ser);
        }
        // Files with no diagnostics entry: clear stale entries.
        for f in &files {
            let uri = crate::lsp_client::path_to_uri(f);
            if !results.contains_key(&uri) {
                self.diagnostics.insert(uri, Vec::new());
            }
        }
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
            "files_analyzed": files.iter().map(|f| f.to_string_lossy().to_string()).collect::<Vec<_>>(),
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
        let outcome = test_runner::run_flutter_test(&bat, &args)?;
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

    // Accept loop on main thread; each connection handled inline (JSON-lines, one request per line).
    // Sequential handling is intentional: analyze/test are long-running and shared state is the point.
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(600)));
                let reader = BufReader::new(match stream.try_clone() { Ok(s) => s, Err(_) => continue });
                for line in reader.lines() {
                    let line = match line { Ok(l) => l, Err(_) => break };
                    if line.trim().is_empty() { continue; }
                    let resp = {
                        let mut st = state.lock().unwrap();
                        match serde_json::from_str::<Request>(&line) {
                            Ok(req) => {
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
                        }
                    };
                    let mut out = serde_json::to_string(&resp).unwrap_or_default();
                    out.push('\n');
                    if stream.write_all(out.as_bytes()).is_err() { break; }
                    let _ = stream.flush();
                    if shutdown.load(Ordering::SeqCst) { break; }
                }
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
