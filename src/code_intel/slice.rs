//! `code slice`: seed definitions, 1-hop call graph, and windowed line-numbered excerpts.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;
use tree_sitter::{Node, Parser};

use super::keyword_flow::{
    Ctx, KeyFlow, KeyRole, KeySpec, KeyWalker, key_flow_line, keyword_flows, query_keys,
};
use super::scan::{
    FileIntel, ProjectIntel, RichDef, head_short, new_parser, path_rank, scan_project, split_sym,
    truncate_chars,
};
use crate::deps_edn::ProjectConfig;
use crate::ns_graph::{clj_forms, keyword_text, normalize_ws, symbol_text};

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
    let mut seen = BTreeSet::new();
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
            if seen.insert(def_id(d)) {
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

pub(super) const LET_LIKE: &[&str] = &[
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

pub(super) const FN_LIKE: &[&str] = &[
    "fn",
    "fn*",
    "defn",
    "defn-",
    "defmacro",
    "defmethod",
    "letfn",
];

/// Collects the distinct symbols a form references, in source order, resolving locals by
/// lexical scope. Strings, comments, keywords, quoted forms, metadata, and CLJS-only
/// reader-conditional branches are skipped.
struct RefWalker<'a> {
    src: &'a str,
    /// Unqualified locals visible at the current position, innermost last.
    scope: Vec<&'a str>,
    seen: BTreeSet<&'a str>,
    out: Vec<String>,
}

impl<'a> RefWalker<'a> {
    fn visit(&mut self, node: Node<'a>) {
        match node.kind() {
            "sym_lit" => {
                if let Some(s) = symbol_text(node, self.src)
                    && !self.scope.contains(&s)
                    && self.seen.insert(s)
                {
                    self.out.push(s.to_string());
                }
            }
            "str_lit" | "num_lit" | "char_lit" | "nil_lit" | "bool_lit" | "regex_lit"
            | "comment" | "dis_expr" | "kwd_lit" | "quoting_lit" => {}
            "list_lit" | "anon_fn_lit" => {
                let depth = self.scope.len();
                self.visit_list(&clj_forms(node, self.src));
                self.scope.truncate(depth);
            }
            _ => self.visit_all(&clj_forms(node, self.src)),
        }
    }

    fn visit_all(&mut self, nodes: &[Node<'a>]) {
        for n in nodes {
            self.visit(*n);
        }
    }

    /// Visit a call form; locals it binds stay on `scope` until the caller truncates it.
    fn visit_list(&mut self, items: &[Node<'a>]) {
        let Some((head_node, args)) = items.split_first() else {
            return;
        };
        self.visit(*head_node);
        // A local in call position shadows the binding macro of the same name.
        let head = head_short(items, self.src).filter(|h| !self.scope.contains(h));
        let binding_vec = args.first().filter(|v| v.kind() == "vec_lit");
        match (head, binding_vec) {
            (Some("letfn"), Some(fns)) => {
                let specs = clj_forms(*fns, self.src);
                let spec_items: Vec<_> = specs.iter().map(|s| clj_forms(*s, self.src)).collect();
                for name in spec_items.iter().filter_map(|s| s.first()) {
                    self.bind(*name);
                }
                for tail in spec_items.iter().filter_map(|s| s.get(1..)) {
                    let depth = self.scope.len();
                    self.visit_fn_tail(tail);
                    self.scope.truncate(depth);
                }
                self.visit_all(&args[1..]);
            }
            (Some(h), Some(bindings)) if LET_LIKE.contains(&h) => {
                let depth = self.scope.len();
                let pairs = clj_forms(*bindings, self.src);
                if h == "with-local-vars" {
                    // Every var is bound before any initializer runs.
                    for name in pairs.iter().step_by(2) {
                        self.bind(*name);
                    }
                }
                self.visit_bindings(&pairs, matches!(h, "for" | "doseq"));
                if matches!(h, "if-let" | "if-some") {
                    // The else branch does not see the binding.
                    let (then, other) = args[1..].split_at(1.min(args.len() - 1));
                    self.visit_all(then);
                    self.scope.truncate(depth);
                    self.visit_all(other);
                } else {
                    self.visit_all(&args[1..]);
                }
            }
            (Some(h), _) if FN_LIKE.contains(&h) && h != "letfn" => {
                let named = args.first().is_some_and(|n| n.kind() == "sym_lit");
                let skip = match h {
                    "defmethod" => 2,
                    "fn" | "fn*" => {
                        if named {
                            self.bind(args[0]);
                        }
                        usize::from(named)
                    }
                    _ => 1,
                };
                let (prefix, tail) = args.split_at(skip.min(args.len()));
                self.visit_all(prefix);
                self.visit_fn_tail(tail);
            }
            (Some("as->" | "catch"), _) => {
                for (i, arg) in args.iter().enumerate() {
                    if i == 1 && arg.kind() == "sym_lit" {
                        self.bind(*arg);
                    } else {
                        self.visit(*arg);
                    }
                }
            }
            _ => self.visit_all(args),
        }
    }

    /// Sequential `pattern init` pairs: an initializer never sees its own pattern's locals.
    fn visit_bindings(&mut self, items: &[Node<'a>], comprehension: bool) {
        for pair in items.chunks(2) {
            if let [pat, init] = pair {
                let modifier = keyword_text(*pat, self.src).filter(|_| comprehension);
                if modifier == Some(":let") && init.kind() == "vec_lit" {
                    self.visit_bindings(&clj_forms(*init, self.src), false);
                    continue;
                }
                self.visit(*init);
            }
            self.bind(pair[0]);
        }
    }

    /// Optional docstring/attribute map, then one `[params] body...` or several arity lists.
    fn visit_fn_tail(&mut self, tail: &[Node<'a>]) {
        let body = tail
            .iter()
            .position(|n| !matches!(n.kind(), "str_lit" | "map_lit"))
            .unwrap_or(tail.len());
        let (attrs, body) = tail.split_at(body);
        self.visit_all(attrs);
        if let Some((params, forms)) = body.split_first()
            && params.kind() == "vec_lit"
        {
            self.bind(*params);
            self.visit_all(forms);
            return;
        }
        for arity in body {
            let forms = clj_forms(*arity, self.src);
            match forms.split_first() {
                Some((params, forms))
                    if arity.kind() == "list_lit" && params.kind() == "vec_lit" =>
                {
                    let depth = self.scope.len();
                    self.bind(*params);
                    self.visit_all(forms);
                    self.scope.truncate(depth);
                }
                _ => self.visit(*arity),
            }
        }
    }

    fn bind_local(&mut self, sym: &'a str) {
        if sym != "&" && !sym.is_empty() && !sym.contains('/') {
            self.scope.push(sym);
        }
    }

    /// Bring the unqualified locals of a destructuring pattern into scope (`sym`, sequential
    /// `[a & rest :as all]`, or associative `{a :k, :keys [x ns/y :z], :syms [...], :strs [...],
    /// :as m, :or {x (default-fn)}}`), visiting lookup keys and `:or` defaults as references.
    fn bind(&mut self, pat: Node<'a>) {
        match pat.kind() {
            "sym_lit" => {
                if let Some(sym) = symbol_text(pat, self.src) {
                    self.bind_local(sym);
                }
            }
            // `&` and the `:as` keyword bind nothing themselves.
            "vec_lit" => {
                for item in clj_forms(pat, self.src) {
                    self.bind(item);
                }
            }
            "map_lit" => self.bind_map(&clj_forms(pat, self.src)),
            _ => self.visit(pat),
        }
    }

    fn bind_map(&mut self, items: &[Node<'a>]) {
        let depth = self.scope.len();
        let mut defaults = Vec::new();
        for pair in items.chunks(2) {
            let [k, v] = pair else {
                continue;
            };
            let Some(key) = keyword_text(*k, self.src) else {
                self.visit(*v);
                self.bind(*k);
                continue;
            };
            match split_sym(key.trim_start_matches(':')).1 {
                "or" if v.kind() == "map_lit" => defaults = clj_forms(*v, self.src),
                "as" => self.bind(*v),
                "keys" | "syms" | "strs" if v.kind() == "vec_lit" => {
                    for elem in clj_forms(*v, self.src) {
                        if let Some(s) =
                            symbol_text(elem, self.src).or_else(|| keyword_text(elem, self.src))
                        {
                            self.bind_local(split_sym(s.trim_start_matches(':')).1);
                        }
                    }
                }
                _ => {}
            }
        }
        // A default never sees the local it is the default of.
        for pair in defaults.chunks(2) {
            let [k, v] = pair else {
                continue;
            };
            let own = symbol_text(*k, self.src);
            let bound = self.scope.split_off(depth);
            self.scope
                .extend(bound.iter().copied().filter(|s| Some(*s) != own));
            self.visit(*v);
            self.scope.truncate(depth);
            self.scope.extend(bound);
        }
    }
}

/// Distinct symbols referenced by a definition's source (re-parsed in isolation), excluding
/// unqualified locals (parameters and `let`-style bindings) in the scope where they shadow vars.
fn def_symbols(parser: &mut Parser, source: &str) -> Vec<String> {
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut walker = RefWalker {
        src: source,
        scope: Vec::new(),
        seen: BTreeSet::new(),
        out: Vec::new(),
    };
    walker.visit_all(&clj_forms(tree.root_node(), source));
    walker.out
}

pub(super) fn is_core_ns(ns: &str) -> bool {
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

/// Identity of a scanned form: its address in the `ProjectIntel` every lookup borrows from, so
/// definitions sharing a line stay distinct. Use for membership only; the order is arbitrary.
pub(super) type DefId = *const RichDef;

pub(super) fn def_id(d: &RichDef) -> DefId {
    d
}

pub(super) fn is_test_kind(d: &RichDef) -> bool {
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
pub(super) struct Linker<'a> {
    pub(super) file_by_path: BTreeMap<&'a str, &'a FileIntel>,
    pub(super) index: BTreeMap<(String, String), &'a RichDef>,
    pub(super) parser: Parser,
    pub(super) symbols: BTreeMap<DefId, Vec<String>>,
}

impl<'a> Linker<'a> {
    pub(super) fn new(intel: &'a ProjectIntel) -> Result<Self, String> {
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

    pub(super) fn symbols_of(&mut self, d: &'a RichDef) -> Vec<String> {
        if let Some(s) = self.symbols.get(&def_id(d)) {
            return s.clone();
        }
        let s = def_symbols(&mut self.parser, &d.source);
        self.symbols.insert(def_id(d), s.clone());
        s
    }

    /// Every non-core `(ns, name)` a definition's symbols may refer to.
    pub(super) fn referenced_keys(&mut self, d: &'a RichDef) -> BTreeSet<(String, String)> {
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
    pub(super) fn key_hits(&mut self, d: &'a RichDef, key: &KeySpec) -> Vec<(usize, KeyRole)> {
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
    pub(super) fn callees(&mut self, d: &'a RichDef) -> Vec<&'a RichDef> {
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
    let mut seen: BTreeSet<DefId> = BTreeSet::new();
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
    let mut body_seen: BTreeSet<DefId> = body_seeds.iter().map(|d| def_id(d)).collect();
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

/// Shorten `xs` to its first `keep` entries plus a `+N more` marker.
fn elide(xs: &mut Vec<String>, keep: usize) {
    if xs.len() > keep + 1 {
        let more = xs.len() - keep;
        xs.truncate(keep);
        xs.push(format!("+{more} more"));
    }
}

/// `render_slice_text` within `max_bytes`. A report that fits is rendered unchanged; otherwise
/// echoed symbols are elided first, then related tests, definitions, keyword-flow hits, and
/// call-graph nodes are dropped from the end. A budget below the summary lines cuts the text.
pub(crate) fn render_slice_text_within(r: &SliceReport, max_bytes: usize) -> String {
    let mut out = render_slice_text(r);
    if out.len() <= max_bytes {
        return out;
    }
    let mut r = r.clone();
    r.truncated = true;
    elide(&mut r.symbols, 3);
    elide(&mut r.not_found, 10);
    elide(&mut r.fuzzy, 10);
    loop {
        out = render_slice_text(&r);
        if out.len() <= max_bytes {
            return out;
        }
        if r.tests.pop().is_some() || r.defs.pop().is_some() {
            continue;
        }
        if let Some(flow) = r.keyword_flow.iter_mut().rfind(|f| !f.hits.is_empty()) {
            flow.hits.pop();
        } else if r.graph.len() > 1 {
            r.graph.pop();
        } else {
            out.truncate(out.floor_char_boundary(max_bytes));
            return out;
        }
    }
}
