use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use clap::ValueEnum;
use serde::Serialize;

use crate::daemon::ListedSession;
use crate::runner::{EvalReport, RunChangedReport};

/// Version of the JSON output contract carried as `SchemaVersion` in every JSON report.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum OutputFormat {
    /// Structured report with `SchemaVersion`
    Json,
    /// Minimal tab-separated rows
    Text,
    /// Column-aligned rows
    Table,
}

static DEBUG: AtomicBool = AtomicBool::new(false);

/// Turn the `--debug` stderr diagnostics on or off for this process.
pub fn set_debug(enabled: bool) {
    DEBUG.store(enabled, Ordering::Relaxed);
}

pub fn debug_enabled() -> bool {
    DEBUG.load(Ordering::Relaxed)
}

/// Print one `--debug` diagnostic line to stderr (no-op unless `--debug` is set).
pub fn debug_log(msg: impl AsRef<str>) {
    if debug_enabled() {
        eprintln!("[cljember debug] {}", msg.as_ref());
    }
}

/// Print the elapsed time of a named phase as a `--debug` diagnostic.
pub fn debug_phase(name: &str, started: Instant) {
    if debug_enabled() {
        eprintln!(
            "[cljember debug] phase {name}: {} ms",
            started.elapsed().as_millis()
        );
    }
}

#[derive(Serialize)]
struct Versioned<'a, T: Serialize> {
    #[serde(rename = "SchemaVersion")]
    schema_version: u32,
    #[serde(flatten)]
    report: &'a T,
}

/// Pretty JSON of `report` with a leading `SchemaVersion` field.
pub fn to_versioned_json<T: Serialize>(report: &T) -> String {
    serde_json::to_string_pretty(&Versioned {
        schema_version: SCHEMA_VERSION,
        report,
    })
    .unwrap_or_else(|e| format!("{{\"Status\":\"ERROR\",\"Error\":\"serialization failed: {e}\"}}"))
}

pub fn print_json<T: Serialize>(report: &T) {
    println!("{}", to_versioned_json(report));
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct ErrorReport<'a> {
    status: &'a str,
    kind: &'a str,
    exit_code: i32,
    error: &'a str,
}

/// JSON error envelope printed to stdout for `--output json`:
/// `{"SchemaVersion":1,"Status":"ERROR","Kind":"host|syntax","ExitCode":255,"Error":"..."}`.
pub fn error_json(kind: &str, exit_code: i32, error: &str) -> String {
    to_versioned_json(&ErrorReport {
        status: "ERROR",
        kind,
        exit_code,
        error,
    })
}

/// Report a host or argument error: a JSON envelope on stdout for `json`, otherwise
/// `STATUS: ERROR` plus the message on stderr.
pub fn print_error(output: OutputFormat, kind: &str, exit_code: i32, error: &str) {
    match output {
        OutputFormat::Json => println!("{}", error_json(kind, exit_code, error)),
        OutputFormat::Text | OutputFormat::Table => eprintln!("STATUS: ERROR\n{error}"),
    }
}

/// Render rows as minimal tab-separated lines (`text`) or space-padded aligned columns (`table`).
pub fn render_rows(rows: &[Vec<String>], output: OutputFormat) -> String {
    let mut out = String::new();
    if output != OutputFormat::Table {
        for row in rows {
            out.push_str(&row.join("\t"));
            out.push('\n');
        }
        return out;
    }
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    for row in rows {
        let mut line = String::new();
        for (i, cell) in row.iter().enumerate() {
            line.push_str(cell);
            if i + 1 < row.len() {
                let pad = widths[i] - cell.chars().count() + 2;
                line.extend(std::iter::repeat_n(' ', pad));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn row(cells: &[&str]) -> Vec<String> {
    cells.iter().map(|c| (*c).to_string()).collect()
}

/// Format a test count with singular/plural agreement (`1 test` vs `N tests`).
pub fn format_test_count(n: u64) -> String {
    if n == 1 {
        "1 test".to_string()
    } else {
        format!("{n} tests")
    }
}

/// `a, b, c, d, e (+152 more)`, or `(none)`.
pub fn compact_ns_list(names: &[String], max: usize) -> String {
    if names.is_empty() {
        return "(none)".to_string();
    }
    let shown = names[..names.len().min(max)].join(", ");
    if names.len() > max {
        format!("{shown} (+{} more)", names.len() - max)
    } else {
        shown
    }
}

/// `repl list-sessions` rows; `detail` adds uptime, idle time, sync state, and runtime versions.
pub fn render_sessions(sessions: &[ListedSession], output: OutputFormat, detail: bool) -> String {
    let mut out = String::from("STATUS: OK\n");
    let dash = |v: Option<String>| v.unwrap_or_else(|| "-".to_string());
    let endpoint = if sessions.iter().any(|s| s.socket.is_some()) {
        "Endpoint"
    } else {
        "Port"
    };
    let mut header = vec![endpoint, "Pid", "Status", "Aliases", "ProjectDir"];
    if detail {
        header.extend([
            "UptimeSec",
            "IdleSec",
            "IdleTtlSec",
            "SyncedFiles",
            "Clojure",
            "Java",
            "LogPath",
        ]);
    }
    let mut rows = vec![row(&header)];
    for s in sessions {
        let mut cells = vec![
            s.socket
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| s.port.to_string()),
            dash(s.pid.map(|p| p.to_string())),
            s.status.clone(),
            s.aliases.join(","),
            s.project_dir.clone(),
        ];
        if let Some(d) = &s.detail
            && detail
        {
            cells.extend([
                d.uptime_sec.to_string(),
                d.idle_sec.to_string(),
                d.idle_ttl_sec.to_string(),
                d.synced_files.to_string(),
                dash(d.clojure_version.clone()),
                dash(d.java_version.clone()),
                d.log_path.clone(),
            ]);
        }
        rows.push(cells);
    }
    out.push_str(&render_rows(&rows, output));
    out
}

pub fn print_run_changed(report: &RunChangedReport, output: OutputFormat) {
    if output == OutputFormat::Json {
        print_json(report);
        return;
    }
    print!("{}", render_run_changed(report, output));
}

/// `text` / `table` rendering of a test report.
pub fn render_run_changed(report: &RunChangedReport, output: OutputFormat) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let alias_desc = if report.session.aliases.is_empty() {
        "none".to_string()
    } else {
        report
            .session
            .aliases
            .iter()
            .map(|a| format!(":{a}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    let warm_desc = if report.session.cold_started {
        format!("cold-started in {} ms", report.session.startup_ms)
    } else {
        "warm, 0 cold starts".to_string()
    };
    let _ = writeln!(out, "STATUS: {}", report.status);
    let skipped_desc = if report.skipped_test_namespaces.is_empty() {
        String::new()
    } else {
        format!(
            " (+{} indirect skipped; pass --scope affected to run them)",
            report.skipped_test_namespaces.len()
        )
    };
    let _ = writeln!(
        out,
        "Session: {} nREPL {} (aliases: {}, {}) | Changed: {} ns | Reloaded: {} ns | Tests: {} ns{} ({}, {} pass, {} fail, {} error) | {} ms",
        report.session.kind,
        report
            .session
            .socket
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| format!(":{}", report.session.port)),
        alias_desc,
        warm_desc,
        report.changed_namespaces.len(),
        report.reloaded_namespaces.len(),
        report.test_results.len(),
        skipped_desc,
        format_test_count(report.total_tests),
        report.total_pass,
        report.total_fail,
        report.total_error,
        report.elapsed_ms
    );
    for (suite, vars) in &report.affected_suites {
        let _ = writeln!(
            out,
            "Affected suite {suite}: {}",
            vars.iter().cloned().collect::<Vec<_>>().join(", ")
        );
    }
    let reload_status = if report.error_message.is_some() {
        "error"
    } else {
        "ok"
    };
    let timed_out = report.test_results.iter().any(|r| r.status == "timeout");
    let test_status = if report.total_fail > 0
        || report.total_error > 0
        || report.test_results.iter().any(|r| r.status != "ok")
    {
        if timed_out { "timeout" } else { "failed" }
    } else {
        "ok"
    };
    let mut rows = vec![
        row(&["Check", "Status", "DurationMs", "Summary"]),
        vec![
            "reload".to_string(),
            reload_status.to_string(),
            report.reload_duration_ms.to_string(),
            compact_ns_list(&report.reloaded_namespaces, 5),
        ],
        vec![
            "test".to_string(),
            test_status.to_string(),
            report.test_duration_ms.to_string(),
            format!(
                "{}, {} pass, {} fail, {} error",
                format_test_count(report.total_tests),
                report.total_pass,
                report.total_fail,
                report.total_error
            ),
        ],
    ];
    if let Some(lint) = &report.lint {
        rows.push(vec![
            "clj-kondo".to_string(),
            lint.status.clone(),
            lint.duration_ms.to_string(),
            format!("{} errors, {} warnings", lint.errors, lint.warnings),
        ]);
    }
    out.push_str(&render_rows(&rows, output));
    if let Some(err) = &report.error_message {
        let _ = writeln!(out, "\nReload Error:\n{err}");
    }
    for tr in &report.test_results {
        if tr.status != "ok" {
            if tr.output.is_empty() {
                let _ = writeln!(
                    out,
                    "\nTest Failure ({}: status={}, {}, {} pass, {} fail, {} error):\n(no test output captured)",
                    tr.namespace,
                    tr.status,
                    format_test_count(tr.tests),
                    tr.pass,
                    tr.fail,
                    tr.error
                );
            } else {
                let _ = writeln!(out, "\nTest Failure ({}):\n{}", tr.namespace, tr.output);
            }
        }
        for snip in &tr.failing_test_sources {
            let _ = writeln!(
                out,
                "\nFailing deftest {}/{} ({}:L{}-L{}):\n{}",
                tr.namespace,
                snip.test_name,
                snip.file,
                snip.start_line,
                snip.end_line,
                snip.source
            );
        }
    }
    if let Some(lint) = &report.lint {
        for f in &lint.findings {
            if f.level == "error" || f.level == "warning" {
                let _ = writeln!(
                    out,
                    "{}:{}:{}: {}: {}",
                    f.file, f.row, f.col, f.level, f.message
                );
            }
        }
    }
    for w in &report.warnings {
        let _ = writeln!(out, "WARNING: {w}");
    }
    out
}

pub fn print_eval(report: &EvalReport, output: OutputFormat) {
    if output == OutputFormat::Json {
        print_json(report);
        return;
    }
    println!("STATUS: {}", report.status);
    if !report.stdout.is_empty() {
        print!("{}", report.stdout);
        if !report.stdout.ends_with('\n') {
            println!();
        }
    }
    for v in &report.values {
        println!("=> {v}");
    }
    if !report.stderr.is_empty() {
        eprint!("{}", report.stderr);
    }
    if let Some(ex) = &report.exception {
        println!("Exception: {ex}");
    }
    if report.truncated {
        println!("[output truncated]");
    }
    for w in &report.warnings {
        println!("WARNING: {w}");
    }
}
