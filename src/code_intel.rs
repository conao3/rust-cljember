//! Pure-Rust `tree-sitter-clojure` code intelligence: rich definitions, `:require` alias tables,
//! a compact project map, and `code slice` (seed definitions + cross-file call graph + `:kw`
//! write/read/dispatch dataflow + line-numbered, windowed sources + related tests in one
//! call). JVM `:clj`
//! reader-conditional branches are selected (CLJS-only code is pruned) exactly like the
//! namespace graph.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tree_sitter::{Node, Parser, Tree};

use crate::deps_edn::ProjectConfig;
pub use crate::ns_graph::RequireSpec;
use crate::ns_graph::{
    clj_forms, keyword_text, namespace_file_priority, node_text, normalize_ws, parse_libspec,
    symbol_text,
};

pub const DEFAULT_CONTEXT_MAX_CHARS: usize = 4000;

const DEF_KINDS: &[&str] = &[
    "defprotocol",
    "defmulti",
    "defmethod",
    "defrecord",
    "deftype",
    "defn",
    "defn-",
    "defmacro",
    "def",
    "defonce",
    "deftest",
    "defspec",
];

const MAX_CONTEXT_DETAILED_NS: usize = 45;

#[derive(Debug, Clone)]
pub struct RichDef {
    pub ns_name: String,
    pub rel_path: String,
    pub kind: String,
    pub name: String,
    pub dispatch: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: String,
    pub source: String,
    /// Methods declared by a `defprotocol`.
    pub protocol_methods: Vec<String>,
    /// For `defmethod`: namespace of the multimethod (resolved through the file's aliases).
    pub target_ns: Option<String>,
    /// Docstring of `defn`/`def`/`defmacro`/`defmulti`/`defprotocol` forms.
    pub doc: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FileIntel {
    pub rel_path: String,
    pub ns_name: String,
    pub line_count: usize,
    pub requires: Vec<RequireSpec>,
    /// alias -> namespace
    pub aliases: BTreeMap<String, String>,
    /// local name of an explicitly referred var -> (namespace, original name)
    pub refers: BTreeMap<String, (String, String)>,
    pub defs: Vec<RichDef>,
    /// Top-level `extend-type` / `extend-protocol` / `extend` forms (protocol implementations).
    pub impls: Vec<RichDef>,
    pub is_test: bool,
}

impl FileIntel {
    fn resolve_alias(&self, alias: &str) -> String {
        self.aliases
            .get(alias)
            .cloned()
            .unwrap_or_else(|| alias.to_string())
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProjectIntel {
    pub files: Vec<FileIntel>,
}

impl ProjectIntel {
    pub fn file_for_ns(&self, ns: &str) -> Option<&FileIntel> {
        self.files.iter().find(|f| f.ns_name == ns)
    }
}

fn new_parser() -> Result<Parser, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_clojure::LANGUAGE.into())
        .map_err(|e| format!("tree-sitter-clojure language error: {e}"))?;
    Ok(parser)
}

/// Directories scanned for code intelligence in classpath declaration order, plus `test` when present.
pub fn intel_paths(project_dir: &Path, cfg: &ProjectConfig) -> Vec<String> {
    let mut paths = Vec::new();
    let mut seen = BTreeSet::new();
    for p in &cfg.active_paths {
        if seen.insert(p.clone()) {
            paths.push(p.clone());
        }
    }
    if paths.is_empty() && project_dir.join("src").is_dir() && seen.insert("src".to_string()) {
        paths.push("src".to_string());
    }
    if project_dir.join("test").is_dir() && seen.insert("test".to_string()) {
        paths.push("test".to_string());
    }
    paths
}

fn collect_files(project_dir: &Path, cfg: &ProjectConfig) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    let mut seen = BTreeSet::new();
    for rel in intel_paths(project_dir, cfg) {
        let dir = project_dir.join(&rel);
        if dir.is_dir() {
            let mut sub = Vec::new();
            crate::ns_graph::collect_clj_files(&dir, &mut sub)?;
            sub.sort();
            for p in sub {
                if seen.insert(p.clone()) {
                    files.push(p);
                }
            }
        }
    }
    // `src/` first so a namespace duplicated under `resources/` (or elsewhere) never shadows it.
    files.sort_by_key(|p| path_rank(&rel_path_of(project_dir, p)));
    Ok(files)
}

/// Deduplicate `FileIntel` entries sharing the same `ns_name` using the shared JVM classpath rule
/// (`.clj` over `.cljc`, canonical resource path, then earliest classpath root in `roots`).
fn dedup_namespace_files(files: Vec<FileIntel>, roots: &[String]) -> Vec<FileIntel> {
    let mut best_by_ns: BTreeMap<String, usize> = BTreeMap::new();
    for (idx, f) in files.iter().enumerate() {
        match best_by_ns.get(&f.ns_name).copied() {
            None => {
                best_by_ns.insert(f.ns_name.clone(), idx);
            }
            Some(prev_idx) => {
                let prev = &files[prev_idx];
                if namespace_file_priority(&f.rel_path, &f.ns_name, roots)
                    < namespace_file_priority(&prev.rel_path, &prev.ns_name, roots)
                {
                    best_by_ns.insert(f.ns_name.clone(), idx);
                }
            }
        }
    }
    let winners: BTreeSet<usize> = best_by_ns.into_values().collect();
    files
        .into_iter()
        .enumerate()
        .filter_map(|(idx, f)| winners.contains(&idx).then_some(f))
        .collect()
}

/// Lookup preference of a project-relative path: `src/` < `test/` < everything else.
fn path_rank(rel: &str) -> u8 {
    match rel.split('/').next() {
        Some("src") => 0,
        Some("test") => 1,
        _ => 2,
    }
}

fn rel_path_of(project_dir: &Path, path: &Path) -> String {
    path.strip_prefix(project_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Parse and analyze `files` on a few threads (one parser each), largest files first so the
/// biggest file does not finish last. Output keeps the input path order, deduplicated by namespace.
fn parse_paths(
    project_dir: &Path,
    files: &[PathBuf],
    roots: &[String],
) -> Result<Vec<FileIntel>, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let mut order: Vec<(u64, usize)> = files
        .iter()
        .enumerate()
        .map(|(i, p)| (fs::metadata(p).map(|m| m.len()).unwrap_or(0), i))
        .collect();
    order.sort_by(|a, b| b.cmp(a));
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, 8)
        .min(files.len().max(1));
    let next = AtomicUsize::new(0);
    let results: Vec<Result<Vec<(usize, FileIntel)>, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<Vec<(usize, FileIntel)>, String> {
                    let mut parser = new_parser()?;
                    let mut out = Vec::new();
                    loop {
                        let k = next.fetch_add(1, Ordering::Relaxed);
                        let Some((_, idx)) = order.get(k) else {
                            break;
                        };
                        let path = &files[*idx];
                        let Ok(src) = fs::read_to_string(path) else {
                            continue;
                        };
                        let Some(tree) = parser.parse(&src, None) else {
                            continue;
                        };
                        let rel = rel_path_of(project_dir, path);
                        if let Some(intel) = analyze_tree(&rel, &src, &tree) {
                            out.push((*idx, intel));
                        }
                    }
                    Ok(out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("code intel worker panicked".to_string()))
            })
            .collect()
    });
    let mut all = Vec::new();
    for r in results {
        all.extend(r?);
    }
    all.sort_by_key(|(i, _)| *i);
    let parsed = all.into_iter().map(|(_, p)| p).collect();
    Ok(dedup_namespace_files(parsed, roots))
}

/// Scan every `.clj`/`.cljc` file with an `ns` form under the project's source/test paths.
pub fn scan_project(project_dir: &Path, cfg: &ProjectConfig) -> Result<ProjectIntel, String> {
    let roots = intel_paths(project_dir, cfg);
    Ok(ProjectIntel {
        files: parse_paths(project_dir, &collect_files(project_dir, cfg)?, &roots)?,
    })
}

/// Analyze one file's source (`rel_path` is reported verbatim). `None` without an `ns` form.
pub fn analyze_source(rel_path: &str, src: &str) -> Result<Option<FileIntel>, String> {
    let mut parser = new_parser()?;
    let tree = parser
        .parse(src, None)
        .ok_or_else(|| format!("failed to parse {rel_path}"))?;
    Ok(analyze_tree(rel_path, src, &tree))
}

fn head_short<'a>(items: &[Node<'a>], src: &'a str) -> Option<&'a str> {
    let head = symbol_text(*items.first()?, src)?;
    Some(head.rsplit('/').next().unwrap_or(head))
}

/// Split a symbol into `(namespace, name)`; `foo/bar` -> `(Some("foo"), "bar")`.
fn split_sym(s: &str) -> (Option<&str>, &str) {
    if s == "/" {
        return (None, s);
    }
    match s.find('/') {
        Some(i) if i > 0 && i + 1 < s.len() => (Some(&s[..i]), &s[i + 1..]),
        _ => (None, s),
    }
}

fn analyze_tree(rel_path: &str, src: &str, tree: &Tree) -> Option<FileIntel> {
    let root = tree.root_node();
    let top = clj_forms(root, src);
    let mut intel = FileIntel {
        rel_path: rel_path.to_string(),
        line_count: src.lines().count(),
        ..Default::default()
    };
    let mut found_ns = false;
    for form in &top {
        if form.kind() != "list_lit" {
            continue;
        }
        let items = clj_forms(*form, src);
        match head_short(&items, src) {
            Some("ns") if !found_ns => {
                if let Some(name) = items.get(1).and_then(|n| symbol_text(*n, src)) {
                    intel.ns_name = name.to_string();
                    for clause in &items[2..] {
                        extract_ns_clause(*clause, src, &mut intel);
                    }
                    found_ns = true;
                }
            }
            Some("require") | Some("use") => {
                let is_use = head_short(&items, src) == Some("use");
                let mut specs = Vec::new();
                for spec in &items[1..] {
                    parse_libspec(*spec, src, None, is_use, &mut specs);
                }
                for spec in specs {
                    add_require(&mut intel, spec);
                }
            }
            _ => {}
        }
    }
    if !found_ns {
        return None;
    }
    for form in &top {
        if let Some(def) = extract_def(*form, src, &intel) {
            if matches!(def.kind.as_str(), "deftest" | "defspec") {
                intel.is_test = true;
            }
            intel.defs.push(def);
        } else if let Some(imp) = extract_impl(*form, src, &intel) {
            intel.impls.push(imp);
        }
    }
    let in_test_dir = rel_path
        .split('/')
        .next()
        .is_some_and(|dir| dir.contains("test"));
    if in_test_dir || intel.ns_name.ends_with("-test") || intel.ns_name.ends_with("-tests") {
        intel.is_test = true;
    }
    Some(intel)
}

fn extract_ns_clause(clause: Node<'_>, src: &str, intel: &mut FileIntel) {
    if clause.kind() != "list_lit" {
        return;
    }
    let items = clj_forms(clause, src);
    let Some(first) = items.first() else {
        return;
    };
    let head = keyword_text(*first, src).or_else(|| symbol_text(*first, src));
    let is_use = match head {
        Some(":require") | Some("require") => false,
        Some(":use") | Some("use") => true,
        _ => return,
    };
    let mut specs = Vec::new();
    for spec in &items[1..] {
        parse_libspec(*spec, src, None, is_use, &mut specs);
    }
    for spec in specs {
        add_require(intel, spec);
    }
}

fn add_require(intel: &mut FileIntel, spec: RequireSpec) {
    if let Some(a) = &spec.alias {
        intel.aliases.insert(a.clone(), spec.ns.clone());
    }
    for ex in &spec.exclude {
        if intel.refers.get(ex).is_some_and(|(ns, _)| ns == &spec.ns) {
            intel.refers.remove(ex);
        }
    }
    for original in spec
        .refer
        .iter()
        .chain(spec.rename.keys().filter(|_| spec.refer_all))
    {
        if spec.exclude.contains(original) {
            continue;
        }
        let local = spec.rename.get(original).unwrap_or(original);
        intel
            .refers
            .insert(local.clone(), (spec.ns.clone(), original.clone()));
    }
    intel.requires.push(spec);
}

fn line_of(node: Node<'_>) -> usize {
    node.start_position().row + 1
}

fn end_line_of(node: Node<'_>) -> usize {
    node.end_position().row + 1
}

fn extract_def(form: Node<'_>, src: &str, intel: &FileIntel) -> Option<RichDef> {
    if form.kind() != "list_lit" {
        return None;
    }
    let items = clj_forms(form, src);
    let kind = head_short(&items, src)?;
    if !DEF_KINDS.contains(&kind) {
        return None;
    }
    let raw_name = symbol_text(*items.get(1)?, src)?;
    let mut def = RichDef {
        ns_name: intel.ns_name.clone(),
        rel_path: intel.rel_path.clone(),
        kind: kind.to_string(),
        name: raw_name.to_string(),
        dispatch: None,
        start_line: line_of(form),
        end_line: end_line_of(form),
        signature: String::new(),
        source: node_text(form, src).to_string(),
        protocol_methods: Vec::new(),
        target_ns: None,
        doc: None,
    };
    let rest = &items[2..];
    let doc_allowed = match kind {
        "def" | "defonce" => rest.len() >= 2,
        "defn" | "defn-" | "defmacro" | "defmulti" | "defprotocol" => true,
        _ => false,
    };
    if doc_allowed && let Some(d) = rest.first().filter(|n| n.kind() == "str_lit") {
        let raw = node_text(*d, src);
        def.doc = Some(raw.trim_matches('"').to_string());
    }
    match kind {
        "defn" | "defn-" | "defmacro" => {
            def.signature = fn_signature(rest, src);
        }
        "defprotocol" => {
            for it in rest {
                if it.kind() == "list_lit"
                    && let Some(m) = clj_forms(*it, src)
                        .first()
                        .and_then(|n| symbol_text(*n, src))
                {
                    def.protocol_methods.push(m.to_string());
                }
            }
            def.signature = format!("({})", def.protocol_methods.join(", "));
        }
        "defrecord" | "deftype" => {
            if let Some(v) = rest.iter().find(|n| n.kind() == "vec_lit") {
                def.signature = normalize_ws(node_text(*v, src));
            }
        }
        "defmethod" => {
            let (ns_part, name_part) = split_sym(raw_name);
            let (target_ns, target_name) = match ns_part {
                Some(a) => (intel.resolve_alias(a), name_part.to_string()),
                None => intel
                    .refers
                    .get(name_part)
                    .cloned()
                    .unwrap_or_else(|| (intel.ns_name.clone(), name_part.to_string())),
            };
            def.name = target_name;
            def.target_ns = Some(target_ns);
            if let Some(d) = rest.first() {
                let d = normalize_ws(node_text(*d, src));
                def.signature = d.clone();
                def.dispatch = Some(d);
            }
        }
        "defmulti" => {
            if let Some(d) = rest
                .iter()
                .find(|n| !matches!(n.kind(), "str_lit" | "map_lit"))
            {
                def.signature = truncate_chars(&normalize_ws(node_text(*d, src)), 60);
            }
        }
        _ => {}
    }
    Some(def)
}

/// `extend-type` / `extend-protocol` / `extend` form as a pseudo-definition named after its
/// first argument, with the protocols / types it mentions as the signature.
fn extract_impl(form: Node<'_>, src: &str, intel: &FileIntel) -> Option<RichDef> {
    if form.kind() != "list_lit" {
        return None;
    }
    let items = clj_forms(form, src);
    let kind = head_short(&items, src)?;
    if !matches!(kind, "extend-type" | "extend-protocol" | "extend") {
        return None;
    }
    let name = normalize_ws(node_text(*items.get(1)?, src));
    let others: Vec<&str> = items[2..]
        .iter()
        .filter_map(|n| symbol_text(*n, src))
        .collect();
    Some(RichDef {
        ns_name: intel.ns_name.clone(),
        rel_path: intel.rel_path.clone(),
        kind: kind.to_string(),
        name,
        dispatch: None,
        start_line: line_of(form),
        end_line: end_line_of(form),
        signature: others.join(" "),
        source: node_text(form, src).to_string(),
        protocol_methods: Vec::new(),
        target_ns: None,
        doc: None,
    })
}

fn fn_signature(rest: &[Node<'_>], src: &str) -> String {
    let body: Vec<&Node<'_>> = rest
        .iter()
        .skip_while(|n| matches!(n.kind(), "str_lit" | "map_lit"))
        .collect();
    let Some(first) = body.first() else {
        return String::new();
    };
    if first.kind() == "vec_lit" {
        return normalize_ws(node_text(**first, src));
    }
    let arities: Vec<String> = body
        .iter()
        .filter(|n| n.kind() == "list_lit")
        .filter_map(|n| {
            clj_forms(**n, src)
                .first()
                .filter(|v| v.kind() == "vec_lit")
                .map(|v| normalize_ws(node_text(*v, src)))
        })
        .collect();
    if arities.is_empty() {
        String::new()
    } else {
        format!("({})", arities.join(" "))
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------------------------
// 1. Repo context
// ---------------------------------------------------------------------------------------------

/// Up to 6 key public definitions of a namespace (documented and larger ones first), excluding
/// protocols and multimethods, which the summary line already lists.
fn key_public_defs(f: &FileIntel) -> Vec<&str> {
    let mut defs: Vec<&RichDef> = f
        .defs
        .iter()
        .filter(|d| {
            matches!(
                d.kind.as_str(),
                "defn" | "defmacro" | "defrecord" | "deftype" | "def" | "defonce"
            )
        })
        .collect();
    defs.sort_by(|a, b| {
        (b.doc.is_some(), b.end_line - b.start_line)
            .cmp(&(a.doc.is_some(), a.end_line - a.start_line))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    defs.into_iter().take(6).map(|d| d.name.as_str()).collect()
}

fn ns_summary_line(f: &FileIntel, test_ns: Option<&str>, with_top: bool) -> String {
    let mut line = format!("{} ({}, {}L)", f.ns_name, f.rel_path, f.line_count);
    if let Some(t) = test_ns {
        line.push_str(&format!(" [test: {t}]"));
    }
    let list = |kind: &str| -> Vec<String> {
        f.defs
            .iter()
            .filter(|d| d.kind == kind)
            .map(|d| d.name.clone())
            .collect()
    };
    let cap = |xs: Vec<String>| -> String {
        if xs.len() > 6 {
            format!("{}, +{}", xs[..6].join(", "), xs.len() - 6)
        } else {
            xs.join(", ")
        }
    };
    let mut parts = Vec::new();
    let protos = list("defprotocol");
    if !protos.is_empty() {
        parts.push(format!("protocols: {}", cap(protos)));
    }
    let multis = list("defmulti");
    if !multis.is_empty() {
        parts.push(format!("multimethods: {}", cap(multis)));
    }
    let n_defs = f.defs.iter().filter(|d| d.kind != "defmethod").count();
    let top = if with_top {
        key_public_defs(f)
    } else {
        Vec::new()
    };
    if top.is_empty() {
        parts.push(format!("defs: {n_defs}"));
    } else {
        parts.push(format!("defs: {n_defs} (top: {})", top.join(", ")));
    }
    line.push_str(" — ");
    line.push_str(&parts.join(" | "));
    line
}

/// The whole agent workflow (3 commands), shared by `agent init-config` and printed first in
/// `warm-up --context` so a long namespace list can never bury it.
pub const AGENT_WORKFLOW: &str = "\
cljember workflow (3 commands; use instead of rg/cat/sed/grep -n over .clj files and cold `clojure`/`java` JVM runs):
1. Explore (no JVM): `cljember code slice --query \"<terms>\" --output text` (call graph, `:kw` flow, line-numbered windowed defs & tests; for large files (>300 lines) or cross-file search; `--symbols 'ns/fn'` (single quotes) for a full body, `--ns <ns>` for a namespace; native `Read` is fine for small files)
2. Eval (warm REPL): `cljember repl eval-code --code '<expr>' --output table` (auto-reloads changed namespaces in topological order first; do NOT write `:reload` / `:reload-all`)
3. Verify (warm nREPL): `cljember test run-changed --output table` (default after every edit: topological reload + affected tests + clj-kondo) | `cljember test run-namespaces --namespaces <ns> [--vars <ns/test>] --output table` (specific tests)
Edit `.clj`/`.cljc` files with native `Edit`/`Write` (delimiters are checked automatically after every edit).
";

const CONTEXT_WORKFLOW: &str = AGENT_WORKFLOW;

/// Top-ranked primary `src/` namespaces that list their key public definitions.
const CONTEXT_TOP_DEF_NS: usize = 15;

/// Whether a project-relative path lies under the primary `src/` root (vendored/secondary roots
/// such as `inlined/`, `parser/`, `extract/`, `vendor/`, `resources/` do not).
fn is_primary_src(rel: &str) -> bool {
    rel.split('/').next() == Some("src")
}

/// Compact Clojure project map for `SessionStart` context injection (at most `max_chars`).
/// The rendered map is cached in the cljember runtime dir, keyed by every source file's path,
/// size, and mtime (plus aliases, paths, and `max_chars`), so unchanged trees skip parsing.
pub fn build_repo_context(
    project_dir: &Path,
    cfg: &ProjectConfig,
    max_chars: usize,
) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let roots = intel_paths(project_dir, cfg);
    let files = collect_files(project_dir, cfg)?;
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "v9|{max_chars}|{}|{}\n",
        cfg.aliases.join(","),
        roots.join(",")
    ));
    for f in &files {
        let meta = fs::metadata(f).ok();
        let mtime = meta
            .as_ref()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        hasher.update(format!(
            "{}|{}|{mtime}\n",
            f.to_string_lossy(),
            meta.map(|m| m.len()).unwrap_or(0)
        ));
    }
    let key: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let cache_path = crate::daemon::project_hash(project_dir)
        .ok()
        .zip(crate::daemon::runtime_dir().ok())
        .map(|((_, h), dir)| dir.join(format!("{h}.context.txt")));
    if let Some(cp) = &cache_path
        && let Ok(cached) = crate::daemon::read_to_string_nofollow(cp)
        && let Some(body) = cached.strip_prefix(&format!("{key}\n"))
    {
        return Ok(body.to_string());
    }
    let intel = ProjectIntel {
        files: parse_paths(project_dir, &files, &roots)?,
    };
    let out = render_repo_context(project_dir, cfg, &intel, max_chars);
    if let Some(cp) = &cache_path {
        let _ = crate::daemon::atomic_write_private(cp, format!("{key}\n{out}").as_bytes());
    }
    Ok(out)
}

pub fn render_repo_context(
    project_dir: &Path,
    cfg: &ProjectConfig,
    intel: &ProjectIntel,
    max_chars: usize,
) -> String {
    let project_name = fs::canonicalize(project_dir)
        .ok()
        .and_then(|p| p.file_name().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| project_dir.to_string_lossy().into_owned());
    let aliases = if cfg.aliases.is_empty() {
        "none".to_string()
    } else {
        cfg.aliases
            .iter()
            .map(|a| format!(":{}", a.trim_start_matches(':')))
            .collect::<Vec<_>>()
            .join(",")
    };
    let all_ns: BTreeSet<&str> = intel.files.iter().map(|f| f.ns_name.as_str()).collect();
    let mut src_files: Vec<&FileIntel> = intel.files.iter().filter(|f| !f.is_test).collect();
    // Stable sort: within one namespace, `src/` paths come first and win the dedup.
    src_files.sort_by(|a, b| {
        a.ns_name
            .cmp(&b.ns_name)
            .then_with(|| path_rank(&a.rel_path).cmp(&path_rank(&b.rel_path)))
    });
    src_files.dedup_by(|a, b| a.ns_name == b.ns_name);
    let n_test = intel.files.iter().filter(|f| f.is_test).count();
    let n_defs: usize = src_files.iter().map(|f| f.defs.len()).sum();

    let mut dependents: BTreeMap<&str, usize> = BTreeMap::new();
    for f in &intel.files {
        for r in &f.requires {
            if !r.alias_only && r.ns != f.ns_name && all_ns.contains(r.ns.as_str()) {
                *dependents.entry(r.ns.as_str()).or_default() += 1;
            }
        }
    }

    let header = format!(
        "cljember project map ({project_name} | aliases: {aliases} | paths: {})\n{} src ns ({} defs), {} test ns. Format (primary src/ hubs first): ns (file, lines) [test: ns] — protocols | multimethods | defs (top: key defs)\n",
        intel_paths(project_dir, cfg).join(","),
        src_files.len(),
        n_defs,
        n_test
    );

    let test_ns_of = |f: &FileIntel| {
        [
            format!("{}-test", f.ns_name),
            format!("{}-tests", f.ns_name),
        ]
        .into_iter()
        .find(|t| all_ns.contains(t.as_str()))
    };
    let lines: Vec<(String, &FileIntel)> = src_files
        .iter()
        .map(|f| (ns_summary_line(f, test_ns_of(f).as_deref(), false), *f))
        .collect();

    let fixed = header.chars().count() + CONTEXT_WORKFLOW.chars().count();
    let budget = max_chars.saturating_sub(fixed);

    // Primary `src/` roots first, then hub score: dependents dominate, size and
    // protocols/multimethods break ties (a tiny protocol file never outranks a core hub).
    let mut ranked: Vec<usize> = (0..lines.len()).collect();
    let score = |f: &FileIntel| -> (bool, usize) {
        let poly = f
            .defs
            .iter()
            .filter(|d| matches!(d.kind.as_str(), "defprotocol" | "defmulti"))
            .count();
        let deps = dependents.get(f.ns_name.as_str()).copied().unwrap_or(0);
        (
            is_primary_src(&f.rel_path),
            deps * 4 + f.line_count / 120 + poly * 2,
        )
    };
    ranked.sort_by(|a, b| {
        score(lines[*b].1)
            .cmp(&score(lines[*a].1))
            .then_with(|| lines[*a].1.ns_name.cmp(&lines[*b].1.ns_name))
    });
    let total: usize = lines.iter().map(|(l, _)| l.chars().count() + 1).sum();
    let all_fit = lines.len() <= MAX_CONTEXT_DETAILED_NS && total <= budget;
    let reserve = if all_fit { 0 } else { 240.min(budget / 3) };
    let mut used = 0;
    let mut top_extra = 0;
    let mut chosen: Vec<(usize, String)> = Vec::new();
    for (rank, idx) in ranked.iter().copied().enumerate() {
        if chosen.len() >= MAX_CONTEXT_DETAILED_NS {
            break;
        }
        let f = lines[idx].1;
        let mut line = lines[idx].0.clone();
        if rank < CONTEXT_TOP_DEF_NS && is_primary_src(&f.rel_path) {
            let with_top = ns_summary_line(f, test_ns_of(f).as_deref(), true);
            let extra = with_top.chars().count() - line.chars().count();
            // Never let `top:` lists push a namespace out of a map that fits without them.
            let fits = if all_fit {
                total + top_extra + extra <= budget
            } else {
                used + with_top.chars().count() + 1 + reserve <= budget
            };
            if fits {
                top_extra += extra;
                line = with_top;
            }
        }
        let len = line.chars().count() + 1;
        if used + len + reserve > budget {
            continue;
        }
        used += len;
        chosen.push((idx, line));
    }
    let mut body = String::new();
    for (_, line) in &chosen {
        body.push_str(line);
        body.push('\n');
    }
    let chosen_idx: BTreeSet<usize> = chosen.iter().map(|(i, _)| *i).collect();
    let rest: Vec<&str> = ranked
        .iter()
        .filter(|i| !chosen_idx.contains(i))
        .map(|i| lines[*i].1.ns_name.as_str())
        .collect();
    if !rest.is_empty() {
        let mut summary = format!("+{} more src ns: ", rest.len());
        let limit = budget.saturating_sub(used).max(40);
        for (i, ns) in rest.iter().enumerate() {
            let piece = if i == 0 {
                ns.to_string()
            } else {
                format!(", {ns}")
            };
            if summary.chars().count() + piece.chars().count() + 2 > limit {
                summary.push_str(", …");
                break;
            }
            summary.push_str(&piece);
        }
        body.push_str(&summary);
        body.push('\n');
    }
    let mut out = format!("{CONTEXT_WORKFLOW}{header}{body}");
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Shared definition lookup and symbol resolution
// ---------------------------------------------------------------------------------------------

struct DefTarget {
    ns: Option<String>,
    name: String,
    dispatch: Option<String>,
}

fn parse_def_target(raw: &str) -> DefTarget {
    let raw = raw.trim();
    let (head, dispatch) = match raw.char_indices().find(|(i, c)| *c == ':' && *i > 0) {
        Some((i, _)) => (&raw[..i], Some(raw[i + 1..].to_string())),
        None => (raw, None),
    };
    let (ns, name) = split_sym(head);
    DefTarget {
        ns: ns.map(str::to_string),
        name: name.to_string(),
        dispatch: dispatch.filter(|d| !d.is_empty()),
    }
}

fn dispatch_matches(want: &str, have: &str) -> bool {
    let w = normalize_ws(want);
    w == have || w.trim_start_matches(':') == have.trim_start_matches(':')
}

fn def_label(d: &RichDef) -> String {
    let ns = d.target_ns.as_deref().unwrap_or(&d.ns_name);
    match &d.dispatch {
        Some(disp) => format!("{ns}/{} {disp}", d.name),
        None => format!("{ns}/{}", d.name),
    }
}

fn match_primary_defs<'a>(
    intel: &'a ProjectIntel,
    symbols: &[String],
) -> (Vec<(String, &'a RichDef)>, Vec<String>) {
    let mut seen: BTreeSet<(String, usize)> = BTreeSet::new();
    let mut matched: Vec<(String, &RichDef)> = Vec::new();
    let mut not_found = Vec::new();
    for raw in symbols.iter().filter(|s| !s.trim().is_empty()) {
        let t = parse_def_target(raw);
        let mut hits: Vec<&RichDef> = intel
            .files
            .iter()
            .flat_map(|f| f.defs.iter())
            .filter(|d| def_matches_target(d, &t, true))
            .collect();
        hits.sort_by(|a, b| {
            let rank = |d: &RichDef| usize::from(d.kind == "defmethod");
            rank(a)
                .cmp(&rank(b))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.start_line.cmp(&b.start_line))
        });
        if hits.is_empty() {
            not_found.push(raw.trim().to_string());
        }
        for d in hits {
            if seen.insert((d.rel_path.clone(), d.start_line)) {
                matched.push((raw.trim().to_string(), d));
            }
        }
    }
    (matched, not_found)
}

fn def_matches_target(d: &RichDef, t: &DefTarget, protocol_methods: bool) -> bool {
    let ns_ok = |ns: &str| t.ns.as_deref().is_none_or(|want| want == ns);
    if protocol_methods && d.kind == "defprotocol" && d.protocol_methods.contains(&t.name) {
        return t.dispatch.is_none() && ns_ok(&d.ns_name);
    }
    if d.name != t.name {
        return false;
    }
    if d.kind == "defmethod" {
        let ns = d.target_ns.as_deref().unwrap_or(&d.ns_name);
        let disp_ok = match (&t.dispatch, &d.dispatch) {
            (Some(w), Some(h)) => dispatch_matches(w, h),
            (Some(_), None) => false,
            (None, _) => true,
        };
        return disp_ok && (ns_ok(ns) || ns_ok(&d.ns_name));
    }
    t.dispatch.is_none() && ns_ok(&d.ns_name)
}

/// Symbols (`sym_lit` text) referenced in a form, in source order. Strings, comments,
/// keywords, quoted forms, metadata, and CLJS-only reader-conditional branches are skipped.
fn collect_symbols<'a>(node: Node<'a>, src: &'a str, out: &mut Vec<&'a str>) {
    match node.kind() {
        "sym_lit" => {
            if let Some(s) = symbol_text(node, src) {
                out.push(s);
            }
        }
        "str_lit" | "num_lit" | "char_lit" | "nil_lit" | "bool_lit" | "regex_lit" | "comment"
        | "dis_expr" | "kwd_lit" | "quoting_lit" => {}
        _ => {
            for c in clj_forms(node, src) {
                collect_symbols(c, src, out);
            }
        }
    }
}

const LET_LIKE: &[&str] = &[
    "let",
    "loop",
    "for",
    "doseq",
    "when-let",
    "if-let",
    "when-some",
    "if-some",
    "when-first",
    "with-open",
    "dotimes",
    "with-local-vars",
];
const FN_LIKE: &[&str] = &[
    "fn",
    "fn*",
    "defn",
    "defn-",
    "defmacro",
    "defmethod",
    "letfn",
];

fn insert_unqualified_local<'a>(sym: &'a str, out: &mut BTreeSet<&'a str>) {
    if sym != "&" && !sym.contains('/') {
        out.insert(sym);
    }
}

/// Extract unqualified local symbols bound by a Clojure destructuring pattern (`sym`, sequential
/// `[a & rest :as all]`, or associative `{a :k, :keys [x ns/y :z], :syms [...], :strs [...],
/// :as m, :or {x (default-fn)}}`), deliberately skipping `:or` value expressions and map lookup keys.
fn collect_pattern_bindings<'a>(pat: Node<'a>, src: &'a str, out: &mut BTreeSet<&'a str>) {
    match pat.kind() {
        "sym_lit" => {
            if let Some(sym) = symbol_text(pat, src) {
                insert_unqualified_local(sym, out);
            }
        }
        "vec_lit" => {
            let items = clj_forms(pat, src);
            let mut i = 0;
            while i < items.len() {
                if keyword_text(items[i], src) == Some(":as") {
                    if let Some(alias) = items.get(i + 1)
                        && alias.kind() == "sym_lit"
                        && let Some(sym) = symbol_text(*alias, src)
                    {
                        insert_unqualified_local(sym, out);
                    }
                    i += 2;
                    continue;
                }
                if items[i].kind() == "sym_lit" && symbol_text(items[i], src) == Some("&") {
                    i += 1;
                    continue;
                }
                collect_pattern_bindings(items[i], src, out);
                i += 1;
            }
        }
        "map_lit" => {
            let items = clj_forms(pat, src);
            for pair in items.chunks(2) {
                let [k, v] = pair else {
                    continue;
                };
                if let Some(kt) = keyword_text(*k, src) {
                    let (_, kname) = split_sym(kt.trim_start_matches(':'));
                    match kname {
                        "or" => {}
                        "as" => {
                            if v.kind() == "sym_lit"
                                && let Some(sym) = symbol_text(*v, src)
                            {
                                insert_unqualified_local(sym, out);
                            }
                        }
                        "keys" | "syms" | "strs" if v.kind() == "vec_lit" => {
                            for elem in clj_forms(*v, src) {
                                if elem.kind() == "sym_lit"
                                    && let Some(s) = symbol_text(elem, src)
                                {
                                    let (_, local) = split_sym(s);
                                    if !local.is_empty() {
                                        out.insert(local);
                                    }
                                } else if let Some(kw) = keyword_text(elem, src) {
                                    let (_, local) = split_sym(kw.trim_start_matches(':'));
                                    if !local.is_empty() {
                                        out.insert(local);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                } else {
                    collect_pattern_bindings(*k, src, out);
                }
            }
        }
        _ => {}
    }
}

fn collect_let_vec_bindings<'a>(vec_node: Node<'a>, src: &'a str, out: &mut BTreeSet<&'a str>) {
    for (i, item) in clj_forms(vec_node, src).into_iter().enumerate() {
        if i % 2 == 0 {
            collect_pattern_bindings(item, src, out);
        }
    }
}

fn collect_for_vec_bindings<'a>(vec_node: Node<'a>, src: &'a str, out: &mut BTreeSet<&'a str>) {
    let items = clj_forms(vec_node, src);
    let mut i = 0;
    while i + 1 < items.len() {
        match keyword_text(items[i], src) {
            Some(":let") => {
                if items[i + 1].kind() == "vec_lit" {
                    collect_let_vec_bindings(items[i + 1], src, out);
                }
            }
            Some(_) => {}
            None => collect_pattern_bindings(items[i], src, out),
        }
        i += 2;
    }
}

fn collect_fn_tail_bindings<'a>(tail: &[Node<'a>], src: &'a str, out: &mut BTreeSet<&'a str>) {
    let body: Vec<Node<'a>> = tail
        .iter()
        .copied()
        .skip_while(|n| matches!(n.kind(), "str_lit" | "map_lit"))
        .collect();
    let Some(first) = body.first() else {
        return;
    };
    if first.kind() == "vec_lit" {
        collect_pattern_bindings(*first, src, out);
        return;
    }
    for arity in body {
        if arity.kind() == "list_lit"
            && let Some(pv) = clj_forms(arity, src)
                .first()
                .copied()
                .filter(|v| v.kind() == "vec_lit")
        {
            collect_pattern_bindings(pv, src, out);
        }
    }
}

/// Unqualified symbols bound anywhere in a form: fn parameters (incl. destructuring),
/// `let`-like binding patterns, and `for`/`doseq` `:let` bindings.
fn collect_bound_symbols<'a>(node: Node<'a>, src: &'a str, out: &mut BTreeSet<&'a str>) {
    if matches!(node.kind(), "list_lit" | "anon_fn_lit") {
        let items = clj_forms(node, src);
        match head_short(&items, src) {
            Some("for" | "doseq") => {
                if let Some(v) = items.get(1).filter(|v| v.kind() == "vec_lit") {
                    collect_for_vec_bindings(*v, src, out);
                }
            }
            Some(h) if LET_LIKE.contains(&h) => {
                if let Some(v) = items.get(1).filter(|v| v.kind() == "vec_lit") {
                    collect_let_vec_bindings(*v, src, out);
                }
            }
            Some("letfn") => {
                if let Some(fns_vec) = items.get(1).filter(|v| v.kind() == "vec_lit") {
                    for fn_spec in clj_forms(*fns_vec, src) {
                        if fn_spec.kind() == "list_lit" {
                            let fitems = clj_forms(fn_spec, src);
                            if let Some(fname) = fitems.first() {
                                collect_pattern_bindings(*fname, src, out);
                            }
                            if fitems.len() > 1 {
                                collect_fn_tail_bindings(&fitems[1..], src, out);
                            }
                        }
                    }
                }
            }
            Some(h) if FN_LIKE.contains(&h) => {
                let start = match h {
                    "defn" | "defn-" | "defmacro" => 2,
                    "defmethod" => 3,
                    "fn" | "fn*" => {
                        if let Some(name_node) = items.get(1).filter(|n| n.kind() == "sym_lit") {
                            collect_pattern_bindings(*name_node, src, out);
                            2
                        } else {
                            1
                        }
                    }
                    _ => 1,
                };
                if start < items.len() {
                    collect_fn_tail_bindings(&items[start..], src, out);
                }
            }
            Some("as->" | "catch") => {
                if let Some(sym_node) = items.get(2).filter(|n| n.kind() == "sym_lit") {
                    collect_pattern_bindings(*sym_node, src, out);
                }
            }
            _ => {}
        }
    }
    if matches!(
        node.kind(),
        "str_lit" | "comment" | "dis_expr" | "kwd_lit" | "quoting_lit" | "sym_lit"
    ) {
        return;
    }
    for c in clj_forms(node, src) {
        collect_bound_symbols(c, src, out);
    }
}

/// Distinct symbols referenced by a definition's source (re-parsed in isolation), excluding
/// unqualified locals (parameters and `let`-style bindings) that would shadow vars.
fn def_symbols(parser: &mut Parser, source: &str) -> Vec<String> {
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut syms = Vec::new();
    collect_symbols(tree.root_node(), source, &mut syms);
    let mut bound = BTreeSet::new();
    collect_bound_symbols(tree.root_node(), source, &mut bound);
    bound.remove("&");
    let mut seen = BTreeSet::new();
    syms.into_iter()
        .filter(|s| !bound.contains(s))
        .filter(|s| seen.insert(*s))
        .map(str::to_string)
        .collect()
}

fn is_core_ns(ns: &str) -> bool {
    ["clojure.", "cljs.", "java.", "javax."]
        .iter()
        .any(|p| ns.starts_with(p))
        || ns == "clojure"
}

/// Candidate `(namespace, name)` targets of a symbol as written in `file`.
fn symbol_candidates(file: &FileIntel, sym: &str) -> Vec<(String, String)> {
    let (ns_part, name) = split_sym(sym);
    if name.is_empty() || name.starts_with('.') || name.ends_with('.') {
        return Vec::new();
    }
    match ns_part {
        Some(a) => vec![(file.resolve_alias(a), name.to_string())],
        None => {
            if let Some(target) = file.refers.get(name) {
                return vec![target.clone()];
            }
            let mut out = vec![(file.ns_name.clone(), name.to_string())];
            out.extend(
                file.requires
                    .iter()
                    .filter(|spec| {
                        spec.refer_all
                            && !spec.exclude.contains(name)
                            && !spec.rename.contains_key(name)
                    })
                    .map(|spec| (spec.ns.clone(), name.to_string())),
            );
            out
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 2. Code slice: seed definitions + cross-file call graph + related tests in one call
// ---------------------------------------------------------------------------------------------

pub const DEFAULT_SLICE_DEPTH: usize = 1;
pub const DEFAULT_SLICE_MAX_DEFS: usize = 10;
pub const DEFAULT_SLICE_MAX_BYTES: usize = 10 * 1024;
const MAX_SLICE_DEPTH: usize = 2;
/// Call-graph nodes listed for a namespace-only (`--ns`) slice.
const SLICE_NS_GRAPH_LIMIT: usize = 40;
/// `calls:` / `called-by:` entries listed per call-graph node.
const SLICE_EDGE_LIMIT: usize = 12;
const MAX_RELATED_TESTS: usize = 3;
const RELATED_TEST_MAX_BYTES: usize = 3072;
const SUBSTANTIVE_KINDS: &[&str] = &[
    "defn",
    "defn-",
    "defmacro",
    "defmethod",
    "defmulti",
    "defprotocol",
    "deftype",
    "defrecord",
];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SliceNode {
    pub namespace: String,
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<String>,
    pub params: String,
    pub file: String,
    pub start_line: usize,
    pub end_line: usize,
    pub score: i64,
    pub callees: Vec<String>,
    pub callers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DefSnippet {
    pub namespace: String,
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<String>,
    pub file: String,
    pub start_line: usize,
    pub end_line: usize,
    /// `seed`, `callee` (1-hop, or 2-hop with `--depth 2`), or `test`.
    pub relation: String,
    /// Cut at the byte budget.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Large definition shown as its header plus windows around query/call-graph hits.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub windowed: bool,
    /// Source lines prefixed with `L<line>: ` (omitted ranges as `;; ...` markers).
    pub source: String,
}

/// Keyword dataflow of one `:kw` query token (top write/dispatch/read hits).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct KeyFlow {
    pub key: String,
    pub write_count: usize,
    pub read_count: usize,
    pub dispatch_count: usize,
    pub other_count: usize,
    pub hits: Vec<KeyHit>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SliceReport {
    /// `OK`, or `NOT_FOUND` when nothing matched.
    pub status: String,
    pub query: String,
    pub terms: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub symbols: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ns: Option<String>,
    pub total_matched: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub keyword_flow: Vec<KeyFlow>,
    pub graph: Vec<SliceNode>,
    pub defs: Vec<DefSnippet>,
    pub tests: Vec<DefSnippet>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_found: Vec<String>,
    /// `--symbols` without an exact match, resolved by name/namespace similarity.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fuzzy: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct SliceOptions {
    pub query: Option<String>,
    pub symbols: Vec<String>,
    pub ns_prefix: Option<String>,
    pub depth: usize,
    pub max_defs: usize,
    pub max_bytes: usize,
    pub with_tests: bool,
}

/// One zero-JVM exploration call: seed definitions chosen by `--query`, `--symbols`, and/or
/// `--ns`, their cross-file callers/callees, exact sources, and related `deftest`s.
pub fn code_slice(
    project_dir: &Path,
    cfg: &ProjectConfig,
    opts: &SliceOptions,
) -> Result<SliceReport, String> {
    let intel = scan_project(project_dir, cfg)?;
    slice_in(&intel, opts)
}

/// Lowercase query terms (split on whitespace/commas, leading `:` stripped) and whether each
/// was written as a keyword.
fn query_terms(q: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for raw in q.split(|c: char| c.is_whitespace() || c == ',') {
        let kw = raw.starts_with(':');
        let t = raw.trim_start_matches(':').to_lowercase();
        if t.is_empty() {
            continue;
        }
        match out.iter_mut().find(|(x, _)| *x == t) {
            Some(e) => e.1 |= kw,
            None => out.push((t, kw)),
        }
    }
    out
}

fn def_id(d: &RichDef) -> (&str, usize) {
    (d.rel_path.as_str(), d.start_line)
}

fn is_test_kind(d: &RichDef) -> bool {
    matches!(d.kind.as_str(), "deftest" | "defspec")
}

/// `ns/name`, `ns/multi :dispatch` for `defmethod`, `ns:(extend-type T)` for protocol impls.
fn node_label(d: &RichDef) -> String {
    if d.kind.starts_with("extend") {
        return format!("{}:({} {})", d.ns_name, d.kind, d.name);
    }
    def_label(d)
}

/// Relevance of a non-test definition: exact name > name substring > namespace > docstring >
/// body hits, plus a bonus per distinct matched term; tiny `def` constants are halved.
fn score_def(d: &RichDef, terms: &[(String, bool)]) -> Option<i64> {
    let name = d.name.to_lowercase();
    let ns = d.target_ns.as_deref().unwrap_or(&d.ns_name).to_lowercase();
    let doc = d.doc.as_deref().map(str::to_lowercase).unwrap_or_default();
    let body = d.source.to_lowercase();
    let mut score = 0i64;
    let mut matched = 0i64;
    for (t, kw) in terms {
        let mut s = if name == *t {
            100
        } else if name.contains(t.as_str()) {
            40
        } else if ns.contains(t.as_str()) {
            15
        } else {
            0
        };
        if doc.contains(t.as_str()) {
            s += 10;
        }
        let hits = body.matches(t.as_str()).count() as i64;
        if hits > 0 {
            s += 4 + hits.min(6);
            if *kw && body.contains(&format!(":{t}")) {
                s += 10;
            }
        }
        if s > 0 {
            matched += 1;
            score += s;
        }
    }
    if matched == 0 {
        return None;
    }
    score += (matched - 1) * 30;
    if SUBSTANTIVE_KINDS.contains(&d.kind.as_str()) {
        score += 8;
    } else if d.end_line - d.start_line < 2 {
        score /= 2;
    }
    Some(score.max(1))
}

/// Take up to `max` seeds by score; when several files have strong hits (>= 1/4 of the best
/// score), one file may fill at most `ceil(max / 2)` slots before other strong hits are taken.
fn pick_diverse<'a>(scored: &[(&'a RichDef, i64)], max: usize) -> Vec<(&'a RichDef, i64)> {
    let Some(top) = scored.first().map(|(_, s)| *s) else {
        return Vec::new();
    };
    let strong = |s: i64| s * 4 >= top;
    let strong_files: BTreeSet<&str> = scored
        .iter()
        .filter(|(_, s)| strong(*s))
        .map(|(d, _)| d.rel_path.as_str())
        .collect();
    let cap = if strong_files.len() > 1 {
        max.div_ceil(2).max(1)
    } else {
        max
    };
    let mut per_file: BTreeMap<&str, usize> = BTreeMap::new();
    let mut picked: Vec<usize> = Vec::new();
    for (i, (d, s)) in scored.iter().enumerate() {
        if picked.len() >= max || !strong(*s) {
            break;
        }
        let n = per_file.entry(d.rel_path.as_str()).or_default();
        if *n < cap {
            *n += 1;
            picked.push(i);
        }
    }
    // Backfill from files still under the cap first; exceed the cap only when nothing else is left.
    for under_cap_only in [true, false] {
        for (i, (d, _)) in scored.iter().enumerate() {
            if picked.len() >= max {
                break;
            }
            if picked.contains(&i) {
                continue;
            }
            let n = per_file.entry(d.rel_path.as_str()).or_default();
            if under_cap_only && *n >= cap {
                continue;
            }
            *n += 1;
            picked.push(i);
        }
    }
    picked.sort_unstable();
    picked.into_iter().map(|i| scored[i]).collect()
}

/// Symbol resolution over the scanned project: `(ns, name)` -> callable definition.
struct Linker<'a> {
    file_by_path: BTreeMap<&'a str, &'a FileIntel>,
    index: BTreeMap<(String, String), &'a RichDef>,
    parser: Parser,
    symbols: BTreeMap<(&'a str, usize), Vec<String>>,
}

impl<'a> Linker<'a> {
    fn new(intel: &'a ProjectIntel) -> Result<Self, String> {
        let mut index: BTreeMap<(String, String), &RichDef> = BTreeMap::new();
        for f in intel.files.iter().filter(|f| !is_core_ns(&f.ns_name)) {
            for d in &f.defs {
                if d.kind == "defmethod" || is_test_kind(d) {
                    continue;
                }
                index
                    .entry((f.ns_name.clone(), d.name.clone()))
                    .or_insert(d);
                for m in &d.protocol_methods {
                    index.entry((f.ns_name.clone(), m.clone())).or_insert(d);
                }
            }
        }
        Ok(Self {
            file_by_path: intel
                .files
                .iter()
                .map(|f| (f.rel_path.as_str(), f))
                .collect(),
            index,
            parser: new_parser()?,
            symbols: BTreeMap::new(),
        })
    }

    fn symbols_of(&mut self, d: &'a RichDef) -> Vec<String> {
        if let Some(s) = self.symbols.get(&def_id(d)) {
            return s.clone();
        }
        let s = def_symbols(&mut self.parser, &d.source);
        self.symbols.insert(def_id(d), s.clone());
        s
    }

    /// Every non-core `(ns, name)` a definition's symbols may refer to.
    fn referenced_keys(&mut self, d: &'a RichDef) -> BTreeSet<(String, String)> {
        let Some(file) = self.file_by_path.get(d.rel_path.as_str()).copied() else {
            return BTreeSet::new();
        };
        self.symbols_of(d)
            .iter()
            .flat_map(|s| symbol_candidates(file, s))
            .filter(|(ns, _)| !is_core_ns(ns))
            .collect()
    }

    /// `(line, role)` of every occurrence of `key` in `d` (absolute line numbers).
    fn key_hits(&mut self, d: &'a RichDef, key: &KeySpec) -> Vec<(usize, KeyRole)> {
        let Some(file) = self.file_by_path.get(d.rel_path.as_str()).copied() else {
            return Vec::new();
        };
        let src = d.source.as_str();
        let Some(tree) = self.parser.parse(src, None) else {
            return Vec::new();
        };
        let mut walker = KeyWalker {
            src,
            intel: file,
            key,
            hits: Vec::new(),
        };
        for form in clj_forms(tree.root_node(), src) {
            walker.visit(form, Ctx::Normal, &mut Vec::new());
        }
        let mut seen = BTreeSet::new();
        walker
            .hits
            .into_iter()
            .filter(|h| seen.insert(*h))
            .map(|(l, r)| (d.start_line + l - 1, r))
            .collect()
    }

    /// Project definitions called by `d` (1 hop), in source order.
    fn callees(&mut self, d: &'a RichDef) -> Vec<&'a RichDef> {
        let Some(file) = self.file_by_path.get(d.rel_path.as_str()).copied() else {
            return Vec::new();
        };
        let mut seen = BTreeSet::from([def_id(d)]);
        let mut out = Vec::new();
        for sym in self.symbols_of(d) {
            let callee = symbol_candidates(file, &sym)
                .into_iter()
                .filter(|(ns, _)| !is_core_ns(ns))
                .find_map(|key| self.index.get(&key).copied());
            if let Some(c) = callee
                && seen.insert(def_id(c))
            {
                out.push(c);
            }
        }
        out
    }
}

/// `(ns, name)` keys under which other code refers to `d` (protocol methods included).
fn target_keys(d: &RichDef) -> Vec<(String, String)> {
    let ns = d.target_ns.clone().unwrap_or_else(|| d.ns_name.clone());
    let mut keys = vec![(ns, d.name.clone())];
    keys.extend(
        d.protocol_methods
            .iter()
            .map(|m| (d.ns_name.clone(), m.clone())),
    );
    keys
}

/// Source spellings to check before parsing potential references.
fn reference_spellings<'a>(
    file: &'a FileIntel,
    keys: &'a BTreeSet<(String, String)>,
) -> BTreeSet<&'a str> {
    let mut names: BTreeSet<_> = keys.iter().map(|(_, name)| name.as_str()).collect();
    names.extend(
        file.refers
            .iter()
            .filter(|(_, target)| keys.contains(*target))
            .map(|(local, _)| local.as_str()),
    );
    names
}

/// Non-test callers of each node across all files: alias/`:refer`-resolved call sites,
/// `defmethod`s of a `defmulti`, and `defrecord`/`deftype`/`extend-*` protocol impls.
fn slice_callers<'a>(
    intel: &'a ProjectIntel,
    nodes: &[&'a RichDef],
    linker: &mut Linker<'a>,
) -> Vec<Vec<String>> {
    let keys: Vec<Vec<(String, String)>> = nodes.iter().map(|d| target_keys(d)).collect();
    let all_keys = keys.iter().flatten().cloned().collect();
    let mut out = vec![Vec::new(); nodes.len()];
    for f in intel.files.iter().filter(|f| !f.is_test) {
        let names = reference_spellings(f, &all_keys);
        for c in f.defs.iter().chain(f.impls.iter()) {
            if is_test_kind(c) || !names.iter().any(|name| c.source.contains(name)) {
                continue;
            }
            let refs = linker.referenced_keys(c);
            for (i, node) in nodes.iter().enumerate() {
                if def_id(node) == def_id(c) || !keys[i].iter().any(|k| refs.contains(k)) {
                    continue;
                }
                let label = node_label(c);
                if !out[i].contains(&label) {
                    out[i].push(label);
                }
            }
        }
    }
    out
}

fn cap_edges(mut xs: Vec<String>) -> Vec<String> {
    if xs.len() > SLICE_EDGE_LIMIT {
        let more = xs.len() - SLICE_EDGE_LIMIT;
        xs.truncate(SLICE_EDGE_LIMIT);
        xs.push(format!("+{more} more"));
    }
    xs
}

/// Seeds of a namespace-only slice: substantive, documented, larger definitions first.
fn ns_seed_rank(d: &RichDef) -> i64 {
    let substantive = i64::from(SUBSTANTIVE_KINDS.contains(&d.kind.as_str()) && d.kind != "defn-");
    let lines = (d.end_line - d.start_line + 1).min(60) as i64;
    substantive * 100 + i64::from(d.doc.is_some()) * 30 + lines
}

/// Lines of a data `def` shown in a multi-definition slice.
const DATA_DEF_MAX_LINES: usize = 15;
/// Function definitions longer than this are windowed in a multi-definition slice.
const WINDOW_MIN_LINES: usize = 75;
const WINDOW_HEADER_LINES: usize = 15;
const WINDOW_RADIUS: usize = 10;
/// Byte cap of one windowed definition.
const WINDOWED_DEF_MAX_BYTES: usize = 3500;

/// How a definition body is rendered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BodyMode {
    /// Every line (up to the byte cap).
    Full,
    /// Data `def`s capped to 15 lines; functions over 75 lines reduced to their header plus
    /// `±10`-line windows around lines matching a needle.
    Windowed,
}

fn numbered(n: usize, line: &str) -> String {
    format!("L{n}: {line}\n")
}

/// Render `d`'s source with `L<line>: ` prefixes; `(text, cut_at_budget, windowed)`.
fn render_body(
    d: &RichDef,
    mode: BodyMode,
    needles: &[Vec<String>],
    cap: usize,
) -> (String, bool, bool) {
    let lines: Vec<&str> = d.source.lines().collect();
    let n = lines.len();
    let label = format!(
        "{}/{}",
        d.target_ns.as_deref().unwrap_or(&d.ns_name),
        d.name
    );
    let full_hint = format!("pass --symbols {label} for full body");
    let mut out = String::new();
    let push_capped = |out: &mut String, text: String, reserve: usize, cap: usize| -> bool {
        if out.len() + text.len() + reserve > cap {
            return false;
        }
        out.push_str(&text);
        true
    };
    if mode == BodyMode::Windowed
        && matches!(d.kind.as_str(), "def" | "defonce")
        && n > DATA_DEF_MAX_LINES
    {
        for (i, l) in lines.iter().take(DATA_DEF_MAX_LINES).enumerate() {
            if !push_capped(&mut out, numbered(d.start_line + i, l), 96, cap) {
                break;
            }
        }
        out.push_str(&format!(
            ";; ... [L{}-L{}, {n} lines total; {full_hint}]",
            d.start_line, d.end_line
        ));
        return (out, false, true);
    }
    if mode == BodyMode::Windowed && n > WINDOW_MIN_LINES {
        let cap = cap.min(WINDOWED_DEF_MAX_BYTES);
        let lower: Vec<String> = lines.iter().map(|l| l.to_lowercase()).collect();
        // Windows around the first needle tier with hits (query terms, then graph names).
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for tier in needles {
            for (i, l) in lower.iter().enumerate().skip(WINDOW_HEADER_LINES) {
                if !tier.iter().any(|nd| l.contains(nd.as_str())) {
                    continue;
                }
                let (a, b) = (
                    i.saturating_sub(WINDOW_RADIUS).max(WINDOW_HEADER_LINES),
                    (i + WINDOW_RADIUS).min(n - 1),
                );
                match ranges.last_mut() {
                    Some(last) if a <= last.1 + 2 => last.1 = last.1.max(b),
                    _ => ranges.push((a, b)),
                }
            }
            if !ranges.is_empty() {
                break;
            }
        }
        let mut shown_to = 0usize; // exclusive index of the last emitted line
        let mut full = true;
        for (i, l) in lines.iter().take(WINDOW_HEADER_LINES).enumerate() {
            if !push_capped(&mut out, numbered(d.start_line + i, l), 128, cap) {
                full = false;
                break;
            }
            shown_to = i + 1;
        }
        'windows: for (a, b) in ranges {
            if !full {
                break;
            }
            // Never mark a single omitted line: show it instead.
            let a = if a <= shown_to + 1 { shown_to } else { a };
            if a > shown_to {
                let marker = format!(
                    ";; ... [L{}-L{} omitted]\n",
                    d.start_line + shown_to,
                    d.start_line + a - 1
                );
                if !push_capped(&mut out, marker, 128, cap) {
                    break;
                }
            }
            for (i, l) in lines.iter().enumerate().take(b + 1).skip(a.max(shown_to)) {
                if !push_capped(&mut out, numbered(d.start_line + i, l), 128, cap) {
                    break 'windows;
                }
                shown_to = i + 1;
            }
        }
        if shown_to < n {
            out.push_str(&format!(
                ";; ... [L{}-L{} omitted; {n} lines total; {full_hint}]",
                d.start_line + shown_to,
                d.end_line
            ));
        }
        return (out, false, true);
    }
    for (i, l) in lines.iter().enumerate() {
        if !push_capped(&mut out, numbered(d.start_line + i, l), 96, cap) {
            out.push_str(&format!(
                ";; ... [truncated at L{}, full L{}-L{}; {full_hint}]",
                d.start_line + i,
                d.start_line,
                d.end_line
            ));
            return (out, true, false);
        }
    }
    (out, false, false)
}

fn snippet(
    d: &RichDef,
    relation: &str,
    mode: BodyMode,
    needles: &[Vec<String>],
    cap: usize,
) -> DefSnippet {
    let (source, truncated, windowed) = render_body(d, mode, needles, cap);
    DefSnippet {
        namespace: d.target_ns.clone().unwrap_or_else(|| d.ns_name.clone()),
        name: d.name.clone(),
        kind: d.kind.clone(),
        dispatch: d.dispatch.clone(),
        file: d.rel_path.clone(),
        start_line: d.start_line,
        end_line: d.end_line,
        relation: relation.to_string(),
        truncated,
        windowed,
        source,
    }
}

/// Definitions resembling an unmatched `--symbols` entry: in its namespace, names (or
/// docstrings) containing the name, else (for namespaces with at most 12 definitions) the
/// namespace's top definitions; otherwise project-wide name substring matches.
fn fuzzy_defs<'a>(intel: &'a ProjectIntel, raw: &str) -> Vec<&'a RichDef> {
    const MAX_FUZZY: usize = 6;
    let t = parse_def_target(raw);
    let want = t.name.to_lowercase();
    let name_hit =
        |d: &RichDef| !is_test_kind(d) && !want.is_empty() && d.name.to_lowercase().contains(&want);
    let rank = |a: &&RichDef, b: &&RichDef| {
        ns_seed_rank(b)
            .cmp(&ns_seed_rank(a))
            .then_with(|| a.start_line.cmp(&b.start_line))
    };
    if let Some(ns) = &t.ns
        && let Some(f) = intel.file_for_ns(ns)
    {
        let mut hits: Vec<&RichDef> = f
            .defs
            .iter()
            .filter(|d| {
                name_hit(d)
                    || (!is_test_kind(d)
                        && d.doc
                            .as_deref()
                            .is_some_and(|doc| doc.to_lowercase().contains(&want)))
            })
            .collect();
        if hits.is_empty() && f.defs.len() <= 12 {
            hits = f.defs.iter().filter(|d| !is_test_kind(d)).collect();
        }
        hits.sort_by(rank);
        hits.truncate(MAX_FUZZY);
        if !hits.is_empty() {
            return hits;
        }
    }
    if want.len() < 3 {
        return Vec::new();
    }
    let mut hits: Vec<&RichDef> = intel
        .files
        .iter()
        .filter(|f| !f.is_test)
        .flat_map(|f| f.defs.iter())
        .filter(|d| name_hit(d))
        .collect();
    hits.sort_by(|a, b| {
        path_rank(&a.rel_path)
            .cmp(&path_rank(&b.rel_path))
            .then_with(|| a.name.len().cmp(&b.name.len()))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    hits.truncate(MAX_FUZZY);
    hits
}

/// `:kw` tokens of a query as key specs (deduplicated by display form).
fn query_keys(q: &str) -> Vec<(KeySpec, String)> {
    let mut out: Vec<(KeySpec, String)> = Vec::new();
    for raw in q.split(|c: char| c.is_whitespace() || c == ',') {
        if raw.len() < 2 || !raw.starts_with(':') {
            continue;
        }
        if let Ok((spec, display)) = normalize_key(raw)
            && !out.iter().any(|(_, d)| *d == display)
        {
            out.push((spec, display));
        }
    }
    out
}

/// Hits shown per `## Keyword Flow` section (all keys together).
const KEY_FLOW_MAX_HITS: usize = 12;

/// Keyword flow of every `:kw` query token over in-scope non-test definitions, plus the
/// definitions that write or dispatch on any of the keys (score boost).
fn keyword_flows<'a>(
    intel: &'a ProjectIntel,
    linker: &mut Linker<'a>,
    keys: &[(KeySpec, String)],
    in_scope: &dyn Fn(&str) -> bool,
) -> (Vec<KeyFlow>, BTreeSet<(&'a str, usize)>) {
    let mut boost = BTreeSet::new();
    let mut flows = Vec::new();
    if keys.is_empty() {
        return (flows, boost);
    }
    let per_key = (KEY_FLOW_MAX_HITS / keys.len()).max(4);
    for (key, display) in keys {
        let mut all: Vec<(KeyRole, KeyHit)> = Vec::new();
        for f in intel
            .files
            .iter()
            .filter(|f| !f.is_test && in_scope(&f.ns_name))
        {
            for d in f.defs.iter().chain(f.impls.iter()) {
                if is_test_kind(d) || !d.source.contains(key.name.as_str()) {
                    continue;
                }
                let hits = linker.key_hits(d, key);
                if hits
                    .iter()
                    .any(|(_, r)| matches!(r, KeyRole::Write | KeyRole::Dispatch))
                {
                    boost.insert(def_id(d));
                }
                let lines: Vec<&str> = d.source.lines().collect();
                let def_name = match &d.dispatch {
                    Some(disp) => format!("{} {disp}", d.name),
                    None if d.kind.starts_with("extend") => format!("({} {})", d.kind, d.name),
                    None => d.name.clone(),
                };
                for (line, role) in hits {
                    let text = lines
                        .get(line - d.start_line)
                        .map(|l| l.trim())
                        .unwrap_or("");
                    all.push((
                        role,
                        KeyHit {
                            namespace: d.target_ns.clone().unwrap_or_else(|| d.ns_name.clone()),
                            def_name: def_name.clone(),
                            file: d.rel_path.clone(),
                            line,
                            role: role.as_str().to_string(),
                            snippet: truncate_chars(text, 120),
                            def_start_line: d.start_line,
                            def_end_line: d.end_line,
                        },
                    ));
                }
            }
        }
        let count = |r: KeyRole| all.iter().filter(|(x, _)| *x == r).count();
        let mut flow = KeyFlow {
            key: display.clone(),
            write_count: count(KeyRole::Write),
            read_count: count(KeyRole::Read),
            dispatch_count: count(KeyRole::Dispatch),
            other_count: count(KeyRole::Other),
            hits: Vec::new(),
        };
        let prio = |r: KeyRole| match r {
            KeyRole::Write => 0,
            KeyRole::Dispatch => 1,
            KeyRole::Read => 2,
            KeyRole::Other => 3,
        };
        all.sort_by(|(ra, a), (rb, b)| {
            prio(*ra)
                .cmp(&prio(*rb))
                .then_with(|| path_rank(&a.file).cmp(&path_rank(&b.file)))
                .then_with(|| a.file.cmp(&b.file))
                .then_with(|| a.line.cmp(&b.line))
        });
        flow.hits = all
            .into_iter()
            .filter(|(r, _)| *r != KeyRole::Other)
            .take(per_key)
            .map(|(_, h)| h)
            .collect();
        flows.push(flow);
    }
    (flows, boost)
}

fn snippet_header(s: &DefSnippet) -> String {
    let label = match &s.dispatch {
        Some(disp) => format!("{}/{} {disp}", s.namespace, s.name),
        None => format!("{}/{}", s.namespace, s.name),
    };
    let rel = if s.relation == "seed" || s.relation == "test" {
        String::new()
    } else {
        format!(" [{}]", s.relation)
    };
    format!(
        ";; {label} ({}:L{}-L{}) {}{rel}",
        s.file, s.start_line, s.end_line, s.kind
    )
}

fn graph_line(n: &SliceNode) -> String {
    let label = match &n.dispatch {
        Some(disp) => format!("{}/{} {disp}", n.namespace, n.name),
        None => format!("{}/{}", n.namespace, n.name),
    };
    let params = if n.params.is_empty() || n.kind == "defmethod" {
        n.kind.clone()
    } else if matches!(n.kind.as_str(), "defn" | "defn-") {
        truncate_chars(&n.params, 80)
    } else {
        format!("{} {}", n.kind, truncate_chars(&n.params, 80))
    };
    let list = |xs: &[String]| {
        if xs.is_empty() {
            "-".to_string()
        } else {
            xs.join(", ")
        }
    };
    format!(
        "{label} ({}:L{}-L{}) {params} | calls: {} | called-by: {}",
        n.file,
        n.start_line,
        n.end_line,
        list(&n.callees),
        list(&n.callers)
    )
}

/// Score bonus of definitions that write or dispatch on a `:kw` query key.
const KEY_WRITE_BOOST: i64 = 25;

pub fn slice_in(intel: &ProjectIntel, opts: &SliceOptions) -> Result<SliceReport, String> {
    let terms = opts.query.as_deref().map(query_terms).unwrap_or_default();
    let keys = opts.query.as_deref().map(query_keys).unwrap_or_default();
    let symbols: Vec<String> = opts
        .symbols
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let ns_prefix = opts
        .ns_prefix
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty());
    if terms.is_empty() && symbols.is_empty() && ns_prefix.is_none() {
        return Err("one of --query, --symbols, or --ns is required".to_string());
    }
    let max_defs = opts.max_defs.max(1);
    let depth = opts.depth.min(MAX_SLICE_DEPTH);
    let in_scope = |ns: &str| ns_prefix.is_none_or(|p| ns.starts_with(p));
    let mut linker = Linker::new(intel)?;
    let (keyword_flow, key_boost) = keyword_flows(intel, &mut linker, &keys, &in_scope);
    let mut seen: BTreeSet<(&str, usize)> = BTreeSet::new();
    let mut seeds: Vec<(&RichDef, i64)> = Vec::new();
    let mut not_found = Vec::new();
    let mut fuzzy = Vec::new();
    let mut total_matched = 0;
    // Bodies are emitted in this order (graph order differs only for `--ns` alone).
    let body_seeds: Vec<&RichDef>;

    if !symbols.is_empty() {
        let (matched, nf) = match_primary_defs(intel, &symbols);
        for (_, d) in matched {
            if in_scope(d.target_ns.as_deref().unwrap_or(&d.ns_name)) && seen.insert(def_id(d)) {
                seeds.push((d, 0));
            }
        }
        for raw in nf {
            let hits: Vec<&RichDef> = fuzzy_defs(intel, &raw)
                .into_iter()
                .filter(|d| in_scope(d.target_ns.as_deref().unwrap_or(&d.ns_name)))
                .collect();
            if hits.is_empty() {
                not_found.push(raw);
                continue;
            }
            fuzzy.push(format!(
                "{raw} -> {}",
                hits.iter()
                    .map(|d| def_label(d))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            for d in hits {
                if seen.insert(def_id(d)) {
                    seeds.push((d, 0));
                }
            }
        }
        total_matched += seeds.len();
    }
    if !terms.is_empty() {
        let mut scored: Vec<(&RichDef, i64)> = intel
            .files
            .iter()
            .filter(|f| !f.is_test && in_scope(&f.ns_name))
            .flat_map(|f| f.defs.iter())
            .filter(|d| !is_test_kind(d) && !seen.contains(&def_id(d)))
            .filter_map(|d| {
                score_def(d, &terms).map(|s| {
                    let boost = if key_boost.contains(&def_id(d)) {
                        KEY_WRITE_BOOST
                    } else {
                        0
                    };
                    (d, s + boost)
                })
            })
            .collect();
        scored.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| path_rank(&a.0.rel_path).cmp(&path_rank(&b.0.rel_path)))
                .then_with(|| a.0.rel_path.cmp(&b.0.rel_path))
                .then_with(|| a.0.start_line.cmp(&b.0.start_line))
        });
        total_matched += scored.len();
        let room = max_defs.saturating_sub(seeds.len());
        for (d, s) in pick_diverse(&scored, room) {
            seen.insert(def_id(d));
            seeds.push((d, s));
        }
    }
    if terms.is_empty() && symbols.is_empty() {
        let in_ns: Vec<&FileIntel> = intel
            .files
            .iter()
            .filter(|f| in_scope(&f.ns_name))
            .collect();
        let prefer_src = in_ns.iter().any(|f| !f.is_test);
        let mut ns_seen = BTreeSet::new();
        let mut defs: Vec<&RichDef> = in_ns
            .into_iter()
            .filter(|f| !(prefer_src && f.is_test) && ns_seen.insert(f.ns_name.as_str()))
            .flat_map(|f| f.defs.iter())
            .collect();
        total_matched = defs.len();
        defs.sort_by(|a, b| {
            ns_seed_rank(b)
                .cmp(&ns_seed_rank(a))
                .then_with(|| a.rel_path.cmp(&b.rel_path))
                .then_with(|| a.start_line.cmp(&b.start_line))
        });
        defs.truncate(SLICE_NS_GRAPH_LIMIT);
        body_seeds = defs.iter().take(max_defs).copied().collect();
        seeds = defs.iter().map(|d| (*d, ns_seed_rank(d))).collect();
        seeds.sort_by(|a, b| {
            a.0.rel_path
                .cmp(&b.0.rel_path)
                .then_with(|| a.0.start_line.cmp(&b.0.start_line))
        });
    } else {
        body_seeds = seeds.iter().map(|(d, _)| *d).take(max_defs).collect();
    }

    let nodes: Vec<&RichDef> = seeds.iter().map(|(d, _)| *d).collect();
    let callers = slice_callers(intel, &nodes, &mut linker);
    let mut graph = Vec::new();
    for ((d, score), callers) in seeds.iter().zip(callers) {
        let callees = linker
            .callees(d)
            .into_iter()
            .map(node_label)
            .collect::<Vec<_>>();
        graph.push(SliceNode {
            namespace: d.target_ns.clone().unwrap_or_else(|| d.ns_name.clone()),
            name: d.name.clone(),
            kind: d.kind.clone(),
            dispatch: d.dispatch.clone(),
            params: d.signature.clone(),
            file: d.rel_path.clone(),
            start_line: d.start_line,
            end_line: d.end_line,
            score: *score,
            callees: cap_edges(callees),
            callers: cap_edges(callers),
        });
    }

    // The call graph may use at most a third of the budget: drop the lowest-scored nodes.
    let mut truncated = total_matched > graph.len();
    let graph_cap = opts.max_bytes / 3;
    let mut graph_bytes: usize = graph.iter().map(|n| graph_line(n).len() + 1).sum();
    while graph_bytes > graph_cap && graph.len() > 1 {
        let Some((i, _)) = graph
            .iter()
            .enumerate()
            .min_by_key(|(i, n)| (n.score, usize::MAX - i))
        else {
            break;
        };
        graph_bytes -= graph_line(&graph[i]).len() + 1;
        graph.remove(i);
        truncated = true;
    }
    let flow_bytes: usize = keyword_flow
        .iter()
        .map(|f| {
            64 + f
                .hits
                .iter()
                .map(|h| key_flow_line(h).len() + 1)
                .sum::<usize>()
        })
        .sum();
    // Byte budget: call graph and keyword flow first, a reserve for related tests, definitions
    // in between.
    let mut remaining = opts.max_bytes.saturating_sub(graph_bytes + flow_bytes + 64);
    let mut test_candidates: Vec<&RichDef> = Vec::new();
    if opts.with_tests && !graph.is_empty() {
        let seed_keys: BTreeSet<(String, String)> =
            nodes.iter().flat_map(|d| target_keys(d)).collect();
        let seed_ns: BTreeSet<&str> = seed_keys.iter().map(|(ns, _)| ns.as_str()).collect();
        let mut candidates: Vec<(u8, usize, &RichDef)> = Vec::new();
        for f in intel.files.iter().filter(|f| f.is_test) {
            let counterpart = seed_ns
                .iter()
                .any(|ns| f.ns_name == format!("{ns}-test") || f.ns_name == format!("{ns}-tests"));
            let names = reference_spellings(f, &seed_keys);
            for d in f.defs.iter().filter(|d| is_test_kind(d)) {
                let mentions = names.iter().any(|name| d.source.contains(name));
                let refs = mentions && {
                    let keys = linker.referenced_keys(d);
                    seed_keys.iter().any(|k| keys.contains(k))
                };
                let named = !refs
                    && terms
                        .iter()
                        .any(|(t, _)| t.len() >= 3 && d.name.to_lowercase().contains(t.as_str()));
                if refs || named {
                    let rank = u8::from(!refs) * 2 + u8::from(!counterpart);
                    candidates.push((rank, d.source.len(), d));
                }
            }
        }
        candidates.sort_by(|a, b| {
            (a.0, a.1, &a.2.rel_path, a.2.start_line).cmp(&(
                b.0,
                b.1,
                &b.2.rel_path,
                b.2.start_line,
            ))
        });
        test_candidates = candidates
            .into_iter()
            .take(MAX_RELATED_TESTS)
            .map(|(_, _, d)| d)
            .collect();
    }
    // Reserve what the related tests actually need (at most a quarter of the budget).
    let test_reserve = test_candidates
        .iter()
        .map(|d| {
            node_label(d).len()
                + d.rel_path.len()
                + 48
                + render_body(d, BodyMode::Windowed, &[], RELATED_TEST_MAX_BYTES)
                    .0
                    .len()
        })
        .sum::<usize>()
        .min(remaining / 4);
    remaining = remaining.saturating_sub(test_reserve);
    let per_def_cap = (opts.max_bytes / 3).max(2048);
    // 1-2 explicit definitions without a query print in full; larger slices are windowed so
    // one monolith never starves the other matches.
    let seed_mode = if terms.is_empty() && body_seeds.len() <= 2 {
        BodyMode::Full
    } else {
        BodyMode::Windowed
    };
    let needles: Vec<Vec<String>> = vec![
        terms
            .iter()
            .filter(|(t, _)| t.len() >= 2)
            .map(|(t, _)| t.clone())
            .collect(),
        nodes
            .iter()
            .map(|d| d.name.to_lowercase())
            .filter(|n| n.len() >= 3)
            .collect(),
    ];

    let mut bodies: Vec<(&RichDef, &str)> = body_seeds.iter().map(|d| (*d, "seed")).collect();
    let mut body_seen: BTreeSet<(&str, usize)> = body_seeds.iter().map(|d| def_id(d)).collect();
    let mut frontier = body_seeds.clone();
    for hop in 0..depth {
        let mut next = Vec::new();
        for d in &frontier {
            for c in linker.callees(d) {
                if next.len() >= max_defs {
                    break;
                }
                if body_seen.insert(def_id(c)) {
                    next.push(c);
                }
            }
        }
        let relation = if hop == 0 { "callee" } else { "callee-2" };
        bodies.extend(next.iter().map(|d| (*d, relation)));
        frontier = next;
    }
    let overhead_of = |d: &RichDef| node_label(d).len() + d.rel_path.len() + 48;
    // Windowed seeds share the budget fairly (water-filling): small definitions take what they
    // need and large ones split the rest, so every seed fits instead of the first few.
    let seed_level = if seed_mode == BodyMode::Windowed {
        let demands: Vec<usize> = body_seeds
            .iter()
            .map(|d| {
                render_body(d, BodyMode::Windowed, &needles, per_def_cap)
                    .0
                    .len()
            })
            .collect();
        let overheads: usize = body_seeds.iter().map(|d| overhead_of(d)).sum();
        water_level(&demands, remaining.saturating_sub(overheads))
    } else {
        usize::MAX
    };
    let mut defs = Vec::new();
    for (d, relation) in bodies {
        let overhead = overhead_of(d);
        if remaining < overhead + 160 {
            truncated = true;
            continue;
        }
        let avail = remaining - overhead;
        let (mode, cap) = match (relation, seed_mode) {
            ("seed", BodyMode::Full) => (BodyMode::Full, avail),
            ("seed", BodyMode::Windowed) => (
                BodyMode::Windowed,
                seed_level.max(256).min(per_def_cap).min(avail),
            ),
            _ => (BodyMode::Windowed, per_def_cap.min(avail)),
        };
        let s = snippet(d, relation, mode, &needles, cap);
        truncated |= s.truncated;
        remaining = remaining.saturating_sub(overhead + s.source.len());
        defs.push(s);
    }

    let mut tests = Vec::new();
    if !test_candidates.is_empty() {
        let mut test_budget = test_reserve + remaining;
        for d in test_candidates {
            let overhead = node_label(d).len() + d.rel_path.len() + 48;
            if test_budget < overhead + 160 {
                truncated = true;
                break;
            }
            let s = snippet(
                d,
                "test",
                BodyMode::Windowed,
                &needles,
                RELATED_TEST_MAX_BYTES.min(test_budget - overhead),
            );
            truncated |= s.truncated;
            test_budget = test_budget.saturating_sub(overhead + s.source.len());
            tests.push(s);
        }
    }

    Ok(SliceReport {
        status: if graph.is_empty() { "NOT_FOUND" } else { "OK" }.to_string(),
        query: opts.query.clone().unwrap_or_default(),
        terms: terms.into_iter().map(|(t, _)| t).collect(),
        symbols,
        ns: ns_prefix.map(str::to_string),
        total_matched,
        truncated,
        keyword_flow,
        graph,
        defs,
        tests,
        not_found,
        fuzzy,
    })
}

/// Largest per-item cap `c` with `sum(min(demand, c)) <= budget` (fair share of a budget).
fn water_level(demands: &[usize], budget: usize) -> usize {
    let mut sorted = demands.to_vec();
    sorted.sort_unstable();
    let mut left = budget;
    for (i, d) in sorted.iter().enumerate() {
        let n = sorted.len() - i;
        if d * n > left {
            return left / n;
        }
        left -= d;
    }
    usize::MAX
}

fn key_flow_line(h: &KeyHit) -> String {
    format!(
        "  {:<8} {}/{} ({}:L{}) {}",
        h.role, h.namespace, h.def_name, h.file, h.line, h.snippet
    )
}

pub fn render_slice_text(r: &SliceReport) -> String {
    let mut what = Vec::new();
    if !r.query.trim().is_empty() {
        what.push(format!("query={:?}", r.query.trim()));
    }
    if !r.symbols.is_empty() {
        what.push(format!("symbols={}", r.symbols.join(",")));
    }
    if let Some(ns) = &r.ns {
        what.push(format!("ns={ns}"));
    }
    let mut out = format!(
        "# slice {} | matched {}, graph {}, defs {}, tests {}{}\n",
        what.join(" "),
        r.total_matched,
        r.graph.len(),
        r.defs.len(),
        r.tests.len(),
        if r.truncated { " | truncated" } else { "" }
    );
    for f in &r.fuzzy {
        out.push_str(&format!(";; no exact match, fuzzy: {f}\n"));
    }
    if !r.keyword_flow.is_empty() {
        out.push_str("\n## Keyword Flow\n");
        for f in &r.keyword_flow {
            out.push_str(&format!(
                "{} (write {}, read {}, dispatch {}, other {})\n",
                f.key, f.write_count, f.read_count, f.dispatch_count, f.other_count
            ));
            for h in &f.hits {
                out.push_str(&key_flow_line(h));
                out.push('\n');
            }
        }
    }
    if r.graph.is_empty() {
        out.push_str("no matching definitions\n");
    } else {
        out.push_str("\n## Call Graph\n");
        for n in &r.graph {
            out.push_str(&graph_line(n));
            out.push('\n');
        }
    }
    if !r.defs.is_empty() {
        out.push_str("\n## Definitions\n");
        for d in &r.defs {
            out.push_str(&format!(
                "{}\n{}\n\n",
                snippet_header(d),
                d.source.trim_end()
            ));
        }
    }
    if !r.tests.is_empty() {
        out.push_str("## Related Tests\n");
        for d in &r.tests {
            out.push_str(&format!(
                "{}\n{}\n\n",
                snippet_header(d),
                d.source.trim_end()
            ));
        }
    }
    if !r.not_found.is_empty() {
        out.push_str(&format!(";; not found: {}\n", r.not_found.join(", ")));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// 3. Keyword dataflow (`:kw` query tokens of `code slice`)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KeyRole {
    Write,
    Read,
    Dispatch,
    Other,
}

impl KeyRole {
    pub fn as_str(self) -> &'static str {
        match self {
            KeyRole::Write => "write",
            KeyRole::Read => "read",
            KeyRole::Dispatch => "dispatch",
            KeyRole::Other => "other",
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct KeyHit {
    pub namespace: String,
    pub def_name: String,
    pub file: String,
    pub line: usize,
    pub role: String,
    pub snippet: String,
    #[serde(skip)]
    pub def_start_line: usize,
    #[serde(skip)]
    pub def_end_line: usize,
}

struct KeySpec {
    ns: Option<String>,
    name: String,
}

/// `:callstack`, `:foo/bar` (also without `:`) -> key spec and its `:`-prefixed display.
fn normalize_key(raw: &str) -> Result<(KeySpec, String), String> {
    let body = raw.trim().trim_start_matches(':');
    let (ns, name) = split_sym(body);
    let valid = |s: &str| {
        !s.is_empty()
            && !s.chars().any(|c| {
                c.is_whitespace() || matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';')
            })
    };
    if !valid(name) || ns.is_some_and(|n| !valid(n)) {
        return Err(format!("invalid keyword: {raw}"));
    }
    Ok((
        KeySpec {
            ns: ns.map(str::to_string),
            name: name.to_string(),
        },
        format!(":{body}"),
    ))
}

/// Whether keyword text (`:k`, `:ns/k`, `::k`, `::alias/k`) names `key` in `intel`'s file.
fn keyword_matches(text: &str, intel: &FileIntel, key: &KeySpec) -> bool {
    let auto = text.starts_with("::");
    let (ns_part, name) = split_sym(text.trim_start_matches(':'));
    if name != key.name {
        return false;
    }
    let resolved = match (auto, ns_part) {
        (true, Some(a)) => Some(intel.resolve_alias(a)),
        (true, None) => Some(intel.ns_name.clone()),
        (false, n) => n.map(str::to_string),
    };
    resolved.as_deref() == key.ns.as_deref()
}

const THREAD_FIRST: &[&str] = &["->", "some->", "doto"];
const THREAD_ANY: &[&str] = &["->", "->>", "some->", "some->>"];

/// One enclosing collection during the walk: the index of the child being visited, the
/// collection's size, and `shift` = 1 when it is a `->`-threaded step (implicit first arg).
#[derive(Clone, Copy)]
struct KFrame<'a> {
    kind: &'a str,
    head: Option<&'a str>,
    idx: usize,
    len: usize,
    shift: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Normal,
    /// A binding form (fn params, `let` left-hand side): maps here destructure.
    Binding,
    /// An arity list `([params] body...)`.
    Arity,
    /// A `let`-style binding vector.
    LetVec,
    /// A `for` / `doseq` binding vector (with `:let` / `:when` / `:while` modifiers).
    ForVec,
}

fn is_case_test(f: &KFrame<'_>) -> bool {
    f.kind == "list_lit"
        && f.head == Some("case")
        && f.idx >= 2
        && (f.idx - 2).is_multiple_of(2)
        && f.idx + 1 != f.len
}

fn list_role(p: &KFrame<'_>) -> KeyRole {
    if p.idx == 0 {
        return KeyRole::Read;
    }
    let i = p.idx + p.shift;
    match p.head.unwrap_or("") {
        "assoc" if i >= 2 && i.is_multiple_of(2) => KeyRole::Write,
        "dissoc" | "vary-meta" | "alter-meta!" if i >= 2 => KeyRole::Write,
        "update" | "assoc-in" | "update-in" if i == 2 => KeyRole::Write,
        "get" | "get-in" | "contains?" | "find" | "select-keys" if i == 2 => KeyRole::Read,
        h if THREAD_ANY.contains(&h) && p.idx >= 2 => KeyRole::Read,
        "case" if is_case_test(p) => KeyRole::Dispatch,
        "condp" if p.idx >= 3 && (p.idx - 3).is_multiple_of(2) && p.idx + 1 != p.len => {
            KeyRole::Dispatch
        }
        "derive" | "underive" | "isa?" => KeyRole::Dispatch,
        "defmethod" if p.idx == 2 => KeyRole::Dispatch,
        _ => KeyRole::Other,
    }
}

/// Role of a keyword in a key vector argument (`(assoc-in m [:a :k] v)`, `(get-in m [:k])`).
fn path_vec_role(g: &KFrame<'_>) -> KeyRole {
    let i = g.idx + g.shift;
    match g.head.unwrap_or("") {
        "assoc-in" | "update-in" if i == 2 => KeyRole::Write,
        "get-in" | "select-keys" if i == 2 => KeyRole::Read,
        "defmethod" if g.idx == 2 => KeyRole::Dispatch,
        "case" if is_case_test(g) => KeyRole::Dispatch,
        _ => KeyRole::Other,
    }
}

fn classify_key(path: &[KFrame<'_>]) -> KeyRole {
    let Some(p) = path.last() else {
        return KeyRole::Other;
    };
    let g = path.len().checked_sub(2).map(|i| &path[i]);
    match p.kind {
        // `(case x (:a :b) ...)` grouped test constants.
        "list_lit" if g.is_some_and(is_case_test) => KeyRole::Dispatch,
        "map_lit" if p.idx.is_multiple_of(2) => KeyRole::Write,
        "list_lit" | "anon_fn_lit" => list_role(p),
        "vec_lit" => match g {
            Some(g) if matches!(g.kind, "list_lit" | "anon_fn_lit") => path_vec_role(g),
            _ => KeyRole::Other,
        },
        _ => KeyRole::Other,
    }
}

struct KeyWalker<'a, 'k> {
    src: &'a str,
    intel: &'k FileIntel,
    key: &'k KeySpec,
    hits: Vec<(usize, KeyRole)>,
}

impl<'a> KeyWalker<'a, '_> {
    fn hit(&mut self, node: Node<'a>, role: KeyRole) {
        self.hits.push((line_of(node), role));
    }

    fn children(
        &mut self,
        node: Node<'a>,
        ctx_of: impl Fn(usize, Node<'a>) -> Ctx,
        path: &mut Vec<KFrame<'a>>,
    ) {
        let items = clj_forms(node, self.src);
        let len = items.len();
        for (i, child) in items.into_iter().enumerate() {
            path.push(KFrame {
                kind: node.kind(),
                head: None,
                idx: i,
                len,
                shift: 0,
            });
            self.visit(child, ctx_of(i, child), path);
            path.pop();
        }
    }

    fn visit(&mut self, node: Node<'a>, ctx: Ctx, path: &mut Vec<KFrame<'a>>) {
        match node.kind() {
            "kwd_lit" => {
                if let Some(t) = keyword_text(node, self.src)
                    && keyword_matches(t, self.intel, self.key)
                {
                    let role = if ctx == Ctx::Binding {
                        KeyRole::Read
                    } else {
                        classify_key(path)
                    };
                    self.hit(node, role);
                }
            }
            "str_lit" | "num_lit" | "char_lit" | "nil_lit" | "bool_lit" | "regex_lit"
            | "comment" | "dis_expr" | "sym_lit" => {}
            "map_lit" if ctx == Ctx::Binding => self.destructure(node, path),
            "vec_lit" if ctx == Ctx::Binding => self.children(node, |_, _| Ctx::Binding, path),
            "vec_lit" if ctx == Ctx::LetVec => self.children(
                node,
                |i, _| {
                    if i.is_multiple_of(2) {
                        Ctx::Binding
                    } else {
                        Ctx::Normal
                    }
                },
                path,
            ),
            "vec_lit" if ctx == Ctx::ForVec => {
                let src = self.src;
                let items = clj_forms(node, src);
                let mut ctxs = Vec::with_capacity(items.len());
                let mut i = 0;
                while i < items.len() {
                    match keyword_text(items[i], src) {
                        Some(":let") => {
                            ctxs.extend([Ctx::Normal, Ctx::LetVec]);
                        }
                        Some(_) => ctxs.extend([Ctx::Normal, Ctx::Normal]),
                        None => ctxs.extend([Ctx::Binding, Ctx::Normal]),
                    }
                    i += 2;
                }
                self.children(
                    node,
                    |i, _| ctxs.get(i).copied().unwrap_or(Ctx::Normal),
                    path,
                );
            }
            "list_lit" | "anon_fn_lit" => self.visit_list(node, ctx, path),
            _ => self.children(node, |_, _| Ctx::Normal, path),
        }
    }

    fn visit_list(&mut self, node: Node<'a>, ctx: Ctx, path: &mut Vec<KFrame<'a>>) {
        let src = self.src;
        let items = clj_forms(node, src);
        let len = items.len();
        let head = if node.kind() == "list_lit" {
            head_short(&items, src)
        } else {
            None
        };
        let shift = match path.last() {
            Some(p) if p.kind == "list_lit" => match p.head {
                Some(h) if THREAD_FIRST.contains(&h) && p.idx >= 2 => 1,
                Some("cond->") if p.idx >= 3 && !p.idx.is_multiple_of(2) => 1,
                _ => 0,
            },
            _ => 0,
        };
        let mut ctxs = vec![Ctx::Normal; len];
        match head {
            _ if ctx == Ctx::Arity => {
                if items.first().is_some_and(|v| v.kind() == "vec_lit") {
                    ctxs[0] = Ctx::Binding;
                }
            }
            Some(h) if FN_LIKE.contains(&h) && h != "letfn" => {
                let start = if h == "defmethod" { 3 } else { 1 };
                if let Some(first) =
                    (start..len).find(|i| matches!(items[*i].kind(), "vec_lit" | "list_lit"))
                {
                    if items[first].kind() == "vec_lit" {
                        ctxs[first] = Ctx::Binding;
                    } else {
                        for i in first..len {
                            if items[i].kind() == "list_lit" {
                                ctxs[i] = Ctx::Arity;
                            }
                        }
                    }
                }
            }
            Some(h)
                if LET_LIKE.contains(&h) && items.get(1).is_some_and(|v| v.kind() == "vec_lit") =>
            {
                ctxs[1] = if matches!(h, "for" | "doseq") {
                    Ctx::ForVec
                } else {
                    Ctx::LetVec
                };
            }
            _ => {}
        }
        for (i, child) in items.into_iter().enumerate() {
            path.push(KFrame {
                kind: node.kind(),
                head,
                idx: i,
                len,
                shift,
            });
            self.visit(child, ctxs[i], path);
            path.pop();
        }
    }

    /// `{:keys [k ...]}`, `{:ns/keys [k]}`, `{::keys [k]}`, `{local :k}` binding maps.
    fn destructure(&mut self, node: Node<'a>, path: &mut Vec<KFrame<'a>>) {
        let src = self.src;
        let items = clj_forms(node, src);
        for pair in items.chunks(2) {
            let [k, v] = pair else {
                self.visit(pair[0], Ctx::Binding, path);
                continue;
            };
            let Some(kt) = keyword_text(*k, src) else {
                self.visit(*k, Ctx::Binding, path);
                match keyword_text(*v, src) {
                    Some(t) if keyword_matches(t, self.intel, self.key) => {
                        self.hit(*v, KeyRole::Read)
                    }
                    _ => self.visit(*v, Ctx::Normal, path),
                }
                continue;
            };
            let base = kt.trim_start_matches(':');
            let (prefix, kname) = split_sym(base);
            if kname != "keys" || v.kind() != "vec_lit" {
                if matches!(kname, "or") {
                    self.visit(*v, Ctx::Normal, path);
                }
                continue;
            }
            let default_ns = match (kt.starts_with("::"), prefix) {
                (true, Some(a)) => Some(self.intel.resolve_alias(a)),
                (true, None) => Some(self.intel.ns_name.clone()),
                (false, p) => p.map(str::to_string),
            };
            for e in clj_forms(*v, src) {
                let matched = if let Some(t) = keyword_text(e, src) {
                    keyword_matches(t, self.intel, self.key)
                } else if let Some(t) = symbol_text(e, src) {
                    let (ns_part, name) = split_sym(t);
                    let ns = ns_part.map(str::to_string).or_else(|| default_ns.clone());
                    name == self.key.name && ns.as_deref() == self.key.ns.as_deref()
                } else {
                    false
                };
                if matched {
                    self.hit(e, KeyRole::Read);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 4. Failing deftest snippets
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct FailingTestSnippet {
    pub test_name: String,
    pub file: String,
    pub start_line: usize,
    pub end_line: usize,
    pub source: String,
}

const FAILING_SNIPPET_MAX_LINES: usize = 40;
const FAILING_SNIPPET_MAX_TESTS: usize = 3;

/// Test names from `FAIL in (name)` / `ERROR in (name)` lines, in order, deduplicated.
pub fn failing_test_names(output: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in output.lines() {
        for marker in ["FAIL in (", "ERROR in ("] {
            if let Some(i) = line.find(marker) {
                let rest = &line[i + marker.len()..];
                if let Some(end) = rest.find(')') {
                    // Nested `testing` / composed tests print `(outer inner)`; the last is the deftest.
                    if let Some(name) = rest[..end].split_whitespace().last()
                        && !names.iter().any(|n: &String| n == name)
                    {
                        names.push(name.to_string());
                    }
                }
            }
        }
    }
    names
}

pub fn failing_test_snippets(file: &FileIntel, output: &str) -> Vec<FailingTestSnippet> {
    failing_test_names(output)
        .into_iter()
        .filter_map(|name| {
            file.defs
                .iter()
                .find(|d| matches!(d.kind.as_str(), "deftest" | "defspec") && d.name == name)
        })
        .take(FAILING_SNIPPET_MAX_TESTS)
        .map(|d| {
            let total = d.source.lines().count();
            let mut source = d
                .source
                .lines()
                .take(FAILING_SNIPPET_MAX_LINES)
                .collect::<Vec<_>>()
                .join("\n");
            if total > FAILING_SNIPPET_MAX_LINES {
                source.push_str(&format!(
                    "\n;; ... [{} more lines]",
                    total - FAILING_SNIPPET_MAX_LINES
                ));
            }
            FailingTestSnippet {
                test_name: d.name.clone(),
                file: d.rel_path.clone(),
                start_line: d.start_line,
                end_line: d.end_line,
                source,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// 5. Syntax diagnostics
// ---------------------------------------------------------------------------------------------

/// Delimiter balance of Clojure source, skipping strings, comments, and character literals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DelimiterBalance {
    /// Opened/closed counts for `(`/`)`, `[`/`]`, `{`/`}`.
    pub counts: [(usize, usize); 3],
    /// Unclosed openers: `(delimiter, line, col)` (1-based).
    pub unclosed: Vec<(char, usize, usize)>,
    /// Unexpected or mismatched closers: `(delimiter, line, col)`.
    pub unexpected: Vec<(char, usize, usize)>,
}

pub fn delimiter_balance(src: &str) -> DelimiterBalance {
    let mut bal = DelimiterBalance::default();
    let mut stack: Vec<(char, usize, usize)> = Vec::new();
    let (mut line, mut col) = (1usize, 0usize);
    let mut chars = src.chars().peekable();
    let advance = |c: char, line: &mut usize, col: &mut usize| {
        if c == '\n' {
            *line += 1;
            *col = 0;
        } else {
            *col += 1;
        }
    };
    while let Some(c) = chars.next() {
        advance(c, &mut line, &mut col);
        match c {
            ';' => {
                while let Some(&n) = chars.peek() {
                    if n == '\n' {
                        break;
                    }
                    chars.next();
                    advance(n, &mut line, &mut col);
                }
            }
            '"' => {
                while let Some(n) = chars.next() {
                    advance(n, &mut line, &mut col);
                    if n == '\\' {
                        if let Some(e) = chars.next() {
                            advance(e, &mut line, &mut col);
                        }
                    } else if n == '"' {
                        break;
                    }
                }
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    advance(n, &mut line, &mut col);
                }
            }
            '(' | '[' | '{' => {
                let i = "([{".find(c).unwrap_or(0);
                bal.counts[i].0 += 1;
                stack.push((c, line, col));
            }
            ')' | ']' | '}' => {
                let i = ")]}".find(c).unwrap_or(0);
                bal.counts[i].1 += 1;
                let want = ['(', '[', '{'][i];
                match stack.last() {
                    Some((open, _, _)) if *open == want => {
                        stack.pop();
                    }
                    _ => bal.unexpected.push((c, line, col)),
                }
            }
            _ => {}
        }
    }
    bal.unclosed = stack;
    bal
}

/// `None` when `src` parses without errors; otherwise a one-line diagnostic with up to 5
/// tree-sitter error/missing positions and the delimiter balance.
pub fn syntax_diagnostics(src: &str) -> Result<Option<String>, String> {
    let mut parser = new_parser()?;
    let tree = parser
        .parse(src, None)
        .ok_or_else(|| "failed to parse source".to_string())?;
    if !tree.root_node().has_error() {
        return Ok(None);
    }
    let mut errors = Vec::new();
    collect_error_nodes(tree.root_node(), &mut errors);
    let bal = delimiter_balance(src);
    let mut parts = Vec::new();
    for (open, l, c) in bal.unclosed.iter().rev().take(3) {
        parts.push(format!("unclosed `{open}` opened at {l}:{c}"));
    }
    for (close, l, c) in bal.unexpected.iter().take(3) {
        parts.push(format!("unmatched `{close}` at {l}:{c}"));
    }
    if !errors.is_empty() {
        parts.push(format!("parse errors at {}", errors.join(", ")));
    }
    let [p, b, br] = bal.counts;
    parts.push(format!(
        "balance: ( {} vs ) {}, [ {} vs ] {}, {{ {} vs }} {}",
        p.0, p.1, b.0, b.1, br.0, br.1
    ));
    Ok(Some(parts.join("; ")))
}

/// A syntax error located at one `line:col` (1-based) with a numbered 5-line snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxErrorReport {
    pub line: usize,
    pub col: usize,
    /// One-line diagnostic (see [`syntax_diagnostics`]).
    pub message: String,
    /// `L<n>: <text>` lines around `line` (the error line marked with `>>`).
    pub snippet: String,
}

/// `None` when `src` parses cleanly; otherwise the most likely error position: the first
/// unmatched closer, else the innermost unclosed opener, else the first tree-sitter error.
pub fn syntax_error_report(src: &str) -> Result<Option<SyntaxErrorReport>, String> {
    let Some(message) = syntax_diagnostics(src)? else {
        return Ok(None);
    };
    let bal = delimiter_balance(src);
    let pos = bal
        .unexpected
        .first()
        .or(bal.unclosed.last())
        .map(|(_, l, c)| (*l, *c))
        .or_else(|| {
            let mut parser = new_parser().ok()?;
            let tree = parser.parse(src, None)?;
            let mut errs = Vec::new();
            collect_error_nodes(tree.root_node(), &mut errs);
            let first = errs.first()?;
            let mut it = first.split([':', ' ']);
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .unwrap_or((1, 1));
    let lines: Vec<&str> = src.lines().collect();
    let (line, col) = pos;
    let lo = line.saturating_sub(2).max(1);
    let hi = (line + 2).min(lines.len().max(1));
    let snippet = (lo..=hi)
        .filter_map(|n| {
            let text = lines.get(n - 1)?;
            let mark = if n == line { ">>" } else { "  " };
            Some(format!("{mark}L{n}: {}", truncate_chars(text, 160)))
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Some(SyntaxErrorReport {
        line,
        col,
        message,
        snippet,
    }))
}

fn collect_error_nodes(node: Node<'_>, out: &mut Vec<String>) {
    if out.len() >= 5 {
        return;
    }
    if node.is_missing() {
        let p = node.start_position();
        out.push(format!(
            "{}:{} (missing `{}`)",
            p.row + 1,
            p.column + 1,
            node.kind()
        ));
        return;
    }
    if node.is_error() {
        let p = node.start_position();
        out.push(format!("{}:{}", p.row + 1, p.column + 1));
    }
    if !node.has_error() {
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_error_nodes(child, out);
    }
}

// ---------------------------------------------------------------------------------------------
// 6. Hub namespaces (background preload)
// ---------------------------------------------------------------------------------------------

fn skip_ws_and_comments(src: &str, mut i: usize) -> usize {
    while i < src.len() {
        let Some(ch) = src[i..].chars().next() else {
            break;
        };
        if ch.is_whitespace() || ch == ',' {
            i += ch.len_utf8();
        } else if ch == ';' {
            i = src[i..].find('\n').map_or(src.len(), |nl| i + nl + 1);
        } else {
            break;
        }
    }
    i
}

fn skip_string_body(src: &str, start_after_quote: usize) -> Option<usize> {
    let mut it = src[start_after_quote..].char_indices();
    while let Some((off, ch)) = it.next() {
        if ch == '\\' {
            it.next();
        } else if ch == '"' {
            return Some(start_after_quote + off + 1);
        }
    }
    None
}

fn read_next_live_form_span(src: &str, mut i: usize) -> Option<(usize, usize)> {
    loop {
        i = skip_ws_and_comments(src, i);
        if i >= src.len() {
            return None;
        }
        let rest = &src[i..];
        if rest.starts_with("#_") || rest.starts_with("#^") {
            let (_, after) = read_next_live_form_span(src, i + 2)?;
            i = after;
            continue;
        }
        if rest.starts_with('^') {
            let (_, after) = read_next_live_form_span(src, i + 1)?;
            i = after;
            continue;
        }
        if let Some(prefix_len) = ["~@", "#'", "'", "`", "~", "@"]
            .into_iter()
            .find_map(|p| rest.starts_with(p).then_some(p.len()))
        {
            let (_, end) = read_next_live_form_span(src, i + prefix_len)?;
            return Some((i, end));
        }
        if rest.starts_with('"') {
            let end = skip_string_body(src, i + 1)?;
            return Some((i, end));
        }
        if rest.starts_with("#\"") {
            let end = skip_string_body(src, i + 2)?;
            return Some((i, end));
        }
        if let Some(after_bs) = rest.strip_prefix('\\') {
            let mut chars = after_bs.char_indices();
            let (_, first_ch) = chars.next()?;
            let mut end = i + 1 + first_ch.len_utf8();
            if first_ch.is_alphanumeric() {
                for (off, ch) in chars {
                    if ch.is_whitespace()
                        || matches!(
                            ch,
                            ',' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';' | '\\'
                        )
                    {
                        break;
                    }
                    end = i + 1 + off + ch.len_utf8();
                }
            }
            return Some((i, end));
        }
        if rest.starts_with(['(', '[', '{']) {
            let len = balanced_end(rest)?;
            return Some((i, i + len));
        }
        if let Some(after_hash) = rest.strip_prefix('#').filter(|s| s.starts_with(['(', '{'])) {
            let len = balanced_end(after_hash)?;
            return Some((i, i + 1 + len));
        }
        if let Some(rc_len) = ["#?@(", "#?("]
            .into_iter()
            .find_map(|p| rest.starts_with(p).then_some(p.len() - 1))
        {
            let len = balanced_end(&rest[rc_len..])?;
            return Some((i, i + rc_len + len));
        }
        if let Some(after_hash) = rest.strip_prefix('#') {
            let mut tag_end = i + 1;
            for (off, ch) in after_hash.char_indices() {
                if ch.is_whitespace()
                    || matches!(
                        ch,
                        ',' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';' | '\\'
                    )
                {
                    break;
                }
                tag_end = i + 1 + off + ch.len_utf8();
            }
            if tag_end > i + 1 {
                let (_, end) = read_next_live_form_span(src, tag_end)?;
                return Some((i, end));
            }
        }
        let mut end = i;
        for (off, ch) in rest.char_indices() {
            if ch.is_whitespace()
                || matches!(
                    ch,
                    ',' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';' | '\\'
                )
            {
                break;
            }
            end = i + off + ch.len_utf8();
        }
        if end == i {
            let ch = rest.chars().next()?;
            end = i + ch.len_utf8();
        }
        return Some((i, end));
    }
}

/// Text of the file's leading live `(ns ...)` form, skipping comments, `#_` reader discards,
/// strings, character literals, quoted forms, and preceding top-level forms.
fn ns_form_slice(src: &str) -> Option<&str> {
    let mut pos = 0;
    while let Some((start, end)) = read_next_live_form_span(src, pos) {
        pos = end;
        let form = &src[start..end];
        if let Some(after_ns) = form.strip_prefix("(ns")
            && after_ns.starts_with(|c: char| c.is_whitespace() || matches!(c, ',' | '^'))
        {
            return Some(form);
        }
        if form.starts_with("#?(") && form.contains("(ns") {
            return Some(form);
        }
    }
    None
}

/// Byte length of the balanced form starting at `s[0]`.
fn balanced_end(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut it = s.char_indices();
    while let Some((i, c)) = it.next() {
        match c {
            ';' => {
                for (_, n) in it.by_ref() {
                    if n == '\n' {
                        break;
                    }
                }
            }
            '"' => {
                while let Some((_, n)) = it.next() {
                    if n == '\\' {
                        it.next();
                    } else if n == '"' {
                        break;
                    }
                }
            }
            '\\' => {
                it.next();
            }
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i + c.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}

/// Up to `limit` non-test source namespaces with the most in-project dependents, parsing only
/// each file's `ns` form. Used to warm the JVM in the background right after nREPL starts.
pub fn hub_namespaces(project_dir: &Path, cfg: &ProjectConfig, limit: usize) -> Vec<String> {
    let roots = intel_paths(project_dir, cfg);
    let Ok(files) = collect_files(project_dir, cfg) else {
        return Vec::new();
    };
    let Ok(mut parser) = new_parser() else {
        return Vec::new();
    };
    let mut intels = Vec::new();
    for path in &files {
        let Ok(src) = fs::read_to_string(path) else {
            continue;
        };
        let Some(ns_src) = ns_form_slice(&src) else {
            continue;
        };
        let Some(tree) = parser.parse(ns_src, None) else {
            continue;
        };
        let rel = rel_path_of(project_dir, path);
        if let Some(intel) = analyze_tree(&rel, ns_src, &tree) {
            intels.push(intel);
        }
    }
    let intels = dedup_namespace_files(intels, &roots);
    let is_test =
        |f: &FileIntel| f.is_test || f.ns_name.ends_with("-test") || f.ns_name.ends_with("-tests");
    let candidates: BTreeSet<&str> = intels
        .iter()
        .filter(|f| !is_test(f) && !is_core_ns(&f.ns_name))
        .map(|f| f.ns_name.as_str())
        .collect();
    let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
    for f in &intels {
        let reqs: BTreeSet<&str> = f
            .requires
            .iter()
            .filter(|r| !r.alias_only)
            .map(|r| r.ns.as_str())
            .collect();
        for r in reqs {
            if r != f.ns_name && candidates.contains(r) {
                *indegree.entry(r).or_default() += 1;
            }
        }
    }
    let mut ranked: Vec<(&str, usize)> = indegree.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked
        .into_iter()
        .take(limit)
        .map(|(ns, _)| ns.to_string())
        .collect()
}
