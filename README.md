<p align="center">
  <img src="docs/assets/banner.png" alt="cljember: Zero-config warm nREPL and changed-namespace test verification for Clojure AI coding agents" width="880">
</p>

<p align="center"><strong>Zero-config warm nREPL, zero-JVM Tree-sitter code search, and Lean 4 verified test reloading for Clojure AI coding agents</strong></p>

<p align="center">
  <a href="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://github.com/conao3/rust-cljember/releases"><img src="https://img.shields.io/github/v/release/conao3/rust-cljember" alt="GitHub Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-cljember" alt="License: Apache-2.0"></a>
  <a href="https://github.com/conao3/rust-cljember/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-cljember?style=flat" alt="GitHub stars"></a>
</p>

# cljember

CLI coding agents (Claude Code, Codex, and Gemini CLI) hit two bottlenecks on Clojure `deps.edn` repositories:

1. **Cold JVM startup on every test run**: On [`metosin/malli`](https://github.com/metosin/malli), a cold `kaocha.runner` full suite takes **29.7 s**, and even a single focused namespace takes **8.1 s** cold.
2. **Multi-thousand-line file exploration and delimiter errors**: Monolith files such as `malli.core` (3,154 lines) and `honey.sql` (2,997 lines) burn turns and output tokens under `cat`, `grep`, and `sed`, and multi-hunk edits frequently leave mismatched parentheses.

Existing REPL bridges either launch a separate MCP server JVM (adding extra round-trips and tool-schema tokens) or require manual nREPL startup and port wiring (which agents skip, falling back to cold `clojure` runs). **cljember** (Clojure + ember) solves both in one zero-config native binary with **0 MCP schema tokens**: run one command from anywhere inside a `deps.edn` repository to keep a project nREPL warm, reload changed namespaces in verified topological order, run affected tests, and lint with `clj-kondo`:

```sh
cljember test run-changed --output table | column -t -s $'\t'
```

**Before (cold JVM per edit on `metosin/malli`):**

```text
$ clojure -M:test -m kaocha.runner --focus malli.experimental.describe-test
[(.........................)]
1 tests, 25 assertions, 0 failures.
# 8,110 ms elapsed (1 cold JVM boot on every edit; 29,650 ms for the full suite)
```

**After (warm `cljember` after editing `src/malli/experimental/describe.cljc`):**

```text
STATUS: OK
Session: managed nREPL :42825 (aliases: :test, warm, 0 cold starts) | Changed: 1 ns | Reloaded: 2 ns | Tests: 1 ns (1 test, 25 pass, 0 fail, 0 error) | 571 ms
Check      Status  DurationMs  Summary
reload     ok      184         malli.experimental.describe, malli.experimental.describe-test
test       ok      59          1 test, 25 pass, 0 fail, 0 error
clj-kondo  ok      103         0 errors, 0 warnings
```

| Workflow (`metosin/malli`, JDK 21, Clojure 1.12.7) | Elapsed | Cold JVM Boots | What Runs |
|---|---:|---:|---|
| `kaocha.runner` full suite | 29,650 ms | 1 per run | Cold JVM + full test suite |
| `kaocha.runner --focus` | 8,110 ms | 1 per run | Cold JVM + 1 target namespace |
| `cljember repl warm-up --context` | 6 to 87 ms | 1 async | Cached project map, background nREPL boot, and hub preload |
| `cljember code slice --query ...` | ~110 ms | 0 | Zero-JVM call graph, line-numbered windows, and `:kw` flow |
| `cljember test run-changed` (warm JIT) | **575 ms** | **0** | Topological reload (184 ms), affected tests (59 ms), and `clj-kondo` (103 ms) |

At **575 ms**, warm verification is **51.6x faster** than a cold full suite and **14.1x faster** than a single-namespace cold run.

<p align="center">
  <a href="#install">Install</a> |
  <a href="#architecture">Architecture</a> |
  <a href="#claude-code-setup">Claude Code Setup</a> |
  <a href="#benchmarks">Benchmarks</a> |
  <a href="#how-it-works">How It Works</a> |
  <a href="#commands">Commands</a> |
  <a href="#verified-planner">Verified Planner</a> |
  <a href="#limits-and-roadmap">Limits &amp; Roadmap</a>
</p>

<p align="center">
  Read the write-up: <a href="https://s.conao3.com/blog/2026/f5300d">English</a> | <a href="https://s.conao3.com/blog/2026/002908">Japanese</a>
</p>

## Install

`cljember` ships as one native binary. Runtime requires only your project's existing `clojure` CLI and JVM (plus optional `clj-kondo` on `PATH`). No Rust or Lean 4 toolchain is needed at runtime.

**GitHub Releases (Linux and macOS):**

Download the archive for `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`, or `aarch64-apple-darwin` from [GitHub Releases](https://github.com/conao3/rust-cljember/releases):

```sh
curl -fsSL \
  https://github.com/conao3/rust-cljember/releases/latest/download/cljember-x86_64-unknown-linux-gnu.tar.gz \
  | tar -xz -C ~/.local/bin
```

**Nix:**

```sh
nix run github:conao3/rust-cljember -- test run-changed --output table
nix profile add github:conao3/rust-cljember
```

**Cargo (builds from checked-in generated Rust sources):**

```sh
LEANFRAN_OFFLINE=1 cargo install --git https://github.com/conao3/rust-cljember --locked
```

## Architecture

<p align="center">
  <img src="docs/assets/architecture.svg" alt="cljember Architecture: Zero-JVM Code Search and Warm nREPL Verification" width="960">
</p>

AI agents work through a **3-command surface** (`cljember <domain> <action>`):

1. **Explore (no JVM)**: `cljember code slice --query "<terms>" [--symbols 'ns/fn'] [--ns <ns>] --output text`
   Cross-file Tree-sitter search returning a 1-hop call graph, `:kw` read/write/dispatch flow, `L<line>:`-numbered excerpts windowed around matches, and related `deftest` bodies within a 10 KB default cap.
2. **Eval (warm nREPL)**: `cljember repl eval-code --code '<expr>' --output table`
   Reloads changed namespaces in topological order, evaluates Clojure expressions or `file://` scripts on the warm JVM, and caps output size.
3. **Verify (warm nREPL)**: `cljember test run-changed --output table` / `cljember test run-namespaces --namespaces <ns> [--vars <ns/test>] --output table`
   Reloads changed namespaces, runs affected or explicit tests in parallel, inlines failing `deftest` source, and reports `clj-kondo` diagnostics.

Edits use your agent's native `Edit` or `Write` tools; delimiter balance is checked automatically via the post-edit hook.

## Claude Code Setup

Generate the agent instruction snippet and all 3 hook entries in one command:

```sh
cljember agent init-config --target claude --output text
```

Merge the emitted hooks into `.claude/settings.json` (or `~/.claude/settings.json`):

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          { "type": "command", "command": "cljember repl warm-up --context" }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "cljember agent hook-pre-bash" }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "Write|Edit|Bash",
        "hooks": [
          { "type": "command", "command": "cljember agent hook-post-edit" }
        ]
      }
    ]
  }
}
```

What each hook does:

- **`SessionStart` (`repl warm-up --context`)**: Emits the 3-command guide and cached project map (`6 to 8 ms` warm) while spawning the background nREPL and preloading high-fan-in hub namespaces (`malli.core`, etc.).
- **`PreToolUse` (`agent hook-pre-bash`)**: Blocks cold `clojure`, `clj`, and `java ... clojure.main` test runners (`-M:test`, `-X:test`, `-T:test`, `kaocha.runner`, `cognitect.test-runner`, and `clj-test-runner`) and script evaluations (`-i`/`--init`, `clojure.main` `.clj`/`.cljc` files, and `clojure.main -e`), including inside `timeout`, `env`, `eval`, or `bash -c` wrappers, redirecting the agent to warm `cljember` commands. Prefix a command with `CLJEMBER_ALLOW_COLD_TEST=1` when a cold JVM is strictly required.
- **`PostToolUse` (`agent hook-post-edit`)**: Emits 0 tokens when valid; on delimiter or syntax errors in modified Clojure files, prints `file:line:col` and a 5-line snippet before any JVM compile.

For Codex or Gemini CLI, pass `--target codex` or `--target gemini` to `cljember agent init-config`.

## Benchmarks

All measurements run via the reproducible [`clj-agent-bench`](bench/README.md) runner with Claude Code Sonnet on real-world Clojure repositories checked out via `git archive` (future history stripped), `--setting-sources ""`, `--strict-mcp-config`, symmetric `--focus` permission across all arms, and `cljember v0.6.2` with `--warmup-hook`. Full per-task logs and 19-task data are in [`bench/RESULTS.md`](bench/RESULTS.md).

In the tables below, **fg JVM** counts synchronous cold JVM launches that block the agent, and **bg JVM** counts the single background nREPL launched once and reused. Speedup ratios are higher-is-better.

### 4-Turn Human-Review Iteration (`malli.experimental.validate`)

Four consecutive turns per session via `claude -p --resume` (initial implementation plus 3 rounds of spec revisions, 3 sessions per arm, 24 turns total):

<p align="center">
  <img src="docs/assets/bench-iter.svg" alt="4-Turn Human-Review Session Time per Stage" width="960">
</p>

| Stage | `bare` Wall | `bare` Exec | `cljember` Wall | `cljember` Exec | Exec Speedup |
|---|---:|---:|---:|---:|---:|
| Turn 1: Initial | 58.7 s | 13.3 s | 50.8 s | 3.0 s | 4.4x |
| Turn 2: Review 1 | 31.9 s | 8.7 s | 23.1 s | 0.6 s | 14.5x |
| Turn 3: Review 2 | 97.4 s | 15.4 s | 52.7 s | 1.2 s | 12.8x |
| Turn 4: Review 3 | 126.1 s | 45.3 s | 70.1 s | 7.7 s | 5.9x |
| **4-Turn Total** | **314.0 s** | **82.8 s** | **196.6 s** | **12.5 s** | **6.6x** |

- **6.6x faster execution** (`82.8 s` to `12.5 s`, higher is better) and **117.4 s saved per session** (`1.6x` faster wall time).
- **3/3 sessions passed** the final hidden evaluation suite vs **0/3** for `bare`, with **0 foreground JVMs** (`0` vs `29` across 3 sessions) and lower API cost (`$1.7` vs `$1.8`).

### 4-Arm Comparison and Effort Pareto (4 Hard Tasks)

Four multi-step tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, and `edamame-151`), 3 trials each (12 trials per row):

<p align="center">
  <img src="docs/assets/bench-hard4.svg" alt="Hard 4-Task Median Time and Effort Pareto Comparison" width="960">
</p>

| Arm (effort) | Resolved | Median Wall | Exec | fg / bg JVM | 12-Trial Cost |
|---|---:|---:|---:|---:|---:|
| `bare` (high) | 12/12 | 87.1 s | 16.7 s | 32 / 0 | $3.3 |
| `clojure-mcp` (high) | 12/12 | 97.9 s | 14.9 s | 15 / 12 | $3.5 |
| `clojure-mcp-light` (high) | 12/12 | 89.5 s | 23.7 s | 28 / 3 | $3.1 |
| **`cljember` v0.6.2 (high)** | **12/12** | **76.9 s** | **17.3 s** | **0 / 12** | **$2.8** |
| `bare` (low) | 12/12 | 59.3 s | 16.4 s | 32 / 0 | $2.5 |
| **`cljember` v0.6.2 (low)** | **12/12** | **49.5 s** | **9.9 s** | **0 / 12** | **$2.2** |

- At default `effort: high`, `cljember` is the fastest and lowest-cost of all 4 arms (`76.9 s` median wall, `$2.8`, `-17.3%` cost).
- Paired with `--effort low`, `cljember` keeps **12/12 (100%)** resolution while cutting median wall time **1.8x** (`49.5 s`) and API cost **-35.5%** (`$2.2`) vs `bare` (high), with **0** truncated tool outputs.

### Large Multi-File Tasks (`babashka/sci`, `clj-kondo`)

Three multi-file commits spanning 2 to 6 edited files across `babashka/sci` (43 ns) and `clj-kondo` (92 ns), 3 trials each (`kondo-3070` ran without a wall-clock cap so `bare` completed all 3 trials):

<p align="center">
  <img src="docs/assets/bench-deep3.svg" alt="Large Multi-File Tasks: Trial Breakdown" width="960">
</p>

| Task | Arm (effort) | Median Wall | Exec | fg JVM (3-trial) | Cost |
|---|---|---:|---:|---:|---:|
| `sci-1146` (5 files) | `bare` (high) | 184.8 s | 44.1 s | 19 | $0.6 |
| `sci-1146` (5 files) | `cljember` v0.6.2 (high) | **99.5 s** | **7.6 s** | **0** | **$0.4** |
| `sci-1146` (5 files) | `cljember` v0.6.2 (low) | **87.4 s** | 17.9 s | **0** | **$0.4** |
| `kondo-3080` (92 ns) | `bare` (high) | 182.1 s | 63.8 s | 12 | $0.5 |
| `kondo-3080` (92 ns) | `cljember` v0.6.2 (high) | **122.0 s** | **14.7 s** | **0** | **$0.4** |
| `kondo-3080` (92 ns) | `cljember` v0.6.2 (low) | **98.2 s** | 24.0 s | **0** | **$0.3** |
| `kondo-3070` (6 files) | `bare` (high) | 496.7 s | 252.1 s | 43 | $1.2 |
| `kondo-3070` (6 files) | `cljember` v0.6.2 (high) | **345.3 s** | **91.5 s** | **0** | **$1.0** |

- Execution time improves **5.8x** on `sci-1146`, **4.3x** on `kondo-3080`, and **2.8x** on `kondo-3070` (higher is better).
- On `sci-1146` and `kondo-3080`, `cljember` resolves **6/6** even at `effort: low` at roughly **2x** the wall-clock speed of `bare` (high).

## How It Works

### Project configuration (`.cljember.edn`)

`cljember` works out of the box with zero configuration by inspecting `deps.edn` and selecting JVM test aliases automatically. When a repository needs explicit defaults, add an optional `.cljember.edn` file at the project root:

```clojure
{:aliases [:test :dev]
 :env {"APP_ENV" "test"}
 :exclude-test-ns [my.app.slow-integration-test]}
```

Supported keys:

- **`:aliases`**: Vector of keywords or strings activating `deps.edn` aliases when `--aliases` is not passed on the command line. Changing `.cljember.edn` automatically invalidates and restarts the managed background daemon.
- **`:env`**: Map of string environment variables exported to the spawned managed nREPL JVM.
- **`:exclude-test-ns`**: Vector of namespace symbols or strings excluded from test discovery, `test run-changed`, and `test run-namespaces --all` (merged with CLI `--exclude-namespaces`).

### Attaching to an existing `.nrepl-port`

When a reachable `.nrepl-port` file exists in the project root (for example from CIDER, Calva, or Conjure) or `--port <port>` is passed explicitly, `cljember` attaches directly to that nREPL instead of spawning a new JVM.

Constraints when piggybacking on an external or `.nrepl-port` session:

- **Isolated state**: `cljember` never modifies, stops, or recycles the external JVM, and never overwrites any managed daemon state or `.touch` files under `$XDG_RUNTIME_DIR/cljember/`.
- **Managed-only features**: Automatic JVM recycling on stale protocol errors or branch switches, `.cljember.edn` `:aliases` and `:env` spawn injection, and persisted cross-invocation AST-diff `ns-unmap` / `remove-method` snapshots apply only to `cljember`-managed daemons. Changed namespaces still reload in topological order on external sessions while JVM lifecycle stays under your editor's control.

### Working across local modules

Run from the workspace root to include tests that consume another module. For example, this root manifest puts the implementation in a local dependency and the tests in the workspace:

```clojure
{:paths []
 :deps {example/core {:local/root "modules/core"}}
 :aliases {:test {:extra-paths ["test"]}}}
```

With `{:paths ["src"]}` in `modules/core/deps.edn`, an edit to `modules/core/src/example/core.clj` selects `test/example/core_test.clj` and tests in other namespaces that require it:

```sh
cljember code slice --ns example.core --output text
cljember test run-changed --paths modules/core/src/example/core.clj --scope affected --output text
```

The scanner follows nested `:local/root` directories with readable `deps.edn` files and applies the selected root aliases, including replacement paths and dependency overrides. It visits each canonical module once. Selected manifests outside the workspace participate in JVM invalidation, while their sources stay outside the scan. The JVM resolves remote dependencies, exclusions, and version conflicts. Use `--project-dir` to choose the workspace explicitly from inside a module.

### Session and analysis details

- **Zero-config nREPL injection**: Injects a trailing `:__cljember_nrepl` alias via `-Sdeps` after JVM test aliases. Because `tools.deps` prioritizes the trailing `:main-opts`, existing test runners (`:test-runner`, `:runner`, and `:kaocha`) do not hijack nREPL startup. Managed lock, cache, and state files live under `$XDG_RUNTIME_DIR/cljember/` (`0600`/`0700` permissions) without writing `.nrepl-port` into the working tree, and `cljember` walks up parent directories to locate `deps.edn`.
- **Git-aware workspace sync and recovery**: Tracks SHA-256 hashes of `.clj` and `.cljc` files alongside `git HEAD`, `deps.edn`, `tests.edn`, and `.cljember.edn`. `git restore` reloads reverted code incrementally; clean `git commit` preserves the warm JVM; branch switches deleting namespaces, changing `defprotocol`, or modifying 10+ files recycle the managed daemon. Hitting a stale protocol error at runtime triggers one automatic managed-JVM recycle and retry.
- **Disposable SHA-256 parse cache**: Test and evaluation commands reuse cached namespace metadata and definition fingerprints when SHA-256 content matches, rebuild dependency edges on each run, and leave the last successful JVM snapshot intact if a reload fails.
- **Parallel smart test execution**: Defaults to `--scope smart` (direct tests first, falling back to affected reverse dependents for internal namespaces without direct tests). Multi-namespace and `--all` runs execute across 2 to 8 threads, deferring unchanged test reloads; any namespace failing under parallel contention (`with-redefs` or shared mutable state) reruns serially, and persistent failures inline the failing `deftest` body. Full tiered JIT (C1 + C2) is enabled by default (`CLJEMBER_FAST_BOOT=1` opts into C1-only JIT).
- **Zero-JVM Tree-sitter code intelligence**: Parses `.clj` and `.cljc` files across threads in Rust. `code slice` enforces a 10 KB default budget so chained tool calls stay compact, windows monolith functions around query hits, traces `:kw` dataflow across `{:keys [...]}`, `assoc`, `get`, and `defmethod`, follows JVM reader-conditional branches, and resolves renamed `:refer` imports across the call graph and related tests.

## Commands

All commands follow AWS-CLI grammar (`cljember [global-opts] <command> <subcommand> [--param value ...]`), support `--output json|text|table` (default `json`), `--no-color` / `--color` (ANSI codes are stripped automatically when stdout is not a terminal or `NO_COLOR` is set), comma- or space-separated `--aliases`, `file://` arguments (including `file:///dev/stdin`), `--debug`, `--version`, and `--help` at any level.

Exit codes: `0` success, `252` CLI syntax or argument validation error, `254` target Clojure failure (test, compile/eval, lint, cycle, or empty slice), `255` host or transport error.

| Command | Subcommand | Description |
|---|---|---|
| `code` | `slice` | Cross-file Tree-sitter slice: `--query`, `--symbols 'ns/fn'`, or `--ns` with 1-hop call graph, `:kw` dataflow, `L<line>:` windowed source, and related `deftest`s (10 KB default cap) |
| `repl` | `warm-up` | Non-blocking background nREPL boot and hub preload (`--context` outputs cached project map for `SessionStart`, `--wait` blocks until ready) |
| `repl` | `eval-code` | Auto-reload changed namespaces in topological order and evaluate Clojure `--code` (or `file://...`) on the warm nREPL (`--ns`, `--full-trace`) |
| `repl` | `list-sessions` | List active managed background nREPL sessions and prune dead session state |
| `repl` | `stop-session` | Stop the managed background nREPL session for a project and clean runtime files |
| `test` | `run-changed` | Reload changed namespaces (from Git status or explicit `--paths` files/directories) and reverse dependents, run scoped tests (`--scope smart\|direct\|affected`, `--exclude-namespaces`, `--full-trace`), and lint with `clj-kondo` (`--no-lint`) |
| `test` | `run-namespaces` | Reload changed source dependencies in dependency order and run explicit `--namespaces`, `--vars <ns/test>`, or `--all` in parallel (`--exclude-namespaces`, `--force-reload`, `--full-trace`) |
| `agent` | `init-config` | Emit 0-MCP-token agent instructions and hooks (`--target claude\|codex\|gemini`) |
| `agent` | `hook-pre-bash` | Claude Code `PreToolUse(Bash)` hook redirecting cold `clojure`, `clj`, and `java clojure.main` test and script runs to warm `cljember` commands |
| `agent` | `hook-post-edit` | Claude Code `PostToolUse(Write\|Edit\|Bash)` Tree-sitter syntax and delimiter checker |

## Verified Planner

The dependency-closure and topological reload planner in [`src/planner.rs`](src/planner.rs) is specified and proved in Lean 4, generated into Rust with [leanfran](https://github.com/conao3/lean-leanfran), and mutation-tested with [leanassay](https://github.com/conao3/lean-leanassay/tree/da091b2d76c449ecb2894de1e7f9650c5a2edb0f).

- **21/21 mutants killed** (`0` holes, `0` untested, `0` timeouts) across `reverseClosure`, `affectedTests`, and `topoSort`.
- **Unit, mock-nREPL, and live-JVM integration tests** covering Tree-sitter parsing, `.cljc` reader-conditional filtering (`:clj` / `:default`), `ns-unmap` of deleted vars and changed `defmulti`, Bencode transport limits and mid-frame timeouts, git transitions, and parallel `clojure.test` execution with serial contention retry.

## Limits and Roadmap

- Targets Clojure `deps.edn` projects (including `:local/root` multi-module workspaces); Leiningen `project.clj`, Babashka `bb.edn`, and Kaocha `tests.edn` exclusion filters are planned.
- Test namespaces that mutate the process working directory (such as parts of `babashka/fs`) can be excluded via `.cljember.edn` `:exclude-test-ns` or `--exclude-namespaces`.
- Editing a root namespace containing `defprotocol` or global instrumentation (such as `malli.core`) and running 30+ dependent test namespaces in one JVM can trigger stale extension interference; managed sessions recycle automatically on protocol errors, or pass `--fresh-session` explicitly.

An archived historical grant proposal draft from the early prototype phase is kept in [`docs/clojurists-together-proposal.md`](docs/clojurists-together-proposal.md).

## Development

```sh
nix develop --command make check
nix develop -c env -u NIX_BUILD_TOP CARGO_BUILD_JOBS=4 cargo test --locked -- --test-threads=2
nix develop --command make audit
nix build
git config core.hooksPath .githooks
```

`make check` formats, runs `clippy -D warnings`, builds the Lean proofs with `--wfail`, runs leankeel on the extracted modules in `lean/LeanRustGen/Embed` using [leankeel.toml](leankeel.toml), and executes Cargo tests.

Licensed under [Apache-2.0](LICENSE).
