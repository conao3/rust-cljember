use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tree_sitter::{Node, Parser};

use crate::daemon::{hex_digest, project_hash, read_to_string_nofollow, runtime_dir};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefInfo {
    pub kind: String,
    pub name: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequireSpec {
    pub ns: String,
    pub alias: Option<String>,
    pub refer: Vec<String>,
    pub refer_all: bool,
    pub exclude: BTreeSet<String>,
    pub rename: BTreeMap<String, String>,
    pub alias_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileNsInfo {
    #[serde(skip)]
    pub path: PathBuf,
    pub ns_name: String,
    pub requires: BTreeSet<String>,
    #[serde(default)]
    pub imports: BTreeSet<String>,
    pub has_tests: bool,
    pub defs: BTreeMap<String, DefInfo>,
}

/// Project-specific definition forms (`.cljember.edn` `:test-macros` / `:def-macros`), matched
/// by unqualified head symbol: `(<macro> <name> ...)` at the top level.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefMacros {
    /// Forms defining a test var like `deftest` (their namespaces count as test namespaces).
    pub test_macros: BTreeSet<String>,
    /// Forms defining a var like `def` (tracked for deletion and redefinition).
    pub def_macros: BTreeSet<String>,
}

impl DefMacros {
    pub fn is_empty(&self) -> bool {
        self.test_macros.is_empty() && self.def_macros.is_empty()
    }

    fn is_test(&self, head: &str) -> bool {
        self.test_macros.contains(head)
    }

    fn is_def(&self, head: &str) -> bool {
        self.def_macros.contains(head) || self.test_macros.contains(head)
    }

    /// Stable short digest distinguishing parse caches built with different macro sets.
    fn cache_tag(&self) -> String {
        let mut hasher = Sha256::new();
        for (label, set) in [("t", &self.test_macros), ("d", &self.def_macros)] {
            for name in set {
                hasher.update(label.as_bytes());
                hasher.update(name.as_bytes());
                hasher.update([0]);
            }
        }
        hex_digest(&hasher.finalize())[..12].to_string()
    }
}

fn is_builtin_def_head(head: &str) -> bool {
    matches!(
        head,
        "deftest"
            | "defspec"
            | "defn"
            | "defn-"
            | "def"
            | "defmacro"
            | "defmulti"
            | "defprotocol"
            | "deftype"
            | "defrecord"
            | "defonce"
    )
}

#[derive(Debug, Clone, Default)]
pub struct ProjectNsGraph {
    /// Hash the same bytes that produced the graph, even if a file changes during JVM startup.
    pub file_hashes: BTreeMap<String, String>,
    /// SHA-256 of every readable `.clj`/`.cljc` file on disk, including files without `(ns ...)`.
    pub existing_file_hashes: BTreeMap<String, String>,
    /// Relative paths of readable `.clj`/`.cljc` files whose Tree-sitter tree has syntax errors.
    pub syntax_error_files: BTreeSet<String>,
    /// Best-effort namespace name extracted from broken `(ns <sym> ...` headers when `FileNsInfo` is `None`.
    pub broken_ns_by_rel_path: BTreeMap<String, String>,
    pub files_by_ns: BTreeMap<String, FileNsInfo>,
    pub ns_by_rel_path: BTreeMap<String, String>,
    pub all_namespaces: BTreeSet<String>,
    pub deps: BTreeMap<String, BTreeSet<String>>,
    pub test_namespaces: BTreeSet<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedParse {
    hash: String,
    info: Option<FileNsInfo>,
    #[serde(default)]
    has_error: bool,
    #[serde(default)]
    broken_ns: Option<String>,
}

// Bump the cache version when namespace extraction semantics change. The file is a
// disposable parse cache, never a record of what was successfully loaded into the JVM.
type ParseCache = BTreeMap<String, CachedParse>;

fn write_cache(path: &Path, entries: &ParseCache) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(entries)?;
    crate::daemon::atomic_write_private(path, &bytes)
}

/// Priority key for resolving duplicate files declaring the same Clojure namespace.
/// Smaller keys win, matching `clojure.lang.RT/load`:
/// 1. `.clj` precedes `.cljc` across the classpath (`0` < `1`).
/// 2. Files whose path under a classpath root matches the canonical resource path of `ns_name` win.
/// 3. Earlier classpath roots in `roots` win (`0..roots.len()`).
/// 4. Lexicographically earlier relative path breaks remaining ties deterministically.
pub(crate) fn namespace_file_priority<'a>(
    rel_path: &'a str,
    ns_name: &str,
    roots: &[String],
) -> (u8, u8, usize, &'a str) {
    let ext_rank = if rel_path.ends_with(".clj") {
        0
    } else if rel_path.ends_with(".cljc") {
        1
    } else {
        2
    };
    let norm = rel_path.trim_start_matches("./");
    let expected_stem = ns_name.replace('.', "/").replace('-', "_");
    let mut first_containing_root = roots.len();
    let mut first_canonical_root = None;
    for (idx, root) in roots.iter().enumerate() {
        let r = root
            .trim_start_matches("./")
            .trim_end_matches('/')
            .replace('\\', "/");
        let under = if r.is_empty() || r == "." {
            Some(norm)
        } else {
            norm.strip_prefix(&format!("{r}/"))
        };
        if let Some(sub) = under {
            if idx < first_containing_root {
                first_containing_root = idx;
            }
            let sub_stem = sub
                .strip_suffix(".clj")
                .or_else(|| sub.strip_suffix(".cljc"))
                .unwrap_or(sub);
            if sub_stem == expected_stem && first_canonical_root.is_none() {
                first_canonical_root = Some(idx);
            }
        }
    }
    match first_canonical_root {
        Some(idx) => (ext_rank, 0, idx, norm),
        None => (ext_rank, 1, first_containing_root, norm),
    }
}

pub fn scan_project_graph(
    project_dir: &Path,
    active_paths: &[String],
    exclude_test_ns: &BTreeSet<String>,
) -> Result<ProjectNsGraph, String> {
    scan_project_graph_with(
        project_dir,
        active_paths,
        exclude_test_ns,
        &DefMacros::default(),
    )
}

/// Namespace graph of the resolved project configuration (active paths, excluded test
/// namespaces, and `.cljember.edn` definition macros).
pub fn scan_config_graph(
    project_dir: &Path,
    cfg: &crate::deps_edn::ProjectConfig,
) -> Result<ProjectNsGraph, String> {
    scan_project_graph_with(
        project_dir,
        &cfg.active_paths,
        &cfg.exclude_test_ns,
        &cfg.def_macros,
    )
}

pub fn scan_project_graph_with(
    project_dir: &Path,
    active_paths: &[String],
    exclude_test_ns: &BTreeSet<String>,
    macros: &DefMacros,
) -> Result<ProjectNsGraph, String> {
    let cache_name = |id: String| {
        if macros.is_empty() {
            format!("{id}.graph-v4")
        } else {
            format!("{id}.graph-v4-{}", macros.cache_tag())
        }
    };
    let cache = project_hash(project_dir)
        .and_then(|(_, id)| Ok(runtime_dir()?.join(cache_name(id))))
        .ok();
    let mut parser = clojure_parser()?;
    scan_with_cache(
        project_dir,
        active_paths,
        exclude_test_ns,
        cache.as_deref(),
        |path, src| parse_entry_with(&mut parser, path, src, macros),
    )
}

fn scan_with_cache(
    project_dir: &Path,
    active_paths: &[String],
    exclude_test_ns: &BTreeSet<String>,
    cache_path: Option<&Path>,
    mut parse: impl FnMut(&Path, &str) -> Result<(Option<FileNsInfo>, bool), String>,
) -> Result<ProjectNsGraph, String> {
    let mut graph = ProjectNsGraph::default();
    let mut files = Vec::new();
    for rel_dir in active_paths {
        let dir = project_dir.join(rel_dir);
        if dir.is_dir() {
            collect_clj_files(&dir, &mut files)?;
        }
    }
    files.sort();
    files.dedup();

    let mut previous: ParseCache = cache_path
        .and_then(|p| read_to_string_nofollow(p).ok())
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default();
    let mut current = ParseCache::new();
    let mut dirty = false;
    for path in files {
        let rel = path
            .strip_prefix(project_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) => {
                graph
                    .warnings
                    .push(format!("Skipped unreadable Clojure source `{rel}`: {e}"));
                continue;
            }
        };
        let src = match String::from_utf8(bytes) {
            Ok(s) => s,
            Err(e) => {
                graph
                    .warnings
                    .push(format!("Skipped non-UTF-8 Clojure source `{rel}`: {e}"));
                continue;
            }
        };
        let digest = hex_digest(&Sha256::digest(src.as_bytes()));
        let entry = match previous.remove(&rel) {
            Some(cached) if cached.hash == digest => cached,
            _ => {
                dirty = true;
                let (info, has_error) = match parse(&path, &src) {
                    Ok(res) => res,
                    Err(e) => {
                        graph
                            .warnings
                            .push(format!("Skipped Clojure source `{rel}`: {e}"));
                        continue;
                    }
                };
                let broken_ns = if info.is_none() && has_error {
                    extract_broken_ns_hint(&src)
                } else {
                    None
                };
                CachedParse {
                    hash: digest,
                    info,
                    has_error,
                    broken_ns,
                }
            }
        };
        current.insert(rel, entry);
    }
    if (dirty || !previous.is_empty())
        && let Some(path) = cache_path
    {
        let _ = write_cache(path, &current);
    }

    // Reapply classpath membership, duplicate-namespace precedence, and test exclusions on every scan.
    let mut by_ns: BTreeMap<String, Vec<(String, String, FileNsInfo)>> = BTreeMap::new();
    for (rel, entry) in current {
        graph
            .existing_file_hashes
            .insert(rel.clone(), entry.hash.clone());
        if entry.has_error {
            graph.syntax_error_files.insert(rel.clone());
        }
        if let Some(ns_hint) = entry.broken_ns {
            graph.broken_ns_by_rel_path.insert(rel.clone(), ns_hint);
        }
        if let Some(mut info) = entry.info {
            info.path = project_dir.join(&rel);
            by_ns
                .entry(info.ns_name.clone())
                .or_default()
                .push((rel, entry.hash, info));
        }
    }

    for (ns_name, mut candidates) in by_ns {
        candidates.sort_by(|a, b| {
            namespace_file_priority(&a.0, &ns_name, active_paths).cmp(&namespace_file_priority(
                &b.0,
                &ns_name,
                active_paths,
            ))
        });
        let mut iter = candidates.into_iter();
        let Some((win_rel, win_hash, win_info)) = iter.next() else {
            continue;
        };
        for (lose_rel, _, _) in iter {
            graph.warnings.push(format!(
                "Duplicate namespace `{ns_name}` in `{lose_rel}` is shadowed by `{win_rel}` and ignored."
            ));
        }
        graph.file_hashes.insert(win_rel.clone(), win_hash);
        graph.ns_by_rel_path.insert(win_rel, ns_name.clone());
        graph.all_namespaces.insert(ns_name.clone());
        if win_info.has_tests && !exclude_test_ns.contains(&ns_name) {
            graph.test_namespaces.insert(ns_name.clone());
        }
        graph.files_by_ns.insert(ns_name, win_info);
    }

    let mut by_munged: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for ns in &graph.all_namespaces {
        by_munged
            .entry(ns.replace('-', "_"))
            .or_default()
            .push(ns.clone());
    }

    for (ns, info) in &graph.files_by_ns {
        let mut in_project_deps: BTreeSet<String> = info
            .requires
            .iter()
            .filter(|req| *req != ns && graph.all_namespaces.contains(*req))
            .cloned()
            .collect();
        for imp in &info.imports {
            if imp != ns && graph.all_namespaces.contains(imp) {
                in_project_deps.insert(imp.clone());
            }
            if let Some(targets) = by_munged.get(imp) {
                for target in targets {
                    if target != ns {
                        in_project_deps.insert(target.clone());
                    }
                }
            }
        }
        graph.deps.insert(ns.clone(), in_project_deps);
    }

    Ok(graph)
}

pub(crate) fn collect_clj_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let p = entry.path();
        if let Some(name) = p.file_name().and_then(|s| s.to_str())
            && (name.starts_with('.') || name == "clj-kondo.exports")
        {
            continue;
        }
        let kind = entry
            .file_type()
            .map_err(|e| format!("{}: {e}", p.display()))?;
        if kind.is_dir() {
            collect_clj_files(&p, out)?;
        } else if matches!(
            p.extension().and_then(|s| s.to_str()),
            Some("clj") | Some("cljc")
        ) && (kind.is_file() || (kind.is_symlink() && p.is_file()))
        {
            out.push(p);
        }
    }
    Ok(())
}

pub fn parse_clojure_file(path: &Path, src: &str) -> Result<Option<FileNsInfo>, String> {
    Ok(parse_entry_with(&mut clojure_parser()?, path, src, &DefMacros::default())?.0)
}

#[cfg(test)]
fn parse_clojure_entry(path: &Path, src: &str) -> Result<(Option<FileNsInfo>, bool), String> {
    parse_entry_with(&mut clojure_parser()?, path, src, &DefMacros::default())
}

fn clojure_parser() -> Result<Parser, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_clojure::LANGUAGE.into())
        .map_err(|e| format!("tree-sitter-clojure language error: {e}"))?;
    Ok(parser)
}

fn extract_broken_ns_hint(src: &str) -> Option<String> {
    let mut rest = src;
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if let Some(after_semi) = rest.strip_prefix(';') {
            rest = after_semi.find('\n').map_or("", |i| &after_semi[i + 1..]);
            continue;
        }
        break;
    }
    let after_open = rest.strip_prefix("(ns")?;
    let mut chars = after_open.chars();
    let first = chars.next()?;
    if !first.is_whitespace() && first != ',' && first != '^' {
        return None;
    }
    let mut tail = after_open;
    loop {
        tail = tail.trim_start_matches(|c: char| c.is_whitespace() || c == ',');
        if let Some(after_meta) = tail.strip_prefix('^') {
            if let Some(after_map) = after_meta.strip_prefix('{') {
                let mut depth = 1usize;
                let mut idx = 0usize;
                let mut it = after_map.char_indices();
                while let Some((i, ch)) = it.next() {
                    match ch {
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
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                idx = i + 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if idx == 0 {
                    return None;
                }
                tail = &after_map[idx..];
            } else {
                tail = after_meta.trim_start_matches(|c: char| {
                    !c.is_whitespace() && !matches!(c, ',' | '(' | ')' | '[' | ']' | '{' | '}')
                });
            }
            continue;
        }
        break;
    }
    let sym: String = tail
        .chars()
        .take_while(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    ',' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';' | '\\'
                )
        })
        .collect();
    (!sym.is_empty()).then_some(sym)
}

fn parse_entry_with(
    parser: &mut Parser,
    path: &Path,
    src: &str,
    macros: &DefMacros,
) -> Result<(Option<FileNsInfo>, bool), String> {
    let tree = parser
        .parse(src, None)
        .ok_or_else(|| format!("failed to parse {}", path.display()))?;
    let root = tree.root_node();
    let has_error = root.has_error();

    let mut ns_name: Option<String> = None;
    let mut requires = BTreeSet::new();
    let mut imports = BTreeSet::new();
    let mut has_tests = false;
    let mut defs = BTreeMap::new();

    for form in clj_forms(root, src) {
        if form.kind() != "list_lit" {
            continue;
        }
        let items = clj_forms(form, src);
        let Some(head) = items.first() else {
            continue;
        };
        let Some(head_sym) = symbol_text(*head, src) else {
            continue;
        };
        let head_short = head_sym.rsplit('/').next().unwrap_or(head_sym);

        match head_short {
            "ns" => {
                if ns_name.is_none()
                    && let Some(name_node) = items.get(1)
                    && let Some(sym) = symbol_text(*name_node, src)
                {
                    ns_name = Some(sym.to_string());
                    for clause in &items[2..] {
                        extract_ns_clause(*clause, src, &mut requires, &mut imports);
                    }
                }
            }
            "require" | "use" => {
                let is_use = head_short == "use";
                let mut specs = Vec::new();
                for spec in &items[1..] {
                    parse_libspec(*spec, src, None, is_use, &mut specs);
                }
                for spec in specs {
                    if !spec.alias_only {
                        requires.insert(spec.ns);
                    }
                }
            }
            "import" => {
                for spec in &items[1..] {
                    extract_import_spec(*spec, src, &mut imports);
                }
            }
            h if is_builtin_def_head(h) || macros.is_def(h) => {
                has_tests |= matches!(head_short, "deftest" | "defspec") || macros.is_test(h);
                if let Some(sym) = items.get(1).and_then(|n| symbol_text(*n, src)) {
                    defs.insert(
                        sym.to_string(),
                        DefInfo {
                            kind: head_short.to_string(),
                            name: sym.to_string(),
                            fingerprint: definition_hash(form, src),
                        },
                    );
                    if head_short == "defprotocol" {
                        for sig in &items[2..] {
                            if sig.kind() == "list_lit" {
                                let sig_items = clj_forms(*sig, src);
                                if let Some(msym) =
                                    sig_items.first().and_then(|n| symbol_text(*n, src))
                                {
                                    defs.insert(
                                        msym.to_string(),
                                        DefInfo {
                                            kind: "defprotocol-method".to_string(),
                                            name: msym.to_string(),
                                            fingerprint: definition_hash(*sig, src),
                                        },
                                    );
                                }
                            }
                        }
                    }
                }
            }
            "defmethod" => {
                if let (Some(sym), Some(dispatch)) = (
                    items.get(1).and_then(|n| symbol_text(*n, src)),
                    items.get(2).map(|n| normalize_ws(node_text(*n, src))),
                ) {
                    let key = format!("defmethod:{sym}:{dispatch}");
                    defs.insert(
                        key.clone(),
                        DefInfo {
                            kind: "defmethod".to_string(),
                            name: sym.to_string(),
                            fingerprint: definition_hash(form, src),
                        },
                    );
                }
            }
            _ => {}
        }
    }

    collect_dynamic_requires(root, src, &mut requires);

    let Some(ns_name) = ns_name else {
        return Ok((None, has_error));
    };
    requires.remove(&ns_name);
    imports.remove(&ns_name);
    Ok((
        Some(FileNsInfo {
            path: path.to_path_buf(),
            ns_name,
            requires,
            imports,
            has_tests,
            defs,
        }),
        has_error,
    ))
}

fn definition_hash(form: Node, src: &str) -> String {
    hex_digest(&Sha256::digest(
        normalize_ws(node_text(form, src)).as_bytes(),
    ))
}

pub(crate) fn node_text<'a>(node: Node<'a>, src: &'a str) -> &'a str {
    &src[node.byte_range()]
}

pub(crate) fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn symbol_text<'a>(node: Node<'a>, src: &'a str) -> Option<&'a str> {
    if node.kind() == "sym_lit" {
        let mut cursor = node.walk();
        let mut start = None;
        let mut end = None;
        for child in node.named_children(&mut cursor) {
            if matches!(
                child.kind(),
                "meta_lit" | "old_meta_lit" | "comment" | "dis_expr"
            ) {
                continue;
            }
            if start.is_none() {
                start = Some(child.start_byte());
            }
            end = Some(child.end_byte());
        }
        if let (Some(s), Some(e)) = (start, end) {
            return Some(&src[s..e]);
        }
        return Some(node_text(node, src));
    }
    if node.kind() == "quoting_lit"
        && let Some(val) = node.child_by_field_name("value")
    {
        return symbol_text(val, src);
    }
    None
}

pub(crate) fn keyword_text<'a>(node: Node<'a>, src: &'a str) -> Option<&'a str> {
    if node.kind() == "kwd_lit" {
        return Some(node_text(node, src));
    }
    None
}

/// Child forms the JVM reader sees, excluding comments, discards, and attached metadata prefixes.
///
/// In `tree-sitter-clojure`, `^meta form` attaches `meta_lit` / `old_meta_lit` as leading children
/// of `form` (e.g. `list_lit`, `vec_lit`, `sym_lit`, `read_cond_lit`) rather than wrapping `form`;
/// `meta_lit`'s own `"value"` field is the metadata expression itself, so it must be skipped here.
pub(crate) fn clj_forms<'a>(container: Node<'a>, src: &'a str) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    push_clj_forms(container, src, &mut out);
    out
}

fn push_clj_forms<'a>(container: Node<'a>, src: &'a str, out: &mut Vec<Node<'a>>) {
    let mut cursor = container.walk();
    for child in container.named_children(&mut cursor) {
        if matches!(
            child.kind(),
            "comment" | "dis_expr" | "meta_lit" | "old_meta_lit"
        ) {
            continue;
        }
        let splice = child.kind() == "splicing_read_cond_lit";
        if splice || child.kind() == "read_cond_lit" {
            let Some(selected) = resolve_reader_cond(child, src) else {
                continue;
            };
            if !splice {
                out.push(selected);
            } else if matches!(selected.kind(), "vec_lit" | "list_lit") {
                push_clj_forms(selected, src, out);
            }
        } else {
            out.push(child);
        }
    }
}

/// Pick the first matching feature as the JVM reader does, even if it is :default
/// before :clj. The selected value may itself be a reader conditional.
fn resolve_reader_cond<'a>(mut cond: Node<'a>, src: &'a str) -> Option<Node<'a>> {
    loop {
        let mut cursor = cond.walk();
        let mut items = cond
            .children_by_field_name("value", &mut cursor)
            .filter(|ch| {
                !matches!(
                    ch.kind(),
                    "comment" | "dis_expr" | "meta_lit" | "old_meta_lit"
                )
            });
        let selected = loop {
            let feature = items.next()?;
            let value = items.next()?;
            if matches!(keyword_text(feature, src), Some(":clj" | ":default")) {
                break value;
            }
        };
        if selected.kind() != "read_cond_lit" {
            return Some(selected);
        }
        cond = selected;
    }
}

pub(crate) fn unwrap_quoted<'a>(node: Node<'a>, src: &'a str) -> Node<'a> {
    if node.kind() == "quoting_lit"
        && let Some(val) = node.child_by_field_name("value")
    {
        return val;
    }
    if node.kind() == "list_lit" {
        let items = clj_forms(node, src);
        if items.len() == 2
            && items
                .first()
                .and_then(|n| symbol_text(*n, src))
                .is_some_and(|s| s == "quote" || s == "clojure.core/quote")
        {
            return items[1];
        }
    }
    node
}

fn quoted_symbol_text<'a>(node: Node<'a>, src: &'a str) -> Option<&'a str> {
    if node.kind() == "quoting_lit"
        && let Some(val) = node.child_by_field_name("value")
        && val.kind() == "sym_lit"
    {
        return symbol_text(val, src);
    }
    if node.kind() == "list_lit" {
        let items = clj_forms(node, src);
        if items.len() == 2
            && items
                .first()
                .and_then(|n| symbol_text(*n, src))
                .is_some_and(|s| s == "quote" || s == "clojure.core/quote")
            && items[1].kind() == "sym_lit"
        {
            return symbol_text(items[1], src);
        }
    }
    None
}

fn collect_dynamic_requires(node: Node<'_>, src: &str, requires: &mut BTreeSet<String>) {
    if matches!(
        node.kind(),
        "str_lit"
            | "num_lit"
            | "char_lit"
            | "nil_lit"
            | "bool_lit"
            | "regex_lit"
            | "comment"
            | "dis_expr"
            | "kwd_lit"
            | "sym_lit"
            | "quoting_lit"
    ) {
        return;
    }
    let items = clj_forms(node, src);
    if node.kind() == "list_lit"
        && let Some(head) = items.first().and_then(|n| symbol_text(*n, src))
    {
        let head_short = head.rsplit('/').next().unwrap_or(head);
        if head_short == "requiring-resolve"
            && let Some(arg) = items.get(1)
            && let Some(sym) = quoted_symbol_text(*arg, src)
            && let Some((ns_part, name_part)) = sym.split_once('/')
            && !ns_part.is_empty()
            && !name_part.is_empty()
        {
            requires.insert(ns_part.to_string());
        }
    }
    for child in items {
        collect_dynamic_requires(child, src, requires);
    }
}

fn extract_ns_clause(
    clause: Node<'_>,
    src: &str,
    requires: &mut BTreeSet<String>,
    imports: &mut BTreeSet<String>,
) {
    if clause.kind() != "list_lit" {
        return;
    }
    let items = clj_forms(clause, src);
    let Some(first) = items.first() else {
        return;
    };
    let head = keyword_text(*first, src).or_else(|| symbol_text(*first, src));
    match head {
        Some(":require") | Some("require") => {
            let mut specs = Vec::new();
            for spec in &items[1..] {
                parse_libspec(*spec, src, None, false, &mut specs);
            }
            for spec in specs {
                if !spec.alias_only {
                    requires.insert(spec.ns);
                }
            }
        }
        Some(":use") | Some("use") => {
            let mut specs = Vec::new();
            for spec in &items[1..] {
                parse_libspec(*spec, src, None, true, &mut specs);
            }
            for spec in specs {
                if !spec.alias_only {
                    requires.insert(spec.ns);
                }
            }
        }
        Some(":import") | Some("import") => {
            for spec in &items[1..] {
                extract_import_spec(*spec, src, imports);
            }
        }
        _ => {}
    }
}

pub(crate) fn extract_import_spec(node: Node<'_>, src: &str, imports: &mut BTreeSet<String>) {
    let node = unwrap_quoted(node, src);
    if node.kind() == "sym_lit"
        && let Some(sym) = symbol_text(node, src)
    {
        imports.insert(sym.to_string());
        if let Some((pkg, _cls)) = sym.rsplit_once('.')
            && !pkg.is_empty()
        {
            imports.insert(pkg.to_string());
        }
        return;
    }
    if matches!(node.kind(), "vec_lit" | "list_lit") {
        let items = clj_forms(node, src);
        let Some(pkg) = items
            .first()
            .filter(|n| n.kind() == "sym_lit")
            .and_then(|n| symbol_text(*n, src))
        else {
            return;
        };
        if items.len() == 1 {
            imports.insert(pkg.to_string());
            if let Some((parent, _)) = pkg.rsplit_once('.')
                && !parent.is_empty()
            {
                imports.insert(parent.to_string());
            }
            return;
        }
        imports.insert(pkg.to_string());
        for cls_node in &items[1..] {
            if cls_node.kind() == "sym_lit"
                && let Some(cls) = symbol_text(*cls_node, src)
            {
                imports.insert(format!("{pkg}.{cls}"));
            }
        }
    }
}

/// Shared Clojure `:require` / `:use` / `(require ...)` / `(use ...)` libspec extractor used by
/// both `ns_graph` and `code_intel`. Handles prefix lists, quoted libspecs, standalone unary flags
/// (`:reload`, `:reload-all`, `:verbose`), `:as`, `:as-alias`, `:refer`, `:only`, `:exclude`, and
/// `:rename`.
pub(crate) fn parse_libspec(
    node: Node<'_>,
    src: &str,
    prefix: Option<&str>,
    is_use: bool,
    out: &mut Vec<RequireSpec>,
) {
    let node = unwrap_quoted(node, src);
    if keyword_text(node, src).is_some() {
        return;
    }
    let join = |sym: &str| match prefix {
        Some(p) => format!("{p}.{sym}"),
        None => sym.to_string(),
    };
    if node.kind() == "sym_lit"
        && let Some(sym) = symbol_text(node, src)
    {
        out.push(RequireSpec {
            ns: join(sym),
            refer_all: is_use,
            ..Default::default()
        });
        return;
    }
    if !matches!(node.kind(), "vec_lit" | "list_lit") {
        return;
    }
    let items = clj_forms(node, src);
    let Some(head_sym) = items
        .first()
        .map(|n| unwrap_quoted(*n, src))
        .filter(|n| n.kind() == "sym_lit")
        .and_then(|n| symbol_text(n, src))
    else {
        return;
    };
    let is_prefix = prefix.is_none()
        && items.len() > 1
        && items[1..].iter().all(|it| {
            let u = unwrap_quoted(*it, src);
            matches!(u.kind(), "vec_lit" | "list_lit" | "sym_lit")
        });
    if is_prefix {
        for sub in &items[1..] {
            parse_libspec(*sub, src, Some(head_sym), is_use, out);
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
    while i < items.len() {
        let key = keyword_text(items[i], src);
        if matches!(key, Some(":reload" | ":reload-all" | ":verbose")) {
            i += 1;
            continue;
        }
        let Some(val) = items.get(i + 1).copied() else {
            break;
        };
        let val = unwrap_quoted(val, src);
        match key {
            Some(":as") | Some(":as-alias") => {
                if key == Some(":as-alias") {
                    spec.alias_only = true;
                }
                if val.kind() == "sym_lit"
                    && let Some(a) = symbol_text(val, src)
                {
                    spec.alias = Some(a.to_string());
                }
            }
            Some(":refer") | Some(":only") => {
                if keyword_text(val, src) == Some(":all") {
                    spec.refer_all = true;
                } else if matches!(val.kind(), "vec_lit" | "list_lit") {
                    for r in clj_forms(val, src) {
                        let r = unwrap_quoted(r, src);
                        if r.kind() == "sym_lit"
                            && let Some(s) = symbol_text(r, src)
                        {
                            spec.refer.push(s.to_string());
                        }
                    }
                    if key == Some(":only") {
                        only_seen = true;
                    }
                }
            }
            Some(":exclude") => {
                if matches!(val.kind(), "vec_lit" | "list_lit") {
                    for ex in clj_forms(val, src) {
                        let ex = unwrap_quoted(ex, src);
                        if ex.kind() == "sym_lit"
                            && let Some(s) = symbol_text(ex, src)
                        {
                            spec.exclude.insert(s.to_string());
                        }
                    }
                }
            }
            Some(":rename") if val.kind() == "map_lit" => {
                let kv = clj_forms(val, src);
                for pair in kv.chunks(2) {
                    if let [from, to] = pair {
                        let (from, to) = (unwrap_quoted(*from, src), unwrap_quoted(*to, src));
                        if from.kind() == "sym_lit"
                            && to.kind() == "sym_lit"
                            && let (Some(from), Some(to)) =
                                (symbol_text(from, src), symbol_text(to, src))
                        {
                            spec.rename.insert(from.to_string(), to.to_string());
                        }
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
    out.push(spec);
}

#[derive(Debug, Clone, Default)]
pub struct AstDiff {
    pub unmap_syms: Vec<String>,
    pub remove_methods: Vec<(String, String)>,
    pub protocol_or_type_changed: bool,
    pub has_defonce: bool,
    /// `defonce` vars whose defining form changed. They are never unmapped automatically, so the
    /// warm JVM keeps the value created by the previous form.
    pub changed_defonce: Vec<String>,
}

pub fn diff_defs(prev: &BTreeMap<String, DefInfo>, curr: &BTreeMap<String, DefInfo>) -> AstDiff {
    let mut diff = AstDiff {
        has_defonce: curr.values().any(|d| d.kind == "defonce"),
        ..Default::default()
    };

    for (key, old) in prev {
        match curr.get(key) {
            None => {
                if old.kind == "defmethod" {
                    if let Some(dispatch) = key.strip_prefix(&format!("defmethod:{}:", old.name)) {
                        diff.remove_methods
                            .push((old.name.clone(), dispatch.to_string()));
                    }
                } else {
                    if matches!(
                        old.kind.as_str(),
                        "defprotocol" | "defprotocol-method" | "deftype" | "defrecord"
                    ) {
                        diff.protocol_or_type_changed = true;
                    }
                    diff.unmap_syms.push(old.name.clone());
                }
            }
            Some(new) => {
                if old.fingerprint != new.fingerprint {
                    if new.kind == "defonce" {
                        diff.changed_defonce.push(new.name.clone());
                    }
                    if old.kind == "defmulti" || new.kind == "defmulti" {
                        diff.unmap_syms.push(new.name.clone());
                    } else if matches!(old.kind.as_str(), "defprotocol" | "deftype" | "defrecord")
                        || matches!(new.kind.as_str(), "defprotocol" | "deftype" | "defrecord")
                    {
                        diff.protocol_or_type_changed = true;
                    }
                }
            }
        }
    }
    diff.unmap_syms.sort();
    diff.unmap_syms.dedup();
    diff.remove_methods.sort();
    diff.remove_methods.dedup();
    diff.changed_defonce.sort();
    diff
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn reuses_only_identical_sources_and_rebuilds_edges_and_exclusions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cache = root.join("index");
        fs::create_dir_all(root.join("src/lib")).unwrap();
        let file = root.join("src/lib/core.cljc");
        let original = "(ns lib.core) (defn f [] \"private literal\")";
        fs::write(&file, original).unwrap();
        fs::write(root.join("src/no_ns.clj"), "(+ 1 2)").unwrap();
        fs::write(
            root.join("src/check.clj"),
            "(ns check (:require [lib.core])) (deftest t)",
        )
        .unwrap();
        symlink(root, root.join("src/lib/cycle")).unwrap();
        let scan = |excluded: BTreeSet<String>, expected: usize| {
            let mut parsed = 0;
            let graph = scan_with_cache(
                root,
                &["src".into(), "src/lib".into()],
                &excluded,
                Some(&cache),
                |path, src| {
                    parsed += 1;
                    parse_clojure_entry(path, src)
                },
            )
            .unwrap();
            assert_eq!(parsed, expected);
            assert_eq!(
                graph.file_hashes,
                crate::daemon::compute_workspace_file_hashes(root, &graph)
            );
            graph
        };
        let first = scan(BTreeSet::new(), 3);
        assert_eq!(first.file_hashes.len(), 2);
        assert!(first.test_namespaces.contains("check"));
        assert!(first.deps["check"].contains("lib.core"));
        assert!(
            !fs::read_to_string(&cache)
                .unwrap()
                .contains("private literal")
        );
        assert_eq!(
            fs::metadata(&cache).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let hit = scan(BTreeSet::from(["check".into()]), 0);
        assert!(hit.test_namespaces.is_empty());
        assert_eq!(hit.files_by_ns["lib.core"].path, file);
        assert_eq!(
            hit.files_by_ns["lib.core"].defs,
            first.files_by_ns["lib.core"].defs
        );

        let mtime = fs::metadata(&file).unwrap().modified().unwrap();
        fs::write(&file, original.replace("core", "more")).unwrap();
        fs::File::open(&file).unwrap().set_modified(mtime).unwrap();
        let changed = scan(BTreeSet::new(), 1);
        assert!(changed.deps["check"].is_empty());
        assert_ne!(first.file_hashes, changed.file_hashes);
        fs::write(&file, original).unwrap();
        assert_eq!(scan(BTreeSet::new(), 1).deps, first.deps);
        fs::remove_file(&file).unwrap();
        assert!(scan(BTreeSet::new(), 0).deps["check"].is_empty());
        assert!(!fs::read_to_string(&cache).unwrap().contains("core.cljc"));
    }

    #[test]
    fn corrupt_or_unwritable_cache_never_blocks_analysis() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join("app.clj"), "(ns app)").unwrap();
        let cache = root.join("bad");
        fs::write(&cache, "{").unwrap();
        for path in [Some(cache.as_path()), Some(root), None] {
            let graph = scan_with_cache(
                root,
                &[".".into()],
                &BTreeSet::new(),
                path,
                parse_clojure_entry,
            )
            .unwrap();
            assert!(graph.all_namespaces.contains("app"));
        }
        assert!(serde_json::from_str::<ParseCache>(&fs::read_to_string(cache).unwrap()).is_ok());
    }
}
