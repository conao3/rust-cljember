//! `:kw` dataflow: write, read, and dispatch sites of a keyword.

use std::collections::BTreeSet;

use serde::Serialize;
use tree_sitter::Node;

use super::scan::{
    FileIntel, ProjectIntel, head_short, line_of, path_rank, split_sym, truncate_chars,
};
use super::slice::{FN_LIKE, LET_LIKE, Linker, def_id, is_test_kind};
use crate::ns_graph::{clj_forms, keyword_text, symbol_text};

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

/// `:kw` tokens of a query as key specs (deduplicated by display form).
pub(super) fn query_keys(q: &str) -> Vec<(KeySpec, String)> {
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
pub(super) fn keyword_flows<'a>(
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

pub(super) fn key_flow_line(h: &KeyHit) -> String {
    format!(
        "  {:<8} {}/{} ({}:L{}) {}",
        h.role, h.namespace, h.def_name, h.file, h.line, h.snippet
    )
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

pub(super) struct KeySpec {
    pub(super) ns: Option<String>,
    pub(super) name: String,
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
pub(super) struct KFrame<'a> {
    kind: &'a str,
    head: Option<&'a str>,
    idx: usize,
    len: usize,
    shift: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Ctx {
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

pub(super) struct KeyWalker<'a, 'k> {
    pub(super) src: &'a str,
    pub(super) intel: &'k FileIntel,
    pub(super) key: &'k KeySpec,
    pub(super) hits: Vec<(usize, KeyRole)>,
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

    pub(super) fn visit(&mut self, node: Node<'a>, ctx: Ctx, path: &mut Vec<KFrame<'a>>) {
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
