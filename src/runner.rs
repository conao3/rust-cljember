use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::bencode::NreplClient;
use crate::code_intel::{FailingTestSnippet, failing_test_snippets, scan_project};
use crate::daemon::{
    ManagedSessionState, SessionSummary, StoredDef, TreeSyncDiff, compute_workspace_file_hashes,
    current_git_head, diff_workspace_hashes, ensure_session, save_state,
    should_recycle_on_tree_change, touch_activity,
};
use crate::deps_edn::{ProjectConfig, resolve_project_config};
use crate::ns_graph::{AstDiff, DefInfo, ProjectNsGraph, diff_defs, scan_project_graph};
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
}

#[derive(Debug, Clone)]
pub struct RunNamespacesOptions {
    pub project_dir: std::path::PathBuf,
    pub namespaces: Vec<String>,
    /// Specific `deftest` vars (`ns/name`) to run instead of whole namespaces.
    pub vars: Vec<String>,
    pub explicit_aliases: Vec<String>,
    pub reload: bool,
    pub fresh_session: bool,
    pub port_override: Option<u16>,
    pub idle_ttl_sec: u64,
    pub timeout_ms: u64,
    pub max_length: u64,
    pub max_depth: u64,
    pub max_bytes: usize,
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
        p.to_string_lossy()
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string()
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
            raw.trim_start_matches("./").replace('\\', "/")
        })
        .collect()
}

pub fn detect_git_changed_files(project_dir: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let prefix_out = Command::new("git")
        .current_dir(project_dir)
        .args(["rev-parse", "--show-prefix"])
        .output()
        .map_err(|e| format!("failed to run git rev-parse --show-prefix: {e}"))?;
    if !prefix_out.status.success() {
        return Err(format!(
            "git rev-parse --show-prefix failed: {}",
            String::from_utf8_lossy(&prefix_out.stderr)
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
        .arg("--lint");
    for f in files {
        cmd.arg(f);
    }
    let Ok(out) = cmd.output() else {
        return Some(LintResult {
            status: "skip".to_string(),
            duration_ms: t0.elapsed().as_millis() as u64,
            errors: 0,
            warnings: 0,
            findings: Vec::new(),
        });
    };
    let duration_ms = t0.elapsed().as_millis() as u64;
    let parsed: KondoJson = match serde_json::from_slice(&out.stdout) {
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
                    message: String::from_utf8_lossy(&out.stderr).trim().to_string(),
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

/// A connected warm nREPL client whose JVM has been brought in line with the source tree
/// (same workspace sync safety for `repl eval-code` and `repl trace`).
struct EvalSession {
    session: SessionSummary,
    state: Option<ManagedSessionState>,
    client: NreplClient,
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
    let graph = scan_project_graph(project_dir, &cfg.active_paths, &cfg.exclude_test_ns).ok();
    let mut warnings = Vec::new();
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
    let (reloaded, sync_error) = match (&sync, &graph) {
        (Some(sync), Some(graph)) => reload_stale_tree(
            &mut client,
            state.as_ref(),
            graph,
            &sync.diff,
            &cfg.active_paths,
            max_bytes,
        )?,
        _ => (Vec::new(), None),
    };
    if sync_error.is_none()
        && let (Some(sync), Some(graph), Some(st)) = (sync, &graph, state.as_mut())
    {
        record_sync(st, graph, sync.curr_hashes, sync.curr_head);
        let _ = save_state(&state_path, st);
    }
    Ok(EvalSession {
        session,
        state,
        client,
        reloaded,
        sync_error,
        warnings,
    })
}

pub fn execute_eval(opts: &EvalOptions) -> Result<EvalReport, String> {
    let t0 = Instant::now();
    let EvalSession {
        session,
        state: state_opt,
        mut client,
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
    if let Some(err) = sync_error {
        if let Some(st) = &state_opt {
            touch_activity(&st.touch_path);
        }
        return Ok(EvalReport {
            status: "COMPILE_ERROR".to_string(),
            session,
            ns: opts.ns.clone(),
            values: Vec::new(),
            stdout: String::new(),
            stderr: String::new(),
            exception: Some(err),
            truncated: false,
            reloaded_namespaces: reloaded,
            warnings,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        });
    }
    let code_lit = serde_json::to_string(&opts.code)
        .map_err(|e| format!("failed to encode Clojure code string: {e}"))?;
    let wrapped = format!(
        "(let [rdr (clojure.lang.LineNumberingPushbackReader. (java.io.StringReader. {code_lit})) \
               eof (Object.)] \
           (loop [last-v nil] \
             (let [form (clojure.core/read {{:eof eof}} rdr)] \
               (if (identical? form eof) \
                 (binding [*print-length* {} *print-level* {}] (pr-str last-v)) \
                 (recur (clojure.core/eval form))))))",
        opts.max_length, opts.max_depth
    );
    let mut resp = client.eval(&wrapped, opts.ns.as_deref(), opts.max_bytes)?;
    resp.values = resp
        .values
        .into_iter()
        .map(|v| unquote_clojure_string(&v))
        .collect();
    if let Some(st) = &state_opt {
        touch_activity(&st.touch_path);
    }
    let status = if resp.ex.is_some() {
        "EVAL_ERROR"
    } else {
        "OK"
    };
    Ok(EvalReport {
        status: status.to_string(),
        session,
        ns: resp.ns,
        values: resp.values,
        stdout: resp.stdout,
        stderr: resp.stderr,
        exception: resp.ex.or(resp.root_ex),
        truncated: resp.truncated,
        reloaded_namespaces: reloaded,
        warnings,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

#[derive(Debug, Clone)]
pub struct TraceOptions {
    pub project_dir: std::path::PathBuf,
    /// Fully qualified `ns/fn` vars to trace.
    pub vars: Vec<String>,
    pub code: String,
    pub ns: Option<String>,
    pub explicit_aliases: Vec<String>,
    pub fresh_session: bool,
    pub port_override: Option<u16>,
    pub idle_ttl_sec: u64,
    pub timeout_ms: u64,
    pub max_calls: usize,
    pub max_length: u64,
    pub max_depth: u64,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct TraceCall {
    pub seq: u64,
    pub depth: u64,
    pub var: String,
    pub args: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exception: Option<String>,
    pub duration_us: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct TraceReport {
    pub status: String,
    pub session: SessionSummary,
    pub result: Option<String>,
    pub total_calls: u64,
    pub recorded_calls: usize,
    pub truncated: bool,
    pub calls: Vec<TraceCall>,
    pub stdout: String,
    pub stderr: String,
    pub exception: Option<String>,
    pub reloaded_namespaces: Vec<String>,
    pub warnings: Vec<String>,
    pub elapsed_ms: u64,
}

/// Validate a `--ns` value for splicing into Clojure code.
pub fn validate_trace_ns(ns: &str) -> Result<(), String> {
    if is_symbol_like(ns) && !ns.contains('/') {
        Ok(())
    } else {
        Err(format!("invalid --ns: {ns:?}"))
    }
}

/// Validate `--vars` entries (`ns/name`, symbol-like) for splicing into Clojure code.
pub fn validate_trace_vars(vars: &[String]) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for v in vars.iter().map(|v| v.trim()).filter(|v| !v.is_empty()) {
        let ok = v
            .rsplit_once('/')
            .is_some_and(|(ns, name)| is_symbol_like(ns) && is_symbol_like(name));
        if !ok {
            return Err(format!(
                "--vars entry must be a qualified ns/fn symbol: {v}"
            ));
        }
        if !out.iter().any(|x| x == v) {
            out.push(v.to_string());
        }
    }
    if out.is_empty() {
        return Err("--vars must name at least one ns/fn var".to_string());
    }
    Ok(out)
}

const TRACE_FS: char = '\u{1f}';
const TRACE_RS: char = '\u{1e}';

/// Clojure program wrapping the target vars with `with-redefs-fn` while evaluating `code`.
/// Print bindings are established only around trace serialization, never around user code.
fn trace_expr(opts: &TraceOptions, vars: &[String]) -> Result<String, String> {
    let code_lit = serde_json::to_string(&opts.code)
        .map_err(|e| format!("failed to encode Clojure code string: {e}"))?;
    let val_cap = (opts.max_bytes / 8).max(256);
    let target_ns = match &opts.ns {
        Some(n) => format!("'{n}"),
        None => "nil".to_string(),
    };
    let template = r##"(let [fs (str (char 31))
      rs (str (char 30))
      clean (fn [s] (-> (str s) (.replace fs "?") (.replace rs "?")))
      cap (fn [s] (let [s (str s)] (if (> (count s) __VAL_CAP__) (str (subs s 0 __VAL_CAP__) "...") s)))
      ;; Realize the printed prefix of lazy values first, outside the print bindings, so user
      ;; code inside lazy seqs never runs under `*print-length*` / `*print-level*`.
      force-prefix (fn force-prefix [x lvl]
                     (when (and (coll? x) (<= lvl __PLEVEL__))
                       (doseq [e (take (inc __PLEN__) x)] (force-prefix e (inc lvl)))))
      show (fn [x] (try (force-prefix x 0)
                        (binding [*print-length* __PLEN__ *print-level* __PLEVEL__] (cap (pr-str x)))
                        (catch Throwable t (str "#<print-error " (.getName (class t)) ">"))))
      ex-str (fn [t] (cap (str (.getName (class t)) ": " (.getMessage ^Throwable t))))
      targets '[__VARS__]
      target-ns __NS__
      calls (atom [])
      total (atom 0)
      depth (java.lang.ThreadLocal.)
      result (atom nil)
      err (atom nil)]
  (try
    (when target-ns (require target-ns))
    (doseq [s targets] (require (symbol (namespace s))))
    (let [missing (vec (remove resolve targets))]
      (when (seq missing)
        (throw (ex-info (str "No such var(s): " (apply str (interpose ", " missing))) {})))
      (let [vars (mapv resolve targets)
            wrap (fn [v orig]
                   (let [vname (subs (str v) 2)]
                     (fn [& args]
                       (let [n (swap! total inc)
                             d (or (.get depth) 0)
                             rec? (<= n __MAX_CALLS__)
                             a (when rec? (show (or args ())))
                             t0 (System/nanoTime)]
                         (.set depth (inc d))
                         (try
                           (let [r (apply orig args)]
                             (when rec?
                               (swap! calls conj [n d vname a true (show r) nil (quot (- (System/nanoTime) t0) 1000)]))
                             r)
                           (catch Throwable t
                             (when rec?
                               (swap! calls conj [n d vname a false nil (ex-str t) (quot (- (System/nanoTime) t0) 1000)]))
                             (throw t))
                           (finally (.set depth d)))))))]
        (with-redefs-fn (zipmap vars (map (fn [v] (wrap v @v)) vars))
          (fn []
            (binding [*ns* (if target-ns (the-ns target-ns) *ns*)]
              (let [rdr (clojure.lang.LineNumberingPushbackReader. (java.io.StringReader. __CODE__))
                    eof (Object.)]
                (loop [last-v nil]
                  (let [form (read {:eof eof} rdr)]
                    (if (identical? form eof)
                      (reset! result (show last-v))
                      (recur (eval form)))))))))))
    (catch Throwable t (reset! err (ex-str t))))
  (let [sb (StringBuilder. (str "CLJEMBER-TRACE" fs (if @err "error" "ok") fs @total fs
                                (clean (or @result "")) fs (clean (or @err ""))))
        trunc (atom (> @total __MAX_CALLS__))]
    (doseq [[n d v a ok? r e us] (sort-by first @calls)]
      (let [line (str rs n fs d fs v fs (clean a) fs (if ok? "1" "0") fs (clean (or r "")) fs (clean (or e "")) fs us)]
        (if (<= (+ (.length sb) (count line)) __MAX_BYTES__)
          (.append sb line)
          (reset! trunc true))))
    (str sb rs "END" fs (if @trunc "1" "0"))))"##;
    Ok(template
        .replace("__VAL_CAP__", &val_cap.to_string())
        .replace("__PLEN__", &opts.max_length.to_string())
        .replace("__PLEVEL__", &opts.max_depth.to_string())
        .replace("__VARS__", &vars.join(" "))
        .replace("__NS__", &target_ns)
        .replace("__MAX_CALLS__", &opts.max_calls.to_string())
        .replace("__MAX_BYTES__", &opts.max_bytes.to_string())
        .replace("__CODE__", &code_lit))
}

/// Parsed `repl trace` envelope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceEnvelope {
    pub error: Option<String>,
    pub total: u64,
    pub result: Option<String>,
    pub calls: Vec<TraceCall>,
    pub truncated: bool,
}

pub fn parse_trace_envelope(raw: &str) -> Option<TraceEnvelope> {
    let mut records = raw.split(TRACE_RS);
    let head: Vec<&str> = records.next()?.split(TRACE_FS).collect();
    if head.len() != 5 || head[0] != "CLJEMBER-TRACE" {
        return None;
    }
    let failed = head[1] == "error";
    let mut env = TraceEnvelope {
        error: failed.then(|| head[4].to_string()),
        total: head[2].parse().ok()?,
        result: (!failed).then(|| head[3].to_string()),
        ..Default::default()
    };
    let mut ended = false;
    for rec in records {
        let f: Vec<&str> = rec.split(TRACE_FS).collect();
        if f.first() == Some(&"END") {
            env.truncated = f.get(1) == Some(&"1");
            ended = true;
            continue;
        }
        if f.len() != 8 {
            return None;
        }
        let ok = f[4] == "1";
        env.calls.push(TraceCall {
            seq: f[0].parse().ok()?,
            depth: f[1].parse().ok()?,
            var: f[2].to_string(),
            args: f[3].to_string(),
            ret: ok.then(|| f[5].to_string()),
            exception: (!ok).then(|| f[6].to_string()),
            duration_us: f[7].parse().ok()?,
        });
    }
    ended.then_some(env)
}

/// Clip `s` to at most `max` bytes at a char boundary.
fn clip_utf8(mut s: String, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s.push_str("\n... [truncated]");
    (s, true)
}

/// Run `code` in the warm nREPL with `vars` wrapped by a call recorder (args, return values,
/// exceptions, durations); the original var roots are restored even when `code` throws.
pub fn execute_trace(opts: &TraceOptions) -> Result<TraceReport, String> {
    let t0 = Instant::now();
    let vars = validate_trace_vars(&opts.vars)?;
    if let Some(n) = &opts.ns {
        validate_trace_ns(n)?;
    }
    let expr = trace_expr(opts, &vars)?;
    let EvalSession {
        session,
        state,
        mut client,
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
    let mut report = TraceReport {
        status: "OK".to_string(),
        session,
        result: None,
        total_calls: 0,
        recorded_calls: 0,
        truncated: false,
        calls: Vec::new(),
        stdout: String::new(),
        stderr: String::new(),
        exception: None,
        reloaded_namespaces: reloaded,
        warnings,
        elapsed_ms: 0,
    };
    if let Some(err) = sync_error {
        report.status = "COMPILE_ERROR".to_string();
        report.exception = Some(err);
    } else {
        let resp = client.eval(&expr, None, test_wire_budget(opts.max_bytes, 1))?;
        match resp
            .values
            .last()
            .and_then(|v| parse_trace_envelope(&unquote_clojure_string(v)))
        {
            Some(env) => {
                if env.error.is_some() {
                    report.status = "EVAL_ERROR".to_string();
                }
                report.exception = env.error;
                report.result = env.result;
                report.total_calls = env.total;
                report.recorded_calls = env.calls.len();
                report.truncated = env.truncated;
                report.calls = env.calls;
            }
            None => {
                report.status = "EVAL_ERROR".to_string();
                report.exception = Some(fallback_error_output(&resp));
            }
        }
        let (stdout, out_cut) = clip_utf8(resp.stdout, opts.max_bytes);
        let (stderr, err_cut) = clip_utf8(resp.stderr, opts.max_bytes);
        report.truncated |= resp.truncated || out_cut || err_cut;
        report.stdout = stdout;
        report.stderr = stderr;
    }
    if let Some(st) = &state {
        touch_activity(&st.touch_path);
    }
    report.elapsed_ms = t0.elapsed().as_millis() as u64;
    Ok(report)
}

pub fn execute_run_changed(opts: &RunChangedOptions) -> Result<RunChangedReport, String> {
    let t0 = Instant::now();
    let cfg = resolve_project_config(
        &opts.project_dir,
        &opts.explicit_aliases,
        &opts.exclude_namespaces,
    )?;
    let graph = scan_project_graph(&opts.project_dir, &cfg.active_paths, &cfg.exclude_test_ns)?;

    let (mut changed_files, mut deleted_files) = if !opts.explicit_paths.is_empty() {
        (
            normalize_explicit_paths(&opts.project_dir, &opts.explicit_paths),
            Vec::new(),
        )
    } else {
        detect_git_changed_files(&opts.project_dir)?
    };

    let mut warnings = Vec::new();
    let (session, mut state_opt, state_path, sync) = ensure_synced_session(
        &opts.project_dir,
        &cfg,
        Some(&graph),
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        &mut warnings,
    )?;

    // Files whose bytes differ from what the warm JVM last loaded (e.g. `git restore`) are
    // stale even when `git status` reports a clean tree.
    if let Some(sync) = &sync {
        if opts.explicit_paths.is_empty() {
            changed_files.extend(sync.diff.changed_files.iter().cloned());
            changed_files.sort();
            changed_files.dedup();
        }
        deleted_files.extend(sync.diff.deleted_files.iter().cloned());
        deleted_files.sort();
        deleted_files.dedup();
    }

    let mut changed_ns = namespaces_for_files(&graph, &changed_files);
    for rel in &changed_files {
        let norm = rel.trim_start_matches("./").replace('\\', "/");
        if is_clojure_source(&norm) && !graph.ns_by_rel_path.contains_key(&norm) {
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
        run_clj_kondo(&opts.project_dir, &changed_files)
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

    let mut client = NreplClient::connect(session.port, Duration::from_millis(opts.timeout_ms))?;
    await_preload(&mut client, opts.timeout_ms, &mut warnings)?;
    let (reload_ms, reload_err) = reload_via_nrepl(
        &mut client,
        &removed_ns,
        &unmap_pairs,
        &remove_methods,
        &changed_ns,
        &plan.reload_order,
        &runnable,
        opts.max_bytes,
    )?;
    let mut test_results = Vec::new();
    let t_test = Instant::now();
    if reload_err.is_none() {
        test_results = run_tests_serial(&mut client, &run_direct, opts.max_bytes)?;
        let direct_failed = test_results.iter().any(|r| r.status != "ok");
        if indirect_tests.is_empty() {
            // Nothing else to run.
        } else if opts.fail_fast && direct_failed {
            if !indirect_tests.is_empty() {
                warnings.push(format!(
                    "Fail-fast: skipped {} indirect test namespace(s) after a direct test failure; pass --no-fail-fast to run them.",
                    indirect_tests.len()
                ));
            }
            skipped_tests.extend(indirect_tests);
        } else if indirect_tests.len() > 1 {
            let mut parallel = run_tests_parallel(
                &mut client,
                &indirect_tests,
                opts.max_bytes,
                opts.timeout_ms,
            )?;
            // Tests sharing global JVM state (with-redefs, registries, instrumentation) can fail
            // spuriously when interleaved; re-run parallel failures serially for the verdict.
            let failed: Vec<String> = parallel
                .iter()
                .filter(|r| r.status != "ok")
                .map(|r| r.namespace.clone())
                .collect();
            if !failed.is_empty() {
                for rerun in run_tests_serial(&mut client, &failed, opts.max_bytes)? {
                    if rerun.status == "ok" {
                        warnings.push(format!(
                            "Namespace `{}` failed under parallel execution but passed when re-run serially (shared global state between test namespaces).",
                            rerun.namespace
                        ));
                    }
                    if let Some(slot) = parallel.iter_mut().find(|r| r.namespace == rerun.namespace)
                    {
                        *slot = rerun;
                    }
                }
            }
            test_results.extend(parallel);
        } else {
            test_results.extend(run_tests_serial(
                &mut client,
                &indirect_tests,
                opts.max_bytes,
            )?);
        }
    }
    let test_ms = t_test.elapsed().as_millis() as u64;
    attach_failing_test_sources(&opts.project_dir, &cfg, &mut test_results);

    // Update AST snapshots (and, for managed sessions, the synced file hashes) only when the
    // reload succeeded.
    if let Some(st) = state_opt.as_mut() {
        if reload_err.is_none() {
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
                    record_sync(st, &graph, hashes, sync.curr_head);
                }
                None => update_snapshots(st, &graph),
            }
        }
        touch_activity(&st.touch_path);
        let _ = save_state(&state_path, st);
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
        reloaded_namespaces: plan.reload_order,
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
    let t0 = Instant::now();
    let cfg = resolve_project_config(&opts.project_dir, &opts.explicit_aliases, &[])?;
    let graph = scan_project_graph(&opts.project_dir, &cfg.active_paths, &cfg.exclude_test_ns).ok();
    let mut warnings = Vec::new();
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
    let vars_by_ns = group_vars_by_ns(&opts.vars)?;
    let mut namespaces = opts.namespaces.clone();
    for ns in vars_by_ns.keys() {
        if !namespaces.contains(ns) {
            namespaces.push(ns.clone());
        }
    }
    let explicit_set: BTreeSet<String> = namespaces.iter().cloned().collect();
    let mut client = NreplClient::connect(session.port, Duration::from_millis(opts.timeout_ms))?;
    await_preload(&mut client, opts.timeout_ms, &mut warnings)?;
    let t_sync = Instant::now();
    let (mut reload_list, sync_err) = match (&sync, &graph) {
        (Some(sync), Some(graph)) => reload_stale_tree(
            &mut client,
            state_opt.as_ref(),
            graph,
            &sync.diff,
            &cfg.active_paths,
            opts.max_bytes,
        )?,
        _ => (Vec::new(), None),
    };
    let sync_ms = t_sync.elapsed().as_millis() as u64;
    let (reload_ms, reload_err) = if sync_err.is_some() {
        (0, sync_err)
    } else {
        let explicit_reload = if opts.reload {
            namespaces.clone()
        } else {
            Vec::new()
        };
        let res = reload_via_nrepl(
            &mut client,
            &[],
            &[],
            &[],
            &explicit_set,
            &explicit_reload,
            &namespaces,
            opts.max_bytes,
        )?;
        for ns in explicit_reload {
            if !reload_list.contains(&ns) {
                reload_list.push(ns);
            }
        }
        res
    };
    let reload_ms = reload_ms + sync_ms;
    if reload_err.is_none()
        && let (Some(sync), Some(graph), Some(st)) = (sync, &graph, state_opt.as_mut())
    {
        record_sync(st, graph, sync.curr_hashes, sync.curr_head);
        let _ = save_state(&state_path, st);
    }
    let t_test = Instant::now();
    let mut test_results = if reload_err.is_some() {
        Vec::new()
    } else if vars_by_ns.is_empty() {
        run_tests_serial(&mut client, &namespaces, opts.max_bytes)?
    } else {
        let mut out = Vec::new();
        for ns in &namespaces {
            out.extend(match vars_by_ns.get(ns) {
                Some(vars) => run_test_vars(&mut client, ns, vars, opts.max_bytes)?,
                None => run_tests_serial(&mut client, std::slice::from_ref(ns), opts.max_bytes)?,
            });
        }
        out
    };
    let test_ms = t_test.elapsed().as_millis() as u64;
    attach_failing_test_sources(&opts.project_dir, &cfg, &mut test_results);
    if let Some(st) = &state_opt {
        touch_activity(&st.touch_path);
    }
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
        changed_files: Vec::new(),
        changed_namespaces: Vec::new(),
        reloaded_namespaces: reload_list,
        unmapped_symbols: Vec::new(),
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
    let (session, state_opt, state_path) = ensure_session(
        project_dir,
        cfg,
        port_override,
        fresh_session,
        idle_ttl_sec,
        Duration::from_secs(90),
    )?;
    let Some(graph) = graph else {
        return Ok((session, state_opt, state_path, None));
    };
    if session.kind != "managed" || state_opt.is_none() {
        return Ok((session, state_opt, state_path, None));
    }
    let curr_hashes = compute_workspace_file_hashes(project_dir, graph);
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
        diff = diff_workspace_hashes(
            &st.file_hashes,
            &curr_hashes,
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
        let (session, state_opt, state_path) = ensure_session(
            project_dir,
            cfg,
            None,
            true,
            idle_ttl_sec,
            Duration::from_secs(90),
        )?;
        return Ok((
            session,
            state_opt,
            state_path,
            Some(WorkspaceSync {
                curr_hashes,
                curr_head,
                diff: TreeSyncDiff::default(),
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
    graph
        .ns_by_rel_path
        .keys()
        .filter(|rel| {
            std::fs::metadata(project_dir.join(rel))
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .is_some_and(|d| d.as_millis() as u64 >= since_ms)
        })
        .cloned()
        .collect()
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

/// Namespaces recorded in the last snapshot that no longer exist in the project.
fn removed_namespaces(st: &ManagedSessionState, graph: &ProjectNsGraph) -> Vec<String> {
    st.ast_snapshots
        .keys()
        .filter(|ns| !graph.all_namespaces.contains(*ns))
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
        .map(|s| removed_namespaces(s, graph).into_iter().collect())
        .unwrap_or_default();

    let stems = deleted_file_stems(deleted_files, active_paths);
    for stem in &stems {
        let inferred = stem.replace('/', ".").replace('_', "-");
        if !graph.all_namespaces.contains(&inferred) {
            removed.insert(inferred);
        }
    }

    let mut dependents = BTreeSet::new();
    if !removed.is_empty() || !stems.is_empty() {
        for (ns, info) in &graph.files_by_ns {
            for req in &info.requires {
                if removed.contains(req) {
                    dependents.insert(ns.clone());
                } else if !graph.all_namespaces.contains(req) && !stems.is_empty() {
                    let req_stem = req.replace('.', "/").replace('-', "_");
                    if stems.contains(&req_stem) {
                        removed.insert(req.clone());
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

/// Bring the warm JVM in line with files changed since the last sync: drop deleted namespaces
/// and vars, then reload the reverse closure of the stale namespaces that are already loaded.
/// Returns the reload order and `Some(error)` on a compile/load error or dependency cycle.
fn reload_stale_tree(
    client: &mut NreplClient,
    st: Option<&ManagedSessionState>,
    graph: &ProjectNsGraph,
    diff: &TreeSyncDiff,
    active_paths: &[String],
    max_bytes: usize,
) -> Result<(Vec<String>, Option<String>), String> {
    if diff.changed_files.is_empty() && diff.deleted_files.is_empty() {
        return Ok((Vec::new(), None));
    }
    let mut stale_ns = namespaces_for_files(graph, &diff.changed_files);
    let (removed_ns, deleted_dependents) =
        collect_removed_and_dependents(st, graph, &diff.deleted_files, active_paths);
    stale_ns.extend(deleted_dependents);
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
            return Ok((
                Vec::new(),
                Some(format!(
                    "Namespace dependency cycle detected among: {}",
                    namespaces.join(", ")
                )),
            ));
        }
    };
    // Empty `changed_ns` / test sets: every reload is guarded by `find-ns`, so namespaces the
    // JVM never loaded stay unloaded.
    let (_, err) = reload_via_nrepl(
        client,
        &removed_ns,
        &unmap_pairs,
        &remove_methods,
        &BTreeSet::new(),
        &plan.reload_order,
        &[],
        max_bytes,
    )?;
    Ok((plan.reload_order, err))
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

/// Record that the warm JVM now matches the given source tree.
fn record_sync(
    st: &mut ManagedSessionState,
    graph: &ProjectNsGraph,
    hashes: BTreeMap<String, String>,
    head: Option<String>,
) {
    st.file_hashes = hashes;
    st.git_head = head;
    update_snapshots(st, graph);
}

fn update_snapshots(state: &mut ManagedSessionState, graph: &ProjectNsGraph) {
    let mut snaps = BTreeMap::new();
    for (ns, info) in &graph.files_by_ns {
        let map: BTreeMap<String, StoredDef> = info
            .defs
            .iter()
            .map(|(k, v)| (k.clone(), StoredDef::from(v)))
            .collect();
        snaps.insert(ns.clone(), map);
    }
    state.ast_snapshots = snaps;
}

/// Reload phase: remove deleted namespaces, unmap deleted vars, and reload in topological order.
/// Returns `(duration_ms, Some(error))` on a compile/load error.
#[allow(clippy::too_many_arguments)]
fn reload_via_nrepl(
    client: &mut NreplClient,
    removed_ns: &[String],
    unmap_pairs: &[(String, String)],
    remove_methods: &[(String, String, String)],
    changed_ns: &BTreeSet<String>,
    reload_order: &[String],
    test_namespaces: &[String],
    max_bytes: usize,
) -> Result<(u64, Option<String>), String> {
    let test_ns_set: BTreeSet<&str> = test_namespaces.iter().map(String::as_str).collect();
    let t_reload = Instant::now();
    if !removed_ns.is_empty()
        || !unmap_pairs.is_empty()
        || !remove_methods.is_empty()
        || !reload_order.is_empty()
    {
        let mut expr = String::from("(do\n");
        for ns in removed_ns {
            expr.push_str(&format!("  (when (find-ns '{ns}) (remove-ns '{ns}))\n"));
        }
        for (ns, sym) in unmap_pairs {
            expr.push_str(&format!(
                "  (when-let [n (find-ns '{ns})] (ns-unmap n '{sym}))\n"
            ));
        }
        for (ns, sym, dispatch) in remove_methods {
            let escaped = dispatch.replace('\\', "\\\\").replace('"', "\\\"");
            expr.push_str(&format!(
                "  (when-let [n (find-ns '{ns})] (binding [*ns* n] (when-let [m (resolve '{sym})] (when (and (var? m) (instance? clojure.lang.MultiFn @m)) (remove-method @m (eval (read-string \"{escaped}\")))))))\n"
            ));
        }
        for ns in reload_order {
            if changed_ns.contains(ns) || test_ns_set.contains(ns.as_str()) {
                expr.push_str(&format!("  (require '{ns} :reload)\n"));
            } else {
                // Reload intermediate/optional reverse dependents only if already loaded in the JVM;
                // unloaded optional namespaces (e.g. CLJS-only helpers or Babashka scripts under src/test)
                // hold no stale vars and may reference libraries absent from the JVM test classpath.
                expr.push_str(&format!(
                    "  (when (find-ns '{ns}) (require '{ns} :reload))\n"
                ));
            }
        }
        expr.push_str("  :ok)");
        let resp = client.eval(&expr, None, max_bytes)?;
        if resp.ex.is_some() || resp.root_ex.is_some() {
            let msg = format!(
                "{}\n{}",
                resp.ex.unwrap_or_default(),
                if resp.stderr.is_empty() {
                    resp.stdout
                } else {
                    resp.stderr
                }
            )
            .trim()
            .to_string();
            return Ok((t_reload.elapsed().as_millis() as u64, Some(msg)));
        }
    }
    Ok((t_reload.elapsed().as_millis() as u64, None))
}

/// Clojure `(fn [tns-symbol] ...)` running one test namespace with an isolated
/// `clojure.test/*test-out*` StringWriter and returning `"status\ttest\tpass\tfail\terror\n<output>"`.
///
/// Never binds `*print-length*`/`*print-level*` around user code or `clojure.test/run-tests`
/// (tests calling `pr-str` would otherwise be corrupted); captured report output is bounded to
/// `max_bytes` instead.
fn run_one_test_fn_expr(max_bytes: usize) -> String {
    format!(
        "(fn [tns] \
           (let [sw (java.io.StringWriter.) \
                 res (try \
                       (when-not (find-ns tns) (require tns)) \
                       (binding [clojure.test/*test-out* sw] \
                         (let [r (clojure.test/run-tests tns)] \
                           (assoc r :status (if (and (zero? (:fail r 0)) (zero? (:error r 0))) \"ok\" \"failed\")))) \
                       (catch Throwable t \
                         {{:test 0 :pass 0 :fail 0 :error 1 :status \"exception\" \
                           :exception (str (.getName (class t)) \": \" (.getMessage t))}})) \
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

/// Run test namespaces concurrently in the warm JVM on a bounded fixed thread pool
/// (`min(4, count)` threads). Namespaces are loaded serially first (concurrent `require` is not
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
    let run_one = run_one_test_fn_expr(max_bytes);
    let threads = test_namespaces.len().min(4);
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
                 load-errs (into {{}} \
                             (keep (fn [tns] \
                                     (when-not (find-ns tns) \
                                       (try (require tns) nil \
                                         (catch Throwable t \
                                           [tns (str \"exception\\t0\\t0\\t0\\t1\\n\" (.getName (class t)) \": \" (.getMessage t))])))) \
                             nss))] \
             (let [pool (java.util.concurrent.Executors/newFixedThreadPool {threads})] \
               (try \
                 (let [futs (mapv (fn [tns] \
                                    (let [task (bound-fn [] (or (get load-errs tns) (run-one tns)))] \
                                      (.submit pool ^java.util.concurrent.Callable task))) \
                                  nss)] \
                   (clojure.string/join {sep_lit} \
                     (mapv (fn [f] (.get ^java.util.concurrent.Future f)) futs))) \
                 (finally (.shutdown pool))))))"
    );
    let budget = test_wire_budget(max_bytes, test_namespaces.len());
    // The whole batch is one silent eval: allow the per-namespace timeout for every
    // namespace queued behind each worker thread (i.e. at least the serial-equivalent budget).
    let batch_timeout =
        Duration::from_millis(timeout_ms.saturating_mul(test_namespaces.len() as u64));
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
                } else {
                    out.push_str("\\u");
                    out.push_str(&hex);
                }
            }
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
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
    let wait_ms = timeout_ms.saturating_sub(2000).max(5000);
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

fn is_symbol_like(s: &str) -> bool {
    !s.is_empty()
        && s.chars().all(|c| {
            !c.is_whitespace()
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

/// Group `ns/name` test vars by namespace (order of first appearance kept per namespace).
fn group_vars_by_ns(vars: &[String]) -> Result<BTreeMap<String, Vec<String>>, String> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for v in vars.iter().map(|v| v.trim()).filter(|v| !v.is_empty()) {
        let Some((ns, name)) = v.rsplit_once('/') else {
            return Err(format!("--vars entry must be ns/test-name: {v}"));
        };
        if !is_symbol_like(ns) || !is_symbol_like(name) {
            return Err(format!("invalid --vars entry: {v}"));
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
    let var_syms = vars
        .iter()
        .map(|v| format!("'{v}"))
        .collect::<Vec<_>>()
        .join(" ");
    let expr = format!(
        "(do (require 'clojure.test) \
           (let [sw (java.io.StringWriter.) \
                 res (try \
                       (require 'clojure.string) \
                       (when-not (find-ns '{tns}) (require '{tns})) \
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
                           :exception (str (.getName (class t)) \": \" (.getMessage t))}})) \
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
