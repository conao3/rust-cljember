use std::fs;
use std::io::{IsTerminal, Read};
use std::path::PathBuf;
use std::time::Instant;

use clap::{Args, Parser, Subcommand, ValueEnum};
use serde::Serialize;

use crate::code_intel::{
    DEFAULT_CONTEXT_MAX_CHARS, DEFAULT_SLICE_DEPTH, DEFAULT_SLICE_MAX_BYTES,
    DEFAULT_SLICE_MAX_DEFS, SliceOptions, build_repo_context, code_slice, render_slice_text_within,
};
use crate::daemon::{list_sessions, stop_session, warm_up};
use crate::deps_edn::{ProjectConfig, resolve_default_project_dir, resolve_project_config};
use crate::hooks::{claude_hooks_config, write_claude_settings};
pub use crate::hooks::{evaluate_post_edit_hook, evaluate_pre_bash_hook};
pub use crate::output::{OutputFormat, compact_ns_list, format_test_count};
use crate::output::{
    debug_log, debug_phase, print_error, print_eval, print_json, print_run_changed, render_rows,
    render_sessions, set_debug,
};
use crate::runner::{
    EvalOptions, RunChangedOptions, RunNamespacesOptions, TestScope, execute_eval,
    execute_run_changed, execute_run_namespaces, group_vars_by_ns, validate_namespace_list,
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

Output formats:
  json   Structured report with `SchemaVersion` (default); errors are a JSON object on stdout
  table  Column-aligned rows for reading in a terminal or agent transcript
  text   Minimal tab-separated rows for scripts

Exit codes:
  0    Success (all requested checks/evaluations passed)
  252  CLI syntax or argument validation error
  254  Target Clojure error (test failure, timeout, compile/eval error, lint error, or no slice match)
  255  Host or environment error (missing project manifest, unreachable endpoint, daemon spawn failure)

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
  cljember test run-changed --scope affected --aliases test,dev --output table
  cljember test run-changed --since origin/master --output table";

const RUN_NAMESPACES_AFTER_HELP: &str = "\
Examples:
  cljember test run-namespaces --namespaces my.app-test --output table
  cljember test run-namespaces --vars my.app-test/smoke-test --output table
  cljember test run-namespaces --all --exclude-namespaces my.slow-test --output table";

const EVAL_CODE_AFTER_HELP: &str = "\
Examples:
  cljember repl eval-code --code '(+ 1 2)' --output table
  cljember repl eval-code --ns my.app --code '(run-check)' --full-trace --output table
  cljember repl eval-code --code file:///dev/stdin --output json
  cljember repl eval-code --no-sync --code '(ns-publics (quote my.app))' --output table";

const WARM_UP_AFTER_HELP: &str = "\
Examples:
  cljember repl warm-up --context
  cljember repl warm-up --wait --aliases test,dev --output table";

const INIT_CONFIG_AFTER_HELP: &str = "\
Examples:
  cljember agent init-config --target claude --output table
  cljember agent init-config --target codex --output text
  cljember agent init-config --target claude --write --output table";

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
    /// Project root directory containing deps.edn, project.clj or bb.edn (walks up from `.` when omitted)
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

/// Output capture bound for test commands.
#[derive(Debug, Clone, Args)]
pub struct TestLimitArgs {
    /// Accepted for compatibility; test reports are bounded by `--max-bytes` only
    #[arg(long, default_value_t = 25, hide = true)]
    pub max_length: u64,

    /// Accepted for compatibility; test reports are bounded by `--max-bytes` only
    #[arg(long, default_value_t = 7, hide = true)]
    pub max_depth: u64,

    /// Maximum UTF-8 bytes captured per test namespace report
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

    /// Print resolved project, aliases, session port, and per-phase timings to stderr
    #[arg(
        long,
        global = true,
        default_value_t = false,
        overrides_with = "no_debug"
    )]
    pub debug: bool,

    /// Disable `--debug` diagnostics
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

    /// Also treat files changed since this git revision (branch, tag, or commit) as changed
    #[arg(long, conflicts_with = "paths")]
    pub since: Option<String>,

    /// Test namespaces to skip during verification (comma-separated or space-separated)
    #[arg(long, num_args = 1.., value_delimiter = ',')]
    pub exclude_namespaces: Vec<String>,

    /// Run `clj-kondo` on changed Clojure files when installed (default unless `.cljember.edn` sets `:lint false`)
    #[arg(long, default_value_t = false, overrides_with = "no_lint")]
    pub lint: bool,

    /// Skip `clj-kondo` linting
    #[arg(long, default_value_t = false, overrides_with = "lint")]
    pub no_lint: bool,

    #[command(flatten)]
    pub session: SessionConnectArgs,

    /// Per-namespace test execution and lint timeout in milliseconds
    #[arg(long, default_value_t = 60000)]
    pub timeout_ms: u64,

    #[command(flatten)]
    pub limits: TestLimitArgs,

    /// Which affected test namespaces to run (default `smart` unless `.cljember.edn` sets `:scope`)
    #[arg(long, value_enum)]
    pub scope: Option<ScopeArg>,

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
    pub limits: TestLimitArgs,

    /// Print full untrimmed stack traces instead of trimming to project frames
    #[arg(long, default_value_t = false)]
    pub full_trace: bool,
}

#[derive(Debug, Subcommand)]
pub enum ReplSubcommand {
    /// Evaluate Clojure code in the warm project nREPL with bounded output
    #[command(after_help = EVAL_CODE_AFTER_HELP)]
    EvalCode(EvalCodeArgs),
    /// List active managed nREPL sessions with their readiness
    ListSessions(ListSessionsArgs),
    /// Stop the managed background nREPL daemon for a project
    StopSession(StopSessionArgs),
    /// Start the managed nREPL daemon in the background and return immediately (SessionStart hook)
    #[command(after_help = WARM_UP_AFTER_HELP)]
    WarmUp(WarmUpArgs),
}

#[derive(Debug, Args)]
pub struct ListSessionsArgs {
    /// Add uptime, idle time, synced file count, runtime versions, and log path per session
    #[arg(long, default_value_t = false)]
    pub detail: bool,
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

    /// Clojure namespace in which to evaluate `--code` (defaults to `user`); an unloaded project
    /// namespace is required first
    #[arg(long)]
    pub ns: Option<String>,

    /// Evaluate without reloading changed namespaces first (keeps the REPL usable while an
    /// unrelated file fails to compile)
    #[arg(long, default_value_t = false)]
    pub no_sync: bool,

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

    /// Project root directory whose `.claude/settings.json` receives the hooks with `--write`
    #[arg(long, default_value = ".")]
    pub project_dir: PathBuf,

    /// Merge the Claude Code hooks into `<project-dir>/.claude/settings.json`, keeping existing keys
    #[arg(long, default_value_t = false)]
    pub write: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "PascalCase")]
struct SessionsReport {
    status: String,
    sessions: Vec<crate::daemon::ListedSession>,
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
    /// Settings file the hooks were merged into (`--write`).
    #[serde(skip_serializing_if = "Option::is_none")]
    settings_path: Option<String>,
    /// Whether `--write` changed the settings file (`false` when the hooks were already present).
    #[serde(skip_serializing_if = "Option::is_none")]
    settings_changed: Option<bool>,
}

/// Project config for tree-sitter code commands; falls back to `src`/`test` without a manifest.
fn code_config(
    project_dir: &std::path::Path,
    aliases: &[String],
) -> Result<ProjectConfig, (i32, String)> {
    if crate::deps_edn::project_manifest(project_dir).is_none() {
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

/// `Kind` of the JSON error envelope for an error exit code.
pub fn error_kind(code: i32) -> &'static str {
    if code == EXIT_SYNTAX {
        "syntax"
    } else {
        "host"
    }
}

pub fn run(cli: Cli) -> i32 {
    let output = cli.output;
    set_debug(cli.debug && !cli.no_debug);
    let t0 = Instant::now();
    let code = match dispatch(cli) {
        Ok(code) => code,
        Err((code, msg)) => {
            print_error(output, error_kind(code), code, &msg);
            code
        }
    };
    debug_phase("total", t0);
    debug_log(format!("exit code: {code}"));
    code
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
            ReplSubcommand::ListSessions(_) => return,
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
    debug_log(format!(
        "output format: {output:?}, strip ANSI: {strip_ansi}"
    ));
    match cli.command {
        TopCommand::Test { subcommand } => match subcommand {
            TestSubcommand::RunChanged(args) => {
                validate_namespace_list(&args.exclude_namespaces, "--exclude-namespaces")
                    .map_err(|e| (EXIT_SYNTAX, e))?;
                let report = execute_run_changed(&RunChangedOptions {
                    project_dir: args.project.project_dir,
                    explicit_paths: args.paths,
                    since: match args.since {
                        Some(r) if r.trim().is_empty() || r.starts_with('-') => {
                            return Err((
                                EXIT_SYNTAX,
                                format!("invalid --since revision `{r}`: expected a git branch, tag, or commit"),
                            ));
                        }
                        other => other,
                    },
                    explicit_aliases: args.project.aliases,
                    exclude_namespaces: args.exclude_namespaces,
                    run_lint: if args.no_lint {
                        Some(false)
                    } else if args.lint {
                        Some(true)
                    } else {
                        None
                    },
                    fresh_session: args.session.fresh_session && !args.session.no_fresh_session,
                    port_override: args.session.port,
                    idle_ttl_sec: args.session.idle_ttl_sec,
                    timeout_ms: args.timeout_ms,
                    max_length: args.limits.max_length,
                    max_depth: args.limits.max_depth,
                    max_bytes: args.limits.max_bytes,
                    scope: args.scope.map(|s| match s {
                        ScopeArg::Smart => TestScope::Smart,
                        ScopeArg::Affected => TestScope::Affected,
                        ScopeArg::Direct => TestScope::Direct,
                    }),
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
                    no_sync: args.no_sync,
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
            ReplSubcommand::ListSessions(args) => {
                let sessions = list_sessions(args.detail).map_err(|e| (EXIT_HOST_ERROR, e))?;
                match output {
                    OutputFormat::Json => {
                        print_json(&SessionsReport {
                            status: "OK".to_string(),
                            sessions,
                        });
                    }
                    OutputFormat::Table | OutputFormat::Text => {
                        print!("{}", render_sessions(&sessions, output, args.detail));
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
                    OutputFormat::Json => print_json(&report),
                    OutputFormat::Table | OutputFormat::Text => {
                        println!("STATUS: OK");
                        print!(
                            "{}",
                            render_rows(
                                &[vec!["Stopped".to_string(), report.stopped.to_string()]],
                                output
                            )
                        );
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
                    OutputFormat::Json => print_json(&report),
                    OutputFormat::Table | OutputFormat::Text => {
                        println!("STATUS: {}", report.status);
                        print!(
                            "{}",
                            render_rows(
                                &[vec![
                                    "WarmUp".to_string(),
                                    report.action.clone(),
                                    format!(
                                        "pid {}",
                                        report
                                            .pid
                                            .map(|p| p.to_string())
                                            .unwrap_or_else(|| "-".to_string())
                                    ),
                                    report
                                        .socket
                                        .as_ref()
                                        .map(|p| format!("socket {}", p.display()))
                                        .unwrap_or_else(|| format!("port {}", report.port)),
                                    format!("{} ms", report.elapsed_ms),
                                ]],
                                output
                            )
                        );
                        for w in &report.warnings {
                            println!("WARNING: {w}");
                        }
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
                    OutputFormat::Json => print_json(&report),
                    OutputFormat::Table | OutputFormat::Text => {
                        print!("{}", render_slice_text_within(&report, args.max_bytes))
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
                if args.write && args.target != AgentTarget::Claude {
                    return Err((
                        EXIT_SYNTAX,
                        "--write merges Claude Code hooks and requires --target claude".to_string(),
                    ));
                }
                let claude_hooks = (args.target == AgentTarget::Claude).then(claude_hooks_config);
                let (settings_path, settings_changed) = if args.write {
                    let (path, changed) = write_claude_settings(&args.project_dir)
                        .map_err(|e| (EXIT_HOST_ERROR, e))?;
                    (Some(path.to_string_lossy().into_owned()), Some(changed))
                } else {
                    (None, None)
                };
                let session_start_hook = claude_hooks.clone();

                let report = InitConfigReport {
                    status: "OK".to_string(),
                    target: target_name.to_string(),
                    recommended_file: rec_file.to_string(),
                    instructions,
                    claude_hooks,
                    session_start_hook,
                    settings_path,
                    settings_changed,
                };
                match output {
                    OutputFormat::Json => print_json(&report),
                    OutputFormat::Table | OutputFormat::Text => {
                        print!("{}", report.instructions);
                        match (&report.settings_path, &report.claude_hooks) {
                            (Some(path), _) => println!(
                                "\n# Claude Code hooks {} {path}",
                                if report.settings_changed == Some(true) {
                                    "merged into"
                                } else {
                                    "already present in"
                                }
                            ),
                            (None, Some(hook)) => println!(
                                "\n# Claude Code hooks (merge into .claude/settings.json, or pass --write)\n\n```json\n{}\n```",
                                serde_json::to_string_pretty(hook).unwrap()
                            ),
                            (None, None) => {}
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
    if crate::deps_edn::project_manifest(&args.project.project_dir).is_some() {
        match warm_up(
            &args.project.project_dir,
            cfg,
            args.idle_ttl_sec,
            args.wait,
            std::time::Duration::from_millis(args.timeout_ms),
        ) {
            Ok(r) => format!(
                "warm nREPL: {} ({})",
                r.action,
                r.socket
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| format!("port {}", r.port))
            ),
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
        "warm nREPL: skipped (no project manifest)".to_string()
    }
}
