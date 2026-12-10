use std::fs;
use std::io::Read;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::code_intel::{
    DEFAULT_CONTEXT_MAX_CHARS, DEFAULT_SLICE_DEPTH, DEFAULT_SLICE_MAX_BYTES,
    DEFAULT_SLICE_MAX_DEFS, DEFAULT_TRACE_KEY_LIMIT, DEFAULT_TRACE_KEY_MAX_BYTES, KeyRole,
    SliceOptions, TraceKeyOptions, build_repo_context, code_slice, render_slice_text,
    render_trace_key_text, syntax_diagnostics, trace_key, validate_key,
};
use crate::daemon::{list_sessions, stop_session, warm_up};
use crate::deps_edn::{ProjectConfig, resolve_project_config};
use crate::runner::{
    EvalOptions, EvalReport, RunChangedOptions, RunChangedReport, RunNamespacesOptions, TestScope,
    TraceOptions, TraceReport, execute_eval, execute_run_changed, execute_run_namespaces,
    execute_trace, validate_trace_ns, validate_trace_vars,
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
    /// Direct tests only; falls back to every affected test namespace when there are none
    Smart,
    /// Direct tests first, then (in parallel) every other affected test namespace
    Affected,
    /// Only test namespaces matching the changed namespaces (`<ns>` / `<ns>-test(s)`)
    Direct,
}

#[derive(Copy, Clone, Debug, ValueEnum, PartialEq, Eq)]
pub enum RoleArg {
    All,
    Write,
    Read,
    Dispatch,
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
    /// Tree-sitter code exploration (no JVM): call-graph slices and keyword dataflow
    Code {
        #[command(subcommand)]
        subcommand: CodeSubcommand,
    },
    /// Generate minimal 0-MCP-token instructions for coding agents
    Agent {
        #[command(subcommand)]
        subcommand: AgentSubcommand,
    },
}

#[derive(Debug, Subcommand)]
pub enum CodeSubcommand {
    /// Seed defs by --query/--symbols/--ns + cross-file call graph + exact sources + related deftests
    Slice(SliceArgs),
    /// Keyword dataflow: where a map key is written, read, or dispatched on, grouped by defn
    TraceKey(TraceKeyArgs),
}

#[derive(Debug, Args)]
pub struct SliceArgs {
    /// Search terms (whitespace/comma separated; `:kw` favors keyword uses)
    #[arg(long)]
    pub query: Option<String>,

    /// Exact seeds: `ns/name`, `name`, or `ns/multi:dispatch` (comma-separated and/or repeated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub symbols: Vec<String>,

    /// Namespace prefix: alone, the namespace's top definitions; otherwise scopes the search
    #[arg(long)]
    pub ns: Option<String>,

    /// Callee hops whose sources are included after the seeds (0-2)
    #[arg(long, default_value_t = DEFAULT_SLICE_DEPTH)]
    pub depth: usize,

    #[arg(long, default_value_t = DEFAULT_SLICE_MAX_DEFS)]
    pub max_defs: usize,

    #[arg(long, default_value_t = DEFAULT_SLICE_MAX_BYTES)]
    pub max_bytes: usize,

    /// Omit related deftests
    #[arg(long, default_value_t = false)]
    pub no_tests: bool,

    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,

    #[arg(long, num_args = 1..)]
    pub aliases: Vec<String>,
}

#[derive(Debug, Args)]
pub struct TraceKeyArgs {
    /// Keyword: `:k`, `k`, `:ns/k`, or `ns/k`
    #[arg(long, required = true)]
    pub key: String,

    /// Only namespaces starting with this prefix
    #[arg(long)]
    pub ns: Option<String>,

    #[arg(long, value_enum, default_value_t = RoleArg::All)]
    pub role: RoleArg,

    /// Also scan test namespaces
    #[arg(long, default_value_t = false)]
    pub include_tests: bool,

    #[arg(long, default_value_t = DEFAULT_TRACE_KEY_LIMIT)]
    pub limit: usize,

    #[arg(long, default_value_t = DEFAULT_TRACE_KEY_MAX_BYTES)]
    pub max_bytes: usize,

    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,

    #[arg(long, num_args = 1..)]
    pub aliases: Vec<String>,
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

    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub paths: Vec<String>,

    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub aliases: Vec<String>,

    #[arg(long, num_args = 1.., value_delimiter = ',')]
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
    #[arg(long, value_enum, default_value_t = ScopeArg::Smart)]
    pub scope: ScopeArg,

    /// Keep running indirect tests even when a direct test fails
    #[arg(long, default_value_t = false)]
    pub no_fail_fast: bool,
}

#[derive(Debug, Args)]
pub struct RunNamespacesArgs {
    #[arg(long, required_unless_present = "vars", num_args = 1.., value_delimiter = ',')]
    pub namespaces: Vec<String>,

    /// Run only these `deftest` vars (`ns/test-name`, comma-separated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub vars: Vec<String>,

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
    /// Trace calls (args, return values, exceptions, durations) of vars while evaluating code
    Trace(TraceArgs),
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

    /// Also print the compact project map (SessionStart context); JSON output is a Claude Code
    /// `hookSpecificOutput.additionalContext` object
    #[arg(long, default_value_t = false)]
    pub context: bool,

    /// Maximum characters of the project map printed with --context
    #[arg(long, default_value_t = DEFAULT_CONTEXT_MAX_CHARS)]
    pub max_chars: usize,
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
pub struct TraceArgs {
    /// Vars to trace: `ns/fn` (comma-separated and/or repeated)
    #[arg(long, required = true, num_args = 1.., value_delimiter = ',')]
    pub vars: Vec<String>,

    /// Clojure expression(s) to run, or file://<path> (use file:///dev/stdin for stdin)
    #[arg(long, required = true)]
    pub code: String,

    /// Namespace to require and evaluate the code in
    #[arg(long)]
    pub ns: Option<String>,

    #[arg(long, default_value_t = 20)]
    pub max_calls: usize,

    #[arg(long, default_value_t = 20)]
    pub max_length: u64,

    #[arg(long, default_value_t = 4)]
    pub max_depth: u64,

    #[arg(long, default_value_t = 16384)]
    pub max_bytes: usize,

    #[arg(long)]
    pub port: Option<u16>,

    #[arg(long, num_args = 1..)]
    pub aliases: Vec<String>,

    #[arg(long, default_value_t = 1800)]
    pub idle_ttl_sec: u64,

    #[arg(long, default_value_t = 30000)]
    pub timeout_ms: u64,

    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,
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
    /// Claude Code PreToolUse(Bash) hook: redirect cold `clojure -M:test` runners to warm cljember
    HookPreBash,
    /// Claude Code PostToolUse(Write|Edit) hook: report paren/syntax errors in edited Clojure files
    HookPostEdit,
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

/// Project config for tree-sitter code commands; falls back to `src`/`test` without `deps.edn`.
fn code_config(
    project_dir: &std::path::Path,
    aliases: &[String],
) -> Result<ProjectConfig, (i32, String)> {
    if !project_dir.join("deps.edn").is_file() {
        return Ok(ProjectConfig {
            active_paths: ["src", "test"]
                .into_iter()
                .filter(|p| project_dir.join(p).is_dir())
                .map(String::from)
                .collect(),
            ..Default::default()
        });
    }
    resolve_project_config(project_dir, aliases, &[]).map_err(|e| (EXIT_HOST_ERROR, e))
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
                        ScopeArg::Smart => TestScope::Smart,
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
                    vars: args.vars,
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
            ReplSubcommand::Trace(args) => {
                let code = resolve_file_param(&args.code).map_err(|e| (EXIT_SYNTAX, e))?;
                let vars = validate_trace_vars(&args.vars).map_err(|e| (EXIT_SYNTAX, e))?;
                if let Some(ns) = &args.ns {
                    validate_trace_ns(ns).map_err(|e| (EXIT_SYNTAX, e))?;
                }
                let report = execute_trace(&TraceOptions {
                    project_dir: args.project_dir,
                    vars,
                    code,
                    ns: args.ns,
                    explicit_aliases: args.aliases,
                    fresh_session: false,
                    port_override: args.port,
                    idle_ttl_sec: args.idle_ttl_sec,
                    timeout_ms: args.timeout_ms,
                    max_calls: args.max_calls,
                    max_length: args.max_length,
                    max_depth: args.max_depth,
                    max_bytes: args.max_bytes,
                })
                .map_err(|e| (EXIT_HOST_ERROR, e))?;
                print_trace(&report, output);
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
            ReplSubcommand::WarmUp(args) if args.context => {
                let cfg = code_config(&args.project_dir, &args.aliases)?;
                // Build the map while the daemon spawns (hub scan + fork) on another thread.
                // Reserve room for the one-line nREPL status appended below.
                let (map, nrepl) = std::thread::scope(|scope| {
                    let map = scope.spawn(|| {
                        build_repo_context(
                            &args.project_dir,
                            &cfg,
                            args.max_chars.saturating_sub(100),
                        )
                    });
                    let nrepl = warm_up_status_line(&args, &cfg);
                    let map = map
                        .join()
                        .unwrap_or_else(|_| Err("context worker panicked".to_string()));
                    (map, nrepl)
                });
                let map = map.map_err(|e| (EXIT_HOST_ERROR, e))?;
                let context = format!("{map}{nrepl}\n");
                match output {
                    OutputFormat::Json => {
                        let obj = serde_json::json!({
                            "hookSpecificOutput": {
                                "hookEventName": "SessionStart",
                                "additionalContext": context
                            }
                        });
                        println!("{}", serde_json::to_string(&obj).unwrap());
                    }
                    OutputFormat::Table | OutputFormat::Text => print!("{context}"),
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
        TopCommand::Code { subcommand } => match subcommand {
            CodeSubcommand::Slice(args) => {
                let blank = |s: &Option<String>| s.as_deref().is_none_or(|v| v.trim().is_empty());
                if blank(&args.query)
                    && blank(&args.ns)
                    && args.symbols.iter().all(|s| s.trim().is_empty())
                {
                    return Err((
                        EXIT_SYNTAX,
                        "code slice needs at least one of --query, --symbols, or --ns".to_string(),
                    ));
                }
                let cfg = code_config(&args.project_dir, &args.aliases)?;
                let report = code_slice(
                    &args.project_dir,
                    &cfg,
                    &SliceOptions {
                        query: args.query,
                        symbols: args.symbols,
                        ns_prefix: args.ns,
                        depth: args.depth,
                        max_defs: args.max_defs,
                        max_bytes: args.max_bytes,
                        with_tests: !args.no_tests,
                    },
                )
                .map_err(|e| (EXIT_HOST_ERROR, e))?;
                match output {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap())
                    }
                    OutputFormat::Table | OutputFormat::Text => {
                        print!("{}", render_slice_text(&report))
                    }
                }
                Ok(if report.status == "OK" {
                    EXIT_OK
                } else {
                    EXIT_TARGET_ERROR
                })
            }
            CodeSubcommand::TraceKey(args) => {
                validate_key(&args.key).map_err(|e| (EXIT_SYNTAX, e))?;
                let cfg = code_config(&args.project_dir, &args.aliases)?;
                let report = trace_key(
                    &args.project_dir,
                    &cfg,
                    &TraceKeyOptions {
                        key: args.key,
                        ns_prefix: args.ns,
                        role: match args.role {
                            RoleArg::All => None,
                            RoleArg::Write => Some(KeyRole::Write),
                            RoleArg::Read => Some(KeyRole::Read),
                            RoleArg::Dispatch => Some(KeyRole::Dispatch),
                        },
                        include_tests: args.include_tests,
                        limit: args.limit,
                        max_bytes: args.max_bytes,
                    },
                )
                .map_err(|e| (EXIT_HOST_ERROR, e))?;
                match output {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap())
                    }
                    OutputFormat::Table | OutputFormat::Text => {
                        print!("{}", render_trace_key_text(&report))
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
# Clojure Workflow (`cljember`)

Use these 5 commands instead of rg/cat/sed over .clj/.cljc files and instead of cold `clojure -M:test`:

1. Explore (1 call, no JVM): `cljember code slice --query \"<terms>\" --output text` (call graph + defs + tests; also accepts `--symbols <ns/a>,<ns/b>` or `--ns <ns>`)
2. Keyword dataflow (no JVM): `cljember code trace-key --key :<kw> --output text` (writes vs reads by defn)
3. Live runtime trace: `cljember repl trace --vars <ns/fn1>,<ns/fn2> --code '<expr>' --output table`
4. Warm REPL eval: `cljember repl eval-code --code '<expr>' --output table`
5. Verify (warm nREPL, never cold `clojure -M:test`): `cljember test run-changed --output table` | `cljember test run-namespaces --namespaces <ns> [--vars <ns/test>] --output table`
"
                .to_string();
                let session_start_hook = (args.target == AgentTarget::Claude).then(|| {
                    serde_json::json!({
                        "hooks": {
                            "SessionStart": [{
                                "hooks": [{
                                    "type": "command",
                                    "command": "cljember repl warm-up --context"
                                }]
                            }],
                            "PreToolUse": [{
                                "matcher": "Bash",
                                "hooks": [{
                                    "type": "command",
                                    "command": "cljember agent hook-pre-bash"
                                }]
                            }],
                            "PostToolUse": [{
                                "matcher": "Write|Edit",
                                "hooks": [{
                                    "type": "command",
                                    "command": "cljember agent hook-post-edit"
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
                                "\n# Claude Code hooks (merge into .claude/settings.json)\n\n```json\n{}\n```",
                                serde_json::to_string_pretty(hook).unwrap()
                            );
                        }
                    }
                }
                Ok(EXIT_OK)
            }
            AgentSubcommand::HookPreBash => {
                if std::env::var("CLJEMBER_ALLOW_COLD_TEST").as_deref() == Ok("1") {
                    return Ok(EXIT_OK);
                }
                let mut buf = String::new();
                if std::io::stdin().read_to_string(&mut buf).is_err() || buf.trim().is_empty() {
                    return Ok(EXIT_OK);
                }
                if let Some(decision) = evaluate_pre_bash_hook(&buf) {
                    println!("{decision}");
                }
                Ok(EXIT_OK)
            }
            AgentSubcommand::HookPostEdit => {
                let mut buf = String::new();
                if std::io::stdin().read_to_string(&mut buf).is_err() || buf.trim().is_empty() {
                    return Ok(EXIT_OK);
                }
                if let Some(feedback) = evaluate_post_edit_hook(&buf) {
                    println!("{feedback}");
                }
                Ok(EXIT_OK)
            }
        },
    }
}

/// One-line warm nREPL status for `warm-up --context`.
fn warm_up_status_line(args: &WarmUpArgs, cfg: &ProjectConfig) -> String {
    if args.project_dir.join("deps.edn").is_file() {
        match warm_up(
            &args.project_dir,
            cfg,
            args.idle_ttl_sec,
            args.wait,
            std::time::Duration::from_millis(args.timeout_ms),
        ) {
            Ok(r) => format!("warm nREPL: {} (port {})", r.action, r.port),
            Err(e) => format!(
                "warm nREPL unavailable: {}",
                e.lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(70)
                    .collect::<String>()
            ),
        }
    } else {
        "warm nREPL: skipped (no deps.edn)".to_string()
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
                report.test_results.len(),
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
                if tr.status != "ok" {
                    if tr.output.is_empty() {
                        println!(
                            "\nTest Failure ({} — status={}, {} tests, {} pass, {} fail, {} error):\n(no test output captured)",
                            tr.namespace, tr.status, tr.tests, tr.pass, tr.fail, tr.error
                        );
                    } else {
                        println!("\nTest Failure ({}):\n{}", tr.namespace, tr.output);
                    }
                }
                for snip in &tr.failing_test_sources {
                    println!(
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

fn print_trace(report: &TraceReport, output: OutputFormat) {
    match output {
        OutputFormat::Json => {
            println!("{}", serde_json::to_string_pretty(report).unwrap());
        }
        OutputFormat::Table | OutputFormat::Text => {
            println!("STATUS: {}", report.status);
            println!(
                "Session: {} nREPL :{} | Calls: {} recorded / {} total{} | Reloaded: {} ns | {} ms",
                report.session.kind,
                report.session.port,
                report.recorded_calls,
                report.total_calls,
                if report.truncated { " (truncated)" } else { "" },
                report.reloaded_namespaces.len(),
                report.elapsed_ms
            );
            for c in &report.calls {
                let outcome = match (&c.ret, &c.exception) {
                    (Some(r), _) => format!("=> {r}"),
                    (None, Some(e)) => format!("!! {e}"),
                    (None, None) => String::new(),
                };
                println!(
                    "{}#{} [d={}, {}us] {} {} {outcome}",
                    "  ".repeat(c.depth.min(16) as usize),
                    c.seq,
                    c.depth,
                    c.duration_us,
                    c.var,
                    c.args
                );
            }
            if !report.stdout.is_empty() {
                print!("{}", report.stdout);
                if !report.stdout.ends_with('\n') {
                    println!();
                }
            }
            if let Some(r) = &report.result {
                println!("Result: {r}");
            }
            if !report.stderr.is_empty() {
                eprint!("{}", report.stderr);
            }
            if let Some(ex) = &report.exception {
                println!("Exception: {ex}");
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

/// Evaluate a Claude Code `PreToolUse` JSON payload for `Bash`.
/// Returns a JSON decision string only when the command invokes a cold Clojure test runner
/// that can run on the warm `cljember` nREPL instead.
pub fn evaluate_pre_bash_hook(stdin_json: &str) -> Option<String> {
    let payload: serde_json::Value = serde_json::from_str(stdin_json).ok()?;
    if let Some(tool) = payload.get("tool_name").and_then(|v| v.as_str())
        && tool != "Bash"
    {
        return None;
    }
    let command = payload
        .get("tool_input")
        .and_then(|ti| ti.get("command"))
        .and_then(|c| c.as_str())?;
    let replacement = detect_cold_clojure_test_replacement(command)?;
    let reason = format!(
        "Cold `clojure` test runner blocked: cljember already manages a warm nREPL for this repo. \
Run {replacement} instead (fast warm nREPL; set CLJEMBER_ALLOW_COLD_TEST=1 to bypass)."
    );
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        })
        .to_string(),
    )
}

/// Evaluate a Claude Code `PostToolUse` JSON payload for `Write`/`Edit`.
/// Returns `PostToolUse` feedback JSON only when the edited `.clj`/`.cljc`/`.edn` file has
/// syntax (typically unbalanced delimiter) errors; `None` (no output, 0 tokens) otherwise.
pub fn evaluate_post_edit_hook(stdin_json: &str) -> Option<String> {
    let payload: serde_json::Value = serde_json::from_str(stdin_json).ok()?;
    let raw = payload
        .get("tool_input")
        .and_then(|ti| ti.get("file_path"))
        .and_then(|p| p.as_str())?;
    if ![".clj", ".cljc", ".edn"]
        .iter()
        .any(|ext| raw.ends_with(ext))
    {
        return None;
    }
    let mut path = PathBuf::from(raw);
    if path.is_relative()
        && let Some(cwd) = payload.get("cwd").and_then(|c| c.as_str())
    {
        path = PathBuf::from(cwd).join(path);
    }
    let src = fs::read_to_string(&path).ok()?;
    let diag = syntax_diagnostics(&src).ok()??;
    let context =
        format!("Syntax/paren error in {raw}: {diag}. Fix parentheses before running tests.");
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": context,
            }
        })
        .to_string(),
    )
}

fn detect_cold_clojure_test_replacement(command: &str) -> Option<String> {
    if command.contains("CLJEMBER_ALLOW_COLD_TEST=1") {
        return None;
    }
    let mut heredoc_end: Option<String> = None;
    let mut active_lines = Vec::new();
    for line in command.lines() {
        if let Some(delim) = &heredoc_end {
            if line.trim() == delim {
                heredoc_end = None;
            }
            continue;
        }
        active_lines.push(line);
        if let Some(idx) = line.find("<<") {
            let rest = line[idx + 2..].trim_start_matches('-').trim_start();
            let raw = rest.split_whitespace().next().unwrap_or("");
            let delim = raw.trim_matches(|c| c == '\'' || c == '"');
            if !delim.is_empty() && delim.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                heredoc_end = Some(delim.to_string());
            }
        }
    }
    let script = active_lines.join("\n");
    for seg in split_shell_segments(&script) {
        let tokens: Vec<String> = shell_words(&seg);
        let mut idx = 0;
        while idx < tokens.len()
            && tokens[idx].contains('=')
            && !tokens[idx].starts_with('-')
            && !tokens[idx].starts_with('/')
        {
            idx += 1;
        }
        if idx >= tokens.len() {
            continue;
        }
        let exe = tokens[idx]
            .rsplit('/')
            .next()
            .unwrap_or(tokens[idx].as_str());
        if exe != "clojure" && exe != "clj" {
            continue;
        }
        let args = &tokens[idx + 1..];
        if args.iter().any(|a| {
            a.contains("nrepl.cmdline")
                || a == "-Spath"
                || a == "-Stree"
                || a == "-Sdescribe"
                || a == "-e"
                || a == "--eval"
        }) {
            continue;
        }
        let is_test_runner = args.iter().any(|a| {
            a.contains("kaocha.runner")
                || a.contains("cognitect.test-runner")
                || a.contains("clj-test-runner")
                || a.starts_with("-X:test")
                || a.starts_with("-T:test")
                || (a.starts_with("-M:") && a.contains("test"))
        });
        if !is_test_runner {
            continue;
        }
        let mut focus_ns = Vec::new();
        let mut i = 0;
        while i < args.len() {
            if matches!(args[i].as_str(), "--focus" | "-n" | "--namespace") && i + 1 < args.len() {
                let candidate = args[i + 1]
                    .trim_matches(|c| c == '\'' || c == '"')
                    .trim_start_matches(':');
                if !candidate.is_empty()
                    && !candidate.starts_with('-')
                    && candidate
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                    && (candidate.contains('.') || candidate.ends_with("-test"))
                {
                    focus_ns.push(candidate.to_string());
                }
                i += 2;
                continue;
            }
            i += 1;
        }
        if !focus_ns.is_empty() {
            return Some(format!(
                "`cljember test run-namespaces --namespaces {} --output table`",
                focus_ns.join(" ")
            ));
        }
        return Some(
            "`cljember test run-changed --output table` (direct tests; or `cljember test run-changed --scope affected --output table` for all reverse dependents)"
                .to_string(),
        );
    }
    None
}

fn split_shell_segments(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '\'' if !in_double => {
                in_single = !in_single;
                cur.push(c);
            }
            '"' if !in_single => {
                in_double = !in_double;
                cur.push(c);
            }
            ';' | '\n' if !in_single && !in_double => {
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            '&' if !in_single && !in_double && chars.peek() == Some(&'&') => {
                chars.next();
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            '|' if !in_single && !in_double && chars.peek() == Some(&'|') => {
                chars.next();
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn shell_words(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = seg.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}
