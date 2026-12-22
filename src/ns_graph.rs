use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileNsInfo {
    #[serde(skip)]
    pub path: PathBuf,
    pub ns_name: String,
    pub requires: BTreeSet<String>,
    pub has_tests: bool,
    pub defs: BTreeMap<String, DefInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct ProjectNsGraph {
    /// Hash the same bytes that produced the graph, even if a file changes during JVM startup.
    pub file_hashes: BTreeMap<String, String>,
    pub files_by_ns: BTreeMap<String, FileNsInfo>,
    pub ns_by_rel_path: BTreeMap<String, String>,
    pub all_namespaces: BTreeSet<String>,
    pub deps: BTreeMap<String, BTreeSet<String>>,
    pub test_namespaces: BTreeSet<String>,
}

// Bump the cache version when namespace extraction semantics change. The file is a
// disposable parse cache, never a record of what was successfully loaded into the JVM.
type ParseCache = BTreeMap<String, (String, Option<FileNsInfo>)>;

fn write_cache(path: &Path, entries: &ParseCache) -> std::io::Result<()> {
    let temp = path.with_extension(format!("graph-{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec(entries)?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&temp)?;
    let result = file
        .write_all(&bytes)
        .and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub fn scan_project_graph(
    project_dir: &Path,
    active_paths: &[String],
    exclude_test_ns: &BTreeSet<String>,
) -> Result<ProjectNsGraph, String> {
    let cache = project_hash(project_dir)
        .and_then(|(_, id)| Ok(runtime_dir()?.join(format!("{id}.graph-v2"))))
        .ok();
    let mut parser = clojure_parser()?;
    scan_with_cache(
        project_dir,
        active_paths,
        exclude_test_ns,
        cache.as_deref(),
        |path, src| parse_with(&mut parser, path, src),
    )
}

fn scan_with_cache(
    project_dir: &Path,
    active_paths: &[String],
    exclude_test_ns: &BTreeSet<String>,
    cache_path: Option<&Path>,
    mut parse: impl FnMut(&Path, &str) -> Result<Option<FileNsInfo>, String>,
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
        let src = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let digest = hex_digest(&Sha256::digest(src.as_bytes()));
        let info = match previous.remove(&rel) {
            Some((hash, info)) if hash == digest => info,
            _ => {
                dirty = true;
                parse(&path, &src)?
            }
        };
        current.insert(rel, (digest, info));
    }
    if (dirty || !previous.is_empty())
        && let Some(path) = cache_path
    {
        let _ = write_cache(path, &current);
    }

    // Reapply classpath membership and test exclusions on every scan, including cache hits.
    for (rel, (digest, info)) in current {
        if let Some(mut info) = info {
            info.path = project_dir.join(&rel);
            graph.file_hashes.insert(rel.clone(), digest);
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
    parse_with(&mut clojure_parser()?, path, src)
}

fn clojure_parser() -> Result<Parser, String> {
    let mut parser = Parser::new();
    parser
        .set_language(&tree_sitter_clojure::LANGUAGE.into())
        .map_err(|e| format!("tree-sitter-clojure language error: {e}"))?;
    Ok(parser)
}

fn parse_with(parser: &mut Parser, path: &Path, src: &str) -> Result<Option<FileNsInfo>, String> {
    let tree = parser
        .parse(src, None)
        .ok_or_else(|| format!("failed to parse {}", path.display()))?;
    let root = tree.root_node();

    let mut ns_name: Option<String> = None;
    let mut requires = BTreeSet::new();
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
                        extract_ns_clause(*clause, src, &mut requires);
                    }
                }
            }
            "deftest" | "defspec" | "defn" | "defn-" | "def" | "defmacro" | "defmulti"
            | "defprotocol" | "deftype" | "defrecord" | "defonce" => {
                has_tests |= matches!(head_short, "deftest" | "defspec");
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

/// Child forms the JVM reader sees, excluding comments, discards, and metadata.
pub(crate) fn clj_forms<'a>(container: Node<'a>, src: &'a str) -> Vec<Node<'a>> {
    let mut out = Vec::new();
    push_clj_forms(container, src, &mut out);
    out
}

fn push_clj_forms<'a>(container: Node<'a>, src: &'a str, out: &mut Vec<Node<'a>>) {
    let mut cursor = container.walk();
    for child in container.named_children(&mut cursor) {
        let child = unwrap_meta(child);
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
                break unwrap_meta(value);
            }
        };
        if selected.kind() != "read_cond_lit" {
            return Some(selected);
        }
        cond = selected;
    }
}

fn extract_ns_clause(clause: Node<'_>, src: &str, out: &mut BTreeSet<String>) {
    let clause = unwrap_meta(clause);
    if clause.kind() != "list_lit" {
        return;
    }
    let items = clj_forms(clause, src);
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
        let items = clj_forms(node, src);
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
        } else if !items[1..]
            .as_chunks::<2>()
            .0
            .iter()
            .any(|option| keyword_text(option[0], src) == Some(":as-alias"))
        {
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
                    parse_clojure_file(path, src)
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
                parse_clojure_file,
            )
            .unwrap();
            assert!(graph.all_namespaces.contains("app"));
        }
        assert!(serde_json::from_str::<ParseCache>(&fs::read_to_string(cache).unwrap()).is_ok());
    }
}
