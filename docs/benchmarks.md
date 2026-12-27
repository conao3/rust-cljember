# Benchmarks

All measurements run via the reproducible [`clj-agent-bench`](../bench/README.md) runner with Claude Code Sonnet on real-world Clojure repositories checked out via `git archive` (future history stripped), `--setting-sources ""`, `--strict-mcp-config`, symmetric `--focus` permission across all arms, and `cljember v0.6.2` with `--warmup-hook`. Full per-task logs and 19-task data are in [`bench/RESULTS.md`](../bench/RESULTS.md).

In the tables below, **fg JVM** counts synchronous cold JVM launches that block the agent, and **bg JVM** counts the single background nREPL launched once and reused. Speedup ratios are higher-is-better.

### 4-Turn Human-Review Iteration (`malli.experimental.validate`)

Four consecutive turns per session via `claude -p --resume` (initial implementation plus 3 rounds of spec revisions, 3 sessions per arm, 24 turns total):

<p align="center">
  <img src="docs/assets/bench-iter.svg" alt="4-Turn Human-Review Session Time per Stage" width="960">
</p>

| Stage | `bare` Wall | `bare` Exec | `cljember` Wall | `cljember` Exec | Exec Speedup |
|---|---:|---:|---:|---:|---:|
| Turn 1: Initial | 58.7 s | 13.3 s | 50.8 s | 3.0 s | 4.4x |
| Turn 2: Review 1 | 31.9 s | 8.7 s | 23.1 s | 0.6 s | 14.5x |
| Turn 3: Review 2 | 97.4 s | 15.4 s | 52.7 s | 1.2 s | 12.8x |
| Turn 4: Review 3 | 126.1 s | 45.3 s | 70.1 s | 7.7 s | 5.9x |
| **4-Turn Total** | **314.0 s** | **82.8 s** | **196.6 s** | **12.5 s** | **6.6x** |

- **6.6x faster execution** (`82.8 s` to `12.5 s`, higher is better) and **117.4 s saved per session** (`1.6x` faster wall time).
- **3/3 sessions passed** the final hidden evaluation suite vs **0/3** for `bare`, with **0 foreground JVMs** (`0` vs `29` across 3 sessions) and lower API cost (`$1.7` vs `$1.8`).

### 4-Arm Comparison and Effort Pareto (4 Hard Tasks)

Four multi-step tasks (`malli-validate`, `malli-transform-infer`, `honeysql-618`, and `edamame-151`), 3 trials each (12 trials per row):

<p align="center">
  <img src="docs/assets/bench-hard4.svg" alt="Hard 4-Task Median Time and Effort Pareto Comparison" width="960">
</p>

| Arm (effort) | Resolved | Median Wall | Exec | fg / bg JVM | 12-Trial Cost |
|---|---:|---:|---:|---:|---:|
| `bare` (high) | 12/12 | 87.1 s | 16.7 s | 32 / 0 | $3.3 |
| `clojure-mcp` (high) | 12/12 | 97.9 s | 14.9 s | 15 / 12 | $3.5 |
| `clojure-mcp-light` (high) | 12/12 | 89.5 s | 23.7 s | 28 / 3 | $3.1 |
| **`cljember` v0.6.2 (high)** | **12/12** | **76.9 s** | **17.3 s** | **0 / 12** | **$2.8** |
| `bare` (low) | 12/12 | 59.3 s | 16.4 s | 32 / 0 | $2.5 |
| **`cljember` v0.6.2 (low)** | **12/12** | **49.5 s** | **9.9 s** | **0 / 12** | **$2.2** |

- At default `effort: high`, `cljember` is the fastest and lowest-cost of all 4 arms (`76.9 s` median wall, `$2.8`, `-17.3%` cost).
- Paired with `--effort low`, `cljember` keeps **12/12 (100%)** resolution while cutting median wall time **1.8x** (`49.5 s`) and API cost **-35.5%** (`$2.2`) vs `bare` (high), with **0** truncated tool outputs.

### Large Multi-File Tasks (`babashka/sci`, `clj-kondo`)

Three multi-file commits spanning 2 to 6 edited files across `babashka/sci` (43 ns) and `clj-kondo` (92 ns), 3 trials each (`kondo-3070` ran without a wall-clock cap so `bare` completed all 3 trials):

<p align="center">
  <img src="docs/assets/bench-deep3.svg" alt="Large Multi-File Tasks: Trial Breakdown" width="960">
</p>

| Task | Arm (effort) | Median Wall | Exec | fg JVM (3-trial) | Cost |
|---|---|---:|---:|---:|---:|
| `sci-1146` (5 files) | `bare` (high) | 184.8 s | 44.1 s | 19 | $0.6 |
| `sci-1146` (5 files) | `cljember` v0.6.2 (high) | **99.5 s** | **7.6 s** | **0** | **$0.4** |
| `sci-1146` (5 files) | `cljember` v0.6.2 (low) | **87.4 s** | 17.9 s | **0** | **$0.4** |
| `kondo-3080` (92 ns) | `bare` (high) | 182.1 s | 63.8 s | 12 | $0.5 |
| `kondo-3080` (92 ns) | `cljember` v0.6.2 (high) | **122.0 s** | **14.7 s** | **0** | **$0.4** |
| `kondo-3080` (92 ns) | `cljember` v0.6.2 (low) | **98.2 s** | 24.0 s | **0** | **$0.3** |
| `kondo-3070` (6 files) | `bare` (high) | 496.7 s | 252.1 s | 43 | $1.2 |
| `kondo-3070` (6 files) | `cljember` v0.6.2 (high) | **345.3 s** | **91.5 s** | **0** | **$1.0** |

- Execution time improves **5.8x** on `sci-1146`, **4.3x** on `kondo-3080`, and **2.8x** on `kondo-3070` (higher is better).
- On `sci-1146` and `kondo-3080`, `cljember` resolves **6/6** even at `effort: low` at roughly **2x** the wall-clock speed of `bare` (high).
