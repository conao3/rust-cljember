# Stage 1 audit of 8f81e7d

Seven findings await independent review. Only A01 through A03 were reproduced
with the native CLI. A04 through A07 are static findings. No source or test
changes are proposed for immediate application.

## Reproduction

Create a temporary project with `{:paths ["src"]}` in deps.edn and this
src/demo.clj file, preserving the line breaks.

```clojure
(ns demo)
(defn a [] 1) (defn b [] 2)
(defn helper [] 42)
(defn use-it [] [(helper) (let [helper 0] helper)])
(defn control [] [(helper) (let [local 0] local)])
```

Run `cljember code slice --output text --project-dir <fixture>` with the
arguments below. See audit.json for locations and disproof checks.

### A01 Same-line definitions collide

--symbols a,b matched only demo/a. Asking for b alone found demo/b. Both match_primary_defs and def_id identify forms by file and start line.

### A02 A nested local hides a call outside its scope

--symbols use-it,control showed no callee for use-it and demo/helper for control. The definition-wide bound set removes the earlier helper reference.

### A03 Text output exceeds the advertised byte budget

--symbols a --max-bytes 64 emitted 140 bytes including the final newline. The graph retains its last node and formatting adds headers outside the remaining body budget.

### A04 Two sorted vectors are sorted again

Both vectors come from BTreeSet<String> iteration. Filtering by membership and cloning preserve ascending order.

### A05 Reload planning computes reverse closure twice

plan_reload calls reverse_closure, then affected_tests computes the same closure over identical nodes, edges and seeds before filtering test IDs.

### A06 The timeout test can hang on a missing control connection

The server makes two blocking accepts. A missing interrupt or close leaves server.join waiting before the assertion. Socket read timeouts only apply after accept.

### A07 Two 300 ms delays fail to establish parallel execution

Ordinary passing indirect tests sleep before arithmetic. Assertions check order, counts and isolated output. A serial implementation can satisfy all three. These are not cancellation targets. Static review only.

## Coverage and limits

Five warm native repetitions reported 89 passes each and no flakes.
Twenty-two live tests returned early on each run without Clojure. The
remaining 67 ran in 3.557 s median including harness overhead. Nix was
unavailable, so make check in the development shell and nix build could
not run locally. Rustdoc warned about an unescaped path placeholder in
src/cli.rs at line 440. The API snapshot uses the executable help text.

No entire test was established as vacuous or duplicated. Keep the parallel
test for its other assertions. Excluded victim delays, readiness polling,
post-cancellation cleanup waits and deliberate TTL timing from sleep findings.
The timing evidence for the planner and workflows is in 10wh.md and ci-wins.md.
