# Clojurists Together Short-Term Funding Proposal ($2,000)

> **Status**: Internal draft for review before external submission. Do not submit until reviewed and approved.

## Project Name

**`cljember`** — Zero-config warm nREPL and changed-namespace test verification CLI for Clojure AI coding agents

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

- **Single-binary Rust CLI** with direct TCP Bencode nREPL client (`src/bencode.rs`), EDN `deps.edn` analyzer with trailing `-Sdeps` `:__cljember_nrepl` `:main-opts` override (`src/deps_edn.rs`), `#?(:clj ...)` reader-conditional-aware `tree-sitter-clojure` namespace graph & AST definition differ (`src/ns_graph.rs`), XDG-managed background nREPL lifecycle with idle TTL watchdog and zero `.nrepl-port` repo pollution (`src/daemon.rs`), and 6 core commands (`test run-changed`, `test run-namespaces`, `repl eval-code`, `repl list-sessions`, `repl stop-session`, `agent init-config`).
- **Formally verified dependency planner**: `reverseClosure`, `affectedTests`, and `topoSort` in `src/planner.rs` are proved in Lean 4, generated via `leanfran`, and mutation-audited via `leanassay` (`21/21` mutants killed, `0` holes, `0` untested).
- **Direct latency improvement on `metosin/malli`**: `29.7 s` (cold full suite) / `8.1 s` (cold focused ns) -> **`575 ms`** warm JIT (`cljember test run-changed --output table`, **51.6× / 14.1× faster**).
- **Reproducible 4-arm benchmark (`clj-agent-bench`, 12 validated tasks across 6 OSS repos)**:
  On 48 uncontended trials across 4 large/multi-ns `metosin/malli` tasks (`k = 3`, isolated Claude Code Sonnet, `--setting-sources ""`, zero host hooks):
  - **`cljember`**: `12/12` resolved, **23.4 s** median wall time (**2.70× faster** than `bare` at `63.2 s`, **2.11× faster** than `clojure-mcp` at `49.4 s`, **1.28× faster** than `clojure-mcp-light` at `29.9 s`), **0.0 s** median foreground JVM wait, **15** total JVM starts (lowest), **0** paren errors, and **$0.866** total API cost (**25.9% cheaper** than `clojure-mcp` at `$1.168`).

## Scope of Proposed $2,000 Short-Term Grant (1 Month / 4 Deliverables)

This grant will take `cljember` from a validated `deps.edn` v0.1 prototype to a production-ready, broadly usable Clojure community release backed by multi-agent benchmarks:

### Deliverable 1: Real-World Project, Test-Filter & Stateful-Reload Compatibility
- Support `project.clj` (Leiningen) and `bb.edn` (Babashka) project detection alongside `deps.edn` (including `:local/root` workspace monorepos).
- Add `.cljember.edn` configuration discovery and automatic Kaocha `tests.edn` exclusion/filter awareness (handling CWD-mutating namespaces like `babashka.fs-jvm-test` and Kaocha-filtered test suites cleanly without manual flags).
- Harden stateful root-hub reload diagnostics: our `malli-1328` benchmark re-run surfaced 5 in-process `StackOverflowError` / instrumentation errors when reloading `malli.core` (`defprotocol`s + global instrumentation) across 30 reverse-dependent test suites in one JVM; Deliverable 1 adds automatic `defprotocol` / global-instrumentation detection, safe `--fresh-session` fallback guidance, and optional `cider-nrepl` / `nrepl` version detection.

### Deliverable 2: Packaging Expansion & Agent Integration Presets
- Extend the existing `v0.1.0` Linux/macOS GitHub Releases and Nix flake install paths with a Homebrew tap and crates.io publication (`publish = true` with trusted publisher auth) for frictionless updates.
- Ship tested `agent init-config` presets for Claude Code, Codex CLI, and Gemini CLI, plus optional benchmark-validated `PostToolUse` hook templates (only enabled if benchmark data proves net speedup/token reduction).

### Deliverable 3: Expanded Public `clj-agent-bench` Suite & Multi-Agent Evaluation
- Expand `clj-agent-bench` from 12 to **20 validated real-world Clojure tasks** (adding Leiningen, Polylith/monorepo, and multi-hop macro-recompilation tasks).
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

Naoya Yamashita (`conao3`, https://github.com/conao3) — long-time open-source maintainer across Emacs Lisp, Rust, Nix, Lean 4, and Clojure tooling (`cljsound`, `lean-leanfran`, `lean-leanassay`, `rust-cljember`).
