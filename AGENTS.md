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
    `--output json|text|table`, `file://` values, `help` at every level, exit codes `0/252/254/255`.
  - `src/bencode.rs`: Direct TCP Bencode codec and nREPL client (zero JVM/Babashka dependency).
  - `src/deps_edn.rs`: EDN parser and deterministic JVM test-alias selection + trailing `-Sdeps`
    `:__cljember_nrepl` `:main-opts` override.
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
- Run `nix develop --command make audit` after changing any Lean function or theorem.
  The audit uses leanassay revision `bec28b8c18267608db23af7d22b989170011a2d2`.
- Enable the pre-commit hook with `git config core.hooksPath .githooks`.
