use std::fs;
use std::path::{Path, PathBuf};

use crate::code_intel::syntax_error_report;
use crate::deps_edn::discover_project_root;

/// Evaluate a Claude Code `PreToolUse` JSON payload for `Bash`.
/// Returns a JSON decision string only when the payload `cwd` (or the process working directory)
/// lies inside a Clojure project and the command invokes a cold Clojure test runner or script
/// that can run on the warm `cljember` nREPL instead. Commands outside a Clojure project and
/// commands using options `cljember` does not cover (ClojureScript aliases, Kaocha metadata
/// filters, watch mode, plugins) pass through untouched.
pub fn evaluate_pre_bash_hook(stdin_json: &str) -> Option<String> {
    let payload: serde_json::Value = serde_json::from_str(stdin_json).ok()?;
    if let Some(tool) = payload.get("tool_name").and_then(|v| v.as_str())
        && tool != "Bash"
    {
        return None;
    }
    let command = payload
        .get("tool_input")
        .and_then(|ti| ti.get("command"))
        .and_then(|c| c.as_str())?;
    let cwd = payload
        .get("cwd")
        .and_then(|c| c.as_str())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok())?;
    if !inside_project(&cwd) {
        return None;
    }
    let replacement = detect_cold_clojure_test_replacement(command)?;
    let reason = format!(
        "Cold Clojure JVM run blocked: cljember already manages a warm nREPL for this repo. \
Run {replacement} instead (warm nREPL, no JVM startup). \
If a cold JVM is strictly required, prefix with CLJEMBER_ALLOW_COLD_TEST=1."
    );
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": reason,
            }
        })
        .to_string(),
    )
}

/// Evaluate a Claude Code `PostToolUse` JSON payload for `Write`/`Edit`/`Bash`.
/// `Write`/`Edit` check `tool_input.file_path`; `Bash` checks every modified or untracked
/// `.clj`/`.cljc`/`.edn` file of the working tree. Returns `PostToolUse` feedback JSON (exact
/// `file:line:col`, delimiter diagnostics, and a 5-line snippet) only when a file has syntax
/// errors; `None` (no output, 0 tokens) otherwise.
pub fn evaluate_post_edit_hook(stdin_json: &str) -> Option<String> {
    let payload: serde_json::Value = serde_json::from_str(stdin_json).ok()?;
    let cwd = payload
        .get("cwd")
        .and_then(|c| c.as_str())
        .map(PathBuf::from)
        .or_else(|| std::env::current_dir().ok());
    let tool = payload
        .get("tool_name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let files: Vec<(String, PathBuf)> = if tool == "Bash" {
        dirty_clojure_files(cwd.as_deref()?)
    } else {
        let raw = payload
            .get("tool_input")
            .and_then(|ti| ti.get("file_path"))
            .and_then(|p| p.as_str())?;
        let mut path = PathBuf::from(raw);
        if path.is_relative()
            && let Some(cwd) = &cwd
        {
            path = cwd.join(path);
        }
        vec![(raw.to_string(), path)]
    };
    let mut reports = Vec::new();
    for (display, path) in files {
        if !is_clojure_syntax_file(&display) {
            continue;
        }
        if fs::metadata(&path).is_ok_and(|m| m.len() > 4 * 1024 * 1024) {
            continue;
        }
        let Ok(src) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Some(r)) = syntax_error_report(&src) else {
            continue;
        };
        reports.push(format!(
            "Syntax/paren error in {display}:{}:{}: {}.\n{}",
            r.line, r.col, r.message, r.snippet
        ));
        if reports.len() >= 3 {
            break;
        }
    }
    if reports.is_empty() {
        return None;
    }
    let context = format!(
        "{}\nFix parentheses before running tests.",
        reports.join("\n")
    );
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": context,
            }
        })
        .to_string(),
    )
}

/// Whether `dir` or one of its ancestors holds a Clojure project manifest.
fn inside_project(dir: &Path) -> bool {
    discover_project_root(dir)
        .is_some_and(|root| crate::deps_edn::project_manifest(&root).is_some())
}

fn is_clojure_syntax_file(path: &str) -> bool {
    [".clj", ".cljc", ".edn"]
        .iter()
        .any(|ext| path.ends_with(ext))
}

/// Modified and untracked Clojure files of the git working tree containing `cwd` (display path
/// relative to `cwd` when possible). Outside git, files under `cwd` modified in the last 5 min.
fn dirty_clojure_files(cwd: &Path) -> Vec<(String, PathBuf)> {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(cwd)
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
    };
    let display = |p: &Path| {
        p.strip_prefix(cwd)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    };
    if let Some(top) = git(&["rev-parse", "--show-toplevel"])
        && let Some(status) = git(&["status", "--porcelain=v1", "-z", "-uall"])
    {
        let top = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim_end());
        let mut out = Vec::new();
        let entries: Vec<&[u8]> = status.stdout.split(|&b| b == 0).collect();
        let mut i = 0;
        while i < entries.len() {
            let rec = entries[i];
            i += 1;
            if rec.len() < 4 {
                continue;
            }
            let code = &rec[0..2];
            if code[0] == b'R' || code[0] == b'C' {
                i += 1;
            }
            if code.contains(&b'D') {
                continue;
            }
            let rel = String::from_utf8_lossy(&rec[3..]).into_owned();
            if is_clojure_syntax_file(&rel) {
                let abs = top.join(&rel);
                out.push((display(&abs), abs));
            }
        }
        return out;
    }
    let mut out = Vec::new();
    let since = std::time::SystemTime::now() - std::time::Duration::from_secs(300);
    let mut stack = vec![(cwd.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            visited += 1;
            if visited > 20_000 {
                return out;
            }
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || matches!(name.as_str(), "target" | "node_modules") {
                continue;
            }
            if p.is_dir() {
                if depth < 8 {
                    stack.push((p, depth + 1));
                }
            } else if is_clojure_syntax_file(&name)
                && e.metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t >= since)
            {
                out.push((display(&p), p));
            }
        }
    }
    out
}

fn detect_cold_clojure_test_replacement(command: &str) -> Option<String> {
    detect_in_script(command, 0)
}

fn detect_in_script(command: &str, depth: usize) -> Option<String> {
    if depth > 4 || command.contains("CLJEMBER_ALLOW_COLD_TEST=1") {
        return None;
    }
    let mut heredoc_end: Option<String> = None;
    let mut active_lines = Vec::new();
    for line in command.lines() {
        if let Some(delim) = &heredoc_end {
            if line.trim() == delim {
                heredoc_end = None;
            }
            continue;
        }
        active_lines.push(line);
        if let Some(idx) = line.find("<<") {
            let rest = line[idx + 2..].trim_start_matches('-').trim_start();
            let raw = rest.split_whitespace().next().unwrap_or("");
            let delim = raw.trim_matches(|c| c == '\'' || c == '"');
            if !delim.is_empty() && delim.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                heredoc_end = Some(delim.to_string());
            }
        }
    }
    let script = active_lines.join("\n");
    split_shell_segments(&script)
        .iter()
        .find_map(|seg| detect_in_tokens(&shell_words(seg), depth))
}

fn is_env_assignment(tok: &str) -> bool {
    tok.split_once('=').is_some_and(|(k, _)| {
        !k.is_empty()
            && !k.starts_with(|c: char| c.is_ascii_digit())
            && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

/// Detect a cold runner in one simple command, unwrapping `timeout`, `env`, `time`, `nice`,
/// `nohup`, subshell parentheses, `eval "..."`, and `bash|sh -c "..."`.
fn detect_in_tokens(tokens: &[String], depth: usize) -> Option<String> {
    let tokens: Vec<String> = tokens
        .iter()
        .map(|t| {
            t.trim_start_matches(['(', '{'])
                .trim_end_matches([')', '}'])
        })
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .collect();
    let base = |t: &str| t.rsplit('/').next().unwrap_or(t).to_string();
    let mut idx = 0;
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if is_env_assignment(tok) {
            idx += 1;
            continue;
        }
        match base(tok).as_str() {
            "timeout" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    let opt = tokens[idx].as_str();
                    idx += if matches!(opt, "-s" | "-k" | "--signal" | "--kill-after") {
                        2
                    } else {
                        1
                    };
                }
                idx += 1; // duration
            }
            "env" => {
                idx += 1;
                while idx < tokens.len()
                    && (tokens[idx].starts_with('-') || is_env_assignment(&tokens[idx]))
                {
                    idx += if matches!(tokens[idx].as_str(), "-u" | "-C" | "--unset" | "--chdir") {
                        2
                    } else {
                        1
                    };
                }
            }
            "nice" => {
                idx += 1;
                if tokens.get(idx).is_some_and(|t| t == "-n") {
                    idx += 2;
                } else if tokens.get(idx).is_some_and(|t| t.starts_with('-')) {
                    idx += 1;
                }
            }
            "time" | "nohup" | "command" | "exec" | "builtin" => {
                idx += 1;
                while idx < tokens.len() && tokens[idx].starts_with('-') {
                    idx += 1;
                }
            }
            "eval" => return detect_in_script(&tokens[idx + 1..].join(" "), depth + 1),
            "bash" | "sh" | "zsh" | "dash" => {
                let c = tokens[idx + 1..]
                    .iter()
                    .position(|t| t.starts_with('-') && !t.starts_with("--") && t.contains('c'))?;
                let script = tokens.get(idx + 1 + c + 1)?;
                return detect_in_script(script, depth + 1);
            }
            _ => break,
        }
    }
    let exe = base(tokens.get(idx)?);
    let args = &tokens[idx + 1..];
    match exe.as_str() {
        "clojure" | "clj" => detect_clojure_cli(args),
        "java" => detect_java_clojure_main(args),
        "kaocha" => (!has_unsupported_runner_option(args)).then(|| test_runner_replacement(args)),
        _ => None,
    }
}

fn eval_file_replacement(file: &str) -> String {
    format!("`cljember repl eval-code --code file://{file} --output table`")
}

/// `-i`/`--init` script argument.
fn init_file_arg(args: &[String]) -> Option<&str> {
    args.iter()
        .position(|a| a == "-i" || a == "--init")
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

/// Runner options whose behavior the warm `cljember` commands do not reproduce: ClojureScript
/// builds, Kaocha metadata filters, watch mode, plugins, and introspection-only flags.
fn has_unsupported_runner_option(args: &[String]) -> bool {
    args.iter().any(|a| {
        let lower = a.to_ascii_lowercase();
        lower.contains("cljs")
            || lower.contains("shadow")
            || matches!(
                a.as_str(),
                "--focus-meta"
                    | "--skip-meta"
                    | "--watch"
                    | "--no-watch"
                    | "--plugin"
                    | "--print-config"
                    | "--print-test-plan"
                    | "--print-result"
                    | "--test-help"
                    | "--version"
                    | "--help"
                    | "-h"
            )
    })
}

/// `-M:a:b` / `-X:a:b` / `-T:a:b` alias chains naming a test or runner alias.
fn is_test_alias_chain(a: &str) -> bool {
    ["-M:", "-X:", "-T:"]
        .iter()
        .find_map(|p| a.strip_prefix(p))
        .is_some_and(|chain| {
            chain
                .split(':')
                .any(|alias| alias.contains("test") || alias == "runner" || alias == "kaocha")
        })
}

fn is_test_runner_arg(a: &str) -> bool {
    a.contains("kaocha.runner")
        || a.contains("cognitect.test-runner")
        || a.contains("clj-test-runner")
        || a.contains("test-runner")
}

fn detect_clojure_cli(args: &[String]) -> Option<String> {
    if args.iter().any(|a| {
        a.contains("nrepl.cmdline")
            || a == "-Spath"
            || a == "-Stree"
            || a == "-Sdescribe"
            || a == "-Sverbose"
    }) {
        return None;
    }
    if let Some(file) = init_file_arg(args) {
        return Some(eval_file_replacement(file));
    }
    if args.iter().any(|a| a == "-e" || a == "--eval") {
        return None;
    }
    let is_test_runner = args
        .iter()
        .any(|a| is_test_runner_arg(a) || is_test_alias_chain(a));
    (is_test_runner && !has_unsupported_runner_option(args)).then(|| test_runner_replacement(args))
}

fn detect_java_clojure_main(args: &[String]) -> Option<String> {
    if !args.iter().any(|a| a == "clojure.main") || args.iter().any(|a| a.contains("nrepl")) {
        return None;
    }
    if args.iter().any(|a| is_test_runner_arg(a)) {
        return (!has_unsupported_runner_option(args)).then(|| test_runner_replacement(args));
    }
    if let Some(file) = init_file_arg(args) {
        return Some(eval_file_replacement(file));
    }
    if args.iter().any(|a| a == "-e" || a == "--eval") {
        return Some("`cljember repl eval-code --code '<expr>' --output table`".to_string());
    }
    let main_at = args.iter().position(|a| a == "clojure.main")?;
    args[main_at + 1..]
        .iter()
        .find(|a| a.ends_with(".clj") || a.ends_with(".cljc"))
        .map(|f| eval_file_replacement(f))
}

fn test_runner_replacement(args: &[String]) -> String {
    let mut focus_ns = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if matches!(args[i].as_str(), "--focus" | "-n" | "--namespace") && i + 1 < args.len() {
            let candidate = args[i + 1]
                .trim_matches(|c| c == '\'' || c == '"')
                .trim_start_matches(':');
            if !candidate.is_empty()
                && !candidate.starts_with('-')
                && candidate
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
                && (candidate.contains('.') || candidate.ends_with("-test"))
            {
                focus_ns.push(candidate.to_string());
            }
            i += 2;
            continue;
        }
        i += 1;
    }
    if !focus_ns.is_empty() {
        return format!(
            "`cljember test run-namespaces --namespaces {} --output table`",
            focus_ns.join(",")
        );
    }
    "`cljember test run-changed --output table` (default: topological reload + affected tests + clj-kondo; use it after every edit) or `cljember test run-namespaces --namespaces <ns> --output table` (specific test namespaces)"
        .to_string()
}

fn split_shell_segments(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                cur.push(c);
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '\'' if !in_double => {
                in_single = !in_single;
                cur.push(c);
            }
            '"' if !in_single => {
                in_double = !in_double;
                cur.push(c);
            }
            ';' | '\n' if !in_single && !in_double => {
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            '&' | '|' if !in_single && !in_double => {
                if chars.peek() == Some(&c) {
                    chars.next();
                }
                if !cur.trim().is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

fn shell_words(seg: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = seg.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if !in_single => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Claude Code hook entries (`SessionStart`, `PreToolUse`, `PostToolUse`) wiring `cljember`.
pub fn claude_hooks_config() -> serde_json::Value {
    serde_json::json!({
        "hooks": {
            "SessionStart": [{
                "hooks": [{
                    "type": "command",
                    "command": "cljember repl warm-up --context"
                }]
            }],
            "PreToolUse": [{
                "matcher": "Bash",
                "hooks": [{
                    "type": "command",
                    "command": "cljember agent hook-pre-bash"
                }]
            }],
            "PostToolUse": [{
                "matcher": "Write|Edit|Bash",
                "hooks": [{
                    "type": "command",
                    "command": "cljember agent hook-post-edit"
                }]
            }]
        }
    })
}

fn hook_entry_commands(entry: &serde_json::Value) -> Vec<&str> {
    entry
        .get("hooks")
        .and_then(|h| h.as_array())
        .map(|hooks| {
            hooks
                .iter()
                .filter_map(|h| h.get("command").and_then(|c| c.as_str()))
                .collect()
        })
        .unwrap_or_default()
}

/// Merge the `cljember` hook entries into a Claude Code settings document, keeping every existing
/// key and hook. An entry is added only when no existing entry of the same event already runs the
/// same command, so repeated merges are idempotent. Returns whether `settings` changed.
pub fn merge_claude_hooks(settings: &mut serde_json::Value) -> Result<bool, String> {
    let root = settings
        .as_object_mut()
        .ok_or_else(|| "settings document is not a JSON object".to_string())?;
    let hooks = root
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(|| "`hooks` in the settings document is not a JSON object".to_string())?;
    let wanted = claude_hooks_config();
    let mut changed = false;
    for (event, entries) in wanted["hooks"].as_object().into_iter().flatten() {
        let existing = hooks
            .entry(event.clone())
            .or_insert_with(|| serde_json::json!([]))
            .as_array_mut()
            .ok_or_else(|| format!("`hooks.{event}` in the settings document is not an array"))?;
        for entry in entries.as_array().into_iter().flatten() {
            let present = hook_entry_commands(entry).iter().all(|cmd| {
                existing
                    .iter()
                    .any(|e| hook_entry_commands(e).contains(cmd))
            });
            if !present {
                existing.push(entry.clone());
                changed = true;
            }
        }
    }
    Ok(changed)
}

/// Merge the `cljember` hooks into `<project_dir>/.claude/settings.json` (created when missing).
/// Returns the settings path and whether the file was written.
pub fn write_claude_settings(project_dir: &Path) -> Result<(PathBuf, bool), String> {
    let dir = project_dir.join(".claude");
    let path = dir.join("settings.json");
    let mut settings = match fs::read_to_string(&path) {
        Ok(text) if text.trim().is_empty() => serde_json::json!({}),
        Ok(text) => serde_json::from_str(&text)
            .map_err(|e| format!("failed to parse {}: {e}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(format!("failed to read {}: {e}", path.display())),
    };
    let changed = merge_claude_hooks(&mut settings)
        .map_err(|e| format!("cannot merge hooks into {}: {e}", path.display()))?;
    if !changed && path.is_file() {
        return Ok((path, false));
    }
    fs::create_dir_all(&dir).map_err(|e| format!("failed to create {}: {e}", dir.display()))?;
    let mut text = serde_json::to_string_pretty(&settings)
        .map_err(|e| format!("failed to serialize settings: {e}"))?;
    text.push('\n');
    fs::write(&path, text).map_err(|e| format!("failed to write {}: {e}", path.display()))?;
    Ok((path, true))
}
