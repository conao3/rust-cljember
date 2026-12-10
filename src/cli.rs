use std::fs;
use std::io::Read;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::daemon::{list_sessions, stop_session, warm_up};
use crate::deps_edn::resolve_project_config;
use crate::runner::{
    EvalOptions, EvalReport, RunChangedOptions, RunChangedReport, RunNamespacesOptions, TestScope,
    execute_eval, execute_run_changed, execute_run_namespaces,
};

pub const EXIT_OK: i32 = 0;
pub const EXIT_SYNTAX: i32 = 252;
pub const EXIT_TARGET_ERROR: i32 = 254;
pub const EXIT_HOST_ERROR: i32 = 255;

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum OutputFormat {
    Json,
    Text,
    Table,
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum AgentTarget {
    Claude,
    Codex,
    Gemini,
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum ScopeArg {
    /// Direct tests first, then (in parallel) every other affected test namespace
    Affected,
    /// Only test namespaces matching the changed namespaces (`<ns>` / `<ns>-test(s)`)
    Direct,
}

#[derive(Debug, Parser)]
#[command(
    name = "cljember",
    version,
    about = "Zero-config warm nREPL and changed-namespace test verification CLI for Clojure coding agents",
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct Cli {
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Json)]
    pub output: OutputFormat,

    #[arg(
        long,
        global = true,
        default_value_t = false,
        overrides_with = "no_debug"
    )]
    pub debug: bool,

    #[arg(long, global = true, default_value_t = false, hide = true)]
    pub no_debug: bool,

    #[command(subcommand)]
    pub command: TopCommand,
}

#[derive(Debug, Subcommand)]
pub enum TopCommand {
    /// Reload and run affected Clojure tests in the warm project nREPL
    Test {
        #[command(subcommand)]
        subcommand: TestSubcommand,
    },
    /// Evaluate code and manage persistent project nREPL sessions
    Repl {
        #[command(subcommand)]
        subcommand: ReplSubcommand,
    },
    /// Generate minimal 0-MCP-token instructions for coding agents
    Agent {
        #[command(subcommand)]
        subcommand: AgentSubcommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum TestSubcommand {
    /// Reload changed namespaces and reverse dependents, run affected deftest namespaces and clj-kondo
    RunChanged(RunChangedArgs),
    /// Reload and run explicit test namespaces in the warm project nREPL
    RunNamespaces(RunNamespacesArgs),
}

#[derive(Debug, Args)]
pub struct RunChangedArgs {
    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,

    #[arg(long, num_args = 1..)]
    pub paths: Vec<String>,

    #[arg(long, num_args = 1..)]
    pub aliases: Vec<String>,

    #[arg(long, num_args = 1..)]
    pub exclude_namespaces: Vec<String>,

    #[arg(long, default_value_t = true, overrides_with = "no_lint")]
    pub lint: bool,

    #[arg(long, default_value_t = false)]
    pub no_lint: bool,

    #[arg(long, default_value_t = false, overrides_with = "no_fresh_session")]
    pub fresh_session: bool,

    #[arg(long, default_value_t = false, hide = true)]
    pub no_fresh_session: bool,

    #[arg(long)]
    pub port: Option<u16>,

    #[arg(long, default_value_t = 1800)]
    pub idle_ttl_sec: u64,

    #[arg(long, default_value_t = 60000)]
    pub timeout_ms: u64,

    #[arg(long, default_value_t = 25)]
    pub max_length: u64,

    #[arg(long, default_value_t = 7)]
    pub max_depth: u64,

    #[arg(long, default_value_t = 16384)]
    pub max_bytes: usize,

    /// Which affected test namespaces to run
    #[arg(long, value_enum, default_value_t = ScopeArg::Affected)]
    pub scope: ScopeArg,

    /// Keep running indirect tests even when a direct test fails
    #[arg(long, default_value_t = false)]
    pub no_fail_fast: bool,
}

#[derive(Debug, Args)]
pub struct RunNamespacesArgs {
    #[arg(long, required = true, num_args = 1..)]
    pub namespaces: Vec<String>,

    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,

    #[arg(long, num_args = 1..)]
    pub aliases: Vec<String>,

    #[arg(long, default_value_t = true, overrides_with = "no_reload")]
    pub reload: bool,

    #[arg(long, default_value_t = false)]
    pub no_reload: bool,

    #[arg(long, default_value_t = false, overrides_with = "no_fresh_session")]
    pub fresh_session: bool,

    #[arg(long, default_value_t = false, hide = true)]
    pub no_fresh_session: bool,

    #[arg(long)]
    pub port: Option<u16>,

    #[arg(long, default_value_t = 1800)]
    pub idle_ttl_sec: u64,

    #[arg(long, default_value_t = 60000)]
    pub timeout_ms: u64,

    #[arg(long, default_value_t = 25)]
    pub max_length: u64,

    #[arg(long, default_value_t = 7)]
    pub max_depth: u64,

    #[arg(long, default_value_t = 16384)]
    pub max_bytes: usize,
}

#[derive(Debug, Subcommand)]
pub enum ReplSubcommand {
    /// Evaluate Clojure code in the warm project nREPL with bounded output
    EvalCode(EvalCodeArgs),
    /// List active managed nREPL sessions
    ListSessions,
    /// Stop the managed background nREPL daemon for a project
    StopSession(StopSessionArgs),
    /// Start the managed nREPL daemon in the background and return immediately (SessionStart hook)
    WarmUp(WarmUpArgs),
}

#[derive(Debug, Args)]
pub struct WarmUpArgs {
    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,

    #[arg(long, num_args = 1..)]
    pub aliases: Vec<String>,

    #[arg(long, default_value_t = 1800)]
    pub idle_ttl_sec: u64,

    /// Print nothing on success
    #[arg(long, default_value_t = false)]
    pub quiet: bool,

    /// Block until the nREPL daemon accepts connections
    #[arg(long, default_value_t = false)]
    pub wait: bool,

    /// Startup timeout used with --wait
    #[arg(long, default_value_t = 90000)]
    pub timeout_ms: u64,
}

#[derive(Debug, Args)]
pub struct EvalCodeArgs {
    /// Clojure expression, or file://<path> (use file:///dev/stdin for stdin)
    #[arg(long, required = true)]
    pub code: String,

    #[arg(long)]
    pub ns: Option<String>,

    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,

    #[arg(long, num_args = 1..)]
    pub aliases: Vec<String>,

    #[arg(long, default_value_t = false, overrides_with = "no_fresh_session")]
    pub fresh_session: bool,

    #[arg(long, default_value_t = false, hide = true)]
    pub no_fresh_session: bool,

    #[arg(long)]
    pub port: Option<u16>,

    #[arg(long, default_value_t = 1800)]
    pub idle_ttl_sec: u64,

    #[arg(long, default_value_t = 30000)]
    pub timeout_ms: u64,

    #[arg(long, default_value_t = 25)]
    pub max_length: u64,

    #[arg(long, default_value_t = 7)]
    pub max_depth: u64,

    #[arg(long, default_value_t = 16384)]
    pub max_bytes: usize,
}

#[derive(Debug, Args)]
pub struct StopSessionArgs {
    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,
}

#[derive(Debug, Subcommand)]
pub enum AgentSubcommand {
    /// Emit concise 0-MCP-token CLI instructions for Claude Code, Codex, or Gemini CLI
    InitConfig(InitConfigArgs),
}

#[derive(Debug, Args)]
pub struct InitConfigArgs {
    #[arg(long, value_enum, default_value_t = AgentTarget::Claude)]
    pub target: AgentTarget,

    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct StopSessionReport {
    status: String,
    stopped: bool,
    project_dir: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct InitConfigReport {
    status: String,
    target: String,
    recommended_file: String,
    instructions: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_start_hook: Option<serde_json::Value>,
}

pub fn resolve_file_param(raw: &str) -> Result<String, String> {
    let Some(path) = raw.strip_prefix("file://") else {
        return Ok(raw.to_string());
    };
    if path == "/dev/stdin" {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("failed to read stdin: {e}"))?;
        return Ok(buf);
    }
    fs::read_to_string(path).map_err(|e| format!("failed to read {path}: {e}"))
}

pub fn run(cli: Cli) -> i32 {
    match dispatch(cli) {
        Ok(code) => code,
        Err((code, msg)) => {
            eprintln!("STATUS: ERROR\n{msg}");
            code
        }
    }
}

fn dispatch(cli: Cli) -> Result<i32, (i32, String)> {
    let output = cli.output;
    match cli.command {
        TopCommand::Test { subcommand } => match subcommand {
            TestSubcommand::RunChanged(args) => {
                let report = execute_run_changed(&RunChangedOptions {
                    project_dir: args.project_dir,
                    explicit_paths: args.paths,
                    explicit_aliases: args.aliases,
                    exclude_namespaces: args.exclude_namespaces,
                    run_lint: args.lint && !args.no_lint,
                    fresh_session: args.fresh_session && !args.no_fresh_session,
                    port_override: args.port,
                    idle_ttl_sec: args.idle_ttl_sec,
                    timeout_ms: args.timeout_ms,
                    max_length: args.max_length,
                    max_depth: args.max_depth,
                    max_bytes: args.max_bytes,
                    scope: match args.scope {
                        ScopeArg::Affected => TestScope::Affected,
                        ScopeArg::Direct => TestScope::Direct,
                    },
                    fail_fast: !args.no_fail_fast,
                })
                .map_err(|e| (EXIT_HOST_ERROR, e))?;
                print_run_changed(&report, output);
                Ok(if report.status == "OK" {
                    EXIT_OK
                } else {
                    EXIT_TARGET_ERROR
                })
            }
            TestSubcommand::RunNamespaces(args) => {
                let report = execute_run_namespaces(&RunNamespacesOptions {
                    project_dir: args.project_dir,
                    namespaces: args.namespaces,
                    explicit_aliases: args.aliases,
                    reload: args.reload && !args.no_reload,
                    fresh_session: args.fresh_session && !args.no_fresh_session,
                    port_override: args.port,
                    idle_ttl_sec: args.idle_ttl_sec,
                    timeout_ms: args.timeout_ms,
                    max_length: args.max_length,
                    max_depth: args.max_depth,
                    max_bytes: args.max_bytes,
                })
                .map_err(|e| (EXIT_HOST_ERROR, e))?;
                print_run_changed(&report, output);
                Ok(if report.status == "OK" {
                    EXIT_OK
                } else {
                    EXIT_TARGET_ERROR
                })
            }
        },
        TopCommand::Repl { subcommand } => match subcommand {
            ReplSubcommand::EvalCode(args) => {
                let code = resolve_file_param(&args.code).map_err(|e| (EXIT_SYNTAX, e))?;
                let report = execute_eval(&EvalOptions {
                    project_dir: args.project_dir,
                    code,
                    ns: args.ns,
                    explicit_aliases: args.aliases,
                    fresh_session: args.fresh_session && !args.no_fresh_session,
                    port_override: args.port,
                    idle_ttl_sec: args.idle_ttl_sec,
                    timeout_ms: args.timeout_ms,
                    max_length: args.max_length,
                    max_depth: args.max_depth,
                    max_bytes: args.max_bytes,
                })
                .map_err(|e| (EXIT_HOST_ERROR, e))?;
                print_eval(&report, output);
                Ok(if report.status == "OK" {
                    EXIT_OK
                } else {
                    EXIT_TARGET_ERROR
                })
            }
            ReplSubcommand::ListSessions => {
                let sessions = list_sessions().map_err(|e| (EXIT_HOST_ERROR, e))?;
                match output {
                    OutputFormat::Json => {
                        let obj = serde_json::json!({ "Status": "OK", "Sessions": sessions });
                        println!("{}", serde_json::to_string_pretty(&obj).unwrap());
                    }
                    OutputFormat::Table | OutputFormat::Text => {
                        println!("STATUS: OK");
                        println!("Port\tPid\tAliases\tProjectDir");
                        for s in sessions {
                            println!(
                                "{}\t{}\t{}\t{}",
                                s.port,
                                s.pid
                                    .map(|p| p.to_string())
                                    .unwrap_or_else(|| "-".to_string()),
                                s.aliases.join(","),
                                s.project_dir
                            );
                        }
                    }
                }
                Ok(EXIT_OK)
            }
            ReplSubcommand::StopSession(args) => {
                let stopped = stop_session(&args.project_dir).map_err(|e| (EXIT_HOST_ERROR, e))?;
                let report = StopSessionReport {
                    status: "OK".to_string(),
                    stopped,
                    project_dir: args.project_dir.to_string_lossy().into_owned(),
                };
                match output {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    }
                    OutputFormat::Table | OutputFormat::Text => {
                        println!("STATUS: OK");
                        println!("Stopped\t{}", report.stopped);
                    }
                }
                Ok(EXIT_OK)
            }
            ReplSubcommand::WarmUp(args) => {
                let cfg = resolve_project_config(&args.project_dir, &args.aliases, &[])
                    .map_err(|e| (EXIT_HOST_ERROR, e))?;
                let report = warm_up(
                    &args.project_dir,
                    &cfg,
                    args.idle_ttl_sec,
                    args.wait,
                    std::time::Duration::from_millis(args.timeout_ms),
                )
                .map_err(|e| (EXIT_HOST_ERROR, e))?;
                if args.quiet {
                    return Ok(EXIT_OK);
                }
                match output {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    }
                    OutputFormat::Table | OutputFormat::Text => {
                        println!("STATUS: {}", report.status);
                        println!(
                            "WarmUp\t{}\tpid {}\tport {}\t{} ms",
                            report.action,
                            report
                                .pid
                                .map(|p| p.to_string())
                                .unwrap_or_else(|| "-".to_string()),
                            report.port,
                            report.elapsed_ms
                        );
                    }
                }
                Ok(EXIT_OK)
            }
        },
        TopCommand::Agent { subcommand } => match subcommand {
            AgentSubcommand::InitConfig(args) => {
                let (target_name, rec_file) = match args.target {
                    AgentTarget::Claude => ("claude", "CLAUDE.md"),
                    AgentTarget::Codex => ("codex", "AGENTS.md"),
                    AgentTarget::Gemini => ("gemini", "GEMINI.md"),
                };
                let instructions = "\
# Clojure Verification (`cljember`)

Use `cljember` instead of cold-starting `clojure -M:test`. It manages a warm project nREPL automatically.

- After editing `.clj`/`.cljc` files, reload changed namespaces & reverse dependents, run affected tests, and lint:
  `cljember test run-changed --output table`
- Run explicit test namespace(s) in the warm nREPL:
  `cljember test run-namespaces --namespaces <ns> --output table`
- Fast inner loop: only the changed namespaces' own tests (`<ns>-test`):
  `cljember test run-changed --scope direct --output table`
- Run explicit test namespace(s) in the warm nREPL:
  `cljember test run-namespaces --namespaces <ns> --output table`
- Evaluate an expression interactively in the warm nREPL:
  `cljember repl eval-code --code '(+ 1 2)' --output table`
- Pre-boot the warm nREPL in the background (returns immediately):
  `cljember repl warm-up --quiet`
"
                .to_string();
                let session_start_hook = (args.target == AgentTarget::Claude).then(|| {
                    serde_json::json!({
                        "hooks": {
                            "SessionStart": [{
                                "hooks": [{
                                    "type": "command",
                                    "command": "cljember repl warm-up --quiet"
                                }]
                            }]
                        }
                    })
                });

                let report = InitConfigReport {
                    status: "OK".to_string(),
                    target: target_name.to_string(),
                    recommended_file: rec_file.to_string(),
                    instructions,
                    session_start_hook,
                };
                match output {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    }
                    OutputFormat::Table | OutputFormat::Text => {
                        print!("{}", report.instructions);
                        if let Some(hook) = &report.session_start_hook {
                            println!(
                                "\n# Claude Code SessionStart hook (merge into .claude/settings.json)\n\n```json\n{}\n```",
                                serde_json::to_string_pretty(hook).unwrap()
                            );
                        }
                    }
                }
                Ok(EXIT_OK)
            }
        },
    }
}

fn print_run_changed(report: &RunChangedReport, output: OutputFormat) {
    match output {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(report).unwrap());
        }
        OutputFormat::Table | OutputFormat::Text => {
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
            println!("STATUS: {}", report.status);
            println!(
                "Session: {} nREPL :{} (aliases: {}, {}) | Changed: {} ns | Reloaded: {} ns | Tests: {} ns ({} tests, {} pass, {} fail, {} error) | {} ms",
                report.session.kind,
                report.session.port,
                alias_desc,
                warm_desc,
                report.changed_namespaces.len(),
                report.reloaded_namespaces.len(),
                report.affected_test_namespaces.len(),
                report.total_tests,
                report.total_pass,
                report.total_fail,
                report.total_error,
                report.elapsed_ms
            );
            println!("Check\tStatus\tDurationMs\tSummary");
            let reload_status = if report.error_message.is_some() {
                "error"
            } else {
                "ok"
            };
            println!(
                "reload\t{}\t{}\t{}",
                reload_status,
                report.reload_duration_ms,
                if report.reloaded_namespaces.is_empty() {
                    "(none)".to_string()
                } else {
                    report.reloaded_namespaces.join(", ")
                }
            );
            let test_status = if report.total_fail > 0
                || report.total_error > 0
                || report.test_results.iter().any(|r| r.status != "ok")
            {
                "failed"
            } else {
                "ok"
            };
            println!(
                "test\t{}\t{}\t{} tests, {} pass, {} fail, {} error",
                test_status,
                report.test_duration_ms,
                report.total_tests,
                report.total_pass,
                report.total_fail,
                report.total_error
            );
            if let Some(lint) = &report.lint {
                println!(
                    "clj-kondo\t{}\t{}\t{} errors, {} warnings",
                    lint.status, lint.duration_ms, lint.errors, lint.warnings
                );
            }
            if let Some(err) = &report.error_message {
                println!("\nReload Error:\n{err}");
            }
            for tr in &report.test_results {
                if tr.status != "ok" && !tr.output.is_empty() {
                    println!("\nTest Failure ({}):\n{}", tr.namespace, tr.output);
                }
            }
            if let Some(lint) = &report.lint {
                for f in &lint.findings {
                    if f.level == "error" || f.level == "warning" {
                        println!("{}:{}:{}: {}: {}", f.file, f.row, f.col, f.level, f.message);
                    }
                }
            }
            for w in &report.warnings {
                println!("WARNING: {w}");
            }
        }
    }
}

fn print_eval(report: &EvalReport, output: OutputFormat) {
    match output {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(report).unwrap());
        }
        OutputFormat::Table | OutputFormat::Text => {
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
    }
}
