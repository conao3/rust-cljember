//! Changed-file detection, workspace hash sync, and AST snapshots.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::test_exec::is_valid_namespace_symbol;
use crate::daemon::{
    BULK_TREE_CHANGE_THRESHOLD, ManagedSessionState, SessionSummary, StoredDef, TreeSyncDiff,
    current_git_head, diff_workspace_hashes, ensure_session_with_warnings,
    should_recycle_on_tree_change,
};
use crate::deps_edn::ProjectConfig;
use crate::ns_graph::{AstDiff, DefInfo, ProjectNsGraph, collect_clj_files, diff_defs};
use crate::output::{debug_enabled, debug_log};

fn strip_git_prefix(path: &str, prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        Some(path.to_string())
    } else {
        path.strip_prefix(prefix).map(str::to_string)
    }
}

pub(super) fn is_clojure_source(path: &str) -> bool {
    path.ends_with(".clj") || path.ends_with(".cljc")
}

pub fn normalize_explicit_paths(project_dir: &Path, paths: &[String]) -> Vec<String> {
    let canon_project =
        std::fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    let cwd = std::env::current_dir().ok();
    let fmt_rel = |p: &Path| {
        let s = p
            .to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("./")
            .trim_end_matches('/')
            .to_string();
        if s.is_empty() { ".".to_string() } else { s }
    };

    paths
        .iter()
        .map(|raw| {
            let p = Path::new(raw);
            if p.is_absolute() {
                let resolved = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
                if let Ok(rel) = resolved.strip_prefix(&canon_project) {
                    return fmt_rel(rel);
                }
                if let Ok(rel) = p.strip_prefix(project_dir) {
                    return fmt_rel(rel);
                }
                return raw.replace('\\', "/");
            }
            let under_project = project_dir.join(p);
            if under_project.exists() {
                let resolved = std::fs::canonicalize(&under_project).unwrap_or(under_project);
                if let Ok(rel) = resolved.strip_prefix(&canon_project) {
                    return fmt_rel(rel);
                }
            } else if let Some(cwd) = &cwd {
                let under_cwd = cwd.join(p);
                if under_cwd.exists() {
                    let resolved = std::fs::canonicalize(&under_cwd).unwrap_or(under_cwd);
                    if let Ok(rel) = resolved.strip_prefix(&canon_project) {
                        return fmt_rel(rel);
                    }
                }
            }
            let s = raw
                .trim_start_matches("./")
                .trim_end_matches('/')
                .replace('\\', "/");
            if s.is_empty() { ".".to_string() } else { s }
        })
        .collect()
}

/// Resolve explicit `--paths` entries relative to `project_dir`:
/// - Existing directories expand recursively to `.clj` / `.cljc` files underneath (plus any
///   previously synced files under that directory that were deleted).
/// - Existing files are added directly to `changed_files`.
/// - Missing paths present in `state_opt`'s prior `file_hashes` snapshot (or prior existing tree)
///   are treated as `deleted_files`; missing paths unknown to the snapshot emit a warning.
pub(super) fn resolve_explicit_paths(
    project_dir: &Path,
    explicit_paths: &[String],
    state_opt: Option<&ManagedSessionState>,
    warnings: &mut Vec<String>,
) -> Result<(Vec<String>, Vec<String>), String> {
    let normalized = normalize_explicit_paths(project_dir, explicit_paths);
    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    for norm in normalized {
        let target = if norm == "." {
            project_dir.to_path_buf()
        } else {
            project_dir.join(&norm)
        };
        if target.is_dir() {
            let mut sub = Vec::new();
            collect_clj_files(&target, &mut sub)?;
            for p in sub {
                let rel = p
                    .strip_prefix(project_dir)
                    .unwrap_or(&p)
                    .to_string_lossy()
                    .replace('\\', "/")
                    .trim_start_matches("./")
                    .to_string();
                changed.push(rel);
            }
            if let Some(st) = state_opt {
                let dir_prefix = if norm == "." {
                    String::new()
                } else {
                    format!("{norm}/")
                };
                for prev in st.file_hashes.keys() {
                    if (dir_prefix.is_empty() || prev.starts_with(&dir_prefix))
                        && !project_dir.join(prev).exists()
                    {
                        deleted.push(prev.clone());
                    }
                }
            }
        } else if target.is_file() {
            changed.push(norm);
        } else {
            let mut matched_prev = false;
            if let Some(st) = state_opt {
                if st.file_hashes.contains_key(&norm) {
                    deleted.push(norm.clone());
                    matched_prev = true;
                } else {
                    let prefix = format!("{norm}/");
                    for prev in st.file_hashes.keys() {
                        if prev.starts_with(&prefix) {
                            deleted.push(prev.clone());
                            matched_prev = true;
                        }
                    }
                }
            }
            if !matched_prev {
                warnings.push(format!("Explicit --paths entry `{norm}` does not exist."));
            }
        }
    }
    changed.sort();
    changed.dedup();
    deleted.sort();
    deleted.dedup();
    Ok((changed, deleted))
}

/// Whether `project_dir` lies inside a git work tree.
pub fn is_git_work_tree(project_dir: &Path) -> bool {
    Command::new("git")
        .current_dir(project_dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "true")
}

/// Clojure sources changed between the git revision `since` and the working tree, as
/// `(changed, deleted)` paths relative to `project_dir`.
pub fn detect_git_changed_since(
    project_dir: &Path,
    since: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    if since.trim().is_empty() || since.starts_with('-') {
        return Err(format!("invalid --since revision `{since}`"));
    }
    let out = Command::new("git")
        .current_dir(project_dir)
        .args(["diff", "--name-status", "-z", "--relative", since, "--"])
        .output()
        .map_err(|e| format!("failed to run git diff: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git diff against --since `{since}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let entries: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    let mut i = 0;
    while i + 1 < entries.len() {
        let status = String::from_utf8_lossy(entries[i]).into_owned();
        let kind = status.chars().next().unwrap_or(' ');
        let path = String::from_utf8_lossy(entries[i + 1]).into_owned();
        i += 2;
        if matches!(kind, 'R' | 'C') {
            let Some(new_path) = entries.get(i) else {
                break;
            };
            let new_path = String::from_utf8_lossy(new_path).into_owned();
            i += 1;
            if kind == 'R' && is_clojure_source(&path) {
                deleted.push(path);
            }
            if is_clojure_source(&new_path) {
                changed.push(new_path);
            }
        } else if is_clojure_source(&path) {
            if kind == 'D' {
                deleted.push(path);
            } else {
                changed.push(path);
            }
        }
    }
    changed.sort();
    changed.dedup();
    deleted.sort();
    deleted.dedup();
    Ok((changed, deleted))
}

pub fn detect_git_changed_files(project_dir: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let prefix_out = Command::new("git")
        .current_dir(project_dir)
        .args(["rev-parse", "--show-prefix"])
        .output()
        .map_err(|e| format!("failed to run git rev-parse --show-prefix: {e}"))?;
    if !prefix_out.status.success() {
        return Err(format!(
            "git rev-parse --show-prefix failed: {}\nHint: pass `--paths src,test` or run `cljember test run-namespaces --all` when working outside a Git repository.",
            String::from_utf8_lossy(&prefix_out.stderr).trim()
        ));
    }
    let prefix = String::from_utf8_lossy(&prefix_out.stdout)
        .trim_end_matches(&['\n', '\r'][..])
        .to_string();

    let out = Command::new("git")
        .current_dir(project_dir)
        .args(["status", "--porcelain=v1", "-z", "-uall"])
        .output()
        .map_err(|e| format!("failed to run git status: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let entries: Vec<&[u8]> = out.stdout.split(|&b| b == 0).collect();
    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    let mut i = 0;
    while i < entries.len() {
        let rec = entries[i];
        if rec.len() < 4 {
            i += 1;
            continue;
        }
        let status = &rec[0..2];
        let raw_path = String::from_utf8_lossy(&rec[3..]);
        let is_rename = status[0] == b'R' || status[1] == b'R';
        let is_copy = status[0] == b'C' || status[1] == b'C';

        if let Some(rel) = strip_git_prefix(&raw_path, &prefix)
            && is_clojure_source(&rel)
        {
            if status.contains(&b'D') {
                deleted.push(rel);
            } else {
                changed.push(rel);
            }
        }

        if is_rename || is_copy {
            i += 1;
            if is_rename
                && i < entries.len()
                && let Some(orig) = strip_git_prefix(&String::from_utf8_lossy(entries[i]), &prefix)
                && is_clojure_source(&orig)
            {
                deleted.push(orig);
            }
        }
        i += 1;
    }
    changed.sort();
    changed.dedup();
    deleted.sort();
    deleted.dedup();
    Ok((changed, deleted))
}

/// `--debug`: resolved project configuration.
pub(super) fn debug_config(project_dir: &Path, cfg: &ProjectConfig) {
    if !debug_enabled() {
        return;
    }
    let canon = std::fs::canonicalize(project_dir).unwrap_or_else(|_| project_dir.to_path_buf());
    debug_log(format!("project: {}", canon.display()));
    debug_log(format!("aliases: [{}]", cfg.aliases.join(", ")));
    debug_log(format!("source paths: [{}]", cfg.active_paths.join(", ")));
}

/// `--debug`: attached nREPL session.
pub(super) fn debug_session(session: &SessionSummary) {
    debug_log(format!(
        "session: {} nREPL {} pid {} ({})",
        session.kind,
        session
            .socket
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!("port {}", session.port)),
        session
            .pid
            .map(|p| p.to_string())
            .unwrap_or_else(|| "-".to_string()),
        if session.cold_started {
            format!("cold-started in {} ms", session.startup_ms)
        } else {
            "warm".to_string()
        }
    ));
}

/// Source-tree view captured when a managed session is attached.
pub(super) struct WorkspaceSync {
    pub(super) curr_hashes: BTreeMap<String, String>,
    pub(super) curr_head: Option<String>,
    /// Changes since the last sync still to be applied to the warm JVM (empty after a recycle).
    pub(super) diff: TreeSyncDiff,
}

// A failed require can install vars before throwing. Even restoring the exact
// last synced bytes must reload those files.
fn include_pending(diff: &mut TreeSyncDiff, pending: &BTreeSet<String>, graph: &ProjectNsGraph) {
    if pending.is_empty() {
        return;
    }
    for path in pending {
        if graph.existing_file_hashes.contains_key(path) || graph.file_hashes.contains_key(path) {
            diff.changed_files.push(path.clone());
        } else {
            diff.deleted_files.push(path.clone());
        }
    }
    for paths in [&mut diff.changed_files, &mut diff.deleted_files] {
        paths.sort();
        paths.dedup();
    }
}

type SyncedSession = (
    SessionSummary,
    Option<ManagedSessionState>,
    PathBuf,
    Option<WorkspaceSync>,
);

/// Attach to (or start) the session and compare the managed JVM's last-synced source tree with
/// the disk. Bulk or structural tree switches recycle the managed JVM; external and discovered
/// sessions are never tracked or recycled (`None` sync).
pub(super) fn ensure_synced_session(
    project_dir: &Path,
    cfg: &ProjectConfig,
    graph: Option<&ProjectNsGraph>,
    port_override: Option<u16>,
    fresh_session: bool,
    idle_ttl_sec: u64,
    warnings: &mut Vec<String>,
) -> Result<SyncedSession, String> {
    let (session, state_opt, state_path) = ensure_session_with_warnings(
        project_dir,
        cfg,
        port_override,
        fresh_session,
        idle_ttl_sec,
        Duration::from_secs(90),
        warnings,
    )?;
    let Some(graph) = graph else {
        return Ok((session, state_opt, state_path, None));
    };
    if session.kind != "managed" || state_opt.is_none() {
        return Ok((session, state_opt, state_path, None));
    }
    let curr_hashes = graph.file_hashes.clone();
    let curr_head = current_git_head(project_dir);
    let mut diff = TreeSyncDiff::default();
    if let Some(st) = &state_opt
        && st.file_hashes.is_empty()
    {
        // First sync of a freshly spawned daemon: its background preload may have loaded
        // source files that were edited after the JVM was spawned. Those are stale; reloads
        // stay guarded by `find-ns`, so unloaded namespaces are untouched. Never recycles.
        diff.changed_files = files_modified_since(project_dir, graph, st.started_at_ms);
        include_pending(&mut diff, &st.pending_reload, graph);
        return Ok((
            session,
            state_opt,
            state_path,
            Some(WorkspaceSync {
                curr_hashes,
                curr_head,
                diff,
            }),
        ));
    }
    if let Some(st) = &state_opt
        && !st.file_hashes.is_empty()
    {
        let mut diff_curr_hashes = curr_hashes.clone();
        for rel in st.file_hashes.keys().chain(graph.syntax_error_files.iter()) {
            if !diff_curr_hashes.contains_key(rel)
                && let Some(disk_hash) = graph.existing_file_hashes.get(rel)
            {
                diff_curr_hashes.insert(rel.clone(), disk_hash.clone());
            }
        }
        diff = diff_workspace_hashes(
            &st.file_hashes,
            &diff_curr_hashes,
            st.git_head.as_deref(),
            curr_head.as_deref(),
        );
        include_pending(&mut diff, &st.pending_reload, graph);
        diff.protocol_or_type_changed = namespaces_for_files(graph, &diff.changed_files)
            .iter()
            .any(|ns| ns_ast_diff(st, graph, ns).is_some_and(|d| d.protocol_or_type_changed));
    }
    let bulk_threshold = cfg.recycle_threshold.unwrap_or(BULK_TREE_CHANGE_THRESHOLD);
    if let Some(reason) = should_recycle_on_tree_change(&diff, bulk_threshold) {
        warnings.push(format!(
            "Auto-recycled the warm JVM: {reason}. Namespaces, protocols, and vars from the previous source tree were discarded."
        ));
        let mut ignored = Vec::new();
        let (session, state_opt, state_path) = ensure_session_with_warnings(
            project_dir,
            cfg,
            None,
            true,
            idle_ttl_sec,
            Duration::from_secs(90),
            &mut ignored,
        )?;
        let post_recycle_diff = TreeSyncDiff {
            changed_files: graph.syntax_error_files.iter().cloned().collect(),
            ..Default::default()
        };
        return Ok((
            session,
            state_opt,
            state_path,
            Some(WorkspaceSync {
                curr_hashes,
                curr_head,
                diff: post_recycle_diff,
            }),
        ));
    }
    Ok((
        session,
        state_opt,
        state_path,
        Some(WorkspaceSync {
            curr_hashes,
            curr_head,
            diff,
        }),
    ))
}

/// Source files of the graph modified at or after `since_ms` (Unix epoch milliseconds).
fn files_modified_since(project_dir: &Path, graph: &ProjectNsGraph, since_ms: u64) -> Vec<String> {
    let mut out: Vec<String> = graph
        .ns_by_rel_path
        .keys()
        .chain(graph.syntax_error_files.iter())
        .filter(|rel| {
            std::fs::metadata(project_dir.join(rel))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .is_some_and(|d| d.as_millis() as u64 >= since_ms)
        })
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

pub(super) fn namespaces_for_files(graph: &ProjectNsGraph, files: &[String]) -> BTreeSet<String> {
    files
        .iter()
        .filter_map(|rel| {
            let norm = rel.trim_start_matches("./").replace('\\', "/");
            graph.ns_by_rel_path.get(&norm).cloned()
        })
        .collect()
}

/// Existing `.clj`/`.cljc` files in `files` whose `(ns ...)` header could not be parsed due to
/// syntax errors; `reload_via_nrepl` evaluates `load-file` on them so Clojure reports the real
/// reader/compiler error instead of silently treating them as deleted or unmapped scripts.
pub(super) fn broken_syntax_files_for(
    project_dir: &Path,
    graph: &ProjectNsGraph,
    files: &[String],
) -> Vec<(String, PathBuf)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for rel in files {
        let norm = rel.trim_start_matches("./").replace('\\', "/");
        if !graph.ns_by_rel_path.contains_key(&norm)
            && graph.syntax_error_files.contains(&norm)
            && seen.insert(norm.clone())
        {
            out.push((norm.clone(), project_dir.join(&norm)));
        }
    }
    out
}

pub(super) fn broken_file_ns_candidates(
    graph: &ProjectNsGraph,
    rel: &str,
    active_paths: &[String],
) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    if let Some(hint) = graph.broken_ns_by_rel_path.get(rel)
        && is_valid_namespace_symbol(hint)
    {
        out.insert(hint.clone());
    }
    for stem in deleted_file_stems(&[rel.to_string()], active_paths) {
        let inferred = stem.replace('/', ".").replace('_', "-");
        if is_valid_namespace_symbol(&inferred) {
            out.insert(inferred);
        }
    }
    out
}

/// Namespaces recorded in the last snapshot that no longer exist in the project (excluding files
/// that still exist on disk with temporary syntax errors).
pub(super) fn removed_namespaces(
    st: &ManagedSessionState,
    graph: &ProjectNsGraph,
    active_paths: &[String],
) -> Vec<String> {
    let mut still_on_disk = BTreeSet::new();
    for ns in graph.broken_ns_by_rel_path.values() {
        if is_valid_namespace_symbol(ns) {
            still_on_disk.insert(ns.clone());
        }
    }
    let unmapped_existing: Vec<String> = graph
        .existing_file_hashes
        .keys()
        .filter(|rel| !graph.ns_by_rel_path.contains_key(*rel))
        .cloned()
        .collect();
    for stem in deleted_file_stems(&unmapped_existing, active_paths) {
        let inferred = stem.replace('/', ".").replace('_', "-");
        if is_valid_namespace_symbol(&inferred) {
            still_on_disk.insert(inferred);
        }
    }
    st.ast_snapshots
        .keys()
        .filter(|ns| {
            is_valid_namespace_symbol(ns)
                && !graph.all_namespaces.contains(*ns)
                && !still_on_disk.contains(*ns)
        })
        .cloned()
        .collect()
}

fn deleted_file_stems(deleted_files: &[String], active_paths: &[String]) -> BTreeSet<String> {
    let mut stems = BTreeSet::new();
    for rel in deleted_files {
        let norm = rel.trim_start_matches("./").replace('\\', "/");
        let Some(no_ext) = norm
            .strip_suffix(".cljc")
            .or_else(|| norm.strip_suffix(".clj"))
        else {
            continue;
        };
        for ap in active_paths {
            let ap_norm = ap
                .trim_start_matches("./")
                .trim_end_matches('/')
                .replace('\\', "/");
            let stem = if ap_norm.is_empty() || ap_norm == "." {
                Some(no_ext)
            } else {
                no_ext.strip_prefix(&format!("{ap_norm}/"))
            };
            if let Some(stem) = stem
                && !stem.is_empty()
            {
                stems.insert(stem.to_string());
            }
        }
    }
    stems
}

pub(super) fn collect_removed_and_dependents(
    st: Option<&ManagedSessionState>,
    graph: &ProjectNsGraph,
    deleted_files: &[String],
    active_paths: &[String],
) -> (Vec<String>, BTreeSet<String>) {
    let mut removed: BTreeSet<String> = st
        .map(|s| {
            removed_namespaces(s, graph, active_paths)
                .into_iter()
                .collect()
        })
        .unwrap_or_default();

    let stems = deleted_file_stems(deleted_files, active_paths);
    for stem in &stems {
        let inferred = stem.replace('/', ".").replace('_', "-");
        if is_valid_namespace_symbol(&inferred) && !graph.all_namespaces.contains(&inferred) {
            removed.insert(inferred);
        }
    }

    let mut dependents = BTreeSet::new();
    if !removed.is_empty() || !stems.is_empty() {
        let removed_munged: BTreeSet<String> =
            removed.iter().map(|r| r.replace('-', "_")).collect();
        for (ns, info) in &graph.files_by_ns {
            for req in &info.requires {
                if removed.contains(req) {
                    dependents.insert(ns.clone());
                } else if !graph.all_namespaces.contains(req)
                    && !stems.is_empty()
                    && is_valid_namespace_symbol(req)
                {
                    let req_stem = req.replace('.', "/").replace('-', "_");
                    if stems.contains(&req_stem) {
                        removed.insert(req.clone());
                        dependents.insert(ns.clone());
                    }
                }
            }
            for imp in &info.imports {
                if removed.contains(imp) || removed_munged.contains(imp) {
                    dependents.insert(ns.clone());
                } else if !stems.is_empty() {
                    let imp_stem = imp.replace('.', "/").replace('-', "_");
                    if stems.contains(&imp_stem) {
                        dependents.insert(ns.clone());
                    }
                }
            }
        }
    }

    (removed.into_iter().collect(), dependents)
}

/// AST diff of `ns` between the last snapshot and the current source, if both exist.
pub(super) fn ns_ast_diff(
    st: &ManagedSessionState,
    graph: &ProjectNsGraph,
    ns: &str,
) -> Option<AstDiff> {
    let prev_stored = st.ast_snapshots.get(ns)?;
    let curr_info = graph.files_by_ns.get(ns)?;
    let prev_defs: BTreeMap<String, DefInfo> = prev_stored
        .iter()
        .map(|(k, v)| (k.clone(), DefInfo::from(v)))
        .collect();
    Some(diff_defs(&prev_defs, &curr_info.defs))
}

/// Last-synced hashes advanced only for the files that were actually reloaded or deleted.
pub(super) fn merge_synced_hashes(
    prev: &BTreeMap<String, String>,
    curr: &BTreeMap<String, String>,
    reloaded_files: &[String],
    deleted_files: &[String],
) -> BTreeMap<String, String> {
    let mut out = prev.clone();
    for rel in reloaded_files {
        let norm = rel.trim_start_matches("./").replace('\\', "/");
        match curr.get(&norm) {
            Some(h) => out.insert(norm, h.clone()),
            None => out.remove(&norm),
        };
    }
    for rel in deleted_files {
        out.remove(rel);
    }
    out
}

/// Record that the warm JVM now matches the synced subset (or full tree) of `graph`.
/// During partial `--paths` syncs, unsynced files preserve their prior AST snapshots and `git_head`
/// stays untouched until no unsynced file differences remain.
pub(super) fn record_sync(
    st: &mut ManagedSessionState,
    graph: &ProjectNsGraph,
    hashes: BTreeMap<String, String>,
    curr_head: Option<String>,
    removed_ns: &[String],
    explicit_files: Option<(&[String], &[String])>,
) {
    if let Some((changed, deleted)) = explicit_files {
        for path in changed.iter().chain(deleted) {
            st.pending_reload.remove(path);
        }
    } else {
        st.pending_reload.clear();
    }
    let full_sync = st.pending_reload.is_empty()
        && hashes == graph.file_hashes
        && graph.syntax_error_files.is_empty();
    st.file_hashes = hashes;
    if full_sync {
        st.git_head = curr_head;
    }
    update_synced_snapshots(st, graph, removed_ns, full_sync);
}

fn update_synced_snapshots(
    state: &mut ManagedSessionState,
    graph: &ProjectNsGraph,
    removed_ns: &[String],
    full_sync: bool,
) {
    for ns in removed_ns {
        state.ast_snapshots.remove(ns);
    }
    if full_sync {
        state
            .ast_snapshots
            .retain(|ns, _| graph.files_by_ns.contains_key(ns));
    }
    for (rel, ns) in &graph.ns_by_rel_path {
        if state.pending_reload.contains(rel)
            || state.file_hashes.get(rel) != graph.file_hashes.get(rel)
        {
            continue;
        }
        if state.dirty_test_ns.contains(ns) && state.ast_snapshots.contains_key(ns) {
            continue;
        }
        if let Some(info) = graph.files_by_ns.get(ns) {
            let map: BTreeMap<String, StoredDef> = info
                .defs
                .iter()
                .map(|(k, v)| (k.clone(), StoredDef::from(v)))
                .collect();
            state.ast_snapshots.insert(ns.clone(), map);
        }
    }
}

pub(super) fn advance_partial_snapshots(
    state: &mut ManagedSessionState,
    graph: &ProjectNsGraph,
    completed_removed: &[String],
    completed_reloaded: &[String],
) {
    for ns in completed_removed {
        state.ast_snapshots.remove(ns);
    }
    for ns in completed_reloaded {
        if let Some(info) = graph.files_by_ns.get(ns) {
            let map: BTreeMap<String, StoredDef> = info
                .defs
                .iter()
                .map(|(k, v)| (k.clone(), StoredDef::from(v)))
                .collect();
            state.ast_snapshots.insert(ns.clone(), map);
        }
    }
}

#[test]
fn restored_file_is_stale_after_partial_load() {
    let mut graph = ProjectNsGraph::default();
    graph
        .file_hashes
        .insert("core.clj".into(), "original".into());
    let mut diff = diff_workspace_hashes(&graph.file_hashes, &graph.file_hashes, None, None);
    include_pending(&mut diff, &BTreeSet::from(["core.clj".into()]), &graph);
    assert_eq!(diff.changed_files, ["core.clj"]);
}
