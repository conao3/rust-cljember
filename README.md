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

<p align="center">
  <a href="#quick-start">Quick Start</a> |
  <a href="#architecture">Architecture</a> |
  <a href="#agent-setup">Agent Setup</a> |
  <a href="#benchmarks">Benchmarks</a> |
  <a href="#install">Install</a> |
  <a href="docs/reference.md">Reference</a>
</p>

<p align="center">
  Read the write-up: <a href="https://s.conao3.com/blog/2026/f5300d">English</a> | <a href="https://s.conao3.com/blog/2026/002908">Japanese</a>
</p>

# cljember

CLI coding agents (Claude Code, Codex, Gemini CLI) lose minutes on Clojure repositories to cold JVM startups (29.7 s for `metosin/malli`'s full suite, 8.1 s even for a single focused namespace) and waste tokens reading multi-thousand-line namespaces. `cljember` is a single zero-config Rust binary with **0 MCP schema tokens**: it keeps a background project nREPL warm, reloads changed namespaces in Lean-verified topological order, runs affected tests in parallel, and lints with `clj-kondo` in ~575 ms.

## Quick Start

Install a prebuilt binary (or run via Nix) and verify changed namespaces from anywhere inside a Clojure project (`deps.edn`, `project.clj`, or `bb.edn`):

```sh
nix run github:conao3/rust-cljember -- test run-changed --output table
```

### Before and After (`metosin/malli`, JDK 21, Clojure 1.12.7)

**Before** (cold JVM on every edit):

```text
$ clojure -M:test -m kaocha.runner --focus malli.experimental.describe-test
[(.........................)]
1 tests, 25 assertions, 0 failures.
# 8,110 ms elapsed (29,650 ms for the full suite)
```

**After** (warm `cljember` after editing `src/malli/experimental/describe.cljc`):

```text
STATUS: OK
Session: managed nREPL :42825 (aliases: :test, warm, 0 cold starts) | Changed: 1 ns | Reloaded: 2 ns | Tests: 1 ns (1 test, 25 pass, 0 fail, 0 error) | 571 ms
Check      Status  DurationMs  Summary
reload     ok      184         malli.experimental.describe, malli.experimental.describe-test
test       ok      59          1 test, 25 pass, 0 fail, 0 error
clj-kondo  ok      103         0 errors, 0 warnings
```

At **575 ms** warm JIT median, `cljember test run-changed` is **51.6x faster** than a cold full suite and **14.1x faster** than a focused cold run.

## Architecture

<p align="center">
  <img src="docs/assets/architecture.svg" alt="cljember Architecture: Zero-JVM Code Search and Warm nREPL Verification" width="960">
</p>

Agents use a compact 3-command surface:

1. **Explore (no JVM)**: `cljember code slice --query "<terms>" [--symbols 'ns/fn'] [--ns <ns>] --output text` returns a 1-hop call graph, `:kw` dataflow, `L<line>:` windowed excerpts, and related `deftest`s within a 10 KB budget (~110 ms).
2. **Eval (warm nREPL)**: `cljember repl eval-code --code '<expr>' --output table` reloads changed namespaces in dependency order and evaluates code on the warm JVM.
3. **Verify (warm nREPL)**: `cljember test run-changed --output table` or `cljember test run-namespaces --namespaces <ns> --output table` reloads changed namespaces, runs affected tests in parallel (with serial retry on contention), inlines failing `deftest` bodies, and runs `clj-kondo`.

The reverse-closure and topological reload planner in [`src/planner.rs`](src/planner.rs) is proved in Lean 4, generated into Rust via [leanfran](https://github.com/conao3/lean-leanfran), and audited with [leanassay](https://github.com/conao3/lean-leanassay) (21/21 mutants killed, 0 holes).

## Agent Setup

Merge all 3 Claude Code hooks (`SessionStart` warm-up, `PreToolUse` cold-JVM guard, `PostToolUse` Tree-sitter delimiter check) into `.claude/settings.json` in one command:

```sh
cljember agent init-config --target claude --write --output table
```

Pass `--target codex` or `--target gemini` for Codex or Gemini CLI instructions.

## Benchmarks

Evaluated with Claude Code Sonnet via [`clj-agent-bench`](bench/README.md) on real Clojure repos (`metosin/malli`, `honeysql`, `edamame`, `babashka/sci`, `clj-kondo`):

<p align="center">
  <img src="docs/assets/bench-iter.svg" alt="4-Turn Human-Review Session Time per Stage" width="960">
</p>

- **4-turn human-review iteration (`malli.experimental.validate`)**: **6.6x faster execution** (`82.8 s` -> `12.5 s`), **117.4 s saved per session**, **3/3** hidden-suite pass rate vs **0/3** bare, and **0** foreground JVMs (`0` vs `29`).
- **4 hard tasks (12 trials/arm)**: Fastest and lowest-cost at `effort: high` (`76.9 s`, `$2.8`); at `--effort low`, keeps **12/12** resolution while cutting wall time **1.8x** (`49.5 s`) and cost **-35.5%** (`$2.2`) vs bare high.
- **Large multi-file commits (`sci`, `clj-kondo`)**: **2.8x to 5.8x** faster execution with 0 foreground JVMs.

Full tables and charts are in [docs/benchmarks.md](docs/benchmarks.md) and [`bench/RESULTS.md`](bench/RESULTS.md).

## Install

Requires only your project's `clojure` CLI and JVM (plus optional `clj-kondo`).

```sh
# GitHub Releases (Linux x86_64/aarch64, macOS x86_64/aarch64)
curl -fsSL   https://github.com/conao3/rust-cljember/releases/latest/download/cljember-x86_64-unknown-linux-gnu.tar.gz   | tar -xz -C ~/.local/bin

# Nix flakes
nix profile add github:conao3/rust-cljember

# Cargo from Git (uses checked-in generated Rust sources)
LEANFRAN_OFFLINE=1 cargo install --git https://github.com/conao3/rust-cljember --locked
```

## Documentation

- [Reference](docs/reference.md): Claude Code hook JSON, `.cljember.edn` config, Kaocha suite selection, `.nrepl-port` piggybacking, `:local/root` multi-module workspaces, full CLI & status/exit codes, verified planner, and limits.
- [Benchmarks](docs/benchmarks.md): full 4-turn, 4-arm effort Pareto, and multi-file benchmark breakdowns.

## Development

```sh
nix develop --command make check
nix develop -c env -u NIX_BUILD_TOP CARGO_BUILD_JOBS=4 cargo test --locked -- --test-threads=2
nix develop --command make audit
```

## License

Apache-2.0. See [LICENSE](LICENSE).
