# `clj-agent-bench` Results

Empirical comparison of four Clojure coding-agent workflows (`bare`, `clojure-mcp`, `clojure-mcp-light`, `cljember`) across **96 uncontended Claude Code (`sonnet`) trials** (`--setting-sources "" --disable-slash-commands --strict-mcp-config`, zero host hooks, zero host MCP servers) on real open-source Clojure `deps.edn` repositories.

## 1. Benchmark Suite (16/16 Validated Across 6 Repositories)

Every task is extracted from a real 2025–2026 commit, materialized as a single-commit `git archive` snapshot (no future git history), and validated against hidden `eval_test.patch` plus full-suite non-regression (`base_fail` + `gold_pass` + `full_suite_pass`).

| Task ID | Repository | Scale | Category | Commit Date | Edited Source File(s) | Focused Cold (s) | Full Suite Cold (s) |
|---|---|---|---|---|---|---:|---:|
| `edamame-151` | `borkdude/edamame` | small | hard-multi-file-bugfix | 2026-08-10 | `impl/parser.cljc`, `impl/read_fn.cljc` | 6.25 | 7.34 |
| `edamame-163` | `borkdude/edamame` | small | feature | 2026-09-14 | `core.cljc`, `impl/parser.cljc` | 6.86 | 6.91 |
| `edamame-165` | `borkdude/edamame` | small | bugfix | 2026-12-07 | `impl/parser.cljc` | 6.61 | 6.35 |
| `fs-270` | `babashka/fs` | medium | bugfix | 2026-09-04 | `fs.cljc` | 2.63 | 3.08 |
| `fs-285` | `babashka/fs` | medium | bugfix | 2026-10-11 | `fs.cljc` | 2.49 | 2.99 |
| `honeysql-595` | `seancorfield/honeysql` | medium | feature | 2025-11-20 | `honey/sql.cljc` | 2.91 | 5.62 |
| `honeysql-618` | `seancorfield/honeysql` | medium | hard-bugfix | 2026-09-24 | `honey/sql.cljc` | 2.47 | 6.25 |
| `integrant-115` | `weavejester/integrant` | small | feature | 2025-10-02 | `integrant/core.cljc` | 1.70 | 1.70 |
| `tools-cli-107` | `clojure/tools.cli` | small | feature | 2026-03-06 | `clojure/tools/cli.cljc` | 1.77 | 2.10 |
| `malli-1325` | `metosin/malli` | large | multi-ns-bugfix | 2026-11-02 | `malli/transform.cljc` | 8.98 | 29.91 |
| `malli-1327` | `metosin/malli` | large | feature | 2026-11-16 | `malli/experimental/time.cljc` | 7.84 | 29.99 |
| `malli-1328` | `metosin/malli` | large | multi-ns-bugfix | 2026-11-16 | `malli/core.cljc`, `malli/dev/pretty.cljc` | 14.49 | 31.71 |
| `malli-1333` | `metosin/malli` | large | refactor | 2026-11-30 | `malli/clj_kondo.cljc` | 8.18 | 30.74 |
| `malli-1344` | `metosin/malli` | large | refactor | 2026-12-07 | `malli/experimental/describe.cljc` | 8.11 | 29.65 |
| `malli-transform-infer` | `metosin/malli` | large | hard-refactor | 2025-05-15 | `malli/transform.cljc` | 9.18 | 23.39 |
| `malli-validate` | `metosin/malli` | large | hard-feature | 2026-01-16 | `malli/experimental/validate.cljc` | 8.75 | 27.04 |

## 2. Direct Verification Latency (`metosin/malli`)

### 2.1 Single-Namespace Edit (`src/malli/experimental/describe.cljc`, JDK 21, Clojure 1.12.7)

| Workflow | Elapsed | Cold JVMs | Scope |
|---|---:|---:|---|
| `clojure -M:test -m kaocha.runner` (full suite) | **29,650 ms** (29.7 s) | 1 per run | Full test suite |
| `clojure -M:test -m kaocha.runner --focus malli.experimental.describe-test` | **8,110 ms** (8.1 s) | 1 per run | 1 focused namespace |
| `cljember repl warm-up --quiet` (non-blocking `SessionStart` hook) | **3–12 ms** | 1 async | Spawns background nREPL while agent reads files |
| `cljember test run-changed --output table` (2nd edit, warm) | **1,241 ms** (1.2 s) | 0 | Reload (499 ms) + test (101 ms) + `clj-kondo` (276 ms) |
| `cljember test run-changed --output table` (3rd edit, warm JIT) | **575 ms** (0.6 s) | 0 | Reload (184 ms) + test (59 ms) + `clj-kondo` (103 ms) |

Warm JIT verification is **51.6× faster** than cold full-suite `kaocha.runner` and **14.1× faster** than a single cold focused namespace run. In live `malli-validate` agent runs with `SessionStart` warm-up enabled, `cljember test run-namespaces` completed in **159 ms** vs **9,878 ms** for `kaocha.runner --focus` (**62× faster**).

### 2.2 Wide Fan-Out Edit (`src/malli/util.cljc`, 22 Affected Test Namespaces, 229 Tests)

| Mode | Full JIT (default) | C1 JIT (`CLJEMBER_FAST_BOOT=1`) |
|---|---:|---:|
| `cljember repl warm-up --quiet` (non-blocking) | **12 ms** | 7–12 ms |
| `cljember test run-changed --scope direct` (`malli.util-test`) | **7.0 s** | 8.1 s |
| All 22 affected namespaces, sequential | 22.3 s | 47.3 s |
| All 22 affected namespaces, direct-first + parallel (v0.2.0) | **13.9 s** | 38.7 s |

Parallel execution cuts wide fan-out test time by **1.6×** (`22.3 s` -> `13.9 s`), and `--scope direct` runs the direct counterpart suite in **7.0 s**. Notably, disabling C2 JIT (`-XX:TieredStopAtLevel=1`) did not improve JVM boot meaningfully (`1.6–2.9 s` vs `1.9 s`) while slowing `malli` test execution by **2.1–2.8×**, so `cljember` keeps Full JIT as default and exposes C1 only as an opt-in (`CLJEMBER_FAST_BOOT=1`).

## 3. Experiment A: Standard Test-Command Workflow (`core-k3`, 48 Uncontended Trials)

Four large / multi-namespace `metosin/malli` tasks (`malli-1325`, `malli-1328`, `malli-1333`, `malli-1344`) × `k = 3` repetitions per arm, executed **sequentially per arm** (`--jobs 2`, `--timeout 240`, `--prompt-hint full`). `bhauman/clojure-mcp` was pinned to commit `b74ffa7100aa2562cfff38b34a1fed5ad563a11b` via `-Srepro -Sdeps` (`:config-profile :repl :fallback-nrepl true`).

| Arm | Resolved | Med Wall (s) | IQR (s) | Med FG JVM (s) | Med CLI Wait (s) | Med Tokens | 1st-Turn In | Total JVM Starts | Paren Errors | Total Cost ($) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` | 12/12 (100%) | 63.2 | 10.0 | 45.8 | 0.0 | 97,033 | 22,294 | 22 | 0 | $1.010 |
| `clojure-mcp` | 12/12 (100%) | 49.4 | 30.5 | 13.8 | 0.0 | 128,261 | 22,701 | 21 | 0 | $1.168 |
| `clojure-mcp-light` | 12/12 (100%) | 29.9 | 21.9 | 14.7 | 0.0 | 111,648 | 22,567 | 17 | 1 | $0.832 |
| **`cljember`** | **12/12 (100%)** | **23.4** | **26.7** | **0.0** | **8.7** | **112,852** | **22,532** | **15** | **0** | **$0.866** |

- **2.70× faster** median wall time than `bare` (`23.4 s` vs `63.2 s`), **2.11× faster** than `clojure-mcp` (`49.4 s`), and **1.28× faster** than `clojure-mcp-light` (`29.9 s`, which invoked `clj-nrepl-eval` `0` times and fell back to focused cold `clojure`).
- **25.9% lower total API cost** than `clojure-mcp` (`$0.866` vs `$1.168`) and **14.3% lower cost** than `bare` (`$1.010`).

### 3.1 Per-Task Breakdown (`core-k3`, `k = 3` Medians)

| Task | Arm | Med Wall (s) | Trials (s) | Med FG JVM (s) | Med CLI Wait (s) | FG / BG JVMs | 3-Trial Cost ($) |
|---|---|---:|---|---:|---:|---:|---:|
| `malli-1325` | `bare` | 51.0 | 55.5, 51.0, 48.8 | 42.4 | 0.0 | 6 / 0 | $0.137 |
| | `clojure-mcp` | 68.8 | 68.8, 69.1, 40.2 | 37.8 | 0.0 | 3 / 3 | $0.182 |
| | `clojure-mcp-light` | 50.0 | 27.8, 52.6, 50.0 | 39.7 | 0.0 | 4 / 0 | $0.143 |
| | **`cljember`** | **45.2** | 45.5, 19.8, 45.2 | **0.0** | 35.0 | **0 / 3** | **$0.133** |
| `malli-1328` | `bare` | 66.2 | 66.2, 62.9, 67.3 | 48.4 | 0.0 | 6 / 0 | $0.251 |
| | `clojure-mcp` | 73.2 | 73.2, 73.3, 51.4 | 37.2 | 0.0 | 3 / 3 | $0.281 |
| | `clojure-mcp-light` | **19.9** | 19.9, 55.7, 18.8 | 5.9 | 0.0 | 3 / 0 | $0.197 |
| | `cljember`* | 62.4 | 62.4, 67.4, 47.4 | 18.0 | 11.3 | 3 / 3 | $0.267 |
| `malli-1333` | `bare` | 63.6 | 63.6, 62.5, 67.1 | 44.0 | 0.0 | 6 / 0 | $0.289 |
| | `clojure-mcp` | 48.1 | 37.5, 49.5, 48.1 | 11.0 | 0.0 | 2 / 3 | $0.331 |
| | `clojure-mcp-light` | 28.4 | 27.7, 28.4, 36.8 | 12.6 | 0.0 | 4 / 0 | $0.226 |
| | **`cljember`** | **20.9** | 21.8, 20.9, 19.9 | **0.0** | 6.7 | **0 / 3** | **$0.224** |
| `malli-1344` | `bare` | 67.2 | 61.9, 67.3, 67.2 | 47.3 | 0.0 | 4 / 0 | $0.333 |
| | `clojure-mcp` | 38.0 | 38.0, 35.3, 49.2 | 0.0 | 0.0 | 1 / 3 | $0.375 |
| | `clojure-mcp-light` | 31.4 | 26.6, 45.2, 31.4 | 12.7 | 0.0 | 6 / 0 | $0.266 |
| | **`cljember`** | **21.1** | 21.1, 25.0, 18.4 | **0.0** | 5.5 | **0 / 3** | **$0.243** |

*\*`malli-1328` note*: Editing `malli.core` (`defprotocol` + global instrumentation) initially hit `^:no-doc` / unloaded optional CLJS reload errors (fixed in `src/ns_graph.rs` and `src/runner.rs`); a post-fix `k = 3` re-run confirmed `reload ok` across all 60 namespaces (`3.8–4.0 s`) while surfacing 5 stateful `StackOverflowError` / instrumentation errors when running all 30 suites in one JVM, motivating Deliverable 1 in [`docs/clojurists-together-proposal.md`](../docs/clojurists-together-proposal.md).

## 4. Experiment B: Hard Multi-Iteration Tasks vs Fair Focused Baseline (`hard4-k3`, 48 Uncontended Trials)

To eliminate any full-suite strawman and test genuine multi-turn iteration (`6–15` turns, `59–247` source lines), we evaluated four harder tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, `edamame-151`) × `k = 3` repetitions per arm with **`--prompt-hint focused` on ALL 4 arms including `bare`** (so `bare` only runs focused single-namespace tests, not the full suite). The `cljember` arm used v0.2.0 with `--warmup-hook` (`SessionStart` `cljember repl warm-up --quiet`) and direct-first parallel tests.

### 4.1 Aggregate Comparison (12 Trials per Arm, Fair Focused Baseline)

| Arm | Resolved | Med Wall (s) | IQR (s) | Sum Wall (s) | Sum Exec (s) | Sum LLM (s) | % LLM | Total JVM Starts | Paren Err | Total Cost ($) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` (`focused`) | 12/12 (100%) | 87.1 | 22.6 | 1,003.5 | 200.5 | 803.0 | 80% | 32 | 4 | $3.349 |
| `clojure-mcp` | 12/12 (100%) | 97.9 | 36.9 | 1,187.4 | 179.3 | 1,008.1 | 85% | 27 | 9 | $3.535 |
| `clojure-mcp-light` | 12/12 (100%) | 89.5 | 39.3 | 1,029.8 | 284.4 | 745.4 | 72% | 31 | 7 | $3.121 |
| **`cljember` (v0.2.0)** | **12/12 (100%)** | **78.9** | **38.6** | **988.2** | **197.2** | **791.1** | **80%** | **21** | **6** | **$3.186** |

### 4.2 Per-Task Breakdown (`hard4-k3`, `k = 3` Medians)

| Task | Arm | Med Wall (s) | Trials (s) | Med Exec (s) | Med LLM (s) | Med Turns | FG / BG JVMs | 3-Trial Cost ($) |
|---|---|---:|---|---:|---:|---:|---:|---:|
| `malli-validate` | `bare` | 70.1 | 70.1, 65.5, 88.5 | 19.8 | 53.8 | 9.0 | 6 / 0 | $0.949 |
| (`hard-feature`) | `clojure-mcp` | 73.9 | 73.9, 72.5, 83.9 | 0.0 | 72.5 | 15.0 | 1 / 3 | $0.945 |
| | `clojure-mcp-light` | 58.1 | 55.9, 58.1, 59.8 | 10.9 | 47.6 | 9.0 | 3 / 0 | $0.787 |
| | **`cljember`** | **55.4** | 48.8, 55.4, 59.1 | 10.1 | **45.8** | 9.0 | 2 / 3 | **$0.723** |
| `malli-transform-infer` | `bare` | 92.2 | 92.2, 99.4, 69.7 | 28.4 | 63.8 | 6.0 | 12 / 0 | $0.695 |
| (`hard-refactor`, 247L) | `clojure-mcp` | 123.6 | 101.4, 125.3, 123.6 | 37.5 | 82.4 | 10.0 | 6 / 3 | $0.755 |
| | `clojure-mcp-light` | 96.9 | 105.2, 95.5, 96.9 | 34.0 | 64.3 | 8.0 | 4 / 2 | $0.709 |
| | **`cljember`** | **76.2** | 127.6, 67.9, 76.2 | **20.3** | **59.2** | 6.0 | **1 / 3** | **$0.623** |
| `honeysql-618` | `bare` | **86.0** | 88.2, 77.4, 86.0 | 12.1 | 71.9 | 7.0 | 7 / 0 | $0.774 |
| (`hard-bugfix`, 114L) | `clojure-mcp` | 93.4 | 115.6, 93.4, 81.0 | 10.0 | 83.5 | 12.0 | 5 / 3 | $0.763 |
| | `clojure-mcp-light` | 86.2 | 75.7, 86.2, 105.1 | 16.5 | 67.7 | 6.0 | 9 / 0 | **$0.673** |
| | `cljember` | 99.8 | 99.8, 95.1, 100.0 | 14.9 | 83.4 | 9.0 | 4 / 3 | $0.895 |
| `edamame-151` | `bare` | 93.7 | 100.3, 72.7, 93.7 | 11.7 | 83.3 | 7.0 | 7 / 0 | **$0.931** |
| (`hard-multi-file`, 81L) | `clojure-mcp` | 102.8 | 119.7, 94.3, 102.8 | 8.6 | 96.4 | 12.0 | 3 / 3 | $1.073 |
| | `clojure-mcp-light` | 92.7 | 79.1, 119.4, 92.7 | 23.0 | 69.7 | 9.0 | 12 / 1 | $0.953 |
| | **`cljember`** | **79.1** | 79.1, 78.6, 100.6 | 12.6 | 73.0 | 7.0 | **2 / 3** | $0.944 |

## 5. Key Empirical Findings

1. **Amdahl's Law governs hard tasks vs standard test loops**:
   - In standard repo test workflows (`core-k3`, where `bare` runs `kaocha.runner` and JVM waits account for **72%** of wall time), `cljember` delivers a **2.70× end-to-end speedup** (`63.2 s` -> `23.4 s`).
   - In hard multi-iteration tasks against a focused `--focus` baseline (`hard4-k3`), **80% of total wall time (`803 s` of `1,003.5 s`) is LLM generation & reasoning**, leaving only 20% in JVM execution. Even infinite execution speedup cannot exceed `1.25×` end-to-end by Amdahl's Law.
   - Under this tight ceiling, **`cljember` was the only REPL tool that beat `bare-focused` on both wall time (`78.9 s` vs `87.1 s`), total JVM starts (`21` vs `32`, -34%), and API cost (`$3.186` vs `$3.349`)**, winning 3 of 4 hard tasks (`malli-validate`: **21% faster / 24% cheaper**, `malli-transform-infer`: **17% faster / 10% cheaper**, `edamame-151`: **16% faster**).
2. **MCP turn amplification hurts on hard tasks (`clojure-mcp`)**:
   - On `hard4-k3`, `clojure-mcp` increased median turns from `6–9` to `10–15`, adding **+205 s** of extra LLM thinking time (`1,008 s` vs `803 s` `bare`) and making it both the **slowest** (`97.9 s`) and **most expensive** (`$3.535`) arm.
3. **Zero-config adoption gap (`clojure-mcp-light`)**:
   - Across `full12` (`0/12`), `core-k3` (`0/12`), and `hard4-k3` (`3/12` background starts), `clojure-mcp-light` was bypassed in **33 of 36 trials (92%)** when no nREPL was pre-started. By contrast, `cljember` warmed and attached automatically on **100%** of `hard4-k3` trials (`3–12 ms` non-blocking `SessionStart` hook).
4. **Full JIT beats C1 JIT (`-XX:TieredStopAtLevel=1`) on real Clojure suites**:
   - Direct `metosin/malli` measurements showed C1 JIT slowed parallel 22-ns tests by **2.8×** (`38.7 s` vs `13.9 s`) with negligible JVM boot difference (`1.6–2.9 s` vs `1.9 s`).
5. **Small-repo amortization boundary**:
   - On small single-edit repos where cold tests finish in `1.7–3.1 s` (`integrant-115`, `tools-cli-107`, `fs-270`, `fs-285`) or fast-cold `honeysql-618` (`2.47 s`), warm nREPL overhead does not pay off on single tasks; `cljember` pays off most on large repos (`malli`, `edamame`) and multi-edit / persistent sessions.
