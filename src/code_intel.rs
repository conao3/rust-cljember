//! Pure-Rust `tree-sitter-clojure` code intelligence: rich definitions, `:require` alias tables,
//! a compact project map, namespace outlines, verbatim definition lookup, and alias-aware
//! reference search. JVM `:clj` reader-conditional branches are selected (CLJS-only code is
//! pruned) exactly like the namespace graph.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tree_sitter::{Node, Parser, Tree};

use crate::deps_edn::ProjectConfig;
use crate::ns_graph::{
    keyword_text, node_text, normalize_ws, select_reader_cond_branch, symbol_text,
};

pub const DEFAULT_CONTEXT_MAX_CHARS: usize = 3500;
pub const DEFAULT_SHOW_DEF_MAX_BYTES: usize = 32768;
pub const DEFAULT_SEARCH_LIMIT: usize = 30;
pub const MAX_SHOW_DEF_DEPTH: usize = 2;
pub const DEFAULT_FIND_REFS_LIMIT: usize = 60;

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

const IMPL_FORMS: &[&str] = &[
    "extend-type",
    "extend-protocol",
    "reify",
    "deftype",
    "defrecord",
];

const MAX_CONTEXT_DETAILED_NS: usize = 45;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RichDef {
    pub ns_name: String,
    pub rel_path: String,
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<String>,
    pub start_line: usize,
    pub end_line: usize,
    pub signature: String,
    #[serde(skip)]
    pub source: String,
    /// Methods declared by a `defprotocol`.
    #[serde(skip)]
    pub protocol_methods: Vec<String>,
    /// For `defmethod`: namespace of the multimethod (resolved through the file's aliases).
    #[serde(skip)]
    pub target_ns: Option<String>,
    /// Docstring of `defn`/`def`/`defmacro`/`defmulti`/`defprotocol` forms.
    #[serde(skip)]
    pub doc: Option<String>,
    /// Byte span of the top-level form in its file.
    #[serde(skip)]
    pub start_byte: usize,
    #[serde(skip)]
    pub end_byte: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RequireSpec {
    pub ns: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refer: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub refer_all: bool,
}

impl RequireSpec {
    fn concise(&self) -> String {
        let mut s = self.ns.clone();
        if let Some(a) = &self.alias {
            s.push_str(&format!(" :as {a}"));
        }
        if self.refer_all {
            s.push_str(" :refer :all");
        } else if !self.refer.is_empty() {
            s.push_str(&format!(" :refer [{}]", self.refer.join(" ")));
        }
        s
    }
}

#[derive(Debug, Clone, Default)]
pub struct FileIntel {
    pub rel_path: String,
    pub ns_name: String,
    pub line_count: usize,
    pub requires: Vec<RequireSpec>,
    /// alias -> namespace
    pub aliases: BTreeMap<String, String>,
    /// referred symbol -> namespace
    pub refers: BTreeMap<String, String>,
    /// namespaces referred with `:refer :all` / `:use`
    pub refer_all: Vec<String>,
    pub defs: Vec<RichDef>,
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

/// Directories scanned for code intelligence: the active classpath paths plus `test` when present.
pub fn intel_paths(project_dir: &Path, cfg: &ProjectConfig) -> Vec<String> {
    let mut paths: BTreeSet<String> = cfg.active_paths.iter().cloned().collect();
    if project_dir.join("test").is_dir() {
        paths.insert("test".to_string());
    }
    if paths.is_empty() && project_dir.join("src").is_dir() {
        paths.insert("src".to_string());
    }
    paths.into_iter().collect()
}

fn collect_files(project_dir: &Path, cfg: &ProjectConfig) -> Result<Vec<PathBuf>, String> {
    let mut files = Vec::new();
    for rel in intel_paths(project_dir, cfg) {
        let dir = project_dir.join(&rel);
        if dir.is_dir() {
            collect_clj_files(&dir, &mut files)?;
        }
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn collect_clj_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.file_name()
            .and_then(|s| s.to_str())
            .is_some_and(|n| n.starts_with('.'))
        {
            continue;
        }
        if p.is_dir() {
            collect_clj_files(&p, out)?;
        } else if matches!(
            p.extension().and_then(|s| s.to_str()),
            Some("clj") | Some("cljc")
        ) {
            out.push(p);
        }
    }
    Ok(())
}

fn rel_path_of(project_dir: &Path, path: &Path) -> String {
    path.strip_prefix(project_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

struct ParsedFile {
    intel: FileIntel,
    src: String,
    tree: Tree,
}

/// Parse and analyze all project files on a few threads (one parser each), largest files
/// first so the biggest file does not finish last. Output keeps the sorted path order.
/// With `needles`, files containing none of them are skipped before parsing.
fn parse_files(
    project_dir: &Path,
    cfg: &ProjectConfig,
    needles: Option<&[String]>,
) -> Result<Vec<ParsedFile>, String> {
    let files = collect_files(project_dir, cfg)?;
    parse_paths(project_dir, &files, needles, false)
}

/// With `ignore_case`, `needles` must already be lowercase.
fn parse_paths(
    project_dir: &Path,
    files: &[PathBuf],
    needles: Option<&[String]>,
    ignore_case: bool,
) -> Result<Vec<ParsedFile>, String> {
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
    let results: Vec<Result<Vec<(usize, ParsedFile)>, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| -> Result<Vec<(usize, ParsedFile)>, String> {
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
                        if let Some(ns) = needles {
                            let hay = if ignore_case {
                                std::borrow::Cow::Owned(src.to_lowercase())
                            } else {
                                std::borrow::Cow::Borrowed(src.as_str())
                            };
                            if !ns.iter().any(|n| hay.contains(n.as_str())) {
                                continue;
                            }
                        }
                        let Some(tree) = parser.parse(&src, None) else {
                            continue;
                        };
                        let rel = rel_path_of(project_dir, path);
                        if let Some(intel) = analyze_tree(&rel, &src, &tree) {
                            out.push((*idx, ParsedFile { intel, src, tree }));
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
    Ok(all.into_iter().map(|(_, p)| p).collect())
}

/// Scan every `.clj`/`.cljc` file with an `ns` form under the project's source/test paths.
pub fn scan_project(project_dir: &Path, cfg: &ProjectConfig) -> Result<ProjectIntel, String> {
    Ok(ProjectIntel {
        files: parse_files(project_dir, cfg, None)?
            .into_iter()
            .map(|p| p.intel)
            .collect(),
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

/// Child forms of a node with `#?(:clj ...)` / `#?@(:clj [...])` selected for the JVM and
/// comments, discarded forms, and metadata removed.
fn forms<'a>(container: Node<'a>, src: &'a str) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    push_forms(container, src, &mut out);
    out
}

fn push_forms<'a>(container: Node<'a>, src: &'a str, out: &mut Vec<Node<'a>>) {
    let mut cursor = container.walk();
    for child in container.named_children(&mut cursor) {
        match child.kind() {
            "comment" | "dis_expr" | "meta_lit" | "old_meta_lit" => {}
            "read_cond_lit" => {
                if let Some(sel) = select_reader_cond_branch(child, src) {
                    out.push(sel);
                }
            }
            "splicing_read_cond_lit" => {
                if let Some(sel) = select_reader_cond_branch(child, src) {
                    if matches!(sel.kind(), "vec_lit" | "list_lit") {
                        push_forms(sel, src, out);
                    } else {
                        out.push(sel);
                    }
                }
            }
            _ => out.push(child),
        }
    }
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
    let top = forms(root, src);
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
        let items = forms(*form, src);
        if head_short(&items, src) == Some("ns") {
            if let Some(name) = items.get(1).and_then(|n| symbol_text(*n, src)) {
                intel.ns_name = name.to_string();
                for clause in &items[2..] {
                    extract_ns_clause(*clause, src, &mut intel);
                }
                found_ns = true;
            }
            break;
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
    let items = forms(clause, src);
    let Some(first) = items.first() else {
        return;
    };
    let head = keyword_text(*first, src).or_else(|| symbol_text(*first, src));
    let is_use = match head {
        Some(":require") => false,
        Some(":use") => true,
        _ => return,
    };
    for spec in &items[1..] {
        extract_libspec(*spec, src, None, is_use, intel);
    }
}

fn add_require(intel: &mut FileIntel, spec: RequireSpec) {
    if let Some(a) = &spec.alias {
        intel.aliases.insert(a.clone(), spec.ns.clone());
    }
    for r in &spec.refer {
        intel.refers.insert(r.clone(), spec.ns.clone());
    }
    if spec.refer_all && !intel.refer_all.contains(&spec.ns) {
        intel.refer_all.push(spec.ns.clone());
    }
    intel.requires.push(spec);
}

fn extract_libspec(
    node: Node<'_>,
    src: &str,
    prefix: Option<&str>,
    is_use: bool,
    intel: &mut FileIntel,
) {
    let join = |sym: &str| match prefix {
        Some(p) => format!("{p}.{sym}"),
        None => sym.to_string(),
    };
    if let Some(sym) = symbol_text(node, src) {
        add_require(
            intel,
            RequireSpec {
                ns: join(sym),
                refer_all: is_use,
                ..Default::default()
            },
        );
        return;
    }
    if !matches!(node.kind(), "vec_lit" | "list_lit") {
        return;
    }
    let items = forms(node, src);
    let Some(head_sym) = items.first().and_then(|n| symbol_text(*n, src)) else {
        return;
    };
    let is_prefix = items.len() > 1
        && items[1..]
            .iter()
            .all(|it| matches!(it.kind(), "vec_lit" | "list_lit" | "sym_lit"));
    if is_prefix && prefix.is_none() {
        for sub in &items[1..] {
            extract_libspec(*sub, src, Some(head_sym), is_use, intel);
        }
        return;
    }
    let mut spec = RequireSpec {
        ns: join(head_sym),
        refer_all: is_use,
        ..Default::default()
    };
    let mut only_seen = false;
    let mut i = 1;
    while i + 1 < items.len() {
        let key = keyword_text(items[i], src);
        let val = items[i + 1];
        match key {
            Some(":as") | Some(":as-alias") => {
                if let Some(a) = symbol_text(val, src) {
                    spec.alias = Some(a.to_string());
                }
            }
            Some(":refer") | Some(":only") => {
                if keyword_text(val, src) == Some(":all") {
                    spec.refer_all = true;
                } else if matches!(val.kind(), "vec_lit" | "list_lit") {
                    for r in forms(val, src) {
                        if let Some(s) = symbol_text(r, src) {
                            spec.refer.push(s.to_string());
                        }
                    }
                    if key == Some(":only") {
                        only_seen = true;
                    }
                }
            }
            Some(":rename") if val.kind() == "map_lit" => {
                let kv = forms(val, src);
                for pair in kv.chunks(2) {
                    if let [from, to] = pair
                        && let (Some(_), Some(t)) = (symbol_text(*from, src), symbol_text(*to, src))
                    {
                        spec.refer.push(t.to_string());
                    }
                }
            }
            _ => {}
        }
        i += 2;
    }
    if only_seen {
        spec.refer_all = false;
    }
    add_require(intel, spec);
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
    let items = forms(form, src);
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
        start_byte: form.start_byte(),
        end_byte: form.end_byte(),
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
                    && let Some(m) = forms(*it, src).first().and_then(|n| symbol_text(*n, src))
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
            def.name = name_part.to_string();
            def.target_ns = Some(match ns_part {
                Some(a) => intel.resolve_alias(a),
                None => intel
                    .refers
                    .get(name_part)
                    .cloned()
                    .unwrap_or_else(|| intel.ns_name.clone()),
            });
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
            forms(**n, src)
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

fn line_range(start: usize, end: usize) -> String {
    if start == end {
        format!("L{start}")
    } else {
        format!("L{start}-{end}")
    }
}

// ---------------------------------------------------------------------------------------------
// 1. Repo context
// ---------------------------------------------------------------------------------------------

fn ns_summary_line(f: &FileIntel, test_ns: Option<&str>) -> String {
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
    parts.push(format!("defs: {n_defs}"));
    line.push_str(" — ");
    line.push_str(&parts.join(" | "));
    line
}

const CONTEXT_QUICK_REF: &str = "\
Explore (tree-sitter, no JVM): `cljember code search --query <pat> --output text` | `cljember code outline --ns <ns> --output text` | `cljember code show-def --symbols <ns/a>,<b> --depth 1 --output text` (+1-hop callees) | `cljember code find-refs --symbol <ns/sym> --output text`
Verify (warm nREPL preloading; do NOT run cold `clojure -M:test`): `cljember test run-changed --output table` (reloads changed ns, runs direct tests + clj-kondo, inlines failing deftest; `--scope affected` for all reverse dependents) | `cljember test run-namespaces --namespaces <ns> [--vars <ns/test>] --output table` | `cljember repl eval-code --code '<expr>' --ns <ns> --output table`
";

/// Compact Clojure project map for `SessionStart` context injection (at most `max_chars`).
/// The rendered map is cached in the cljember runtime dir, keyed by every source file's path,
/// size, and mtime (plus aliases, paths, and `max_chars`), so unchanged trees skip parsing.
pub fn build_repo_context(
    project_dir: &Path,
    cfg: &ProjectConfig,
    max_chars: usize,
) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let files = collect_files(project_dir, cfg)?;
    let mut hasher = Sha256::new();
    hasher.update(format!(
        "v4|{max_chars}|{}|{}\n",
        cfg.aliases.join(","),
        intel_paths(project_dir, cfg).join(",")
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
        && let Ok(cached) = fs::read_to_string(cp)
        && let Some(body) = cached.strip_prefix(&format!("{key}\n"))
    {
        return Ok(body.to_string());
    }
    let intel = ProjectIntel {
        files: parse_paths(project_dir, &files, None, false)?
            .into_iter()
            .map(|p| p.intel)
            .collect(),
    };
    let out = render_repo_context(project_dir, cfg, &intel, max_chars);
    if let Some(cp) = &cache_path {
        let tmp = cp.with_extension("txt.tmp");
        if fs::write(&tmp, format!("{key}\n{out}")).is_ok() {
            let _ = fs::rename(&tmp, cp);
        }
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
    src_files.sort_by(|a, b| a.ns_name.cmp(&b.ns_name));
    src_files.dedup_by(|a, b| a.ns_name == b.ns_name);
    let n_test = intel.files.iter().filter(|f| f.is_test).count();
    let n_defs: usize = src_files.iter().map(|f| f.defs.len()).sum();

    let mut dependents: BTreeMap<&str, usize> = BTreeMap::new();
    for f in &intel.files {
        for r in &f.requires {
            if r.ns != f.ns_name && all_ns.contains(r.ns.as_str()) {
                *dependents.entry(r.ns.as_str()).or_default() += 1;
            }
        }
    }

    let header = format!(
        "cljember project map ({project_name} | aliases: {aliases} | paths: {})\n{} src ns ({} defs), {} test ns. Format: ns (file, lines) [test: ns] — protocols | multimethods | defs\n",
        intel_paths(project_dir, cfg).join(","),
        src_files.len(),
        n_defs,
        n_test
    );

    let lines: Vec<(String, &FileIntel)> = src_files
        .iter()
        .map(|f| {
            let test_ns = [
                format!("{}-test", f.ns_name),
                format!("{}-tests", f.ns_name),
            ]
            .into_iter()
            .find(|t| all_ns.contains(t.as_str()));
            (ns_summary_line(f, test_ns.as_deref()), *f)
        })
        .collect();

    let fixed = header.chars().count() + CONTEXT_QUICK_REF.chars().count();
    let budget = max_chars.saturating_sub(fixed);
    let total: usize = lines.iter().map(|(l, _)| l.chars().count() + 1).sum();

    let mut body = String::new();
    if lines.len() <= MAX_CONTEXT_DETAILED_NS && total <= budget {
        for (l, _) in &lines {
            body.push_str(l);
            body.push('\n');
        }
    } else {
        // Prioritize namespaces with protocols/multimethods and the most dependents.
        let mut ranked: Vec<usize> = (0..lines.len()).collect();
        let score = |f: &FileIntel| -> (usize, usize, usize) {
            let poly = f
                .defs
                .iter()
                .filter(|d| matches!(d.kind.as_str(), "defprotocol" | "defmulti"))
                .count();
            (
                usize::from(poly > 0),
                dependents.get(f.ns_name.as_str()).copied().unwrap_or(0),
                f.defs.len(),
            )
        };
        ranked.sort_by(|a, b| score(lines[*b].1).cmp(&score(lines[*a].1)));
        let reserve = 240.min(budget / 3);
        let mut used = 0;
        let mut chosen = BTreeSet::new();
        for idx in ranked {
            if chosen.len() >= MAX_CONTEXT_DETAILED_NS {
                break;
            }
            let len = lines[idx].0.chars().count() + 1;
            if used + len + reserve > budget {
                continue;
            }
            used += len;
            chosen.insert(idx);
        }
        for idx in &chosen {
            body.push_str(&lines[*idx].0);
            body.push('\n');
        }
        let rest: Vec<&str> = lines
            .iter()
            .enumerate()
            .filter(|(i, _)| !chosen.contains(i))
            .map(|(_, (_, f))| f.ns_name.as_str())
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
    }
    let mut out = format!("{header}{body}{CONTEXT_QUICK_REF}");
    if out.chars().count() > max_chars {
        out = out.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------------------------------------
// 2. Outline
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct OutlineReport {
    pub status: String,
    pub namespace: String,
    pub file: String,
    pub lines: usize,
    pub requires: Vec<String>,
    pub defs: Vec<RichDef>,
}

pub fn outline_namespace(
    project_dir: &Path,
    cfg: &ProjectConfig,
    ns_or_file: &str,
) -> Result<Option<OutlineReport>, String> {
    let target = ns_or_file.trim();
    let is_path = target.ends_with(".clj") || target.ends_with(".cljc") || target.contains('/');
    let intel = if is_path {
        let p = if Path::new(target).is_absolute() {
            PathBuf::from(target)
        } else {
            project_dir.join(target)
        };
        let src = match fs::read_to_string(&p) {
            Ok(s) => s,
            Err(_) => return Ok(None),
        };
        let rel = rel_path_of(project_dir, &p);
        let canon_rel = fs::canonicalize(&p)
            .ok()
            .zip(fs::canonicalize(project_dir).ok())
            .and_then(|(f, d)| f.strip_prefix(&d).ok().map(|r| r.to_path_buf()))
            .map(|r| r.to_string_lossy().replace('\\', "/"))
            .unwrap_or(rel);
        analyze_source(&canon_rel, &src)?
    } else {
        // Try the conventional path (`a.b-c` -> `a/b_c.clj[c]`) before scanning everything.
        let munged = target.replace('.', "/").replace('-', "_");
        let guesses: Vec<PathBuf> = intel_paths(project_dir, cfg)
            .iter()
            .flat_map(|d| {
                ["cljc", "clj"].map(|ext| project_dir.join(d).join(format!("{munged}.{ext}")))
            })
            .filter(|p| p.is_file())
            .collect();
        let guessed = parse_paths(project_dir, &guesses, None, false)?
            .into_iter()
            .map(|p| p.intel)
            .find(|f| f.ns_name == target);
        match guessed {
            Some(f) => Some(f),
            None => scan_project(project_dir, cfg)?
                .files
                .into_iter()
                .find(|f| f.ns_name == target),
        }
    };
    Ok(intel.map(|f| OutlineReport {
        status: "OK".to_string(),
        namespace: f.ns_name.clone(),
        file: f.rel_path.clone(),
        lines: f.line_count,
        requires: f.requires.iter().map(RequireSpec::concise).collect(),
        defs: f.defs,
    }))
}

pub fn render_outline_text(r: &OutlineReport) -> String {
    let mut out = format!("{} {} {}L\n", r.namespace, r.file, r.lines);
    if !r.requires.is_empty() {
        out.push_str(&format!("requires: {}\n", r.requires.join(", ")));
    }
    for d in &r.defs {
        let sig = if d.signature.is_empty() || d.kind == "defmethod" {
            d.dispatch
                .clone()
                .map(|x| format!(" {x}"))
                .unwrap_or_default()
        } else {
            format!(" {}", d.signature)
        };
        out.push_str(&format!(
            "{} {} {}{}\n",
            line_range(d.start_line, d.end_line),
            d.kind,
            d.name,
            sig
        ));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// 3. Show definitions
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct DefSnippet {
    pub target: String,
    pub location: String,
    pub ns_name: String,
    pub name: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<String>,
    pub file: String,
    pub start_line: usize,
    pub end_line: usize,
    pub source: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// `primary` (requested), `callee` (called by a primary, `--depth`), or `test` (`--with-tests`).
    pub relation: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ShowDefsReport {
    pub status: String,
    pub defs: Vec<DefSnippet>,
    /// Matches dropped by the `max_bytes` cap: `<file>:L<start>-L<end> (<ns>/<name> [<kind>])`.
    pub omitted: Vec<String>,
    pub not_found: Vec<String>,
}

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

fn def_location(d: &RichDef) -> String {
    format!(
        "{}:L{}-L{} ({} [{}])",
        d.rel_path,
        d.start_line,
        d.end_line,
        def_label(d),
        d.kind
    )
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ShowDefOptions {
    pub max_bytes: usize,
    /// Callee hops to include (capped at [`MAX_SHOW_DEF_DEPTH`]).
    pub depth: usize,
    pub with_tests: bool,
}

pub fn show_defs(
    project_dir: &Path,
    cfg: &ProjectConfig,
    symbols: &[String],
    max_bytes: usize,
) -> Result<ShowDefsReport, String> {
    show_defs_with(
        project_dir,
        cfg,
        symbols,
        &ShowDefOptions {
            max_bytes,
            ..Default::default()
        },
    )
}

/// `show-def` with optional callee expansion (`depth`) and related `deftest`s (`with_tests`).
pub fn show_defs_with(
    project_dir: &Path,
    cfg: &ProjectConfig,
    symbols: &[String],
    opts: &ShowDefOptions,
) -> Result<ShowDefsReport, String> {
    let depth = opts.depth.min(MAX_SHOW_DEF_DEPTH);
    let needles: Vec<String> = symbols
        .iter()
        .map(|s| parse_def_target(s).name)
        .filter(|n| !n.is_empty())
        .collect();
    // Callees live in files that never mention the primary symbol: scan everything then.
    let needles = (depth == 0 && !opts.with_tests).then_some(needles.as_slice());
    let intel = ProjectIntel {
        files: parse_files(project_dir, cfg, needles)?
            .into_iter()
            .map(|p| p.intel)
            .collect(),
    };
    show_defs_expanded(&intel, symbols, depth, opts.with_tests, opts.max_bytes)
}

pub fn show_defs_in(intel: &ProjectIntel, symbols: &[String], max_bytes: usize) -> ShowDefsReport {
    let (matched, not_found) = match_primary_defs(intel, symbols);
    let entries = matched
        .into_iter()
        .map(|(t, d)| (t, d, "primary"))
        .collect();
    render_def_snippets(entries, not_found, max_bytes)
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

fn render_def_snippets(
    entries: Vec<(String, &RichDef, &str)>,
    not_found: Vec<String>,
    max_bytes: usize,
) -> ShowDefsReport {
    let mut used = 0usize;
    let mut defs = Vec::new();
    let mut omitted = Vec::new();
    for (target, d, relation) in entries {
        let location = def_location(d);
        let overhead = location.len() + 2;
        let remaining = max_bytes.saturating_sub(used);
        if remaining <= overhead + 40 {
            omitted.push(location);
            continue;
        }
        let mut cap = remaining - overhead;
        if relation == "test" {
            cap = cap.min(RELATED_TEST_MAX_BYTES);
        }
        let (source, truncated) = cap_source_bytes(&d.source, cap);
        used += overhead + source.len();
        defs.push(DefSnippet {
            target,
            location,
            ns_name: d.ns_name.clone(),
            name: d.name.clone(),
            kind: d.kind.clone(),
            dispatch: d.dispatch.clone(),
            file: d.rel_path.clone(),
            start_line: d.start_line,
            end_line: d.end_line,
            source,
            truncated,
            relation: relation.to_string(),
        });
    }
    ShowDefsReport {
        status: if defs.is_empty() && omitted.is_empty() {
            "NOT_FOUND".to_string()
        } else {
            "OK".to_string()
        },
        defs,
        omitted,
        not_found,
    }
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
            for c in forms(node, src) {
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
    "binding",
    "with-open",
    "with-redefs",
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

/// Unqualified symbols bound anywhere in a form: fn parameters (incl. destructuring) and the
/// binding (even-position) side of `let`-like vectors.
fn collect_bound_symbols<'a>(node: Node<'a>, src: &'a str, out: &mut BTreeSet<&'a str>) {
    if matches!(node.kind(), "list_lit" | "anon_fn_lit") {
        let items = forms(node, src);
        match head_short(&items, src) {
            Some(h) if LET_LIKE.contains(&h) => {
                if let Some(v) = items.get(1).filter(|v| v.kind() == "vec_lit") {
                    for (i, b) in forms(*v, src).into_iter().enumerate() {
                        if i % 2 == 0 {
                            let mut syms = Vec::new();
                            collect_symbols(b, src, &mut syms);
                            out.extend(syms);
                        }
                    }
                }
            }
            Some(h) if FN_LIKE.contains(&h) => {
                // Parameter vectors: direct `[..]` children or the first item of arity lists.
                for it in &items[1..] {
                    let params = match it.kind() {
                        "vec_lit" => Some(*it),
                        "list_lit" => forms(*it, src)
                            .first()
                            .copied()
                            .filter(|v| v.kind() == "vec_lit"),
                        _ => None,
                    };
                    if let Some(pv) = params {
                        let mut syms = Vec::new();
                        collect_symbols(pv, src, &mut syms);
                        out.extend(syms);
                    }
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
    for c in forms(node, src) {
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
            if let Some(ns) = file.refers.get(name) {
                return vec![(ns.clone(), name.to_string())];
            }
            let mut out = vec![(file.ns_name.clone(), name.to_string())];
            out.extend(
                file.refer_all
                    .iter()
                    .map(|ns| (ns.clone(), name.to_string())),
            );
            out
        }
    }
}

fn show_defs_expanded(
    intel: &ProjectIntel,
    symbols: &[String],
    depth: usize,
    with_tests: bool,
    max_bytes: usize,
) -> Result<ShowDefsReport, String> {
    let (matched, not_found) = match_primary_defs(intel, symbols);
    let file_by_path: BTreeMap<&str, &FileIntel> = intel
        .files
        .iter()
        .map(|f| (f.rel_path.as_str(), f))
        .collect();
    // Callable top-level defs and protocol methods by `(ns, name)`.
    let mut index: BTreeMap<(String, String), &RichDef> = BTreeMap::new();
    for f in intel.files.iter().filter(|f| !is_core_ns(&f.ns_name)) {
        for d in &f.defs {
            if matches!(d.kind.as_str(), "defmethod" | "deftest" | "defspec") {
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
    let mut parser = new_parser()?;
    let mut seen: BTreeSet<(String, usize)> = matched
        .iter()
        .map(|(_, d)| (d.rel_path.clone(), d.start_line))
        .collect();
    let mut entries: Vec<(String, &RichDef, &str)> = matched
        .iter()
        .map(|(t, d)| (t.clone(), *d, "primary"))
        .collect();

    let mut frontier: Vec<&RichDef> = matched.iter().map(|(_, d)| *d).collect();
    for _ in 0..depth {
        let mut next = Vec::new();
        for d in &frontier {
            let Some(file) = file_by_path.get(d.rel_path.as_str()) else {
                continue;
            };
            for sym in def_symbols(&mut parser, &d.source) {
                let callee = symbol_candidates(file, &sym)
                    .into_iter()
                    .filter(|(ns, _)| !is_core_ns(ns))
                    .find_map(|key| index.get(&key).copied());
                if let Some(c) = callee
                    && seen.insert((c.rel_path.clone(), c.start_line))
                {
                    entries.push((format!("{}/{}", c.ns_name, c.name), c, "callee"));
                    next.push(c);
                }
            }
        }
        frontier = next;
    }

    if with_tests && !matched.is_empty() {
        let primaries: BTreeSet<(String, String)> = matched
            .iter()
            .flat_map(|(_, d)| {
                let ns = d.target_ns.clone().unwrap_or_else(|| d.ns_name.clone());
                let mut keys = vec![(ns, d.name.clone())];
                keys.extend(
                    d.protocol_methods
                        .iter()
                        .map(|m| (d.ns_name.clone(), m.clone())),
                );
                keys
            })
            .collect();
        let primary_ns: BTreeSet<&str> = primaries.iter().map(|(ns, _)| ns.as_str()).collect();
        let mut candidates: Vec<(usize, &RichDef)> = Vec::new();
        for f in intel.files.iter().filter(|f| f.is_test) {
            let preferred = primary_ns
                .iter()
                .any(|ns| f.ns_name == format!("{ns}-test") || f.ns_name == format!("{ns}-tests"));
            for d in f
                .defs
                .iter()
                .filter(|d| matches!(d.kind.as_str(), "deftest" | "defspec"))
            {
                if !primaries.iter().any(|(_, n)| d.source.contains(n.as_str())) {
                    continue;
                }
                let refs = def_symbols(&mut parser, &d.source).iter().any(|sym| {
                    symbol_candidates(f, sym)
                        .iter()
                        .any(|k| primaries.contains(k))
                });
                if refs {
                    candidates.push((usize::from(!preferred), d));
                }
            }
        }
        // Counterpart test namespaces first, then the smallest (most focused) tests.
        candidates.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.source.len().cmp(&b.1.source.len()))
                .then_with(|| a.1.rel_path.cmp(&b.1.rel_path))
                .then_with(|| a.1.start_line.cmp(&b.1.start_line))
        });
        for (_, d) in candidates.into_iter().take(MAX_RELATED_TESTS) {
            if seen.insert((d.rel_path.clone(), d.start_line)) {
                entries.push((format!("{}/{}", d.ns_name, d.name), d, "test"));
            }
        }
    }
    Ok(render_def_snippets(entries, not_found, max_bytes))
}

const MAX_RELATED_TESTS: usize = 3;
const RELATED_TEST_MAX_BYTES: usize = 4096;

/// Cap `source` to `max` bytes at a line boundary, appending a truncation marker.
fn cap_source_bytes(source: &str, max: usize) -> (String, bool) {
    if source.len() <= max {
        return (source.to_string(), false);
    }
    let marker_room = 48;
    let limit = max.saturating_sub(marker_room);
    let mut out = String::new();
    let mut shown = 0;
    let total = source.lines().count();
    for line in source.lines() {
        if out.len() + line.len() + 1 > limit {
            break;
        }
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    out.push_str(&format!(";; ... [truncated {} more lines]", total - shown));
    (out, true)
}

pub fn render_show_defs_text(r: &ShowDefsReport) -> String {
    let mut out = String::new();
    for d in &r.defs {
        let tag = match d.relation.as_str() {
            "callee" => "# callee ",
            "test" => "# test ",
            _ => "",
        };
        out.push_str(&format!(
            ";; {tag}{}\n{}\n",
            d.location,
            d.source.trim_end()
        ));
    }
    for o in &r.omitted {
        out.push_str(&format!(";; omitted (max-bytes): {o}\n"));
    }
    if !r.not_found.is_empty() {
        out.push_str(&format!(";; not found: {}\n", r.not_found.join(", ")));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// 4. Find references
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct RefHit {
    pub kind: String,
    pub file: String,
    pub line: usize,
    pub enclosing_def: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct FindRefsReport {
    pub status: String,
    pub symbol: String,
    /// Namespaces the symbol resolved to (empty when unresolved: matched by name only).
    pub resolved: Vec<String>,
    pub total: usize,
    pub truncated: bool,
    pub refs: Vec<RefHit>,
}

#[derive(Clone, Copy)]
struct Frame<'a> {
    head: Option<&'a str>,
    top_level: bool,
}

struct RefTarget {
    name: String,
    /// `None` = unresolved, match by name in any namespace.
    namespaces: Option<BTreeSet<String>>,
    keywords_only: bool,
    /// The name is a method declared by a `defprotocol` in one of the target namespaces.
    is_protocol_method: bool,
}

impl RefTarget {
    fn ns_ok(&self, ns: &str) -> bool {
        self.namespaces.as_ref().is_none_or(|s| s.contains(ns))
    }
}

fn kind_rank(k: &str) -> u8 {
    match k {
        "def" => 0,
        "defmethod" => 1,
        "impl" => 2,
        _ => 3,
    }
}

pub fn find_refs(
    project_dir: &Path,
    cfg: &ProjectConfig,
    symbol: &str,
    limit: usize,
) -> Result<FindRefsReport, String> {
    let raw = symbol.trim();
    let keywords_only = raw.starts_with(':');
    let stripped = raw.trim_start_matches(':');
    let (ns, name) = split_sym(stripped);
    let files = parse_files(project_dir, cfg, Some(&[name.to_string()]))?;
    let namespaces = match ns {
        Some(n) => Some(BTreeSet::from([n.to_string()])),
        None => {
            let defining: BTreeSet<String> = files
                .iter()
                .filter(|p| {
                    p.intel.defs.iter().any(|d| {
                        (d.kind != "defmethod" && d.name == name)
                            || d.protocol_methods.iter().any(|m| m == name)
                    })
                })
                .map(|p| p.intel.ns_name.clone())
                .collect();
            (!defining.is_empty()).then_some(defining)
        }
    };
    let is_protocol_method = files.iter().any(|p| {
        namespaces
            .as_ref()
            .is_none_or(|s| s.contains(&p.intel.ns_name))
            && p.intel
                .defs
                .iter()
                .any(|d| d.kind == "defprotocol" && d.protocol_methods.iter().any(|m| m == name))
    });
    let target = RefTarget {
        name: name.to_string(),
        namespaces,
        keywords_only,
        is_protocol_method,
    };

    let mut hits: Vec<RefHit> = Vec::new();
    for pf in &files {
        let src = pf.src.as_str();
        let lines: Vec<&str> = src.lines().collect();
        for form in forms(pf.tree.root_node(), src) {
            if !node_text(form, src).contains(target.name.as_str()) {
                continue;
            }
            let enclosing = enclosing_label(form, src, &pf.intel);
            let mut stack: Vec<Frame<'_>> = Vec::new();
            walk_refs(
                form,
                src,
                &pf.intel,
                &target,
                &mut stack,
                0,
                &mut |kind: &str, node: Node<'_>| {
                    let line = line_of(node);
                    let text = lines.get(line - 1).map(|l| l.trim()).unwrap_or("");
                    hits.push(RefHit {
                        kind: kind.to_string(),
                        file: pf.intel.rel_path.clone(),
                        line,
                        enclosing_def: enclosing.clone(),
                        text: truncate_chars(text, 160),
                    });
                },
            );
        }
    }
    // Deduplicate per (file, line), keeping the strongest category.
    hits.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.line.cmp(&b.line))
            .then(kind_rank(&a.kind).cmp(&kind_rank(&b.kind)))
    });
    hits.dedup_by(|a, b| a.file == b.file && a.line == b.line);
    hits.sort_by(|a, b| {
        kind_rank(&a.kind)
            .cmp(&kind_rank(&b.kind))
            .then(a.file.cmp(&b.file))
            .then(a.line.cmp(&b.line))
    });
    let total = hits.len();
    let truncated = total > limit;
    hits.truncate(limit);
    Ok(FindRefsReport {
        status: "OK".to_string(),
        symbol: raw.to_string(),
        resolved: target
            .namespaces
            .map(|s| s.into_iter().collect())
            .unwrap_or_default(),
        total,
        truncated,
        refs: hits,
    })
}

fn enclosing_label(form: Node<'_>, src: &str, intel: &FileIntel) -> String {
    if let Some(d) = extract_def(form, src, intel) {
        return match &d.dispatch {
            Some(disp) => format!("{} {} {disp}", d.kind, d.name),
            None => format!("{} {}", d.kind, d.name),
        };
    }
    if form.kind() != "list_lit" {
        return String::new();
    }
    let items = forms(form, src);
    let Some(head) = head_short(&items, src) else {
        return String::new();
    };
    match items.get(1).and_then(|n| symbol_text(*n, src)) {
        Some(second) if head != "ns" => format!("{head} {second}"),
        _ => head.to_string(),
    }
}

fn walk_refs<'a, F: FnMut(&str, Node<'a>)>(
    node: Node<'a>,
    src: &'a str,
    intel: &FileIntel,
    target: &RefTarget,
    stack: &mut Vec<Frame<'a>>,
    index: usize,
    emit: &mut F,
) {
    match node.kind() {
        "sym_lit" => {
            if target.keywords_only {
                return;
            }
            let Some(text) = symbol_text(node, src) else {
                return;
            };
            let (ns_part, name) = split_sym(text);
            if name != target.name {
                return;
            }
            let resolved = match ns_part {
                Some(a) => intel.resolve_alias(a),
                None => {
                    if let Some(ns) = intel.refers.get(name) {
                        ns.clone()
                    } else if let Some(ns) = intel
                        .refer_all
                        .iter()
                        .find(|ns| target.namespaces.as_ref().is_some_and(|s| s.contains(*ns)))
                    {
                        ns.clone()
                    } else {
                        intel.ns_name.clone()
                    }
                }
            };
            let category = categorize(stack, index);
            // Unqualified method names in `extend-type`/`reify`/`defrecord` bodies name the
            // protocol's methods, whatever namespace the implementation lives in.
            let impl_method =
                target.is_protocol_method && category == "impl" && index == 0 && ns_part.is_none();
            if !impl_method && !target.ns_ok(&resolved) {
                return;
            }
            emit(category, node);
        }
        "kwd_lit" => {
            let Some(text) = keyword_text(node, src) else {
                return;
            };
            let auto = text.starts_with("::");
            let body = text.trim_start_matches(':');
            let (ns_part, name) = split_sym(body);
            if name != target.name {
                return;
            }
            let resolved = match (auto, ns_part) {
                (true, Some(a)) => intel.resolve_alias(a),
                (true, None) => intel.ns_name.clone(),
                (false, Some(n)) => n.to_string(),
                (false, None) => return,
            };
            if target.ns_ok(&resolved) {
                emit("ref", node);
            }
        }
        "str_lit" | "num_lit" | "char_lit" | "nil_lit" | "bool_lit" | "regex_lit" | "comment"
        | "dis_expr" => {}
        _ => {
            if !node_text(node, src).contains(target.name.as_str()) {
                return;
            }
            let children = forms(node, src);
            let head = if matches!(node.kind(), "list_lit" | "anon_fn_lit") {
                head_short(&children, src)
            } else {
                None
            };
            stack.push(Frame {
                head,
                top_level: stack.is_empty(),
            });
            for (i, child) in children.into_iter().enumerate() {
                walk_refs(child, src, intel, target, stack, i, emit);
            }
            stack.pop();
        }
    }
}

fn categorize(stack: &[Frame<'_>], index: usize) -> &'static str {
    let Some(parent) = stack.last() else {
        return "ref";
    };
    let grand = stack.len().checked_sub(2).map(|i| stack[i]);
    let parent_head = parent.head.unwrap_or("");
    if index == 1 && parent.top_level {
        if parent_head == "defmethod" {
            return "defmethod";
        }
        if DEF_KINDS.contains(&parent_head) {
            return "def";
        }
    }
    if index == 0
        && let Some(g) = grand
    {
        let gh = g.head.unwrap_or("");
        if gh == "defprotocol" {
            return "def";
        }
        if IMPL_FORMS.contains(&gh) {
            return "impl";
        }
    }
    if index >= 1 && IMPL_FORMS.contains(&parent_head) {
        return "impl";
    }
    "ref"
}

pub fn render_find_refs_text(r: &FindRefsReport) -> String {
    let resolved = if r.resolved.is_empty() {
        "unresolved, name match".to_string()
    } else {
        r.resolved.join(",")
    };
    let mut out = format!(
        "{} refs to {} ({resolved}){}\n",
        r.total,
        r.symbol,
        if r.truncated {
            format!(", showing {}", r.refs.len())
        } else {
            String::new()
        }
    );
    for h in &r.refs {
        out.push_str(&format!(
            "{} {}:{} [{}] {}\n",
            h.kind, h.file, h.line, h.enclosing_def, h.text
        ));
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Failing deftest snippets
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
// 5. Search definitions
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchHit {
    pub ns_name: String,
    pub name: String,
    pub kind: String,
    pub file: String,
    pub start_line: usize,
    pub end_line: usize,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub signature: String,
    /// `name`, `symbol`, `doc`, or `body`.
    pub matched: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchReport {
    pub status: String,
    pub query: String,
    pub total: usize,
    pub truncated: bool,
    pub hits: Vec<SearchHit>,
}

#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub query: String,
    pub ns_prefix: Option<String>,
    pub kind: Option<String>,
    pub limit: usize,
}

/// Case-insensitive definition search: exact name > name / `ns/name` substring > docstring > body.
pub fn search_defs(
    project_dir: &Path,
    cfg: &ProjectConfig,
    opts: &SearchOptions,
) -> Result<SearchReport, String> {
    let q = opts.query.trim().to_lowercase();
    if q.is_empty() {
        return Err("--query must not be empty".to_string());
    }
    // A qualified `ns/name` query only appears verbatim in the file as its name part.
    let needle = match q.rsplit_once('/') {
        Some((_, name)) if !name.is_empty() => name.to_string(),
        _ => q.clone(),
    };
    let files = collect_files(project_dir, cfg)?;
    let parsed = parse_paths(
        project_dir,
        &files,
        Some(std::slice::from_ref(&needle)),
        true,
    )?;
    let intel = ProjectIntel {
        files: parsed.into_iter().map(|p| p.intel).collect(),
    };
    Ok(search_defs_in(&intel, opts))
}

pub fn search_defs_in(intel: &ProjectIntel, opts: &SearchOptions) -> SearchReport {
    let q = opts.query.trim().to_lowercase();
    let mut scored: Vec<((u8, bool), SearchHit)> = Vec::new();
    for f in &intel.files {
        if opts
            .ns_prefix
            .as_deref()
            .is_some_and(|p| !f.ns_name.starts_with(p))
        {
            continue;
        }
        for d in &f.defs {
            if opts.kind.as_deref().is_some_and(|k| k != d.kind) {
                continue;
            }
            let name = d.name.to_lowercase();
            let qualified = format!("{}/{}", d.ns_name, d.name).to_lowercase();
            let (rank, matched, snippet) = if name == q {
                (0, "name", None)
            } else if name.contains(&q) || qualified.contains(&q) {
                (1, "symbol", None)
            } else if d
                .doc
                .as_deref()
                .is_some_and(|x| x.to_lowercase().contains(&q))
            {
                (2, "doc", None)
            } else if d.source.to_lowercase().contains(&q) {
                let line = d
                    .source
                    .lines()
                    .find(|l| l.to_lowercase().contains(&q))
                    .unwrap_or("");
                (3, "body", Some(truncate_chars(line.trim(), 120)))
            } else {
                continue;
            };
            scored.push((
                (rank, f.is_test),
                SearchHit {
                    ns_name: d.target_ns.clone().unwrap_or_else(|| d.ns_name.clone()),
                    name: d.name.clone(),
                    kind: d.kind.clone(),
                    file: d.rel_path.clone(),
                    start_line: d.start_line,
                    end_line: d.end_line,
                    signature: d.signature.clone(),
                    matched: matched.to_string(),
                    snippet,
                },
            ));
        }
    }
    scored.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.ns_name.cmp(&b.1.ns_name))
            .then_with(|| a.1.file.cmp(&b.1.file))
            .then_with(|| a.1.start_line.cmp(&b.1.start_line))
    });
    let total = scored.len();
    let limit = opts.limit.max(1);
    SearchReport {
        status: "OK".to_string(),
        query: opts.query.clone(),
        total,
        truncated: total > limit,
        hits: scored.into_iter().take(limit).map(|(_, h)| h).collect(),
    }
}

pub fn render_search_text(r: &SearchReport) -> String {
    let mut out = format!(
        "{} defs match {:?}{}\n",
        r.total,
        r.query,
        if r.truncated {
            format!(", showing {}", r.hits.len())
        } else {
            String::new()
        }
    );
    for h in &r.hits {
        let sig = if h.signature.is_empty() {
            String::new()
        } else {
            format!(" {}", truncate_chars(&h.signature, 80))
        };
        out.push_str(&format!(
            "{}/{} ({}:L{}-L{}) {}{sig}\n",
            h.ns_name, h.name, h.file, h.start_line, h.end_line, h.kind
        ));
        if let Some(s) = &h.snippet {
            out.push_str(&format!("    | {s}\n"));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// 6. Syntax diagnostics and structural definition replacement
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

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ReplaceDefReport {
    pub status: String,
    pub file: String,
    pub symbol: String,
    pub old_lines: String,
    pub new_lines: String,
}

/// `replace-def` failure: `Target` (bad code / ambiguous or missing symbol; nothing written) or
/// `Host` (I/O and parser setup).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplaceDefError {
    Target(String),
    Host(String),
}

/// Replace exactly one top-level definition with `code`, verifying that both the replacement
/// and the spliced file parse without errors before atomically writing the file.
pub fn replace_def(
    project_dir: &Path,
    cfg: &ProjectConfig,
    symbol: &str,
    code: &str,
    file: Option<&str>,
) -> Result<ReplaceDefReport, ReplaceDefError> {
    use ReplaceDefError::{Host, Target};
    if let Some(diag) = syntax_diagnostics(code).map_err(Host)? {
        return Err(Target(format!(
            "replacement code has syntax errors (file not modified): {diag}"
        )));
    }
    let mut parser = new_parser().map_err(Host)?;
    let code_tree = parser
        .parse(code, None)
        .ok_or_else(|| Host("failed to parse replacement code".to_string()))?;
    if forms(code_tree.root_node(), code).is_empty() {
        return Err(Target(
            "replacement code contains no top-level form (file not modified)".to_string(),
        ));
    }
    let t = parse_def_target(symbol);
    if t.name.is_empty() {
        return Err(Target(format!("invalid --symbol: {symbol}")));
    }
    let paths: Vec<PathBuf> = match file {
        Some(f) => {
            let p = if Path::new(f).is_absolute() {
                PathBuf::from(f)
            } else {
                project_dir.join(f)
            };
            if !p.is_file() {
                return Err(Target(format!("file not found: {f}")));
            }
            vec![p]
        }
        None => collect_files(project_dir, cfg).map_err(Host)?,
    };
    let parsed = parse_paths(
        project_dir,
        &paths,
        Some(std::slice::from_ref(&t.name)),
        false,
    )
    .map_err(Host)?;
    let mut hits: Vec<(&ParsedFile, &RichDef)> = parsed
        .iter()
        .flat_map(|p| p.intel.defs.iter().map(move |d| (p, d)))
        .filter(|(_, d)| def_matches_target(d, &t, false))
        .collect();
    // Without a dispatch value, `ns/multi` names the `defmulti`, not its `defmethod`s.
    if t.dispatch.is_none() && hits.iter().any(|(_, d)| d.kind != "defmethod") {
        hits.retain(|(_, d)| d.kind != "defmethod");
    }
    let (pf, d) = match hits.as_slice() {
        [one] => *one,
        [] => {
            return Err(Target(format!(
                "no top-level definition matches {symbol} (file not modified)"
            )));
        }
        many => {
            let cands: Vec<String> = many.iter().map(|(_, d)| def_location(d)).collect();
            return Err(Target(format!(
                "{symbol} is ambiguous ({} matches; pass --file or ns/name[:dispatch]):\n{}",
                many.len(),
                cands.join("\n")
            )));
        }
    };
    let path = paths
        .iter()
        .find(|p| rel_path_of(project_dir, p) == pf.intel.rel_path)
        .cloned()
        .ok_or_else(|| Host(format!("lost path for {}", pf.intel.rel_path)))?;
    let replacement = code.trim_matches(|c: char| c == '\n' || c == '\r');
    let replacement = replacement.trim_end();
    let mut spliced = String::with_capacity(pf.src.len() + replacement.len());
    spliced.push_str(&pf.src[..d.start_byte]);
    spliced.push_str(replacement);
    spliced.push_str(&pf.src[d.end_byte..]);
    if let Some(diag) = syntax_diagnostics(&spliced).map_err(Host)? {
        return Err(Target(format!(
            "spliced file {} would have syntax errors (file not modified): {diag}",
            pf.intel.rel_path
        )));
    }
    atomic_write(&path, &spliced).map_err(Host)?;
    let new_start = d.start_line;
    let new_end = new_start + replacement.matches('\n').count();
    Ok(ReplaceDefReport {
        status: "OK".to_string(),
        file: pf.intel.rel_path.clone(),
        symbol: def_label(d),
        old_lines: format!("L{}-L{}", d.start_line, d.end_line),
        new_lines: format!("L{new_start}-L{new_end}"),
    })
}

/// Write via a sibling temp file + rename, preserving the original file's permissions.
fn atomic_write(path: &Path, contents: &str) -> Result<(), String> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(".{name}.cljember-{}.tmp", std::process::id()));
    let perms = fs::metadata(path).ok().map(|m| m.permissions());
    fs::write(&tmp, contents).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    if let Some(p) = perms {
        let _ = fs::set_permissions(&tmp, p);
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!(
            "failed to rename {} -> {}: {e}",
            tmp.display(),
            path.display()
        )
    })
}

// ---------------------------------------------------------------------------------------------
// 7. Hub namespaces (background preload)
// ---------------------------------------------------------------------------------------------

/// Text of the file's leading `(ns ...)` form (balanced, string/comment/char aware).
fn ns_form_slice(src: &str) -> Option<&str> {
    let bytes = src.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b';' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'(' if src[i + 1..].starts_with("ns")
                && src[i + 3..].starts_with(|c: char| c.is_whitespace()) =>
            {
                let bal_end = balanced_end(&src[i..])?;
                return Some(&src[i..i + bal_end]);
            }
            _ => {}
        }
        i += 1;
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
    let is_test =
        |f: &FileIntel| f.is_test || f.ns_name.ends_with("-test") || f.ns_name.ends_with("-tests");
    let candidates: BTreeSet<&str> = intels
        .iter()
        .filter(|f| !is_test(f) && !is_core_ns(&f.ns_name))
        .map(|f| f.ns_name.as_str())
        .collect();
    let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
    for f in &intels {
        let reqs: BTreeSet<&str> = f.requires.iter().map(|r| r.ns.as_str()).collect();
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
