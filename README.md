<p align="center">
  <img src="docs/assets/banner.svg" alt="cljember: Zero-config warm nREPL and changed-namespace test verification for Clojure AI agents" width="880">
</p>

<p align="center"><strong>Zero-config warm nREPL and changed-namespace test verification for Clojure AI coding agents</strong></p>

<p align="center">
  <a href="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml"><img src="https://github.com/conao3/rust-cljember/actions/workflows/ci.yml/badge.svg?branch=master" alt="CI"></a>
  <a href="LICENSE"><img src="https://img.shields.io/github/license/conao3/rust-cljember" alt="License: Apache-2.0"></a>
  <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-edition%202024-orange" alt="Rust edition 2024"></a>
  <a href="audit/lean-toolchain"><img src="https://img.shields.io/badge/Lean-v4.35.0-blue" alt="Lean v4.35.0"></a>
</p>

<p align="center">
  <a href="#problem">Problem</a> |
  <a href="#solution">Solution</a> |
  <a href="#before--after">Before / After</a> |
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

`cljember` attaches to an existing `.nrepl-port` or automatically starts a managed background nREPL (injecting `nrepl/nrepl` via a trailing `-Sdeps` alias override so project `:main-opts` aliases never hijack startup), reloads changed namespaces and their reverse dependents in verified topological order, runs affected `deftest`s in the warm JVM, and reports bounded `clj-kondo` and test diagnostics with zero MCP schema tokens.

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

In isolated Claude Code (`sonnet`, `--setting-sources ""`, zero host hooks) runs on `malli-1344` and `malli-1333`:
- First-turn prompt overhead vs `bare` was **+129 tokens** (`22,419` vs `22,290`), avoiding MCP schema bloat.
- When the agent relied on `cljember test run-changed` without appending a redundant cold `kaocha.runner` call (`malli-1344`), end-to-end wall time dropped from **51.4 s** (`bare`) to **22.4 s** (`cljember`, **2.3× faster**), passing hidden tests and the full suite.

## Name

**cljember** combines **Clojure** and **ember**: keeping a project JVM glowing warm between edits so coding agents verify changes in hundreds of milliseconds instead of cold-starting Java on every run.

## Commands

All commands follow AWS-CLI grammar (`cljember [global-opts] <command> <subcommand> [--param value ...]`), support `--output json|text|table` (default `json`), `file://` values (including `file:///dev/stdin`), `--debug`, `--version`, and `help` at every level. Exit codes are `0` (success), `252` (CLI syntax error), `254` (test/compile/lint/cycle failure), and `255` (host/transport error).

| Command | Subcommand | Description |
|---|---|---|
| `test` | `run-changed` | Ensure warm nREPL, reload changed namespaces & reverse dependents, run affected `deftest`s + `clj-kondo` |
| `test` | `run-namespaces` | Reload and run explicit test namespace(s) in the warm nREPL |
| `repl` | `eval-code` | Evaluate Clojure expression(s) in the warm nREPL with bounded output |
| `repl` | `list-sessions` | List managed background nREPL sessions |
| `repl` | `stop-session` | Stop a managed background nREPL session |
| `agent` | `init-config` | Emit a minimal 0-MCP-token instruction snippet for Claude Code, Codex, or Gemini CLI |

## Verified planner

The dependency-closure and topological reload planner in [`src/planner.rs`](src/planner.rs) is specified and proved in Lean 4, generated into Rust with [leanfran](https://github.com/conao3/lean-leanfran), and mutation-audited with [leanassay](https://github.com/conao3/lean-leanassay) (`21/21` mutants killed, `0` holes, `0` untested across `reverseClosure`, `affectedTests`, and `topoSort`).

## Benchmark

See [`bench/README.md`](bench/README.md) for the reproducible 8-task real-world Clojure OSS benchmark harness (`clj-agent-bench`) comparing `bare`, `clojure-mcp`, `clojure-mcp-light`, and `cljember`.

## Development

```sh
nix develop --command make check
nix develop --command make audit
nix build
git config core.hooksPath .githooks
```

Licensed under [Apache-2.0](LICENSE).
