# cljember development

Use Rust edition 2024, clap derive, serde, serde_json, tree-sitter-clojure,
flake-parts, treefmt-nix, leanfran, leankeel, and leanassay. Keep code, tests,
commits, and documentation in English. Default branch is `master`.

## Architecture & Responsibilities

- **Lean 4 verified core (`src/planner.rs` -> `lean/` -> `.leanfran/rust/cache/`)**:
  Pure dependency-graph reverse-closure and topological reload-plan computation.
  Proved theorems cover soundness, completeness, and monotonicity of
  `affectedTests` and reverse-closure containment + dependency ordering of
  `reloadPlan` (with explicit cycle detection). Every Rust-called generated
  function is audited with `leanassay` in `audit/Audit/Planner.lean`.
- **Rust host**:
  - `src/cli.rs`: AWS-CLI grammar (`<cli> [global opts] <command> <subcommand> [--param value ...]`),
    `--output json|text|table`, `file://` values, `help` at every level, exit codes `0/252/254/255`,
    and command dispatch.
  - `src/output.rs`: `OutputFormat`, `SchemaVersion` JSON reports and the JSON error envelope,
    column-aligned `table` and tab-separated `text` rendering, and `--debug` stderr diagnostics.
  - `src/hooks.rs`: The `agent` command family logic: `agent hook-pre-bash` (blocks cold
    `clojure`/`clj`/`java clojure.main`/`bin/kaocha` test and script runs inside a `deps.edn`
    project), `agent hook-post-edit`, and the `agent init-config --write` settings merge.
  - `src/code_intel/`: Zero-JVM `tree-sitter-clojure` code intelligence: `scan` (per-file
    analysis and project scan), `slice` (`code slice` 1-hop call graph and windowed line-numbered
    excerpts), `keyword_flow` (`:kw` dataflow), `context` (cached `repl warm-up --context` project
    map and hub namespaces), and `syntax` (failing `deftest` source extraction and post-edit
    delimiter/syntax diagnostics).
  - `src/bencode.rs`: Direct TCP Bencode codec and nREPL client (zero JVM/Babashka dependency).
  - `src/deps_edn.rs`: EDN parser, `.cljember.edn` overrides (`:aliases`, `:env`,
    `:exclude-test-ns`, `:scope`, `:lint`, `:test-macros`, `:def-macros`, `:recycle-threshold`),
    Kaocha `tests.edn` namespace skips, deterministic JVM test-alias selection, and shared trailing
    `-Sdeps` `:__cljember_nrepl` `:main-opts` spawn argument builder.
  - `src/ns_graph.rs`: Classpath-scoped, `#?(:clj ...)` reader-conditional-aware `tree-sitter-clojure`
    namespace dependency, `deftest`/`defspec`, and top-level AST definition extractor.
  - `src/daemon.rs`: Strict `.nrepl-port` discovery (`eval` op, `clojure`/`java` versions, and
    `user.dir` match), managed background nREPL daemon lifecycle in `$XDG_RUNTIME_DIR/cljember/`,
    manifest hash invalidation, idle TTL watchdog, and session listing.
  - `src/runner/`: `sync` (changed-file detection, workspace hash sync, and AST snapshots),
    `reload` (reload plan and `cljember.agent` loading), `test_exec` (`test run-changed` and
    `test run-namespaces`), `eval` (`repl eval-code`), `lint` (`clj-kondo`), and `trace` (ANSI
    stripping, stack-trace trimming, and stale-protocol detection).
- **JVM helper (`clj/src/cljember/agent.clj`)**: The `cljember.agent` namespace embedded with
  `include_str!` and loaded over nREPL: JSON-returning reload, var sweep, test, and eval helpers.
  Its `clojure.test` suite lives in `clj/test/` and runs with
  `cljember test run-namespaces --project-dir clj --namespaces cljember.agent-test`.

## Verification

- Stage generated `lean/`, `.leanfran/rust/cache/`, and `leanfran.manifest.json` files alongside Lean changes.
- Run `leanfran --lang rust sync` and `nix develop --command cargo build` after editing embedded Lean to regenerate artifacts.
- Run `nix develop --command make check` and `nix build` before committing.
  `make check` builds the Lean proofs with `--wfail` and runs leankeel on
  `lean/LeanRustGen/Embed` using `leankeel.toml`.
- Inside `nix develop`, `NIX_BUILD_TOP` may be set and cause live-JVM integration tests to skip;
  run the full test suite including live Clojure JVM tests with:
  `nix develop -c env -u NIX_BUILD_TOP CARGO_BUILD_JOBS=4 cargo test --locked -- --test-threads=2`
- Run `nix develop --command make audit` after changing any Lean function or theorem.
  The audit uses leanassay revision `da091b2d76c449ecb2894de1e7f9650c5a2edb0f`.
- Enable the pre-commit hook with `git config core.hooksPath .githooks`.
