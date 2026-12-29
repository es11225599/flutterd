# flutterd

A persistent daemon (single Rust binary) that keeps the Dart language server — and, once discovered, the real Flutter toolchain — **warm across calls** for AI agents that run `flutter analyze` / `flutter test` after every edit.

## Why

The AI edit loop is the hottest path: edit a file → analyze → (maybe) test → repeat. Each `flutter analyze` invocation pays the full cold start of the Dart analysis server before it can answer a single diagnostic. flutterd removes that repeated cost:

- One long-lived `dart language-server` child process, spawned once and reused across calls.
- Text changes are pushed incrementally (`didOpen` / `didChange`); diagnostics are collected until analysis goes quiet.
- First call is slow (reported honestly as `cold_start_ms`); warm calls only pay `analysis_ms`.
- A tiny MCP server (`flutterd mcp`) exposes the same engine to MCP clients (Claude Desktop, Goose, …) over stdio, forwarding to the **same shared daemon** — never a second language server per client.

## Architecture

```
AI agent / MCP client            Human / script
        |                              |
        v                              v
  flutterd mcp (stdio           flutterd <cmd>   (thin CLI client)
   JSON-RPC, NDJSON)                  |
        |                             |
        +--------------+--------------+
                       |
                       v
        TCP 127.0.0.1:47631  {id, method, params}  ->  {id, ok, result|error}
                       |
                       v
              flutterd serve  (daemon, detached)
              pid.json + flutterd.log in %LOCALAPPDATA%\flutterd
                 |            |                 |
                 v            v                 v
        dart language-server  flutter test   (real toolchain subprocess;
        (warm, reused)        via flutter.bat  never faked)
```

Transport CLI↔daemon: TCP listener on `127.0.0.1`, JSON-lines protocol (one request/response per line). Port from `FLUTTERD_PORT` (default `47631`). Stale pidfiles (dead pid) are cleaned up on next start.

## Requirements

- **Rust** (to build): `cargo build --release`.
- **Dart SDK** (for `analyze`): discovered, in order — `FLUTTERD_DART_SDK` / `FLUTTERD_FLUTTER_ROOT`, `dart` on PATH, `<flutter-root>\bin\cache\dart-sdk\bin\dart.exe`, walking up from CWD. If none is found the daemon still starts; `status` reports the problem and analyze returns a clear error naming where it looked and how to bootstrap.
- **Flutter checkout + one-time bootstrap** (for `test`): `test` needs engine artifacts (`frontend_server_aot` snapshot, `flutter_tester`, patched SDK) that only the Flutter bootstrap downloads. `flutterd bootstrap` runs `flutter --version` once to trigger that download. Until bootstrapped, `test` is an honest error — never a fabricated result.
- Target Flutter checkout used during development: `D:\Open Source Project\flutter\flutter` (master). Stamp files (e.g. `engine.stamp`) are read at runtime if present — never hardcoded.

## Build

```sh
cargo build --release
# binary: target/release/flutterd(.exe)
cargo test
```

Dependencies: `serde` / `serde_json` only. Everything else (TCP, threads, framing, LSP client) is std-only — deliberate, to keep the binary small and auditable.

## Configuration

| Env var | Default | Purpose |
|---|---|---|
| `FLUTTERD_PORT` | `47631` | Daemon TCP port |
| `FLUTTERD_DART_SDK` | — | Dart SDK dir or path to `dart` binary |
| `FLUTTERD_FLUTTER_ROOT` | `D:\Open Source Project\flutter\flutter` | Flutter root for cache discovery + `flutter.bat` |
| `FLUTTERD_ANALYZE_TIMEOUT_MS` | `120000` | Max analyze wait |
| `FLUTTERD_STATE_DIR` | `%LOCALAPPDATA%\flutterd` | pid.json + log location |

## CLI usage

### `flutterd ping`
Starts the daemon if needed, prints pretty JSON.

```json
{ "ok": true, "pid": 6276, "version": "0.1.0" }
```

### `flutterd status`
Daemon pid/uptime, Dart path or the exact discovery error, language-server state (`cold`/`warming`/`ready`), last analyze stats (`duration_ms`, `cold_start_ms`, `analysis_ms`, diagnostics count), last test, cache dir.

### `flutterd analyze [path] [--json] [--force-cold] [--fatal-warnings] [--fatal-infos]`
Primary fast path. Spawns (once, kept alive):

```
dart language-server --dart-sdk <sdk> --disable-server-feature-completion --disable-server-feature-search --no-with-fine-dependencies
```

(Flags verified from flutter_tools `packages/flutter_tools/lib/src/dart/analysis.dart`.) Speaks LSP/JSON-RPC with `Content-Length` framing: `initialize`, `initialized`, `didOpen`/`didChange` for changed files, collects `publishDiagnostics` until progress ends or a quiet period passes. Human output mirrors flutter's legacy format:

```
[error] The name 'x' isn't defined. (lib/main.dart:12:5)
3 diagnostic(s), 1 error(s) — cold_start 8120ms, analysis 340ms
```

**Exit codes:** `1` if any error-severity diagnostic exists (mirrors flutter_tools `analyze_once.dart` `_isFatal`: warnings/infos are fatal only with `--fatal-warnings`/`--fatal-infos`); `2` on transport/discovery failure; `0` otherwise. `--json` prints the machine-readable result (for AI consumers).

### `flutterd analyze-changed [path]`
Re-analyzes only files changed since the last call (daemon tracks content hashes; `didChange`/`didOpen` as appropriate). With no changes, replays stored diagnostics in ~0ms.

> `analyze --watch` is **out of scope** for the MVP — `analyze-changed` is the incremental primitive.

### `flutterd test [path...]`
Runs the real toolchain: `<flutter-root>\bin\flutter.bat test ...` when bootstrapped. Streams output, returns the real exit code, records duration in `status`. **Not bootstrapped → honest error**, no faked results:

```
Flutter SDK not bootstrapped yet; run flutter once (or `flutterd bootstrap`) — test requires engine artifacts (frontend_server_aot snapshot, flutter_tester, patched SDK) that only the Flutter bootstrap downloads.
```

### `flutterd test-affected <file.dart...>`
Maps changed `.dart` files to likely test files **by convention** (same dir `*_test.dart`, `test/` prefix, `widget_test.dart`) and runs `flutter test` on those. **Heuristic, not a dependency graph.** No mapping found → falls back to the full suite and says so.

### `flutterd stop` / `flutterd logs [tail]` / `flutterd bootstrap` / `flutterd serve`
`stop` terminates the language-server child and removes pidfile/socket. `logs` tails `%LOCALAPPDATA%\flutterd\flutterd.log`. `bootstrap` runs `flutter --version` once (streaming) to trigger SDK download. `serve` runs the daemon in the foreground (normally spawned detached by the CLI).

## MCP mode (`flutterd mcp`)

MCP server over **stdio**, newline-delimited JSON-RPC, **protocol version 2024-11-05**. It forwards every tool call to the same shared daemon (auto-starting it if needed) — one language server total, regardless of how many MCP clients connect. Exits cleanly on stdin EOF without stopping the daemon.

**stdout is the protocol channel.** Nothing but JSON-RPC may be written there; all logs go to stderr (`flutterd logs` for daemon logs).

### Tools

| Tool | Args | Returns |
|---|---|---|
| `flutterd_status` | — | Same JSON as `flutterd status` |
| `flutterd_analyze` | `path?`, `forceCold?`, `fatalWarnings?`, `fatalInfos?` | diagnostics (severity, message, file, line, column), counts, `cold_start_ms` vs `analysis_ms`; `isError=true` on any error-severity diagnostic. No Dart SDK → the honest discovery error, never fabricated diagnostics |
| `flutterd_analyze_changed` | `paths?` (array), `path?` | Re-analyzes only changed URIs (daemon content-hash tracking); stored diagnostics for untouched files are replayed. Honest scope: per-file `didOpen`/`didChange` + `publishDiagnostics`, not a full `flutter analyze` |
| `flutterd_test` | `paths?` (array), `timeoutSec?` | Real `flutter test`: exit code, duration, output tail capped to last 200 lines. Not bootstrapped → `isError` with the honest message |
| `flutterd_test_affected` | `changedFiles` (array), `path?` | Convention-mapped test files + run result; falls back to full suite when unmapped |

Each tool result is MCP `content` with a `text` part containing JSON **plus** `structuredContent` mirroring it (text kept for compatibility). Results are compact for LLM context: diagnostics/failures first, summaries, no raw full logs by default. Unknown methods → proper JSON-RPC errors (`-32601`); malformed input → `-32700`, logged to stderr, loop continues.

### Register with an MCP client

Direct binary (after `cargo build --release`):

```json
{
  "mcpServers": {
    "flutterd": {
      "command": "C:/path/to/flutterd.exe",
      "args": ["mcp"],
      "cwd": "/path/to/your/flutter-project"
    }
  }
}
```

See [`examples/mcp-direct.json`](examples/mcp-direct.json).

### Run via rpx

`rpx` is the author's Rust MCP-server runner (like npx/bunx for Rust MCP servers; <https://github.com/es11225599/rpx>). Verified rpx syntax (from `rpx --help` / its README):

```
rpx [OPTIONS] <SPEC> [-- <ARGS>...]
  <SPEC>           Crate name (crates.io, optional @version/@latest) or git URL / owner/repo shorthand (optional @rev)
  --bin <NAME>     Only build/run this binary target
  --package <NAME> Only consider bin targets of this package (workspaces)
```

rpx contract that matches flutterd: *"stdout belongs to the server only (JSON-RPC). All rpx diagnostics go to stderr"*; args after `--` are forwarded to the server; the server's exit code becomes rpx's.

> **Status: flutterd is NOT published to crates.io yet.** The GitHub repo [es11225599/flutterd](https://github.com/es11225599/flutterd) now exists, so the git-source config below is live; the crates.io config becomes live after the one-time publishing step. This integration was nonetheless **proven live end-to-end through rpx** against a local git fixture (see "Verification" below).

Once published, crates.io case:

```json
{
  "mcpServers": {
    "flutterd": {
      "command": "rpx",
      "args": ["flutterd@0.1.0", "--", "mcp"],
      "cwd": "/path/to/your/flutter-project"
    }
  }
}
```

Git case (pin an exact tag/SHA — never `@latest`/branch for servers you don't fully trust):

```json
{
  "mcpServers": {
    "flutterd": {
      "command": "rpx",
      "args": ["https://github.com/es11225599/flutterd@v0.1.0", "--", "mcp"],
      "cwd": "/path/to/your/flutter-project"
    }
  }
}
```

See [`examples/mcp-rpx.json`](examples/mcp-rpx.json).

**One-time publishing step that remains (crates.io only):** `cargo publish` the `flutterd` crate to crates.io (the crate name was checked on 2026-12-29 — `cargo search flutterd` returned nothing, i.e. the name appears available; verify again at publish time). The GitHub repo `es11225599/flutterd` already exists, so `rpx https://github.com/es11225599/flutterd@v0.1.0 -- mcp` works today; after a crates.io publish, `rpx flutterd@0.1.0 -- mcp` resolves exactly like the proven local-fixture run.

Local-path proof (what was actually run): this crate was placed in a temporary local git repo, and

```
rpx file:///C:/.../flutterd@<commit-sha> -- mcp
```

built flutterd via rpx's cache and served a real MCP `initialize` + `tools/list` exchange. rpx supports `file://` git URLs (`file:///...@<sha>`), with spaces percent-encoded (`%20`).

## AI-agent usage pattern

After each edit:

1. `flutterd_analyze_changed` (MCP) or `flutterd analyze-changed` (CLI) — only the touched files re-analyze against the warm server.
2. `flutterd_test_affected` with the changed files — convention-mapped tests only.

Before finishing:

1. `flutterd_analyze` (full) — catch anything the incremental pass missed.
2. `flutterd_test` (full suite) — the real gate.

Watch `cold_start_ms` vs `analysis_ms` in `flutterd_status` / last-analyze: after the first call, warm calls should show `analysis_ms` only.

## Protocol notes

- **CLI↔daemon:** TCP JSON-lines `{id, method, params}` → `{id, ok, result|error}`. Methods: `ping`, `status`, `analyze`, `analyze_changed`, `test`, `test_affected`, `stop`, `logs`, `bootstrap`.
- **LSP subset spoken:** `initialize` (processId, rootUri/rootPath, workspaceFolders, `capabilities.window.workDoneProgress`, `textDocument.publishDiagnostics.relatedInformation`), `initialized`, `textDocument/didOpen`, `textDocument/didChange`, collection of `publishDiagnostics` + `window/workDoneProgress`, `shutdown`/`exit` on stop. Framing: `Content-Length: N\r\n\r\n` + UTF-8 JSON, byte-counted reads with partial-read handling (mirrors flutter_tools).
- **Exit codes:** analyze `1` = fatal diagnostics (see rule above), `2` = discovery/transport failure; test = real `flutter test` exit code propagated; everything is timeout-bounded so the daemon never hangs the CLI.
- `--json` on analyze/test-affected for machine consumers.

## Limitations & honesty

- **test uses the real `flutter test` subprocess.** flutterd never fabricates test results; before bootstrap it says exactly why it cannot run.
- **Affected-test mapping is a heuristic** (naming conventions), not a dependency graph. Unmapped changes fall back to the full suite.
- **First analyze is cold.** The language server takes seconds to warm; flutterd reports `cold_start_ms` separately instead of hiding it. Warm-vs-cold numbers are only meaningful once a Dart SDK exists on the machine (see Verification).
- **Windows-first** (pidfile/state under `%LOCALAPPDATA%`, `tasklist` liveness checks, `flutter.bat`); the code compiles cross-platform where trivial, but only Windows was exercised.
- **No `--watch` mode** in the MVP.

## Verification (this machine, 2026-12-29)

Proven live:

- `cargo test`: **16 passed** (7 MCP protocol + 9 unit: framing encode/decode with partial reads, fatal-severity rule, affected-mapping heuristic, pidfile stale handling, discovery resolution).
- `flutterd ping` → `{ok, pid, version}`; `flutterd status` → daemon alive, `dart: null` + the exact not-found error; `flutterd analyze` → exit 2 with the discovery message; `flutterd test` → exit 2 with the not-bootstrapped message; `flutterd logs`/`stop` clean.
- MCP over stdio driven with real JSON-RPC lines: `initialize` → `tools/list` (all 5 tools with schemas) → `tools/call flutterd_status` (real daemon JSON), `flutterd_analyze` (honest discovery error, `isError`), `flutterd_test` (honest not-bootstrapped error, `isError`), `flutterd_analyze_changed`, `flutterd_test_affected`, `ping`, malformed line → `-32700` without crashing. Logs stayed on stderr; stdout carried protocol only.
- rpx: `rpx --help` verified; `rpx file:///...@<sha> -- mcp` built flutterd from a local git fixture through rpx's cache and answered `initialize` + `tools/list`. Remote `rpx flutterd` was **not** run (unpublished — would fail) and nothing was published.

Not proven (stated plainly): a live successful `analyze`/`test` against a real Dart SDK — `where dart` is empty on this machine and the Flutter checkout's `bin/cache` does not exist yet (SDK never bootstrapped), so no warm-vs-cold timing was measured and none is claimed. Run `flutterd bootstrap` (or flutter once) and the same commands exercise the real paths; the error paths above are exactly what was verified.

## Local macOS patches (this machine, 2026-12-29)

Upstream `main` @ `a16294a` was Windows-first and untested on macOS.
This checkout carries local fixes, benchmarked against real
`flutter analyze` / `flutter test` on flutter-afin@master
(Flutter 3.47.8, arm64):

1. **Completion loop (`src/lsp_client.rs` `analyze_files`)** — a clean
   project never publishes diagnostics, so the old loop waited out the
   full 120s timeout. Now: `ProgressBegin` tracked, `ProgressEnd` with
   no begin/diag completes immediately, no-change returns empty without
   waiting, stale events drained before every wait.
2. **`$​/progress` + `window/workDoneProgress` begin events** mapped to
   internal ProgressBegin/End (flutter_tools only uses `$/progress`).
3. **`flutter_bat` non-Windows** (`src/discovery.rs`) — returns
   `bin/flutter`, not `bin/flutter.bat` (spawning .bat on macOS gave
   Permission denied). `test` also takes an explicit project cwd
   (`src/test_runner.rs`, `src/daemon.rs` `do_test`) — was "No pubspec".
4. **PATH separator** uses `MAIN_SEPARATOR` (was `;`). State dir on
   non-Windows: `$XDG_STATE_HOME/flutterd` or `~/.local/state/flutterd`,
   never the temp dir.
5. **`uri_to_path` non-Windows** — no backslash replacement.
6. **Wire protocol** — `files_analyzed` path list removed (327KB frame
   truncated the client's `read_line` parse: "EOF while parsing a string
   at line 1 column 327212"); client now reads until the buffer parses;
   daemon escapes raw newlines inside JSON strings.
7. **False-clean guards (`src/daemon.rs` `do_analyze`)** — analyze and
   analyze-changed both filter to changed files; when the server
   publishes nothing and the daemon holds stored diagnostics for the
   scope, the stored set is replayed (scope-aware) instead of reporting
   "No issues". Stale-clear only when the call settled before timeout.

Benchmarks (flutter-afin, master with 148 known issues):

| Command | Real flutter | flutterd (patched) |
|---|---|---|
| `analyze .` cold | 15–25s, 148 issues | 37–49s, 148 issues (0.2s LS spawn) |
| `analyze .` warm | 15–25s | 0.6–1.4s, 148 replayed, exit 1 |
| `analyze lib/main.dart` warm | ~9–12s clean | 0.05s clean |
| `analyze-changed` 1 broken edit | n/a | 2.0–2.2s, error caught, exit 1 |
| `test <one file>` | 14–24s exit 1 (stale *.g.dart on master) | 16–28s exit 1 (same real test) |

Verdict: warm analyze is ~20–40x faster than cold `flutter analyze`;
cold full analyze is SLOWER than the real toolchain (no incremental
index reuse on first didOpen burst). Use flutterd for the edit loop
(`analyze-changed` + warm `analyze`); keep real `flutter analyze`/`test`
as the pre-merge gate until cold full-analyze is competitive.
