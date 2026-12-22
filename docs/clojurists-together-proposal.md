# Clojurists Together Short-Term Funding Proposal ($2,000)

> **Historical Draft Notice**: This document is an archived funding proposal draft written during the `v0.1`-`v0.4` prototype phase. Several proposed capabilities (such as `.cljember.edn` configuration overrides, protocol-change JVM recycling, and the `v0.6+` 3-command `code slice` surface) have since shipped or evolved. Refer to [`README.md`](../README.md) for current architecture, commands, and behavior.

## Project Name

**`cljember`**: Zero-config warm nREPL and changed-namespace test verification CLI for Clojure AI coding agents

- Repository: https://github.com/conao3/rust-cljember (Apache-2.0, Rust + Lean 4 verified reload planner)
- Benchmark harness & empirical results: [`bench/README.md`](../bench/README.md), [`bench/RESULTS.md`](../bench/RESULTS.md)

## Problem Statement

CLI AI coding agents (Claude Code, Codex, Gemini CLI) have become a primary way developers edit and refactor codebases, yet Clojure `deps.edn` repositories incur a severe verification tax under standard agent loops:

1. **Cold JVM and full-suite tax**: Without REPL integration, agents repeatedly spawn cold `clojure -M:test` JVMs. On [`metosin/malli`](https://github.com/metosin/malli), a cold full suite takes **29.7–30.7 s** and even a focused single-namespace run takes **8.1 s** cold.
2. **Zero-config friction in existing REPL bridges**:
   - [`bhauman/clojure-mcp`](https://github.com/bhauman/clojure-mcp) (`:repl` profile) connects via MCP, adding tool-schema token overhead, extra `ToolSearch` turns, and a separate MCP JVM alongside nREPL.
   - [`bhauman/clojure-mcp-light`](https://github.com/bhauman/clojure-mcp-light) (`clj-nrepl-eval`) avoids MCP overhead, but expects a manually started nREPL and explicit port management. In our 12-task / 48-trial benchmark (`clj-agent-bench`), Claude Code invoked `clj-nrepl-eval` **0 times out of 24 trials** when no nREPL was pre-started, falling back completely to cold `clojure` invocations.
   - Neither tool provides a single deterministic command that synthesizes working JVM test aliases across real `deps.edn` layouts (where `:test-runner` / `:runner` aliases define `:main-opts` that hijack `-m nrepl.cmdline`), reloads transitive reverse-dependent namespaces safely, runs only affected `deftest`s, and reports bounded `clj-kondo` diagnostics.

## What Already Exists (Working Prototype & Empirical Evidence)

`cljember` and its reproducible benchmark harness (`clj-agent-bench`) are already built, tested, and publicly available at https://github.com/conao3/rust-cljember:

- **Single-binary Rust CLI (v0.4.0)** with zero-JVM `tree-sitter-clojure` code intelligence (`src/code_intel.rs`: parallel `repl warm-up --context` cached project map in 6–87 ms, `code search`, `code outline`, `code show-def --depth N --with-tests`, `code find-refs`, syntax-validated `code replace-def`, and inline failing `deftest` source snippets), direct TCP Bencode nREPL client (`src/bencode.rs`), EDN `deps.edn` analyzer with trailing `-Sdeps` `:__cljember_nrepl` `:main-opts` override (`src/deps_edn.rs`), `#?(:clj ...)` reader-conditional-aware namespace graph & AST definition differ (`src/ns_graph.rs`), XDG-managed background nREPL lifecycle with `flock` serialization, background hub-namespace preloading, content-hash git checkout/restore/commit sync, idle TTL watchdog and zero `.nrepl-port` repo pollution (`src/daemon.rs`), smart direct-first + parallel indirect test execution with `--vars` single-test filtering (`src/runner.rs`), and Claude Code `SessionStart` / `PreToolUse` / `PostToolUse` hooks.
- **Formally verified dependency planner**: `reverseClosure`, `affectedTests`, and `topoSort` in `src/planner.rs` are proved in Lean 4, generated via `leanfran`, and mutation-audited via `leanassay` (`21/21` mutants killed, `0` holes, `0` untested).
- **Direct latency improvement on `metosin/malli`**: `29.7 s` (cold full suite) / `8.1 s` (cold focused ns) -> **`575 ms`** warm JIT (`cljember test run-changed --output table`, **51.6× / 14.1× faster**); on 22 affected namespaces (`malli.util`), parallel execution cuts warm test time from `22.3 s` to **`13.9 s`** (1.6×) and `--scope direct` finishes in **`7.0 s`**.
- **Reproducible 4-arm benchmark (`clj-agent-bench`, 16 validated tasks across 6 OSS repos, 96 uncontended `k = 3` trials)**:
  - **Standard full-suite workflow (`core-k3`, 48 trials)**: `cljember` resolved `12/12` in **23.4 s** median wall time (**2.70× faster** than `bare` at `63.2 s`, **2.11× faster** than `clojure-mcp` at `49.4 s`, **1.28× faster** than `clojure-mcp-light` at `29.9 s`), **0.0 s** median foreground JVM wait, **15** total JVM starts (lowest), **0** paren errors, and **$0.866** total cost (**25.9% cheaper** than `clojure-mcp` at `$1.168`).
  - **Hard multi-iteration tasks against a fair focused baseline (`hard4-k3`, 48 trials, `--prompt-hint focused` on all arms)**: `cljember` v0.4.0 reduces both execution wait (`200.5 s` -> **`103.4 s`**, **-48.4%**; `malli-validate` drops to **`2.6 s`** = **21.6× faster execution**) and LLM exploration (`803.0 s` -> **`683.8 s`**, **-14.8%**), delivering **`787.2 s`** total wall time (**-21.6%** vs `bare-focused` `1,003.5 s`, **-33.7%** vs `clojure-mcp` `1,187.4 s`), **0 foreground cold JVMs** (`0` vs `32`), and winning **all 4/4 hard tasks** on both median and total wall time (`1.68×`, `1.20×`, `1.20×`, `1.18×`) while reaching the Sonnet `~139 tok/s` token-decode physical floor (`87%` of remaining wall time is the LLM token stream).

## Scope of Proposed $2,000 Short-Term Grant (1 Month / 4 Deliverables)

This grant will take `cljember` from a validated `deps.edn` v0.1 prototype to a production-ready, broadly usable Clojure community release backed by multi-agent benchmarks:

### Deliverable 1: Real-World Project, Test-Filter & Stateful-Reload Compatibility
- Support `project.clj` (Leiningen) and `bb.edn` (Babashka) project detection alongside `deps.edn` (including `:local/root` workspace monorepos).
- Add `.cljember.edn` configuration discovery and automatic Kaocha `tests.edn` exclusion/filter awareness (handling CWD-mutating namespaces like `babashka.fs-jvm-test` and Kaocha-filtered test suites cleanly without manual flags).
- Harden stateful root-hub reload diagnostics: our `malli-1328` benchmark re-run surfaced 5 in-process `StackOverflowError` / instrumentation errors when reloading `malli.core` (`defprotocol`s + global instrumentation) across 30 reverse-dependent test suites in one JVM; Deliverable 1 adds automatic `defprotocol` / global-instrumentation detection, safe `--fresh-session` fallback guidance, and optional `cider-nrepl` / `nrepl` version detection.

### Deliverable 2: Packaging Expansion & Agent Integration Presets
- Extend the existing `v0.2.0` Linux/macOS GitHub Releases and Nix flake install paths with a Homebrew tap and crates.io publication (`publish = true` with trusted publisher auth) for frictionless updates.
- Ship tested `agent init-config` presets for Claude Code, Codex CLI, and Gemini CLI, plus optional benchmark-validated `PostToolUse` hook templates (only enabled if benchmark data proves net speedup/token reduction).

### Deliverable 3: Expanded Public `clj-agent-bench` Suite & Multi-Agent Evaluation
- Expand `clj-agent-bench` from 16 to **24 validated real-world Clojure tasks** (adding Leiningen, Polylith/monorepo, and multi-hop macro-recompilation tasks).
- Run and publish reproducible 4-arm `k = 3` results across **both Claude Code and OpenAI Codex CLI**, establishing an open, zero-contamination empirical baseline for the entire Clojure AI tooling ecosystem (benefiting `clojure-mcp`, `clojure-mcp-light`, `ECA`, and `cljember` alike).

### Deliverable 4: Documentation, Migration Guide & Community Feedback Loop
- Publish clear comparison and interoperability guides explaining when to use `clojure-mcp` (interactive editor/REPL pairing, rich MCP workflows) vs `cljember` (zero-config CLI verification loops), including attaching `cljember` directly to an existing human-started `.nrepl-port` session.
- Release v0.2.0 with full changelog, issue triage from Clojureverse / Clojurians Slack early adopters, and a final Clojurists Together public report.

## Budget & Timeline ($2,000, 4 Weeks)

| Week | Focus | Concrete Artifact |
|---|---|---|
| Week 1 | `project.clj` / `bb.edn` / `tests.edn` support & reload hardening | Merged PRs + live-JVM integration tests across 6+ OSS repos |
| Week 2 | Cross-platform release pipeline (Linux/macOS binaries, Nix, Homebrew) | `v0.2.0-rc1` GitHub Release + install docs |
| Week 3 | Expand `clj-agent-bench` to 20 tasks + Claude Code & Codex CLI 4-arm `k = 3` runs | Published `bench/RESULTS.md` dataset & analysis |
| Week 4 | Early-adopter feedback, interoperability docs, `v0.2.0` release & final report | `v0.2.0` release + Clojurists Together completion report |

## Why This Benefits the Clojure Ecosystem

- **Complementary to existing tools**: `cljember` attaches to any existing `.nrepl-port` (CIDER, Calva, Conjure, `clojure-mcp`) when present and never pollutes project repositories with `.nrepl-port` files when managing its own daemon.
- **Open empirical benchmark**: `clj-agent-bench` is Apache-2.0 and tool-agnostic, giving every Clojure AI tool author a reproducible, low-contamination suite to measure real improvements instead of ad-hoc demos.
- **Zero-dependency runtime**: Distributed as a single static binary requiring only the project's existing `clojure` CLI and JVM (plus optional `clj-kondo`).

## About the Maintainer

Naoya Yamashita (`conao3`, https://github.com/conao3): long-time open-source maintainer across Emacs Lisp, Rust, Nix, Lean 4, and Clojure tooling (`cljsound`, `lean-leanfran`, `lean-leanassay`, `rust-cljember`).
