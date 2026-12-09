use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::bencode::NreplClient;
use crate::daemon::{
    ManagedSessionState, SessionSummary, StoredDef, ensure_session, save_state, touch_activity,
};
use crate::deps_edn::resolve_project_config;
use crate::ns_graph::{DefInfo, ProjectNsGraph, diff_defs, scan_project_graph};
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
    pub elapsed_ms: u64,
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
}

#[derive(Debug, Clone)]
pub struct RunNamespacesOptions {
    pub project_dir: std::path::PathBuf,
    pub namespaces: Vec<String>,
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

pub fn detect_git_changed_files(project_dir: &Path) -> Result<(Vec<String>, Vec<String>), String> {
    let out = Command::new("git")
        .current_dir(project_dir)
        .args(["status", "--porcelain=v1", "-uall"])
        .output()
        .map_err(|e| format!("failed to run git status: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut changed = Vec::new();
    let mut deleted = Vec::new();
    for line in stdout.lines() {
        if line.len() < 4 {
            continue;
        }
        let status = &line[0..2];
        let raw_path = line[3..].trim();
        let path = if let Some((_, rhs)) = raw_path.split_once(" -> ") {
            rhs.trim()
        } else {
            raw_path
        };
        let path = path.trim_matches('"');
        if !(path.ends_with(".clj") || path.ends_with(".cljc")) {
            continue;
        }
        if status.contains('D') {
            deleted.push(path.to_string());
        } else {
            changed.push(path.to_string());
        }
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

pub fn execute_eval(opts: &EvalOptions) -> Result<EvalReport, String> {
    let t0 = Instant::now();
    let cfg = resolve_project_config(&opts.project_dir, &opts.explicit_aliases, &[])?;
    let (session, state_opt, _) = ensure_session(
        &opts.project_dir,
        &cfg,
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        Duration::from_secs(90),
    )?;
    let mut client = NreplClient::connect(session.port, Duration::from_millis(opts.timeout_ms))?;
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
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
}

pub fn execute_run_changed(opts: &RunChangedOptions) -> Result<RunChangedReport, String> {
    let t0 = Instant::now();
    let cfg = resolve_project_config(
        &opts.project_dir,
        &opts.explicit_aliases,
        &opts.exclude_namespaces,
    )?;
    let graph = scan_project_graph(&opts.project_dir, &cfg.active_paths, &cfg.exclude_test_ns)?;

    let (changed_files, deleted_files) = if !opts.explicit_paths.is_empty() {
        (opts.explicit_paths.clone(), Vec::new())
    } else {
        detect_git_changed_files(&opts.project_dir)?
    };

    let mut changed_ns = BTreeSet::new();
    for rel in &changed_files {
        let norm = rel.trim_start_matches("./").replace('\\', "/");
        if let Some(ns) = graph.ns_by_rel_path.get(&norm) {
            changed_ns.insert(ns.clone());
        }
    }

    let (session, mut state_opt, state_path) = ensure_session(
        &opts.project_dir,
        &cfg,
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        Duration::from_secs(90),
    )?;

    let mut warnings = Vec::new();
    let mut unmap_pairs: Vec<(String, String)> = Vec::new();
    let mut removed_ns: Vec<String> = Vec::new();

    if let Some(st) = &state_opt {
        // Detect deleted namespaces from previous snapshots
        if !deleted_files.is_empty() {
            for prev_ns in st.ast_snapshots.keys() {
                if !graph.all_namespaces.contains(prev_ns) {
                    removed_ns.push(prev_ns.clone());
                }
            }
        }
        // AST-diff changed namespaces for deleted def* / modified defmulti / modified defprotocol
        for ns in &changed_ns {
            if let (Some(prev_stored), Some(curr_info)) =
                (st.ast_snapshots.get(ns), graph.files_by_ns.get(ns))
            {
                let prev_defs: BTreeMap<String, DefInfo> = prev_stored
                    .iter()
                    .map(|(k, v)| (k.clone(), DefInfo::from(v)))
                    .collect();
                let diff = diff_defs(&prev_defs, &curr_info.defs);
                for sym in diff.unmap_syms {
                    unmap_pairs.push((ns.clone(), sym));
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

    let (reload_ms, test_ms, test_results, reload_err) = run_reload_and_tests_via_nrepl(
        session.port,
        &removed_ns,
        &unmap_pairs,
        &changed_ns,
        &plan.reload_order,
        &plan.affected_tests,
        opts.timeout_ms,
        opts.max_length,
        opts.max_depth,
        opts.max_bytes,
    )?;

    // Update AST snapshots in managed session state only when reload succeeded
    if let Some(st) = state_opt.as_mut() {
        if reload_err.is_none() {
            update_snapshots(st, &graph);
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
    let (session, state_opt, _) = ensure_session(
        &opts.project_dir,
        &cfg,
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        Duration::from_secs(90),
    )?;
    let reload_list = if opts.reload {
        opts.namespaces.clone()
    } else {
        Vec::new()
    };
    let explicit_set: BTreeSet<String> = opts.namespaces.iter().cloned().collect();
    let (reload_ms, test_ms, test_results, reload_err) = run_reload_and_tests_via_nrepl(
        session.port,
        &[],
        &[],
        &explicit_set,
        &reload_list,
        &opts.namespaces,
        opts.timeout_ms,
        opts.max_length,
        opts.max_depth,
        opts.max_bytes,
    )?;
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
        affected_test_namespaces: opts.namespaces.clone(),
        reload_duration_ms: reload_ms,
        test_duration_ms: test_ms,
        total_tests,
        total_pass,
        total_fail,
        total_error,
        test_results,
        lint: None,
        warnings: Vec::new(),
        error_message: reload_err,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    })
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

#[allow(clippy::too_many_arguments)]
fn run_reload_and_tests_via_nrepl(
    port: u16,
    removed_ns: &[String],
    unmap_pairs: &[(String, String)],
    changed_ns: &BTreeSet<String>,
    reload_order: &[String],
    test_namespaces: &[String],
    timeout_ms: u64,
    max_length: u64,
    max_depth: u64,
    max_bytes: usize,
) -> Result<(u64, u64, Vec<TestNsResult>, Option<String>), String> {
    let mut client = NreplClient::connect(port, Duration::from_millis(timeout_ms))?;
    let test_ns_set: BTreeSet<&str> = test_namespaces.iter().map(String::as_str).collect();

    // 1. Reload phase
    let t_reload = Instant::now();
    if !removed_ns.is_empty() || !unmap_pairs.is_empty() || !reload_order.is_empty() {
        let mut expr = String::from("(do\n");
        for ns in removed_ns {
            expr.push_str(&format!("  (when (find-ns '{ns}) (remove-ns '{ns}))\n"));
        }
        for (ns, sym) in unmap_pairs {
            expr.push_str(&format!(
                "  (when-let [n (find-ns '{ns})] (ns-unmap n '{sym}))\n"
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
            return Ok((
                t_reload.elapsed().as_millis() as u64,
                0,
                Vec::new(),
                Some(msg),
            ));
        }
    }
    let reload_ms = t_reload.elapsed().as_millis() as u64;

    // 2. Test execution phase: never bind *print-length*/*print-level* around user code or
    //    `clojure.test/run-tests` (tests calling `pr-str` would otherwise be corrupted);
    //    bound captured report output to `max_bytes` instead.
    let _ = (max_length, max_depth);
    let t_test = Instant::now();
    let mut results = Vec::new();
    for tns in test_namespaces {
        let test_expr = format!(
            "(do \
               (require 'clojure.test) \
               (let [sw (java.io.StringWriter.) \
                     res (try \
                           (when-not (find-ns '{tns}) (require '{tns})) \
                           (binding [clojure.test/*test-out* sw] \
                             (let [r (clojure.test/run-tests '{tns})] \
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
        );
        let resp = client.eval(&test_expr, None, max_bytes + 512)?;
        if let Some(raw_val) = resp.values.last() {
            let unquoted = unquote_clojure_string(raw_val);
            let mut lines = unquoted.splitn(2, '\n');
            let header = lines.next().unwrap_or("");
            let body = lines.next().unwrap_or("").trim().to_string();
            let cols: Vec<&str> = header.split('\t').collect();
            if cols.len() == 5 {
                results.push(TestNsResult {
                    namespace: tns.clone(),
                    status: cols[0].to_string(),
                    tests: cols[1].parse().unwrap_or(0),
                    pass: cols[2].parse().unwrap_or(0),
                    fail: cols[3].parse().unwrap_or(0),
                    error: cols[4].parse().unwrap_or(0),
                    output: body,
                });
                continue;
            }
        }
        results.push(TestNsResult {
            namespace: tns.clone(),
            status: "error".to_string(),
            tests: 0,
            pass: 0,
            fail: 0,
            error: 1,
            output: format!("{}\n{}", resp.ex.unwrap_or_default(), resp.stderr)
                .trim()
                .to_string(),
        });
    }
    let test_ms = t_test.elapsed().as_millis() as u64;

    Ok((reload_ms, test_ms, results, None))
}

fn unquote_clojure_string(s: &str) -> String {
    serde_json::from_str::<String>(s).unwrap_or_else(|_| s.to_string())
}
