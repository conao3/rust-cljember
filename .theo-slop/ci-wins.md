# CI execution time

Source is [the successful master job at 8f81e7d](https://github.com/conao3/rust-cljember/actions/runs/51909418188/job/160491025708).
Times below use UTC log markers on 2026-12-26. No queue time is included.
The interval from starting checkout at 06:31:20.825 to post-job cleanup at
06:37:53.402 was 392.577 s. These are observed costs and conditional savings,
with no claim that a warm-cache run has already occurred.

## Two opportunities in ci.yml

1. Cache the Nix development shell dependencies. From starting nix develop
   (06:31:25.008) to the first make command (06:35:50.901) took 265.893 s.
   The logs show Lean downloads and local leanfran and leankeel builds.
   Reuse the dev shell closure via a trusted Nix binary cache keyed by store
   paths, with writes limited to trusted builds. At 60 s total for substitution
   and setup, a hit saves 205.893 s. Break-even is 265.893 s including cache
   overhead. Compare the same markers on a repeat PR with unchanged flake.lock.
   Keep make check and the separate 70.253 s nix build for package verification.
2. Cancel superseded PR runs using a concurrency group scoped to workflow
   and PR number. Use a unique run ID for master. A superseded run cancelled
   at the observed start of nix build (06:36:38.789) avoids 74.613 s through
   cleanup start, less cancellation latency. A single uninterrupted run
   saves 0 s. Do not add this scenario to the cache estimate.

The check job has no timeout. A 30 minute cap would bound stalls, with zero
savings on this successful sample. Cargo has no explicit cache either. The
19.04 s dev and 22.25 s test compiles include project work, so no independent
cache saving is counted. The final nix run smoke check took 0.605 s and
exercises flake resolution. There is no explicit --max-jobs 1.

## Release

release.yml already groups by ref and caps builds at 45 minutes and publication
at 10 minutes. Its four target builds produce distinct archives. There is
no explicit Cargo cache or single-job flag. No measured release savings.
No workflow or action reference changes in Stage 1. Adding a cache action
later would require refreshing .github/workflows/actions.lock.
