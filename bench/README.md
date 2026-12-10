# clj-agent-bench

Reproducible benchmark harness for evaluating Clojure AI coding-agent workflows and harnesses on real open-source Clojure repositories.

See [`RESULTS.md`](RESULTS.md) for the full 4-arm empirical results (**96 uncontended `k = 3` trials** across standard `metosin/malli` tasks and hard multi-iteration tasks across `malli`, `honeysql`, and `edamame`).

## Problem

Evaluating Clojure AI tools (MCP servers, REPL CLIs, hooks) by ad-hoc demos or self-report obscures what actually affects agent speed, token cost, and solve rate. Standard coding benchmarks (SWE-bench, Multi-SWE-bench, Aider Polyglot) do not cover Clojure `deps.edn` repositories or measure Clojure-specific bottlenecks such as cold JVM startups and full-suite test waits.

## Design

- **Real, low-contamination Clojure tasks**: 16 validated tasks extracted from 2025–2026 commits across 6 active `deps.edn` repositories (`borkdude/edamame`, `babashka/fs`, `clojure/tools.cli`, `seancorfield/honeysql`, `weavejester/integrant`, `metosin/malli`) spanning small, medium, and large codebases and bugfix/feature/refactor/multi-ns/hard categories.
- **Anti-contamination snapshots & host isolation**:
  - Each run materializes `base_commit` via `git archive` into a fresh single-commit repository so future git history cannot leak.
  - `claude` runs uniformly with `--setting-sources "" --disable-slash-commands --strict-mcp-config` across all 4 arms (0 host hooks, 0 host `CLAUDE.md`/`AGENTS.md`, 0 host slash commands). `codex exec` runs with `--ignore-user-config` and explicit `-c mcp_servers...` for the `clojure-mcp` arm.
  - `bhauman/clojure-mcp` is pinned via isolated `-Srepro -Sdeps` (`:replace-deps`, git SHA `b74ffa71...`), removing dependence on host `~/.clojure/tools/` and target repo Clojure versions.
- **Hidden evaluation + full-suite non-regression**: After the agent finishes, agent edits to test files are reverted, the task's `eval_test.patch` is applied, and **both** the focused `test_cmd` and the repository `full_test_cmd` must exit `0` for `resolved: true`.
- **Fair ground-truth telemetry & process cleanup**:
  - Transparent PATH shims wrap `clojure`, `clj`, direct `java`, Babashka `bb` (only when `bb --version` is Babashka), `clj-nrepl-eval`, and the harness CLI, logging start/exit timestamps, `pid`/`ppid`, and `argv` to `cmd_events.jsonl`.
  - Foreground blocking JVM wait (`blocking_jvm_wait_ms`), harness CLI blocking wait (`harness_cli_wait_ms`, including 1st-call daemon startup), and long-lived MCP/daemon lifetimes (`daemon_lifetime_ms`) are tracked separately.
  - Managed daemons and any background JVMs referencing the temp workspace are terminated in a `finally:` block before workspace cleanup.

## Experimental Arms

| Arm | Setup | What it isolates |
|---|---|---|
| `bare` | Plain CLI agent, empty MCP config, built-in tools only | Baseline (cold `clojure` per run) |
| `clojure-mcp` | Pinned `bhauman/clojure-mcp` (`:repl` + `:fallback-nrepl true`) | Live nREPL via MCP + MCP schema overhead |
| `clojure-mcp-light` | `bhauman/clojure-mcp-light` (`clj-nrepl-eval` + `clj-paren-repair`) | Live nREPL via Babashka CLI, manual server management |
| `harness` | `cljember` Rust CLI (auto-managed nREPL + `test run-changed` + `clj-kondo`) | Zero-config persistent nREPL + selective reload/test + 0 MCP schema tokens |

## Tasks (16/16 Validated: `base_fail` + `gold_pass` + `full_suite_pass`)

| ID | Repo | Scale | Category | Commit Date | Focused Cold (s) | Full Suite Cold (s) |
|---|---|---|---|---|---:|---:|
| `edamame-151` | `borkdude/edamame` | small | hard-multi-file-bugfix | 2026-08-10 | 6.25 | 7.34 |
| `edamame-165` | `borkdude/edamame` | small | bugfix | 2026-12-07 | 6.61 | 6.35 |
| `edamame-163` | `borkdude/edamame` | small | feature | 2026-09-14 | 6.86 | 6.91 |
| `fs-285` | `babashka/fs` | medium | bugfix | 2026-10-11 | 2.49 | 2.99 |
| `fs-270` | `babashka/fs` | medium | bugfix | 2026-09-04 | 2.63 | 3.08 |
| `tools-cli-107` | `clojure/tools.cli` | small | feature | 2026-03-06 | 1.77 | 2.10 |
| `integrant-115` | `weavejester/integrant` | small | feature | 2025-10-02 | 1.70 | 1.70 |
| `honeysql-595` | `seancorfield/honeysql` | medium | feature | 2025-11-20 | 2.91 | 5.62 |
| `honeysql-618` | `seancorfield/honeysql` | medium | hard-bugfix | 2026-09-24 | 2.47 | 6.25 |
| `malli-1325` | `metosin/malli` | large | multi-ns-bugfix | 2026-11-02 | 8.98 | 29.91 |
| `malli-1327` | `metosin/malli` | large | feature | 2026-11-16 | 7.84 | 29.99 |
| `malli-1328` | `metosin/malli` | large | multi-ns-bugfix | 2026-11-16 | 14.49 | 31.71 |
| `malli-1333` | `metosin/malli` | large | refactor | 2026-11-30 | 8.18 | 30.74 |
| `malli-1344` | `metosin/malli` | large | refactor | 2026-12-07 | 8.11 | 29.65 |
| `malli-transform-infer` | `metosin/malli` | large | hard-refactor | 2025-05-15 | 9.18 | 23.39 |
| `malli-validate` | `metosin/malli` | large | hard-feature | 2026-01-16 | 8.75 | 27.04 |

## Usage

```sh
# 1. Mirror upstream repos and resolve clojure binary
python3 bench.py setup

# 2. Verify fail-to-pass on base and pass on gold + full suite for all 12 tasks
python3 bench.py validate --measure-full-suite

# 3. Run an arm with bounded concurrency and k=3 repetitions
python3 bench.py run --arm harness --agent claude --model sonnet \
  --tasks malli-1325,malli-1328,malli-1333,malli-1344 \
  --repetitions 3 --jobs 2 --harness-bin ../result/bin/cljember

# 4. Compare arms (median wall time, IQR, FG JVM wait, CLI wait, tokens, cost)
python3 bench.py report results/<run-a> results/<run-b>
```
