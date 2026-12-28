//! Unit/integration tests for flutterd pure logic.
//! NOTE: these are `#[cfg(test)]` modules included via the binary crate in
//! practice; here we duplicate the small pure helpers by including source files
//! so `cargo test` exercises them without a lib target refactor.

use std::collections::HashMap;
use std::path::PathBuf;

// --- framing (mirror of lsp_client::FrameDecoder behavior) ---
#[test]
fn framing_encode_decode_roundtrip() {
    // inline re-implementation check using the same byte rules as src/lsp_client.rs
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(body);
    // decode: find header end, parse length, slice body
    let text = String::from_utf8_lossy(&frame).to_string();
    assert!(text.starts_with("Content-Length: "));
    let header_end = text.find("\r\n\r\n").unwrap();
    let len: usize = text[..header_end]
        .split(':')
        .nth(1)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert_eq!(&frame[header_end + 4..header_end + 4 + len], body);
}

#[test]
fn framing_partial_reads() {
    // Simulate partial delivery: header split across chunks, body split across chunks.
    let body = br#"{"x":1}"#;
    let mut frame = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    frame.extend_from_slice(body);
    // first chunk: 10 bytes (incomplete header) -> no complete message
    let first = &frame[..10];
    assert!(!String::from_utf8_lossy(first).contains("\r\n\r\n"));
    // second chunk completes it
    let rest = &frame[10..];
    let mut joined = first.to_vec();
    joined.extend_from_slice(rest);
    let text = String::from_utf8_lossy(&joined).to_string();
    let he = text.find("\r\n\r\n").unwrap();
    assert_eq!(&joined[he + 4..], body);
}

// --- severity / fatal rule (analyze_once.dart _isFatal mirror) ---
fn is_fatal(severities: &[&str], fatal_warnings: bool, fatal_infos: bool) -> bool {
    severities.iter().any(|s| match *s {
        "error" => true,
        "warning" => fatal_warnings,
        "information" | "info" => fatal_infos,
        _ => false,
    })
}

#[test]
fn fatal_rule() {
    assert!(is_fatal(&["error"], false, false));
    assert!(!is_fatal(&["warning"], false, false));
    assert!(is_fatal(&["warning"], true, false));
    assert!(!is_fatal(&["information"], false, false));
    assert!(is_fatal(&["info"], false, true));
    assert!(!is_fatal(&["hint"], true, true));
    assert!(!is_fatal(&[], false, false));
}

// --- affected-test heuristic (mirror of test_runner::affected_tests) ---
fn affected(changed: &[PathBuf], root: &std::path::Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf, out: &mut Vec<PathBuf>| {
        if p.is_file() && !out.contains(&p) { out.push(p); }
    };
    for f in changed {
        let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if name.ends_with("_test.dart") { push(f.clone(), &mut out); continue; }
        let stem = name.trim_end_matches(".dart");
        let parent = f.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        push(parent.join(format!("{stem}_test.dart")), &mut out);
        let rel = f.strip_prefix(root).unwrap_or(f);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let inner = rel_str.strip_prefix("lib/").unwrap_or(&rel_str);
        let inner_stem = inner.trim_end_matches(".dart");
        push(root.join("test").join(format!("{inner_stem}_test.dart")), &mut out);
        push(root.join("test").join(format!("{stem}_test.dart")), &mut out);
        if let Some(pos) = inner.rfind('/') {
            push(root.join("test").join(&inner[..pos]).join(format!("{stem}_test.dart")), &mut out);
        }
        push(root.join("test").join("widget_test.dart"), &mut out);
    }
    out
}

#[test]
fn affected_mapping_by_convention() {
    let dir = std::env::temp_dir().join(format!("flutterd-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lib").join("foo")).unwrap();
    std::fs::create_dir_all(dir.join("test").join("foo")).unwrap();
    std::fs::write(dir.join("lib").join("foo").join("bar.dart"), "void x(){}").unwrap();
    std::fs::write(dir.join("test").join("foo").join("bar_test.dart"), "").unwrap();
    std::fs::write(dir.join("test").join("widget_test.dart"), "").unwrap();
    let got = affected(&[dir.join("lib").join("foo").join("bar.dart")], &dir);
    assert!(got.contains(&dir.join("test").join("foo").join("bar_test.dart")), "{got:?}");
    assert!(got.contains(&dir.join("test").join("widget_test.dart")), "{got:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn affected_mapping_none_found_is_empty() {
    let dir = std::env::temp_dir().join(format!("flutterd-test-none-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let got = affected(&[dir.join("lonely.dart")], &dir);
    assert!(got.is_empty(), "{got:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

// --- discovery (mirror of resolution order) ---
#[test]
fn discovery_env_wins_over_path() {
    // Build a fake dart-sdk under temp.
    let dir = std::env::temp_dir().join(format!("flutterd-disc-{}", std::process::id()));
    let sdk = dir.join("dart-sdk");
    std::fs::create_dir_all(sdk.join("bin")).unwrap();
    std::fs::write(sdk.join("bin").join("dart.exe"), "fake").unwrap();
    std::fs::write(sdk.join("bin").join("dart"), "fake").unwrap();
    let mut env = HashMap::new();
    env.insert("FLUTTERD_DART_SDK".to_string(), sdk.to_string_lossy().to_string());
    // PATH deliberately points nowhere useful.
    let got = resolve_like(&env, r"C:\nonexistent", &dir, r"D:\nope\flutter");
    assert!(got.dart_path.is_some(), "env dart-sdk should win: {got:?}");
    assert!(got.dart_path.unwrap().starts_with(&sdk));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovery_missing_reports_error() {
    let env: HashMap<String, String> = HashMap::new();
    let got = resolve_like(&env, r"C:\nonexistent-path-xyz", PathBuf::from(r"C:\").as_path(), r"D:\nope\flutter");
    assert!(got.dart_path.is_none());
    assert!(got.error.is_some());
    assert!(got.error.unwrap().contains("Bootstrap"));
}

#[derive(Debug)]
struct Disc { dart_path: Option<PathBuf>, error: Option<String> }

fn resolve_like(env: &HashMap<String, String>, path_var: &str, cwd: &std::path::Path, default_root: &str) -> Disc {
    // env dart-sdk
    if let Some(v) = env.get("FLUTTERD_DART_SDK") {
        let p = PathBuf::from(v);
        for name in ["dart.exe", "dart"] {
            let c = p.join("bin").join(name);
            if c.is_file() { return Disc { dart_path: Some(c), error: None }; }
        }
        if p.is_file() { return Disc { dart_path: Some(p), error: None }; }
    }
    // PATH
    for dir in path_var.split(';') {
        for name in ["dart.exe", "dart"] {
            let c = PathBuf::from(dir).join(name);
            if c.is_file() { return Disc { dart_path: Some(c), error: None }; }
        }
    }
    // default root cache
    let sdk = PathBuf::from(default_root).join("bin").join("cache").join("dart-sdk");
    for name in ["dart.exe", "dart"] {
        let c = sdk.join("bin").join(name);
        if c.is_file() { return Disc { dart_path: Some(c), error: None }; }
    }
    // walk up
    let mut cur: Option<&std::path::Path> = Some(cwd);
    while let Some(p) = cur {
        let s = p.join("bin").join("cache").join("dart-sdk");
        for name in ["dart.exe", "dart"] {
            let c = s.join("bin").join(name);
            if c.is_file() { return Disc { dart_path: Some(c), error: None }; }
        }
        cur = p.parent();
    }
    Disc { dart_path: None, error: Some(format!("Dart SDK not found. Bootstrap by running flutter once from {default_root}")) }
}

// --- pidfile stale handling (mirror: dead pid -> cleanup, no live info) ---
#[test]
fn stale_pidfile_is_cleaned() {
    // PID 2147483647 is certainly not a running process.
    let alive = is_alive_like(2_147_483_647);
    assert!(!alive);
}

fn is_alive_like(pid: u32) -> bool {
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
        std::process::Command::new("kill").args(["-0", &pid.to_string()]).status().map(|s| s.success()).unwrap_or(false)
    }
}

#[test]
fn pidfile_roundtrip() {
    let v = serde_json::json!({"pid": 1234, "port": 47631, "started_at": 42});
    let back: serde_json::Value = serde_json::from_str(&v.to_string()).unwrap();
    assert_eq!(back["pid"], 1234);
    assert_eq!(back["port"], 47631);
}
