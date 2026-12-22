# cljember development

Use Rust edition 2024, clap derive, serde, serde_json, tree-sitter-clojure,
flake-parts, treefmt-nix, leanfran, leankeel, and leanassay. Keep code, tests,
commits, and documentation in English. Default branch is `master`.

## Architecture & Responsibilities

- **Lean 4 verified core (`src/planner.rs` -> `lean/` -> `.leanfran/cache/`)**:
  Pure dependency-graph reverse-closure and topological reload-plan computation.
  Proved theorems cover soundness, completeness, and monotonicity of
  `affectedTests` and reverse-closure containment + dependency ordering of
  `reloadPlan` (with explicit cycle detection). Every Rust-called generated
  function is audited with `leanassay` in `audit/Audit/Planner.lean`.
- **Rust host**:
  - `src/cli.rs`: AWS-CLI grammar (`<cli> [global opts] <command> <subcommand> [--param value ...]`),
    `--output json|text|table`, `file://` values, `help` at every level, exit codes `0/252/254/255`,
    and the `agent` command family (`agent init-config`, `agent hook-pre-bash` blocking cold
    `clojure`/`clj`/`java clojure.main` test and script runs, and `agent hook-post-edit`).
  - `src/code_intel.rs`: Zero-JVM `tree-sitter-clojure` code intelligence (`code slice` 1-hop call
    graph, `:kw` dataflow, windowed line-numbered source excerpts, and related `deftest`s), cached
    `repl warm-up --context` project map, failing `deftest` source extraction, and post-edit
    delimiter/syntax diagnostics.
  - `src/bencode.rs`: Direct TCP Bencode codec and nREPL client (zero JVM/Babashka dependency).
  - `src/deps_edn.rs`: EDN parser, `.cljember.edn` overrides (`:aliases`, `:env`, `:exclude-test-ns`),
    deterministic JVM test-alias selection, and shared trailing `-Sdeps` `:__cljember_nrepl`
    `:main-opts` spawn argument builder.
  - `src/ns_graph.rs`: Classpath-scoped, `#?(:clj ...)` reader-conditional-aware `tree-sitter-clojure`
    namespace dependency, `deftest`/`defspec`, and top-level AST definition extractor.
  - `src/daemon.rs`: `.nrepl-port` discovery, managed background nREPL daemon lifecycle in
    `$XDG_RUNTIME_DIR/cljember/`, manifest hash invalidation, idle TTL watchdog.
  - `src/runner.rs`: AST-diffed `ns-unmap` + reverse-closure topological reload + bounded
    affected test execution + `clj-kondo` check.

## Verification

- Stage generated `lean/` and `.leanfran/cache/` files alongside Lean changes.
- Run `nix develop --command cargo build` after editing embedded Lean to regenerate artifacts.
- Run `nix develop --command make check` and `nix build` before committing.
  `make check` builds the Lean proofs with `--wfail` and runs leankeel on
  `lean/LeanRustGen/Embed` using `leankeel.toml`.
- Inside `nix develop`, `NIX_BUILD_TOP` may be set and cause live-JVM integration tests to skip;
  run the full test suite including live Clojure JVM tests with:
  `nix develop -c env -u NIX_BUILD_TOP CARGO_BUILD_JOBS=4 cargo test --locked -- --test-threads=2`
- Run `nix develop --command make audit` after changing any Lean function or theorem.
  The audit uses leanassay revision `da091b2d76c449ecb2894de1e7f9650c5a2edb0f`.
- Enable the pre-commit hook with `git config core.hooksPath .githooks`.
