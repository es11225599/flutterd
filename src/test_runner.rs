//! `flutter test` subprocess runner + heuristic affected-test mapping.
//!
//! Honesty rule: if the Flutter SDK is not bootstrapped (no bin/cache), tests are
//! NOT run and NOT faked — a clear error names what is missing. flutter_tester,
//! frontend_server_aot snapshot and the patched SDK only arrive via bootstrap.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

pub struct TestOutcome {
    pub exit_code: i32,
    pub duration_ms: u64,
    pub output_tail: String,
}

pub const NOT_BOOTSTRAPPED_MSG: &str = "Flutter SDK not bootstrapped yet; run flutter once (or `flutterd bootstrap`) — test requires engine artifacts (frontend_server_aot snapshot, flutter_tester, patched SDK) that only the Flutter bootstrap downloads.";

pub fn run_flutter_test(flutter_bat: &Path, args: &[String], cwd: Option<&Path>) -> Result<TestOutcome, String> {
    let mut cmd = Command::new(flutter_bat);
    cmd.arg("test");
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // `flutter test` requires a pubspec.yaml in cwd. The daemon's cwd is
    // wherever it was first spawned, so the caller must pass the project
    // root explicitly; args may be absolute paths.
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let start = Instant::now();
    let out = cmd
        .output()
        .map_err(|e| format!("failed to spawn {}: {e}", flutter_bat.display()))?;
    let mut tail = String::from_utf8_lossy(&out.stdout).to_string();
    tail.push_str(&String::from_utf8_lossy(&out.stderr));
    // Stream-through alternative for interactive use is in the daemon (inherit stdio there);
    // here we capture so the CLI can relay + record. Tail kept bounded.
    if tail.len() > 32 * 1024 {
        tail = tail[tail.len() - 32 * 1024..].to_string();
    }
    Ok(TestOutcome {
        exit_code: out.status.code().unwrap_or(-1),
        duration_ms: start.elapsed().as_millis() as u64,
        output_tail: tail,
    })
}

/// Map changed .dart source files to likely test files by convention (heuristic):
/// - `lib/foo.dart`          -> `test/foo_test.dart`, `test/widget_test.dart` (only if exists)
/// - `lib/foo/bar.dart`      -> `test/foo/bar_test.dart`, `test/foo_test.dart`
/// - `foo.dart` (same dir)   -> `foo_test.dart`, `test/foo_test.dart`
/// - files already `*_test.dart` map to themselves.
/// Only paths that exist on disk are returned.
pub fn affected_tests(changed: &[PathBuf], project_root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf, out: &mut Vec<PathBuf>| {
        if p.is_file() && !out.contains(&p) {
            out.push(p);
        }
    };
    for f in changed {
        let name = f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        if name.ends_with("_test.dart") {
            push(f.clone(), &mut out);
            continue;
        }
        let stem = name.trim_end_matches(".dart");
        let parent = f.parent().map(|p| p.to_path_buf()).unwrap_or_default();

        // sibling *_test.dart
        push(parent.join(format!("{stem}_test.dart")), &mut out);

        // test/ conventions relative to project root
        let rel = f.strip_prefix(project_root).unwrap_or(f);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        let inner = rel_str.strip_prefix("lib/").unwrap_or(&rel_str);
        let inner_stem = inner.trim_end_matches(".dart");
        push(project_root.join("test").join(format!("{inner_stem}_test.dart")), &mut out);
        // flat conventional location
        push(project_root.join("test").join(format!("{stem}_test.dart")), &mut out);
        if let Some(pos) = inner.rfind('/') {
            push(
                project_root.join("test").join(&inner[..pos]).join(format!("{stem}_test.dart")),
                &mut out,
            );
        }
        // default widget test (very common in generated projects) — only if exists
        push(project_root.join("test").join("widget_test.dart"), &mut out);
    }
    out
}
