use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::ns_graph::DefMacros;

#[derive(Debug, Clone, PartialEq)]
pub enum Edn {
    Nil,
    Bool(bool),
    Int(i64),
    Float(String),
    Char(char),
    Str(String),
    Keyword(String),
    Symbol(String),
    List(Vec<Edn>),
    Vec(Vec<Edn>),
    Set(Vec<Edn>),
    Map(Vec<(Edn, Edn)>),
    Tagged(String, Box<Edn>),
}

impl Edn {
    pub fn as_map(&self) -> Option<&[(Edn, Edn)]> {
        match self {
            Self::Map(entries) => Some(entries),
            Self::Tagged(_, inner) => inner.as_map(),
            _ => None,
        }
    }

    pub fn map_get(&self, key_kw: &str) -> Option<&Edn> {
        let entries = self.as_map()?;
        for (k, v) in entries {
            if let Edn::Keyword(kw) = k
                && kw == key_kw
            {
                return Some(v);
            }
        }
        None
    }

    pub fn as_seq(&self) -> Option<&[Edn]> {
        match self {
            Self::Vec(xs) | Self::List(xs) | Self::Set(xs) => Some(xs),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_keyword(&self) -> Option<&str> {
        match self {
            Self::Keyword(k) => Some(k),
            _ => None,
        }
    }

    pub fn as_symbol(&self) -> Option<&str> {
        match self {
            Self::Symbol(s) => Some(s),
            _ => None,
        }
    }
}

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
}

enum ParsedItem {
    One(Edn),
    Splice(Vec<Edn>),
}

impl<'a> Parser<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            src: s.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else if b == b';' {
                while let Some(c) = self.peek() {
                    self.pos += 1;
                    if c == b'\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    fn parse_one(&mut self) -> Result<Option<Edn>, String> {
        match self.parse_item(false)? {
            Some(ParsedItem::One(v)) => Ok(Some(v)),
            Some(ParsedItem::Splice(_)) => {
                Err("reader conditional splicing #?@ is not allowed at top level".to_string())
            }
            None => Ok(None),
        }
    }

    fn parse_item(&mut self, allow_splice: bool) -> Result<Option<ParsedItem>, String> {
        loop {
            self.skip_ws();
            let Some(b) = self.peek() else {
                return Ok(None);
            };
            match b {
                b'^' => {
                    self.pos += 1;
                    let _meta = self
                        .parse_one()?
                        .ok_or_else(|| "unexpected EOF after metadata '^'".to_string())?;
                    continue;
                }
                b'#' => {
                    self.pos += 1;
                    let Some(next) = self.peek() else {
                        return Err("unexpected EOF after #".to_string());
                    };
                    match next {
                        b'_' => {
                            self.pos += 1;
                            let _discarded = self
                                .parse_one()?
                                .ok_or_else(|| "unexpected EOF after #_".to_string())?;
                            if allow_splice {
                                return Ok(Some(ParsedItem::Splice(Vec::new())));
                            }
                            continue;
                        }
                        b'{' => {
                            self.pos += 1;
                            let items = self.parse_delimited(b'}')?;
                            return Ok(Some(ParsedItem::One(Edn::Set(items))));
                        }
                        b'"' => {
                            let s = self.parse_string()?;
                            return Ok(Some(ParsedItem::One(Edn::Tagged(
                                "regex".to_string(),
                                Box::new(Edn::Str(s)),
                            ))));
                        }
                        b'?' => {
                            self.pos += 1;
                            let is_splice = if self.peek() == Some(b'@') {
                                self.pos += 1;
                                true
                            } else {
                                false
                            };
                            if is_splice && !allow_splice {
                                return Err(
                                    "reader conditional splicing #?@ is not allowed outside a collection"
                                        .to_string(),
                                );
                            }
                            let cond_form = self
                                .parse_one()?
                                .ok_or_else(|| "missing list after #?".to_string())?;
                            let Edn::List(branches) = cond_form else {
                                return Err("reader conditional #? requires a list".to_string());
                            };
                            if !branches.len().is_multiple_of(2) {
                                return Err(
                                    "reader conditional #? requires an even number of forms"
                                        .to_string(),
                                );
                            }
                            let selected = branches
                                .chunks(2)
                                .find(|pair| {
                                    matches!(pair[0].as_keyword(), Some("clj" | "default"))
                                })
                                .map(|pair| pair[1].clone());
                            let Some(val) = selected else {
                                if allow_splice {
                                    return Ok(Some(ParsedItem::Splice(Vec::new())));
                                }
                                continue;
                            };
                            if is_splice {
                                match val {
                                    Edn::Vec(xs) | Edn::List(xs) => {
                                        return Ok(Some(ParsedItem::Splice(xs)));
                                    }
                                    _ => {
                                        return Err(
                                            "reader conditional splicing #?@ value must be a vector or list"
                                                .to_string(),
                                        );
                                    }
                                }
                            }
                            return Ok(Some(ParsedItem::One(val)));
                        }
                        _ => {
                            let tag = self.parse_atom_token();
                            let val = self
                                .parse_one()?
                                .ok_or_else(|| format!("missing form after tag #{tag}"))?;
                            return Ok(Some(ParsedItem::One(Edn::Tagged(tag, Box::new(val)))));
                        }
                    }
                }
                b'{' => {
                    self.pos += 1;
                    let items = self.parse_delimited(b'}')?;
                    if !items.len().is_multiple_of(2) {
                        return Err("odd number of forms in EDN map".to_string());
                    }
                    let mut pairs = Vec::with_capacity(items.len() / 2);
                    let mut it = items.into_iter();
                    while let (Some(k), Some(v)) = (it.next(), it.next()) {
                        pairs.push((k, v));
                    }
                    return Ok(Some(ParsedItem::One(Edn::Map(pairs))));
                }
                b'[' => {
                    self.pos += 1;
                    let items = self.parse_delimited(b']')?;
                    return Ok(Some(ParsedItem::One(Edn::Vec(items))));
                }
                b'(' => {
                    self.pos += 1;
                    let items = self.parse_delimited(b')')?;
                    return Ok(Some(ParsedItem::One(Edn::List(items))));
                }
                b'"' => {
                    let s = self.parse_string()?;
                    return Ok(Some(ParsedItem::One(Edn::Str(s))));
                }
                b'\\' => {
                    let ch = self.parse_char()?;
                    return Ok(Some(ParsedItem::One(Edn::Char(ch))));
                }
                b'\'' => {
                    self.pos += 1;
                    let quoted = self
                        .parse_one()?
                        .ok_or_else(|| "unexpected EOF after quote".to_string())?;
                    return Ok(Some(ParsedItem::One(quoted)));
                }
                b')' | b']' | b'}' => {
                    return Err(format!("unexpected closing delimiter '{}'", b as char));
                }
                _ => {
                    let tok = self.parse_atom_token();
                    let val = if tok == "nil" {
                        Edn::Nil
                    } else if tok == "true" {
                        Edn::Bool(true)
                    } else if tok == "false" {
                        Edn::Bool(false)
                    } else if let Some(kw) = tok.strip_prefix(':') {
                        Edn::Keyword(kw.to_string())
                    } else if let Ok(i) = tok.parse::<i64>() {
                        Edn::Int(i)
                    } else if tok
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit() || c == '-')
                        && tok.contains('.')
                    {
                        Edn::Float(tok)
                    } else {
                        Edn::Symbol(tok)
                    };
                    return Ok(Some(ParsedItem::One(val)));
                }
            }
        }
    }

    fn parse_delimited(&mut self, close: u8) -> Result<Vec<Edn>, String> {
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            let Some(b) = self.peek() else {
                return Err(format!(
                    "unterminated delimiter expecting '{}'",
                    close as char
                ));
            };
            if b == close {
                self.pos += 1;
                return Ok(items);
            }
            match self.parse_item(true)? {
                Some(ParsedItem::One(val)) => items.push(val),
                Some(ParsedItem::Splice(vals)) => items.extend(vals),
                None => {
                    return Err(format!(
                        "unterminated delimiter expecting '{}'",
                        close as char
                    ));
                }
            }
        }
    }

    fn parse_char(&mut self) -> Result<char, String> {
        self.pos += 1; // skip leading '\'
        let rest = std::str::from_utf8(&self.src[self.pos..])
            .map_err(|e| format!("invalid UTF-8 in EDN character literal: {e}"))?;
        let Some(first_ch) = rest.chars().next() else {
            return Err("unexpected EOF in EDN character literal".to_string());
        };
        if first_ch.is_whitespace() {
            return Err("whitespace cannot follow '\\' in EDN character literal".to_string());
        }
        self.pos += first_ch.len_utf8();
        if matches!(
            first_ch,
            '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';' | ',' | '\\' | '\'' | '^' | '#' | '@'
        ) {
            return Ok(first_ch);
        }
        let tail = self.parse_atom_token();
        if tail.is_empty() {
            return Ok(first_ch);
        }
        let tok = format!("{first_ch}{tail}");
        match tok.as_str() {
            "newline" => Ok('\n'),
            "space" => Ok(' '),
            "tab" => Ok('\t'),
            "backspace" => Ok('\u{0008}'),
            "formfeed" => Ok('\u{000C}'),
            "return" => Ok('\r'),
            _ if tok.starts_with('u') => {
                let hex = &tok[1..];
                if hex.len() != 4 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
                    return Err(format!("invalid unicode character literal '\\{tok}'"));
                }
                let code = u32::from_str_radix(hex, 16)
                    .map_err(|e| format!("invalid unicode character literal '\\{tok}': {e}"))?;
                char::from_u32(code)
                    .ok_or_else(|| format!("invalid unicode scalar in character literal '\\{tok}'"))
            }
            _ if tok.starts_with('o') => {
                let oct = &tok[1..];
                if !(1..=3).contains(&oct.len()) || !oct.chars().all(|c| matches!(c, '0'..='7')) {
                    return Err(format!("invalid octal character literal '\\{tok}'"));
                }
                let code = u32::from_str_radix(oct, 8)
                    .map_err(|e| format!("invalid octal character literal '\\{tok}': {e}"))?;
                if code > 0o377 {
                    return Err(format!("octal character literal out of range '\\{tok}'"));
                }
                char::from_u32(code)
                    .ok_or_else(|| format!("invalid octal scalar in character literal '\\{tok}'"))
            }
            _ => Err(format!("unsupported EDN character literal '\\{tok}'")),
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut buf = Vec::new();
        while let Some(b) = self.peek() {
            self.pos += 1;
            if b == b'"' {
                return String::from_utf8(buf)
                    .map_err(|e| format!("invalid UTF-8 in EDN string: {e}"));
            }
            if b == b'\\' {
                let Some(esc) = self.peek() else {
                    return Err("unterminated escape in EDN string".to_string());
                };
                self.pos += 1;
                match esc {
                    b'n' => buf.push(b'\n'),
                    b'r' => buf.push(b'\r'),
                    b't' => buf.push(b'\t'),
                    b'b' => buf.push(0x08),
                    b'f' => buf.push(0x0C),
                    b'"' => buf.push(b'"'),
                    b'\\' => buf.push(b'\\'),
                    b'u' => {
                        let Some(hex_bytes) = self.src.get(self.pos..self.pos + 4) else {
                            return Err("incomplete \\uXXXX escape in EDN string".to_string());
                        };
                        if !hex_bytes.iter().all(u8::is_ascii_hexdigit) {
                            return Err("invalid \\uXXXX escape in EDN string".to_string());
                        }
                        self.pos += 4;
                        let hex_str = std::str::from_utf8(hex_bytes)
                            .map_err(|e| format!("invalid \\uXXXX escape: {e}"))?;
                        let code = u32::from_str_radix(hex_str, 16)
                            .map_err(|e| format!("invalid \\uXXXX escape: {e}"))?;
                        let ch = char::from_u32(code).ok_or_else(|| {
                            format!("invalid unicode scalar \\u{hex_str} in EDN string")
                        })?;
                        let mut tmp = [0u8; 4];
                        buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
                    }
                    other => {
                        if other.is_ascii_graphic() {
                            return Err(format!(
                                "invalid escape '\\{}' in EDN string",
                                other as char
                            ));
                        }
                        return Err(format!("invalid escape byte 0x{other:02x} in EDN string"));
                    }
                }
            } else {
                buf.push(b);
            }
        }
        Err("unterminated EDN string".to_string())
    }

    fn parse_atom_token(&mut self) -> String {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if b.is_ascii_whitespace()
                || matches!(
                    b,
                    b',' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'"' | b';' | b'\\'
                )
            {
                break;
            }
            self.pos += 1;
        }
        String::from_utf8_lossy(&self.src[start..self.pos]).into_owned()
    }
}

pub fn parse_edn(input: &str) -> Result<Edn, String> {
    let mut p = Parser::new(input);
    let root = p
        .parse_one()?
        .ok_or_else(|| "empty EDN document".to_string())?;
    if p.parse_one()?.is_some() {
        return Err("unexpected trailing form in EDN document".to_string());
    }
    Ok(root)
}

#[derive(Debug, Clone, Default)]
pub struct ProjectConfig {
    pub unix_socket: bool,
    pub kaocha: crate::kaocha::Config,
    pub aliases: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    pub exclude_test_ns: BTreeSet<String>,
    pub active_paths: Vec<String>,
    /// Project paths absent from the tools.deps classpath.
    pub extra_classpath: Vec<String>,
    /// Selected local dependency roots checked for deps.edn, relative to the project when possible.
    pub local_roots: Vec<String>,
    /// `.cljember.edn` `:scope` (`smart`, `affected`, or `direct`): default `test run-changed` scope.
    pub scope: Option<String>,
    /// `.cljember.edn` `:lint`: whether `test run-changed` runs `clj-kondo` by default.
    pub lint: Option<bool>,
    /// `.cljember.edn` `:test-macros` / `:def-macros`: extra definition forms.
    pub def_macros: DefMacros,
    /// `.cljember.edn` `:recycle-threshold`: files changed with a HEAD move that recycle the JVM.
    pub recycle_threshold: Option<usize>,
}

/// Namespace symbols excluded globally or by every Kaocha suite.
pub fn kaocha_skipped_namespaces(tests_edn: &Edn) -> BTreeSet<String> {
    crate::kaocha::Config::parse(tests_edn).excluded_namespaces()
}

fn symbol_set(edn: Option<&Edn>) -> BTreeSet<String> {
    edn.and_then(Edn::as_seq)
        .unwrap_or_default()
        .iter()
        .filter_map(|item| item.as_symbol().or_else(|| item.as_str()))
        .map(|s| s.rsplit('/').next().unwrap_or(s).to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

const NON_JVM_ALIAS_MARKERS: &[&str] = &[
    "cljs", "cljd", "cherry", "squint", "nbb", "sci", "bb", "graal", "native",
];

fn is_non_jvm_alias(name: &str, def: &Edn) -> bool {
    let lower = name.to_ascii_lowercase();
    if NON_JVM_ALIAS_MARKERS.iter().any(|m| {
        lower == *m
            || lower.starts_with(&format!("{m}-"))
            || lower.ends_with(&format!("-{m}"))
            || lower.contains(&format!("-{m}-"))
    }) {
        return true;
    }
    if let Some(extra_deps) = def.map_get("extra-deps").and_then(Edn::as_map) {
        for (k, _) in extra_deps {
            if let Some(sym) = k.as_symbol()
                && (sym.contains("clojuredart") || sym.contains("cljs-test-runner"))
            {
                return true;
            }
        }
    }
    false
}

fn alias_has_test_paths(def: &Edn) -> bool {
    ["extra-paths", "replace-paths", "paths"]
        .into_iter()
        .flat_map(|key| path_entries(def, key))
        .any(|s| s == "test" || s.ends_with("/test") || s.contains("test/clojure"))
}

fn alias_has_test_deps_or_overrides(name: &str, def: &Edn) -> bool {
    let lower = name.to_ascii_lowercase();
    let is_runner_name = lower == "runner" || lower == "test-runner" || lower == "clj-test-runner";
    if !is_runner_name {
        return false;
    }
    def.map_get("override-deps").is_some()
        || def.map_get("extra-paths").is_some()
        || def.map_get("extra-deps").is_some()
}

fn alias_clojure_version(def: &Edn) -> Option<String> {
    for key in ["override-deps", "extra-deps"] {
        if let Some(deps) = def.map_get(key).and_then(Edn::as_map) {
            for (k, v) in deps {
                if k.as_symbol() == Some("org.clojure/clojure")
                    && let Some(ver) = v.map_get("mvn/version").and_then(Edn::as_str)
                {
                    return Some(ver.to_string());
                }
            }
        }
    }
    None
}

fn parse_stable_clojure_version(ver: &str) -> Option<(u32, u32, u32)> {
    if ver.contains('-') {
        return None;
    }
    let parts: Vec<u32> = ver
        .split('.')
        .map(|s| s.parse::<u32>().ok())
        .collect::<Option<_>>()?;
    if parts.len() == 3 {
        Some((parts[0], parts[1], parts[2]))
    } else {
        None
    }
}

pub fn project_manifest(dir: &Path) -> Option<PathBuf> {
    ["deps.edn", "project.clj", "bb.edn"]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|p| p.is_file())
}

// Normalize literal path declarations without loading a build tool or evaluating forms.
fn project_manifest_data(path: &Path) -> Result<Edn, String> {
    let src =
        fs::read_to_string(path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let data = parse_edn(&src)?;
    let (manifest, keys) = match path.file_name().and_then(|s| s.to_str()) {
        Some("project.clj") => {
            let Some([head, _, _, options @ ..]) = data.as_seq() else {
                return Err("expected defproject in project.clj".into());
            };
            let (pairs, remainder) = options.as_chunks::<2>();
            if head.as_symbol() != Some("defproject") || !remainder.is_empty() {
                return Err("invalid defproject in project.clj".into());
            }
            (
                Edn::Map(
                    pairs
                        .iter()
                        .map(|pair| (pair[0].clone(), pair[1].clone()))
                        .collect(),
                ),
                ["source-paths", "test-paths"],
            )
        }
        Some("bb.edn") if data.as_map().is_some() => (data, ["paths", "test-paths"]),
        Some("bb.edn") => return Err("expected a map in bb.edn".into()),
        _ => return Ok(data),
    };
    let mut paths = Vec::new();
    for (key, default) in keys.into_iter().zip(["src", "test"]) {
        match manifest.map_get(key) {
            None => paths.push(Edn::Str(default.into())),
            Some(Edn::Vec(xs)) if xs.iter().all(|x| x.as_str().is_some()) => {
                paths.extend_from_slice(xs)
            }
            _ => {
                return Err(format!(
                    "expected a literal vector of strings for :{key} in {}",
                    path.display()
                ));
            }
        }
    }
    let mut entries = vec![(Edn::Keyword("paths".into()), Edn::Vec(paths))];
    if let Some(deps) = manifest.map_get("deps") {
        entries.push((Edn::Keyword("deps".into()), deps.clone()));
    }
    Ok(Edn::Map(entries))
}

pub fn resolve_project_config(
    project_dir: &Path,
    explicit_aliases: &[String],
    explicit_excludes: &[String],
) -> Result<ProjectConfig, String> {
    let deps_path = project_manifest(project_dir).ok_or_else(|| format!(
        "deps.edn not found in {} (also checked project.clj and bb.edn)\nHint: pass `--project-dir <path-to-clojure-repo>` or cd into a project.",
        project_dir.display()
    ))?;
    let deps_edn = project_manifest_data(&deps_path)?;

    let mut cfg = ProjectConfig::default();

    // Load optional .cljember.edn overrides
    let override_path = project_dir.join(".cljember.edn");
    let mut file_aliases: Vec<String> = Vec::new();
    if override_path.is_file() {
        let s = fs::read_to_string(&override_path)
            .map_err(|e| format!("failed to read {}: {e}", override_path.display()))?;
        let ed = parse_edn(&s)?;
        cfg.unix_socket = match ed.map_get("transport") {
            None => false,
            Some(Edn::Keyword(k)) if k == "tcp" => false,
            Some(Edn::Keyword(k)) if k == "unix" => true,
            _ => return Err("invalid :transport in .cljember.edn: expected :tcp or :unix".into()),
        };
        if let Some(xs) = ed.map_get("aliases").and_then(Edn::as_seq) {
            for item in xs {
                if let Some(kw) = item.as_keyword() {
                    file_aliases.push(kw.to_string());
                } else if let Some(st) = item.as_str() {
                    file_aliases.push(st.trim_start_matches(':').to_string());
                }
            }
        }
        if let Some(env_map) = ed.map_get("env").and_then(Edn::as_map) {
            for (k, v) in env_map {
                if let (Some(ks), Some(vs)) = (k.as_str(), v.as_str()) {
                    cfg.extra_env.insert(ks.to_string(), vs.to_string());
                }
            }
        }
        if let Some(ex_xs) = ed.map_get("exclude-test-ns").and_then(Edn::as_seq) {
            for item in ex_xs {
                if let Some(s) = item.as_symbol().or_else(|| item.as_str()) {
                    cfg.exclude_test_ns.insert(s.to_string());
                }
            }
        }
        if let Some(scope) = ed.map_get("scope") {
            let name = scope
                .as_keyword()
                .or_else(|| scope.as_str())
                .or_else(|| scope.as_symbol())
                .map(|s| s.trim_start_matches(':').to_string());
            match name.as_deref() {
                Some("smart" | "affected" | "direct") => cfg.scope = name,
                _ => {
                    return Err(format!(
                        "invalid :scope in {}: expected :smart, :affected, or :direct",
                        override_path.display()
                    ));
                }
            }
        }
        match ed.map_get("lint") {
            Some(Edn::Bool(b)) => cfg.lint = Some(*b),
            Some(_) => {
                return Err(format!(
                    "invalid :lint in {}: expected true or false",
                    override_path.display()
                ));
            }
            None => {}
        }
        match ed.map_get("recycle-threshold") {
            Some(Edn::Int(n)) if *n >= 0 => cfg.recycle_threshold = Some(*n as usize),
            Some(_) => {
                return Err(format!(
                    "invalid :recycle-threshold in {}: expected a non-negative integer (0 disables bulk recycling)",
                    override_path.display()
                ));
            }
            None => {}
        }
        cfg.def_macros = DefMacros {
            test_macros: symbol_set(ed.map_get("test-macros")),
            def_macros: symbol_set(ed.map_get("def-macros")),
        };
    }

    // Namespaces skipped by a Kaocha `tests.edn` are excluded from test discovery as well.
    if let Ok(src) = fs::read_to_string(project_dir.join("tests.edn"))
        && let Ok(tests_edn) = parse_edn(&src)
    {
        cfg.kaocha = crate::kaocha::Config::parse(&tests_edn);
        cfg.exclude_test_ns.extend(cfg.kaocha.excluded_namespaces());
    }

    for ex in explicit_excludes {
        cfg.exclude_test_ns.insert(ex.clone());
    }

    let root_has_clojure =
        dependency_entries(&deps_edn, "deps").any(|(lib, _)| lib == "org.clojure/clojure");

    let aliases_map: BTreeMap<String, &Edn> = deps_edn
        .map_get("aliases")
        .and_then(Edn::as_map)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(k, v)| k.as_keyword().map(|kw| (kw.to_string(), v)))
                .collect()
        })
        .unwrap_or_default();

    let normalize_aliases = |raw: &[String]| -> Vec<String> {
        let mut seen = BTreeSet::new();
        raw.iter()
            .map(|a| a.trim().trim_start_matches(':').trim().to_string())
            .filter(|a| !a.is_empty() && seen.insert(a.clone()))
            .collect()
    };
    let explicit_norm = normalize_aliases(explicit_aliases);
    let file_norm = normalize_aliases(&file_aliases);

    if !explicit_norm.is_empty() {
        cfg.aliases = explicit_norm;
    } else if !file_norm.is_empty() {
        cfg.aliases = file_norm;
    } else {
        let mut chosen: Vec<String> = Vec::new();

        // 1. If root :deps omits org.clojure/clojure, select highest stable JVM Clojure version alias (e.g. :clj-1.12, :1.12)
        if !root_has_clojure {
            let mut best_ver: Option<((u32, u32, u32), String)> = None;
            for (name, def) in &aliases_map {
                if is_non_jvm_alias(name, def) || alias_has_test_paths(def) {
                    continue;
                }
                if let Some(ver) = alias_clojure_version(def)
                    && let Some(parsed) = parse_stable_clojure_version(&ver)
                {
                    let is_version_alias = name.contains("1.") || name.starts_with("clj-");
                    if is_version_alias && best_ver.as_ref().is_none_or(|(bv, _)| parsed > *bv) {
                        best_ver = Some((parsed, name.clone()));
                    }
                }
            }
            if let Some((_, alias_name)) = best_ver {
                chosen.push(alias_name);
            }
        }

        // 2. Prefer explicit :test alias; otherwise pick JVM aliases providing test paths (e.g. :test-runner)
        if let Some(test_def) = aliases_map.get("test")
            && !is_non_jvm_alias("test", test_def)
        {
            chosen.push("test".to_string());
        } else {
            for (name, def) in &aliases_map {
                if !is_non_jvm_alias(name, def) && alias_has_test_paths(def) {
                    chosen.push(name.clone());
                }
            }
        }

        // 3. Include :runner / :test-runner if it holds :override-deps or extra test deps (safe because trailing :__cljember_nrepl overrides :main-opts)
        for runner_name in ["runner", "test-runner", "clj-test-runner"] {
            if !chosen.iter().any(|c| c == runner_name)
                && let Some(def) = aliases_map.get(runner_name)
                && !is_non_jvm_alias(runner_name, def)
                && alias_has_test_deps_or_overrides(runner_name, def)
            {
                chosen.push(runner_name.to_string());
            }
        }

        // Never blindly merge :dev when a test alias was found (avoids Clojure version downgrades like edamame's :dev 1.10.0)
        if chosen.is_empty()
            && let Some(dev_def) = aliases_map.get("dev")
            && !is_non_jvm_alias("dev", dev_def)
        {
            chosen.push("dev".to_string());
        }

        cfg.aliases = chosen;
    }

    let project_root = fs::canonicalize(project_dir)
        .map_err(|e| format!("failed to canonicalize {}: {e}", project_dir.display()))?;
    let active_aliases: Vec<&Edn> = cfg
        .aliases
        .iter()
        .filter_map(|alias| aliases_map.get(alias).copied())
        .collect();
    resolve_classpath(&project_root, &deps_edn, &active_aliases, &mut cfg);

    if !deps_path.ends_with("deps.edn") {
        cfg.extra_classpath.clone_from(&cfg.active_paths);
    }
    for suite in &mut cfg.kaocha.suites {
        suite.paths = suite
            .paths
            .iter()
            .filter_map(|p| project_scan_path(&project_root, &project_root.join(p)))
            .collect();
        for path in &suite.paths {
            if !cfg.active_paths.contains(path) {
                cfg.extra_classpath.push(path.clone());
                cfg.active_paths.push(path.clone());
            }
        }
    }
    Ok(cfg)
}

fn path_entries<'a>(manifest: &'a Edn, key: &str) -> impl Iterator<Item = &'a str> {
    manifest
        .map_get(key)
        .and_then(Edn::as_seq)
        .into_iter()
        .flatten()
        .filter_map(Edn::as_str)
}

fn dependency_entries<'a>(
    manifest: &'a Edn,
    key: &str,
) -> impl Iterator<Item = (&'a str, &'a Edn)> {
    manifest
        .map_get(key)
        .and_then(Edn::as_map)
        .into_iter()
        .flatten()
        .filter_map(|(lib, coord)| Some((lib.as_symbol()?, coord)))
}

fn has_alias_key(aliases: &[&Edn], keys: &[&str]) -> bool {
    aliases.iter().any(|alias| {
        keys.iter()
            .any(|key| alias.map_get(key).is_some_and(|value| *value != Edn::Nil))
    })
}

fn resolve_classpath(
    project_root: &Path,
    manifest: &Edn,
    aliases: &[&Edn],
    cfg: &mut ProjectConfig,
) {
    let mut active_paths = Vec::new();
    let mut seen_paths = BTreeSet::new();
    let mut push_active_path = |path: String| {
        if seen_paths.insert(path.clone()) {
            active_paths.push(path);
        }
    };
    let mut add_project_path = |path: &str| {
        if let Some(path) = project_scan_path(project_root, &project_root.join(path)) {
            push_active_path(path);
        }
    };
    if has_alias_key(aliases, &["paths", "replace-paths"]) {
        for alias in aliases {
            path_entries(alias, "paths")
                .chain(path_entries(alias, "replace-paths"))
                .for_each(&mut add_project_path);
        }
    } else if manifest.map_get("paths").and_then(Edn::as_seq).is_some() {
        path_entries(manifest, "paths").for_each(&mut add_project_path);
    } else {
        add_project_path("src");
    }
    for alias in aliases {
        path_entries(alias, "extra-paths").for_each(&mut add_project_path);
    }

    // Combine each alias key independently. Extra deps supersede the project map,
    // while overrides apply only to a library already encountered in the graph.
    let mut deps: BTreeMap<_, _> = if has_alias_key(aliases, &["deps", "replace-deps"]) {
        ["deps", "replace-deps"]
            .into_iter()
            .flat_map(|key| {
                aliases
                    .iter()
                    .flat_map(move |alias| dependency_entries(alias, key))
            })
            .collect()
    } else {
        dependency_entries(manifest, "deps").collect()
    };
    deps.extend(
        aliases
            .iter()
            .flat_map(|alias| dependency_entries(alias, "extra-deps")),
    );
    let overrides: BTreeMap<_, _> = aliases
        .iter()
        .flat_map(|alias| dependency_entries(alias, "override-deps"))
        .collect();
    // Clojure itself is supplied by the CLI even if the project omits it.
    if let Some(&coord) = overrides.get("org.clojure/clojure") {
        deps.entry("org.clojure/clojure").or_insert(coord);
    }

    let mut pending: VecDeque<_> = deps
        .iter()
        .filter_map(|(lib, coord)| {
            local_dependency_root(project_root, overrides.get(lib).copied().unwrap_or(coord))
        })
        .collect();

    if !pending.is_empty() {
        // Select direct coordinates first, then expand breadth-first. Read each
        // canonical directory once, even when several libs refer to it.
        let mut selected_libs: BTreeSet<String> = deps.keys().map(|&lib| lib.to_string()).collect();
        let mut visited = BTreeSet::from([project_root.to_path_buf()]);
        let mut local_roots = BTreeSet::new();
        while let Some(root) = pending.pop_front() {
            let Ok(root) = root.canonicalize() else {
                continue;
            };
            if !root.is_dir() || !visited.insert(root.clone()) {
                continue;
            }
            if let Some(path) = root.strip_prefix(project_root).unwrap_or(&root).to_str() {
                local_roots.insert(path.to_string());
            }

            let manifest_path = root.join("deps.edn");
            if !manifest_path.is_file() {
                continue;
            }
            let Ok(source) = fs::read_to_string(manifest_path) else {
                continue;
            };
            let Ok(module) = parse_edn(&source) else {
                continue;
            };

            if module.map_get("paths").and_then(Edn::as_seq).is_some() {
                for path in path_entries(&module, "paths") {
                    if let Some(p) = project_scan_path(project_root, &root.join(path)) {
                        push_active_path(p);
                    }
                }
            } else if let Some(p) = project_scan_path(project_root, &root.join("src")) {
                push_active_path(p);
            }

            for (lib, coord) in dependency_entries(&module, "deps") {
                if selected_libs.contains(lib) {
                    continue;
                }
                selected_libs.insert(lib.to_string());
                let child = match overrides.get(lib) {
                    Some(override_coord) => local_dependency_root(project_root, override_coord),
                    None => local_dependency_root(&root, coord),
                };
                pending.extend(child);
            }
        }
        cfg.local_roots = local_roots.into_iter().collect();
    }
    cfg.active_paths = active_paths;
}

fn local_dependency_root(base: &Path, coord: &Edn) -> Option<PathBuf> {
    if let Some(kind) = coord.map_get("deps/manifest").and_then(Edn::as_keyword)
        && kind != "deps"
    {
        return None;
    }
    let root = coord.map_get("local/root")?.as_str()?;
    (!root.is_empty()).then(|| base.join(root))
}

// Reject external scan roots including symlink targets. Retain declared output
// directories that are still missing when their existing parent is in the project.
fn project_scan_path(project_root: &Path, path: &Path) -> Option<String> {
    let canonical = match path.canonicalize() {
        Ok(path) => path,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            path.ancestors().skip(1).find_map(|parent| {
                let suffix = path.strip_prefix(parent).ok()?;
                if !suffix
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
                {
                    return None;
                }
                parent.canonicalize().ok().map(|base| base.join(suffix))
            })?
        }
        Err(_) => return None,
    };
    let relative = canonical.strip_prefix(project_root).ok()?;
    if relative.as_os_str().is_empty() {
        Some(".".to_string())
    } else {
        relative.to_str().map(str::to_string)
    }
}

pub const NREPL_MVN_VERSION: &str = "1.3.1";

/// JVM flags prepended to every `clojure` spawn. Full tiered JIT (C1 + C2) is enabled by
/// default for warm steady-state throughput; set `CLJEMBER_FAST_BOOT=1` to opt into C1-only
/// JIT (`-J-XX:TieredStopAtLevel=1`) for faster cold JVM startup.
pub fn jvm_boot_flags() -> Vec<String> {
    if std::env::var("CLJEMBER_FAST_BOOT").as_deref() == Ok("1") {
        vec!["-J-XX:TieredStopAtLevel=1".to_string()]
    } else {
        Vec::new()
    }
}

/// Build the `clojure` CLI arguments (`[jvm_boot_flags..., "-Sdeps", <edn>, "-M:<aliases>:__cljember_nrepl"]`)
/// that inject `nrepl/nrepl` and a trailing `:__cljember_nrepl` `:main-opts` vector so existing
/// project test-runner aliases cannot hijack nREPL startup.
pub(crate) fn daemon_spawn_args(cfg: &ProjectConfig, opts: &str) -> Result<Vec<String>, String> {
    if cfg.extra_classpath.is_empty() {
        return Ok(build_nrepl_spawn_args_with_main_opts(&cfg.aliases, opts));
    }
    let paths = serde_json::to_string(&cfg.extra_classpath).map_err(|e| e.to_string())?;
    Ok(spawn_args(
        &cfg.aliases,
        opts,
        &format!(":extra-paths {paths} "),
    ))
}

pub fn build_nrepl_spawn_args_with_main_opts(
    aliases: &[String],
    main_opts_edn: &str,
) -> Vec<String> {
    spawn_args(aliases, main_opts_edn, "")
}

fn spawn_args(aliases: &[String], main_opts_edn: &str, extra_paths: &str) -> Vec<String> {
    let sdeps = format!(
        "{{:aliases {{:__cljember_nrepl {{{extra_paths}:extra-deps {{nrepl/nrepl {{:mvn/version \"{NREPL_MVN_VERSION}\"}}}} :main-opts {main_opts_edn}}}}}}}"
    );
    let mut alias_flag = String::from("-M");
    for a in aliases {
        alias_flag.push(':');
        alias_flag.push_str(a.trim_start_matches(':'));
    }
    alias_flag.push_str(":__cljember_nrepl");
    let mut args = jvm_boot_flags();
    args.extend(["-Sdeps".to_string(), sdeps, alias_flag]);
    args
}

pub fn build_nrepl_spawn_args(aliases: &[String]) -> Vec<String> {
    build_nrepl_spawn_args_with_main_opts(aliases, r#"["-m" "nrepl.cmdline" "--port" "0"]"#)
}

/// Nearest ancestor of `start` (itself included) holding a project manifest, else the nearest one
/// holding `.git`; `None` when neither exists up to the filesystem root.
pub fn discover_project_root(start: &Path) -> Option<PathBuf> {
    let start = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let find = |marker: &str| {
        start
            .ancestors()
            .find(|dir| dir.join(marker).exists())
            .map(Path::to_path_buf)
    };
    start
        .ancestors()
        .find(|dir| project_manifest(dir).is_some())
        .map(Path::to_path_buf)
        .or_else(|| find(".git"))
}

/// `--project-dir` to use: an explicit (non-`.`) value as given; for the default `.` without a
/// local manifest, the nearest ancestor project root (see [`discover_project_root`]), else `.`.
pub fn resolve_default_project_dir(project_dir: &Path) -> PathBuf {
    if project_dir != Path::new(".") || project_manifest(project_dir).is_some() {
        return project_dir.to_path_buf();
    }
    match discover_project_root(project_dir) {
        Some(root) if fs::canonicalize(".").ok().as_deref() != Some(root.as_path()) => root,
        _ => project_dir.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::compute_manifest_hash;
    use crate::ns_graph::scan_project_graph;

    fn write(root: &Path, file: &str, text: &str) {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    #[test]
    fn classpath_follows_local_modules_and_ignores_unselected_dirs() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write(
            root,
            "deps.edn",
            r#"{:paths []
                :deps {demo/core {:local/root "modules/core"}
                       demo/db {:local/root "modules/db"}
                       demo/missing {:local/root "modules/missing"}}
                :aliases {:test {:extra-paths ["modules/db/test"]}}}"#,
        );
        write(
            root,
            "modules/core/deps.edn",
            r#"{:paths ["src" "resources" "../db/src"]
                :deps {demo/shared {:local/root "../shared"}}
                :aliases {:test {:extra-paths ["test"]}}}"#,
        );
        write(root, "modules/db/deps.edn", r#"{:paths ["src"]}"#);
        write(
            root,
            "modules/shared/deps.edn",
            r#"{:deps {demo/cycle {:local/root "../core"}
                       demo/root {:local/root "../.."}}}"#,
        );
        write(root, "modules/core/src/demo/core.clj", "(ns demo.core)");
        write(root, "modules/db/src/demo/db.clj", "(ns demo.db)");
        write(
            root,
            "modules/shared/src/demo/shared.clj",
            "(ns demo.shared)",
        );
        write(
            root,
            "modules/db/test/demo/db_test.clj",
            "(ns demo.db-test (:require [clojure.test :refer [deftest]])) (deftest runs)",
        );
        write(
            root,
            "modules/core/test/demo/ignored.clj",
            "(ns demo.ignored)",
        );
        write(root, "other/src/demo/ignored.clj", "(ns demo.unrelated)");
        let cfg = resolve_project_config(root, &[], &[]).unwrap();
        assert_eq!(
            cfg.active_paths,
            [
                "modules/db/test",
                "modules/core/src",
                "modules/core/resources",
                "modules/db/src",
                "modules/shared/src",
            ]
        );
        assert_eq!(
            cfg.local_roots,
            ["modules/core", "modules/db", "modules/shared"]
        );
        let graph = scan_project_graph(root, &cfg.active_paths, &cfg.exclude_test_ns).unwrap();
        assert_eq!(
            graph.all_namespaces.into_iter().collect::<Vec<_>>(),
            ["demo.core", "demo.db", "demo.db-test", "demo.shared"]
        );
        assert!(graph.test_namespaces.contains("demo.db-test"));

        let intel = crate::code_intel::scan_project(root, &cfg).unwrap();
        assert!(intel.file_for_ns("demo.core").is_some());
        assert!(intel.file_for_ns("demo.db").is_some());
        assert!(intel.file_for_ns("demo.unrelated").is_none());
    }

    #[test]
    fn active_aliases_merge_replacements_extras_and_overrides_by_lib() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write(
            root,
            "deps.edn",
            r#"{:paths ["root-src"]
                :deps {demo/base {:local/root "base"}}
                :aliases
                {:first {:replace-paths ["first-path"]
                         :replace-deps {demo/replaced {:local/root "replaced"}
                                        demo/parent {:local/root "parent"}}
                         :extra-paths ["first-extra"]
                         :extra-deps {demo/extra {:local/root "shadowed"}
                                      demo/remote {:local/root "also-shadowed"}}
                         :override-deps {demo/child {:local/root "old-child"}
                                         demo/unused {:local/root "unused"}}}
                 :second {:replace-paths ["second-path"]
                          :replace-deps {demo/replaced {:local/root "new-replaced"}}
                          :extra-paths ["second-extra"]
                          :extra-deps {demo/extra {:local/root "extra"}}
                          :override-deps {demo/child {:local/root "child"}
                                          demo/remote {:mvn/version "1"}}}
                 :unused {:extra-deps {demo/unused {:local/root "unused"}}}}}"#,
        );
        const MODULES: &[&str] = &[
            "base",
            "replaced",
            "new-replaced",
            "parent/child",
            "old-child",
            "child",
            "shadowed",
            "also-shadowed",
            "extra",
            "unused",
        ];
        for module in MODULES {
            write(root, &format!("{module}/deps.edn"), r#"{:paths ["src"]}"#);
        }
        write(
            root,
            "parent/deps.edn",
            r#"{:paths [] :deps {demo/child {:local/root "child"}}}"#,
        );
        let cfg = resolve_project_config(root, &["first".into(), "second".into()], &[]).unwrap();
        assert_eq!(
            cfg.active_paths,
            [
                "first-path",
                "second-path",
                "first-extra",
                "second-extra",
                "extra/src",
                "new-replaced/src",
                "child/src",
            ]
        );
        assert_eq!(
            cfg.local_roots,
            ["child", "extra", "new-replaced", "parent"]
        );

        let before = compute_manifest_hash(root, &cfg);
        write(root, "replaced/deps.edn", "{:paths []}");
        assert_eq!(compute_manifest_hash(root, &cfg), before);
        write(root, "child/deps.edn", "{:paths []}");
        assert_ne!(compute_manifest_hash(root, &cfg), before);
    }

    #[test]
    fn empty_alias_replacements_remove_project_paths_and_deps() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write(
            root,
            "deps.edn",
            r#"{:paths ["src"]
                :deps {demo/module {:local/root "module"}}
                :aliases {:test {:replace-paths [] :replace-deps {}}}}"#,
        );
        write(root, "module/deps.edn", r#"{:paths ["src"]}"#);
        let cfg = resolve_project_config(root, &[], &[]).unwrap();
        assert!(cfg.active_paths.is_empty());
        assert!(cfg.local_roots.is_empty());
    }

    #[test]
    fn sibling_manifests_affect_the_hash_without_adding_external_scan_paths() {
        let workspace = tempfile::tempdir().unwrap();
        let workspace = workspace.path();
        let root = workspace.join("project");
        write(
            &root,
            "deps.edn",
            r#"{:paths ["../sibling/src" "linked"]
                :deps {demo/module {:local/root "module"}
                       demo/sibling {:local/root "../sibling"}}}"#,
        );
        write(
            &root,
            "module/deps.edn",
            r#"{:paths ["src" "../../sibling/src" "linked"]}"#,
        );
        write(
            workspace,
            "sibling/deps.edn",
            r#"{:paths ["src"] :deps {demo/nested {:local/root "../nested"}}}"#,
        );
        write(workspace, "nested/deps.edn", r#"{:paths ["src"]}"#);
        write(workspace, "sibling/src/other.clj", "(ns sibling.other)");
        write(workspace, "nested/src/other.clj", "(ns nested.other)");
        for link in ["linked", "module/linked"] {
            std::os::unix::fs::symlink(workspace.join("sibling/src"), root.join(link)).unwrap();
        }
        let cfg = resolve_project_config(&root, &[], &[]).unwrap();
        assert_eq!(cfg.active_paths, ["module/src"]);
        assert_eq!(cfg.local_roots.len(), 3);

        let before = compute_manifest_hash(&root, &cfg);
        fs::remove_file(workspace.join("nested/deps.edn")).unwrap();
        assert_ne!(compute_manifest_hash(&root, &cfg), before);
    }

    #[test]
    fn missing_manifest_does_not_scan_its_directory() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        write(
            root,
            "deps.edn",
            r#"{:paths [] :deps {demo/module {:local/root "module"}}}"#,
        );
        write(root, "module/src/demo/hidden.clj", "(ns demo.hidden)");
        let cfg = resolve_project_config(root, &[], &[]).unwrap();
        assert!(cfg.active_paths.is_empty());

        let before = compute_manifest_hash(root, &cfg);
        write(root, "module/deps.edn", r#"{:paths ["src"]}"#);
        assert_ne!(compute_manifest_hash(root, &cfg), before);
    }
}
