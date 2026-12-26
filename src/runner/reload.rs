//! Reload plans and `cljember.agent` loading.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::eval::unquote_clojure_string;
use super::sync::{
    WorkspaceSync, broken_file_ns_candidates, broken_syntax_files_for,
    collect_removed_and_dependents, detect_git_changed_files, namespaces_for_files, ns_ast_diff,
};
use super::test_exec::{
    fallback_error_output, is_valid_namespace_symbol, is_valid_resolvable_symbol,
    is_valid_var_symbol, split_deferred_tests, test_wire_budget,
};
use crate::bencode::NreplClient;
use crate::daemon::{ManagedSessionState, TreeSyncDiff, hex_digest};
use crate::ns_graph::ProjectNsGraph;
use crate::output::debug_phase;
use crate::planner::{PlanError, plan_reload, topo_sort_subset};

const AGENT_SOURCE: &str = include_str!("../../clj/src/cljember/agent.clj");

/// Version tag of the embedded `cljember.agent` helper namespace (a digest of its source).
pub fn agent_version() -> String {
    use sha2::{Digest, Sha256};
    hex_digest(&Sha256::digest(AGENT_SOURCE.as_bytes()))[..16].to_string()
}

/// Make sure the JVM holds the `cljember.agent` helper namespace of this binary: one cheap probe
/// per connection, and the source is sent only when the JVM has none or another version.
pub fn ensure_agent(client: &mut NreplClient) -> Result<(), String> {
    let version = agent_version();
    let probe = "(some-> (find-ns 'cljember.agent) (ns-resolve 'loaded-version) deref)";
    let loaded = client.eval(probe, None, 256)?;
    if loaded
        .values
        .last()
        .is_some_and(|v| unquote_clojure_string(v) == version)
    {
        return Ok(());
    }
    let source_lit = serde_json::to_string(AGENT_SOURCE)
        .map_err(|e| format!("failed to encode cljember.agent source: {e}"))?;
    let load = format!(
        "(do (load-string {source_lit}) (intern 'cljember.agent 'loaded-version \"{version}\") \"{version}\")"
    );
    let resp = client.eval(&load, None, 65536)?;
    if resp.ex.is_some() || resp.root_ex.is_some() || resp.status.contains("eval-error") {
        return Err(format!(
            "failed to load the cljember.agent helper namespace into the JVM: {}",
            fallback_error_output(&resp)
        ));
    }
    Ok(())
}

/// Connect to the session's nREPL, wait for the background preload, and load the helper namespace.
pub(super) fn connect_client(
    session: &crate::daemon::SessionSummary,
    timeout_ms: u64,
    warnings: &mut Vec<String>,
) -> Result<NreplClient, String> {
    let t0 = Instant::now();
    let mut client = NreplClient::connect_session(
        session.port,
        session.socket.as_deref(),
        Duration::from_millis(timeout_ms),
    )?;
    await_preload(&mut client, timeout_ms, warnings)?;
    ensure_agent(&mut client)?;
    debug_phase("connect", t0);
    Ok(client)
}

/// `a, b, c (+N more)`.
pub(super) fn compact_names<S: AsRef<str>>(names: impl Iterator<Item = S>, max: usize) -> String {
    let all: Vec<String> = names.map(|s| s.as_ref().to_string()).collect();
    let shown = all[..all.len().min(max)].join(", ");
    if all.len() > max {
        format!("{shown} (+{} more)", all.len() - max)
    } else {
        shown
    }
}

/// Warnings for `defonce` vars of `ns` whose defining form changed: they are never unmapped
/// automatically, so the warm JVM keeps the value created by the previous form.
pub(super) fn defonce_warnings(ns: &str, changed_defonce: &[String]) -> Vec<String> {
    changed_defonce
        .iter()
        .map(|sym| {
            format!(
                "defonce `{ns}/{sym}` changed but keeps its existing value in the warm JVM; evaluate `(ns-unmap '{ns} '{sym})` and reload, or pass --fresh-session, to re-initialize it."
            )
        })
        .collect()
}

pub(super) struct NamespacesReloadOutcome {
    pub(super) changed_files: Vec<String>,
    pub(super) changed_namespaces: Vec<String>,
    pub(super) reloaded_namespaces: Vec<String>,
    pub(super) removed_namespaces: Vec<String>,
    pub(super) completed_removed: Vec<String>,
    pub(super) completed_reloaded: Vec<String>,
    pub(super) unmapped_symbols: Vec<String>,
    pub(super) deferred: BTreeSet<String>,
    pub(super) reload_ms: u64,
    pub(super) error: Option<String>,
    pub(super) cycle_detected: bool,
    pub(super) timed_out: bool,
    pub(super) warnings: Vec<String>,
}

fn cycle_outcome(
    changed_files: Vec<String>,
    changed_namespaces: Vec<String>,
    namespaces: &[String],
    reload_ms: u64,
) -> NamespacesReloadOutcome {
    NamespacesReloadOutcome {
        changed_files,
        changed_namespaces,
        reloaded_namespaces: Vec::new(),
        removed_namespaces: Vec::new(),
        completed_removed: Vec::new(),
        completed_reloaded: Vec::new(),
        unmapped_symbols: Vec::new(),
        deferred: BTreeSet::new(),
        reload_ms,
        error: Some(format!(
            "Namespace dependency cycle detected among: {}",
            namespaces.join(", ")
        )),
        cycle_detected: true,
        timed_out: false,
        warnings: Vec::new(),
    }
}

fn append_untracked_targets(order: &mut Vec<String>, namespaces: &[String]) {
    for ns in namespaces {
        if !order.contains(ns) {
            order.push(ns.clone());
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn plan_and_reload_namespaces(
    client: &mut NreplClient,
    project_dir: &Path,
    active_paths: &[String],
    state_opt: Option<&ManagedSessionState>,
    graph: Option<&ProjectNsGraph>,
    sync: Option<&WorkspaceSync>,
    namespaces: &[String],
    explicit_set: &BTreeSet<String>,
    closure: Option<&BTreeSet<String>>,
    run_all: bool,
    force_reload: bool,
    max_bytes: usize,
) -> Result<NamespacesReloadOutcome, String> {
    let t_reload = Instant::now();
    let Some(graph) = graph else {
        let out = reload_via_nrepl(
            client,
            None,
            &[],
            &[],
            &[],
            &[],
            explicit_set,
            namespaces,
            namespaces,
            max_bytes,
        )?;
        return Ok(NamespacesReloadOutcome {
            changed_files: Vec::new(),
            changed_namespaces: Vec::new(),
            reloaded_namespaces: namespaces.to_vec(),
            removed_namespaces: Vec::new(),
            completed_removed: out.completed_removed,
            completed_reloaded: out.completed_reloaded,
            unmapped_symbols: out.swept,
            deferred: BTreeSet::new(),
            reload_ms: out.duration_ms,
            error: out.error,
            cycle_detected: false,
            timed_out: out.timed_out,
            warnings: Vec::new(),
        });
    };

    let closure_set = closure.expect("closure is always computed when graph is Some");
    let closure_in_project: BTreeSet<String> = closure_set
        .intersection(&graph.all_namespaces)
        .cloned()
        .collect();

    let broken_in_scope = |candidates: &[String]| -> Vec<(String, PathBuf)> {
        broken_syntax_files_for(project_dir, graph, candidates)
            .into_iter()
            .filter(|(rel, _)| {
                run_all
                    || broken_file_ns_candidates(graph, rel, active_paths)
                        .iter()
                        .any(|ns| closure_set.contains(ns))
            })
            .collect()
    };

    if let Some(sync) = sync {
        // Managed session: file hashes track exact changes since the last sync.
        let changed_files = sync.diff.changed_files.clone();
        let broken_files = broken_in_scope(&sync.diff.changed_files);
        let mut stale_ns = namespaces_for_files(graph, &sync.diff.changed_files);
        let (removed_ns, deleted_dependents) = collect_removed_and_dependents(
            state_opt,
            graph,
            &sync.diff.deleted_files,
            active_paths,
        );
        stale_ns.extend(deleted_dependents);
        let changed_namespaces: Vec<String> = stale_ns.iter().cloned().collect();
        let dirty: BTreeSet<String> = state_opt
            .map(|st| {
                st.dirty_test_ns
                    .iter()
                    .filter(|ns| graph.all_namespaces.contains(*ns) && closure_set.contains(*ns))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        stale_ns.extend(dirty);

        let mut unmap_pairs = Vec::new();
        let mut remove_methods = Vec::new();
        let mut reload_warnings = Vec::new();
        if let Some(st) = state_opt {
            for ns in &stale_ns {
                if let Some(d) = ns_ast_diff(st, graph, ns) {
                    reload_warnings.extend(defonce_warnings(ns, &d.changed_defonce));
                    unmap_pairs.extend(d.unmap_syms.into_iter().map(|sym| (ns.clone(), sym)));
                    remove_methods.extend(
                        d.remove_methods
                            .into_iter()
                            .map(|(sym, dispatch)| (ns.clone(), sym, dispatch)),
                    );
                }
            }
        }

        let (stale_order, deferred) = if !stale_ns.is_empty() {
            let plan = match plan_reload(
                &graph.all_namespaces,
                &graph.deps,
                &graph.test_namespaces,
                &stale_ns,
            ) {
                Ok(p) => p,
                Err(PlanError::CycleDetected { namespaces }) => {
                    return Ok(cycle_outcome(
                        changed_files,
                        changed_namespaces,
                        &namespaces,
                        t_reload.elapsed().as_millis() as u64,
                    ));
                }
            };
            split_deferred_tests(graph, plan.reload_order, Some(closure_set))
        } else {
            (Vec::new(), BTreeSet::new())
        };
        unmap_pairs.retain(|(ns, _)| !deferred.contains(ns));
        remove_methods.retain(|(ns, _, _)| !deferred.contains(ns));

        let (reload_order, force_set) = if force_reload {
            let mut combined: BTreeSet<String> = stale_order.into_iter().collect();
            combined.extend(closure_in_project.iter().cloned());
            let mut order = match topo_sort_subset(&graph.all_namespaces, &graph.deps, &combined) {
                Ok(o) => o,
                Err(PlanError::CycleDetected { namespaces }) => {
                    return Ok(cycle_outcome(
                        changed_files,
                        changed_namespaces,
                        &namespaces,
                        t_reload.elapsed().as_millis() as u64,
                    ));
                }
            };
            append_untracked_targets(&mut order, namespaces);
            let mut force_set = closure_in_project;
            force_set.extend(explicit_set.iter().cloned());
            (order, force_set)
        } else {
            (stale_order, BTreeSet::new())
        };

        let out = reload_via_nrepl(
            client,
            Some(graph),
            &removed_ns,
            &unmap_pairs,
            &remove_methods,
            &broken_files,
            &force_set,
            &reload_order,
            &[],
            max_bytes,
        )?;
        let mut unmapped_symbols: Vec<String> = unmap_pairs
            .into_iter()
            .map(|(ns, sym)| format!("{ns}/{sym}"))
            .collect();
        unmapped_symbols.extend(out.swept.iter().cloned());
        unmapped_symbols.dedup();
        return Ok(NamespacesReloadOutcome {
            changed_files,
            changed_namespaces,
            reloaded_namespaces: reload_order,
            removed_namespaces: removed_ns,
            completed_removed: out.completed_removed,
            completed_reloaded: out.completed_reloaded,
            unmapped_symbols,
            deferred,
            reload_ms: t_reload.elapsed().as_millis() as u64,
            error: out.error,
            cycle_detected: false,
            timed_out: out.timed_out,
            warnings: reload_warnings,
        });
    }

    // Unmanaged (external --port or discovered .nrepl-port) session:
    // detect changed source namespaces via git and reload them (plus intermediates) in
    // topological dependency order before the requested test namespaces.
    match detect_git_changed_files(project_dir) {
        Ok((git_changed, git_deleted)) => {
            let broken_files = broken_in_scope(&git_changed);
            let mut all_changed_ns = namespaces_for_files(graph, &git_changed);
            let (removed_ns, deleted_dependents) =
                collect_removed_and_dependents(state_opt, graph, &git_deleted, active_paths);
            all_changed_ns.extend(deleted_dependents);

            let changed_in_closure: BTreeSet<String> =
                all_changed_ns.intersection(closure_set).cloned().collect();
            let changed_namespaces: Vec<String> = changed_in_closure.iter().cloned().collect();
            let changed_files: Vec<String> = git_changed
                .into_iter()
                .filter(|rel| {
                    let norm = rel.trim_start_matches("./").replace('\\', "/");
                    graph
                        .ns_by_rel_path
                        .get(&norm)
                        .is_some_and(|ns| changed_in_closure.contains(ns))
                })
                .collect();

            let affected_in_closure = if !changed_in_closure.is_empty() {
                match plan_reload(
                    &closure_in_project,
                    &graph.deps,
                    &graph.test_namespaces,
                    &changed_in_closure,
                ) {
                    Ok(p) => p.reload_order,
                    Err(PlanError::CycleDetected { namespaces }) => {
                        return Ok(cycle_outcome(
                            changed_files,
                            changed_namespaces,
                            &namespaces,
                            t_reload.elapsed().as_millis() as u64,
                        ));
                    }
                }
            } else {
                Vec::new()
            };

            let mut unmap_pairs = Vec::new();
            let mut remove_methods = Vec::new();
            if let Some(st) = state_opt {
                for ns in &changed_in_closure {
                    if let Some(d) = ns_ast_diff(st, graph, ns) {
                        unmap_pairs.extend(d.unmap_syms.into_iter().map(|sym| (ns.clone(), sym)));
                        remove_methods.extend(
                            d.remove_methods
                                .into_iter()
                                .map(|(sym, dispatch)| (ns.clone(), sym, dispatch)),
                        );
                    }
                }
            }

            let combined: BTreeSet<String> = if force_reload {
                closure_in_project.clone()
            } else {
                let mut set: BTreeSet<String> = affected_in_closure.into_iter().collect();
                for ns in explicit_set {
                    if graph.all_namespaces.contains(ns) {
                        set.insert(ns.clone());
                    }
                }
                set
            };
            let mut reload_order =
                match topo_sort_subset(&graph.all_namespaces, &graph.deps, &combined) {
                    Ok(o) => o,
                    Err(PlanError::CycleDetected { namespaces }) => {
                        return Ok(cycle_outcome(
                            changed_files,
                            changed_namespaces,
                            &namespaces,
                            t_reload.elapsed().as_millis() as u64,
                        ));
                    }
                };
            append_untracked_targets(&mut reload_order, namespaces);
            let mut force_set = combined;
            force_set.extend(explicit_set.iter().cloned());

            let out = reload_via_nrepl(
                client,
                Some(graph),
                &removed_ns,
                &unmap_pairs,
                &remove_methods,
                &broken_files,
                &force_set,
                &reload_order,
                &[],
                max_bytes,
            )?;
            let mut unmapped_symbols: Vec<String> = unmap_pairs
                .into_iter()
                .map(|(ns, sym)| format!("{ns}/{sym}"))
                .collect();
            unmapped_symbols.extend(out.swept.iter().cloned());
            unmapped_symbols.dedup();
            Ok(NamespacesReloadOutcome {
                changed_files,
                changed_namespaces,
                reloaded_namespaces: reload_order,
                removed_namespaces: removed_ns,
                completed_removed: out.completed_removed,
                completed_reloaded: out.completed_reloaded,
                unmapped_symbols,
                deferred: BTreeSet::new(),
                reload_ms: t_reload.elapsed().as_millis() as u64,
                error: out.error,
                cycle_detected: false,
                timed_out: out.timed_out,
                warnings: Vec::new(),
            })
        }
        Err(_) => {
            // Outside a git repository with an unmanaged session: we have neither file hashes
            // nor git status, so reload project dependencies in the forward closure (guarded by
            // `find-ns` unless `--force-reload` is set) before reloading the target namespaces.
            let broken_files = if run_all {
                let all_syntax_err: Vec<String> =
                    graph.syntax_error_files.iter().cloned().collect();
                broken_in_scope(&all_syntax_err)
            } else {
                Vec::new()
            };
            let mut reload_order =
                match topo_sort_subset(&graph.all_namespaces, &graph.deps, &closure_in_project) {
                    Ok(o) => o,
                    Err(PlanError::CycleDetected { namespaces }) => {
                        return Ok(cycle_outcome(
                            Vec::new(),
                            Vec::new(),
                            &namespaces,
                            t_reload.elapsed().as_millis() as u64,
                        ));
                    }
                };
            append_untracked_targets(&mut reload_order, namespaces);
            let mut force_set = explicit_set.clone();
            if force_reload {
                force_set.extend(closure_in_project);
            }
            let out = reload_via_nrepl(
                client,
                Some(graph),
                &[],
                &[],
                &[],
                &broken_files,
                &force_set,
                &reload_order,
                &[],
                max_bytes,
            )?;
            Ok(NamespacesReloadOutcome {
                changed_files: Vec::new(),
                changed_namespaces: Vec::new(),
                reloaded_namespaces: reload_order,
                removed_namespaces: Vec::new(),
                completed_removed: out.completed_removed,
                completed_reloaded: out.completed_reloaded,
                unmapped_symbols: out.swept,
                deferred: BTreeSet::new(),
                reload_ms: t_reload.elapsed().as_millis() as u64,
                error: out.error,
                cycle_detected: false,
                timed_out: out.timed_out,
                warnings: Vec::new(),
            })
        }
    }
}

/// `roots` plus every project namespace they (transitively) require.
pub fn forward_closure(graph: &ProjectNsGraph, roots: &[String]) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    let mut stack: Vec<&str> = roots.iter().map(String::as_str).collect();
    while let Some(ns) = stack.pop() {
        if !out.insert(ns.to_string()) {
            continue;
        }
        if let Some(deps) = graph.deps.get(ns) {
            stack.extend(deps.iter().map(String::as_str));
        }
    }
    out
}

/// Result of [`reload_stale_tree`].
#[derive(Debug, Default)]
pub(super) struct StaleReload {
    /// Reload order actually sent (each reload guarded by `find-ns`).
    pub(super) reloaded: Vec<String>,
    pub(super) removed: Vec<String>,
    pub(super) completed_removed: Vec<String>,
    pub(super) completed_reloaded: Vec<String>,
    /// Compile/load error or dependency cycle.
    pub(super) error: Option<String>,
    pub(super) timed_out: bool,
    pub(super) warnings: Vec<String>,
}

/// Bring the warm JVM in line with files changed since the last sync: drop deleted namespaces
/// and vars, then reload the reverse closure of the stale namespaces (and any previously
/// deferred test namespaces) that are already loaded.
pub(super) fn reload_stale_tree(
    client: &mut NreplClient,
    project_dir: &Path,
    st: Option<&ManagedSessionState>,
    graph: &ProjectNsGraph,
    diff: &TreeSyncDiff,
    active_paths: &[String],
    max_bytes: usize,
) -> Result<StaleReload, String> {
    let dirty: BTreeSet<String> = st
        .map(|st| {
            st.dirty_test_ns
                .iter()
                .filter(|ns| graph.all_namespaces.contains(*ns))
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    if diff.changed_files.is_empty() && diff.deleted_files.is_empty() && dirty.is_empty() {
        return Ok(StaleReload::default());
    }
    let broken_files = broken_syntax_files_for(project_dir, graph, &diff.changed_files);
    let mut stale_ns = namespaces_for_files(graph, &diff.changed_files);
    let (removed_ns, deleted_dependents) =
        collect_removed_and_dependents(st, graph, &diff.deleted_files, active_paths);
    stale_ns.extend(deleted_dependents);
    stale_ns.extend(dirty);
    let mut unmap_pairs = Vec::new();
    let mut remove_methods = Vec::new();
    let mut warnings = Vec::new();
    if let Some(st) = st {
        for ns in &stale_ns {
            if let Some(d) = ns_ast_diff(st, graph, ns) {
                warnings.extend(defonce_warnings(ns, &d.changed_defonce));
                unmap_pairs.extend(d.unmap_syms.into_iter().map(|sym| (ns.clone(), sym)));
                remove_methods.extend(
                    d.remove_methods
                        .into_iter()
                        .map(|(sym, dispatch)| (ns.clone(), sym, dispatch)),
                );
            }
        }
    }
    let plan = match plan_reload(
        &graph.all_namespaces,
        &graph.deps,
        &graph.test_namespaces,
        &stale_ns,
    ) {
        Ok(p) => p,
        Err(PlanError::CycleDetected { namespaces }) => {
            return Ok(StaleReload {
                error: Some(format!(
                    "Namespace dependency cycle detected among: {}",
                    namespaces.join(", ")
                )),
                ..Default::default()
            });
        }
    };
    let order = plan.reload_order;
    // Empty `changed_ns` / test sets: every reload is guarded by `find-ns`, so namespaces the
    // JVM never loaded stay unloaded.
    let out = reload_via_nrepl(
        client,
        Some(graph),
        &removed_ns,
        &unmap_pairs,
        &remove_methods,
        &broken_files,
        &BTreeSet::new(),
        &order,
        &[],
        max_bytes,
    )?;
    Ok(StaleReload {
        reloaded: order,
        removed: removed_ns,
        completed_removed: out.completed_removed,
        completed_reloaded: out.completed_reloaded,
        error: out.error,
        timed_out: out.timed_out,
        warnings,
    })
}

pub(super) struct ReloadOutcome {
    pub(super) duration_ms: u64,
    pub(super) completed_removed: Vec<String>,
    pub(super) completed_reloaded: Vec<String>,
    /// `ns/sym` vars the JVM held from a namespace file that its source no longer defines.
    pub(super) swept: Vec<String>,
    pub(super) error: Option<String>,
    pub(super) timed_out: bool,
}

#[derive(Debug, Deserialize)]
pub(super) struct AgentLoad {
    pub(super) ok: bool,
    #[serde(default)]
    pub(super) error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AgentReload {
    ok: bool,
    #[serde(default)]
    removed: Vec<String>,
    #[serde(default)]
    reloaded: Vec<String>,
    #[serde(default)]
    swept: Vec<String>,
    #[serde(default)]
    current: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

fn edn_string(s: &str) -> Result<String, String> {
    serde_json::to_string(s).map_err(|e| format!("failed to encode Clojure string: {e}"))
}

/// EDN reload plan consumed by `cljember.agent/reload-json`.
#[allow(clippy::too_many_arguments)]
fn reload_plan_edn(
    graph: Option<&ProjectNsGraph>,
    removed_ns: &[String],
    unmap_pairs: &[(String, String)],
    remove_methods: &[(String, String, String)],
    broken_files: &[(String, PathBuf)],
    changed_ns: &BTreeSet<String>,
    reload_order: &[String],
    test_ns_set: &BTreeSet<&str>,
) -> Result<String, String> {
    let removed: Vec<&str> = removed_ns
        .iter()
        .map(String::as_str)
        .filter(|ns| is_valid_namespace_symbol(ns))
        .collect();
    let mut cleanup_ns: BTreeSet<&str> = BTreeSet::new();
    cleanup_ns.extend(unmap_pairs.iter().map(|(ns, _)| ns.as_str()));
    cleanup_ns.extend(remove_methods.iter().map(|(ns, _, _)| ns.as_str()));
    let mut cleanup = Vec::new();
    for ns in cleanup_ns {
        if !is_valid_namespace_symbol(ns) {
            continue;
        }
        let unmap: Vec<&str> = unmap_pairs
            .iter()
            .filter(|(n, sym)| n == ns && is_valid_var_symbol(sym))
            .map(|(_, sym)| sym.as_str())
            .collect();
        let mut methods = Vec::new();
        for (n, sym, dispatch) in remove_methods {
            if n == ns && is_valid_resolvable_symbol(sym) {
                methods.push(format!("[{sym} {}]", edn_string(dispatch)?));
            }
        }
        cleanup.push(format!(
            "{{:ns {ns} :unmap [{}] :remove-methods [{}]}}",
            unmap.join(" "),
            methods.join(" ")
        ));
    }
    let mut broken = Vec::new();
    for (rel, abs_path) in broken_files {
        broken.push(format!(
            "[{} {}]",
            edn_string(rel)?,
            edn_string(&abs_path.to_string_lossy())?
        ));
    }
    let mut order = Vec::new();
    for ns in reload_order {
        if !is_valid_namespace_symbol(ns) {
            return Err(format!("invalid namespace symbol in reload order: `{ns}`"));
        }
        // Reverse dependents that are neither changed nor about to run are reloaded only when
        // already loaded: unloaded optional namespaces hold no stale vars and may need
        // libraries absent from the JVM test classpath.
        let force = changed_ns.contains(ns) || test_ns_set.contains(ns.as_str());
        let defs = match graph.and_then(|g| g.files_by_ns.get(ns)) {
            Some(info) => {
                let names: BTreeSet<&str> = info
                    .defs
                    .values()
                    .filter(|d| d.kind != "defmethod" && is_valid_var_symbol(&d.name))
                    .map(|d| d.name.as_str())
                    .collect();
                format!("[{}]", names.into_iter().collect::<Vec<_>>().join(" "))
            }
            None => "nil".to_string(),
        };
        order.push(format!("{{:ns {ns} :force {force} :defs {defs}}}"));
    }
    Ok(format!(
        "{{:removed [{}] :cleanup [{}] :broken [{}] :order [{}]}}",
        removed.join(" "),
        cleanup.join(" "),
        broken.join(" "),
        order.join(" ")
    ))
}

/// Reload phase: remove deleted namespaces, unmap deleted vars, reload in topological order, and
/// sweep vars the JVM still holds that the reloaded sources no longer define.
/// Returns `ReloadOutcome` with the completed prefix so partial failures keep AST snapshots aligned.
#[allow(clippy::too_many_arguments)]
pub(super) fn reload_via_nrepl(
    client: &mut NreplClient,
    graph: Option<&ProjectNsGraph>,
    removed_ns: &[String],
    unmap_pairs: &[(String, String)],
    remove_methods: &[(String, String, String)],
    broken_files: &[(String, PathBuf)],
    changed_ns: &BTreeSet<String>,
    reload_order: &[String],
    test_namespaces: &[String],
    max_bytes: usize,
) -> Result<ReloadOutcome, String> {
    let t_reload = Instant::now();
    let outcome = |completed_removed, completed_reloaded, swept, error, timed_out| ReloadOutcome {
        duration_ms: t_reload.elapsed().as_millis() as u64,
        completed_removed,
        completed_reloaded,
        swept,
        error,
        timed_out,
    };
    if removed_ns.is_empty()
        && unmap_pairs.is_empty()
        && remove_methods.is_empty()
        && broken_files.is_empty()
        && reload_order.is_empty()
    {
        return Ok(outcome(Vec::new(), Vec::new(), Vec::new(), None, false));
    }
    let test_ns_set: BTreeSet<&str> = test_namespaces.iter().map(String::as_str).collect();
    let plan = reload_plan_edn(
        graph,
        removed_ns,
        unmap_pairs,
        remove_methods,
        broken_files,
        changed_ns,
        reload_order,
        &test_ns_set,
    )?;
    let expr = format!("(cljember.agent/reload-json '{plan} {max_bytes})");
    let resp = match client.eval(&expr, None, test_wire_budget(max_bytes, 1)) {
        Ok(resp) => resp,
        Err(_) if client.timed_out() => {
            let timeout_ms = client.timeout().as_millis();
            client.reconnect()?;
            return Ok(outcome(
                Vec::new(),
                Vec::new(),
                Vec::new(),
                Some(format!(
                    "Namespace reload timed out after {timeout_ms} ms and was interrupted; raise --timeout-ms for slow-loading namespaces."
                )),
                true,
            ));
        }
        Err(e) => return Err(e),
    };
    let parsed: Option<AgentReload> = resp
        .values
        .last()
        .and_then(|v| serde_json::from_str(&unquote_clojure_string(v)).ok());
    match parsed {
        Some(r) if r.ok => Ok(outcome(
            removed_ns.to_vec(),
            reload_order.to_vec(),
            r.swept,
            None,
            false,
        )),
        Some(r) => {
            let body = r.error.unwrap_or_default();
            let error = match r.current {
                Some(cur) => format!("Namespace: {cur}\n{body}"),
                None => body,
            };
            Ok(outcome(
                r.removed,
                r.reloaded,
                r.swept,
                Some(error.trim().to_string()),
                false,
            ))
        }
        None if resp.ex.is_some() || resp.root_ex.is_some() => Ok(outcome(
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Some(fallback_error_output(&resp)),
            false,
        )),
        None => {
            let list: Vec<&str> = resp.status.iter().map(String::as_str).collect();
            Err(format!(
                "nREPL reload did not return a result (status: [{}])",
                list.join(", ")
            ))
        }
    }
}

/// Block until the managed daemon's background hub-namespace preload (started right after the
/// nREPL server boots) finishes, so it never races a `:reload` of an edited file.
fn await_preload(
    client: &mut NreplClient,
    timeout_ms: u64,
    warnings: &mut Vec<String>,
) -> Result<(), String> {
    let wait_ms = if timeout_ms <= 200 {
        (timeout_ms / 2).max(1)
    } else if timeout_ms <= 1000 {
        timeout_ms.saturating_sub(200).max(100)
    } else {
        timeout_ms.saturating_sub(500).max(500)
    };
    let expr = format!(
        "(if-let [v (resolve 'user/__cljember-preload)] \
           (if (identical? (deref @v {wait_ms} ::timeout) ::timeout) \"timeout\" \"ok\") \
           \"none\")"
    );
    let resp = client.eval(&expr, Some("user"), 256)?;
    if resp
        .values
        .last()
        .is_some_and(|v| unquote_clojure_string(v) == "timeout")
    {
        warnings.push(format!(
            "Background namespace preload still running after {wait_ms} ms; reloads may race it."
        ));
    }
    Ok(())
}
