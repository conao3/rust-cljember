//! `repl eval-code` execution.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Instant;

use serde::Serialize;

use super::reload::{AgentLoad, StaleReload, connect_client, reload_stale_tree};
use super::sync::{
    advance_partial_snapshots, debug_config, debug_session, ensure_synced_session, record_sync,
};
use super::test_exec::{is_valid_namespace_symbol, test_wire_budget};
use super::trace::{is_stale_protocol_error, strip_ansi, trim_stack_traces};
use crate::bencode::NreplClient;
use crate::daemon::{
    ManagedSessionState, SessionSummary, is_managed_daemon_alive, lock_project_exec,
    save_state_if_current, touch_activity,
};
use crate::deps_edn::resolve_project_config;
use crate::ns_graph::scan_config_graph;
use crate::output::debug_phase;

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

#[derive(Debug, Clone)]
pub struct EvalOptions {
    pub project_dir: std::path::PathBuf,
    pub code: String,
    pub ns: Option<String>,
    /// Evaluate without reloading changed namespaces first.
    pub no_sync: bool,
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

/// A connected warm nREPL client whose JVM has been brought in line with the source tree.
struct EvalSession {
    session: SessionSummary,
    state: Option<ManagedSessionState>,
    client: NreplClient,
    project_namespaces: BTreeSet<String>,
    reloaded: Vec<String>,
    /// Compile/load error from reloading stale namespaces (the sync is then not recorded).
    sync_error: Option<String>,
    /// The stale-namespace reload exceeded the evaluation timeout.
    sync_timed_out: bool,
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
    no_sync: bool,
) -> Result<EvalSession, String> {
    let cfg = resolve_project_config(project_dir, explicit_aliases, &[])?;
    debug_config(project_dir, &cfg);
    let mut warnings = Vec::new();
    let t_scan = Instant::now();
    let graph = match scan_config_graph(project_dir, &cfg) {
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
    debug_phase("scan", t_scan);
    let t_session = Instant::now();
    let (session, mut state, state_path, sync) = ensure_synced_session(
        project_dir,
        &cfg,
        graph.as_ref(),
        port_override,
        fresh_session,
        idle_ttl_sec,
        &mut warnings,
    )?;
    debug_session(&session);
    debug_phase("session", t_session);
    let mut client = connect_client(&session, timeout_ms, &mut warnings)?;
    let project_namespaces = graph
        .as_ref()
        .map(|g| g.all_namespaces.clone())
        .unwrap_or_default();
    if no_sync {
        let pending = sync
            .as_ref()
            .map(|s| s.diff.changed_files.len() + s.diff.deleted_files.len())
            .unwrap_or(0);
        if pending > 0 {
            warnings.push(format!(
                "--no-sync: {pending} changed source file(s) were not reloaded; the warm JVM may run older code."
            ));
        }
        return Ok(EvalSession {
            session,
            state,
            client,
            project_namespaces,
            reloaded: Vec::new(),
            sync_error: None,
            sync_timed_out: false,
            warnings,
        });
    }
    let t_reload = Instant::now();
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
    debug_phase("reload", t_reload);
    warnings.extend(stale.warnings.iter().cloned());
    let sync_timed_out = stale.timed_out;
    let (reloaded, sync_error) = (stale.reloaded, stale.error);
    if let (Some(graph), Some(st)) = (&graph, state.as_mut()) {
        if sync_error.is_none() {
            if let Some(sync) = sync {
                // Every loaded stale namespace (deferred tests included) was reloaded.
                st.dirty_test_ns.clear();
                record_sync(
                    st,
                    graph,
                    sync.curr_hashes,
                    sync.curr_head,
                    &stale.removed,
                    None,
                );
                let _ = save_state_if_current(project_dir, &state_path, st);
            }
        } else {
            if let Some(sync) = sync {
                st.pending_reload.extend(sync.diff.changed_files);
                st.pending_reload.extend(sync.diff.deleted_files);
            }
            advance_partial_snapshots(
                st,
                graph,
                &stale.completed_removed,
                &stale.completed_reloaded,
            );
            let _ = save_state_if_current(project_dir, &state_path, st);
        }
    }
    Ok(EvalSession {
        session,
        state,
        client,
        project_namespaces,
        reloaded,
        sync_error,
        sync_timed_out,
        warnings,
    })
}

/// Warning added when `eval-code` input carries a manual `:reload` / `:reload-all`.
pub const MANUAL_RELOAD_WARNING: &str = "Note: cljember already auto-reloads changed namespaces in topological order before eval-code; omit :reload / :reload-all to avoid breaking defprotocol/defrecord instances.";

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

/// Warning added when `eval-code` fails with a stale-protocol error. The code ran once and the
/// JVM is left running: restarting it is the caller's decision.
pub const STALE_PROTOCOL_EVAL_WARNING: &str = "Stale protocol/record instances: the warm JVM holds objects created before a defprotocol/defrecord/deftype reload. The code was evaluated once and the JVM was kept; re-create those instances or rerun with --fresh-session to restart the JVM.";

pub fn execute_eval(opts: &EvalOptions) -> Result<EvalReport, String> {
    let mut report = execute_eval_once(opts)?;
    if report.status != "OK" && report.session.kind == "managed" {
        let mut text = report.exception.clone().unwrap_or_default();
        text.push('\n');
        text.push_str(&report.stderr);
        if is_stale_protocol_error(&text) {
            report
                .warnings
                .push(STALE_PROTOCOL_EVAL_WARNING.to_string());
        }
    }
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
        sync_timed_out,
        mut warnings,
    } = open_eval_session(
        &opts.project_dir,
        &opts.explicit_aliases,
        opts.port_override,
        opts.fresh_session,
        opts.idle_ttl_sec,
        opts.timeout_ms,
        opts.max_bytes,
        opts.no_sync,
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
        warnings.push(
            "Changed namespaces failed to reload, so the code was not evaluated; pass --no-sync to evaluate against the currently loaded code."
                .to_string(),
        );
        return Ok(EvalReport {
            status: if sync_timed_out {
                "EVAL_TIMEOUT"
            } else {
                "COMPILE_ERROR"
            }
            .to_string(),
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
    let failed_before_eval = |status: &str, message: String, warnings: Vec<String>| EvalReport {
        status: status.to_string(),
        session: session.clone(),
        ns: opts.ns.clone(),
        values: Vec::new(),
        stdout: String::new(),
        stderr: String::new(),
        exception: Some(message),
        truncated: false,
        reloaded_namespaces: reloaded.clone(),
        warnings,
        elapsed_ms: t0.elapsed().as_millis() as u64,
    };
    // An unloaded namespace that belongs to the project is required first; any other unloaded
    // namespace is reported by nREPL as `namespace-not-found` below.
    if let Some(ns) = opts.ns.as_deref()
        && project_namespaces.contains(ns)
        && is_valid_namespace_symbol(ns)
    {
        let expr = format!("(cljember.agent/ensure-ns-json '{ns} {})", opts.max_bytes);
        match client.eval(&expr, None, test_wire_budget(opts.max_bytes, 1)) {
            Ok(resp) => {
                let loaded: Option<AgentLoad> = resp
                    .values
                    .last()
                    .and_then(|v| serde_json::from_str(&unquote_clojure_string(v)).ok());
                if let Some(AgentLoad {
                    ok: false,
                    error: Some(err),
                }) = loaded
                {
                    return Ok(failed_before_eval(
                        "COMPILE_ERROR",
                        postprocess_trace(format!("Namespace: {ns}\n{err}")),
                        warnings,
                    ));
                }
            }
            Err(_) if client.timed_out() => {
                return Ok(failed_before_eval(
                    "EVAL_TIMEOUT",
                    format!(
                        "Loading namespace `{ns}` timed out after {} ms and was interrupted.",
                        opts.timeout_ms
                    ),
                    warnings,
                ));
            }
            Err(e) => return Err(e),
        }
    }
    let code_lit = serde_json::to_string(&opts.code)
        .map_err(|e| format!("failed to encode Clojure code string: {e}"))?;
    let wrapped = format!(
        "(cljember.agent/eval-code {code_lit} {} {})",
        opts.max_length, opts.max_depth
    );
    let mut resp = match client.eval(&wrapped, opts.ns.as_deref(), opts.max_bytes) {
        Ok(resp) => resp,
        Err(_) if client.timed_out() => {
            if let Some(st) = &state_opt
                && is_managed_daemon_alive(st)
            {
                touch_activity(&st.touch_path);
            }
            return Ok(failed_before_eval(
                "EVAL_TIMEOUT",
                format!(
                    "Evaluation timed out after {} ms and was interrupted; raise --timeout-ms for long-running code.",
                    opts.timeout_ms
                ),
                warnings,
            ));
        }
        Err(e) => return Err(e),
    };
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
