//! Dart / Flutter SDK discovery.
//!
//! Order (first hit wins), all configurable:
//! 1. env FLUTTERD_DART_SDK (a dart-sdk dir, or a dart binary) / FLUTTERD_FLUTTER_ROOT
//! 2. `dart` on PATH
//! 3. `<default-flutter-root>\bin\cache\dart-sdk\bin\dart.exe`
//! 4. walk up from CWD looking for `bin\cache\dart-sdk`
//!
//! Stamp files (engine.stamp etc.) are read at runtime if present — never hardcoded.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

#[cfg(windows)]
pub const DEFAULT_FLUTTER_ROOT: &str = r"D:\Open Source Project\flutter\flutter";
#[cfg(not(windows))]
pub const DEFAULT_FLUTTER_ROOT: &str = "";
pub const DEFAULT_PORT: u16 = 47631;

#[derive(Debug, Clone)]
pub struct Discovery {
    pub dart_path: Option<PathBuf>,
    pub dart_sdk: Option<PathBuf>,
    pub flutter_root: Option<PathBuf>,
    pub bootstrapped: bool,
    pub error: Option<String>,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

/// Find `dart`/`dart.exe` on PATH (pure, testable with an explicit PATH value).
pub fn find_on_path(path_var: &str, exe_names: &[&str]) -> Option<PathBuf> {
    for dir in path_var.split(std::path::MAIN_SEPARATOR).filter(|s| !s.is_empty()) {
        let base = PathBuf::from(dir.trim_matches('"'));
        for name in exe_names {
            let cand = base.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

pub fn dart_sdk_from_dart_bin(dart: &Path) -> Option<PathBuf> {
    // ...\dart-sdk\bin\dart.exe -> ...\dart-sdk
    let bin = dart.parent()?;
    let sdk = bin.parent()?;
    if sdk.file_name().map(|n| n.eq_ignore_ascii_case("dart-sdk")).unwrap_or(false) {
        Some(sdk.to_path_buf())
    } else {
        // sibling of a flutter checkout's bin/cache layout, best effort: parent of bin
        Some(sdk.to_path_buf())
    }
}

fn dart_in_sdk(sdk: &Path) -> Option<PathBuf> {
    for name in ["dart.exe", "dart"] {
        let c = sdk.join("bin").join(name);
        if c.is_file() {
            return Some(c);
        }
    }
    None
}

fn sdk_in_flxutter_cache(root: &Path) -> Option<PathBuf> {
    let sdk = root.join("bin").join("cache").join("dart-sdk");
    if dart_in_sdk(&sdk).is_some() {
        Some(sdk)
    } else {
        None
    }
}

/// Walk up from `start` looking for a dir containing bin\cache\dart-sdk (a flutter root).
pub fn walk_up_flutter_root(start: &Path) -> Option<PathBuf> {
    let mut cur: Option<&Path> = Some(start);
    while let Some(p) = cur {
        if sdk_in_flxutter_cache(p).is_some() {
            return Some(p.to_path_buf());
        }
        cur = p.parent();
    }
    None
}

pub fn is_bootstrapped(root: &Path) -> bool {
    // Bootstrapped == bin/cache exists with a dart-sdk (engine artifacts arrive with it).
    root.join("bin").join("cache").join("dart-sdk").is_dir()
}

/// Read a `<root>/bin/cache/engine.stamp` style file at runtime (content hash), if present.
pub fn read_stamp(root: &Path) -> Option<String> {
    let p = root.join("bin").join("cache").join("engine.stamp");
    std::fs::read_to_string(p).ok().map(|s| s.trim().to_string())
}

/// Pure resolution core: pass env/path values explicitly for tests.
pub fn resolve_with(
    env_map: &HashMap<String, String>,
    path_var: &str,
    cwd: &Path,
    default_root: &str,
) -> Discovery {
    let get = |k: &str| env_map.get(k).cloned().filter(|v| !v.trim().is_empty());

    let mut flutter_root: Option<PathBuf> = get("FLUTTERD_FLUTTER_ROOT").map(PathBuf::from);
    let mut dart_path: Option<PathBuf> = None;
    let mut dart_sdk: Option<PathBuf> = None;

    // 1a. FLUTTERD_DART_SDK: either a dart binary or a dart-sdk directory.
    if let Some(v) = get("FLUTTERD_DART_SDK") {
        let p = PathBuf::from(&v);
        if p.is_file() {
            dart_sdk = dart_sdk_from_dart_bin(&p);
            dart_path = Some(p);
        } else if let Some(d) = dart_in_sdk(&p) {
            dart_path = Some(d);
            dart_sdk = Some(p);
        }
    }
    // 1b. FLUTTERD_FLUTTER_ROOT
    if dart_path.is_none() {
        if let Some(root) = &flutter_root {
            if let Some(sdk) = sdk_in_flxutter_cache(root) {
                dart_path = dart_in_sdk(&sdk);
                dart_sdk = Some(sdk);
            }
        }
    }
    // 2. dart on PATH
    if dart_path.is_none() {
        if let Some(d) = find_on_path(path_var, &["dart.exe", "dart"]) {
            dart_sdk = dart_sdk_from_dart_bin(&d);
            dart_path = Some(d);
        }
    }
    // 3. default flutter root cache
    if dart_path.is_none() {
        let root = PathBuf::from(default_root);
        if let Some(sdk) = sdk_in_flxutter_cache(&root) {
            dart_path = dart_in_sdk(&sdk);
            dart_sdk = Some(sdk);
            if flutter_root.is_none() {
                flutter_root = Some(root);
            }
        }
    }
    // 4. walk up from CWD
    if dart_path.is_none() {
        if let Some(root) = walk_up_flutter_root(cwd) {
            dart_sdk = sdk_in_flxutter_cache(&root);
            dart_path = dart_sdk.as_ref().and_then(|s| dart_in_sdk(s));
            if flutter_root.is_none() {
                flutter_root = Some(root);
            }
        }
    }
    // Flutter root may still be known (env / default) even if not bootstrapped.
    if flutter_root.is_none() {
        let d = PathBuf::from(default_root);
        if flutter_entry_exists(&d) {
            flutter_root = Some(d);
        }
    }

    let bootstrapped = flutter_root
        .as_ref()
        .map(|r| is_bootstrapped(r))
        .unwrap_or(false);

    let error = if dart_path.is_none() {
        Some(format!(
            "Dart SDK not found. Looked in: FLUTTERD_DART_SDK, FLUTTERD_FLUTTER_ROOT, `dart` on PATH, {default_root}\\bin\\cache\\dart-sdk, and walking up from {}. \
Bootstrap by running flutter once from {} (first run downloads the Dart SDK + engine artifacts), or set FLUTTERD_DART_SDK / add dart to PATH.",
            cwd.display(),
            default_root
        ))
    } else {
        None
    };

    Discovery { dart_path, dart_sdk, flutter_root, bootstrapped, error }
}

pub fn resolve() -> Discovery {
    let mut map = HashMap::new();
    for k in ["FLUTTERD_DART_SDK", "FLUTTERD_FLUTTER_ROOT", "FLUTTERD_PORT", "FLUTTERD_ANALYZE_TIMEOUT_MS"] {
        if let Ok(v) = std::env::var(k) {
            map.insert(k.to_string(), v);
        }
    }
    let path_var = std::env::var("PATH").unwrap_or_default();
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    resolve_with(&map, &path_var, &cwd, DEFAULT_FLUTTER_ROOT)
}

pub fn port() -> u16 {
    std::env::var("FLUTTERD_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(DEFAULT_PORT)
}

pub fn analyze_timeout_ms() -> u64 {
    std::env::var("FLUTTERD_ANALYZE_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(120_000)
}

/// State dir: FLUTTERD_STATE_DIR, else %LOCALAPPDATA%\flutterd on Windows,
/// $XDG_STATE_HOME/flutterd or ~/.local/state/flutterd elsewhere (never the
/// OS temp dir, which macOS purges and Windows resets unpredictably).
///
/// Split-brain guard: legacy `~/.local/share/flutterd` (set by hand in
/// shells/worker envs during 2026-12 debugging) is IGNORED unless it holds
/// the live pidfile — two state dirs meant CLI and MCP talked to different
/// daemons and fought over port 47631. If FLUTTERD_STATE_DIR points at the
/// legacy share dir but the live daemon's pidfile is in state/, prefer
/// state/ so every client converges on the one true daemon.
pub fn state_dir() -> PathBuf {
    if let Ok(v) = std::env::var("FLUTTERD_STATE_DIR") {
        if !v.trim().is_empty() {
            let p = PathBuf::from(&v);
            if is_legacy_share_dir(&p) {
                if let Some(canonical) = canonical_state_dir() {
                    if canonical != p {
                        return canonical;
                    }
                }
            }
            return p;
        }
    }
    #[cfg(windows)]
    if let Ok(v) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(v).join("flutterd");
    }
    #[cfg(not(windows))]
    {
        if let Ok(v) = std::env::var("XDG_STATE_HOME") {
            if !v.trim().is_empty() {
                return PathBuf::from(v).join("flutterd");
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(".local").join("state").join("flutterd");
        }
    }
    std::env::temp_dir().join("flutterd")
}

fn is_legacy_share_dir(p: &Path) -> bool {
    if let Ok(home) = std::env::var("HOME") {
        return *p == PathBuf::from(&home).join(".local").join("share").join("flutterd");
    }
    false
}

fn canonical_state_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    std::env::var("LOCALAPPDATA").ok().map(|v| PathBuf::from(v).join("flutterd")).or_else(|| {
        std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".local").join("state").join("flutterd"))
    })?;
    #[cfg(not(windows))]
    {
        if let Ok(v) = std::env::var("XDG_STATE_HOME") {
            if !v.trim().is_empty() {
                return Some(PathBuf::from(v).join("flutterd"));
            }
        }
        std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".local").join("state").join("flutterd"))
    }
}

/// Flutter entrypoint for this platform. On Windows the .bat shim is the
/// only launcher; everywhere else `bin/flutter` (the .bat is not executable
/// and spawning it fails with Permission denied).
pub fn flutter_bat(root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let bat = root.join("bin").join("flutter.bat");
        if bat.is_file() {
            return bat;
        }
    }
    root.join("bin").join("flutter")
}

/// Same platform rule for the `bin/flutter.bat` existence probe in resolve().
pub fn flutter_entry_exists(root: &Path) -> bool {
    #[cfg(windows)]
    {
        if root.join("bin").join("flutter.bat").is_file() {
            return true;
        }
    }
    root.join("bin").join("flutter").is_file()
}
