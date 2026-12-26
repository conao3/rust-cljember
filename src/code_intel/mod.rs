//! Pure-Rust `tree-sitter-clojure` code intelligence: rich definitions, `:require` alias tables,
//! a compact project map, and `code slice` (seed definitions + cross-file call graph + `:kw`
//! write/read/dispatch dataflow + line-numbered, windowed sources + related tests in one call).
//! JVM `:clj` reader-conditional branches are selected (CLJS-only code is pruned) exactly like
//! the namespace graph.

mod context;
mod keyword_flow;
mod scan;
mod slice;
mod syntax;

pub use context::{
    AGENT_WORKFLOW, DEFAULT_CONTEXT_MAX_CHARS, build_repo_context, hub_namespaces,
    render_repo_context,
};
pub use keyword_flow::{KeyFlow, KeyHit, KeyRole};
pub use scan::{FileIntel, ProjectIntel, RichDef, analyze_source, intel_paths, scan_project};
pub(crate) use slice::render_slice_text_within;
pub use slice::{
    DEFAULT_SLICE_DEPTH, DEFAULT_SLICE_MAX_BYTES, DEFAULT_SLICE_MAX_DEFS, DefSnippet, SliceNode,
    SliceOptions, SliceReport, code_slice, render_slice_text, slice_in,
};
pub use syntax::{
    DelimiterBalance, FailingTestSnippet, SyntaxErrorReport, delimiter_balance, failing_test_names,
    failing_test_snippets, syntax_diagnostics, syntax_error_report,
};

pub use crate::ns_graph::RequireSpec;
