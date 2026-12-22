use std::fs;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::code_intel::{
    DEFAULT_CONTEXT_MAX_CHARS, DEFAULT_SLICE_DEPTH, DEFAULT_SLICE_MAX_BYTES,
    DEFAULT_SLICE_MAX_DEFS, SliceOptions, build_repo_context, code_slice, render_slice_text,
    syntax_error_report,
};
use crate::daemon::{list_sessions, stop_session, warm_up};
use crate::deps_edn::{ProjectConfig, resolve_default_project_dir, resolve_project_config};
use crate::runner::{
    EvalOptions, EvalReport, RunChangedOptions, RunChangedReport, RunNamespacesOptions, TestScope,
    execute_eval, execute_run_changed, execute_run_namespaces, group_vars_by_ns,
    validate_namespace_list,
};

pub const EXIT_OK: i32 = 0;
pub const EXIT_SYNTAX: i32 = 252;
pub const EXIT_TARGET_ERROR: i32 = 254;
pub const EXIT_HOST_ERROR: i32 = 255;

const TOP_AFTER_HELP: &str = "\
Examples:
  cljember code slice --query \"validate :schema\" --output text
  cljember repl eval-code --code '(+ 1 2)' --output table
  cljember test run-changed --output table
  cljember test run-namespaces --namespaces my.app-test --output table

Exit codes:
  0    Success (all requested checks/evaluations passed)
  252  CLI syntax or argument validation error
  254  Target Clojure error (test failure, compile/eval error, lint error, or no slice match)
  255  Host or environment error (missing deps.edn, unreachable port, daemon spawn failure)

Environment variables:
  XDG_RUNTIME_DIR           Private runtime directory for managed nREPL state, logs, and caches
  CLJEMBER_FAST_BOOT=1      Enable C1-only JIT (-J-XX:TieredStopAtLevel=1) for faster cold boot
  CLJEMBER_ALLOW_COLD_TEST=1 Allow cold Clojure test commands through `agent hook-pre-bash`
  NO_COLOR                  Strip ANSI color codes from output when non-empty";

const SLICE_AFTER_HELP: &str = "\
Examples:
  cljember code slice --query \"parse :kw\" --output text
  cljember code slice --symbols 'my.app/handle' --output text
  cljember code slice --ns my.app --aliases test,dev --output text";

const RUN_CHANGED_AFTER_HELP: &str = "\
Examples:
  cljember test run-changed --output table
  cljember test run-changed --paths src/my/app.clj --no-lint --output table
  cljember test run-changed --scope affected --aliases test,dev --output table";

const RUN_NAMESPACES_AFTER_HELP: &str = "\
Examples:
  cljember test run-namespaces --namespaces my.app-test --output table
  cljember test run-namespaces --vars my.app-test/smoke-test --output table
  cljember test run-namespaces --all --exclude-namespaces my.slow-test --output table";

const EVAL_CODE_AFTER_HELP: &str = "\
Examples:
  cljember repl eval-code --code '(+ 1 2)' --output table
  cljember repl eval-code --ns my.app --code '(run-check)' --full-trace --output table
  cljember repl eval-code --code file:///dev/stdin --output json";

const WARM_UP_AFTER_HELP: &str = "\
Examples:
  cljember repl warm-up --context
  cljember repl warm-up --wait --aliases test,dev --output table";

const INIT_CONFIG_AFTER_HELP: &str = "\
Examples:
  cljember agent init-config --target claude --output table
  cljember agent init-config --target codex --output text";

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

/// Shared `--project-dir` and comma/space-delimited `--aliases` options across subcommands.
#[derive(Debug, Clone, Args)]
pub struct ProjectAliasesArgs {
    /// Project root directory containing `deps.edn` (walks up from `.` when omitted)
    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,

    /// `deps.edn` alias names to activate (comma-separated or space-separated, e.g. `test,dev`)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub aliases: Vec<String>,
}

/// Shared warm nREPL session connection and lifecycle options.
#[derive(Debug, Clone, Args)]
pub struct SessionConnectArgs {
    /// Discard any existing managed warm JVM and start a fresh background nREPL daemon
    #[arg(long, default_value_t = false, overrides_with = "no_fresh_session")]
    pub fresh_session: bool,

    /// Reuse an existing warm nREPL session when available
    #[arg(long, default_value_t = false, hide = true)]
    pub no_fresh_session: bool,

    /// Connect to an explicit external nREPL TCP port instead of the managed daemon
    #[arg(long)]
    pub port: Option<u16>,

    /// Idle timeout in seconds before a newly spawned managed nREPL daemon exits automatically
    #[arg(long, default_value_t = 1800)]
    pub idle_ttl_sec: u64,
}

/// Shared Clojure print and output capture bounds.
#[derive(Debug, Clone, Args)]
pub struct PrintLimitArgs {
    /// Maximum elements printed per sequential Clojure collection (`*print-length*`)
    #[arg(long, default_value_t = 25)]
    pub max_length: u64,

    /// Maximum nesting depth printed for Clojure values (`*print-level*`)
    #[arg(long, default_value_t = 7)]
    pub max_depth: u64,

    /// Maximum UTF-8 bytes captured per evaluation stream or test namespace report
    #[arg(long, default_value_t = 16384)]
    pub max_bytes: usize,
}

#[derive(Debug, Parser)]
#[command(
    name = "cljember",
    version,
    about = "Zero-config warm nREPL and changed-namespace test verification CLI for Clojure coding agents",
    after_help = TOP_AFTER_HELP,
    subcommand_required = true,
    arg_required_else_help = true
)]
pub struct Cli {
    /// Output format (`json`, `table`, or `text`)
    #[arg(long, global = true, value_enum, default_value_t = OutputFormat::Json)]
    pub output: OutputFormat,

    /// Enable verbose diagnostic mode
    #[arg(
        long,
        global = true,
        default_value_t = false,
        overrides_with = "no_debug"
    )]
    pub debug: bool,

    /// Disable verbose diagnostic mode
    #[arg(long, global = true, default_value_t = false, hide = true)]
    pub no_debug: bool,

    /// Strip ANSI color codes from output (also disabled automatically when stdout is not a terminal or NO_COLOR is set)
    #[arg(long, global = true, default_value_t = false, overrides_with = "color")]
    pub no_color: bool,

    /// Preserve ANSI color codes even when stdout is not a terminal
    #[arg(
        long,
        global = true,
        default_value_t = false,
        overrides_with = "no_color"
    )]
    pub color: bool,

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
    /// Tree-sitter code exploration (no JVM): call-graph slices with keyword dataflow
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
    /// Seed defs by --query/--symbols/--ns + call graph + `:kw` flow + line-numbered sources + tests
    #[command(after_help = SLICE_AFTER_HELP)]
    Slice(SliceArgs),
}

#[derive(Debug, Args)]
pub struct SliceArgs {
    /// Search terms (whitespace/comma separated; `:kw` tokens add a keyword write/read/dispatch flow)
    #[arg(long, allow_hyphen_values = true)]
    pub query: Option<String>,

    /// Exact seeds: `ns/name`, `name`, or `ns/multi:dispatch` (comma-separated and/or repeated)
    #[arg(long, num_args = 1, value_delimiter = ',', allow_hyphen_values = true)]
    pub symbols: Vec<String>,

    /// Namespace prefix: alone, the namespace's top definitions; otherwise scopes the search
    #[arg(long)]
    pub ns: Option<String>,

    /// Callee hops whose sources are included after the seeds (0-2)
    #[arg(long, default_value_t = DEFAULT_SLICE_DEPTH)]
    pub depth: usize,

    /// Maximum seed definitions returned before callee expansion
    #[arg(long, default_value_t = DEFAULT_SLICE_MAX_DEFS)]
    pub max_defs: usize,

    /// Total UTF-8 byte budget for the rendered slice output
    #[arg(long, default_value_t = DEFAULT_SLICE_MAX_BYTES)]
    pub max_bytes: usize,

    /// Omit related deftests
    #[arg(long, default_value_t = false)]
    pub no_tests: bool,

    #[command(flatten)]
    pub project: ProjectAliasesArgs,
}

#[derive(Debug, Subcommand)]
pub enum TestSubcommand {
    /// Reload changed namespaces and reverse dependents, run affected deftest namespaces and clj-kondo
    #[command(after_help = RUN_CHANGED_AFTER_HELP)]
    RunChanged(RunChangedArgs),
    /// Reload and run explicit test namespaces in the warm project nREPL
    #[command(after_help = RUN_NAMESPACES_AFTER_HELP)]
    RunNamespaces(RunNamespacesArgs),
}

#[derive(Debug, Args)]
pub struct RunChangedArgs {
    #[command(flatten)]
    pub project: ProjectAliasesArgs,

    /// Explicit file or directory paths to treat as changed instead of querying `git status`
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub paths: Vec<String>,

    /// Test namespaces to skip during verification (comma-separated or space-separated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub exclude_namespaces: Vec<String>,

    /// Run `clj-kondo` on changed Clojure files when installed
    #[arg(long, default_value_t = true, overrides_with = "no_lint")]
    pub lint: bool,

    /// Skip `clj-kondo` linting
    #[arg(long, default_value_t = false)]
    pub no_lint: bool,

    #[command(flatten)]
    pub session: SessionConnectArgs,

    /// Per-namespace test execution and lint timeout in milliseconds
    #[arg(long, default_value_t = 60000)]
    pub timeout_ms: u64,

    #[command(flatten)]
    pub limits: PrintLimitArgs,

    /// Which affected test namespaces to run
    #[arg(long, value_enum, default_value_t = ScopeArg::Smart)]
    pub scope: ScopeArg,

    /// Keep running indirect tests even when a direct test fails
    #[arg(long, default_value_t = false)]
    pub no_fail_fast: bool,

    /// Print full untrimmed stack traces instead of trimming to project frames
    #[arg(long, default_value_t = false)]
    pub full_trace: bool,
}

#[derive(Debug, Args)]
pub struct RunNamespacesArgs {
    /// Test namespaces to run (comma-separated or space-separated)
    #[arg(
        long,
        required_unless_present_any = ["vars", "all"],
        num_args = 1..,
        value_delimiter = ','
    )]
    pub namespaces: Vec<String>,

    /// Run every JVM test namespace of the project (in parallel)
    #[arg(long, default_value_t = false, conflicts_with_all = ["namespaces", "vars"])]
    pub all: bool,

    /// Test namespaces to skip with --all
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub exclude_namespaces: Vec<String>,

    /// Run only these `deftest` vars (`ns/test-name`, comma-separated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub vars: Vec<String>,

    #[command(flatten)]
    pub project: ProjectAliasesArgs,

    /// Force `:reload` of the target namespaces and their project dependencies in dependency order
    #[arg(long, default_value_t = false)]
    pub force_reload: bool,

    #[command(flatten)]
    pub session: SessionConnectArgs,

    /// Per-namespace test execution and nREPL request timeout in milliseconds
    #[arg(long, default_value_t = 60000)]
    pub timeout_ms: u64,

    #[command(flatten)]
    pub limits: PrintLimitArgs,

    /// Print full untrimmed stack traces instead of trimming to project frames
    #[arg(long, default_value_t = false)]
    pub full_trace: bool,
}

#[derive(Debug, Subcommand)]
pub enum ReplSubcommand {
    /// Evaluate Clojure code in the warm project nREPL with bounded output
    #[command(after_help = EVAL_CODE_AFTER_HELP)]
    EvalCode(EvalCodeArgs),
    /// List active managed nREPL sessions
    ListSessions,
    /// Stop the managed background nREPL daemon for a project
    StopSession(StopSessionArgs),
    /// Start the managed nREPL daemon in the background and return immediately (SessionStart hook)
    #[command(after_help = WARM_UP_AFTER_HELP)]
    WarmUp(WarmUpArgs),
}

#[derive(Debug, Args)]
pub struct WarmUpArgs {
    #[command(flatten)]
    pub project: ProjectAliasesArgs,

    /// Idle timeout in seconds before a newly spawned managed nREPL daemon exits automatically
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
    #[arg(long, required = true, allow_hyphen_values = true)]
    pub code: String,

    /// Clojure namespace in which to evaluate `--code` (defaults to `user`)
    #[arg(long)]
    pub ns: Option<String>,

    #[command(flatten)]
    pub project: ProjectAliasesArgs,

    #[command(flatten)]
    pub session: SessionConnectArgs,

    /// nREPL evaluation timeout in milliseconds
    #[arg(long, default_value_t = 30000)]
    pub timeout_ms: u64,

    #[command(flatten)]
    pub limits: PrintLimitArgs,

    /// Print full untrimmed stack traces instead of trimming to project frames
    #[arg(long, default_value_t = false)]
    pub full_trace: bool,
}

#[derive(Debug, Args)]
pub struct StopSessionArgs {
    /// Project root directory whose managed nREPL daemon should be stopped
    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,
}

#[derive(Debug, Subcommand)]
pub enum AgentSubcommand {
    /// Emit concise 0-MCP-token CLI instructions for Claude Code, Codex, or Gemini CLI
    #[command(after_help = INIT_CONFIG_AFTER_HELP)]
    InitConfig(InitConfigArgs),
    /// Claude Code PreToolUse(Bash) hook: redirect cold `clojure -M:test` runners to warm cljember
    HookPreBash,
    /// Claude Code PostToolUse(Write|Edit|Bash) hook: report paren/syntax errors in edited Clojure files
    HookPostEdit,
}

#[derive(Debug, Args)]
pub struct InitConfigArgs {
    /// Coding agent target (`claude`, `codex`, or `gemini`)
    #[arg(long, value_enum, default_value_t = AgentTarget::Claude)]
    pub target: AgentTarget,

    /// Project root directory containing `deps.edn`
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
    claude_hooks: Option<serde_json::Value>,
    /// Deprecated backward-compatible alias for `ClaudeHooks` (includes SessionStart, PreToolUse, and PostToolUse).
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

/// Resolve a default `--project-dir .` to the nearest ancestor project root (in place).
fn resolve_project_dirs(command: &mut TopCommand) {
    let dir = match command {
        TopCommand::Test { subcommand } => match subcommand {
            TestSubcommand::RunChanged(a) => &mut a.project.project_dir,
            TestSubcommand::RunNamespaces(a) => &mut a.project.project_dir,
        },
        TopCommand::Repl { subcommand } => match subcommand {
            ReplSubcommand::EvalCode(a) => &mut a.project.project_dir,
            ReplSubcommand::StopSession(a) => &mut a.project_dir,
            ReplSubcommand::WarmUp(a) => &mut a.project.project_dir,
            ReplSubcommand::ListSessions => return,
        },
        TopCommand::Code { subcommand } => match subcommand {
            CodeSubcommand::Slice(a) => &mut a.project.project_dir,
        },
        TopCommand::Agent { subcommand } => match subcommand {
            AgentSubcommand::InitConfig(a) => &mut a.project_dir,
            _ => return,
        },
    };
    *dir = resolve_default_project_dir(dir);
}

fn should_keep_color(color: bool, no_color: bool) -> bool {
    if no_color {
        return false;
    }
    if color {
        return true;
    }
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    std::io::stdout().is_terminal()
}

fn dispatch(mut cli: Cli) -> Result<i32, (i32, String)> {
    resolve_project_dirs(&mut cli.command);
    let output = cli.output;
    let strip_ansi = !should_keep_color(cli.color, cli.no_color);
    match cli.command {
        TopCommand::Test { subcommand } => match subcommand {
            TestSubcommand::RunChanged(args) => {
                validate_namespace_list(&args.exclude_namespaces, "--exclude-namespaces")
                    .map_err(|e| (EXIT_SYNTAX, e))?;
                let report = execute_run_changed(&RunChangedOptions {
                    project_dir: args.project.project_dir,
                    explicit_paths: args.paths,
                    explicit_aliases: args.project.aliases,
                    exclude_namespaces: args.exclude_namespaces,
                    run_lint: args.lint && !args.no_lint,
                    fresh_session: args.session.fresh_session && !args.session.no_fresh_session,
                    port_override: args.session.port,
                    idle_ttl_sec: args.session.idle_ttl_sec,
                    timeout_ms: args.timeout_ms,
                    max_length: args.limits.max_length,
                    max_depth: args.limits.max_depth,
                    max_bytes: args.limits.max_bytes,
                    scope: match args.scope {
                        ScopeArg::Smart => TestScope::Smart,
                        ScopeArg::Affected => TestScope::Affected,
                        ScopeArg::Direct => TestScope::Direct,
                    },
                    fail_fast: !args.no_fail_fast,
                    strip_ansi,
                    full_trace: args.full_trace,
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
                validate_namespace_list(&args.namespaces, "--namespaces")
                    .map_err(|e| (EXIT_SYNTAX, e))?;
                validate_namespace_list(&args.exclude_namespaces, "--exclude-namespaces")
                    .map_err(|e| (EXIT_SYNTAX, e))?;
                group_vars_by_ns(&args.vars).map_err(|e| (EXIT_SYNTAX, e))?;
                let report = execute_run_namespaces(&RunNamespacesOptions {
                    project_dir: args.project.project_dir,
                    namespaces: args.namespaces,
                    vars: args.vars,
                    all: args.all,
                    exclude_namespaces: args.exclude_namespaces,
                    explicit_aliases: args.project.aliases,
                    force_reload: args.force_reload,
                    fresh_session: args.session.fresh_session && !args.session.no_fresh_session,
                    port_override: args.session.port,
                    idle_ttl_sec: args.session.idle_ttl_sec,
                    timeout_ms: args.timeout_ms,
                    max_length: args.limits.max_length,
                    max_depth: args.limits.max_depth,
                    max_bytes: args.limits.max_bytes,
                    strip_ansi,
                    full_trace: args.full_trace,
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
                if let Some(ns) = &args.ns {
                    validate_namespace_list(std::slice::from_ref(ns), "--ns")
                        .map_err(|e| (EXIT_SYNTAX, e))?;
                }
                let code = resolve_file_param(&args.code).map_err(|e| (EXIT_SYNTAX, e))?;
                let report = execute_eval(&EvalOptions {
                    project_dir: args.project.project_dir,
                    code,
                    ns: args.ns,
                    explicit_aliases: args.project.aliases,
                    fresh_session: args.session.fresh_session && !args.session.no_fresh_session,
                    port_override: args.session.port,
                    idle_ttl_sec: args.session.idle_ttl_sec,
                    timeout_ms: args.timeout_ms,
                    max_length: args.limits.max_length,
                    max_depth: args.limits.max_depth,
                    max_bytes: args.limits.max_bytes,
                    strip_ansi,
                    full_trace: args.full_trace,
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
                let canon_dir = fs::canonicalize(&args.project_dir)
                    .unwrap_or_else(|_| args.project_dir.clone());
                let report = StopSessionReport {
                    status: "OK".to_string(),
                    stopped,
                    project_dir: canon_dir.to_string_lossy().into_owned(),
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
                let cfg = code_config(&args.project.project_dir, &args.project.aliases)?;
                // Build the map while the daemon spawns (hub scan + fork) on another thread.
                // Reserve room for the one-line nREPL status appended below.
                let (map, nrepl) = std::thread::scope(|scope| {
                    let map = scope.spawn(|| {
                        build_repo_context(
                            &args.project.project_dir,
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
                let cfg =
                    resolve_project_config(&args.project.project_dir, &args.project.aliases, &[])
                        .map_err(|e| (EXIT_HOST_ERROR, e))?;
                let report = warm_up(
                    &args.project.project_dir,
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
                let cfg = code_config(&args.project.project_dir, &args.project.aliases)?;
                let report = code_slice(
                    &args.project.project_dir,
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
        },
        TopCommand::Agent { subcommand } => match subcommand {
            AgentSubcommand::InitConfig(args) => {
                let (target_name, rec_file) = match args.target {
                    AgentTarget::Claude => ("claude", "CLAUDE.md"),
                    AgentTarget::Codex => ("codex", "AGENTS.md"),
                    AgentTarget::Gemini => ("gemini", "GEMINI.md"),
                };
                let instructions = format!(
                    "# Clojure Workflow (`cljember`)\n\n{}",
                    crate::code_intel::AGENT_WORKFLOW
                );
                let claude_hooks = (args.target == AgentTarget::Claude).then(|| {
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
                                "matcher": "Write|Edit|Bash",
                                "hooks": [{
                                    "type": "command",
                                    "command": "cljember agent hook-post-edit"
                                }]
                            }]
                        }
                    })
                });
                let session_start_hook = claude_hooks.clone();

                let report = InitConfigReport {
                    status: "OK".to_string(),
                    target: target_name.to_string(),
                    recommended_file: rec_file.to_string(),
                    instructions,
                    claude_hooks,
                    session_start_hook,
                };
                match output {
                    OutputFormat::Json => {
                        println!("{}", serde_json::to_string_pretty(&report).unwrap());
                    }
                    OutputFormat::Table | OutputFormat::Text => {
                        print!("{}", report.instructions);
                        if let Some(hook) = &report.claude_hooks {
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
    if args.project.project_dir.join("deps.edn").is_file() {
        match warm_up(
            &args.project.project_dir,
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
            let skipped_desc = if report.skipped_test_namespaces.is_empty() {
                String::new()
            } else {
                format!(
                    " (+{} indirect skipped; pass --scope affected to run them)",
                    report.skipped_test_namespaces.len()
                )
            };
            println!(
                "Session: {} nREPL :{} (aliases: {}, {}) | Changed: {} ns | Reloaded: {} ns | Tests: {} ns{} ({}, {} pass, {} fail, {} error) | {} ms",
                report.session.kind,
                report.session.port,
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
                compact_ns_list(&report.reloaded_namespaces, 5)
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
                "test\t{}\t{}\t{}, {} pass, {} fail, {} error",
                test_status,
                report.test_duration_ms,
                format_test_count(report.total_tests),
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
                            "\nTest Failure ({}: status={}, {}, {} pass, {} fail, {} error):\n(no test output captured)",
                            tr.namespace,
                            tr.status,
                            format_test_count(tr.tests),
                            tr.pass,
                            tr.fail,
                            tr.error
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
        "Cold Clojure JVM run blocked: cljember already manages a warm nREPL for this repo. \
Run {replacement} instead (warm nREPL, no JVM startup). \
If a cold JVM is strictly required, prefix with CLJEMBER_ALLOW_COLD_TEST=1."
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

/// Evaluate a Claude Code `PostToolUse` JSON payload for `Write`/`Edit`/`Bash`.
/// `Write`/`Edit` check `tool_input.file_path`; `Bash` checks every modified or untracked
/// `.clj`/`.cljc`/`.edn` file of the working tree. Returns `PostToolUse` feedback JSON (exact
/// `file:line:col`, delimiter diagnostics, and a 5-line snippet) only when a file has syntax
/// errors; `None` (no output, 0 tokens) otherwise.
pub fn evaluate_post_edit_hook(stdin_json: &str) -> Option<String> {
    let payload: serde_json::Value = serde_json::from_str(stdin_json).ok()?;
    let cwd = payload
        .get("cwd")
        .and_then(|c| c.as_str())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let tool = payload
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let files: Vec<(String, PathBuf)> = if tool == "Bash" {
        dirty_clojure_files(cwd.as_deref()?)
    } else {
        let raw = payload
            .get("tool_input")
            .and_then(|ti| ti.get("file_path"))
            .and_then(|p| p.as_str())?;
        let mut path = PathBuf::from(raw);
        if path.is_relative()
            && let Some(cwd) = &cwd
        {
            path = cwd.join(path);
        }
        vec![(raw.to_string(), path)]
    };
    let mut reports = Vec::new();
    for (display, path) in files {
        if !is_clojure_syntax_file(&display) {
            continue;
        }
        if fs::metadata(&path).is_ok_and(|m| m.len() > 4 * 1024 * 1024) {
            continue;
        }
        let Ok(src) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Some(r)) = syntax_error_report(&src) else {
            continue;
        };
        reports.push(format!(
            "Syntax/paren error in {display}:{}:{}: {}.\n{}",
            r.line, r.col, r.message, r.snippet
        ));
        if reports.len() >= 3 {
            break;
        }
    }
    if reports.is_empty() {
        return None;
    }
    let context = format!(
        "{}\nFix parentheses before running tests.",
        reports.join("\n")
    );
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

fn is_clojure_syntax_file(path: &str) -> bool {
    [".clj", ".cljc", ".edn"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

/// Modified and untracked Clojure files of the git working tree containing `cwd` (display path
/// relative to `cwd` when possible). Outside git, files under `cwd` modified in the last 5 min.
fn dirty_clojure_files(cwd: &std::path::Path) -> Vec<(String, PathBuf)> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
    };
    let display = |p: &std::path::Path| {
        p.strip_prefix(cwd)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    };
    if let Some(top) = git(&["rev-parse", "--show-toplevel"])
        && let Some(status) = git(&["status", "--porcelain=v1", "-z", "-uall"])
    {
        let top = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim_end());
        let mut out = Vec::new();
        let entries: Vec<&[u8]> = status.stdout.split(|&b| b == 0).collect();
        let mut i = 0;
        while i < entries.len() {
            let rec = entries[i];
            i += 1;
            if rec.len() < 4 {
                continue;
            }
            let code = &rec[0..2];
            if code[0] == b'R' || code[0] == b'C' {
                i += 1;
            }
            if code.contains(&b'D') {
                continue;
            }
            let rel = String::from_utf8_lossy(&rec[3..]).into_owned();
            if is_clojure_syntax_file(&rel) {
                let abs = top.join(&rel);
                out.push((display(&abs), abs));
            }
        }
        return out;
    }
    let mut out = Vec::new();
    let since = std::time::SystemTime::now() - std::time::Duration::from_secs(300);
    let mut stack = vec![(cwd.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            visited += 1;
            if visited > 20_000 {
                return out;
            }
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || matches!(name.as_str(), "target" | "node_modules") {
                continue;
            }
            if p.is_dir() {
                if depth < 8 {
                    stack.push((p, depth + 1));
                }
            } else if is_clojure_syntax_file(&name)
                && e.metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t >= since)
            {
                out.push((display(&p), p));
            }
        }
    }
    out
}

fn detect_cold_clojure_test_replacement(command: &str) -> Option<String> {
    detect_in_script(command, 0)
}

fn detect_in_script(command: &str, depth: usize) -> Option<String> {
    if depth > 4 || command.contains("CLJEMBER_ALLOW_COLD_TEST=1") {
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
    split_shell_segments(&script)
        .iter()
        .find_map(|seg| detect_in_tokens(&shell_words(seg), depth))
}

fn is_env_assignment(tok: &str) -> bool {
    tok.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty()
            && !k.starts_with(|c: char| c.is_ascii_digit())
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Detect a cold runner in one simple command, unwrapping `timeout`, `env`, `time`, `nice`,
/// `nohup`, subshell parentheses, `eval "..."`, and `bash|sh -c "..."`.
fn detect_in_tokens(tokens: &[String], depth: usize) -> Option<String> {
    let tokens: Vec<String> = tokens
        .iter()
        .map(|t| {
            t.trim_start_matches(['(', '{'])
                .trim_end_matches([')', '}'])
        })
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    let base = |t: &str| t.rsplit('/').next().unwrap_or(t).to_string();
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if is_env_assignment(tok) {
            idx += 1;
            continue;
        }
        match base(tok).as_str() {
            "timeout" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    let opt = tokens[idx].as_str();
                    idx += if matches!(opt, "-s" | "-k" | "--signal" | "--kill-after") {
                        2
                    } else {
                        1
                    };
                }
                idx += 1; // duration
            }
            "env" => {
                idx += 1;
                while idx < tokens.len()
                    && (tokens[idx].starts_with('-') || is_env_assignment(&tokens[idx]))
                {
                    idx += if matches!(tokens[idx].as_str(), "-u" | "-C" | "--unset" | "--chdir") {
                        2
                    } else {
                        1
                    };
                }
            }
            "nice" => {
                idx += 1;
                if tokens.get(idx).is_some_and(|t| t == "-n") {
                    idx += 2;
                } else if tokens.get(idx).is_some_and(|t| t.starts_with('-')) {
                    idx += 1;
                }
            }
            "time" | "nohup" | "command" | "exec" | "builtin" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    idx += 1;
                }
            }
            "eval" => return detect_in_script(&tokens[idx + 1..].join(" "), depth + 1),
            "bash" | "sh" | "zsh" | "dash" => {
                let c = tokens[idx + 1..]
                    .iter()
                    .position(|t| t.starts_with('-') && !t.starts_with("--") && t.contains('c'))?;
                let script = tokens.get(idx + 1 + c + 1)?;
                return detect_in_script(script, depth + 1);
            }
            _ => break,
        }
    }
    let exe = base(tokens.get(idx)?);
    let args = &tokens[idx + 1..];
    match exe.as_str() {
        "clojure" | "clj" => detect_clojure_cli(args),
        "java" => detect_java_clojure_main(args),
        _ => None,
    }
}

fn eval_file_replacement(file: &str) -> String {
    format!("`cljember repl eval-code --code file://{file} --output table`")
}

/// `-i`/`--init` script argument.
fn init_file_arg(args: &[String]) -> Option<&str> {
    args.iter()
        .position(|a| a == "-i" || a == "--init")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn is_test_runner_arg(a: &str) -> bool {
    a.contains("kaocha.runner")
        || a.contains("cognitect.test-runner")
        || a.contains("clj-test-runner")
        || a.contains("test-runner")
}

fn detect_clojure_cli(args: &[String]) -> Option<String> {
    if args.iter().any(|a| {
        a.contains("nrepl.cmdline")
            || a == "-Spath"
            || a == "-Stree"
            || a == "-Sdescribe"
            || a == "-Sverbose"
    }) {
        return None;
    }
    if let Some(file) = init_file_arg(args) {
        return Some(eval_file_replacement(file));
    }
    if args.iter().any(|a| a == "-e" || a == "--eval") {
        return None;
    }
    let is_test_runner = args.iter().any(|a| {
        is_test_runner_arg(a)
            || a.starts_with("-X:test")
            || a.starts_with("-T:test")
            || (a.starts_with("-M:") && a.contains("test"))
    });
    is_test_runner.then(|| test_runner_replacement(args))
}

fn detect_java_clojure_main(args: &[String]) -> Option<String> {
    if !args.iter().any(|a| a == "clojure.main") || args.iter().any(|a| a.contains("nrepl")) {
        return None;
    }
    if args.iter().any(|a| is_test_runner_arg(a)) {
        return Some(test_runner_replacement(args));
    }
    if let Some(file) = init_file_arg(args) {
        return Some(eval_file_replacement(file));
    }
    if args.iter().any(|a| a == "-e" || a == "--eval") {
        return Some("`cljember repl eval-code --code '<expr>' --output table`".to_string());
    }
    let main_at = args.iter().position(|a| a == "clojure.main")?;
    args[main_at + 1..]
        .iter()
        .find(|a| a.ends_with(".clj") || a.ends_with(".cljc"))
        .map(|f| eval_file_replacement(f))
}

fn test_runner_replacement(args: &[String]) -> String {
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
        return format!(
            "`cljember test run-namespaces --namespaces {} --output table`",
            focus_ns.join(",")
        );
    }
    "`cljember test run-changed --output table` (default: topological reload + affected tests + clj-kondo; use it after every edit) or `cljember test run-namespaces --namespaces <ns> --output table` (specific test namespaces)"
        .to_string()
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
            '&' | '|' if !in_single && !in_double => {
                if chars.peek() == Some(&c) {
                    chars.next();
                }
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
