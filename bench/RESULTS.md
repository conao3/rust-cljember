# `clj-agent-bench` Results

Empirical comparison of four Clojure coding-agent workflows (`bare`, `clojure-mcp`, `clojure-mcp-light`, `cljember`) on real open-source Clojure `deps.edn` repositories using isolated Claude Code (`sonnet`, `--setting-sources "" --disable-slash-commands --strict-mcp-config`, zero host hooks).

## 1. Benchmark Suite (12/12 Validated Across 6 Repositories)

Every task is extracted from a real 2025–2026 commit, materialized as a single-commit `git archive` snapshot (no future git history), and validated against hidden `eval_test.patch` plus full-suite non-regression (`base_fail` + `gold_pass` + `full_suite_pass`).

| Task ID | Repository | Scale | Category | Commit Date | Edited Source File(s) | Focused Cold (s) | Full Suite Cold (s) |
|---|---|---|---|---|---|---:|---:|
| `edamame-163` | `borkdude/edamame` | small | feature | 2026-09-14 | `core.cljc`, `impl/parser.cljc` | 6.86 | 6.91 |
| `edamame-165` | `borkdude/edamame` | small | bugfix | 2026-12-07 | `impl/parser.cljc` | 6.61 | 6.35 |
| `fs-270` | `babashka/fs` | medium | bugfix | 2026-09-04 | `fs.cljc` | 2.63 | 3.08 |
| `fs-285` | `babashka/fs` | medium | bugfix | 2026-10-11 | `fs.cljc` | 2.49 | 2.99 |
| `honeysql-595` | `seancorfield/honeysql` | medium | feature | 2025-11-20 | `honey/sql.cljc` | 2.91 | 5.62 |
| `integrant-115` | `weavejester/integrant` | small | feature | 2025-10-02 | `integrant/core.cljc` | 1.70 | 1.70 |
| `tools-cli-107` | `clojure/tools.cli` | small | feature | 2026-03-06 | `clojure/tools/cli.cljc` | 1.77 | 2.10 |
| `malli-1325` | `metosin/malli` | large | multi-ns-bugfix | 2026-11-02 | `malli/transform.cljc` | 8.98 | 29.91 |
| `malli-1327` | `metosin/malli` | large | feature | 2026-11-16 | `malli/experimental/time.cljc` | 7.84 | 29.99 |
| `malli-1328` | `metosin/malli` | large | multi-ns-bugfix | 2026-11-16 | `malli/core.cljc`, `malli/dev/pretty.cljc` | 14.49 | 31.71 |
| `malli-1333` | `metosin/malli` | large | refactor | 2026-11-30 | `malli/clj_kondo.cljc` | 8.18 | 30.74 |
| `malli-1344` | `metosin/malli` | large | refactor | 2026-12-07 | `malli/experimental/describe.cljc` | 8.11 | 29.65 |

## 2. Direct Verification Latency (`metosin/malli`)

Direct command timings after editing `src/malli/experimental/describe.cljc` (JDK 21, Clojure 1.12.7):

| Workflow | Elapsed | Cold JVMs | Scope |
|---|---:|---:|---|
| `clojure -M:test -m kaocha.runner` (full suite) | **29,650 ms** (29.7 s) | 1 per run | Full test suite |
| `clojure -M:test -m kaocha.runner --focus malli.experimental.describe-test` | **8,110 ms** (8.1 s) | 1 per run | 1 focused namespace |
| `cljember test run-changed --output table` (1st call, auto-spawn) | **14,596 ms** (14.6 s) | 1 once | Daemon boot + reload + affected tests + `clj-kondo` |
| `cljember test run-changed --output table` (2nd edit, warm) | **1,241 ms** (1.2 s) | 0 | Reload (499 ms) + test (101 ms) + `clj-kondo` (276 ms) |
| `cljember test run-changed --output table` (3rd edit, warm JIT) | **575 ms** (0.6 s) | 0 | Reload (184 ms) + test (59 ms) + `clj-kondo` (103 ms) |

Warm JIT verification is **51.6× faster** than cold full-suite `kaocha.runner` and **14.1× faster** than a single cold focused namespace run.

## 3. Primary 4-Arm Benchmark (`core-k3`: 48 Uncontended Trials)

Four large / multi-namespace `metosin/malli` tasks (`malli-1325`, `malli-1328`, `malli-1333`, `malli-1344`) × `k = 3` repetitions per arm, executed **sequentially per arm** (`--jobs 2`, `--timeout 240`) to eliminate cross-arm CPU contention.

All three REPL-assisted arms (`clojure-mcp`, `clojure-mcp-light`, `cljember`) received symmetric verification guidance stating that once affected tests pass in the live REPL, re-running the cold full-suite command is unnecessary. `bhauman/clojure-mcp` was pinned to commit `b74ffa7100aa2562cfff38b34a1fed5ad563a11b` via `-Srepro -Sdeps` with `:config-profile :repl :fallback-nrepl true`.

### 3.1 Aggregate Comparison (12 Trials per Arm)

| Arm | Resolved | Med Wall (s) | IQR (s) | Med FG JVM (s) | Med CLI Wait (s) | Med Tokens | 1st-Turn In | Total JVM Starts | Paren Errors | Total Cost ($) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` | 12/12 (100%) | 63.2 | 10.0 | 45.8 | 0.0 | 97,033 | 22,294 | 22 | 0 | $1.010 |
| `clojure-mcp` | 12/12 (100%) | 49.4 | 30.5 | 13.8 | 0.0 | 128,261 | 22,701 | 21 | 0 | $1.168 |
| `clojure-mcp-light` | 12/12 (100%) | 29.9 | 21.9 | 14.7 | 0.0 | 111,648 | 22,567 | 17 | 1 | $0.832 |
| **`cljember`** | **12/12 (100%)** | **23.4** | **26.7** | **0.0** | **8.7** | **112,852** | **22,532** | **15** | **0** | **$0.866** |

Headline deltas for `cljember`:
- **2.70× faster** median wall time than `bare` (`23.4 s` vs `63.2 s`), **2.11× faster** than `clojure-mcp` (`49.4 s`), and **1.28× faster** than `clojure-mcp-light` (`29.9 s`).
- **0.0 s median foreground JVM wait** (vs `45.8 s` `bare`, `13.8 s` `clojure-mcp`, `14.7 s` `clojure-mcp-light`) and the **lowest total JVM start count** (`15` vs `22`/`21`/`17`).
- **25.9% lower total API cost** than `clojure-mcp` (`$0.866` vs `$1.168`), **14.3% lower cost** than `bare` (`$1.010`), and **12.0% fewer median total tokens** than `clojure-mcp` (`112,852` vs `128,261`).

### 3.2 Per-Task Breakdown (`k = 3` Medians)

| Task | Arm | Med Wall (s) | Trials (s) | Med FG JVM (s) | Med CLI Wait (s) | FG / BG JVMs | REPL Calls (MCP / `clj-nrepl-eval` / `cljember`) | 3-Trial Cost ($) |
|---|---|---:|---|---:|---:|---:|---|---:|
| `malli-1325` | `bare` | 51.0 | 55.5, 51.0, 48.8 | 42.4 | 0.0 | 6 / 0 | 0 / 0 / 0 | $0.137 |
| (`malli.transform`) | `clojure-mcp` | 68.8 | 68.8, 69.1, 40.2 | 37.8 | 0.0 | 3 / 3 | 3 / 0 / 0 | $0.182 |
| | `clojure-mcp-light` | 50.0 | 27.8, 52.6, 50.0 | 39.7 | 0.0 | 4 / 0 | 0 / 0 / 0 | $0.143 |
| | **`cljember`** | **45.2** | 45.5, 19.8, 45.2 | **0.0** | 35.0 | **0 / 3** | 0 / 0 / 5 | **$0.133** |
| `malli-1328` | `bare` | 66.2 | 66.2, 62.9, 67.3 | 48.4 | 0.0 | 6 / 0 | 0 / 0 / 0 | $0.251 |
| (`malli.core` + `pretty`) | `clojure-mcp` | 73.2 | 73.2, 73.3, 51.4 | 37.2 | 0.0 | 3 / 3 | 4 / 0 / 0 | $0.281 |
| | `clojure-mcp-light` | **19.9** | 19.9, 55.7, 18.8 | 5.9 | 0.0 | 3 / 0 | 0 / 0 / 0 | $0.197 |
| | `cljember`* | 62.4 | 62.4, 67.4, 47.4 | 18.0 | 11.3 | 3 / 3 | 0 / 0 / 12 | $0.267 |
| `malli-1333` | `bare` | 63.6 | 63.6, 62.5, 67.1 | 44.0 | 0.0 | 6 / 0 | 0 / 0 / 0 | $0.289 |
| (`malli.clj-kondo`) | `clojure-mcp` | 48.1 | 37.5, 49.5, 48.1 | 11.0 | 0.0 | 2 / 3 | 3 / 0 / 0 | $0.331 |
| | `clojure-mcp-light` | 28.4 | 27.7, 28.4, 36.8 | 12.6 | 0.0 | 4 / 0 | 0 / 0 / 0 | $0.226 |
| | **`cljember`** | **20.9** | 21.8, 20.9, 19.9 | **0.0** | 6.7 | **0 / 3** | 0 / 0 / 4 | **$0.224** |
| `malli-1344` | `bare` | 67.2 | 61.9, 67.3, 67.2 | 47.3 | 0.0 | 4 / 0 | 0 / 0 / 0 | $0.333 |
| (`malli.experimental.describe`) | `clojure-mcp` | 38.0 | 38.0, 35.3, 49.2 | 0.0 | 0.0 | 1 / 3 | 7 / 0 / 0 | $0.375 |
| | `clojure-mcp-light` | 31.4 | 26.6, 45.2, 31.4 | 12.7 | 0.0 | 6 / 0 | 0 / 0 / 0 | $0.266 |
| | **`cljember`** | **21.1** | 21.1, 25.0, 18.4 | **0.0** | 5.5 | **0 / 3** | 0 / 0 / 4 | **$0.243** |

*\*`malli-1328` trace findings & post-fix verification*:
- During `core-k3`, editing `malli.core` put `^:no-doc malli.dev.cljs-kondo-preload` into the reverse closure; `cljember` initially retained the `^:no-doc` metadata prefix on `ns_name` and attempted `(require ... :reload)` on unloaded optional CLJS namespaces lacking `cljs.*` on the `:test` classpath, causing `COMPILE_ERROR` and a fallback `clojure -M:test -m kaocha.runner` call on all 3 trials.
- Both reload bugs were fixed in `src/ns_graph.rs` and `src/runner.rs` (with live-nREPL regression tests in `tests/integration.rs`). Re-running `malli-1328` (`k = 3`, `core-k3-cljember-malli1328-fixed`, `3/3` resolved) confirmed `reload ok` across all 60 namespaces in `3.8–4.0 s` and executed all 30 reverse-dependent test namespaces (`244` tests, `18,694` passing assertions), while surfacing 5 stateful `StackOverflowError` / global-instrumentation errors when reloading `malli.core`'s `defprotocol`s in-process alongside all 30 test suites (including suites filtered by `tests.edn`). Handling Kaocha `tests.edn` filters and stateful root-hub reload isolation cleanly is intentionally scoped into Deliverable 1 of the [Clojurists Together proposal](../docs/clojurists-together-proposal.md).

## 4. Exploratory Full-12 Sweep (`full12`: 1 Trial × All 12 Tasks)

Prior to `core-k3`, all 12 tasks across all 6 repositories were executed across the 4 arms (`full12-*`). Two methodological caveats apply to this exploratory sweep:
1. `full12-bare` and `full12-cljember` were run concurrently (`--jobs 3` each = up to 6 concurrent JVMs), inflating JVM wall time and causing `malli-1327` to hit the 240 s timeout in both runs (their patches still passed evaluation).
2. `full12-clojure-mcp` ran before the symmetric prompt update; because Claude Code defers MCP tools behind `ToolSearch`, the agent invoked `0` MCP tool calls in `full12-clojure-mcp` (resolved in `core-k3`, where `clojure-mcp` actively called `mcp__clojure-mcp__clojure_eval` across all 4 tasks).

| Run | Arm | Resolved | Med Wall (s) | IQR (s) | Med FG JVM (s) | Med CLI Wait (s) | Med Tokens | 1st-Turn In | JVM Starts | Paren Errors | Cost ($) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `full12-bare` | `bare` (contended) | 12/12 (100%) | 59.4 | 95.9 | 26.9 | 0.0 | 114,069 | 22,306 | 20 | 2 | $1.201 |
| `full12-clojure-mcp` | `clojure-mcp` | 12/12 (100%) | 70.8 | 46.8 | 22.7 | 0.0 | 124,685 | 22,680 | 44 | 1 | $1.439 |
| `full12-clojure-mcp-light` | `clojure-mcp-light` | 12/12 (100%) | 42.3 | 35.5 | 14.0 | 0.0 | 134,920 | 22,554 | 19 | 4 | $1.396 |
| `full12-cljember` | `harness` (contended) | 12/12 (100%) | 88.7 | 98.6 | 45.0 | 14.1 | 130,810 | 22,493 | 23 | 2 | $1.188 |

## 5. Key Empirical Findings

1. **Zero-config adoption gap (`clojure-mcp-light`: 0/24 trials)**:
   Across all 12 tasks in `full12` and all 12 trials in `core-k3`, the agent invoked `clj-nrepl-eval` **0 times** when no nREPL was pre-started—even when the prompt included the exact `clojure -Sdeps ... -m nrepl.cmdline` launch command. Instead, on `core-k3`, `clojure-mcp-light` bypassed nREPL entirely and ran single cold focused `clojure -M:test` checks (`17` cold foreground JVMs). By contrast, `cljember` was invoked automatically on every `core-k3` trial (`25` calls across 12 trials) with zero manual setup.
2. **MCP schema & multi-JVM overhead (`clojure-mcp`)**:
   In `core-k3`, `clojure-mcp` actively used `mcp__clojure-mcp__clojure_eval` and cut median wall time from `63.2 s` (`bare`) to `49.4 s`. However, it still incurred the highest 1st-turn prompt overhead (`22,701` tokens vs `22,294` `bare` and `22,532` `cljember`), extra `ToolSearch` turns, `21` total JVM starts (MCP JVM + fallback nREPL + foreground fallbacks on `malli-1325`/`malli-1328`), and the highest total cost (`$1.168`, **+34.9%** over `cljember`).
3. **Selective reverse-closure payoff vs small-repo amortization**:
   - On leaf and mid-layer namespaces in large repos (`malli-1333`, `malli-1344`), `cljember` ran **3.0×–3.2× faster** than `bare` (`20.9 s` / `21.1 s` vs `63.6 s` / `67.2 s`) with `0` foreground JVM runs and lower API cost.
   - On small single-edit repos where cold full-suite execution is already `1.7–3.1 s` (`integrant-115`, `tools-cli-107`, `fs-270`, `fs-285`), booting a managed nREPL for a single check does not amortize; `cljember` is most valuable on medium/large repos (`malli`, `honeysql`, `edamame`) and multi-turn edit-test loops.
4. **Paren errors are rare on frontier models**:
   Across all 48 `core-k3` trials, only **1** parenthesis error occurred (`core-k3-clojure-mcp-light` `malli-1333#t3`), and `0` in `bare`, `clojure-mcp`, and `cljember`. Cold JVM startup and redundant full-suite test waits—not delimiter balancing—are the primary bottleneck.
5. **Benchmark-driven bug discovery**:
   Running `cljember` inside `clj-agent-bench` directly uncovered three real-world Clojure edge cases that synthetic tests missed:
   - `*print-length*`/`*print-level*` corrupting `pr-str` assertions inside `malli.clj-kondo-test` (`malli-1333`).
   - Single-form `(do ...)` failing sequential `(require '[m :as m]) (m/foo)` calls in `repl eval-code` (`malli-1325`).
   - Metadata-annotated `ns` symbols (`^:no-doc`, `^:deprecated`) and unloaded optional CLJS namespaces failing `:reload` on `malli.core` reverse closures (`malli-1328`).
