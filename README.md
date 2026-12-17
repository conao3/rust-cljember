<p align="center">
  <img src="docs/assets/banner.png" alt="cljember: Zero-config warm nREPL and changed-namespace test verification for Clojure AI coding agents" width="880">
</p>

<p align="center"><strong>Zero-config warm nREPL, zero-JVM Tree-sitter code search, and Lean 4 verified test reloading for Clojure AI coding agents</strong></p>

<p align="center">
  <a href="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://github.com/conao3/rust-cljember/releases"><img src="https://img.shields.io/github/v/release/conao3/rust-cljember" alt="GitHub Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-cljember" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="audit/lean-toolchain"><img src="https://img.shields.io/badge/Lean-v4.35.0-blue" alt="Lean v4.35.0"></a>
  <a href="https://github.com/conao3/rust-cljember/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-cljember?style=flat" alt="GitHub stars"></a>
</p>

<p align="center">
  <a href="#quick-start">Quick Start</a> |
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

# cljember

**cljember** (Clojure + ember) is a single-binary Rust CLI that keeps a project nREPL glowing warm between edits and handles cross-file Clojure code exploration without touching the JVM.

CLI coding agents (Claude Code, Codex, Gemini CLI) hit two wait sources on Clojure `deps.edn` repositories:

1. **Cold JVM startup on each test run**: On [`metosin/malli`](https://github.com/metosin/malli), a cold `kaocha.runner` full suite takes **29.7 s**, and a single focused namespace still takes **8.1 s**.
2. **Multi-thousand-line file exploration and delimiter errors**: Core files like `malli.core` (3,154 lines) and `honey.sql` (2,997 lines) burn turns and output tokens under `cat`/`grep`/`sed`, and 100-200 line edits frequently introduce mismatched parentheses.

Existing REPL bridges either boot a separate MCP server JVM (adding round-trip turns and tool-schema tokens) or expect manual nREPL startup and port wiring (which agents skip and fall back to cold `clojure` runs). `cljember` bundles code search, background nREPL lifecycle, incremental topological reloading, parallel testing, and `clj-kondo` diagnostics into one zero-config CLI with **0 MCP schema tokens**.

## Quick Start

### Install

`cljember` ships as one native binary. Runtime requires only your project's existing `clojure` CLI and JVM (plus optional `clj-kondo` on `PATH`). No Rust or Lean 4 toolchain is required.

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

### Run

From any directory inside a Clojure `deps.edn` repository:

```sh
cljember test run-changed --output table | column -t -s $'\t'
```

Warm output after editing `src/malli/experimental/describe.cljc` in `metosin/malli`:

```text
STATUS: OK
Session: managed nREPL :42825 (aliases: :test, warm, 0 cold starts) | Changed: 1 ns | Reloaded: 2 ns | Tests: 1 ns (1 tests, 25 pass, 0 fail, 0 error) | 571 ms
Check      Status  DurationMs  Summary
reload     ok      184         malli.experimental.describe, malli.experimental.describe-test
test       ok      59          1 tests, 25 pass, 0 fail, 0 error
clj-kondo  ok      103         0 errors, 0 warnings
```

Single-edit latency on `metosin/malli` (JDK 21, Clojure 1.12.7):

| Workflow | Elapsed | Cold JVM Boot | Scope |
|---|---:|---:|---|
| `kaocha.runner` full suite | 29,650 ms | 1 per run | Full test suite |
| `kaocha.runner --focus` | 8,110 ms | 1 per run | 1 target namespace |
| `cljember repl warm-up --context` | 68 to 87 ms / 6 to 8 ms | 1 async | Cached project map, background nREPL boot, hub preload |
| `cljember code slice --query ...` | ~110 ms (`clj-kondo` 92 ns) | 0 | Zero-JVM call graph, line-numbered windows, `:kw` flow |
| `cljember test run-changed` (1st run, auto-boot) | 14,596 ms | 1 once | Auto nREPL boot, reload, affected tests, `clj-kondo` |
| `cljember test run-changed` (2nd edit, warm) | 1,241 ms | 0 | Reload (499 ms), test (101 ms), `clj-kondo` (276 ms) |
| `cljember test run-changed` (3rd edit, JIT warm) | **575 ms** | **0** | Reload (184 ms), test (59 ms), `clj-kondo` (103 ms) |

Once JIT warms up, 575 ms is **51.6x faster** than a full cold suite and **14.1x faster** than a single-namespace cold run. With the `SessionStart` hook enabled, the initial background boot runs while the agent is still reading code.

## Architecture

<p align="center">
  <img src="docs/assets/architecture.svg" alt="cljember Architecture: Zero-JVM Code Search and Warm nREPL Verification" width="960">
</p>

AI agents work through a **3-command surface** (`cljember <domain> <action>`):

1. **Explore (no JVM)**: `cljember code slice --query "<terms>" [--symbols 'ns/fn'] [--ns <ns>] --output text`
   Cross-file Tree-sitter search returning a 1-hop call graph, `:kw` read/write/dispatch flow, `L<line>:`-numbered excerpts windowed around matches, and related `deftest` bodies within a 10 KB default cap.
2. **Eval (warm nREPL)**: `cljember repl eval-code --code '<expr>' --output table`
   Reloads changed namespaces in topological order, evaluates any Clojure expression on the warm JVM, and caps output size.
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
- **`PreToolUse` (`agent hook-pre-bash`)**: Blocks cold `clojure`, `lein`, and `bb` test invocations (including inside `timeout`, `env`, `eval`, or `bash -c` wrappers) and redirects the agent to warm `cljember` commands.
- **`PostToolUse` (`agent hook-post-edit`)**: Emits 0 tokens when valid; on delimiter or syntax errors in modified Clojure files, prints `file:line:col` and a 5-line snippet before any JVM compile.

For Codex or Gemini CLI, pass `--target codex` or `--target gemini` to `cljember agent init-config`.

## Benchmarks

All measurements run via the reproducible [`clj-agent-bench`](bench/README.md) runner with Claude Code Sonnet on real-world Clojure repositories checked out via `git archive` (future history stripped), `--setting-sources ""`, `--strict-mcp-config`, symmetric `--focus` permission across all arms, and `cljember v0.6.2` with `--warmup-hook`. Full per-task logs and 19-task data are in [`bench/RESULTS.md`](bench/RESULTS.md).

In the tables below, **fg JVM** counts synchronous cold JVM launches that block the agent, and **bg JVM** counts the single background nREPL launched once and reused.

### 4-Turn Human-Review Iteration (`malli.experimental.validate`)

Four consecutive turns per session via `claude -p --resume` (initial implementation plus 3 rounds of spec revisions, 3 sessions per arm, 24 turns total):

<p align="center">
  <img src="docs/assets/bench-iter.svg" alt="4-Turn Human-Review Session Mean Time per Stage" width="960">
</p>

| Stage (mean of 3 sessions) | `bare` Wall | `bare` Exec | `bare` fg JVM (3-session total) | `cljember` Wall | `cljember` Exec | `cljember` fg/bg JVM (3-session total) | Exec Speedup |
|---|---:|---:|---:|---:|---:|---:|---:|
| Turn 1: Initial | 58.7 s | 13.3 s | 4 | 50.8 s | 3.0 s | 0 / 3 | 4.4x |
| Turn 2: Review 1 | 31.9 s | 8.7 s | 3 | 23.1 s | 0.6 s | 0 / 0 | 14.5x |
| Turn 3: Review 2 | 97.4 s | 15.4 s | 6 | 52.7 s | 1.2 s | 0 / 0 | 12.8x |
| Turn 4: Review 3 | 126.1 s | 45.3 s | 16 | 70.1 s | 7.7 s | 0 / 0 | 5.9x |
| **4-Turn Mean (Median)** | **314.0 s (308.1 s)** | **82.8 s (88.7 s)** | **29** | **196.6 s (197.9 s)** | **12.5 s (12.2 s)** | **0 / 3** | **6.6x** |

- **6.6x faster execution** (`82.8 s` to `12.5 s`) and **117.4 s saved per session** (`1.6x` wall; Turns 2-4 review loop: `1.8x` wall, `7.3x` execution).
- **3/3 sessions passed** the final hidden evaluation suite vs **0/3** for `bare`, with **0 foreground JVMs** (`-89.7%` total JVM launches) and lower cost (`$1.7` vs `$1.8`).

### 4-Arm Comparison and Effort Pareto (4 Hard Tasks)

Four multi-step tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, `edamame-151`), 3 trials each (12 trials per row):

<p align="center">
  <img src="docs/assets/bench-hard4.svg" alt="Hard 4-Task Median Time and Effort Pareto Comparison" width="960">
</p>

| Arm (effort) | Resolved | Median | Mean Wall | Mean Exec | Mean Output Tokens | fg/bg JVM | 12-Trial Cost |
|---|---:|---:|---:|---:|---:|---:|---:|
| `bare` (high) | 12/12 | 87.1 s | 83.6 s | 16.7 s | 9,298 | 32 / 0 | $3.3 |
| `clojure-mcp` (high) | 12/12 | 97.9 s | 99.0 s | 14.9 s | 9,723 | 15 / 12 | $3.5 |
| `clojure-mcp-light` (high) | 12/12 | 89.5 s | 85.8 s | 23.7 s | 8,749 | 28 / 3 | $3.1 |
| **`cljember` v0.6.2 (high)** | **12/12** | **76.9 s** | **77.6 s** | **17.3 s** | **7,903** | **0 / 12** | **$2.8** |
| `bare` (low) | 12/12 | 59.3 s | 66.6 s | 16.4 s | 6,807 | 32 / 0 | $2.5 |
| **`cljember` v0.6.2 (low)** | **12/12** | **49.5 s** | **66.7 s** | **9.9 s** | **5,588** | **0 / 12** | **$2.2** |

- At default `effort: high`, `cljember` is the fastest and cheapest of all 4 arms (`76.9 s` median, `$2.8`, `-17.3%` cost).
- Paired with `--effort low`, `cljember` keeps **12/12 (100%)** resolution while cutting median time **1.8x** (`49.5 s`) and API cost **-35.5%** (`$2.2`) vs `bare` (high), with **0** truncated tool outputs.

### Large Multi-File Tasks (`babashka/sci`, `clj-kondo`)

Three real commits spanning 2 to 6 edited files across `babashka/sci` (43 ns) and `clj-kondo` (92 ns), 3 trials each. Because `bare` timed out at 480 s in 2/3 trials on `kondo-3070`, the table reports uncensored no-timeout completion runs for `bare`:

<p align="center">
  <img src="docs/assets/bench-deep3.svg" alt="Large Multi-File Tasks: Median-Trial Breakdown" width="960">
</p>

| Task | Arm (effort) | Median | Mean Wall | Mean Exec | fg JVM (3-trial total) | Mean Cost |
|---|---|---:|---:|---:|---:|---:|
| `sci-1146` (5 files) | `bare` (high) | 184.8 s | 281.9 s | 44.1 s | 19 | $0.6 |
| | `cljember` v0.6.2 (high) | **99.5 s** | **93.6 s** | **7.6 s** | **0** | **$0.4** |
| | `cljember` v0.6.2 (low) | **87.4 s** | 99.4 s | 17.9 s | **0** | **$0.4** |
| `kondo-3080` (92 ns) | `bare` (high) | 182.1 s | 187.2 s | 63.8 s | 12 | $0.5 |
| | `cljember` v0.6.2 (high) | **122.0 s** | **124.3 s** | **14.7 s** | **0** | **$0.4** |
| | `cljember` v0.6.2 (low) | **98.2 s** | **104.5 s** | 24.0 s | **0** | **$0.3** |
| `kondo-3070` (6 files) | `bare` (high, no timeout) | 496.7 s | 531.8 s | 252.1 s | 43 | $1.2 |
| | `cljember` v0.6.2 (high) | **345.3 s** | **362.0 s** | **91.5 s** | **0** | **$1.0** |

- Execution time drops **5.8x** on `sci-1146`, **4.3x** on `kondo-3080`, and **2.8x** on `kondo-3070` (where `bare` hit up to `794.6 s` with `468.2 s` waiting on 22 cold JVMs).
- On `sci-1146` and `kondo-3080`, `cljember` resolves **6/6** even at `effort: low` at about **2x** the speed of `bare` (high).

## How It Works

### Working across local modules

Run from the workspace root to include tests that consume another module. For example, this root manifest puts the implementation in a local dependency and the tests in the workspace.

```clojure
{:paths []
 :deps {example/core {:local/root "modules/core"}}
 :aliases {:test {:extra-paths ["test"]}}}
```

With `{:paths ["src"]}` in `modules/core/deps.edn`, an edit to `modules/core/src/example/core.clj` can select `test/example/core_test.clj` and tests in other namespaces that require it.

```sh
cljember code slice --ns example.core --output text
cljember test run-changed --paths modules/core/src/example/core.clj --scope affected --output text
```

The scanner follows nested `:local/root` directories with readable `deps.edn` files and applies the selected root aliases, including replacement paths and dependency overrides. It visits each canonical module once. Selected manifests outside the workspace participate in JVM invalidation, but their sources stay outside the scan. The JVM resolves remote dependencies, exclusions and version conflicts. Use `--project-dir` to choose the workspace explicitly from inside a module.

### Repeated edits

Test and evaluation commands read each source once per graph scan. A private, disposable parse cache file in the runtime directory holds namespace metadata and definition fingerprints. Matching SHA-256 content reuses the parse even after a timestamp change. An edit of the same size still invalidates it. The scanner rebuilds dependency edges and test selection on each invocation. An unreadable cache triggers a fresh scan. A failed reload leaves the last successful JVM snapshot intact.

Use the project’s own full check before merging. Keep existing cold-start measurements on their original commands and JVM settings.

### Session and analysis details

- **Zero-config nREPL injection**: Injects a trailing `:__cljember_nrepl` alias via `-Sdeps` after JVM test aliases. Because `tools.deps` prioritizes the trailing `:main-opts`, existing test runners (`:test-runner`, `:runner`, `:kaocha`) do not hijack nREPL startup. Attaches to a live editor `.nrepl-port` when present; otherwise manages lock and state files under `$XDG_RUNTIME_DIR/cljember/` without touching the working tree. Walks up parent directories to discover `deps.edn` when invoked from subdirectories.
- **Git-aware workspace sync and recovery**: Tracks SHA-256 hashes of all `.clj`/`.cljc` files plus `git HEAD` and `deps.edn`/`tests.edn`. `git restore` reloads reverted code incrementally; clean `git commit` preserves the warm JVM; branch switches deleting namespaces, changing `defprotocol`, or modifying 10+ files recycle the daemon. Hitting a stale protocol error at runtime triggers one automatic managed-JVM recycle and retry.
- **Parallel smart test execution**: Defaults to `--scope smart` (direct tests first, falling back to affected reverse dependents for internal namespaces without direct tests). Multi-namespace and `--all` runs execute across 2 to 8 threads, deferring unchanged test reloads; any namespace failing under parallel contention (`with-redefs` or shared atoms) reruns serially, and persistent failures inline the failing `deftest` body. Full JIT is default (`CLJEMBER_FAST_BOOT=1` opts into C1 JIT).
- **Zero-JVM Tree-sitter code intelligence**: Parses `.clj`/`.cljc` files across threads in Rust. `code slice` enforces a 10 KB default budget so chained tool calls stay compact, windows monolith functions around query hits, and traces `:kw` dataflow across `{:keys [...]}`, `assoc`, `get`, and `defmethod`. It follows JVM reader-conditional branches and resolves renamed `:refer` imports in the call graph and related tests.

## Commands

All commands follow AWS-CLI grammar (`cljember [global-opts] <command> <subcommand> [--param value ...]`), support `--output json|text|table` (default `json`), `--no-color` / `--color` (ANSI codes are stripped automatically when stdout is not a terminal or `NO_COLOR` is set), `file://` arguments (including `file:///dev/stdin`), `--debug`, `--version`, and `help` at any level.

Exit codes: `0` success, `252` CLI syntax error, `254` test/compile/lint/cycle failure, `255` host or transport error.

| Command | Subcommand | Description |
|---|---|---|
| `code` | `slice` | Cross-file Tree-sitter slice: `--query`, `--symbols 'ns/fn'`, or `--ns` with 1-hop call graph, `:kw` dataflow, `L<line>:` windowed source, and related `deftest`s (10 KB default cap) |
| `repl` | `warm-up` | Non-blocking background nREPL boot and hub preload (`--context` outputs cached project map for `SessionStart`) |
| `repl` | `eval-code` | Auto-reload changed namespaces in topological order and evaluate Clojure code on the warm nREPL with bounded output |
| `repl` | `list-sessions` | List managed background nREPL sessions |
| `repl` | `stop-session` | Stop a managed background nREPL session |
| `test` | `run-changed` | Reload changed namespaces and reverse dependents, run smart direct tests (`--scope smart\|direct\|affected`, `--full-trace`) and `clj-kondo` |
| `test` | `run-namespaces` | Reload changed source dependencies in dependency order and run explicit `--namespaces`, `--vars <ns/test>`, or `--all` in parallel (`--force-reload`, `--full-trace`) |
| `agent` | `init-config` | Emit 0-MCP-token agent instructions and hooks (`--target claude\|codex\|gemini`) |
| `agent` | `hook-pre-bash` | Claude Code `PreToolUse(Bash)` hook blocking cold Clojure test runners |
| `agent` | `hook-post-edit` | Claude Code `PostToolUse(Write\|Edit\|Bash)` Tree-sitter syntax/delimiter checker |

## Verified Planner

The dependency-closure and topological reload planner in [`src/planner.rs`](src/planner.rs) is specified and proved in Lean 4, generated into Rust with [leanfran](https://github.com/conao3/lean-leanfran), and mutation-tested with [leanassay](https://github.com/conao3/lean-leanassay/tree/bec28b8c18267608db23af7d22b989170011a2d2).

- **21/21 mutants killed** (`0` holes, `0` untested, `0` timeouts) across `reverseClosure`, `affectedTests`, and `topoSort`.
- **Unit and live-JVM integration tests** covering Tree-sitter parsing, `.cljc` reader-conditional filtering (`:clj` / `:default`), `ns-unmap` of deleted vars and changed `defmulti`, Bencode transport, git transitions, and parallel `clojure.test` execution.

## Limits and Roadmap

- Targets Clojure `deps.edn` projects; Leiningen `project.clj`, Babashka `bb.edn`, and Kaocha `tests.edn` exclusion filters are planned.
- Test namespaces that mutate the process working directory (such as parts of `babashka/fs`) can be skipped with `--exclude-namespaces`.
- Small repositories with ~2 s cold startups (`weavejester/integrant` 1.7 s, `clojure/tools.cli` 2.1 s) see smaller absolute savings.
- Editing a root namespace containing `defprotocol` or global instrumentation (such as `malli.core`) and then running 30+ test namespaces on the same JVM can trigger stale extension interference in a few tests.

See the roadmap draft in [`docs/clojurists-together-proposal.md`](docs/clojurists-together-proposal.md).

## Development

```sh
nix develop --command make check
nix develop --command make audit
nix build
git config core.hooksPath .githooks
```

`make check` builds the Lean proofs with `--wfail` and runs leankeel on the extracted modules in `lean/LeanRustGen/Embed` using [leankeel.toml](leankeel.toml).

Licensed under [Apache-2.0](LICENSE).
