<p align="center">
  <img src="docs/assets/banner.png" alt="cljember: Zero-config warm nREPL and changed-namespace test verification for Clojure AI coding agents" width="880">
</p>

<p align="center"><strong>Zero-config warm nREPL and changed-namespace test verification for Clojure AI coding agents</strong></p>

<p align="center">
  <a href="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://github.com/conao3/rust-cljember/releases"><img src="https://img.shields.io/github/v/release/conao3/rust-cljember" alt="GitHub Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-cljember" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="audit/lean-toolchain"><img src="https://img.shields.io/badge/Lean-v4.35.0-blue" alt="Lean v4.35.0"></a>
  <a href="https://github.com/conao3/rust-cljember/stargazers"><img src="https://img.shields.io/github/stars/conao3/rust-cljember?style=flat" alt="GitHub stars"></a>
</p>

<p align="center">
  <a href="#problem">Problem</a> |
  <a href="#solution">Solution</a> |
  <a href="#before--after">Before / After</a> |
  <a href="#install">Install</a> |
  <a href="#commands">Commands</a> |
  <a href="#verified-planner">Verified planner</a> |
  <a href="#benchmark">Benchmark</a> |
  <a href="#development">Development</a>
</p>

# cljember

## Problem

When a CLI coding agent (Claude Code, Codex, Gemini CLI) edits a Clojure `deps.edn` repository, every verification run pays a cold JVM startup and often re-runs the full test suite. On [`metosin/malli`](https://github.com/metosin/malli), a cold full suite takes **29.7–30.7 s** and even a single focused namespace takes **8.1 s** cold. Existing REPL bridges either run an MCP server (consuming tool-schema tokens every session) or require manually adding `:nrepl` aliases, starting servers, and writing ad-hoc reload/test forms.

## Solution

Run one zero-config command from any Clojure `deps.edn` repository:

```sh
cljember test run-changed --output table
```

`cljember` attacks both sides of a Clojure agent loop: **LLM exploration** and **JVM verification**.

- **Zero-JVM Tree-sitter code intelligence (`6–89 ms`)**: `repl warm-up --context` builds a cached project map in parallel with spawning the warm nREPL (which preloads hub namespaces like `malli.core` in the background during Turn 1); `code slice` (seed definitions by `--query`/`--symbols`/`--ns` with a cross-file call graph, an automatic `:kw` write/read/dispatch keyword flow, `L<line>:`-numbered sources windowed around query hits so monolith `defn`s never starve other matches, and related `deftest`s in one call) replaces blind `rg`/`cat`/`sed`/`grep -n` over multi-thousand-line `.cljc` files.

Agents need exactly **3 commands**:

1. Explore: `cljember code slice --query "<terms>" [--symbols <ns/fn,...>] [--ns <ns>] --output text`
2. Eval: `cljember repl eval-code --code '<expr>' --output table`
3. Verify: `cljember test run-changed --output table` / `cljember test run-namespaces --namespaces <ns> [--all] [--vars <ns/test>] --output table`

`.clj`/`.cljc` files are edited with native `Edit`/`Write`; the `PostToolUse(Write|Edit|Bash)` hook reports delimiter errors with `file:line:col` and a snippet before any JVM compile.
- **Zero-config warm nREPL & verified reload**: attaches to an existing `.nrepl-port` or automatically manages a background nREPL (injecting `nrepl/nrepl` via a trailing `-Sdeps` alias override so project `:main-opts` aliases never hijack startup), tracks `.clj`/`.cljc` content hashes across `git restore` / `git commit` / `git checkout`, reloads changed namespaces and reverse dependents in Lean 4–verified topological order, runs smart direct tests (falling back to affected reverse dependents when no direct test exists, or explicit `--scope affected` / `--vars`) with failing `deftest` source inlined, runs multi-namespace and `--all` suites in parallel, reloads only content-changed files (deferring loaded-but-unrun test namespaces until they run), and reports bounded `clj-kondo` diagnostics with zero MCP schema tokens.

## Before / After

Measured directly on [`metosin/malli`](https://github.com/metosin/malli) (`src/malli/experimental/describe.cljc` edited, JDK 21, Clojure 1.12.7):

| Workflow | Elapsed | Cold JVMs | Scope |
|---|---:|---:|---|
| `clojure -M:test -m kaocha.runner` (full suite) | **29,650 ms** (29.7 s) | 1 per run | Full test suite |
| `clojure -M:test -m kaocha.runner --focus malli.experimental.describe-test` | **8,110 ms** (8.1 s) | 1 per run | 1 focused namespace |
| `cljember test run-changed --output table` (1st call, auto-spawns nREPL) | **14,596 ms** (14.6 s) | 1 once | Daemon boot + reload + affected tests + `clj-kondo` |
| `cljember test run-changed --output table` (2nd edit, warm) | **1,241 ms** (1.2 s) | 0 | Reload (499 ms) + test (101 ms) + `clj-kondo` (276 ms) |
| `cljember test run-changed --output table` (3rd edit, warm JIT) | **575 ms** (0.6 s) | 0 | Reload (184 ms) + test (59 ms) + `clj-kondo` (103 ms) |

Actual warm output from `cljember test run-changed --output table` on `metosin/malli`:

```text
STATUS: OK
Session: managed nREPL :42825 (aliases: :test, warm, 0 cold starts) | Changed: 1 ns | Reloaded: 2 ns | Tests: 1 ns (1 tests, 25 pass, 0 fail, 0 error) | 571 ms
Check	Status	DurationMs	Summary
reload	ok	184	malli.experimental.describe, malli.experimental.describe-test
test	ok	59	1 tests, 25 pass, 0 fail, 0 error
clj-kondo	ok	103	0 errors, 0 warnings
```

In uncontended 4-arm Claude Code (`sonnet`, `--setting-sources ""`, zero host hooks) trials across 4 large/multi-ns `metosin/malli` tasks (`malli-1325`, `malli-1328`, `malli-1333`, `malli-1344`, `k = 3`, **48 total trials**; full details in [`bench/RESULTS.md`](bench/RESULTS.md)):

| Arm | Resolved | Med Wall (s) | IQR (s) | Med FG JVM (s) | Med CLI Wait (s) | Med Tokens | 1st-Turn In | JVM Starts | Paren Err | Total Cost |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` | 12/12 (100%) | 63.2 | 10.0 | 45.8 | 0.0 | 97,033 | 22,294 | 22 | 0 | $1.010 |
| `clojure-mcp` | 12/12 (100%) | 49.4 | 30.5 | 13.8 | 0.0 | 128,261 | 22,701 | 21 | 0 | $1.168 |
| `clojure-mcp-light` | 12/12 (100%) | 29.9 | 21.9 | 14.7 | 0.0 | 111,648 | 22,567 | 17 | 1 | $0.832 |
| **`cljember`** | **12/12 (100%)** | **23.4** | **26.7** | **0.0** | **8.7** | **112,852** | **22,532** | **15** | **0** | **$0.866** |

- **2.70× faster** median wall time than `bare`, **2.11× faster** than `clojure-mcp`, and **1.28× faster** than `clojure-mcp-light` (which was bypassed on 33/36 trials across all suites when no nREPL was pre-started).
- **25.9% lower total API cost** and **12.0% fewer median tokens** than `clojure-mcp`, with **0.0 s** median foreground JVM wait and **0** paren errors.

On 4 harder multi-iteration tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, `edamame-151`, `k = 3`, **48 trials**) even when **`bare` is given focused `--focus` test commands** (`--prompt-hint focused` on all 4 arms):

| Arm | Resolved | Med Wall (s) | Mean Wall (s) | Mean Exec (s) | Mean LLM (s) | Mean Turns | FG / Total JVMs | 12-Trial Cost |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` (`focused`) | 12/12 (100%) | 87.1 | 83.6 | 16.7 | 66.9 | 7.4 | 32 / 32 | $3.349 |
| `clojure-mcp` | 12/12 (100%) | 97.9 | 99.0 | 14.9 | 84.0 | 12.4 | 15 / 27 | $3.535 |
| `clojure-mcp-light` | 12/12 (100%) | 89.5 | 85.8 | 23.7 | 62.1 | 8.0 | 28 / 31 | $3.121 |
| **`cljember`** | **12/12 (100%)** | **67.9** | **65.6** | **8.6** | **57.0** | **7.1** | **0 / 12** | **$3.067** |

- **-21.6% mean wall time per trial** (`65.6 s` vs `83.6 s` `bare`, **-33.7%** vs `clojure-mcp` `99.0 s`), **-48.4% mean execution time** (`8.6 s` vs `16.7 s`; `malli-validate` drops from `18.7 s` to **`0.9 s`/trial** = **-95.4% / 21.6× faster execution**), **-14.8% mean LLM time** (`57.0 s` vs `66.9 s`), **0 foreground cold JVMs** (`0` vs `32`), and **wins all 4/4 hard tasks** on both median and mean wall time (`malli-validate`: **1.68×**, `malli-transform-infer`: **1.20×**, `honeysql-618`: **1.20×**, `edamame-151`: **1.18×**).
- **Breakdown (`LLM` vs `Exec`)**: Sonnet decodes at `131–147 output tokens/s`, so LLM generation accounts for ~80–87% of per-trial wall time; `cljember` trims both the execution slice (`-48.4%`) and the LLM exploration/generation slice (`-14.8%`).

On a **4-turn human-review iterative session** (`iter-malli-validate`, `k = 3` sessions × 4 consecutive requirement revisions via `claude -p --resume`, `bare` with `--focus` vs `cljember`):

| Phase (per session mean, `k = 3`) | `bare` (`focused`) | `cljember` | Exec Speedup / Delta |
|---|---:|---:|---|
| Turn 1: Initial implementation | 58.7 s (exec 13.3 s) | **45.7 s (exec 1.1 s)** | **12.1× faster exec** |
| Turn 2: Review #1 (return ergonomics & defaults) | 31.9 s (exec 8.7 s) | **22.1 s (exec 0.5 s)** | **17.4× faster exec / 1.44× wall** |
| Turn 3: Review #2 (`:when` guard & `:severity :warning`) | 97.4 s (exec 15.4 s) | **79.3 s (exec 6.0 s)** | **1.44× median wall** (`65.9 s` vs `95.0 s`) |
| Turn 4: Review #3 (`:max-errors` & fallback `:error/message`) | 126.1 s (exec 45.3 s) | **109.4 s (exec 29.0 s)** | **0 cold JVMs** vs 16 |
| **4-Turn Session Total** | **314.0 s** (med 308.1 s, exec 82.8 s) | **256.5 s** (med **243.4 s**, exec **36.6 s**) | **-57.5 s/session** (`-64.7 s` med), **-55.8% exec**, **0 vs 29** fg JVMs |

On **3 deep multi-file compiler/linter stress tests** (`babashka/sci` 43 ns, `clj-kondo` 92 ns; 2–6 edited files each, `k = 3`, **18 trials**, `--timeout 480`, `--prompt-hint focused` on both arms):

| Task | `bare` (`focused`) Med / Mean | `cljember` Med / Mean | Delta (Wall / LLM / FG JVMs) |
|---|---:|---:|---|
| `sci-1146` (`babashka/sci`, 5 files) | 184.8 s / 281.9 s (1 TO) | **165.0 s / 158.1 s (0 TO)** | **-43.9% mean (1.78×)**, **0 TO**, 19 -> **5** JVMs |
| `kondo-3080` (`clj-kondo`, 92 ns) | 182.1 s / 187.2 s (0 TO) | **125.5 s / 123.7 s (0 TO)** | **-31.1% med / -33.9% mean (1.51×)**, **-76.5% exec**, 12 -> **1** JVM |
| `kondo-3070` (`clj-kondo`, 6 files) | 480.0 s / 461.7 s (2 TO) | **370.2 s / 367.8 s (0 TO)** | **-22.9% med / -20.3% mean**, **-13.4% tools**, 50 -> **0** JVMs, **-14.2% cost** |
| **All 3 Deep Tasks (9 trials / arm)** | **236.1 s / 310.3 s** (3 TO) | **165.0 s / 216.5 s** (**0 TO**) | **-30.2% mean (1.43×)**, **-27.0% LLM**, **81 -> 6** fg JVMs, **-7.5% cost** |

## Name

**cljember** combines **Clojure** and **ember**: keeping a project JVM glowing warm between edits so coding agents verify changes in hundreds of milliseconds instead of cold-starting Java on every run.

## Install

`cljember` ships as a single native binary. You don't need a Rust or Lean 4 toolchain at runtime (only your project's existing `clojure` CLI / JVM, plus optional `clj-kondo`).

### GitHub Releases (prebuilt binaries)

Download the archive for your platform (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`, `x86_64-apple-darwin`, or `aarch64-apple-darwin`) from [GitHub Releases](https://github.com/conao3/rust-cljember/releases):

```sh
curl -fsSL https://github.com/conao3/rust-cljember/releases/latest/download/cljember-x86_64-unknown-linux-gnu.tar.gz \
  | tar -xz -C ~/.local/bin
```

### Nix

```sh
nix run github:conao3/rust-cljember -- test run-changed --output table
nix profile add github:conao3/rust-cljember
```

### Cargo

Builds from the checked-in generated Rust sources (`LEANFRAN_OFFLINE=1`, no Lean 4 required):

```sh
LEANFRAN_OFFLINE=1 cargo install --git https://github.com/conao3/rust-cljember --locked
```

## Commands

All commands follow AWS-CLI grammar (`cljember [global-opts] <command> <subcommand> [--param value ...]`), support `--output json|text|table` (default `json`), `file://` values (including `file:///dev/stdin`), `--debug`, `--version`, and `help` at every level. Exit codes are `0` (success), `252` (CLI syntax error), `254` (test/compile/lint/cycle failure), and `255` (host/transport error).

| Command | Subcommand | Description |
|---|---|---|
| `test` | `run-changed` | Ensure warm nREPL, reload changed namespaces & reverse dependents, run smart direct tests (`--scope smart\|direct\|affected`, falling back to affected when no direct test exists, with failing `deftest` source inlined) + `clj-kondo` |
| `test` | `run-namespaces` | Run explicit test namespace(s), every JVM test namespace (`--all`, in parallel), or single `deftest` `--vars` in the warm nREPL; only content-changed files reload (`--force-reload` to override) |
| `code` | `slice` | Zero-JVM exploration in one call: seed definitions by `--query` (cross-file diverse ranking), `--symbols` (fuzzy fallback on misses), and/or `--ns`, a `## Keyword Flow` for `:kw` query tokens (write / read / dispatch, incl. `{:keys [..]}` destructuring and `->` threading), a compact call graph (1-hop callers + callees, alias/`:refer`/`defmethod`/protocol-impl aware), `L<line>:`-numbered sources (large defs windowed around hits; 1–2 `--symbols` print in full), and related `deftest`s |
| `repl` | `warm-up` | Non-blocking background nREPL pre-warm + hub-namespace preload (`--context` emits cached project map in parallel for Claude Code `SessionStart`) |
| `repl` | `eval-code` | Evaluate Clojure expression(s) in the warm nREPL with bounded output |
| `repl` | `list-sessions` | List managed background nREPL sessions |
| `repl` | `stop-session` | Stop a managed background nREPL session |
| `agent` | `init-config` | Emit a minimal 0-MCP-token instruction snippet plus Claude Code `SessionStart` / `PreToolUse` / `PostToolUse` hooks |
| `agent` | `hook-pre-bash` | Claude Code `PreToolUse(Bash)` guardrail redirecting cold `clojure`/`clj`/`java … clojure.main` test runners and `-i` probes (also inside `timeout`/`env`/`eval`/`bash -c` wrappers) to warm `cljember` |
| `agent` | `hook-post-edit` | Zero-token-when-clean Claude Code `PostToolUse(Write\|Edit\|Bash)` Tree-sitter syntax/paren checker (`Bash` checks every modified/untracked Clojure file) with `file:line:col` and a 5-line snippet |

## Verified planner

The dependency-closure and topological reload planner in [`src/planner.rs`](src/planner.rs) is specified and proved in Lean 4, generated into Rust with [leanfran](https://github.com/conao3/lean-leanfran), and mutation-audited with [leanassay](https://github.com/conao3/lean-leanassay) (`21/21` mutants killed, `0` holes, `0` untested across `reverseClosure`, `affectedTests`, and `topoSort`).

## Benchmark

See [`bench/README.md`](bench/README.md) and [`bench/RESULTS.md`](bench/RESULTS.md) for the reproducible 19-task real-world Clojure OSS benchmark harness (`clj-agent-bench`) across 8 repositories (138 uncontended trials comparing `bare`, `clojure-mcp`, `clojure-mcp-light`, and `cljember`). Funding roadmap draft: [`docs/clojurists-together-proposal.md`](docs/clojurists-together-proposal.md).

## Development

```sh
nix develop --command make check
nix develop --command make audit
nix build
git config core.hooksPath .githooks
```

Licensed under [Apache-2.0](LICENSE).
