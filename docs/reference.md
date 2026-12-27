# Reference

## Claude Code Setup

Generate the agent instruction snippet and all 3 hook entries in one command:

```sh
cljember agent init-config --target claude --output text
```

Add `--write` to merge the hooks into `<project-dir>/.claude/settings.json` directly. The merge keeps every existing key and hook, adds only the entries that are missing, and changes nothing when run again:

```sh
cljember agent init-config --target claude --write --output table
```

Without `--write`, merge the emitted hooks into `.claude/settings.json` (or `~/.claude/settings.json`) yourself:

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          { "type": "command", "command": "cljember repl warm-up --context" }
        ]
      }
    ],
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "cljember agent hook-pre-bash" }
        ]
      }
    ],
    "PostToolUse": [
      {
        "matcher": "Write|Edit|Bash",
        "hooks": [
          { "type": "command", "command": "cljember agent hook-post-edit" }
        ]
      }
    ]
  }
}
```

What each hook does:

- **`SessionStart` (`repl warm-up --context`)**: Emits the 3-command guide and cached project map (`6 to 8 ms` warm) while spawning the background nREPL and preloading high-fan-in hub namespaces (`malli.core`, etc.).
- **`PreToolUse` (`agent hook-pre-bash`)**: Active only when the hook payload `cwd` lies inside a Clojure project. There it blocks cold `clojure`, `clj`, `java ... clojure.main`, and `bin/kaocha` test runners (`-M`/`-X`/`-T` alias chains naming a `test`, `runner`, or `kaocha` alias, `kaocha.runner`, `cognitect.test-runner`, and `clj-test-runner`) and script evaluations (`-i`/`--init`, `clojure.main` `.clj`/`.cljc` files, and `clojure.main -e`), including inside `timeout`, `env`, `eval`, or `bash -c` wrappers, redirecting the agent to warm `cljember` commands. Commands using options the warm commands do not cover pass through: ClojureScript aliases (`:cljs`, shadow-cljs), Kaocha `--focus-meta` / `--skip-meta`, `--watch`, `--plugin`, and introspection flags. Prefix a command with `CLJEMBER_ALLOW_COLD_TEST=1` when a cold JVM is strictly required.
- **`PostToolUse` (`agent hook-post-edit`)**: Emits 0 tokens when valid; on delimiter or syntax errors in modified Clojure files, prints `file:line:col` and a 5-line snippet before any JVM compile.

For Codex or Gemini CLI, pass `--target codex` or `--target gemini` to `cljember agent init-config`.

## How It Works

### Project configuration (`.cljember.edn`)

From the current directory, cljember walks up to the nearest project manifest. In one directory, precedence is `deps.edn`, `project.clj`, then `bb.edn`. Use `--project-dir` to select a root explicitly.

| Manifest | Source and test roots |
| --- | --- |
| `deps.edn` | tools.deps paths and selected JVM test aliases |
| `project.clj` | Top-level `:source-paths` and `:test-paths` in `defproject` |
| `bb.edn` | `:paths` and optional `:test-paths` |

Leiningen and Babashka path declarations use literal vectors of strings. Missing source and test keys default to `["src"]` and `["test"]`, respectively. Empty vectors disable the corresponding defaults. Only paths inside the project are scanned. The managed JVM uses Clojure CLI with these additional paths. Build forms, Leiningen profiles, Babashka tasks and their dependency resolution are outside the static path reader. Use an existing JVM nREPL with `--port` when the build tool must supply the classpath.

When a repository needs explicit defaults, add an optional `.cljember.edn` file at the project root:

```clojure
{:aliases [:test :dev]
 :env {"APP_ENV" "test"}
 :exclude-test-ns [my.app.slow-integration-test]
 :scope :affected
 :lint false
 :test-macros [defflow]
 :def-macros [defcomponent]
 :recycle-threshold 25}
```

Supported keys (all optional):

- **`:aliases`**: Vector of keywords or strings activating `deps.edn` aliases when `--aliases` is not passed on the command line. Changing `.cljember.edn` automatically invalidates and restarts the managed background daemon.
- **`:transport`** selects `:tcp` (default) or `:unix` for the managed daemon. With `{:transport :unix}`, use a JDK with UNIX domain socket support (16 or later). The daemon listens on a project-specific `.sock` file under the runtime directory with mode `0600`. Session JSON gives its path in `Socket` with `Port` set to zero. The daemon ignores `.nrepl-port` in UNIX mode. An explicit `--port` still selects TCP. Startup and shutdown clean up stale sockets and preserve active listeners and other file types.
- **`:env`**: Map of string environment variables exported to the spawned managed nREPL JVM.
- **`:exclude-test-ns`**: Vector of namespace symbols or strings excluded from test discovery, `test run-changed`, and `test run-namespaces --all` (merged with CLI `--exclude-namespaces`).
- **`:scope`**: `:smart`, `:affected`, or `:direct`: the `test run-changed` scope used when `--scope` is not passed.
- **`:lint`**: `false` skips `clj-kondo` in `test run-changed` unless `--lint` is passed; `--no-lint` always skips it.
- **`:test-macros`**: Symbols of project macros that define tests like `deftest` (`(defflow name ...)`). Namespaces using them count as test namespaces.
- **`:def-macros`**: Symbols of project macros that define a var like `def` (`(defcomponent name ...)`), so their definitions are tracked for removal and redefinition.
- **`:recycle-threshold`**: Number of source files that, changed together with a `git HEAD` move, recycle the managed JVM (default `10`; `0` disables this rule).

### Kaocha suite selection

`test run-changed` maps affected test namespaces to suites in `tests.edn` by their test file paths. For example, an edit to a dependency of `orders.core-test` selects its unit tests except `slow`.

```clojure
#kaocha/v1
{:tests [{:id :unit :test-paths ["test"] :skip [orders.core-test/slow]}
         {:id :integration :test-paths ["integration"] :focus [orders.db-test]}]}
```

Each suite adds its `:test-paths` (default `["test"]`) to the scan. Global and suite `:focus` and `:skip` lists accept namespace symbols and qualified test vars. Namespaced keys `:kaocha/tests`, `:kaocha.testable/id`, `:kaocha/test-paths` and `:kaocha.filter/focus` and `:kaocha.filter/skip` are also recognized. JSON `AffectedSuites` maps suite IDs to affected vars before scope and fail-fast decisions. Overlapping suites run each selected test once. Use `--scope affected` to include indirect tests. Execution uses `clojure.test`. Kaocha plugins, namespace regexes and metadata filters are outside this selection model.

### Attaching to an existing `.nrepl-port`

When `--port <port>` is passed, `cljember` attaches to that nREPL unconditionally. In TCP mode without `--port`, a `.nrepl-port` file in the project root (for example from CIDER, Calva, or Conjure) is used only when the server behind it passes all of these checks:

1. `describe` lists the `eval` op.
2. `describe` reports both `clojure` and `java` versions, which rules out Babashka, shadow-cljs, and other runtimes.
3. `(System/getProperty "user.dir")` resolves to the project root, which rules out a JVM started in another directory.

When a check fails, `cljember` adds a warning naming the reason and uses its managed session instead.

Constraints when piggybacking on an external or `.nrepl-port` session:

- **Isolated state**: `cljember` never modifies, stops, or recycles the external JVM, and never overwrites any managed daemon state or `.touch` files under `$XDG_RUNTIME_DIR/cljember/`.
- **Managed-only features**: Automatic JVM recycling on stale protocol errors or branch switches, `.cljember.edn` `:aliases` and `:env` spawn injection, and persisted cross-invocation AST-diff `ns-unmap` / `remove-method` snapshots apply only to `cljember`-managed daemons. Changed namespaces still reload in topological order on external sessions, and vars that a reloaded source file no longer defines are removed there too, while JVM lifecycle stays under your editor's control.

### Working across local modules

Run from the workspace root to include tests that consume another module. For example, this root manifest puts the implementation in a local dependency and the tests in the workspace:

```clojure
{:paths []
 :deps {example/core {:local/root "modules/core"}}
 :aliases {:test {:extra-paths ["test"]}}}
```

With `{:paths ["src"]}` in `modules/core/deps.edn`, an edit to `modules/core/src/example/core.clj` selects `test/example/core_test.clj` and tests in other namespaces that require it:

```sh
cljember code slice --ns example.core --output text
cljember test run-changed --paths modules/core/src/example/core.clj --scope affected --output text
```

The scanner follows nested `:local/root` directories with readable `deps.edn` files and applies the selected root aliases, including replacement paths and dependency overrides. It visits each canonical module once. Selected manifests outside the workspace participate in JVM invalidation, while their sources stay outside the scan. The JVM resolves remote dependencies, exclusions, and version conflicts. Use `--project-dir` to choose the workspace explicitly from inside a module.

### Session and analysis details

- **Zero-config nREPL injection**: Injects a trailing `:__cljember_nrepl` alias via `-Sdeps` after JVM test aliases. Because `tools.deps` prioritizes the trailing `:main-opts`, existing test runners (`:test-runner`, `:runner`, and `:kaocha`) do not hijack nREPL startup. Managed lock, cache, and state files live under `$XDG_RUNTIME_DIR/cljember/` (`0600`/`0700` permissions) without writing `.nrepl-port` into the working tree, and `cljember` walks up parent directories to locate the project manifest.
- **Git-aware workspace sync and recovery**: Tracks SHA-256 hashes of `.clj` and `.cljc` files alongside `git HEAD`, `deps.edn`, `project.clj`, `bb.edn`, `tests.edn`, and `.cljember.edn`. `git restore` reloads reverted code incrementally; clean `git commit` preserves the warm JVM; a `git HEAD` move that deletes namespaces, changes a `defprotocol`, or changes 10+ files (`:recycle-threshold`) recycles the managed daemon, while bulk edits on an unchanged HEAD (a formatter run) reload incrementally. `test run-changed --since <rev>` adds the files changed since a git revision, and outside a git repository `test run-changed` falls back to the content hashes recorded at the previous sync of the managed session. A stale protocol error during `test run-changed` or `test run-namespaces` triggers one automatic managed-JVM recycle and retry; `repl eval-code` never re-runs code and instead warns with the `--fresh-session` hint.
- **JVM-side helper namespace and var sweep**: Reloads, test runs, and evaluations call a small `cljember.agent` namespace (only `clojure.core`, `clojure.string`, and `clojure.test`) that is loaded into the JVM once per helper version and answers with JSON. During a reload it marks the vars that came from the namespace's own file and are missing from the current source; vars the reload did not define again are unmapped and the namespace is loaded once more, so deleted `deftest`s stop running and code still referring to a deleted var fails to compile. A changed `defonce` keeps its value and produces a warning.
- **Disposable SHA-256 parse cache**: Test and evaluation commands reuse cached namespace metadata and definition fingerprints when SHA-256 content matches, rebuild dependency edges on each run, and leave the last successful JVM snapshot intact if a reload fails.
- **Parallel smart test execution**: Defaults to `--scope smart` (direct tests first, falling back to affected reverse dependents for internal namespaces without direct tests). Multi-namespace and `--all` runs execute across 2 to 8 threads, deferring unchanged test reloads; any namespace failing under parallel contention (`with-redefs` or shared mutable state) reruns serially, and persistent failures inline the failing `deftest` body. Full tiered JIT (C1 + C2) is enabled by default (`CLJEMBER_FAST_BOOT=1` opts into C1-only JIT).
- **Zero-JVM Tree-sitter code intelligence**: Parses `.clj` and `.cljc` files across threads in Rust. `code slice` enforces a 10 KB default budget so chained tool calls stay compact, windows monolith functions around query hits, traces `:kw` dataflow across `{:keys [...]}`, `assoc`, `get`, and `defmethod`, follows JVM reader-conditional branches, and resolves renamed `:refer` imports across the call graph and related tests.

## Commands

All commands follow AWS-CLI grammar (`cljember [global-opts] <command> <subcommand> [--param value ...]`) and support `--output json|text|table` (default `json`), `--no-color` / `--color` (ANSI codes are stripped automatically when stdout is not a terminal or `NO_COLOR` is set), comma- or space-separated `--aliases`, `file://` arguments (including `file:///dev/stdin`), `--debug`, `--version`, and `--help` at any level.

- **`json`**: One structured report whose first field is `SchemaVersion` (currently `1`).
- **`table`**: Column-aligned rows, readable without piping through `column`.
- **`text`**: The same rows as minimal tab-separated values.
- **`--debug`**: Prints the resolved project directory, aliases, source paths, session kind/port/pid, and per-phase durations to stderr as `[cljember debug] ...` lines; stdout is unchanged.

Exit codes: `0` success, `252` CLI syntax or argument validation error, `254` target Clojure failure (test, timeout, compile/eval, lint, cycle, or empty slice), `255` host or transport error.

With `--output json`, exit codes `252` and `255` print an error object on stdout (stderr stays empty); `text` and `table` print `STATUS: ERROR` and the message on stderr:

```json
{
  "SchemaVersion": 1,
  "Status": "ERROR",
  "Kind": "host",
  "ExitCode": 255,
  "Error": "deps.edn not found in /work/app (also checked project.clj and bb.edn)\nHint: pass `--project-dir <path-to-clojure-repo>` or cd into a project."
}
```

`Kind` is `syntax` for exit code `252` and `host` for `255`.

| `Status` | Exit code | Commands | Meaning |
|---|---:|---|---|
| `OK` | 0 | all | Everything requested succeeded (including runs with 0 tests; see `Warnings`) |
| `TEST_FAILED` | 254 | `test` | A test failed, errored, or its namespace failed to load |
| `TIMEOUT` | 254 | `test` | The reload, or every failing test namespace, exceeded `--timeout-ms` |
| `COMPILE_ERROR` | 254 | `test`, `repl eval-code` | A changed namespace failed to reload |
| `CYCLE_DETECTED` | 254 | `test` | The namespace dependency graph has a cycle |
| `LINT_FAILED` | 254 | `test run-changed` | `clj-kondo` reported errors |
| `EVAL_ERROR` | 254 | `repl eval-code` | The code threw, or `--ns` names a namespace that is neither loaded nor in the project |
| `EVAL_TIMEOUT` | 254 | `repl eval-code` | The evaluation exceeded `--timeout-ms` and was interrupted |
| `NOT_FOUND` | 254 | `code slice` | No definition matched |
| `ERROR` | 252, 255 | all | Argument error (`Kind: syntax`) or host error (`Kind: host`) |

Per-namespace `TestResults[].Status` is `ok`, `failed`, `exception` (load failure), `error` (unreadable result), or `timeout`. A run that executes no test stays `OK` with exit code `0` and adds a warning: `No test namespace covers: <namespaces>` when changed namespaces have no test namespace to run, or when a requested namespace ran 0 tests.

| Command | Subcommand | Description |
|---|---|---|
| `code` | `slice` | Cross-file Tree-sitter slice: `--query`, `--symbols 'ns/fn'`, or `--ns` with 1-hop call graph, `:kw` dataflow, `L<line>:` windowed source, and related `deftest`s (10 KB default cap) |
| `repl` | `warm-up` | Non-blocking background nREPL boot and hub preload (`--context` outputs cached project map for `SessionStart`, `--wait` blocks until ready) |
| `repl` | `eval-code` | Auto-reload changed namespaces in topological order and evaluate Clojure `--code` (or `file://...`) on the warm nREPL (`--ns` requires an unloaded project namespace first, `--no-sync` skips the reload so an unrelated compile error does not block the REPL, `--full-trace`) |
| `repl` | `list-sessions` | List active managed background nREPL sessions with `Status` (`ready`, `booting`, or `unresponsive`) and prune dead session state (`--detail` adds uptime, idle time, synced file count, Clojure/Java versions, and log path) |
| `repl` | `stop-session` | Stop the managed background nREPL session for a project and clean runtime files |
| `test` | `run-changed` | Reload changed namespaces (from Git status, `--since <rev>`, or explicit `--paths` files/directories) and reverse dependents, run scoped tests (`--scope smart\|direct\|affected`, `--exclude-namespaces`, `--full-trace`), and lint with `clj-kondo` (`--no-lint`) |
| `test` | `run-namespaces` | Reload changed source dependencies in dependency order and run explicit `--namespaces`, `--vars <ns/test>`, or `--all` in parallel (`--exclude-namespaces`, `--force-reload`, `--full-trace`) |
| `agent` | `init-config` | Emit 0-MCP-token agent instructions and hooks (`--target claude\|codex\|gemini`); `--write` merges the Claude Code hooks into `<project-dir>/.claude/settings.json` |
| `agent` | `hook-pre-bash` | Claude Code `PreToolUse(Bash)` hook redirecting cold `clojure`, `clj`, `java clojure.main`, and `bin/kaocha` test and script runs inside a Clojure project to warm `cljember` commands |
| `agent` | `hook-post-edit` | Claude Code `PostToolUse(Write\|Edit\|Bash)` Tree-sitter syntax and delimiter checker |

## Verified Planner

The dependency-closure and topological reload planner in [`src/planner.rs`](../src/planner.rs) is specified and proved in Lean 4, generated into Rust with [leanfran](https://github.com/conao3/lean-leanfran), and mutation-tested with [leanassay](https://github.com/conao3/lean-leanassay/tree/da091b2d76c449ecb2894de1e7f9650c5a2edb0f).

- **21/21 mutants killed** (`0` holes, `0` untested, `0` timeouts) across `reverseClosure`, `affectedTests`, and `topoSort`.
- **Unit, mock-nREPL, and live-JVM integration tests** covering Tree-sitter parsing, `.cljc` reader-conditional filtering (`:clj` / `:default`), `ns-unmap` of deleted vars and changed `defmulti`, Bencode transport limits and mid-frame timeouts, git transitions, and parallel `clojure.test` execution with serial contention retry.

## Limits and Roadmap

- Test namespaces that mutate the process working directory (such as parts of `babashka/fs`) can be excluded via `.cljember.edn` `:exclude-test-ns` or `--exclude-namespaces`.
- Editing a root namespace containing `defprotocol` or global instrumentation (such as `malli.core`) and running 30+ dependent test namespaces in one JVM can trigger stale extension interference; managed sessions recycle automatically on protocol errors during test commands, or pass `--fresh-session` explicitly.
- A `defonce`-style var created by a project macro that is not listed in `:def-macros` loses its value when its definition is removed from the source and the namespace reloads.

An archived historical grant proposal draft from the early prototype phase is kept in [`docs/clojurists-together-proposal.md`](clojurists-together-proposal.md).
