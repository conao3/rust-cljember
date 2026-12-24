//! Host-side execution of the `test` and `repl eval-code` commands: changed-file sync, reload,
//! test runs, eval, linting, and output trimming.

mod eval;
mod lint;
mod reload;
mod sync;
mod test_exec;
mod trace;

pub use eval::{
    EvalOptions, EvalReport, MANUAL_RELOAD_WARNING, STALE_PROTOCOL_EVAL_WARNING,
    code_requests_manual_reload, execute_eval, unquote_clojure_string,
};
pub use lint::{LintFinding, LintResult, run_clj_kondo, run_clj_kondo_with_timeout};
pub use reload::{agent_version, ensure_agent, forward_closure};
pub use sync::{
    detect_git_changed_files, detect_git_changed_since, is_git_work_tree, normalize_explicit_paths,
};
pub use test_exec::{
    AUTO_RECYCLE_WARNING, RunChangedOptions, RunChangedReport, RunNamespacesOptions, TestNsResult,
    TestScope, execute_run_changed, execute_run_namespaces, group_vars_by_ns, is_symbol_like,
    is_valid_namespace_symbol, is_valid_resolvable_symbol, is_valid_var_symbol,
    partition_direct_tests, select_scoped_tests, test_wire_budget, validate_namespace_list,
};
pub use trace::{is_load_error_text, is_stale_protocol_error, strip_ansi, trim_stack_traces};
