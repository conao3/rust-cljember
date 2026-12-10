use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use tree_sitter::{Node, Parser};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefInfo {
    pub kind: String,
    pub name: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct FileNsInfo {
    pub path: PathBuf,
    pub ns_name: String,
    pub requires: BTreeSet<String>,
    pub has_tests: bool,
    pub defs: BTreeMap<String, DefInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct ProjectNsGraph {
    pub files_by_ns: BTreeMap<String, FileNsInfo>,
    pub ns_by_rel_path: BTreeMap<String, String>,
    pub all_namespaces: BTreeSet<String>,
    pub deps: BTreeMap<String, BTreeSet<String>>,
    pub test_namespaces: BTreeSet<String>,
}

pub fn scan_project_graph(
    project_dir: &Path,
    active_paths: &[String],
    exclude_test_ns: &BTreeSet<String>,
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

    for path in files {
        let src = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        if let Some(info) = parse_clojure_file(&path, &src)? {
            let rel = path
                .strip_prefix(project_dir)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            graph.ns_by_rel_path.insert(rel, info.ns_name.clone());
            graph.all_namespaces.insert(info.ns_name.clone());
            if info.has_tests && !exclude_test_ns.contains(&info.ns_name) {
                graph.test_namespaces.insert(info.ns_name.clone());
            }
            graph.files_by_ns.insert(info.ns_name.clone(), info);
        }
    }

    for (ns, info) in &graph.files_by_ns {
        let in_project_deps: BTreeSet<String> = info
            .requires
            .iter()
            .filter(|req| *req != ns && graph.all_namespaces.contains(*req))
            .cloned()
            .collect();
        graph.deps.insert(ns.clone(), in_project_deps);
    }

    Ok(graph)
}

fn collect_clj_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir entry error: {e}"))?;
        let p = entry.path();
        if let Some(name) = p.file_name().and_then(|s| s.to_str())
            && name.starts_with('.')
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

pub fn parse_clojure_file(path: &Path, src: &str) -> Result<Option<FileNsInfo>, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_clojure::LANGUAGE.into())
        .map_err(|e| format!("tree-sitter-clojure language error: {e}"))?;
    let tree = parser
        .parse(src, None)
        .ok_or_else(|| format!("failed to parse {}", path.display()))?;
    let root = tree.root_node();

    let mut ns_name: Option<String> = None;
    let mut requires = BTreeSet::new();
    let mut has_tests = false;
    let mut defs = BTreeMap::new();

    let mut top_forms = Vec::new();
    expand_clj_forms(root, src, &mut top_forms);

    for form in top_forms {
        if form.kind() != "list_lit" {
            continue;
        }
        let mut items = Vec::new();
        expand_clj_forms(form, src, &mut items);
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
                        extract_ns_clause(*clause, src, &mut requires);
                    }
                }
            }
            "deftest" | "defspec" => {
                has_tests = true;
                if let Some(sym) = items.get(1).and_then(|n| symbol_text(*n, src)) {
                    let fp = normalize_ws(node_text(form, src));
                    defs.insert(
                        sym.to_string(),
                        DefInfo {
                            kind: head_short.to_string(),
                            name: sym.to_string(),
                            fingerprint: fp,
                        },
                    );
                }
            }
            "defn" | "defn-" | "def" | "defmacro" | "defmulti" | "defprotocol" | "deftype"
            | "defrecord" | "defonce" => {
                if let Some(sym) = items.get(1).and_then(|n| symbol_text(*n, src)) {
                    let fp = normalize_ws(node_text(form, src));
                    defs.insert(
                        sym.to_string(),
                        DefInfo {
                            kind: head_short.to_string(),
                            name: sym.to_string(),
                            fingerprint: fp,
                        },
                    );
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
                            fingerprint: normalize_ws(node_text(form, src)),
                        },
                    );
                }
            }
            _ => {}
        }
    }

    let Some(ns_name) = ns_name else {
        return Ok(None);
    };
    requires.remove(&ns_name);
    Ok(Some(FileNsInfo {
        path: path.to_path_buf(),
        ns_name,
        requires,
        has_tests,
        defs,
    }))
}

pub(crate) fn node_text<'a>(node: Node<'a>, src: &'a str) -> &'a str {
    &src[node.byte_range()]
}

pub(crate) fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn unwrap_meta<'a>(mut node: Node<'a>) -> Node<'a> {
    loop {
        if (node.kind() == "meta_lit" || node.kind() == "old_meta_lit")
            && let Some(val) = node.child_by_field_name("value")
        {
            node = val;
            continue;
        }
        break;
    }
    node
}

pub(crate) fn symbol_text<'a>(node: Node<'a>, src: &'a str) -> Option<&'a str> {
    let n = unwrap_meta(node);
    if n.kind() == "sym_lit" {
        let mut cursor = n.walk();
        let mut start = None;
        let mut end = None;
        for child in n.named_children(&mut cursor) {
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
        return Some(node_text(n, src));
    }
    if n.kind() == "quoting_lit"
        && let Some(val) = n.child_by_field_name("value")
    {
        return symbol_text(val, src);
    }
    None
}

pub(crate) fn keyword_text<'a>(node: Node<'a>, src: &'a str) -> Option<&'a str> {
    let n = unwrap_meta(node);
    if n.kind() == "kwd_lit" {
        return Some(node_text(n, src));
    }
    None
}

/// Expand child forms of a container node while evaluating `#?(:clj ... :default ...)`
/// and `#?@(:clj [...] :default [...])` reader conditionals for JVM `:clj`.
fn expand_clj_forms<'a>(container: Node<'a>, src: &'a str, out: &mut Vec<Node<'a>>) {
    let mut cursor = container.walk();
    for child in container.named_children(&mut cursor) {
        if matches!(child.kind(), "comment" | "dis_expr") {
            continue;
        }
        let child = unwrap_meta(child);
        if child.kind() == "read_cond_lit" {
            if let Some(selected) = select_reader_cond_branch(child, src) {
                out.push(unwrap_meta(selected));
            }
        } else if child.kind() == "splicing_read_cond_lit" {
            if let Some(selected) = select_reader_cond_branch(child, src) {
                let selected = unwrap_meta(selected);
                if matches!(selected.kind(), "vec_lit" | "list_lit") {
                    expand_clj_forms(selected, src, out);
                } else {
                    out.push(selected);
                }
            }
        } else {
            out.push(child);
        }
    }
}

pub(crate) fn select_reader_cond_branch<'a>(cond_node: Node<'a>, src: &'a str) -> Option<Node<'a>> {
    let mut cursor = cond_node.walk();
    let items: Vec<Node<'a>> = cond_node
        .children_by_field_name("value", &mut cursor)
        .filter(|ch| !matches!(ch.kind(), "comment" | "dis_expr"))
        .collect();
    let mut default_branch = None;
    let mut i = 0;
    while i + 1 < items.len() {
        let feat = keyword_text(items[i], src);
        let form = items[i + 1];
        if feat == Some(":clj") {
            return Some(form);
        }
        if feat == Some(":default") && default_branch.is_none() {
            default_branch = Some(form);
        }
        i += 2;
    }
    default_branch
}

fn extract_ns_clause(clause: Node<'_>, src: &str, out: &mut BTreeSet<String>) {
    let clause = unwrap_meta(clause);
    if clause.kind() != "list_lit" {
        return;
    }
    let mut items = Vec::new();
    expand_clj_forms(clause, src, &mut items);
    let Some(first) = items.first() else {
        return;
    };
    let head = keyword_text(*first, src).or_else(|| symbol_text(*first, src));
    if !matches!(head, Some(":require") | Some(":use")) {
        return;
    }
    for spec in &items[1..] {
        extract_libspec(*spec, src, None, out);
    }
}

fn extract_libspec(node: Node<'_>, src: &str, prefix: Option<&str>, out: &mut BTreeSet<String>) {
    let node = unwrap_meta(node);
    if let Some(sym) = symbol_text(node, src) {
        let full = match prefix {
            Some(p) => format!("{p}.{sym}"),
            None => sym.to_string(),
        };
        out.insert(full);
        return;
    }
    if matches!(node.kind(), "vec_lit" | "list_lit") {
        let mut items = Vec::new();
        expand_clj_forms(node, src, &mut items);
        let Some(first) = items.first() else {
            return;
        };
        let Some(head_sym) = symbol_text(*first, src) else {
            return;
        };
        // Check if this is a prefix list: [clojure.tools [cli :as cli] [reader :as r]] or [clojure.tools cli reader]
        let has_nested = items.len() > 1
            && items[1..].iter().all(|it| {
                let it = unwrap_meta(*it);
                matches!(it.kind(), "vec_lit" | "list_lit" | "sym_lit")
            });
        if has_nested && prefix.is_none() {
            for sub in &items[1..] {
                extract_libspec(*sub, src, Some(head_sym), out);
            }
        } else {
            let full = match prefix {
                Some(p) => format!("{p}.{head_sym}"),
                None => head_sym.to_string(),
            };
            out.insert(full);
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct AstDiff {
    pub unmap_syms: Vec<String>,
    pub remove_methods: Vec<(String, String)>,
    pub protocol_or_type_changed: bool,
    pub has_defonce: bool,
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
                    diff.unmap_syms.push(old.name.clone());
                }
            }
            Some(new) => {
                if old.fingerprint != new.fingerprint {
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
    diff
}
