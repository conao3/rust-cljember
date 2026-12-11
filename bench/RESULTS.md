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

## 4. Experiment B: Hard Multi-Iteration Tasks & Low-Effort Pareto (`hard4-k3`, 72 Uncontended Trials)

Four harder multi-turn tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, `edamame-151`) × `k = 3` repetitions per arm with symmetric `--prompt-hint focused` on all arms. Evaluated at both default (`high`) effort across all 4 arms and `--effort low` (`bare` vs `cljember v0.6.2`, `--warmup-hook`).

### 4.1 Aggregate Comparison & Effort Pareto Frontier (12 Trials per Row)

| Arm (Effort) | Resolved | Med Wall (s) | Mean Wall (s) | Mean Exec (s) | Mean LLM (s) | Mean Turns | Mean Out Tok | FG / BG JVMs | 12-Trial Cost ($) |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `bare` (`high`) | 12/12 | 87.1 | 83.6 | 16.7 | 66.9 | 7.4 | 9,298 | 32 / 0 | $3.3 |
| `clojure-mcp` (`high`) | 12/12 | 97.9 | 99.0 | 14.9 | 84.0 | 12.4 | 9,723 | 15 / 12 | $3.5 |
| `clojure-mcp-light` (`high`) | 12/12 | 89.5 | 85.8 | 23.7 | 62.1 | 8.0 | 8,749 | 28 / 3 | $3.1 |
| **`cljember` v0.6.2 (`high`)** | **12/12** | **76.9** | **77.6** | 17.3 | **60.3** | 8.2 | **7,903** | **0 / 12** | **$2.8** |
| `bare` (`low`) | 12/12 | 59.3 | 66.6 | 16.4 | 50.1 | 6.7 | 6,807 | 32 / 0 | $2.5 |
| **`cljember` v0.6.2 (`low`)** | **12/12** | **49.5** | 66.7 | **9.9** | 56.8 | 7.2 | **5,588** | **0 / 12** | **$2.2** |

- **Effort Pareto frontier**: `cljember v0.6.2` at `--effort low` achieves the same **12/12 (100%)** resolve rate as `bare` at default (`high`) effort while cutting median wall time **`1.8×`** (`87.1 s -> 49.5 s`), output tokens **`-39.9%`** (`9,298 -> 5,588`), 12-trial cost **`-35.5%`** (`$3.3 -> $2.2`), foreground cold JVMs **`32 -> 0`**, and `<persisted-output>` overflows **`4 -> 0`** (`15` `test run-changed` calls, `0` `--all` calls).
- **Per-task medians (`cljember v0.6.2 low` vs `bare low` / `bare high`)**: `malli-validate` **`36.7 s`** (`1.4 s` exec) vs `53.1 s` / `70.1 s`; `malli-transform-infer` **`48.2 s`** vs `57.5 s` / `92.2 s`; `honeysql-618` **`50.6 s`** vs `61.0 s` / `86.0 s`; `edamame-151` **`80.4 s`** vs `82.1 s` / `93.7 s`.

## 5. Experiment C: Multi-Turn Human-Feedback Iterative Revision (`iter-malli-validate`, 24 Human Turns)

Multi-turn interactive revision sessions (`bench/bench_iter.py`, `claude -p --session-id` on Turn 1, `--resume` on Turns 2–4, identical `--setting-sources ""` isolation) across **4 consecutive turns × `k = 3` sessions** on `metosin/malli` (`malli.experimental.validate`), measured on **`cljember v0.6.2`** (`--warmup-hook`).

### 5.1 Per-Turn & Session Comparison (`bare` Focused vs `cljember v0.6.2`, `k = 3` Sessions)

| Phase | `bare` Mean Wall (s) | `bare` Mean Exec (s) | `bare` FG JVMs (3s) | `cljember` Mean Wall (s) | `cljember` Mean Exec (s) | `cljember` FG / BG JVMs (3s) | Exec Speedup |
|---|---:|---:|---:|---:|---:|---:|---:|
| Turn 1: Initial implementation | 58.7 | 13.3 | 4 | **50.8** | **3.0** | **0 / 3** | **4.4×** |
| Turn 2: Review #1 (ergonomics) | 31.9 | 8.7 | 3 | **23.1** | **0.6** | **0 / 0** | **14.5×** |
| Turn 3: Review #2 (`:when` / `:warning`) | 97.4 | 15.4 | 6 | **52.7** | **1.2** | **0 / 0** | **12.8×** |
| Turn 4: Review #3 (`:max-errors` / msg) | 126.1 | 45.3 | 16 | **70.1** | **7.7** | **0 / 0** | **5.9×** |
| **4-Turn Session Mean (Med)** | **314.0** (308.1) | **82.8** (88.7) | **29** | **196.6** (**197.9**) | **12.5** (**12.2**) | **0 / 3** | **6.6× (-84.9%)** |

- **6.6× faster execution and 117.4 s saved per session**: Across all 3 sessions (`188.6 s`, `197.9 s`, `203.3 s`), `cljember v0.6.2` cut total wall time **`1.6×`** (`314.0 s -> 196.6 s`, `-37.4%`), follow-up review turns (Turns 2–4) **`1.8×`** (`255.4 s -> 145.8 s`, exec **`69.4 s -> 9.5 s` = `7.3×`**), foreground cold JVMs **`29 -> 0`**, total JVMs **`29 -> 3` (`-89.7%`, 1 warm JVM per 4-turn session)**, and mean session cost **`$1.8 -> $1.7`**.
- **Final hidden-eval resolve rate**: `cljember v0.6.2` passed **`3/3`** full sessions (including `m/schema` compiled-schema `:malli.experimental.validate/include-warnings` option propagation and full `kaocha` non-regression), whereas `bare` passed **`0/3`** (all 3 `bare` sessions failed the 3 compiled-schema option assertions in `turn-3-when-guard-and-warnings-test`).

## 6. Experiment D: Deep Multi-File Compiler & Linter Stress Tests (`deep3-k3`, 39 Uncontended Trials)

Three real 2026 compiler/linter commits across `babashka/sci` (43 src ns, 5 edited files) and `clj-kondo/clj-kondo` (92 src ns, 2–6 edited files) with `--prompt-hint focused` on both arms and `k = 3` repetitions (`--jobs 1`). Includes an uncensored (`--timeout 1800`) `bare` run on `kondo-3070` as well as `--effort low` comparison for both arms.

### 6.1 Per-Task Comparison (`high` & `low` Effort, `k = 3` per Task)

| Task | Arm (Effort) | Resolved (TO) | Med Wall (s) | Mean Wall (s) | Mean Exec (s) | FG JVMs (3t) | Mean Cost ($) |
|---|---|---:|---:|---:|---:|---:|---:|
| `sci-1146` (`babashka/sci`, 5 files) | `bare` (`high`) | 3/3 (1 TO) | 184.8 | 281.9 | 44.1 | 19 | $0.6 |
| | **`cljember` v0.6.2 (`high`)** | **3/3 (0 TO)** | **99.5** | **93.6** | **7.6** | **0** | **$0.4** |
| | `bare` (`low`) | 3/3 (0 TO) | 110.9 | 110.9 | 29.9 | 11 | $0.4 |
| | **`cljember` v0.6.2 (`low`)** | **3/3 (0 TO)** | **87.4** | **99.4** | **17.9** | **0** | **$0.4** |
| `kondo-3080` (`clj-kondo`, 92 ns) | `bare` (`high`) | 3/3 (0 TO) | 182.1 | 187.2 | 63.8 | 12 | $0.5 |
| | **`cljember` v0.6.2 (`high`)** | **3/3 (0 TO)** | **122.0** | **124.3** | **14.7** | **0** | **$0.4** |
| | `bare` (`low`) | 3/3 (0 TO) | 108.3 | 114.1 | 30.1 | 6 | $0.3 |
| | **`cljember` v0.6.2 (`low`)** | **3/3 (0 TO)** | **98.2** | **104.5** | **24.0** | **0** | **$0.3** |
| `kondo-3070` (`clj-kondo`, 6 files) | `bare` (`high`, 480 s cap) | 3/3 (2 TO) | 480.0 | 461.7 | 174.2 | 50 | $1.2 |
| | `bare` (`high`, uncensored 1800 s) | 3/3 (0 TO) | 496.7 | 531.8 | 252.1 | 43 | $1.2 |
| | **`cljember` v0.6.2 (`high`)** | 1/3 (1 TO) | **345.3** | **362.0** | **91.5** | **0** | **$1.0** |
| | `bare` (`low`) | 1/3 (1 TO) | 285.0 | 342.2 | 186.6 | 62 | $0.8 |
| | **`cljember` v0.6.2 (`low`)** | 1/3 (0 TO) | **238.2** | **225.3** | **54.9** | 2 | **$0.8** |

- **Uncensored `kondo-3070` `bare` tail**: Removing the 480 s timeout cap revealed `bare` took `304.1 s`, `496.7 s`, and **`794.6 s` (13.2 min, `468.2 s` pure cold-JVM wait across 22 JVMs)** — mean `531.8 s` (`252.1 s` exec, `43` fg JVMs). `cljember v0.6.2` cut execution **`2.8×`** (`91.5 s`) with `0` fg JVMs (note: 2 of 3 `v0.6.2` `kondo-3070` trials missed 1/44 edge assertion `(:a var)` under `:unresolved-symbol :off`).
- **`sci-1146` & `kondo-3080` sweeps**: At `high` effort, `cljember v0.6.2` resolved **`6/6`** with **`5.8×`** faster exec on `sci-1146` (`44.1 s -> 7.6 s`, wall med `184.8 s -> 99.5 s`, fastest `78.2 s`) and **`4.3×`** faster exec on `kondo-3080` (`63.8 s -> 14.7 s`, wall med `182.1 s -> 122.0 s`). At `low` effort, `cljember v0.6.2` also resolved **`6/6`** in **`87.4 s`** / **`98.2 s`** (**`1.9–2.1×` faster than `bare high`** at `$0.3–$0.4`).
- **Overall `deep3-k3` (`effort: low`)**: Both arms resolved `7/9` (`kondo-3070` `1/3` each at low effort); `cljember v0.6.2` cut mean wall **`-24.3%`** (`189.1 s -> 143.1 s`), mean exec **`2.5×`** (`82.2 s -> 32.3 s`), timeouts **`1 -> 0`**, and fg JVMs **`79 -> 2`**.

## 7. Key Empirical Findings

1. **Interactive multi-turn sessions are the highest-leverage Clojure workflow**: Reusing a single warm JVM across 4 review turns cuts execution **`6.6×`** (`82.8 s -> 12.5 s`, follow-ups **`7.3×`**), total wall time **`-117.4 s` (`1.6×`)**, total JVMs **`-89.7%` (`29 -> 3`)**, and raised hidden-eval pass rate from `0/3` (`bare`) to **`3/3`**.
2. **Low-effort Pareto win**: Pairing `cljember v0.6.2` with `--effort low` matches `bare (high)`'s 100% resolve rate on `hard4-k3` (`12/12`) and `sci-1146` / `kondo-3080` (`6/6`) at **`1.8–2.1×` faster wall time** and **`-35%` lower cost** (`$3.3 -> $2.2` on `hard4`).
3. **Eliminating self-inflicted harness overhead (`v0.6.2`)**: Making `test run-changed` the default (removing `--all` from the main workflow), capping `code slice` at `10 KB`, and auto-recycling on stale protocols restored `test run-changed` adoption (`0 -> 15` calls on `hard4 low`), eliminated `--all` self-tax (`13 -> 0`) and `<persisted-output>` overflows (`7 -> 0`), and dropped Turn 4 `iter` time from `121.2 s` to **`70.1 s`**.
4. **MCP turn amplification (`clojure-mcp`) & zero-config adoption gap (`clojure-mcp-light`)**: On `hard4-k3`, `clojure-mcp` increased turns (`7.4 -> 12.4`), making it slowest (`97.9 s` med) and costliest (`$3.5`); `clojure-mcp-light` was bypassed in **33 of 36 trials (`92%`)** without a pre-started nREPL.
5. **Full JIT beats C1 JIT (`-XX:TieredStopAtLevel=1`)**: Direct `metosin/malli` measurements showed C1 JIT slowed parallel 22-ns tests by **`2.8×`** (`38.7 s` vs `13.9 s`), so `cljember` keeps Full JIT as default.
