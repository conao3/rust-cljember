<p align="center">
  <img src="docs/assets/banner.svg" alt="cljember: Zero-config warm nREPL and changed-namespace test verification for Clojure AI agents" width="880">
</p>

<p align="center"><strong>Zero-config warm nREPL and changed-namespace test verification for Clojure AI coding agents</strong></p>

<p align="center">
  <a href="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="https://github.com/conao3/rust-cljember/releases"><img src="https://img.shields.io/github/v/release/conao3/rust-cljember" alt="GitHub Release"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-cljember" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="audit/lean-toolchain"><img src="https://img.shields.io/badge/Lean-v4.35.0-blue" alt="Lean v4.35.0"></a>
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

`cljember` attaches to an existing `.nrepl-port` or automatically starts a managed background nREPL (injecting `nrepl/nrepl` via a trailing `-Sdeps` alias override so project `:main-opts` aliases never hijack startup), tracks content hashes across `.clj`/`.cljc` files so `git restore` reloads stale namespaces, `git commit` keeps the warm JVM alive, and bulk `git checkout` switches auto-recycle cleanly, reloads changed namespaces and their reverse dependents in verified topological order, runs affected `deftest`s in the warm JVM, and reports bounded `clj-kondo` and test diagnostics with zero MCP schema tokens.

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

On 4 harder multi-iteration tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, `edamame-151`, `k = 3`, **48 additional trials**) even when **`bare` is given focused `--focus` test commands** (`--prompt-hint focused` on all 4 arms, so LLM thinking accounts for 80% of wall time):

| Arm | Resolved | Med Wall (s) | Sum Exec (s) | Sum LLM (s) | JVM Starts | Total Cost |
|---|---:|---:|---:|---:|---:|---:|
| `bare` (`focused`) | 12/12 (100%) | 87.1 | 200.5 | 803.0 | 32 | $3.349 |
| `clojure-mcp` | 12/12 (100%) | 97.9 | 179.3 | 1,008.1 | 27 | $3.535 |
| `clojure-mcp-light` | 12/12 (100%) | 89.5 | 284.4 | 745.4 | 31 | $3.121 |
| **`cljember` (v0.2.0 + `warm-up`)** | **12/12 (100%)** | **78.9** | **197.2** | **791.1** | **21** | **$3.186** |

`cljember` is the only REPL tool that beats `bare-focused` on both wall time (`78.9 s` vs `87.1 s`), JVM starts (`21` vs `32`, **-34%**), and cost (`$3.186` vs `$3.349`), winning 3 of 4 hard tasks (`malli-validate`: **21% faster / 24% cheaper**; `malli-transform-infer`: **17% faster / 10% cheaper**; `edamame-151`: **16% faster**), while `clojure-mcp` regresses behind `bare` (`97.9 s`, `$3.535`) due to extra MCP turns.

## Name

**cljember** combines **Clojure** and **ember**: keeping a project JVM glowing warm between edits so coding agents verify changes in hundreds of milliseconds instead of cold-starting Java on every run.

## Install

`cljember` is distributed as a single native binary — no Rust or Lean 4 toolchain is required at runtime (only your project's existing `clojure` CLI / JVM, plus optional `clj-kondo`).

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
| `test` | `run-changed` | Ensure warm nREPL, reload changed namespaces & reverse dependents, run direct tests first (`--scope direct|affected`) + parallel indirect tests + `clj-kondo` |
| `test` | `run-namespaces` | Reload and run explicit test namespace(s) in the warm nREPL |
| `repl` | `warm-up` | Non-blocking background nREPL pre-warm (3–12 ms; ideal for Claude Code `SessionStart` hooks) |
| `repl` | `eval-code` | Evaluate Clojure expression(s) in the warm nREPL with bounded output |
| `repl` | `list-sessions` | List managed background nREPL sessions |
| `repl` | `stop-session` | Stop a managed background nREPL session |
| `agent` | `init-config` | Emit a minimal 0-MCP-token instruction snippet (plus `SessionStart` warm-up hook for Claude Code) |

## Verified planner

The dependency-closure and topological reload planner in [`src/planner.rs`](src/planner.rs) is specified and proved in Lean 4, generated into Rust with [leanfran](https://github.com/conao3/lean-leanfran), and mutation-audited with [leanassay](https://github.com/conao3/lean-leanassay) (`21/21` mutants killed, `0` holes, `0` untested across `reverseClosure`, `affectedTests`, and `topoSort`).

## Benchmark

See [`bench/README.md`](bench/README.md) and [`bench/RESULTS.md`](bench/RESULTS.md) for the reproducible 16-task real-world Clojure OSS benchmark harness (`clj-agent-bench`) across 6 repositories (96 uncontended `k = 3` trials comparing `bare`, `clojure-mcp`, `clojure-mcp-light`, and `cljember`). Funding roadmap draft: [`docs/clojurists-together-proposal.md`](docs/clojurists-together-proposal.md).

## Development

```sh
nix develop --command make check
nix develop --command make audit
nix build
git config core.hooksPath .githooks
```

Licensed under [Apache-2.0](LICENSE).
