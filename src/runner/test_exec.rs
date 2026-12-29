//! `test run-changed` and `test run-namespaces` execution.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::eval::unquote_clojure_string;
use super::lint::{LintResult, run_clj_kondo_with_timeout};
use super::reload::{
    compact_names, connect_client, defonce_warnings, forward_closure, plan_and_reload_namespaces,
    reload_via_nrepl,
};
use super::sync::{
    advance_partial_snapshots, broken_syntax_files_for, collect_removed_and_dependents,
    debug_config, debug_session, detect_git_changed_files, detect_git_changed_since,
    ensure_synced_session, is_clojure_source, is_git_work_tree, merge_synced_hashes,
    namespaces_for_files, ns_ast_diff, record_sync, resolve_explicit_paths,
};
use super::trace::{is_stale_protocol_error, strip_ansi, trim_stack_traces, truncate_output};
use crate::bencode::NreplClient;
use crate::code_intel::{FailingTestSnippet, failing_test_snippets, scan_project};
use crate::daemon::{SessionSummary, lock_project_exec, save_state_if_current, stop_session};
use crate::deps_edn::{ProjectConfig, resolve_project_config};
use crate::ns_graph::{ProjectNsGraph, scan_config_graph};
use crate::output::{debug_log, debug_phase};
use crate::planner::{PlanError, plan_reload};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TestNsResult {
    pub namespace: String,
    pub status: String,
    pub tests: u64,
    pub pass: u64,
    pub fail: u64,
    pub error: u64,
    pub output: String,
    /// Source of up to 3 failing `deftest`s (from `FAIL in (..)` / `ERROR in (..)`), so the
    /// agent sees the failing assertions without reading the test file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failing_test_sources: Vec<FailingTestSnippet>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RunChangedReport {
    pub status: String,
    pub session: SessionSummary,
    pub changed_files: Vec<String>,
    pub changed_namespaces: Vec<String>,
    pub reloaded_namespaces: Vec<String>,
    pub unmapped_symbols: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub affected_suites: BTreeMap<String, BTreeSet<String>>,
    pub affected_test_namespaces: Vec<String>,
    /// Affected test namespaces that directly test a changed namespace (run first)
    pub direct_test_namespaces: Vec<String>,
    /// Affected test namespaces not run (`--scope direct`, or fail-fast after a direct failure)
    pub skipped_test_namespaces: Vec<String>,
    pub reload_duration_ms: u64,
    pub test_duration_ms: u64,
    pub total_tests: u64,
    pub total_pass: u64,
    pub total_fail: u64,
    pub total_error: u64,
    pub test_results: Vec<TestNsResult>,
    pub lint: Option<LintResult>,
    pub warnings: Vec<String>,
    pub error_message: Option<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestScope {
    /// Direct tests only, or every affected test namespace when no direct test exists.
    Smart,
    /// Direct tests first, then every other affected test namespace.
    Affected,
    /// Direct tests only.
    Direct,
}

/// Test namespaces to run for `scope` (`(direct, indirect)` to run, plus skipped ones).
pub fn select_scoped_tests(
    scope: TestScope,
    direct: Vec<String>,
    indirect: Vec<String>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    match scope {
        TestScope::Affected => (direct, indirect, Vec::new()),
        TestScope::Direct => (direct, Vec::new(), indirect),
        TestScope::Smart if direct.is_empty() => (Vec::new(), indirect, Vec::new()),
        TestScope::Smart => (direct, Vec::new(), indirect),
    }
}

#[derive(Debug, Clone)]
pub struct RunChangedOptions {
    pub project_dir: std::path::PathBuf,
    pub explicit_paths: Vec<String>,
    /// Git revision whose diff against the working tree also counts as changed.
    pub since: Option<String>,
    pub explicit_aliases: Vec<String>,
    pub exclude_namespaces: Vec<String>,
    /// `None` uses `.cljember.edn` `:lint`, else `true`.
    pub run_lint: Option<bool>,
    pub fresh_session: bool,
    pub port_override: Option<u16>,
    pub idle_ttl_sec: u64,
    pub timeout_ms: u64,
    pub max_length: u64,
    pub max_depth: u64,
    pub max_bytes: usize,
    /// `None` uses `.cljember.edn` `:scope`, else `TestScope::Smart`.
    pub scope: Option<TestScope>,
    pub fail_fast: bool,
    pub strip_ansi: bool,
    pub full_trace: bool,
}

#[derive(Debug, Clone)]
pub struct RunNamespacesOptions {
    pub project_dir: std::path::PathBuf,
    pub namespaces: Vec<String>,
    /// Specific `deftest` vars (`ns/name`) to run instead of whole namespaces.
    pub vars: Vec<String>,
    /// Run every JVM test namespace of the project.
    pub all: bool,
    /// Test namespaces skipped by `all`.
    pub exclude_namespaces: Vec<String>,
    pub explicit_aliases: Vec<String>,
    /// Force `:reload` of the target namespaces and their project dependencies in dependency
    /// order even when unchanged.
    pub force_reload: bool,
    pub fresh_session: bool,
    pub port_override: Option<u16>,
    pub idle_ttl_sec: u64,
    pub timeout_ms: u64,
    pub max_length: u64,
    pub max_depth: u64,
    pub max_bytes: usize,
    pub strip_ansi: bool,
    pub full_trace: bool,
}

/// Split affected test namespaces (order preserved) into direct tests (namespaces that are
/// themselves changed or named `<c>-test` / `<c>-tests` for a changed namespace `c`) and the
/// remaining indirect (reverse-dependency) tests.
pub fn partition_direct_tests(
    affected_tests: &[String],
    changed_ns: &BTreeSet<String>,
) -> (Vec<String>, Vec<String>) {
    affected_tests.iter().cloned().partition(|t| {
        changed_ns.contains(t)
            || t.strip_suffix("-tests")
                .or_else(|| t.strip_suffix("-test"))
                .is_some_and(|base| changed_ns.contains(base))
    })
}

/// Warning added after a stale-protocol failure recycled the managed warm JVM.
pub const AUTO_RECYCLE_WARNING: &str =
    "Auto-recycled warm JVM after stale protocol error and retried.";

fn has_load_error(results: &[TestNsResult]) -> bool {
    results.iter().any(|r| r.status == "exception")
}

/// Managed warm JVMs (never external or `.nrepl-port` sessions, never one just cold-started)
/// may be recycled once after a stale-protocol failure.
fn recyclable_session(session: &SessionSummary) -> bool {
    session.kind == "managed" && !session.cold_started
}

fn run_report_failure_text(report: &RunChangedReport) -> String {
    let mut text = report.error_message.clone().unwrap_or_default();
    for r in report.test_results.iter().filter(|r| r.status != "ok") {
        text.push('\n');
        text.push_str(&r.output);
    }
    text
}

/// Run `once`; if it failed with a stale-protocol error on a recyclable managed warm JVM, stop
/// that JVM and retry exactly once on a freshly spawned one.
fn with_stale_protocol_recycle<O: Clone, R>(
    opts: &O,
    project_dir: &Path,
    once: impl Fn(&O) -> Result<R, String>,
    failure: impl Fn(&R) -> Option<(SessionSummary, String)>,
    set_fresh: impl Fn(&mut O),
    warnings: impl Fn(&mut R) -> &mut Vec<String>,
) -> Result<R, String> {
    let report = once(opts)?;
    let Some((session, text)) = failure(&report) else {
        return Ok(report);
    };
    if !recyclable_session(&session) || !is_stale_protocol_error(&text) {
        return Ok(report);
    }
    let _ = stop_session(project_dir);
    let mut retry_opts = opts.clone();
    set_fresh(&mut retry_opts);
    let mut retried = once(&retry_opts)?;
    warnings(&mut retried).push(AUTO_RECYCLE_WARNING.to_string());
    Ok(retried)
}

pub fn execute_run_changed(opts: &RunChangedOptions) -> Result<RunChangedReport, String> {
    with_stale_protocol_recycle(
        opts,
        &opts.project_dir,
        execute_run_changed_once,
        |r: &RunChangedReport| {
            (r.status != "OK").then(|| (r.session.clone(), run_report_failure_text(r)))
        },
        |o| o.fresh_session = true,
        |r| &mut r.warnings,
    )
}

fn execute_run_changed_once(opts: &RunChangedOptions) -> Result<RunChangedReport, String> {
    let t0 = Instant::now();
    validate_namespace_list(&opts.exclude_namespaces, "--exclude-namespaces")?;
    let cfg = resolve_project_config(
        &opts.project_dir,
        &opts.explicit_aliases,
        &opts.exclude_namespaces,
    )?;
    debug_config(&opts.project_dir, &cfg);
    let scope = opts.scope.unwrap_or(match cfg.scope.as_deref() {
        Some("affected") => TestScope::Affected,
        Some("direct") => TestScope::Direct,
        _ => TestScope::Smart,
    });
    let run_lint = opts.run_lint.or(cfg.lint).unwrap_or(true);
    let _exec_lock = if opts.port_override.is_none() {
        Some(lock_project_exec(&opts.project_dir)?)
    } else {
        None
    };
    let t_scan = Instant::now();
    let graph = scan_config_graph(&opts.project_dir, &cfg)?;
    debug_phase("scan", t_scan);

    let mut warnings = graph.warnings.clone();
    let t_session = Instant::now();
    let (session, mut state_opt, state_path, sync) = ensure_synced_session(
        &opts.project_dir,
        &cfg,
        Some(&graph),
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        &mut warnings,
    )?;
    debug_session(&session);
    debug_phase("session", t_session);

    let (mut changed_files, mut deleted_files) = if !opts.explicit_paths.is_empty() {
        resolve_explicit_paths(
            &opts.project_dir,
            &opts.explicit_paths,
            state_opt.as_ref(),
            &mut warnings,
        )?
    } else if is_git_work_tree(&opts.project_dir) {
        let (mut changed, mut deleted) = detect_git_changed_files(&opts.project_dir)?;
        if let Some(since) = &opts.since {
            let (since_changed, since_deleted) =
                detect_git_changed_since(&opts.project_dir, since)?;
            changed.extend(since_changed);
            deleted.extend(since_deleted);
            // A file deleted since the revision and recreated in the working tree is a change.
            deleted.retain(|rel| !opts.project_dir.join(rel).is_file());
            changed.retain(|rel| opts.project_dir.join(rel).is_file());
        }
        (changed, deleted)
    } else if opts.since.is_some() {
        return Err(format!(
            "--since needs a git repository, and {} is not inside one\nHint: pass `--paths src,test` instead.",
            opts.project_dir.display()
        ));
    } else if sync.is_some() {
        // No git: the content hashes recorded at the last sync of the managed session (merged
        // below) are the only change signal.
        warnings.push(
            "Not a git repository: changes are detected by content hash against the last cljember sync of this session; pass --paths to name files explicitly."
                .to_string(),
        );
        (Vec::new(), Vec::new())
    } else {
        return Err(format!(
            "{} is not inside a git repository and the nREPL session is not managed by cljember, so changed files cannot be detected\nHint: pass `--paths src,test` or run `cljember test run-namespaces --all`.",
            opts.project_dir.display()
        ));
    };

    // Files whose bytes differ from what the warm JVM last loaded (e.g. `git restore`) are
    // stale even when `git status` reports a clean tree.
    if let Some(sync) = &sync
        && opts.explicit_paths.is_empty()
    {
        changed_files.extend(sync.diff.changed_files.iter().cloned());
        changed_files.sort();
        changed_files.dedup();
        deleted_files.extend(sync.diff.deleted_files.iter().cloned());
        deleted_files.sort();
        deleted_files.dedup();
    }

    let broken_files = broken_syntax_files_for(&opts.project_dir, &graph, &changed_files);
    let mut changed_ns = namespaces_for_files(&graph, &changed_files);
    for rel in &changed_files {
        let norm = rel.trim_start_matches("./").replace('\\', "/");
        if is_clojure_source(&norm)
            && !graph.ns_by_rel_path.contains_key(&norm)
            && !graph.syntax_error_files.contains(&norm)
        {
            warnings.push(format!(
                "Changed file `{norm}` did not map to any project namespace."
            ));
        }
    }
    let (removed_ns, deleted_dependents) = collect_removed_and_dependents(
        state_opt.as_ref(),
        &graph,
        &deleted_files,
        &cfg.active_paths,
    );
    changed_ns.extend(deleted_dependents);
    let mut unmap_pairs: Vec<(String, String)> = Vec::new();
    let mut remove_methods: Vec<(String, String, String)> = Vec::new();

    if let Some(st) = &state_opt {
        // AST-diff changed namespaces for deleted def* / modified defmulti / modified defprotocol
        for ns in &changed_ns {
            if let Some(diff) = ns_ast_diff(st, &graph, ns) {
                for sym in diff.unmap_syms {
                    unmap_pairs.push((ns.clone(), sym));
                }
                for (sym, dispatch) in diff.remove_methods {
                    remove_methods.push((ns.clone(), sym, dispatch));
                }
                if diff.protocol_or_type_changed && diff.has_defonce {
                    warnings.push(format!(
                        "Namespace `{ns}` modified a defprotocol/deftype/defrecord alongside defonce; pass --fresh-session if stale instances persist."
                    ));
                }
                warnings.extend(defonce_warnings(ns, &diff.changed_defonce));
            }
        }
    }

    let plan = match plan_reload(
        &graph.all_namespaces,
        &graph.deps,
        &graph.test_namespaces,
        &changed_ns,
    ) {
        Ok(p) => p,
        Err(PlanError::CycleDetected { namespaces }) => {
            return Ok(RunChangedReport {
                status: "CYCLE_DETECTED".to_string(),
                session,
                changed_files,
                changed_namespaces: changed_ns.into_iter().collect(),
                reloaded_namespaces: Vec::new(),
                unmapped_symbols: Vec::new(),
                affected_suites: BTreeMap::new(),
                affected_test_namespaces: Vec::new(),
                direct_test_namespaces: Vec::new(),
                skipped_test_namespaces: Vec::new(),
                reload_duration_ms: 0,
                test_duration_ms: 0,
                total_tests: 0,
                total_pass: 0,
                total_fail: 0,
                total_error: 0,
                test_results: Vec::new(),
                lint: None,
                warnings,
                error_message: Some(format!(
                    "Namespace dependency cycle detected among: {}",
                    namespaces.join(", ")
                )),
                elapsed_ms: t0.elapsed().as_millis() as u64,
            });
        }
    };

    let t_lint = Instant::now();
    let lint_res = if run_lint {
        run_clj_kondo_with_timeout(
            &opts.project_dir,
            &changed_files,
            Duration::from_millis(opts.timeout_ms.max(1)),
        )
    } else {
        None
    };
    debug_phase("lint", t_lint);

    let impact = cfg.kaocha.select(
        &opts.project_dir,
        &graph,
        &plan.affected_tests,
        &cfg.def_macros.test_macros,
    );
    let (direct_tests, indirect_tests) = partition_direct_tests(&impact.namespaces, &changed_ns);
    let (run_direct, indirect_tests, mut skipped_tests) =
        select_scoped_tests(scope, direct_tests.clone(), indirect_tests);
    // Only the tests that may run are force-(re)loaded; skipped ones reload only if loaded.
    let runnable: Vec<String> = run_direct
        .iter()
        .chain(indirect_tests.iter())
        .cloned()
        .collect();
    // Lazy test reload: loaded test namespaces outside the forward closure of the tests run now
    // are deferred (recorded dirty) instead of reloaded; deferred ones in the closure are flushed.
    let closure = forward_closure(&graph, &runnable);
    let dirty_in_scope: BTreeSet<String> = state_opt
        .as_ref()
        .map(|st| {
            st.dirty_test_ns
                .iter()
                .filter(|ns| closure.contains(*ns) && graph.all_namespaces.contains(*ns))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let mut reload_input = changed_ns.clone();
    if let Some(st) = &state_opt {
        for ns in dirty_in_scope.difference(&changed_ns) {
            if let Some(diff) = ns_ast_diff(st, &graph, ns) {
                unmap_pairs.extend(diff.unmap_syms.into_iter().map(|sym| (ns.clone(), sym)));
                remove_methods.extend(
                    diff.remove_methods
                        .into_iter()
                        .map(|(sym, dispatch)| (ns.clone(), sym, dispatch)),
                );
            }
        }
    }
    reload_input.extend(dirty_in_scope);
    let full_order = if reload_input.len() > changed_ns.len() {
        plan_reload(
            &graph.all_namespaces,
            &graph.deps,
            &graph.test_namespaces,
            &reload_input,
        )
        .map(|p| p.reload_order)
        .unwrap_or_else(|_| plan.reload_order.clone())
    } else {
        plan.reload_order.clone()
    };
    let (reload_order, deferred) = split_deferred_tests(&graph, full_order, Some(&closure));
    unmap_pairs.retain(|(ns, _)| !deferred.contains(ns));
    remove_methods.retain(|(ns, _, _)| !deferred.contains(ns));

    if !changed_ns.is_empty() && runnable.is_empty() {
        warnings.push(format!(
            "No test namespace covers: {}",
            compact_names(changed_ns.iter(), 10)
        ));
    }

    let mut client = connect_client(&session, opts.timeout_ms, &mut warnings)?;
    let reload_out = reload_via_nrepl(
        &mut client,
        Some(&graph),
        &removed_ns,
        &unmap_pairs,
        &remove_methods,
        &broken_files,
        &changed_ns,
        &reload_order,
        &runnable,
        opts.max_bytes,
    )?;
    let reload_ms = reload_out.duration_ms;
    debug_log(format!("phase reload: {reload_ms} ms"));
    let reload_timed_out = reload_out.timed_out;
    let reload_err = reload_out.error;
    let raw_cap = raw_test_output_cap(opts.max_bytes, opts.full_trace);
    let mut test_results = Vec::new();
    let t_test = Instant::now();
    if reload_err.is_none() {
        test_results = run_selected(&mut client, &run_direct, &impact.restricted, raw_cap)?;
        let direct_failed = test_results.iter().any(|r| r.status != "ok");
        if indirect_tests.is_empty() {
            // Nothing else to run.
        } else if opts.fail_fast && direct_failed {
            warnings.push(format!(
                "Fail-fast: skipped {} indirect test namespace(s) after a direct test failure; pass --no-fail-fast to run them.",
                indirect_tests.len()
            ));
            skipped_tests.extend(indirect_tests);
        } else if indirect_tests.len() > 1 && impact.restricted.is_empty() {
            test_results.extend(run_tests_parallel_with_retry(
                &mut client,
                &indirect_tests,
                raw_cap,
                opts.timeout_ms,
                &mut warnings,
            )?);
        } else {
            test_results.extend(run_selected(
                &mut client,
                &indirect_tests,
                &impact.restricted,
                raw_cap,
            )?);
        }
    }
    let test_ms = t_test.elapsed().as_millis() as u64;
    debug_log(format!("phase test: {test_ms} ms"));
    let reload_err = reload_err.map(|e| if opts.strip_ansi { strip_ansi(&e) } else { e });
    postprocess_test_results(
        &mut test_results,
        &graph.all_namespaces,
        opts.strip_ansi,
        opts.full_trace,
        opts.max_bytes,
    );
    attach_failing_test_sources(&opts.project_dir, &cfg, &mut test_results);

    // Update AST snapshots (and, for managed sessions, the synced file hashes) only when the
    // reload succeeded.
    // A test namespace that failed to compile/load leaves the tree unsynced, so the next run
    // re-attempts the reload once the error is fixed.
    let load_failed = has_load_error(&test_results);
    if let Some(st) = state_opt.as_mut() {
        if reload_err.is_none() && !load_failed {
            st.dirty_test_ns = next_dirty_tests(&st.dirty_test_ns, &deferred, &closure, &graph);
            match sync {
                Some(sync) => {
                    let hashes = if opts.explicit_paths.is_empty() {
                        sync.curr_hashes
                    } else if st.file_hashes.is_empty() {
                        // First sync with --paths: files edited since spawn that were not
                        // reloaded stay unrecorded, so the next command still reloads them.
                        let mut h = sync.curr_hashes;
                        for rel in &sync.diff.changed_files {
                            if !changed_files.contains(rel) {
                                h.remove(rel);
                            }
                        }
                        h
                    } else {
                        // Only the explicit paths (and deletions) were reloaded; keep the old
                        // hashes for the rest so their pending changes are still detected.
                        merge_synced_hashes(
                            &st.file_hashes,
                            &sync.curr_hashes,
                            &changed_files,
                            &deleted_files,
                        )
                    };
                    let explicit = !opts.explicit_paths.is_empty();
                    record_sync(
                        st,
                        &graph,
                        hashes,
                        sync.curr_head,
                        &removed_ns,
                        explicit.then_some((&changed_files, &deleted_files)),
                    );
                }
                None => advance_partial_snapshots(st, &graph, &removed_ns, &reload_order),
            }
        } else {
            st.pending_reload
                .extend(changed_files.iter().chain(&deleted_files).cloned());
            advance_partial_snapshots(
                st,
                &graph,
                &reload_out.completed_removed,
                &reload_out.completed_reloaded,
            );
        }
        let _ = save_state_if_current(&opts.project_dir, &state_path, st);
    }

    let total_tests: u64 = test_results.iter().map(|r| r.tests).sum();
    let total_pass: u64 = test_results.iter().map(|r| r.pass).sum();
    let total_fail: u64 = test_results.iter().map(|r| r.fail).sum();
    let total_error: u64 = test_results.iter().map(|r| r.error).sum();
    let lint_failed = lint_res.as_ref().is_some_and(|l| l.errors > 0);

    let status = if reload_timed_out {
        "TIMEOUT"
    } else if reload_err.is_some() {
        "COMPILE_ERROR"
    } else if let Some(test_status) = failed_test_status(&test_results) {
        test_status
    } else if lint_failed {
        "LINT_FAILED"
    } else {
        "OK"
    };
    let mut unmapped_symbols: Vec<String> = unmap_pairs
        .into_iter()
        .map(|(ns, sym)| format!("{ns}/{sym}"))
        .collect();
    for sym in reload_out.swept {
        if !unmapped_symbols.contains(&sym) {
            unmapped_symbols.push(sym);
        }
    }

    Ok(RunChangedReport {
        status: status.to_string(),
        session,
        changed_files,
        changed_namespaces: changed_ns.into_iter().collect(),
        reloaded_namespaces: reload_order,
        unmapped_symbols,
        affected_suites: impact.suites,
        affected_test_namespaces: impact.namespaces,
        direct_test_namespaces: direct_tests,
        skipped_test_namespaces: skipped_tests,
        reload_duration_ms: reload_ms,
        test_duration_ms: test_ms,
        total_tests,
        total_pass,
        total_fail,
        total_error,
        test_results,
        lint: lint_res,
        warnings,
        error_message: reload_err,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

pub fn execute_run_namespaces(opts: &RunNamespacesOptions) -> Result<RunChangedReport, String> {
    with_stale_protocol_recycle(
        opts,
        &opts.project_dir,
        execute_run_namespaces_once,
        |r: &RunChangedReport| {
            (r.status != "OK").then(|| (r.session.clone(), run_report_failure_text(r)))
        },
        |o| o.fresh_session = true,
        |r| &mut r.warnings,
    )
}

fn execute_run_namespaces_once(opts: &RunNamespacesOptions) -> Result<RunChangedReport, String> {
    let t0 = Instant::now();
    validate_namespace_list(&opts.namespaces, "--namespaces")?;
    validate_namespace_list(&opts.exclude_namespaces, "--exclude-namespaces")?;
    let vars_by_ns = group_vars_by_ns(&opts.vars)?;
    let cfg = resolve_project_config(
        &opts.project_dir,
        &opts.explicit_aliases,
        &opts.exclude_namespaces,
    )?;
    debug_config(&opts.project_dir, &cfg);
    let _exec_lock = if opts.port_override.is_none() {
        Some(lock_project_exec(&opts.project_dir)?)
    } else {
        None
    };
    let mut warnings = Vec::new();
    let graph = match scan_config_graph(&opts.project_dir, &cfg) {
        Ok(g) => {
            warnings.extend(g.warnings.iter().cloned());
            Some(g)
        }
        Err(e) => {
            if opts.all {
                return Err(format!("--all needs the project namespace graph: {e}"));
            }
            warnings.push(format!(
                "Workspace namespace scan failed; dependency reload skipped: {e}"
            ));
            None
        }
    };
    let excluded: BTreeSet<&str> = opts.exclude_namespaces.iter().map(String::as_str).collect();
    let mut namespaces: Vec<String> = Vec::new();
    if opts.all
        && let Some(g) = &graph
    {
        namespaces.extend(
            g.test_namespaces
                .iter()
                .filter(|ns| !excluded.contains(ns.as_str()))
                .cloned(),
        );
    }
    for ns in opts.namespaces.iter().chain(vars_by_ns.keys()) {
        let ns = ns.trim();
        if ns.is_empty() || namespaces.iter().any(|n| n == ns) {
            continue;
        }
        let in_graph = graph
            .as_ref()
            .is_some_and(|g| g.all_namespaces.contains(ns));
        if !in_graph && non_jvm_namespace(&opts.project_dir, &cfg.active_paths, ns) {
            warnings.push(format!(
                "Skipped `{ns}`: only a non-JVM (.cljs/.cljd) source exists for it."
            ));
            continue;
        }
        namespaces.push(ns.to_string());
    }
    let (session, mut state_opt, state_path, sync) = ensure_synced_session(
        &opts.project_dir,
        &cfg,
        graph.as_ref(),
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        &mut warnings,
    )?;
    debug_session(&session);
    let _ = (opts.max_length, opts.max_depth);
    let explicit_set: BTreeSet<String> = namespaces.iter().cloned().collect();
    let closure = graph.as_ref().map(|g| forward_closure(g, &namespaces));
    let mut client = connect_client(&session, opts.timeout_ms, &mut warnings)?;
    let mut reload = plan_and_reload_namespaces(
        &mut client,
        &opts.project_dir,
        &cfg.active_paths,
        state_opt.as_ref(),
        graph.as_ref(),
        sync.as_ref(),
        &namespaces,
        &explicit_set,
        closure.as_ref(),
        opts.all,
        opts.force_reload,
        opts.max_bytes,
    )?;
    if reload.cycle_detected {
        return Ok(RunChangedReport {
            status: "CYCLE_DETECTED".to_string(),
            session,
            changed_files: reload.changed_files,
            changed_namespaces: reload.changed_namespaces,
            reloaded_namespaces: Vec::new(),
            unmapped_symbols: Vec::new(),
            affected_suites: BTreeMap::new(),
            affected_test_namespaces: namespaces,
            direct_test_namespaces: Vec::new(),
            skipped_test_namespaces: Vec::new(),
            reload_duration_ms: reload.reload_ms,
            test_duration_ms: 0,
            total_tests: 0,
            total_pass: 0,
            total_fail: 0,
            total_error: 0,
            test_results: Vec::new(),
            lint: None,
            warnings,
            error_message: reload.error,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        });
    }
    warnings.append(&mut reload.warnings);
    let reload_list = reload.reloaded_namespaces;
    let reload_ms = reload.reload_ms;
    debug_log(format!("phase reload: {reload_ms} ms"));
    let reload_timed_out = reload.timed_out;
    let reload_err = reload
        .error
        .map(|e| if opts.strip_ansi { strip_ansi(&e) } else { e });
    let raw_cap = raw_test_output_cap(opts.max_bytes, opts.full_trace);
    let t_test = Instant::now();
    let mut test_results = if reload_err.is_some() {
        Vec::new()
    } else if vars_by_ns.is_empty() {
        if namespaces.len() > 1 {
            run_tests_parallel_with_retry(
                &mut client,
                &namespaces,
                raw_cap,
                opts.timeout_ms,
                &mut warnings,
            )?
        } else {
            run_tests_serial(&mut client, &namespaces, raw_cap)?
        }
    } else {
        run_selected(&mut client, &namespaces, &vars_by_ns, raw_cap)?
    };
    let test_ms = t_test.elapsed().as_millis() as u64;
    debug_log(format!("phase test: {test_ms} ms"));
    let empty_tests: Vec<&str> = test_results
        .iter()
        .filter(|r| r.status == "ok" && r.tests == 0)
        .map(|r| r.namespace.as_str())
        .collect();
    if !empty_tests.is_empty() {
        warnings.push(format!(
            "No test namespace covers: {} (0 tests ran there)",
            compact_names(empty_tests.iter(), 10)
        ));
    }
    let empty_ns = BTreeSet::new();
    let project_ns = graph
        .as_ref()
        .map(|g| &g.all_namespaces)
        .unwrap_or(&empty_ns);
    postprocess_test_results(
        &mut test_results,
        project_ns,
        opts.strip_ansi,
        opts.full_trace,
        opts.max_bytes,
    );
    // A test namespace that failed to compile/load leaves the tree unsynced, so the next run
    // re-attempts the reload once the error is fixed.
    if let (Some(graph), Some(st)) = (&graph, state_opt.as_mut()) {
        if reload_err.is_none() && !has_load_error(&test_results) {
            if let (Some(sync), Some(closure)) = (sync, &closure) {
                st.dirty_test_ns =
                    next_dirty_tests(&st.dirty_test_ns, &reload.deferred, closure, graph);
                record_sync(
                    st,
                    graph,
                    sync.curr_hashes,
                    sync.curr_head,
                    &reload.removed_namespaces,
                    None,
                );
            }
        } else {
            if let Some(sync) = sync {
                st.pending_reload.extend(sync.diff.changed_files);
                st.pending_reload.extend(sync.diff.deleted_files);
            }
            advance_partial_snapshots(
                st,
                graph,
                &reload.completed_removed,
                &reload.completed_reloaded,
            );
        }
    }
    if let Some(st) = state_opt.as_ref() {
        let _ = save_state_if_current(&opts.project_dir, &state_path, st);
    }
    attach_failing_test_sources(&opts.project_dir, &cfg, &mut test_results);
    let total_tests: u64 = test_results.iter().map(|r| r.tests).sum();
    let total_pass: u64 = test_results.iter().map(|r| r.pass).sum();
    let total_fail: u64 = test_results.iter().map(|r| r.fail).sum();
    let total_error: u64 = test_results.iter().map(|r| r.error).sum();

    let status = if reload_timed_out {
        "TIMEOUT"
    } else if reload_err.is_some() {
        "COMPILE_ERROR"
    } else {
        failed_test_status(&test_results).unwrap_or("OK")
    };

    Ok(RunChangedReport {
        status: status.to_string(),
        session,
        changed_files: reload.changed_files,
        changed_namespaces: reload.changed_namespaces,
        reloaded_namespaces: reload_list,
        unmapped_symbols: reload.unmapped_symbols,
        affected_suites: BTreeMap::new(),
        affected_test_namespaces: namespaces,
        direct_test_namespaces: Vec::new(),
        skipped_test_namespaces: Vec::new(),
        reload_duration_ms: reload_ms,
        test_duration_ms: test_ms,
        total_tests,
        total_pass,
        total_fail,
        total_error,
        test_results,
        lint: None,
        warnings,
        error_message: reload_err,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

/// Top-level status for failing test results: `TIMEOUT` when every failing namespace timed out,
/// `TEST_FAILED` otherwise, `None` when all passed.
fn failed_test_status(results: &[TestNsResult]) -> Option<&'static str> {
    let mut failing = results
        .iter()
        .filter(|r| r.status != "ok" || r.fail > 0 || r.error > 0);
    let first = failing.next()?;
    if first.status == "timeout" && failing.all(|r| r.status == "timeout") {
        Some("TIMEOUT")
    } else {
        Some("TEST_FAILED")
    }
}

/// Whether `ns` has only a non-JVM (`.cljs` / `.cljd`) source file under the active paths.
fn non_jvm_namespace(project_dir: &Path, active_paths: &[String], ns: &str) -> bool {
    let stem = ns.replace('.', "/").replace('-', "_");
    active_paths.iter().any(|p| {
        ["cljs", "cljd"]
            .iter()
            .any(|ext| project_dir.join(p).join(format!("{stem}.{ext}")).is_file())
    })
}

/// Split a reload order into the namespaces to reload now and the test namespaces deferred
/// because they lie outside `closure` (the forward closure of the tests being run).
/// `None` defers nothing.
pub(super) fn split_deferred_tests(
    graph: &ProjectNsGraph,
    order: Vec<String>,
    closure: Option<&BTreeSet<String>>,
) -> (Vec<String>, BTreeSet<String>) {
    let Some(closure) = closure else {
        return (order, BTreeSet::new());
    };
    let mut deferred = BTreeSet::new();
    let now = order
        .into_iter()
        .filter(|ns| {
            let defer = graph.test_namespaces.contains(ns) && !closure.contains(ns);
            if defer {
                deferred.insert(ns.clone());
            }
            !defer
        })
        .collect();
    (now, deferred)
}

/// Dirty test namespaces after a successful sync: previously dirty plus newly deferred ones,
/// minus those inside `closure` (reloaded now or loaded fresh by the runner) and deleted ones.
fn next_dirty_tests(
    prev: &BTreeSet<String>,
    deferred: &BTreeSet<String>,
    closure: &BTreeSet<String>,
    graph: &ProjectNsGraph,
) -> BTreeSet<String> {
    prev.union(deferred)
        .filter(|ns| !closure.contains(*ns) && graph.all_namespaces.contains(*ns))
        .cloned()
        .collect()
}

/// Inline the failing `deftest` sources (tree-sitter lookup, no JVM) into failed results.
fn attach_failing_test_sources(
    project_dir: &Path,
    cfg: &ProjectConfig,
    results: &mut [TestNsResult],
) {
    let needs = |r: &TestNsResult| {
        r.status != "ok" && (r.output.contains("FAIL in (") || r.output.contains("ERROR in ("))
    };
    if !results.iter().any(needs) {
        return;
    }
    let Ok(intel) = scan_project(project_dir, cfg) else {
        return;
    };
    for r in results.iter_mut().filter(|r| needs(r)) {
        if let Some(file) = intel.file_for_ns(&r.namespace) {
            r.failing_test_sources = failing_test_snippets(file, &r.output);
        }
    }
}

#[derive(Debug, Deserialize)]
struct AgentTestResult {
    status: String,
    #[serde(default)]
    test: u64,
    #[serde(default)]
    pass: u64,
    #[serde(default)]
    fail: u64,
    #[serde(default)]
    error: u64,
    #[serde(default)]
    output: String,
}

impl AgentTestResult {
    fn into_result(self, tns: &str) -> TestNsResult {
        TestNsResult {
            namespace: tns.to_string(),
            status: self.status,
            tests: self.test,
            pass: self.pass,
            fail: self.fail,
            error: self.error,
            output: self.output.trim().to_string(),
            failing_test_sources: Vec::new(),
        }
    }
}

fn parse_test_result(tns: &str, raw: &str) -> Option<TestNsResult> {
    serde_json::from_str::<AgentTestResult>(raw)
        .ok()
        .map(|r| r.into_result(tns))
}

fn error_result(tns: &str, output: String) -> TestNsResult {
    TestNsResult {
        namespace: tns.to_string(),
        status: "error".to_string(),
        tests: 0,
        pass: 0,
        fail: 0,
        error: 1,
        output: output.trim().to_string(),
        failing_test_sources: Vec::new(),
    }
}

fn timeout_result(tns: &str, timeout_ms: u128) -> TestNsResult {
    TestNsResult {
        namespace: tns.to_string(),
        status: "timeout".to_string(),
        tests: 0,
        pass: 0,
        fail: 0,
        error: 1,
        output: format!("Test namespace `{tns}` timed out after {timeout_ms} ms."),
        failing_test_sources: Vec::new(),
    }
}

/// Worst-case wire byte budget for an nREPL `pr-str` string value whose Clojure `(count ...)`
/// is already bounded to `max_bytes` UTF-16 code units.
///
/// The value is a JSON document printed with `pr-str`: a code unit expands to at most 3 UTF-8
/// bytes, a quote or backslash to 4 bytes (`\"` in JSON, then `\\\"` on the wire), and a control
/// character to 7 (`\u001b` in JSON, with its backslash doubled on the wire), so
/// `8 * max_bytes + 4096` per namespace guarantees `NreplClient::eval` never drops a bounded
/// result due to escaping expansion.
pub fn test_wire_budget(max_bytes: usize, ns_count: usize) -> usize {
    max_bytes
        .saturating_mul(8)
        .saturating_add(4096)
        .saturating_mul(ns_count.max(1))
}

pub(super) fn fallback_error_output(resp: &crate::bencode::EvalResponse) -> String {
    let mut parts = Vec::new();
    if let Some(ex) = resp.ex.as_deref().filter(|s| !s.trim().is_empty()) {
        parts.push(ex.trim().to_string());
    }
    if let Some(rex) = resp.root_ex.as_deref().filter(|s| !s.trim().is_empty())
        && resp.ex.as_deref() != Some(rex)
    {
        parts.push(format!("root-ex: {}", rex.trim()));
    }
    if !resp.stderr.trim().is_empty() {
        parts.push(resp.stderr.trim().to_string());
    }
    if !resp.stdout.trim().is_empty() {
        parts.push(resp.stdout.trim().to_string());
    }
    if resp.truncated {
        parts.push("(nREPL response truncated before envelope could be parsed)".to_string());
    }
    if parts.is_empty() {
        format!(
            "(unparseable nREPL test envelope; values={})",
            resp.values.len()
        )
    } else {
        parts.join("\n")
    }
}

/// Run test namespaces one at a time (in order) in the warm JVM. A namespace exceeding the
/// client timeout is interrupted and reported with status `timeout`; the remaining namespaces
/// run on a fresh connection.
fn run_selected(
    client: &mut NreplClient,
    namespaces: &[String],
    vars_by_ns: &BTreeMap<String, Vec<String>>,
    raw_cap: usize,
) -> Result<Vec<TestNsResult>, String> {
    if vars_by_ns.is_empty() {
        return run_tests_serial(client, namespaces, raw_cap);
    }
    let mut out = Vec::new();
    for ns in namespaces {
        out.extend(match vars_by_ns.get(ns) {
            Some(vars) => run_test_vars(client, ns, vars, raw_cap)?,
            None => run_tests_serial(client, std::slice::from_ref(ns), raw_cap)?,
        });
    }
    Ok(out)
}

fn run_tests_serial(
    client: &mut NreplClient,
    test_namespaces: &[String],
    max_bytes: usize,
) -> Result<Vec<TestNsResult>, String> {
    let wire_budget = test_wire_budget(max_bytes, 1);
    let mut results = Vec::new();
    for tns in test_namespaces {
        if !is_valid_namespace_symbol(tns) {
            return Err(format!("invalid test namespace symbol: `{tns}`"));
        }
        let test_expr = format!("(cljember.agent/run-test-ns-json '{tns} {max_bytes})");
        let resp = match client.eval(&test_expr, None, wire_budget) {
            Ok(resp) => resp,
            Err(_) if client.timed_out() => {
                results.push(timeout_result(tns, client.timeout().as_millis()));
                client.reconnect()?;
                continue;
            }
            Err(e) => return Err(e),
        };
        let parsed = resp
            .values
            .last()
            .and_then(|raw| parse_test_result(tns, &unquote_clojure_string(raw)));
        results.push(parsed.unwrap_or_else(|| error_result(tns, fallback_error_output(&resp))));
    }
    Ok(results)
}

/// Run test namespaces in parallel, then re-run parallel failures serially for the verdict:
/// tests sharing global JVM state (with-redefs, registries, instrumentation) can fail
/// spuriously when interleaved.
fn run_tests_parallel_with_retry(
    client: &mut NreplClient,
    test_namespaces: &[String],
    max_bytes: usize,
    timeout_ms: u64,
    warnings: &mut Vec<String>,
) -> Result<Vec<TestNsResult>, String> {
    let mut parallel = run_tests_parallel(client, test_namespaces, max_bytes, timeout_ms)?;
    let failed: Vec<String> = parallel
        .iter()
        .filter(|r| r.status != "ok" && r.status != "timeout")
        .map(|r| r.namespace.clone())
        .collect();
    if failed.is_empty() {
        return Ok(parallel);
    }
    for rerun in run_tests_serial(client, &failed, max_bytes)? {
        if rerun.status == "ok" {
            warnings.push(format!(
                "Namespace `{}` failed under parallel execution but passed when re-run serially (shared global state between test namespaces).",
                rerun.namespace
            ));
        }
        if let Some(slot) = parallel.iter_mut().find(|r| r.namespace == rerun.namespace) {
            *slot = rerun;
        }
    }
    Ok(parallel)
}

/// Run test namespaces concurrently in the warm JVM on a bounded fixed thread pool
/// (`clamp(available cores, 2, 8)` threads, at most one per namespace). Namespaces are loaded serially first (concurrent `require` is not
/// safe); each task binds its own `*test-out*` StringWriter. Results keep the input order.
fn run_tests_parallel(
    client: &mut NreplClient,
    test_namespaces: &[String],
    max_bytes: usize,
    timeout_ms: u64,
) -> Result<Vec<TestNsResult>, String> {
    if test_namespaces.is_empty() {
        return Ok(Vec::new());
    }
    for tns in test_namespaces {
        if !is_valid_namespace_symbol(tns) {
            return Err(format!("invalid test namespace symbol: `{tns}`"));
        }
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
        .min(test_namespaces.len());
    let ns_vec = test_namespaces.join(" ");
    let expr = format!(
        "(cljember.agent/run-test-nses-parallel-json '[{ns_vec}] {threads} {timeout_ms} {max_bytes})"
    );
    let budget = test_wire_budget(max_bytes, test_namespaces.len());
    let waves = test_namespaces.len().div_ceil(threads) as u64;
    let margin_ms = timeout_ms.clamp(2_000, 15_000);
    let batch_timeout =
        Duration::from_millis(timeout_ms.saturating_mul(waves).saturating_add(margin_ms));
    client.set_read_timeout(batch_timeout)?;
    let resp = client.eval(&expr, None, budget);
    client.set_read_timeout(Duration::from_millis(timeout_ms))?;
    let resp = match resp {
        Ok(resp) => resp,
        Err(_) if client.timed_out() => {
            client.reconnect()?;
            return Ok(test_namespaces
                .iter()
                .map(|t| timeout_result(t, batch_timeout.as_millis()))
                .collect());
        }
        Err(e) => return Err(e),
    };
    let parsed: Option<Vec<AgentTestResult>> = resp
        .values
        .last()
        .and_then(|v| serde_json::from_str(&unquote_clojure_string(v)).ok());
    match parsed {
        Some(results) if results.len() == test_namespaces.len() => Ok(test_namespaces
            .iter()
            .zip(results)
            .map(|(t, r)| r.into_result(t))
            .collect()),
        _ => {
            let msg = fallback_error_output(&resp);
            Ok(test_namespaces
                .iter()
                .map(|t| error_result(t, msg.clone()))
                .collect())
        }
    }
}

pub fn is_symbol_like(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with(':')
        && !s.starts_with('#')
        && !s.starts_with(|c: char| c.is_ascii_digit())
        && s.chars().all(|c| {
            !c.is_whitespace()
                && !c.is_control()
                && !matches!(
                    c,
                    '(' | ')'
                        | '['
                        | ']'
                        | '{'
                        | '}'
                        | '"'
                        | ';'
                        | '\\'
                        | '\''
                        | '`'
                        | '~'
                        | '@'
                        | '^'
                        | ','
                )
        })
}

pub fn is_valid_namespace_symbol(s: &str) -> bool {
    is_symbol_like(s) && !s.contains('/')
}

pub fn is_valid_var_symbol(s: &str) -> bool {
    is_symbol_like(s) && !s.contains('/')
}

pub fn is_valid_resolvable_symbol(s: &str) -> bool {
    match s.split_once('/') {
        Some((ns, name)) => is_valid_namespace_symbol(ns) && is_valid_var_symbol(name),
        None => is_valid_var_symbol(s),
    }
}

pub fn validate_namespace_list(namespaces: &[String], flag: &str) -> Result<(), String> {
    for raw in namespaces {
        let ns = raw.trim();
        if ns.is_empty() {
            continue;
        }
        if !is_valid_namespace_symbol(ns) {
            return Err(format!(
                "invalid {flag} entry `{ns}`: expected a Clojure namespace symbol (e.g. `my.app-test`)"
            ));
        }
    }
    Ok(())
}

/// Group `ns/name` test vars by namespace (order of first appearance kept per namespace).
pub fn group_vars_by_ns(vars: &[String]) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for v in vars.iter().map(|v| v.trim()).filter(|v| !v.is_empty()) {
        let Some((ns, name)) = v.split_once('/') else {
            return Err(format!(
                "--vars entry must be ns/test-name (e.g. `--vars my.app-test/smoke-test`): {v}"
            ));
        };
        if !is_valid_namespace_symbol(ns) || !is_valid_var_symbol(name) {
            return Err(format!(
                "invalid --vars entry `{v}`: expected `ns/test-name` with valid Clojure symbols"
            ));
        }
        let list = out.entry(ns.to_string()).or_default();
        if !list.iter().any(|x| x == v) {
            list.push(v.to_string());
        }
    }
    Ok(out)
}

/// Run specific `deftest` vars of one namespace via `clojure.test/test-vars` (fixtures
/// included), with the same summary/output shape as a whole-namespace run.
fn run_test_vars(
    client: &mut NreplClient,
    tns: &str,
    vars: &[String],
    max_bytes: usize,
) -> Result<Vec<TestNsResult>, String> {
    if !is_valid_namespace_symbol(tns) {
        return Err(format!("invalid test namespace symbol: `{tns}`"));
    }
    for v in vars {
        let Some((ns, name)) = v.split_once('/') else {
            return Err(format!("invalid test var symbol: `{v}`"));
        };
        if !is_valid_namespace_symbol(ns) || !is_valid_var_symbol(name) {
            return Err(format!("invalid test var symbol: `{v}`"));
        }
    }
    let expr = format!(
        "(cljember.agent/run-test-vars-json '{tns} '[{}] {max_bytes})",
        vars.join(" ")
    );
    let resp = match client.eval(&expr, None, test_wire_budget(max_bytes, 1)) {
        Ok(resp) => resp,
        Err(_) if client.timed_out() => {
            let timed_out = timeout_result(tns, client.timeout().as_millis());
            client.reconnect()?;
            return Ok(vec![timed_out]);
        }
        Err(e) => return Err(e),
    };
    let parsed = resp
        .values
        .last()
        .and_then(|raw| parse_test_result(tns, &unquote_clojure_string(raw)));
    Ok(vec![parsed.unwrap_or_else(|| {
        error_result(tns, fallback_error_output(&resp))
    })])
}

/// Clojure-side capture limit before Rust strips ANSI codes and trims stack traces.
/// Giving trimming extra headroom prevents noisy framework stack frames from crowding out
/// later failures or `Caused by:` causes before Rust enforces `max_bytes`.
fn raw_test_output_cap(max_bytes: usize, full_trace: bool) -> usize {
    if full_trace {
        max_bytes
    } else {
        max_bytes.saturating_mul(4).clamp(max_bytes, 262_144)
    }
}

fn postprocess_test_results(
    results: &mut [TestNsResult],
    project_namespaces: &BTreeSet<String>,
    should_strip_ansi: bool,
    full_trace: bool,
    max_bytes: usize,
) {
    for r in results.iter_mut() {
        if r.output.is_empty() {
            continue;
        }
        let mut s = if should_strip_ansi {
            strip_ansi(&r.output)
        } else {
            r.output.clone()
        };
        if !full_trace {
            s = trim_stack_traces(&s, project_namespaces);
        }
        r.output = truncate_output(&s, max_bytes);
    }
}
