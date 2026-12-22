use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::bencode::NreplClient;
use crate::code_intel::{FailingTestSnippet, failing_test_snippets, scan_project};
use crate::daemon::{
    ManagedSessionState, SessionSummary, StoredDef, TreeSyncDiff, current_git_head,
    diff_workspace_hashes, ensure_session_with_warnings, is_managed_daemon_alive,
    lock_project_exec, save_state_if_current, should_recycle_on_tree_change, stop_session,
    touch_activity,
};
use crate::deps_edn::{ProjectConfig, resolve_project_config};
use crate::ns_graph::{
    AstDiff, DefInfo, ProjectNsGraph, collect_clj_files, diff_defs, scan_project_graph,
};
use crate::planner::{PlanError, plan_reload, topo_sort_subset};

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
pub struct LintFinding {
    pub file: String,
    pub row: u64,
    pub col: u64,
    pub level: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct LintResult {
    pub status: String,
    pub duration_ms: u64,
    pub errors: u64,
    pub warnings: u64,
    pub findings: Vec<LintFinding>,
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct EvalReport {
    pub status: String,
    pub session: SessionSummary,
    pub ns: Option<String>,
    pub values: Vec<String>,
    pub stdout: String,
    pub stderr: String,
    pub exception: Option<String>,
    pub truncated: bool,
    /// Namespaces reloaded before evaluation because their files changed since the last sync.
    pub reloaded_namespaces: Vec<String>,
    pub warnings: Vec<String>,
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
    pub explicit_aliases: Vec<String>,
    pub exclude_namespaces: Vec<String>,
    pub run_lint: bool,
    pub fresh_session: bool,
    pub port_override: Option<u16>,
    pub idle_ttl_sec: u64,
    pub timeout_ms: u64,
    pub max_length: u64,
    pub max_depth: u64,
    pub max_bytes: usize,
    pub scope: TestScope,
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

#[derive(Debug, Clone)]
pub struct EvalOptions {
    pub project_dir: std::path::PathBuf,
    pub code: String,
    pub ns: Option<String>,
    pub explicit_aliases: Vec<String>,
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

/// Split affected test namespaces (order preserved) into direct tests — namespaces that are
/// themselves changed or named `<c>-test` / `<c>-tests` for a changed namespace `c` — and the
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

fn strip_git_prefix(path: &str, prefix: &str) -> Option<String> {
    if prefix.is_empty() {
        Some(path.to_string())
    } else {
        path.strip_prefix(prefix).map(str::to_string)
    }
}

fn is_clojure_source(path: &str) -> bool {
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
fn resolve_explicit_paths(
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

#[derive(Debug, Deserialize)]
struct KondoJson {
    findings: Vec<KondoFinding>,
}

#[derive(Debug, Deserialize)]
struct KondoFinding {
    filename: String,
    row: u64,
    col: u64,
    level: String,
    message: String,
}

pub fn run_clj_kondo(project_dir: &Path, files: &[String]) -> Option<LintResult> {
    run_clj_kondo_with_timeout(project_dir, files, Duration::from_secs(30))
}

pub fn run_clj_kondo_with_timeout(
    project_dir: &Path,
    files: &[String],
    timeout: Duration,
) -> Option<LintResult> {
    if files.is_empty() {
        return Some(LintResult {
            status: "ok".to_string(),
            duration_ms: 0,
            errors: 0,
            warnings: 0,
            findings: Vec::new(),
        });
    }
    let t0 = Instant::now();
    let mut cmd = Command::new("clj-kondo");
    cmd.current_dir(project_dir)
        .arg("--config")
        .arg("{:output {:format :json}}")
        .arg("--lint")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for f in files {
        if f.starts_with('-') {
            cmd.arg(format!("./{f}"));
        } else {
            cmd.arg(f);
        }
    }
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let Ok(mut child) = cmd.spawn() else {
        return Some(LintResult {
            status: "skip".to_string(),
            duration_ms: t0.elapsed().as_millis() as u64,
            errors: 0,
            warnings: 0,
            findings: Vec::new(),
        });
    };
    let pid = child.id();
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe.take() {
            let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe.take() {
            let _ = std::io::Read::read_to_end(&mut r, &mut buf);
        }
        buf
    });
    let deadline = Instant::now() + timeout;
    let timed_out = loop {
        match child.try_wait() {
            Ok(Some(_)) => break false,
            Ok(None) => {
                if Instant::now() >= deadline {
                    unsafe {
                        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break true;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                unsafe {
                    libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
                }
                let _ = child.kill();
                let _ = child.wait();
                break true;
            }
        }
    };
    let stdout_bytes = out_handle.join().unwrap_or_default();
    let stderr_bytes = err_handle.join().unwrap_or_default();
    let duration_ms = t0.elapsed().as_millis() as u64;
    if timed_out {
        return Some(LintResult {
            status: "failed".to_string(),
            duration_ms,
            errors: 1,
            warnings: 0,
            findings: vec![LintFinding {
                file: String::new(),
                row: 0,
                col: 0,
                level: "error".to_string(),
                message: format!("clj-kondo timed out after {} ms", timeout.as_millis()),
            }],
        });
    }
    let parsed: KondoJson = match serde_json::from_slice(&stdout_bytes) {
        Ok(p) => p,
        Err(_) => {
            return Some(LintResult {
                status: "error".to_string(),
                duration_ms,
                errors: 1,
                warnings: 0,
                findings: vec![LintFinding {
                    file: String::new(),
                    row: 0,
                    col: 0,
                    level: "error".to_string(),
                    message: String::from_utf8_lossy(&stderr_bytes).trim().to_string(),
                }],
            });
        }
    };
    let mut errors = 0u64;
    let mut warnings = 0u64;
    let mut findings = Vec::new();
    for f in parsed.findings {
        if f.level == "error" {
            errors += 1;
        } else if f.level == "warning" {
            warnings += 1;
        }
        if findings.len() < 40 {
            findings.push(LintFinding {
                file: f.filename,
                row: f.row,
                col: f.col,
                level: f.level,
                message: f.message,
            });
        }
    }
    let status = if errors > 0 {
        "failed"
    } else if warnings > 0 {
        "warn"
    } else {
        "ok"
    };
    Some(LintResult {
        status: status.to_string(),
        duration_ms,
        errors,
        warnings,
        findings,
    })
}

/// A connected warm nREPL client whose JVM has been brought in line with the source tree.
struct EvalSession {
    session: SessionSummary,
    state: Option<ManagedSessionState>,
    client: NreplClient,
    project_namespaces: BTreeSet<String>,
    reloaded: Vec<String>,
    /// Compile/load error from reloading stale namespaces (the sync is then not recorded).
    sync_error: Option<String>,
    warnings: Vec<String>,
}

#[allow(clippy::too_many_arguments)]
fn open_eval_session(
    project_dir: &Path,
    explicit_aliases: &[String],
    port_override: Option<u16>,
    fresh_session: bool,
    idle_ttl_sec: u64,
    timeout_ms: u64,
    max_bytes: usize,
) -> Result<EvalSession, String> {
    let cfg = resolve_project_config(project_dir, explicit_aliases, &[])?;
    let mut warnings = Vec::new();
    let graph = match scan_project_graph(project_dir, &cfg.active_paths, &cfg.exclude_test_ns) {
        Ok(g) => {
            warnings.extend(g.warnings.iter().cloned());
            Some(g)
        }
        Err(e) => {
            warnings.push(format!(
                "Workspace namespace scan failed; automatic reload skipped: {e}"
            ));
            None
        }
    };
    let (session, mut state, state_path, sync) = ensure_synced_session(
        project_dir,
        &cfg,
        graph.as_ref(),
        port_override,
        fresh_session,
        idle_ttl_sec,
        &mut warnings,
    )?;
    let mut client = NreplClient::connect(session.port, Duration::from_millis(timeout_ms))?;
    await_preload(&mut client, timeout_ms, &mut warnings)?;
    let stale = match (&sync, &graph) {
        (Some(sync), Some(graph)) => reload_stale_tree(
            &mut client,
            project_dir,
            state.as_ref(),
            graph,
            &sync.diff,
            &cfg.active_paths,
            max_bytes,
        )?,
        _ => StaleReload::default(),
    };
    let (reloaded, sync_error) = (stale.reloaded, stale.error);
    if let (Some(graph), Some(st)) = (&graph, state.as_mut()) {
        if sync_error.is_none() {
            if let Some(sync) = sync {
                // Every loaded stale namespace (deferred tests included) was reloaded.
                st.dirty_test_ns.clear();
                record_sync(st, graph, sync.curr_hashes, sync.curr_head, &stale.removed);
                let _ = save_state_if_current(project_dir, &state_path, st);
            }
        } else {
            advance_partial_snapshots(
                st,
                graph,
                &stale.completed_removed,
                &stale.completed_reloaded,
            );
            let _ = save_state_if_current(project_dir, &state_path, st);
        }
    }
    let project_namespaces = graph
        .as_ref()
        .map(|g| g.all_namespaces.clone())
        .unwrap_or_default();
    Ok(EvalSession {
        session,
        state,
        client,
        project_namespaces,
        reloaded,
        sync_error,
        warnings,
    })
}

/// Warning added when `eval-code` input carries a manual `:reload` / `:reload-all`.
pub const MANUAL_RELOAD_WARNING: &str = "Note: cljember already auto-reloads changed namespaces in topological order before eval-code; omit :reload / :reload-all to avoid breaking defprotocol/defrecord instances.";

/// Warning added after a stale-protocol failure recycled the managed warm JVM.
pub const AUTO_RECYCLE_WARNING: &str =
    "Auto-recycled warm JVM after stale protocol error and retried.";

/// Whether `code` asks for a manual namespace reload (`:reload` / `:reload-all` keyword).
pub fn code_requests_manual_reload(code: &str) -> bool {
    code.match_indices(":reload").any(|(i, m)| {
        let rest = &code[i + m.len()..];
        let rest = rest.strip_prefix("-all").unwrap_or(rest);
        rest.chars()
            .next()
            .is_none_or(|c| !(c.is_alphanumeric() || matches!(c, '-' | '_' | '?' | '!' | '*')))
    })
}

/// Whether `text` reports a Clojure stale-protocol / reloaded-record failure: a protocol method
/// with no implementation for a class, or a `ClassCastException` between two same-named classes
/// (one from before and one from after a `defrecord`/`deftype`/`defprotocol` reload).
pub fn is_stale_protocol_error(text: &str) -> bool {
    if text.contains("AbstractMethodError") || text.contains("IncompatibleClassChangeError") {
        return true;
    }
    if text.lines().any(|l| {
        l.find("No implementation of method:").is_some_and(|i| {
            let rest = &l[i..];
            rest.find(" of protocol: ").is_some_and(|j| {
                const FOUND: &str = " found for class:";
                rest[j..].find(FOUND).is_some_and(|k| {
                    let cls = rest[j + k + FOUND.len()..]
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches(|c: char| {
                            matches!(c, '(' | ')' | ',' | ';' | ':' | '"' | '\'' | ']')
                        });
                    !cls.is_empty()
                        && cls != "nil"
                        && !cls.starts_with('[')
                        && !cls.starts_with("java.")
                        && !cls.starts_with("javax.")
                        && !cls.starts_with("jdk.")
                        && !cls.starts_with("clojure.lang.")
                })
            })
        })
    }) {
        return true;
    }
    const CAST: &str = " cannot be cast to ";
    let token = |s: &str| {
        s.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | ':' | '"' | '\'' | '[' | ']'))
            .to_string()
    };
    if text.match_indices(CAST).any(|(i, _)| {
        let left = text[..i].split_whitespace().next_back().map(token);
        let right_str = &text[i + CAST.len()..];
        let right_str = right_str.strip_prefix("class ").unwrap_or(right_str);
        let right = right_str.split_whitespace().next().map(token);
        matches!((left, right), (Some(l), Some(r)) if !l.is_empty() && l == r)
    }) {
        return true;
    }
    if text.contains(CAST) {
        const DCL: &str = "clojure.lang.DynamicClassLoader";
        let mut addrs = BTreeSet::new();
        for (idx, _) in text.match_indices(DCL) {
            let rest = text[idx + DCL.len()..].trim_start();
            if let Some(after_at) = rest.strip_prefix('@') {
                let hex: String = after_at
                    .chars()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();
                if !hex.is_empty() {
                    addrs.insert(hex);
                }
            }
        }
        if addrs.len() >= 2 {
            return true;
        }
    }
    false
}

/// Whether a failing test-namespace output reports a compile/load failure (syntax error,
/// missing file or namespace) rather than an ordinary assertion failure.
pub fn is_load_error_text(text: &str) -> bool {
    [
        "Syntax error",
        "CompilerException",
        "Could not locate",
        "No namespace:",
    ]
    .iter()
    .any(|p| text.contains(p))
}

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

pub fn execute_eval(opts: &EvalOptions) -> Result<EvalReport, String> {
    let mut report = with_stale_protocol_recycle(
        opts,
        &opts.project_dir,
        execute_eval_once,
        |r: &EvalReport| {
            (r.status != "OK").then(|| {
                let mut text = r.exception.clone().unwrap_or_default();
                text.push('\n');
                text.push_str(&r.stderr);
                (r.session.clone(), text)
            })
        },
        |o| o.fresh_session = true,
        |r| &mut r.warnings,
    )?;
    if code_requests_manual_reload(&opts.code) {
        report.warnings.push(MANUAL_RELOAD_WARNING.to_string());
    }
    Ok(report)
}

const EVAL_EX_PREFIX: &str = "__CLJEMBER_EX__\n";

fn execute_eval_once(opts: &EvalOptions) -> Result<EvalReport, String> {
    let t0 = Instant::now();
    let _exec_lock = if opts.port_override.is_none() {
        Some(lock_project_exec(&opts.project_dir)?)
    } else {
        None
    };
    let EvalSession {
        session,
        state: state_opt,
        mut client,
        project_namespaces,
        reloaded,
        sync_error,
        warnings,
    } = open_eval_session(
        &opts.project_dir,
        &opts.explicit_aliases,
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        opts.timeout_ms,
        opts.max_bytes,
    )?;
    let postprocess_trace = |raw: String| -> String {
        let mut s = if opts.strip_ansi {
            strip_ansi(&raw)
        } else {
            raw
        };
        if !opts.full_trace {
            s = trim_stack_traces(&s, &project_namespaces);
        }
        s
    };
    if let Some(err) = sync_error {
        if let Some(st) = &state_opt
            && is_managed_daemon_alive(st)
        {
            touch_activity(&st.touch_path);
        }
        return Ok(EvalReport {
            status: "COMPILE_ERROR".to_string(),
            session,
            ns: opts.ns.clone(),
            values: Vec::new(),
            stdout: String::new(),
            stderr: String::new(),
            exception: Some(postprocess_trace(err)),
            truncated: false,
            reloaded_namespaces: reloaded,
            warnings,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        });
    }
    let code_lit = serde_json::to_string(&opts.code)
        .map_err(|e| format!("failed to encode Clojure code string: {e}"))?;
    let ex_prefix_lit = serde_json::to_string(EVAL_EX_PREFIX)
        .map_err(|e| format!("failed to encode eval ex prefix: {e}"))?;
    let wrapped = format!(
        "(try \
           (let [rdr (clojure.lang.LineNumberingPushbackReader. (java.io.StringReader. {code_lit})) \
                 eof (Object.)] \
             (loop [last-v nil] \
               (let [form (clojure.core/read {{:eof eof :read-cond :allow :features #{{:clj}}}} rdr)] \
                 (if (identical? form eof) \
                   (binding [*print-length* {} *print-level* {}] (pr-str last-v)) \
                   (recur (clojure.core/eval form)))))) \
           (catch Throwable t \
             (let [sw (java.io.StringWriter.) \
                   pw (java.io.PrintWriter. sw)] \
               (.printStackTrace t pw) \
               (.flush pw) \
               (str {ex_prefix_lit} (str sw)))))",
        opts.max_length, opts.max_depth
    );
    let mut resp = client.eval(&wrapped, opts.ns.as_deref(), opts.max_bytes)?;
    let was_truncated = resp.truncated;
    resp.values = resp
        .values
        .into_iter()
        .map(|v| {
            if was_truncated && v.starts_with('"') && (!v.ends_with('"') || v.len() == 1) {
                unquote_clojure_prefix(&v[1..])
            } else {
                unquote_clojure_string(&v)
            }
        })
        .collect();
    let caught_ex = if resp
        .values
        .last()
        .is_some_and(|v| v.starts_with(EVAL_EX_PREFIX))
    {
        resp.values.pop().and_then(|v| {
            v.strip_prefix(EVAL_EX_PREFIX)
                .map(|s| s.trim_end().to_string())
        })
    } else {
        None
    };
    if let Some(st) = &state_opt
        && is_managed_daemon_alive(st)
    {
        touch_activity(&st.touch_path);
    }
    let has_error_status = resp.status.iter().any(|s| {
        matches!(
            s.as_str(),
            "error"
                | "eval-error"
                | "namespace-not-found"
                | "unknown-session"
                | "session-closed"
                | "interrupted"
        )
    });
    let status =
        if caught_ex.is_some() || resp.ex.is_some() || resp.root_ex.is_some() || has_error_status {
            "EVAL_ERROR"
        } else {
            "OK"
        };
    let stdout = if opts.strip_ansi {
        strip_ansi(&resp.stdout)
    } else {
        resp.stdout
    };
    let stderr = postprocess_trace(resp.stderr);
    let mut exception = caught_ex
        .or(resp.ex)
        .or(resp.root_ex)
        .map(postprocess_trace);
    if status == "EVAL_ERROR" && exception.is_none() {
        let msg = if resp.status.contains("namespace-not-found") {
            format!(
                "Namespace `{}` was not found in the warm JVM.",
                opts.ns.as_deref().unwrap_or("<unknown>")
            )
        } else if resp.status.contains("interrupted") {
            "Evaluation was interrupted.".to_string()
        } else if resp.status.contains("unknown-session") || resp.status.contains("session-closed")
        {
            "nREPL session was closed or not found.".to_string()
        } else {
            let list: Vec<&str> = resp.status.iter().map(String::as_str).collect();
            format!("nREPL evaluation failed with status [{}].", list.join(", "))
        };
        exception = Some(msg);
    }
    Ok(EvalReport {
        status: status.to_string(),
        session,
        ns: resp.ns,
        values: resp.values,
        stdout,
        stderr,
        exception,
        truncated: resp.truncated,
        reloaded_namespaces: reloaded,
        warnings,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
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
    let _exec_lock = if opts.port_override.is_none() {
        Some(lock_project_exec(&opts.project_dir)?)
    } else {
        None
    };
    let graph = scan_project_graph(&opts.project_dir, &cfg.active_paths, &cfg.exclude_test_ns)?;

    let mut warnings = graph.warnings.clone();
    let (session, mut state_opt, state_path, sync) = ensure_synced_session(
        &opts.project_dir,
        &cfg,
        Some(&graph),
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        &mut warnings,
    )?;

    let (mut changed_files, mut deleted_files) = if !opts.explicit_paths.is_empty() {
        resolve_explicit_paths(
            &opts.project_dir,
            &opts.explicit_paths,
            state_opt.as_ref(),
            &mut warnings,
        )?
    } else {
        detect_git_changed_files(&opts.project_dir)?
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

    let lint_res = if opts.run_lint {
        run_clj_kondo_with_timeout(
            &opts.project_dir,
            &changed_files,
            Duration::from_millis(opts.timeout_ms.max(1)),
        )
    } else {
        None
    };

    let (direct_tests, indirect_tests) = partition_direct_tests(&plan.affected_tests, &changed_ns);
    let (run_direct, indirect_tests, mut skipped_tests) =
        select_scoped_tests(opts.scope, direct_tests.clone(), indirect_tests);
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

    let mut client = NreplClient::connect(session.port, Duration::from_millis(opts.timeout_ms))?;
    await_preload(&mut client, opts.timeout_ms, &mut warnings)?;
    let reload_out = reload_via_nrepl(
        &mut client,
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
    let reload_err = reload_out.error;
    let raw_cap = raw_test_output_cap(opts.max_bytes, opts.full_trace);
    let mut test_results = Vec::new();
    let t_test = Instant::now();
    if reload_err.is_none() {
        test_results = run_tests_serial(&mut client, &run_direct, raw_cap)?;
        let direct_failed = test_results.iter().any(|r| r.status != "ok");
        if indirect_tests.is_empty() {
            // Nothing else to run.
        } else if opts.fail_fast && direct_failed {
            warnings.push(format!(
                "Fail-fast: skipped {} indirect test namespace(s) after a direct test failure; pass --no-fail-fast to run them.",
                indirect_tests.len()
            ));
            skipped_tests.extend(indirect_tests);
        } else if indirect_tests.len() > 1 {
            test_results.extend(run_tests_parallel_with_retry(
                &mut client,
                &indirect_tests,
                raw_cap,
                opts.timeout_ms,
                &mut warnings,
            )?);
        } else {
            test_results.extend(run_tests_serial(&mut client, &indirect_tests, raw_cap)?);
        }
    }
    let test_ms = t_test.elapsed().as_millis() as u64;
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
                    record_sync(st, &graph, hashes, sync.curr_head, &removed_ns);
                }
                None => advance_partial_snapshots(st, &graph, &removed_ns, &reload_order),
            }
        } else if reload_err.is_some() {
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

    let status = if reload_err.is_some() {
        "COMPILE_ERROR"
    } else if total_fail > 0 || total_error > 0 || test_results.iter().any(|r| r.status != "ok") {
        "TEST_FAILED"
    } else if lint_failed {
        "LINT_FAILED"
    } else {
        "OK"
    };

    Ok(RunChangedReport {
        status: status.to_string(),
        session,
        changed_files,
        changed_namespaces: changed_ns.into_iter().collect(),
        reloaded_namespaces: reload_order,
        unmapped_symbols: unmap_pairs
            .into_iter()
            .map(|(ns, sym)| format!("{ns}/{sym}"))
            .collect(),
        affected_test_namespaces: plan.affected_tests,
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
    let _exec_lock = if opts.port_override.is_none() {
        Some(lock_project_exec(&opts.project_dir)?)
    } else {
        None
    };
    let mut warnings = Vec::new();
    let graph = match scan_project_graph(&opts.project_dir, &cfg.active_paths, &cfg.exclude_test_ns)
    {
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
    let _ = (opts.max_length, opts.max_depth);
    let explicit_set: BTreeSet<String> = namespaces.iter().cloned().collect();
    let closure = graph.as_ref().map(|g| forward_closure(g, &namespaces));
    let mut client = NreplClient::connect(session.port, Duration::from_millis(opts.timeout_ms))?;
    await_preload(&mut client, opts.timeout_ms, &mut warnings)?;
    let reload = plan_and_reload_namespaces(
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
    let reload_list = reload.reloaded_namespaces;
    let reload_ms = reload.reload_ms;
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
        let mut out = Vec::new();
        for ns in &namespaces {
            out.extend(match vars_by_ns.get(ns) {
                Some(vars) => run_test_vars(&mut client, ns, vars, raw_cap)?,
                None => run_tests_serial(&mut client, std::slice::from_ref(ns), raw_cap)?,
            });
        }
        out
    };
    let test_ms = t_test.elapsed().as_millis() as u64;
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
                );
            }
        } else if reload_err.is_some() {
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

    let status = if reload_err.is_some() {
        "COMPILE_ERROR"
    } else if total_fail > 0 || total_error > 0 || test_results.iter().any(|r| r.status != "ok") {
        "TEST_FAILED"
    } else {
        "OK"
    };

    Ok(RunChangedReport {
        status: status.to_string(),
        session,
        changed_files: reload.changed_files,
        changed_namespaces: reload.changed_namespaces,
        reloaded_namespaces: reload_list,
        unmapped_symbols: reload.unmapped_symbols,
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

struct NamespacesReloadOutcome {
    changed_files: Vec<String>,
    changed_namespaces: Vec<String>,
    reloaded_namespaces: Vec<String>,
    removed_namespaces: Vec<String>,
    completed_removed: Vec<String>,
    completed_reloaded: Vec<String>,
    unmapped_symbols: Vec<String>,
    deferred: BTreeSet<String>,
    reload_ms: u64,
    error: Option<String>,
    cycle_detected: bool,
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
fn plan_and_reload_namespaces(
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
            unmapped_symbols: Vec::new(),
            deferred: BTreeSet::new(),
            reload_ms: out.duration_ms,
            error: out.error,
            cycle_detected: false,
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
        if let Some(st) = state_opt {
            for ns in &stale_ns {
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
            &removed_ns,
            &unmap_pairs,
            &remove_methods,
            &broken_files,
            &force_set,
            &reload_order,
            &[],
            max_bytes,
        )?;
        let unmapped_symbols = unmap_pairs
            .into_iter()
            .map(|(ns, sym)| format!("{ns}/{sym}"))
            .collect();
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
                &removed_ns,
                &unmap_pairs,
                &remove_methods,
                &broken_files,
                &force_set,
                &reload_order,
                &[],
                max_bytes,
            )?;
            let unmapped_symbols = unmap_pairs
                .into_iter()
                .map(|(ns, sym)| format!("{ns}/{sym}"))
                .collect();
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
                unmapped_symbols: Vec::new(),
                deferred: BTreeSet::new(),
                reload_ms: t_reload.elapsed().as_millis() as u64,
                error: out.error,
                cycle_detected: false,
            })
        }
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

/// Split a reload order into the namespaces to reload now and the test namespaces deferred
/// because they lie outside `closure` (the forward closure of the tests being run).
/// `None` defers nothing.
fn split_deferred_tests(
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

/// Source-tree view captured when a managed session is attached.
struct WorkspaceSync {
    curr_hashes: BTreeMap<String, String>,
    curr_head: Option<String>,
    /// Changes since the last sync still to be applied to the warm JVM (empty after a recycle).
    diff: TreeSyncDiff,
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
fn ensure_synced_session(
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
        diff.protocol_or_type_changed = namespaces_for_files(graph, &diff.changed_files)
            .iter()
            .any(|ns| ns_ast_diff(st, graph, ns).is_some_and(|d| d.protocol_or_type_changed));
    }
    if let Some(reason) = should_recycle_on_tree_change(&diff) {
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

fn namespaces_for_files(graph: &ProjectNsGraph, files: &[String]) -> BTreeSet<String> {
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
fn broken_syntax_files_for(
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

fn broken_file_ns_candidates(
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
fn removed_namespaces(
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

fn collect_removed_and_dependents(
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
fn ns_ast_diff(st: &ManagedSessionState, graph: &ProjectNsGraph, ns: &str) -> Option<AstDiff> {
    let prev_stored = st.ast_snapshots.get(ns)?;
    let curr_info = graph.files_by_ns.get(ns)?;
    let prev_defs: BTreeMap<String, DefInfo> = prev_stored
        .iter()
        .map(|(k, v)| (k.clone(), DefInfo::from(v)))
        .collect();
    Some(diff_defs(&prev_defs, &curr_info.defs))
}

/// Result of [`reload_stale_tree`].
#[derive(Debug, Default)]
struct StaleReload {
    /// Reload order actually sent (each reload guarded by `find-ns`).
    reloaded: Vec<String>,
    removed: Vec<String>,
    completed_removed: Vec<String>,
    completed_reloaded: Vec<String>,
    /// Compile/load error or dependency cycle.
    error: Option<String>,
}

/// Bring the warm JVM in line with files changed since the last sync: drop deleted namespaces
/// and vars, then reload the reverse closure of the stale namespaces (and any previously
/// deferred test namespaces) that are already loaded.
fn reload_stale_tree(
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
    if let Some(st) = st {
        for ns in &stale_ns {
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
    })
}

/// Last-synced hashes advanced only for the files that were actually reloaded or deleted.
fn merge_synced_hashes(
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
fn record_sync(
    st: &mut ManagedSessionState,
    graph: &ProjectNsGraph,
    hashes: BTreeMap<String, String>,
    curr_head: Option<String>,
    removed_ns: &[String],
) {
    let full_sync = hashes == graph.file_hashes && graph.syntax_error_files.is_empty();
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
        if state.file_hashes.get(rel) != graph.file_hashes.get(rel) {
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

fn advance_partial_snapshots(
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

const RELOAD_OK_MARKER: &str = "__CLJEMBER_RELOAD_OK__";
const RELOAD_ERR_PREFIX: &str = "__CLJEMBER_RELOAD_ERR__\n";

struct ReloadOutcome {
    duration_ms: u64,
    completed_removed: Vec<String>,
    completed_reloaded: Vec<String>,
    error: Option<String>,
}

/// Clojure `(fn [t] ...)` formatting a `Throwable` with its full cause chain, source file/line
/// metadata (from `ex-data`), and bounded non-compiler `ex-data`. Uses only `clojure.core` and
/// `java.lang` so it never depends on nREPL middleware or `clojure.main`.
fn format_throwable_fn_expr(max_bytes: usize) -> String {
    format!(
        "(fn [t] \
           (let [fmt-one (fn [e] \
                           (let [cls (.getName (class e)) \
                                 msg (.getMessage e) \
                                 data (when (instance? clojure.lang.IExceptionInfo e) (ex-data e)) \
                                 src (:clojure.error/source data) \
                                 line (:clojure.error/line data) \
                                 col (:clojure.error/column data) \
                                 loc (when (and src line (not (and msg (.contains ^String msg (str src \":\" line))))) \
                                       (str \" (\" src \":\" line (when col (str \":\" col)) \")\")) \
                                 extra (when (map? data) \
                                         (not-empty (into {{}} (remove (fn [[k _]] (and (keyword? k) (= \"clojure.error\" (namespace k))))) data))) \
                                 extra-str (when extra \
                                             (binding [*print-length* 10 *print-level* 4] \
                                               (let [s (pr-str extra)] \
                                                 (str \"\\n  ex-data: \" (if (> (count s) 512) (str (subs s 0 512) \"...\") s)))))] \
                             (str cls (when msg (str \": \" msg)) loc extra-str))) \
                 sb (StringBuilder.)] \
             (loop [cur t depth 0 seen #{{}}] \
               (when (and cur (< depth 10) (not (contains? seen cur))) \
                 (when (pos? depth) (.append sb \"\\nCaused by: \")) \
                 (.append sb (fmt-one cur)) \
                 (recur (.getCause cur) (inc depth) (conj seen cur)))) \
             (let [s (str sb)] \
               (if (> (count s) {max_bytes}) \
                 (str (subs s 0 {max_bytes}) \"\\n... [truncated]\") \
                 s))))"
    )
}

/// Reload phase: remove deleted namespaces, unmap deleted vars, and reload in topological order.
/// Returns `ReloadOutcome` with the completed prefix so partial failures keep AST snapshots aligned.
#[allow(clippy::too_many_arguments)]
fn reload_via_nrepl(
    client: &mut NreplClient,
    removed_ns: &[String],
    unmap_pairs: &[(String, String)],
    remove_methods: &[(String, String, String)],
    broken_files: &[(String, PathBuf)],
    changed_ns: &BTreeSet<String>,
    reload_order: &[String],
    test_namespaces: &[String],
    max_bytes: usize,
) -> Result<ReloadOutcome, String> {
    let test_ns_set: BTreeSet<&str> = test_namespaces.iter().map(String::as_str).collect();
    let reload_order_set: BTreeSet<&str> = reload_order.iter().map(String::as_str).collect();
    let t_reload = Instant::now();
    if !removed_ns.is_empty()
        || !unmap_pairs.is_empty()
        || !remove_methods.is_empty()
        || !broken_files.is_empty()
        || !reload_order.is_empty()
    {
        let fmt_ex = format_throwable_fn_expr(max_bytes);
        let ok_lit = serde_json::to_string(RELOAD_OK_MARKER)
            .map_err(|e| format!("failed to encode reload ok marker: {e}"))?;
        let err_prefix_lit = serde_json::to_string(RELOAD_ERR_PREFIX)
            .map_err(|e| format!("failed to encode reload err prefix: {e}"))?;
        let mut expr = format!(
            "(let [cur (volatile! nil)\n      done-rm (volatile! [])\n      done-rl (volatile! [])\n      fmt-ex {fmt_ex}]\n  (try\n    (do\n"
        );
        for ns in removed_ns {
            if !is_valid_namespace_symbol(ns) {
                continue;
            }
            let ns_lit = serde_json::to_string(ns)
                .map_err(|e| format!("failed to encode removed ns: {e}"))?;
            expr.push_str(&format!(
                "      (vreset! cur '{ns})\n      (when (find-ns '{ns}) (remove-ns '{ns}))\n      (vswap! done-rm conj {ns_lit})\n"
            ));
        }
        let push_ns_cleanup = |buf: &mut String, target_ns: &str| -> Result<(), String> {
            if !is_valid_namespace_symbol(target_ns) {
                return Ok(());
            }
            for (ns, sym) in unmap_pairs {
                if ns == target_ns && is_valid_var_symbol(sym) {
                    buf.push_str(&format!(
                        "      (when-let [n (find-ns '{ns})] (ns-unmap n '{sym}))\n"
                    ));
                }
            }
            for (ns, sym, dispatch) in remove_methods {
                if ns == target_ns && is_valid_resolvable_symbol(sym) {
                    let dispatch_lit = serde_json::to_string(dispatch)
                        .map_err(|e| format!("failed to encode dispatch value: {e}"))?;
                    buf.push_str(&format!(
                        "      (try (when-let [n (find-ns '{ns})] (binding [*ns* n] (when-let [m (resolve '{sym})] (when (and (var? m) (instance? clojure.lang.MultiFn @m)) (remove-method @m (eval (read-string {{:read-cond :allow :features #{{:clj}}}} {dispatch_lit}))))))) (catch Throwable _ nil))\n"
                    ));
                }
            }
            Ok(())
        };
        let mut orphan_cleanup_ns: BTreeSet<&str> = BTreeSet::new();
        for (ns, _) in unmap_pairs {
            if !reload_order_set.contains(ns.as_str()) {
                orphan_cleanup_ns.insert(ns.as_str());
            }
        }
        for (ns, _, _) in remove_methods {
            if !reload_order_set.contains(ns.as_str()) {
                orphan_cleanup_ns.insert(ns.as_str());
            }
        }
        for ns in orphan_cleanup_ns {
            push_ns_cleanup(&mut expr, ns)?;
        }
        for (rel, abs_path) in broken_files {
            let rel_lit = serde_json::to_string(rel)
                .map_err(|e| format!("failed to encode broken file label: {e}"))?;
            let path_lit = serde_json::to_string(&abs_path.to_string_lossy())
                .map_err(|e| format!("failed to encode broken file path: {e}"))?;
            expr.push_str(&format!(
                "      (vreset! cur {rel_lit})\n      (clojure.core/load-file {path_lit})\n"
            ));
        }
        for ns in reload_order {
            if !is_valid_namespace_symbol(ns) {
                return Err(format!("invalid namespace symbol in reload order: `{ns}`"));
            }
            let ns_lit = serde_json::to_string(ns)
                .map_err(|e| format!("failed to encode reload ns: {e}"))?;
            expr.push_str(&format!("      (vreset! cur '{ns})\n"));
            push_ns_cleanup(&mut expr, ns)?;
            if changed_ns.contains(ns) || test_ns_set.contains(ns.as_str()) {
                expr.push_str(&format!(
                    "      (require '{ns} :reload)\n      (vswap! done-rl conj {ns_lit})\n"
                ));
            } else {
                // Reload intermediate/optional reverse dependents only if already loaded in the JVM;
                // unloaded optional namespaces (e.g. CLJS-only helpers or Babashka scripts under src/test)
                // hold no stale vars and may reference libraries absent from the JVM test classpath.
                expr.push_str(&format!(
                    "      (when (find-ns '{ns}) (require '{ns} :reload) (vswap! done-rl conj {ns_lit}))\n"
                ));
            }
        }
        expr.push_str(&format!(
            "      {ok_lit})\n    (catch Throwable t\n      (str {err_prefix_lit} (apply str (interpose \",\" @done-rm)) \"\\n\" (apply str (interpose \",\" @done-rl)) \"\\n\" (when-let [ns-sym @cur] (str \"Namespace: \" ns-sym \"\\n\")) (fmt-ex t)))))"
        ));
        let resp = client.eval(&expr, None, test_wire_budget(max_bytes, 1))?;
        if let Some(val) = resp.values.last().map(|v| unquote_clojure_string(v)) {
            if val == RELOAD_OK_MARKER {
                return Ok(ReloadOutcome {
                    duration_ms: t_reload.elapsed().as_millis() as u64,
                    completed_removed: removed_ns.to_vec(),
                    completed_reloaded: reload_order.to_vec(),
                    error: None,
                });
            }
            if let Some(rest) = val.strip_prefix(RELOAD_ERR_PREFIX) {
                let mut lines = rest.splitn(3, '\n');
                let rm_line = lines.next().unwrap_or("");
                let rl_line = lines.next().unwrap_or("");
                let err_body = lines.next().unwrap_or(rest);
                let parse_csv = |s: &str| -> Vec<String> {
                    s.split(',')
                        .filter(|x| !x.is_empty())
                        .map(str::to_string)
                        .collect()
                };
                return Ok(ReloadOutcome {
                    duration_ms: t_reload.elapsed().as_millis() as u64,
                    completed_removed: parse_csv(rm_line),
                    completed_reloaded: parse_csv(rl_line),
                    error: Some(err_body.trim().to_string()),
                });
            }
        }
        if resp.ex.is_some() || resp.root_ex.is_some() {
            return Ok(ReloadOutcome {
                duration_ms: t_reload.elapsed().as_millis() as u64,
                completed_removed: Vec::new(),
                completed_reloaded: Vec::new(),
                error: Some(fallback_error_output(&resp)),
            });
        }
        let list: Vec<&str> = resp.status.iter().map(String::as_str).collect();
        return Err(format!(
            "nREPL reload did not return completion marker (status: [{}])",
            list.join(", ")
        ));
    }
    Ok(ReloadOutcome {
        duration_ms: t_reload.elapsed().as_millis() as u64,
        completed_removed: Vec::new(),
        completed_reloaded: Vec::new(),
        error: None,
    })
}

/// Clojure `(fn [tns-symbol] ...)` running one test namespace with an isolated
/// `clojure.test/*test-out*` StringWriter and returning `"status\ttest\tpass\tfail\terror\n<output>"`.
///
/// Never binds `*print-length*`/`*print-level*` around user code or `clojure.test/run-tests`
/// (tests calling `pr-str` would otherwise be corrupted); captured report output is bounded to
/// `max_bytes` instead.
fn run_one_test_fn_expr(max_bytes: usize) -> String {
    let require_fresh = require_fresh_expr("tns");
    let fmt_ex = format_throwable_fn_expr(max_bytes);
    format!(
        "(fn [tns] \
           (let [sw (java.io.StringWriter.) \
                 fmt-ex {fmt_ex} \
                 res (try \
                       {require_fresh} \
                       (binding [clojure.test/*test-out* sw] \
                         (let [r (clojure.test/run-tests tns)] \
                           (assoc r :status (if (and (zero? (:fail r 0)) (zero? (:error r 0))) \"ok\" \"failed\")))) \
                       (catch Throwable t \
                         {{:test 0 :pass 0 :fail 0 :error 1 :status \"exception\" \
                           :exception (fmt-ex t)}})) \
                 out-str (str sw) \
                 out-str (if-let [ex (:exception res)] \
                           (if (seq out-str) (str out-str \"\\n\" ex) ex) \
                           out-str) \
                 out-str (if (> (count out-str) {max_bytes}) \
                           (str (subs out-str 0 {max_bytes}) \"\\n... [truncated]\") \
                           out-str)] \
             (str (:status res) \"\\t\" (:test res 0) \"\\t\" (:pass res 0) \"\\t\" (:fail res 0) \"\\t\" (:error res 0) \"\\n\" out-str)))"
    )
}

/// Clojure form requiring the namespace bound to `sym` unless it already exists.
///
/// A failed `require` removes the half-created namespace but leaves the lib in
/// `clojure.core/*loaded-libs*` (the `ns` form registers it before the error), so a later plain
/// `require` of it, or of a namespace depending on it, would silently skip loading. Such phantom
/// libs (no namespace) are purged first, so the next attempt loads the fixed source again.
fn require_fresh_expr(sym: &str) -> String {
    format!(
        "(when-not (find-ns {sym}) \
           (dosync (alter @#'clojure.core/*loaded-libs* \
                          (fn [libs] (into (sorted-set) (filter find-ns) libs)))) \
           (require {sym}))"
    )
}

const PARALLEL_RESULT_SEPARATOR: &str = "\n<<<CLJEMBER-NS-RESULT>>>\n";

fn parse_test_result(tns: &str, raw: &str) -> Option<TestNsResult> {
    let mut lines = raw.splitn(2, '\n');
    let header = lines.next().unwrap_or("");
    let body = lines.next().unwrap_or("").trim().to_string();
    let cols: Vec<&str> = header.split('\t').collect();
    if cols.len() != 5 {
        return None;
    }
    Some(TestNsResult {
        namespace: tns.to_string(),
        status: cols[0].to_string(),
        tests: cols[1].parse().unwrap_or(0),
        pass: cols[2].parse().unwrap_or(0),
        fail: cols[3].parse().unwrap_or(0),
        error: cols[4].parse().unwrap_or(0),
        output: body,
        failing_test_sources: Vec::new(),
    })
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

/// Worst-case wire byte budget for an nREPL `pr-str` string value whose Clojure `(count ...)`
/// is already bounded to `max_bytes` UTF-16 code units.
///
/// Each UTF-16 code unit expands to at most 3 UTF-8 bytes (or 2 bytes for `\"`, `\\`, `\n`, `\t`),
/// so `4 * max_bytes + 4096` per namespace guarantees `NreplClient::eval` never drops a bounded
/// test-result envelope due to `pr-str` escaping expansion.
pub fn test_wire_budget(max_bytes: usize, ns_count: usize) -> usize {
    max_bytes
        .saturating_mul(4)
        .saturating_add(4096)
        .saturating_mul(ns_count.max(1))
}

fn fallback_error_output(resp: &crate::bencode::EvalResponse) -> String {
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

/// Run test namespaces one at a time (in order) in the warm JVM.
fn run_tests_serial(
    client: &mut NreplClient,
    test_namespaces: &[String],
    max_bytes: usize,
) -> Result<Vec<TestNsResult>, String> {
    let run_one = run_one_test_fn_expr(max_bytes);
    let wire_budget = test_wire_budget(max_bytes, 1);
    let mut results = Vec::new();
    for tns in test_namespaces {
        if !is_valid_namespace_symbol(tns) {
            return Err(format!("invalid test namespace symbol: `{tns}`"));
        }
        let test_expr = format!("(do (require 'clojure.test) ({run_one} '{tns}))");
        let resp = client.eval(&test_expr, None, wire_budget)?;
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
        .filter(|r| {
            r.status != "ok" && !(r.status == "error" && r.output.contains(" timed out after "))
        })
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
    let run_one = run_one_test_fn_expr(max_bytes);
    let fmt_ex = format_throwable_fn_expr(max_bytes);
    let require_fresh = require_fresh_expr("tns");
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 8)
        .min(test_namespaces.len());
    let ns_vec = test_namespaces
        .iter()
        .map(|t| format!("'{t}"))
        .collect::<Vec<_>>()
        .join(" ");
    let sep_lit = serde_json::to_string(PARALLEL_RESULT_SEPARATOR)
        .map_err(|e| format!("failed to encode separator: {e}"))?;
    let expr = format!(
        "(do \
           (require 'clojure.test 'clojure.string) \
           (let [nss [{ns_vec}] \
                 run-one {run_one} \
                 fmt-ex {fmt_ex} \
                 load-errs (into {{}} \
                             (keep (fn [tns] \
                                     (when-not (find-ns tns) \
                                       (try {require_fresh} nil \
                                         (catch Throwable t \
                                           [tns (str \"exception\\t0\\t0\\t0\\t1\\n\" (fmt-ex t))])))) \
                             nss))] \
             (let [tf (let [base (java.util.concurrent.Executors/defaultThreadFactory)] \
                        (reify java.util.concurrent.ThreadFactory \
                          (newThread [_ r] \
                            (doto (.newThread base r) (.setDaemon true))))) \
                   pool (java.util.concurrent.Executors/newFixedThreadPool {threads} tf) \
                   now-ms (fn [] (quot (System/nanoTime) 1000000))] \
               (try \
                 (let [futs (mapv (fn [tns] \
                                    (let [started (atom nil) \
                                          task (bound-fn [] \
                                                 (reset! started (now-ms)) \
                                                 (or (get load-errs tns) (run-one tns)))] \
                                      [tns started (.submit pool ^java.util.concurrent.Callable task)])) \
                                  nss)] \
                   (try \
                     (clojure.string/join {sep_lit} \
                       (mapv (fn [[tns started ^java.util.concurrent.Future f]] \
                               (try \
                                 (let [rem-ms (if-let [s @started] \
                                                (max 1 (- {timeout_ms} (- (now-ms) s))) \
                                                {timeout_ms})] \
                                   (.get f (long rem-ms) java.util.concurrent.TimeUnit/MILLISECONDS)) \
                                 (catch java.util.concurrent.TimeoutException _ \
                                   (.cancel f true) \
                                   (str \"error\\t0\\t0\\t0\\t1\\nTest namespace `\" tns \"` timed out after {timeout_ms} ms.\")) \
                                 (catch Throwable t \
                                   (.cancel f true) \
                                   (str \"exception\\t0\\t0\\t0\\t1\\n\" (fmt-ex t))))) \
                             futs)) \
                     (finally \
                       (doseq [[_ _ ^java.util.concurrent.Future f] futs] \
                         (.cancel f true))))) \
                 (finally (.shutdownNow pool))))))"
    );
    let budget = test_wire_budget(max_bytes, test_namespaces.len());
    let waves = test_namespaces.len().div_ceil(threads) as u64;
    let margin_ms = timeout_ms.clamp(2_000, 15_000);
    let batch_timeout =
        Duration::from_millis(timeout_ms.saturating_mul(waves).saturating_add(margin_ms));
    client.set_read_timeout(batch_timeout)?;
    let resp = client.eval(&expr, None, budget);
    client.set_read_timeout(Duration::from_millis(timeout_ms))?;
    let resp = resp?;
    let raw = resp
        .values
        .last()
        .map(|v| unquote_clojure_string(v))
        .unwrap_or_default();
    let parts: Vec<&str> = if raw.is_empty() {
        Vec::new()
    } else {
        raw.split(PARALLEL_RESULT_SEPARATOR).collect()
    };
    if parts.len() != test_namespaces.len() {
        let msg = fallback_error_output(&resp);
        return Ok(test_namespaces
            .iter()
            .map(|t| error_result(t, msg.clone()))
            .collect());
    }
    Ok(test_namespaces
        .iter()
        .zip(parts)
        .map(|(t, p)| parse_test_result(t, p).unwrap_or_else(|| error_result(t, p.to_string())))
        .collect())
}

/// Decode a Clojure `pr-str` string literal (`"..."`) into its raw contents.
///
/// Unlike `serde_json::from_str::<String>`, Clojure's `pr-str` does not escape raw control
/// characters such as ANSI color escapes (`\x1b`), so this decoder unescapes Clojure string
/// escape sequences (`\"`, `\\`, `\n`, `\r`, `\t`, `\b`, `\f`, `\uXXXX`) while preserving all
/// other characters verbatim.
pub fn unquote_clojure_string(s: &str) -> String {
    let Some(inner) = s.strip_prefix('"').and_then(|rest| rest.strip_suffix('"')) else {
        return s.to_string();
    };
    unquote_clojure_inner(inner, false)
}

fn unquote_clojure_prefix(inner: &str) -> String {
    unquote_clojure_inner(inner, true)
}

fn unquote_clojure_inner(inner: &str, drop_incomplete_tail: bool) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('b') => out.push('\u{0008}'),
            Some('f') => out.push('\u{000C}'),
            Some('u') => {
                let mut hex = String::with_capacity(4);
                for _ in 0..4 {
                    if let Some(h) = chars.next() {
                        hex.push(h);
                    }
                }
                if hex.len() == 4
                    && let Ok(code) = u32::from_str_radix(&hex, 16)
                    && let Some(ch) = char::from_u32(code)
                {
                    out.push(ch);
                } else if !drop_incomplete_tail {
                    out.push_str("\\u");
                    out.push_str(&hex);
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => {
                if !drop_incomplete_tail {
                    out.push('\\');
                }
            }
        }
    }
    out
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
    let var_syms = vars
        .iter()
        .map(|v| format!("'{v}"))
        .collect::<Vec<_>>()
        .join(" ");
    let require_fresh = require_fresh_expr(&format!("'{tns}"));
    let fmt_ex = format_throwable_fn_expr(max_bytes);
    let expr = format!(
        "(do (require 'clojure.test) \
           (let [sw (java.io.StringWriter.) \
                 fmt-ex {fmt_ex} \
                 res (try \
                       (require 'clojure.string) \
                       {require_fresh} \
                       (let [syms [{var_syms}] \
                             missing (remove resolve syms)] \
                         (when (seq missing) \
                           (throw (ex-info (str \"No such test var(s): \" (clojure.string/join \", \" missing)) {{}}))) \
                         (binding [clojure.test/*test-out* sw \
                                   clojure.test/*report-counters* (ref clojure.test/*initial-report-counters*)] \
                           (clojure.test/do-report {{:type :begin-test-ns :ns (the-ns '{tns})}}) \
                           (clojure.test/test-vars (map resolve syms)) \
                           (let [r @clojure.test/*report-counters*] \
                             (clojure.test/do-report (assoc r :type :summary)) \
                             (assoc r :status (if (and (zero? (:fail r 0)) (zero? (:error r 0))) \"ok\" \"failed\"))))) \
                       (catch Throwable t \
                         {{:test 0 :pass 0 :fail 0 :error 1 :status \"exception\" \
                           :exception (fmt-ex t)}})) \
                 out-str (str sw) \
                 out-str (if-let [ex (:exception res)] (if (seq out-str) (str out-str \"\\n\" ex) ex) out-str) \
                 out-str (if (> (count out-str) {max_bytes}) (str (subs out-str 0 {max_bytes}) \"\\n... [truncated]\") out-str)] \
             (str (:status res) \"\\t\" (:test res 0) \"\\t\" (:pass res 0) \"\\t\" (:fail res 0) \"\\t\" (:error res 0) \"\\n\" out-str)))"
    );
    let resp = client.eval(&expr, None, test_wire_budget(max_bytes, 1))?;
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

/// Remove ANSI/VT escape sequences (CSI color/SGR codes, OSC, DCS, charset, and 2-byte ESC).
pub fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() {
            break;
        }
        match bytes[i + 1] {
            // CSI: ESC [ <params 0x30..=0x3F>* <interm 0x20..=0x2F>* <final 0x40..=0x7E>
            b'[' => {
                i += 2;
                while i < bytes.len() && (0x30..=0x3F).contains(&bytes[i]) {
                    i += 1;
                }
                while i < bytes.len() && (0x20..=0x2F).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() && (0x40..=0x7E).contains(&bytes[i]) {
                    i += 1;
                }
            }
            // OSC: ESC ] ... (BEL | ESC \)
            b']' => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // DCS / SOS / PM / APC: terminated by ST (ESC \)
            b'P' | b'X' | b'^' | b'_' => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // Character set designation: ESC ( X, etc.
            b'(' | b')' | b'*' | b'+' => {
                i = (i + 3).min(bytes.len());
            }
            _ => {
                i += 2;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

enum FrameLine {
    NotFrame,
    MoreOmitted,
    Frame(String),
}

fn is_frame_target_token(tok: &str) -> bool {
    if tok.is_empty() || tok.ends_with(':') {
        return false;
    }
    let first = tok.as_bytes()[0];
    if matches!(first, b'(' | b'[' | b'{' | b'"' | b':' | b'\'' | b';') {
        return false;
    }
    !tok.bytes().any(|b| b.is_ascii_whitespace())
        && (tok.contains('.') || tok.contains('$') || tok.contains('/'))
}

fn is_frame_source(loc: &str) -> bool {
    let loc = loc.trim();
    if matches!(
        loc,
        "Native Method" | "Unknown Source" | "NO_SOURCE_FILE" | "REPL Input"
    ) {
        return true;
    }
    if let Some((file, line)) = loc.rsplit_once(':') {
        let line = line.trim();
        let digits = line.strip_prefix('-').unwrap_or(line);
        if !file.is_empty() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    [".java", ".clj", ".cljc", ".cljs", ".kt", ".scala"]
        .iter()
        .any(|ext| loc.ends_with(ext))
}

fn is_pretty_frame_source(right: &str) -> bool {
    let mut s = right.trim();
    // Strip optional trailing repetition notes such as `(repeats 2 times)` or `[repeated 2 times]`
    if let Some((head, tail)) = s.rsplit_once(" (repeat")
        && tail.ends_with(')')
    {
        s = head.trim_end();
    } else if let Some((head, tail)) = s.rsplit_once(" [repeat")
        && tail.ends_with(']')
    {
        s = head.trim_end();
    }
    if matches!(
        s,
        "REPL Input"
            | "NO_SOURCE_FILE"
            | "(Unknown Source)"
            | "Unknown Source"
            | "Native Method"
            | "(Native Method)"
    ) {
        return true;
    }
    if let Some((file, line)) = s.rsplit_once(':') {
        let file = file.trim();
        let line = line.trim();
        let has_ext = [
            ".clj", ".cljc", ".cljs", ".java", ".kt", ".scala", ".groovy",
        ]
        .iter()
        .any(|ext| file.ends_with(ext));
        if has_ext
            && !file.bytes().any(|b| b.is_ascii_whitespace())
            && !line.is_empty()
            && line.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
    }
    !s.bytes().any(|b| b.is_ascii_whitespace())
        && [
            ".clj", ".cljc", ".cljs", ".java", ".kt", ".scala", ".groovy",
        ]
        .iter()
        .any(|ext| s.ends_with(ext))
}

fn classify_frame_line(line: &str) -> FrameLine {
    let plain = strip_ansi(line);
    let trimmed = plain.trim_start();
    let indent = plain.len() - trimmed.len();
    if trimmed.is_empty() {
        return FrameLine::NotFrame;
    }
    if indent > 0 {
        // Java `... 42 more`
        if let Some(rest) = trimmed.strip_prefix("... ")
            && let Some(num) = rest.strip_suffix(" more")
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
        {
            return FrameLine::MoreOmitted;
        }
        // Java (`\tat pkg.Cls.m(File.java:1)`) and clojure.stacktrace (` at pkg.Cls.m (File.java:1)`)
        if let Some(rest) = trimmed.strip_prefix("at ") {
            let rest = rest.trim_start();
            if let Some((target_part, loc_part)) = rest.split_once('(') {
                let target = target_part.trim_end();
                if is_frame_target_token(target) && loc_part.contains(')') {
                    return FrameLine::Frame(target.to_string());
                }
            }
        }
        // clojure.stacktrace continuation (`    pkg.Cls$fn.invoke (file.clj:12)`)
        if indent >= 2
            && let Some((target_part, loc_rest)) = trimmed.split_once(" (")
            && let Some(loc) = loc_rest.trim_end().strip_suffix(')')
            && is_frame_target_token(target_part)
            && is_frame_source(loc)
        {
            return FrameLine::Frame(target_part.to_string());
        }
    }
    // io.aviso/pretty & clj-commons/pretty column-aligned frames (`  ns/fn   file.clj:  12`).
    // The widest frame in a right-aligned pretty trace can have 0 leading spaces (with >=2 spaces
    // separating the symbol column from the file:line column).
    if let Some(ws_idx) = trimmed.find(|c: char| c.is_ascii_whitespace()) {
        let target = &trimmed[..ws_idx];
        let after_target = &trimmed[ws_idx..];
        let right = after_target.trim_start();
        let gap = after_target.len() - right.len();
        let right = right.trim_end();
        let is_eval_target = target
            .strip_prefix("eval")
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
        if (indent > 0 || gap >= 2)
            && (is_frame_target_token(target) || (is_eval_target && right == "REPL Input"))
            && is_pretty_frame_source(right)
        {
            return FrameLine::Frame(target.to_string());
        }
    }
    FrameLine::NotFrame
}

fn is_project_frame(target: &str, project_ns_lookup: &BTreeSet<String>) -> bool {
    if project_ns_lookup.is_empty() {
        return false;
    }
    // Exclude nREPL eval wrapper classes (`user$eval1234...`) even when the repo defines `user`.
    if let Some(rest) = target.strip_prefix("user$eval")
        && rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
    {
        return false;
    }
    if let Some((ns_part, _)) = target.split_once('/')
        && project_ns_lookup.contains(ns_part)
    {
        return true;
    }
    if let Some((ns_part, _)) = target.split_once('$')
        && project_ns_lookup.contains(ns_part)
    {
        return true;
    }
    if let Some((class_name, _method)) = target.rsplit_once('.') {
        if project_ns_lookup.contains(class_name) {
            return true;
        }
        if let Some((pkg, _simple)) = class_name.rsplit_once('.')
            && project_ns_lookup.contains(pkg)
        {
            return true;
        }
    }
    false
}

/// Trim JVM/Clojure stack traces to frames belonging to `project_namespaces` while preserving
/// every exception header, `Caused by:` chain, assertion diff, and non-trace output.
/// When a stack-frame block has no project frames, keep up to the top 3 frames.
pub fn trim_stack_traces(text: &str, project_namespaces: &BTreeSet<String>) -> String {
    let mut lookup = BTreeSet::new();
    for ns in project_namespaces {
        lookup.insert(ns.clone());
        lookup.insert(ns.replace('-', "_"));
    }

    let mut out: Vec<String> = Vec::new();
    let mut block: Vec<(&str, Option<String>)> = Vec::new();

    let flush_block = |block: &mut Vec<(&str, Option<String>)>, out: &mut Vec<String>| {
        if block.is_empty() {
            return;
        }
        let mut project_lines: Vec<&str> = Vec::new();
        let mut non_project_count = 0usize;
        let mut real_frames: Vec<&str> = Vec::new();
        let mut more_count = 0usize;

        for (line, target_opt) in block.drain(..) {
            match target_opt {
                Some(ref target) => {
                    real_frames.push(line);
                    if is_project_frame(target, &lookup) {
                        project_lines.push(line);
                    } else {
                        non_project_count += 1;
                    }
                }
                None => {
                    more_count += 1;
                }
            }
        }

        if !project_lines.is_empty() {
            for line in project_lines {
                out.push(line.to_string());
            }
            let omitted = non_project_count + more_count;
            if omitted > 0 {
                let noun = if omitted == 1 { "frame" } else { "frames" };
                out.push(format!(
                    "    ... ({omitted} non-project {noun} omitted; pass --full-trace to show all)"
                ));
            }
        } else {
            const FALLBACK_KEEP: usize = 3;
            let keep = real_frames.len().min(FALLBACK_KEEP);
            for line in &real_frames[..keep] {
                out.push((*line).to_string());
            }
            let omitted = real_frames.len().saturating_sub(keep) + more_count;
            if omitted > 0 {
                let noun = if omitted == 1 { "frame" } else { "frames" };
                out.push(format!(
                    "    ... ({omitted} {noun} omitted; pass --full-trace to show all)"
                ));
            }
        }
    };

    for line in text.lines() {
        match classify_frame_line(line) {
            FrameLine::NotFrame => {
                flush_block(&mut block, &mut out);
                out.push(line.to_string());
            }
            FrameLine::MoreOmitted => block.push((line, None)),
            FrameLine::Frame(target) => block.push((line, Some(target))),
        }
    }
    flush_block(&mut block, &mut out);

    let mut joined = out.join("\n");
    if text.ends_with('\n') && !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

fn truncate_output(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... [truncated]", &s[..end])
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
