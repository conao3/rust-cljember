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

Four large / multi-namespace `metosin/malli` tasks (`malli-1325`, `malli-1328`, `malli-1333`, `malli-1344`) × `k = 3` repetitions per arm (`--jobs 2`, `--timeout 240`, `--prompt-hint full`). `bhauman/clojure-mcp` was pinned to commit `b74ffa7100aa2562cfff38b34a1fed5ad563a11b` via `-Srepro -Sdeps` (`:config-profile :repl :fallback-nrepl true`). The `cljember` arm was measured on **`v0.6.1`** (`--warmup-hook`).

| Arm | Resolved | Med Wall (s) | IQR (s) | Med FG JVM (s) | Med CLI Wait (s) | 1st-Turn In | Total JVM Starts (FG/BG) | Paren Errors | 12-Trial Cost ($) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` | 12/12 (100%) | 63.2 | 10.0 | 45.8 | 0.0 | 22,294 | 22 (22 / 0) | 0 | $1.0 |
| `clojure-mcp` | 12/12 (100%) | 49.4 | 30.5 | 13.8 | 0.0 | 22,701 | 21 (9 / 12) | 0 | $1.2 |
| `clojure-mcp-light` | 12/12 (100%) | 29.9 | 21.9 | 14.7 | 0.0 | 22,567 | 17 (17 / 0) | 1 | $0.8 |
| **`cljember` v0.6.1** | **12/12 (100%)** | **60.7** | 30.0 | **0.0** | 32.1 | 24,530 | **14 (0 / 14)** | 1 | $2.2 |

- **Why `core-k3` wall time is close to `bare` on `v0.6.1`**: Because `--prompt-hint full` requests the full test suite, `cljember v0.6.1` ran targeted verification in **`450–519 ms`** and then also ran `test run-namespaces --all` (`23.5–27.5 s` across all 30 `malli` test namespaces) on 9 of 12 trials, while keeping **0 foreground cold JVMs** (`14` total background JVMs vs `22` `bare`). By contrast, `clojure-mcp-light` bypassed `clj-nrepl-eval` on all 12 trials and fell back to focused cold `clojure` runs instead of the full suite.

### 3.1 Per-Task Breakdown (`core-k3`, `k = 3` Medians, `cljember v0.6.1`)

| Task | `bare` Med (s) | `cljember v0.6.1` Med (s) | `cljember` Trials (s) | `cljember` Med Exec (s) | `cljember` FG / BG JVMs | 3-Trial Cost ($) |
|---|---:|---:|---|---:|---:|---:|
| `malli-1325` | 51.0 | **47.5** | 46.8, 47.5, 50.2 | 30.3 | **0 / 3** | $0.3 |
| `malli-1328` | 66.2 | 78.5 | 59.8, 78.5, 113.0 | 38.4 | **0 / 4** | $0.7 |
| `malli-1333` | 63.6 | 71.9 | 61.7, 71.9, 75.9 | 31.9 | **0 / 3** | $0.5 |
| `malli-1344` | 67.2 | **45.9** | 41.3, 45.9, 102.7 | 4.5 | **0 / 4** | $0.6 |

## 4. Experiment B: Hard Multi-Iteration Tasks vs Fair Focused Baseline (`hard4-k3`, 48 Uncontended Trials)

Four harder multi-turn tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, `edamame-151`) × `k = 3` repetitions per arm with **`--prompt-hint focused` on ALL 4 arms including `bare`**. The `cljember` arm was measured on **`v0.6.1`** (`--warmup-hook`).

### 4.1 Aggregate Comparison (12 Trials per Arm, Fair Focused Baseline)

| Arm | Resolved | Med Wall (s) | Mean Wall (s) | Mean Exec (s) | Mean LLM (s) | Mean Turns | Mean Out Tok | FG / Total JVMs | Paren Err | 12-Trial Cost ($) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` (`focused`) | 12/12 (100%) | 87.1 | 83.6 | 16.7 | 66.9 | 7.4 | 9,298 | 32 / 32 | 4 | $3.3 |
| `clojure-mcp` | 12/12 (100%) | 97.9 | 99.0 | 14.9 | 84.0 | 12.4 | 9,723 | 15 / 27 | 9 | $3.5 |
| `clojure-mcp-light` | 12/12 (100%) | 89.5 | 85.8 | 23.7 | 62.1 | 8.0 | 8,749 | 28 / 31 | 7 | $3.1 |
| **`cljember` v0.6.1** | **12/12 (100%)** | **73.6** | **75.7** | **13.7** | **62.0** | 10.5 | **8,599** | **0 / 13** | 7 | **$3.2** |

### 4.2 Per-Task Breakdown (`hard4-k3`, `k = 3` Medians, `cljember v0.6.1`)

| Task | `bare` Med (s) | `clojure-mcp` Med (s) | `clojure-mcp-light` Med (s) | **`cljember` v0.6.1 Med (s)** | `cljember` Trials (s) | `cljember` Med Exec (s) | FG / BG JVMs | 3-Trial Cost ($) |
|---|---:|---:|---:|---:|---|---:|---:|---:|
| `malli-validate` | 70.1 | 73.9 | 58.1 | **47.7** | 38.4, 47.7, 71.8 | **1.3** | **0 / 3** | **$0.7** |
| `malli-transform-infer` | 92.2 | 123.6 | 96.9 | **74.4** | 71.2, 74.4, 112.8 | **24.5** | **0 / 4** | $0.8 |
| `honeysql-618` | 86.0 | 93.4 | 86.2 | **72.7** | 69.2, 72.7, 74.7 | **5.1** | **0 / 3** | **$0.7** |
| `edamame-151` | 93.7 | 102.8 | 92.7 | **91.8** | 91.0, 91.8, 92.6 | **12.7** | **0 / 3** | $1.0 |

## 5. Experiment C: Multi-Turn Human-Feedback Iterative Revision (`iter-malli-validate`, 24 Human Turns)

Multi-turn interactive revision sessions (`bench/bench_iter.py`, `claude -p --session-id` on Turn 1, `--resume` on Turns 2–4, identical `--setting-sources ""` isolation) across **4 consecutive turns × `k = 3` sessions** on `metosin/malli` (`malli.experimental.validate`). Measured on **`cljember v0.6.1`** (`--warmup-hook`).

### 5.1 Per-Turn & Session Comparison (`bare` Focused vs `cljember v0.6.1`, `k = 3` Sessions)

| Phase | `bare` Mean Wall (s) | `bare` Mean Exec (s) | `bare` FG JVMs (3s) | `cljember` Mean Wall (s) | `cljember` Mean Exec (s) | `cljember` FG / BG JVMs (3s) | Exec Speedup |
|---|---:|---:|---:|---:|---:|---:|---:|
| Turn 1: Initial implementation | 58.7 | 13.3 | 4 | **39.9** | **1.5** | **0 / 3** | **8.9×** |
| Turn 2: Review #1 (ergonomics) | 31.9 | 8.7 | 3 | **21.1** | **0.5** | **0 / 0** | **17.4×** |
| Turn 3: Review #2 (`:when` / `:warning`) | 97.4 | 15.4 | 6 | **55.1** | **1.0** | **0 / 0** | **15.4×** |
| Turn 4: Review #3 (`:max-errors` / msg) | 126.1 | 45.3 | 16 | **121.2** | 45.7 | **0 / 0** | 1.0× |
| **4-Turn Session Mean (Med)** | **314.0** (308.1) | **82.8** (88.7) | **29** | **237.3** (**241.2**) | **48.7** (**48.6**) | **0 / 3** | **1.7× (-41.2%)** |

- **Follow-up turns reuse a single hot JVM with zero restarts**: Across all 3 sessions (12 turns), `cljember v0.6.1` started **only 1 background JVM per session (`3` total vs `29` `bare`, `-89.7%`)** and **0 foreground cold JVMs**. Execution across Turns 1–3 dropped from `37.4 s` to **`3.0 s` (`12.5×` faster)**, cutting Turn 2 execution by **`17.4×`** (`8.7 s -> 0.5 s`) and Turn 3 execution by **`15.4×`** (`15.4 s -> 1.0 s`).
- **Full 4-turn session**: `cljember v0.6.1` saved **`76.7 s` mean (`66.9 s` median, `-24.4%`)** per session and lowered mean session cost from **`$1.8` to `$1.7`**. (In Turn 4, `cljember` ran a final full-suite `--all` check across all 30 `malli` namespaces on the warm JVM.)

## 6. Experiment D: Deep Multi-File Compiler & Linter Stress Tests (`deep3-k3`, 18 Uncontended Trials)

Three real 2026 compiler/linter commits across `babashka/sci` (43 src ns, 5 edited files) and `clj-kondo/clj-kondo` (92 src ns, 2–6 edited files) with `--timeout 480`, `--prompt-hint focused` on both arms, and `k = 3` repetitions (`--jobs 1`, **`cljember v0.6.1`** with `--warmup-hook`).

### 6.1 Per-Task & Aggregate Comparison (`bare` Focused vs `cljember v0.6.1`, `k = 3` per Task)

| Task | Arm | Resolved (Clean / TO) | Med Wall (s) | Mean Wall (s) | Mean Exec (s) | Mean LLM (s) | Mean Turns* | Mean Tools | FG JVMs (3t) | Mean Cost ($) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `sci-1146` (`babashka/sci`, 5 files) | `bare` (`focused`) | 3/3 (2 / 1 TO) | 184.8 | 281.9† | 44.1 | 237.8† | 12.7 | 19.7 | 19 | $0.6 |
| | **`cljember` v0.6.1** | **3/3 (3 / 0 TO)** | **99.7** | **108.9** | **10.5** | **98.5** | 18.3 | **17.3** | **0** | **$0.5** |
| `kondo-3080` (`clj-kondo`, 92 ns) | `bare` (`focused`) | 3/3 (3 / 0 TO) | 182.1 | 187.2 | 63.8 | 123.5 | 8.3 | 9.3 | 12 | $0.5 |
| | **`cljember` v0.6.1** | **3/3 (3 / 0 TO)** | **117.5** | **117.1** | **10.5** | **106.5** | 11.0 | 10.0 | **0** | **$0.4** |
| `kondo-3070` (`clj-kondo`, 6 files) | `bare` (`focused`) | 3/3 (1 / 2 TO) | 480.0 | 461.7 | 174.2 | 287.6 | 22.3 | 32.0 | 50 | $1.2 |
| | **`cljember` v0.6.1** | **3/3 (3 / 0 TO)** | **358.2** | **360.2** | **89.8** | **270.4** | 33.0 | 32.0 | **0** | $1.3 |
| **All 9 Trials (3 Tasks)** | `bare` (`focused`) | 9/9 (6 / 3 TO) | 236.1 | 310.3† | 94.0 | 216.3† | 14.4 | 20.3 | 81 | $0.7 |
| | **`cljember` v0.6.1** | **9/9 (9 / 0 TO)** | **121.8** | **195.4** | **36.9** | **158.5** | 20.8 | **19.8** | **0** | **$0.7** |

*\*`Turns` counts unique assistant messages directly from `agent_stream.jsonl`. Costs on timed-out runs are estimated from exact stream token usage at Sonnet pricing.*
*†`sci-1146` `bare#t2` hung inside an infinite-recursion probe (`clojure -M:test -i /tmp/sci_recur_probe.clj`) for ~365 s until the 480 s timeout; excluding that timeout, `bare`'s completed `sci-1146` trials averaged `182.9 s` wall (`124.3 s` LLM).*

- **Clean sweep with zero timeouts, zero paren errors, and zero foreground cold JVMs**: `cljember v0.6.1` completes **9/9 trials cleanly (0 timeouts)** vs `bare`'s **6/9 (3 timeouts)**, cutting **median wall time by `-48.4%`** (`236.1 s -> 121.8 s`, **`1.9×`**), **mean wall time by `-37.0%`** (`310.3 s -> 195.4 s`, saving `114.9 s`/trial), **execution time by `-60.7%`** (`94.0 s -> 36.9 s`, **`2.5×`**), and **foreground cold JVMs by `-100%`** (`81 -> 0`).
- **Stream breakdown & thinking invariance (`deep3-k3` `v0.6.1`, `1,758.6 s` total wall)**: Execution accounts for **`332.4 s` (`18.9%`)** and LLM response (thinking + patch/text generation) accounts for **`1,426.3 s` (`81.1%`)**. Encrypted thinking signature sizes overlap closely across both arms (`sci-1146`: `32.3–35.6 KB` vs `26.2–32.6 KB`; `kondo-3080`: `36.4–37.4 KB` vs `32.5–33.7 KB`; `kondo-3070`: `71.0–96.1 KB` vs `74.7–88.6 KB`), showing that at default `effort: high`, external tools do not substantially shrink intrinsic reasoning volume; `cljember` removes I/O churn, cold JVM startup, and probe hangs so runs converge to the model's thinking + generation speed.
- **`code slice` adoption**: Called **55 times** across the 9 `v0.6.1` trials (`sed -n` / `cat` shell file reads dropped from `187` to `144`, `-23.0%`).

## 7. Key Empirical Findings

1. **Zero foreground cold JVMs across all 45 `v0.6.1` executions**: Across `core-k3` (12t), `hard4-k3` (12t), `iter-malli-validate` (12 turns), and `deep3-k3` (9t), `cljember v0.6.1` incurred **`0` foreground cold JVMs** vs **`164`** for `bare` (`22 + 32 + 29 + 81`).
2. **Largest gains on multi-turn and multi-file workloads**: Iterative human-review sessions cut total wall time by **`-76.7 s` (`-24.4%`)** with `12.5×` faster execution across Turns 1–3 and only **1 background JVM per 4-turn session**; large multi-file compiler/linter tasks cut median wall time **`1.9×`** (`236.1 s -> 121.8 s`), execution **`2.5×`** (`94.0 s -> 36.9 s`), and timeouts **`3 -> 0`**.
3. **Full-suite `--all` trade-off on small single-file tasks (`core-k3`)**: When `--prompt-hint full` requests a full suite on a 1-file edit, running both targeted tests (`450–519 ms`) and `test run-namespaces --all` (`23.5–27.5 s` across all 30 `malli` namespaces) leaves total wall time (`60.7 s`) close to `bare` (`63.2 s`). Selective `test run-changed` / `--namespaces` without redundant `--all` is where warm nREPL pays off most.
4. **MCP turn amplification (`clojure-mcp`) & zero-config adoption gap (`clojure-mcp-light`)**: On `hard4-k3`, `clojure-mcp` increased turns (`7.4 -> 12.4`), making it the slowest (`97.9 s` med) and costliest (`$3.5`) arm; `clojure-mcp-light` was bypassed in **33 of 36 trials (`92%`)** when no nREPL was pre-started.
5. **Full JIT beats C1 JIT (`-XX:TieredStopAtLevel=1`)**: Direct `metosin/malli` measurements showed C1 JIT slowed parallel 22-ns tests by **`2.8×`** (`38.7 s` vs `13.9 s`), so `cljember` keeps Full JIT as default.
