//! flutterd CLI — thin client over the daemon's TCP JSON-lines protocol.
//! `flutterd serve` runs the daemon itself (spawned detached when needed).

mod daemon;
mod discovery;
mod lsp_client;
mod mcp;
mod test_runner;

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn usage() {
    eprintln!(
        "flutterd {VERSION} — persistent Dart language-server daemon for AI agents\n\
USAGE:\n  flutterd ping\n  flutterd status\n  flutterd analyze [path] [--json] [--force-cold] [--fatal-warnings] [--fatal-infos]\n  flutterd analyze-changed [path] [--json]\n  flutterd test [path...] [-- args...]\n  flutterd test-affected <file.dart...>\n  flutterd bootstrap\n  flutterd logs [tail]\n  flutterd stop\n  flutterd serve          (run daemon in foreground)\n  flutterd mcp            (MCP server over stdio, protocol 2024-11-05; auto-starts daemon)\nFLAGS: --json  machine-readable output (default for ping/status)\nENV: FLUTTERD_PORT, FLUTTERD_DART_SDK, FLUTTERD_FLUTTER_ROOT, FLUTTERD_ANALYZE_TIMEOUT_MS, FLUTTERD_STATE_DIR"
    );
}

/// Ensure daemon is running; spawn detached `serve` if needed. Returns pid info line if it had to start.
pub fn ensure_daemon_port() -> Result<u16, String> {
    ensure_daemon().map(|(p, _)| p)
}

pub fn call_daemon(port: u16, method: &str, params: Value) -> Result<Value, String> {
    call(port, method, params)
}

pub fn abs_path_pub(p: &str) -> String {
    abs_path(p)
}

fn ensure_daemon() -> Result<(u16, bool), String> {
    if let Some(info) = daemon::read_live_pid() {
        // Probe: if connect fails, treat as stale and restart below.
        if TcpStream::connect(("127.0.0.1", info.port)).is_ok() {
            return Ok((info.port, false));
        }
        let _ = std::fs::remove_file(daemon::pidfile_path());
    }
    let port = discovery::port();
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("serve")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(0x0000_0008 | 0x0800_0000); // DETACHED_PROCESS | CREATE_NO_WINDOW
        cmd.spawn().map_err(|e| format!("failed to spawn daemon: {e}"))?;
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new(exe)
            .arg("serve")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn daemon: {e}"))?;
    }
    // Poll until connectable (max ~5s).
    for _ in 0..50 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok((port, true));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(format!("daemon did not come up on 127.0.0.1:{port} (see `flutterd logs`)"))
}

fn call(port: u16, method: &str, params: Value) -> Result<Value, String> {
    // One retry on a fresh connection: if the daemon restarted between the
    // ensure-probe and this call (or the probe socket raced the request),
    // surface a transport error only after the retry also fails.
    match call_once(port, method, params.clone()) {
        Err(_) => call_once(port, method, params),
        ok => ok,
    }
}

fn call_once(port: u16, method: &str, params: Value) -> Result<Value, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .map_err(|e| format!("cannot connect to daemon on 127.0.0.1:{port}: {e}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(900))).ok();
    let _ = stream.set_nodelay(true);
    let req = json!({"id": 1, "method": method, "params": params});
    let mut line = serde_json::to_string(&req).map_err(|e| e.to_string())?;
    line.push('\n');
    stream.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
    stream.flush().ok();
    let mut reader = BufReader::new(stream);
    // Read until a newline-terminated line. A single read_line is enough for
    // `ping`, but a large analyze response (3113 files, hundreds of
    // diagnostics) can arrive split across TCP segments; read_line on a
    // BufReader handles that, BUT if the payload ever contains a raw newline
    // inside a string the first line is truncated JSON. Accumulate until
    // the buffer parses (or EOF), which is robust to both.
    let mut resp_line = String::new();
    loop {
        let mut chunk = String::new();
        let n = reader.read_line(&mut chunk).map_err(|e| e.to_string())?;
        if n == 0 { break; }
        resp_line.push_str(&chunk);
        if serde_json::from_str::<Value>(resp_line.trim()).is_ok() { break; }
    }
    if resp_line.trim().is_empty() {
        return Err("daemon closed connection without responding".to_string());
    }
    let resp: Value = serde_json::from_str(&resp_line).map_err(|e| e.to_string())?;
    if resp["ok"].as_bool().unwrap_or(false) {
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    } else {
        Err(resp["error"].as_str().unwrap_or("unknown daemon error").to_string())
    }
}

fn abs_path(p: &str) -> String {
    let pb = PathBuf::from(p);
    if pb.is_absolute() {
        pb.to_string_lossy().to_string()
    } else {
        std::env::current_dir()
            .map(|c| c.join(&pb).to_string_lossy().to_string())
            .unwrap_or_else(|_| p.to_string())
    }
}

fn print_analyze(result: &Value, as_json: bool) {
    if as_json {
        println!("{}", serde_json::to_string_pretty(result).unwrap_or_default());
        return;
    }
    if let Some(diags) = result["diagnostics"].as_array() {
        for d in diags {
            let sev = d["severity"].as_str().unwrap_or("?");
            let msg = d["message"].as_str().unwrap_or("");
            let file = d["file"].as_str().unwrap_or("");
            let line = d["line"].as_u64().unwrap_or(0);
            let col = d["col"].as_u64().unwrap_or(0);
            // Mirror flutter's legacy analyze format: [error] message (file:line:col)
            println!("[{sev}] {msg} ({file}:{line}:{col})");
        }
    }
    let n = result["diagnostics_count"].as_u64().unwrap_or(0);
    let e = result["error_count"].as_u64().unwrap_or(0);
    let cold = result["cold_start_ms"].as_u64().unwrap_or(0);
    let ana = result["analysis_ms"].as_u64().unwrap_or(0);
    if n == 0 {
        println!("No issues found! (cold_start {cold}ms, analysis {ana}ms)");
    } else {
        println!("{n} diagnostic(s), {e} error(s) — cold_start {cold}ms, analysis {ana}ms");
    }
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() || has_flag(&args, "--help") || has_flag(&args, "-h") {
        usage();
        std::process::exit(if args.is_empty() { 2 } else { 0 });
    }
    let as_json = has_flag(&args, "--json");
    let cmd = args[0].as_str();

    match cmd {
        "serve" => std::process::exit(daemon::serve()),
        "mcp" => std::process::exit(mcp::run()),
        "ping" => {
            match ensure_daemon().and_then(|(port, _)| call(port, "ping", json!({}))) {
                Ok(r) => { println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default()); std::process::exit(0); }
                Err(e) => { eprintln!("flutterd ping failed: {e}"); std::process::exit(1); }
            }
        }
        "status" => {
            match ensure_daemon().and_then(|(port, _)| call(port, "status", json!({}))) {
                Ok(r) => { println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default()); std::process::exit(0); }
                Err(e) => { eprintln!("flutterd status failed: {e}"); std::process::exit(1); }
            }
        }
        "analyze" | "analyze-changed" => {
            let changed = cmd == "analyze-changed";
            let path_arg = args.iter().skip(1).find(|a| !a.starts_with('-')).cloned().unwrap_or_else(|| ".".to_string());
            let params = json!({
                "path": abs_path(&path_arg),
                "force_cold": has_flag(&args, "--force-cold"),
                "fatal_warnings": has_flag(&args, "--fatal-warnings"),
                "fatal_infos": has_flag(&args, "--fatal-infos"),
            });
            let method = if changed { "analyze_changed" } else { "analyze" };
            match ensure_daemon().and_then(|(port, _)| call(port, method, params)) {
                Ok(r) => {
                    print_analyze(&r, as_json);
                    std::process::exit(if r["fatal"].as_bool().unwrap_or(false) { 1 } else { 0 });
                }
                Err(e) => {
                    eprintln!("flutterd analyze failed: {e}");
                    std::process::exit(2);
                }
            }
        }
        "test" => {
            let mut test_args: Vec<String> = Vec::new();
            let mut after_dd = false;
            for a in args.iter().skip(1) {
                if a == "--" { after_dd = true; continue; }
                if after_dd || !a.starts_with('-') { test_args.push(abs_path_maybe(a)); }
                else { test_args.push(a.clone()); }
            }
            match ensure_daemon().and_then(|(port, _)| call(port, "test", json!({"args": test_args}))) {
                Ok(r) => {
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
                    } else {
                        print!("{}", r["output"].as_str().unwrap_or(""));
                        eprintln!("(flutter test exit {}, {}ms)", r["exit_code"], r["duration_ms"]);
                    }
                    std::process::exit(r["exit_code"].as_i64().unwrap_or(1) as i32);
                }
                Err(e) => { eprintln!("flutterd test: {e}"); std::process::exit(2); }
            }
        }
        "test-affected" => {
            let files: Vec<String> = args.iter().skip(1).filter(|a| !a.starts_with('-')).map(|a| abs_path(a)).collect();
            if files.is_empty() {
                eprintln!("usage: flutterd test-affected <changed.dart file...>");
                std::process::exit(2);
            }
            let params = json!({"files": files, "path": abs_path(".")});
            match ensure_daemon().and_then(|(port, _)| call(port, "test_affected", params)) {
                Ok(r) => {
                    if as_json {
                        println!("{}", serde_json::to_string_pretty(&r).unwrap_or_default());
                    } else {
                        if let Some(m) = r["affected_mapped"].as_array() {
                            for f in m { eprintln!("mapped test: {}", f.as_str().unwrap_or("")); }
                        }
                        print!("{}", r["output"].as_str().unwrap_or(""));
                        eprintln!("(flutter test exit {}, {}ms)", r["exit_code"], r["duration_ms"]);
                    }
                    std::process::exit(r["exit_code"].as_i64().unwrap_or(1) as i32);
                }
                Err(e) => { eprintln!("flutterd test-affected: {e}"); std::process::exit(2); }
            }
        }
        "bootstrap" => {
            match ensure_daemon().and_then(|(port, _)| call(port, "bootstrap", json!({}))) {
                Ok(r) => {
                    print!("{}", r["output"].as_str().unwrap_or(""));
                    eprintln!("(bootstrap exit {}, bootstrapped={})", r["exit_code"], r["bootstrapped"]);
                    std::process::exit(r["exit_code"].as_i64().unwrap_or(1) as i32);
                }
                Err(e) => { eprintln!("flutterd bootstrap failed: {e}"); std::process::exit(2); }
            }
        }
        "logs" => {
            let tail: usize = args.iter().skip(1).find_map(|a| a.parse().ok()).unwrap_or(100);
            match ensure_daemon().and_then(|(port, _)| call(port, "logs", json!({"tail": tail}))) {
                Ok(r) => {
                    if let Some(lines) = r["lines"].as_array() {
                        for l in lines { println!("{}", l.as_str().unwrap_or("")); }
                    }
                    std::process::exit(0);
                }
                Err(e) => {
                    // Fall back to raw log file if daemon unreachable mid-shutdown etc.
                    let p = daemon::log_path();
                    match std::fs::read_to_string(&p) {
                        Ok(t) => { print!("{t}"); std::process::exit(0); }
                        Err(_) => { eprintln!("flutterd logs failed: {e}"); std::process::exit(1); }
                    }
                }
            }
        }
        "stop" => {
            match daemon::read_live_pid() {
                None => { println!("flutterd: daemon not running (no live pidfile)"); std::process::exit(0); }
                Some(info) => {
                    match call(info.port, "stop", json!({})) {
                        Ok(_) => {
                            println!("flutterd: stop requested (pid {})", info.pid);
                            // Wait briefly for pidfile removal.
                            for _ in 0..20 {
                                if daemon::pidfile_path().exists() {
                                    std::thread::sleep(Duration::from_millis(100));
                                } else { break; }
                            }
                            std::process::exit(0);
                        }
                        Err(e) => {
                            eprintln!("flutterd stop failed: {e}");
                            // Last resort: kill by pid so we never leave a zombie daemon holding the port.
                            #[cfg(windows)]
                            {
                                let _ = std::process::Command::new("taskkill")
                                    .args(["/PID", &info.pid.to_string(), "/F"])
                                    .status();
                            }
                            let _ = std::fs::remove_file(daemon::pidfile_path());
                            std::process::exit(1);
                        }
                    }
                }
            }
        }
        _ => {
            eprintln!("unknown command: {cmd}");
            usage();
            std::process::exit(2);
        }
    }
}

fn abs_path_maybe(p: &str) -> String {
    if p.contains('/') || p.contains('\\') || p.ends_with(".dart") {
        abs_path(p)
    } else {
        p.to_string()
    }
}

// Keep Path referenced for future helpers.
#[allow(dead_code)]
fn _unused(_: &Path) {}
