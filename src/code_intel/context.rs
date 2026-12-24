//! `repl warm-up --context` project map and hub namespaces.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use super::scan::{
    FileIntel, ProjectIntel, RichDef, analyze_tree, collect_files, dedup_namespace_files,
    intel_paths, new_parser, parse_paths, path_rank, rel_path_of,
};
use super::slice::is_core_ns;
use super::syntax::ns_form_slice;
use crate::deps_edn::ProjectConfig;

pub const DEFAULT_CONTEXT_MAX_CHARS: usize = 4000;

const MAX_CONTEXT_DETAILED_NS: usize = 45;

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
    line.push_str(" - ");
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
        "cljember project map ({project_name} | aliases: {aliases} | paths: {})\n{} src ns ({} defs), {} test ns. Format (primary src/ hubs first): ns (file, lines) [test: ns] - protocols | multimethods | defs (top: key defs)\n",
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
