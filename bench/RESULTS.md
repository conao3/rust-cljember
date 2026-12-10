# `clj-agent-bench` Results

Empirical comparison of four Clojure coding-agent workflows (`bare`, `clojure-mcp`, `clojure-mcp-light`, `cljember`) across **138 uncontended Claude Code (`sonnet`) runs** (`--setting-sources "" --disable-slash-commands --strict-mcp-config`, zero host hooks, zero host MCP servers) on real open-source Clojure `deps.edn` repositories (`core-k3` 48t, `hard4-k3` 48t, `iter-malli-validate` 24 human turns across 6 sessions, `deep3-k3` 18t).

## 1. Benchmark Suite (19/19 Validated Across 8 Repositories)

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
| `sci-1146` | `babashka/sci` | large (43 ns) | deep-multi-file-compiler | 2026-11-23 | `analyzer`, `deftype`, `records`, `reify`, `utils` (5 files) | 4.44 | 5.60 |
| `kondo-3070` | `clj-kondo/clj-kondo` | xlarge (92 ns) | deep-multi-file-linter | 2026-11-27 | `core`, `analyzer`, `usages`, `config`, `linters`, `utils` (6 files) | 7.98 | 22.90 |
| `kondo-3080` | `clj-kondo/clj-kondo` | xlarge (92 ns) | deep-type-inference | 2026-12-07 | `impl/cache.clj`, `impl/types.clj` (`+154/-40`) | 11.47 | 12.20 |

## 2. Direct Verification Latency (`metosin/malli`)

### 2.1 Single-Namespace Edit (`src/malli/experimental/describe.cljc`, JDK 21, Clojure 1.12.7)

| Workflow | Elapsed | Cold JVMs | Scope |
|---|---:|---:|---|
| `clojure -M:test -m kaocha.runner` (full suite) | **29,650 ms** (29.7 s) | 1 per run | Full test suite |
| `clojure -M:test -m kaocha.runner --focus malli.experimental.describe-test` | **8,110 ms** (8.1 s) | 1 per run | 1 focused namespace |
| `cljember repl warm-up --context` (first run / cached) | **68–87 ms / 6–8 ms** | 1 async | Parallel project map (`SessionStart`) + async nREPL + hub preload |
| `cljember code search --query explain` / `code outline --ns malli.core` (3,154L) | **64 ms / 27 ms** | 0 | Zero-JVM Tree-sitter search / outline |
| `cljember code show-def --depth 1` / `--with-tests` | **62 ms / 89 ms** | 0 | Exact S-expr + 1-hop callees + matching `deftest`s |
| `cljember test run-namespaces --vars` (single `deftest`, warm) | **~1,000 ms** (1.0 s) | 0 | Single var via `clojure.test/test-vars` |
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

To eliminate any full-suite strawman and test genuine multi-turn iteration (`4–15` turns, `59–247` source lines), we evaluated four harder tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, `edamame-151`) × `k = 3` repetitions per arm with **`--prompt-hint focused` on ALL 4 arms including `bare`** (so `bare` only runs focused single-namespace tests, not the full suite). The `cljember` v0.4.0 arm runs `SessionStart` `repl warm-up --context` (parallel repo map + async nREPL + hub-namespace preload), zero-JVM Tree-sitter `code search` / `outline` / `show-def --depth 1` / `find-refs` / `replace-def`, smart direct-first tests with failing `deftest` source inlining, `PreToolUse` `agent hook-pre-bash`, and `PostToolUse` `agent hook-post-edit`.

### 4.1 Aggregate Comparison (12 Trials per Arm, Fair Focused Baseline)

| Arm | Resolved | Med Wall (s) | Mean Wall (s) | Mean Exec (s) | Mean LLM (s) | Sum Wall (12t, s) | Mean Turns | Mean Out Tok | FG / Total JVMs | Paren Err | 12-Trial Cost ($) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` (`focused`) | 12/12 (100%) | 87.1 | 83.6 | 16.7 | 66.9 | 1,003.5 | 7.4 | 9,298 | 32 / 32 | 4 | $3.349 |
| `clojure-mcp` | 12/12 (100%) | 97.9 | 99.0 | 14.9 | 84.0 | 1,187.4 | 12.4 | 9,723 | 15 / 27 | 9 | $3.535 |
| `clojure-mcp-light` | 12/12 (100%) | 89.5 | 85.8 | 23.7 | 62.1 | 1,029.8 | 8.0 | 8,749 | 28 / 31 | 7 | $3.121 |
| **`cljember` (v0.4.0)** | **12/12 (100%)** | **67.9** | **65.6** | **8.6** | **57.0** | **787.2** | **7.1** | **7,932** | **0 / 12** | **5** | **$3.067** |
| *Theoretical lower bound (0 s exec, ~139 tok/s)* | *—* | *—* | *~57.0* | *0.0* | *~57.0* | *~684* | *—* | *~7,900* | *—* | *—* | *—* |

*(Per-trial numbers are averages across 12 trials. Measured against the reducible gap above the `~57.0 s`/trial LLM decode floor — `83.6 s - 57.0 s = 26.6 s`/trial, or `319.7 s` across 12 trials — `cljember` v0.4.0 removes **67.7%** of all theoretically reducible time; on `malli-validate`, execution drops from `18.7 s` to `0.9 s`/trial = **95.4%** removed. Reference: `cljember` v0.3.0 recorded `63.1 s` median, `66.6 s` mean, `9.8 s` mean exec, `56.8 s` mean LLM, `0 / 12` JVMs, `$2.774` cost.)*

### 4.2 Per-Task Breakdown (`hard4-k3`, `k = 3` Medians)

| Task | Arm | Med Wall (s) | Trials (s) | Med Exec (s) | Med LLM (s) | Med Turns | FG / BG JVMs | 3-Trial Cost ($) |
|---|---|---:|---|---:|---:|---:|---:|---:|
| `malli-validate` | `bare` | 70.1 | 70.1, 65.5, 88.5 | 19.8 | 53.8 | 9.0 | 6 / 0 | $0.949 |
| (`hard-feature`) | `clojure-mcp` | 73.9 | 73.9, 72.5, 83.9 | 0.0 | 72.5 | 15.0 | 1 / 3 | $0.945 |
| | `clojure-mcp-light` | 58.1 | 55.9, 58.1, 59.8 | 10.9 | 47.6 | 9.0 | 3 / 0 | $0.787 |
| | **`cljember` v0.4.0** | **44.8** | 46.2, 42.1, 44.8 | **0.8** | **44.1** | 9.0 | **0 / 3** | **$0.676** |
| `malli-transform-infer` | `bare` | 92.2 | 92.2, 99.4, 69.7 | 28.4 | 63.8 | 6.0 | 12 / 0 | $0.695 |
| (`hard-refactor`, 247L) | `clojure-mcp` | 123.6 | 101.4, 125.3, 123.6 | 37.5 | 82.4 | 10.0 | 6 / 3 | $0.755 |
| | `clojure-mcp-light` | 96.9 | 105.2, 95.5, 96.9 | 34.0 | 64.3 | 8.0 | 4 / 2 | $0.709 |
| | **`cljember` v0.4.0** | **78.8** | 52.8, 78.8, 86.8 | **18.4** | **60.4** | **5.0** | **0 / 3** | **$0.669** |
| `honeysql-618` | `bare` | 86.0 | 88.2, 77.4, 86.0 | 12.1 | 71.9 | 7.0 | 7 / 0 | $0.774 |
| (`hard-bugfix`, 114L) | `clojure-mcp` | 93.4 | 115.6, 93.4, 81.0 | 10.0 | 83.5 | 12.0 | 5 / 3 | $0.763 |
| | `clojure-mcp-light` | 86.2 | 75.7, 86.2, 105.1 | 16.5 | 67.7 | 6.0 | 9 / 0 | **$0.673** |
| | **`cljember` v0.4.0** | **67.5** | 64.0, 78.4, 67.5 | **7.1** | **62.2** | **6.0** | **0 / 3** | $0.765 |
| `edamame-151` | `bare` | 93.7 | 100.3, 72.7, 93.7 | 11.7 | 83.3 | 7.0 | 7 / 0 | **$0.931** |
| (`hard-multi-file`, 81L) | `clojure-mcp` | 102.8 | 119.7, 94.3, 102.8 | 8.6 | 96.4 | 12.0 | 3 / 3 | $1.073 |
| | `clojure-mcp-light` | 92.7 | 79.1, 119.4, 92.7 | 23.0 | 69.7 | 9.0 | 12 / 1 | $0.953 |
| | **`cljember` v0.4.0** | **71.0** | 71.0, 68.4, 86.4 | **10.1** | **63.8** | 8.0 | **0 / 3** | $0.957 |

## 5. Experiment C: Multi-Turn Human-Feedback Iterative Revision (`iter-malli-validate`, 24 Human Turns)

One-shot benchmarks only amortize a warm JVM across 1–2 checks before a session ends. To measure realistic human-in-the-loop Clojure sessions where a reviewer changes expectations across consecutive follow-up turns, we ran `bench/bench_iter.py` (`claude -p --session-id` on Turn 1, `--resume` on Turns 2–4, identical `--setting-sources ""` isolation) across **4 consecutive turns × `k = 3` sessions** on `metosin/malli`:

1. **Turn 1**: Implement `:validate` schema (`malli.experimental.validate`).
2. **Turn 2 (Review #1)**: Accept single error map or boolean return; default omitted `:in` / `:value` / `:type`.
3. **Turn 3 (Review #2)**: Add `:when` precondition guard, `:severity :warning` filtering, and `warnings` helper.
4. **Turn 4 (Review #3)**: Add `:max-errors` cap and schema-level `:error/message` / `:error/fn` fallback.

All 6 sessions (3 `bare`, 3 `cljember`) passed all 40 core assertions across Turns 1–4 (`cljember#t2` also passed runtime `m/explain` compiled-schema option propagation + full 259-test / 18,873-assertion `kaocha` suite).

### 5.1 Per-Turn & Session Comparison (`bare` Focused vs `cljember` v0.4.0, `k = 3` Sessions)

| Phase | `bare` Mean Wall (s) | `bare` Mean Exec (s) | `bare` FG JVMs (3s) | `cljember` Mean Wall (s) | `cljember` Mean Exec (s) | `cljember` FG / BG JVMs | Exec Speedup |
|---|---:|---:|---:|---:|---:|---:|---:|
| Turn 1: Initial implementation | 58.7 | 13.3 | 4 | **45.7** | **1.1** | **0 / 3** | **12.1×** |
| Turn 2: Review #1 (ergonomics) | 31.9 | 8.7 | 3 | **22.1** | **0.5** | **0 / 0** | **17.4×** |
| Turn 3: Review #2 (`:when` / `:warning`) | 97.4 | 15.4 | 6 | **79.3** | **6.0** | **0 / 0** | **2.6×** |
| Turn 4: Review #3 (`:max-errors` / msg) | 126.1 | 45.3 | 16 | **109.4** | **29.0** | **0 / 1** | **1.6×** |
| **4-Turn Session Mean (Med)** | **314.0** (308.1) | **82.8** (88.7) | **29** | **256.5** (**243.4**) | **36.6** (**34.0**) | **0 / 4** | **2.26× (-55.8%)** |
| *Theoretical lower bound (0 s exec, ~137 tok/s)* | *~219.9* | *0.0* | *—* | *~219.9* | *0.0* | *—* | *—* |

- **Follow-up review turns show the largest warm-JVM payoff**: On Turn 2 (a typical quick PR review tweak), `bare` spent `8.7 s` (`27%` of the turn) cold-booting a JVM, while `cljember` reused the already JIT-hot nREPL in **`0.5 s`** (**17.4× faster execution**, **`1.44×` faster wall time**, eliminating **94%** of reducible overhead above the `21.5 s` LLM floor).
- **Full 4-turn session**: `cljember` saved **57.5 s mean (`64.7 s` median)** per session, cut **61.1%** of all theoretically reducible overhead above the `~219.9 s` Sonnet decode floor (`94.1 s` -> `36.6 s`), reduced foreground cold JVMs from **29 (`9.7`/session) to 0** (total JVMs **29 -> 4, -86.2%**), and reduced session cost (`$1.800` -> `$1.738`, `-7.2%` output tokens).

## 6. Experiment D: Deep Multi-File Compiler & Linter Stress Tests (`deep3-k3`, 18 Uncontended Trials)

When single-file tasks finish in 5–9 turns, `bare` already succeeds 100% with minimal retries, leaving little room to cut LLM reasoning turns. To test whether `cljember` actually reduces **LLM turns, tool calls, thinking time, and timeouts** on harder multi-file repositories, we added 3 large-scale 2026 compiler/linter tasks (`babashka/sci` 43 src ns, `clj-kondo/clj-kondo` 92 src ns; 2–6 edited source files each; `--timeout 480`, `--prompt-hint focused` on both arms, `k = 3`, 18 trials total).

### 6.1 Per-Task & Aggregate Comparison (`bare` Focused vs `cljember` v0.4.0, `k = 3` per Task)

| Task | Arm | Resolved (Clean / TO) | Med Wall (s) | Mean Wall (s) | Mean Exec (s) | Mean LLM (s) | Mean Turns* | Mean Tools | FG JVMs (3t) | Mean Cost ($) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `sci-1146` (`babashka/sci`, 5 files) | `bare` (`focused`) | 3/3 (2 / 1 TO) | 184.8 | 281.9 | 44.1 | 237.8† | 12.7 | 19.7 | 19 | $0.555 |
| | **`cljember` v0.4.0** | **3/3 (3 / 0 TO)** | **125.1** | **150.9** | 49.4‡ | **101.5** | **11.3** | **15.0** | **4‡** | **$0.513** |
| `kondo-3080` (`clj-kondo`, 92 ns) | `bare` (`focused`) | 3/3 (3 / 0 TO) | 182.1 | 187.2 | 63.8 | 123.5 | 8.3 | 9.3 | 12 | $0.462 |
| | **`cljember` v0.4.0** | **3/3 (3 / 0 TO)** | **133.2** | **130.1** | **17.1** | **113.0** | 8.3 | 10.0 | **0** | **$0.404** |
| `kondo-3070` (`clj-kondo`, 6 files) | `bare` (`focused`) | 3/3 (1 / 2 TO) | 480.0 | 461.7 | 174.2 | 287.6 | 22.3 | 32.0 | 50 | $1.194 |
| | `cljember` v0.4.0 | 3/3 (1 / 2 TO) | 480.0 | 474.3 | 218.7§ | **255.6** | **21.7** | **31.3** | **3** | **$1.185** |
| **All 3 Tasks (9 trials / arm)** | `bare` (`focused`) | 9/9 (6 / 3 TO) | 236.1 | 310.3 | 94.0 | 216.3 | 14.4 | 20.3 | 81 | $0.737 |
| | **`cljember` v0.4.0** | **9/9 (7 / 2 TO)** | **138.2** | **251.8** | 95.0 | **156.7** | **13.8** | **18.8** | **7** | **$0.701** |

*\*`Turns` counts unique assistant messages directly from `agent_stream.jsonl` (so timed-out runs are included accurately rather than dropped as `0`). Costs on timed-out runs are estimated from exact stream token usage at Sonnet pricing.*
*†`sci-1146` `bare#t2` hung inside an infinite-recursion probe (`clojure -M:test -i /tmp/sci_recur_probe.clj`) until the 480 s timeout; excluding that timeout, `bare`'s completed trials averaged `124.3 s` LLM time (`21.5` result turns, `20.5` tools) vs `cljember`'s `101.5 s` (`-18.3%`), `16.0` result turns (`-25.6%`), and `15.0` tools (`-23.7%`).*
*‡In `sci-1146` `cljember#t2`, the Clojure fix completed in `10.3 s` of `cljember` exec, after which the agent voluntarily ran `clojure -M:test:cljs-test-runner` 3 times (`105.9 s`, 3 fg JVMs); on the cleanest run (`#t3`), `cljember` finished in **`98.9 s`** (`7.3 s` exec, `91.6 s` LLM, `10` result turns, `9` tools) vs `bare`'s best **`181.0 s`** (`21` turns, `20` tools).*
*§On `kondo-3070`, focused `clj-kondo.macro-as-value-test` runs dropped from `8.8–12.7 s` (`bare`) to **`0.8–3.9 s`** (`cljember`, **3–11× faster**). However, when running the 112-namespace affected suite (`720 tests, 7754 pass, 0 fail, 1 error`, `~55 s`), a `v0.4.0` table-output bug (`cli.rs` omitted namespaces whose `status != "ok"` had empty captured `*test-out*`) hid which namespace threw the single unrelated `config-paths-test` error, causing Claude to re-run the 112-ns suite 3–4 times (`~160 s` wasted).*

- **Hard multi-file tasks do shrink LLM reasoning, tool calls, and timeouts**: Across all 9 trials, `cljember` cut **median wall time by `-41.5%`** (`236.1 s` -> **`138.2 s`**, **1.71×**), **mean wall time by `-18.9%`** (`310.3 s` -> `251.8 s`), **mean LLM time by `-27.5%`** (`216.3 s` -> `156.7 s`), and **foreground JVMs by `-91.4%`** (`81` -> `7`). On `kondo-3080`, all 3 `cljember` trials (`118.9–138.2 s`, `0` fg JVMs, `-73.2%` exec, `-12.6%` cost) beat every single `bare` trial (`143.4–236.1 s`).

## 7. Key Empirical Findings

1. **Breaking the Amdahl's Law ceiling — and measuring the real LLM decode floor (`~139 tok/s`)**:
   - In standard repo test workflows (`core-k3`, where `bare` runs `kaocha.runner` and JVM waits account for **72%** of wall time), warm nREPL alone delivers a **2.70× end-to-end speedup** (`63.2 s` -> `23.4 s`).
   - In hard multi-iteration tasks against a focused `--focus` baseline (`hard4-k3`), **80% of `bare` wall time (`803.0 s` of `1,003.5 s`) is LLM generation & reasoning**, capping pure execution-side speedup at `1.25×` by Amdahl's Law.
   - Combining zero-JVM Tree-sitter code intelligence (`warm-up --context`, `code search`, `outline`, `show-def --depth 1`, `find-refs`), background hub-namespace preload, and warm nREPL verification cuts **both** slices simultaneously: **-48.4% execution time** (`200.5 s` -> `103.4 s`; `malli-validate` drops from `56.2 s` to **`2.6 s`** = **21.6× faster execution**), **-14.8% LLM time** (`803.0 s` -> `683.8 s`), **-14.7% output tokens** (`111,575` -> `95,185`), **0 foreground cold JVMs** (`0` vs `32`), and **-21.6% total wall time** (`1,003.5 s` -> `787.2 s`), winning **all 4/4 hard tasks** on both median and total wall time (`1.68×`, `1.20×`, `1.20×`, `1.18×`).
   - Across all 12 `v0.4.0` trials, Sonnet's observed output throughput is tightly bounded at **131–147 tokens/s** (`95,185` tokens ÷ `683.8 s` = `139.2 tok/s`), meaning **87% of total wall time (`98%` on `malli-validate`) is now the LLM token stream itself**. Both v0.3.0 (`681.7 s` LLM) and v0.4.0 (`683.8 s` LLM) converge to this same physical floor.
2. **MCP turn amplification hurts on hard tasks (`clojure-mcp`)**:
   - On `hard4-k3`, `clojure-mcp` increased total turns from `89` to `149` (+67%), adding **+205 s** of extra LLM thinking time (`1,008.1 s` vs `803.0 s` `bare`) and making it both the **slowest** (`97.9 s` med / `1,187.4 s` sum, **+50.8%** slower than `cljember v0.4.0`) and **most expensive** (`$3.535`) arm.
3. **Zero-config adoption gap (`clojure-mcp-light`)**:
   - Across `full12` (`0/12`), `core-k3` (`0/12`), and `hard4-k3` (`3/12` background starts), `clojure-mcp-light` was bypassed in **33 of 36 trials (92%)** when no nREPL was pre-started. By contrast, `cljember` warmed and attached automatically on **100%** of `hard4-k3` trials (`0` foreground cold JVMs across all 12 trials).
4. **Full JIT beats C1 JIT (`-XX:TieredStopAtLevel=1`) on real Clojure suites**:
   - Direct `metosin/malli` measurements showed C1 JIT slowed parallel 22-ns tests by **2.8×** (`38.7 s` vs `13.9 s`) with negligible JVM boot difference (`1.6–2.9 s` vs `1.9 s`).
5. **Repo-size scaling**:
   - Code intelligence + warm nREPL + hub preload yields its largest gains on large multi-thousand-line namespaces (`malli-validate`: **1.68×** wall / **21.6×** exec / **-29% cost**; `malli-transform-infer`: **1.20×**; `honeysql-618` on 2,997L `honey.sql`: **1.20×**), and still delivers **1.18×** (`93.7 s` -> `71.0 s` median) on compact multi-file parser edits (`edamame-151`).
