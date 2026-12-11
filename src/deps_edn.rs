use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub enum Edn {
    Nil,
    Bool(bool),
    Int(i64),
    Float(String),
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
        loop {
            self.skip_ws();
            let Some(b) = self.peek() else {
                return Ok(None);
            };
            match b {
                b'^' => {
                    self.pos += 1;
                    let _meta = self.parse_one()?;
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
                            let _discarded = self.parse_one()?;
                            continue;
                        }
                        b'{' => {
                            self.pos += 1;
                            let items = self.parse_delimited(b'}')?;
                            return Ok(Some(Edn::Set(items)));
                        }
                        b'"' => {
                            let s = self.parse_string()?;
                            return Ok(Some(Edn::Tagged(
                                "regex".to_string(),
                                Box::new(Edn::Str(s)),
                            )));
                        }
                        b'?' => {
                            self.pos += 1;
                            if self.peek() == Some(b'@') {
                                self.pos += 1;
                            }
                            let _cond = self.parse_one()?;
                            continue;
                        }
                        _ => {
                            let tag = self.parse_atom_token();
                            let val = self
                                .parse_one()?
                                .ok_or_else(|| format!("missing form after tag #{tag}"))?;
                            return Ok(Some(Edn::Tagged(tag, Box::new(val))));
                        }
                    }
                }
                b'{' => {
                    self.pos += 1;
                    let items = self.parse_delimited(b'}')?;
                    if items.len() % 2 != 0 {
                        return Err("odd number of forms in EDN map".to_string());
                    }
                    let mut pairs = Vec::with_capacity(items.len() / 2);
                    let mut it = items.into_iter();
                    while let (Some(k), Some(v)) = (it.next(), it.next()) {
                        pairs.push((k, v));
                    }
                    return Ok(Some(Edn::Map(pairs)));
                }
                b'[' => {
                    self.pos += 1;
                    let items = self.parse_delimited(b']')?;
                    return Ok(Some(Edn::Vec(items)));
                }
                b'(' => {
                    self.pos += 1;
                    let items = self.parse_delimited(b')')?;
                    return Ok(Some(Edn::List(items)));
                }
                b'"' => {
                    let s = self.parse_string()?;
                    return Ok(Some(Edn::Str(s)));
                }
                b'\'' => {
                    self.pos += 1;
                    return self.parse_one();
                }
                b')' | b']' | b'}' => {
                    return Err(format!("unexpected closing delimiter '{}'", b as char));
                }
                _ => {
                    let tok = self.parse_atom_token();
                    if tok == "nil" {
                        return Ok(Some(Edn::Nil));
                    } else if tok == "true" {
                        return Ok(Some(Edn::Bool(true)));
                    } else if tok == "false" {
                        return Ok(Some(Edn::Bool(false)));
                    } else if let Some(kw) = tok.strip_prefix(':') {
                        return Ok(Some(Edn::Keyword(kw.to_string())));
                    } else if let Ok(i) = tok.parse::<i64>() {
                        return Ok(Some(Edn::Int(i)));
                    } else if tok
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit() || c == '-')
                        && tok.contains('.')
                    {
                        return Ok(Some(Edn::Float(tok)));
                    } else {
                        return Ok(Some(Edn::Symbol(tok)));
                    }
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
            if let Some(val) = self.parse_one()? {
                items.push(val);
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        self.pos += 1;
        let mut out = String::new();
        while let Some(b) = self.peek() {
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                let Some(esc) = self.peek() else {
                    return Err("unterminated escape in EDN string".to_string());
                };
                self.pos += 1;
                match esc {
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    other => out.push(other as char),
                }
            } else {
                out.push(b as char);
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
                    b',' | b'(' | b')' | b'[' | b']' | b'{' | b'}' | b'"' | b';'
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
    p.parse_one()?
        .ok_or_else(|| "empty EDN document".to_string())
}

#[derive(Debug, Clone, Default)]
pub struct ProjectConfig {
    pub aliases: Vec<String>,
    pub extra_env: BTreeMap<String, String>,
    pub exclude_test_ns: BTreeSet<String>,
    pub active_paths: Vec<String>,
    pub local_roots: Vec<String>,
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
    let Some(paths) = def.map_get("extra-paths").and_then(Edn::as_seq) else {
        return false;
    };
    paths.iter().any(|p| {
        p.as_str()
            .is_some_and(|s| s == "test" || s.ends_with("/test") || s.contains("test/clojure"))
    })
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

pub fn resolve_project_config(
    project_dir: &Path,
    explicit_aliases: &[String],
    explicit_excludes: &[String],
) -> Result<ProjectConfig, String> {
    let deps_path = project_dir.join("deps.edn");
    if !deps_path.is_file() {
        return Err(format!("deps.edn not found in {}", project_dir.display()));
    }
    let deps_src = fs::read_to_string(&deps_path)
        .map_err(|e| format!("failed to read {}: {e}", deps_path.display()))?;
    let deps_edn = parse_edn(&deps_src)?;

    let mut cfg = ProjectConfig::default();

    // Load optional .cljember.edn overrides
    let override_path = project_dir.join(".cljember.edn");
    let mut file_aliases: Vec<String> = Vec::new();
    if override_path.is_file() {
        let s = fs::read_to_string(&override_path)
            .map_err(|e| format!("failed to read {}: {e}", override_path.display()))?;
        let ed = parse_edn(&s)?;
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
    }

    for ex in explicit_excludes {
        cfg.exclude_test_ns.insert(ex.clone());
    }

    // Collect top-level paths and detect if org.clojure/clojure is pinned at root
    let mut root_paths: Vec<String> = Vec::new();
    if let Some(ps) = deps_edn.map_get("paths").and_then(Edn::as_seq) {
        for p in ps {
            if let Some(s) = p.as_str() {
                root_paths.push(s.to_string());
            }
        }
    } else {
        root_paths.push("src".to_string());
    }

    let mut root_has_clojure = false;
    if let Some(root_deps) = deps_edn.map_get("deps").and_then(Edn::as_map) {
        for (k, v) in root_deps {
            if k.as_symbol() == Some("org.clojure/clojure") {
                root_has_clojure = true;
            }
            if let Some(lr) = v.map_get("local/root").and_then(Edn::as_str) {
                cfg.local_roots.push(lr.to_string());
            }
        }
    }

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

    if !explicit_aliases.is_empty() {
        cfg.aliases = explicit_aliases
            .iter()
            .map(|a| a.trim_start_matches(':').to_string())
            .collect();
    } else if !file_aliases.is_empty() {
        cfg.aliases = file_aliases;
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

    // Collect active JVM classpath paths from root + selected aliases
    let mut active_set: BTreeSet<String> = root_paths.into_iter().collect();
    for a in &cfg.aliases {
        if let Some(def) = aliases_map.get(a) {
            if let Some(ep) = def.map_get("extra-paths").and_then(Edn::as_seq) {
                for p in ep {
                    if let Some(s) = p.as_str() {
                        active_set.insert(s.to_string());
                    }
                }
            }
            if let Some(ed) = def.map_get("extra-deps").and_then(Edn::as_map) {
                for (_, v) in ed {
                    if let Some(lr) = v.map_get("local/root").and_then(Edn::as_str) {
                        cfg.local_roots.push(lr.to_string());
                    }
                }
            }
        }
    }
    cfg.active_paths = active_set.into_iter().collect();

    Ok(cfg)
}

/// JVM flags prepended to every `clojure` spawn. C1-only JIT (`TieredStopAtLevel=1`) cuts
/// JVM boot and namespace-loading time substantially for short-lived test/REPL sessions.
/// Set `CLJEMBER_FULL_JIT=1` to keep the full C2 tiered JIT.
pub fn jvm_boot_flags() -> Vec<String> {
    if std::env::var("CLJEMBER_FAST_BOOT").as_deref() == Ok("1") {
        vec!["-J-XX:TieredStopAtLevel=1".to_string()]
    } else {
        Vec::new()
    }
}

pub fn build_nrepl_spawn_args(aliases: &[String]) -> Vec<String> {
    let sdeps = r#"{:aliases {:__cljember_nrepl {:extra-deps {nrepl/nrepl {:mvn/version "1.3.1"}} :main-opts ["-m" "nrepl.cmdline" "--port" "0"]}}}"#;
    let mut alias_flag = String::from("-M");
    for a in aliases {
        alias_flag.push(':');
        alias_flag.push_str(a.trim_start_matches(':'));
    }
    alias_flag.push_str(":__cljember_nrepl");
    let mut args = jvm_boot_flags();
    args.extend(["-Sdeps".to_string(), sdeps.to_string(), alias_flag]);
    args
}

/// Nearest ancestor of `start` (itself included) holding a `deps.edn`, else the nearest one
/// holding `.git`; `None` when neither exists up to the filesystem root.
pub fn discover_project_root(start: &Path) -> Option<PathBuf> {
    let start = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let find = |marker: &str| {
        start
            .ancestors()
            .find(|dir| dir.join(marker).exists())
            .map(Path::to_path_buf)
    };
    find("deps.edn").or_else(|| find(".git"))
}

/// `--project-dir` to use: an explicit (non-`.`) value as given; for the default `.` without a
/// `./deps.edn`, the nearest ancestor project root (see [`discover_project_root`]), else `.`.
pub fn resolve_default_project_dir(project_dir: &Path) -> PathBuf {
    if project_dir != Path::new(".") || project_dir.join("deps.edn").is_file() {
        return project_dir.to_path_buf();
    }
    match discover_project_root(project_dir) {
        Some(root) if fs::canonicalize(".").ok().as_deref() != Some(root.as_path()) => root,
        _ => project_dir.to_path_buf(),
    }
}
