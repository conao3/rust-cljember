//! Per-file analysis (definitions, `:require` alias tables) and the project scan.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use tree_sitter::{Node, Parser, Tree};

use crate::deps_edn::ProjectConfig;
use crate::ns_graph::{
    RequireSpec, clj_forms, keyword_text, namespace_file_priority, node_text, normalize_ws,
    parse_libspec, symbol_text,
};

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
    pub(super) fn resolve_alias(&self, alias: &str) -> String {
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

pub(super) fn new_parser() -> Result<Parser, String> {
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

pub(super) fn collect_files(
    project_dir: &Path,
    cfg: &ProjectConfig,
) -> Result<Vec<PathBuf>, String> {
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
pub(super) fn dedup_namespace_files(files: Vec<FileIntel>, roots: &[String]) -> Vec<FileIntel> {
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
pub(super) fn path_rank(rel: &str) -> u8 {
    match rel.split('/').next() {
        Some("src") => 0,
        Some("test") => 1,
        _ => 2,
    }
}

pub(super) fn rel_path_of(project_dir: &Path, path: &Path) -> String {
    path.strip_prefix(project_dir)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// Parse and analyze `files` on a few threads (one parser each), largest files first so the
/// biggest file does not finish last. Output keeps the input path order, deduplicated by namespace.
pub(super) fn parse_paths(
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

pub(super) fn head_short<'a>(items: &[Node<'a>], src: &'a str) -> Option<&'a str> {
    let head = symbol_text(*items.first()?, src)?;
    Some(head.rsplit('/').next().unwrap_or(head))
}

/// Split a symbol into `(namespace, name)`; `foo/bar` -> `(Some("foo"), "bar")`.
pub(super) fn split_sym(s: &str) -> (Option<&str>, &str) {
    if s == "/" {
        return (None, s);
    }
    match s.find('/') {
        Some(i) if i > 0 && i + 1 < s.len() => (Some(&s[..i]), &s[i + 1..]),
        _ => (None, s),
    }
}

pub(super) fn analyze_tree(rel_path: &str, src: &str, tree: &Tree) -> Option<FileIntel> {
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

pub(super) fn line_of(node: Node<'_>) -> usize {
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

pub(super) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}
