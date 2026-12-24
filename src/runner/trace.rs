//! ANSI stripping, stack-trace trimming, and stale-protocol detection.

use std::collections::BTreeSet;

/// Whether `text` reports a Clojure stale-protocol / reloaded-record failure: a protocol method
/// with no implementation for a class, or a `ClassCastException` between two same-named classes
/// (one from before and one from after a `defrecord`/`deftype`/`defprotocol` reload).
pub fn is_stale_protocol_error(text: &str) -> bool {
    if text.contains("AbstractMethodError") || text.contains("IncompatibleClassChangeError") {
        return true;
    }
    if text.lines().any(|l| {
        l.find("No implementation of method:").is_some_and(|i| {
            let rest = &l[i..];
            rest.find(" of protocol: ").is_some_and(|j| {
                const FOUND: &str = " found for class:";
                rest[j..].find(FOUND).is_some_and(|k| {
                    let cls = rest[j + k + FOUND.len()..]
                        .split_whitespace()
                        .next()
                        .unwrap_or("")
                        .trim_matches(|c: char| {
                            matches!(c, '(' | ')' | ',' | ';' | ':' | '"' | '\'' | ']')
                        });
                    !cls.is_empty()
                        && cls != "nil"
                        && !cls.starts_with('[')
                        && !cls.starts_with("java.")
                        && !cls.starts_with("javax.")
                        && !cls.starts_with("jdk.")
                        && !cls.starts_with("clojure.lang.")
                })
            })
        })
    }) {
        return true;
    }
    const CAST: &str = " cannot be cast to ";
    let token = |s: &str| {
        s.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | ':' | '"' | '\'' | '[' | ']'))
            .to_string()
    };
    if text.match_indices(CAST).any(|(i, _)| {
        let left = text[..i].split_whitespace().next_back().map(token);
        let right_str = &text[i + CAST.len()..];
        let right_str = right_str.strip_prefix("class ").unwrap_or(right_str);
        let right = right_str.split_whitespace().next().map(token);
        matches!((left, right), (Some(l), Some(r)) if !l.is_empty() && l == r)
    }) {
        return true;
    }
    if text.contains(CAST) {
        const DCL: &str = "clojure.lang.DynamicClassLoader";
        let mut addrs = BTreeSet::new();
        for (idx, _) in text.match_indices(DCL) {
            let rest = text[idx + DCL.len()..].trim_start();
            if let Some(after_at) = rest.strip_prefix('@') {
                let hex: String = after_at
                    .chars()
                    .take_while(|c| c.is_ascii_hexdigit())
                    .collect();
                if !hex.is_empty() {
                    addrs.insert(hex);
                }
            }
        }
        if addrs.len() >= 2 {
            return true;
        }
    }
    false
}

/// Whether a failing test-namespace output reports a compile/load failure (syntax error,
/// missing file or namespace) rather than an ordinary assertion failure.
pub fn is_load_error_text(text: &str) -> bool {
    [
        "Syntax error",
        "CompilerException",
        "Could not locate",
        "No namespace:",
    ]
    .iter()
    .any(|p| text.contains(p))
}

/// Remove ANSI/VT escape sequences (CSI color/SGR codes, OSC, DCS, charset, and 2-byte ESC).
pub fn strip_ansi(s: &str) -> String {
    if !s.contains('\x1b') {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() {
            break;
        }
        match bytes[i + 1] {
            // CSI: ESC [ <params 0x30..=0x3F>* <interm 0x20..=0x2F>* <final 0x40..=0x7E>
            b'[' => {
                i += 2;
                while i < bytes.len() && (0x30..=0x3F).contains(&bytes[i]) {
                    i += 1;
                }
                while i < bytes.len() && (0x20..=0x2F).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() && (0x40..=0x7E).contains(&bytes[i]) {
                    i += 1;
                }
            }
            // OSC: ESC ] ... (BEL | ESC \)
            b']' => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // DCS / SOS / PM / APC: terminated by ST (ESC \)
            b'P' | b'X' | b'^' | b'_' => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // Character set designation: ESC ( X, etc.
            b'(' | b')' | b'*' | b'+' => {
                i = (i + 3).min(bytes.len());
            }
            _ => {
                i += 2;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

enum FrameLine {
    NotFrame,
    MoreOmitted,
    Frame(String),
}

fn is_frame_target_token(tok: &str) -> bool {
    if tok.is_empty() || tok.ends_with(':') {
        return false;
    }
    let first = tok.as_bytes()[0];
    if matches!(first, b'(' | b'[' | b'{' | b'"' | b':' | b'\'' | b';') {
        return false;
    }
    !tok.bytes().any(|b| b.is_ascii_whitespace())
        && (tok.contains('.') || tok.contains('$') || tok.contains('/'))
}

fn is_frame_source(loc: &str) -> bool {
    let loc = loc.trim();
    if matches!(
        loc,
        "Native Method" | "Unknown Source" | "NO_SOURCE_FILE" | "REPL Input"
    ) {
        return true;
    }
    if let Some((file, line)) = loc.rsplit_once(':') {
        let line = line.trim();
        let digits = line.strip_prefix('-').unwrap_or(line);
        if !file.is_empty() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    [".java", ".clj", ".cljc", ".cljs", ".kt", ".scala"]
        .iter()
        .any(|ext| loc.ends_with(ext))
}

fn is_pretty_frame_source(right: &str) -> bool {
    let mut s = right.trim();
    // Strip optional trailing repetition notes such as `(repeats 2 times)` or `[repeated 2 times]`
    if let Some((head, tail)) = s.rsplit_once(" (repeat")
        && tail.ends_with(')')
    {
        s = head.trim_end();
    } else if let Some((head, tail)) = s.rsplit_once(" [repeat")
        && tail.ends_with(']')
    {
        s = head.trim_end();
    }
    if matches!(
        s,
        "REPL Input"
            | "NO_SOURCE_FILE"
            | "(Unknown Source)"
            | "Unknown Source"
            | "Native Method"
            | "(Native Method)"
    ) {
        return true;
    }
    if let Some((file, line)) = s.rsplit_once(':') {
        let file = file.trim();
        let line = line.trim();
        let has_ext = [
            ".clj", ".cljc", ".cljs", ".java", ".kt", ".scala", ".groovy",
        ]
        .iter()
        .any(|ext| file.ends_with(ext));
        if has_ext
            && !file.bytes().any(|b| b.is_ascii_whitespace())
            && !line.is_empty()
            && line.bytes().all(|b| b.is_ascii_digit())
        {
            return true;
        }
    }
    !s.bytes().any(|b| b.is_ascii_whitespace())
        && [
            ".clj", ".cljc", ".cljs", ".java", ".kt", ".scala", ".groovy",
        ]
        .iter()
        .any(|ext| s.ends_with(ext))
}

fn classify_frame_line(line: &str) -> FrameLine {
    let plain = strip_ansi(line);
    let trimmed = plain.trim_start();
    let indent = plain.len() - trimmed.len();
    if trimmed.is_empty() {
        return FrameLine::NotFrame;
    }
    if indent > 0 {
        // Java `... 42 more`
        if let Some(rest) = trimmed.strip_prefix("... ")
            && let Some(num) = rest.strip_suffix(" more")
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
        {
            return FrameLine::MoreOmitted;
        }
        // Java (`\tat pkg.Cls.m(File.java:1)`) and clojure.stacktrace (` at pkg.Cls.m (File.java:1)`)
        if let Some(rest) = trimmed.strip_prefix("at ") {
            let rest = rest.trim_start();
            if let Some((target_part, loc_part)) = rest.split_once('(') {
                let target = target_part.trim_end();
                if is_frame_target_token(target) && loc_part.contains(')') {
                    return FrameLine::Frame(target.to_string());
                }
            }
        }
        // clojure.stacktrace continuation (`    pkg.Cls$fn.invoke (file.clj:12)`)
        if indent >= 2
            && let Some((target_part, loc_rest)) = trimmed.split_once(" (")
            && let Some(loc) = loc_rest.trim_end().strip_suffix(')')
            && is_frame_target_token(target_part)
            && is_frame_source(loc)
        {
            return FrameLine::Frame(target_part.to_string());
        }
    }
    // io.aviso/pretty & clj-commons/pretty column-aligned frames (`  ns/fn   file.clj:  12`).
    // The widest frame in a right-aligned pretty trace can have 0 leading spaces (with >=2 spaces
    // separating the symbol column from the file:line column).
    if let Some(ws_idx) = trimmed.find(|c: char| c.is_ascii_whitespace()) {
        let target = &trimmed[..ws_idx];
        let after_target = &trimmed[ws_idx..];
        let right = after_target.trim_start();
        let gap = after_target.len() - right.len();
        let right = right.trim_end();
        let is_eval_target = target
            .strip_prefix("eval")
            .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()));
        if (indent > 0 || gap >= 2)
            && (is_frame_target_token(target) || (is_eval_target && right == "REPL Input"))
            && is_pretty_frame_source(right)
        {
            return FrameLine::Frame(target.to_string());
        }
    }
    FrameLine::NotFrame
}

fn is_project_frame(target: &str, project_ns_lookup: &BTreeSet<String>) -> bool {
    if project_ns_lookup.is_empty() {
        return false;
    }
    // Exclude nREPL eval wrapper classes (`user$eval1234...`) even when the repo defines `user`.
    if let Some(rest) = target.strip_prefix("user$eval")
        && rest.bytes().next().is_some_and(|b| b.is_ascii_digit())
    {
        return false;
    }
    if let Some((ns_part, _)) = target.split_once('/')
        && project_ns_lookup.contains(ns_part)
    {
        return true;
    }
    if let Some((ns_part, _)) = target.split_once('$')
        && project_ns_lookup.contains(ns_part)
    {
        return true;
    }
    if let Some((class_name, _method)) = target.rsplit_once('.') {
        if project_ns_lookup.contains(class_name) {
            return true;
        }
        if let Some((pkg, _simple)) = class_name.rsplit_once('.')
            && project_ns_lookup.contains(pkg)
        {
            return true;
        }
    }
    false
}

/// Trim JVM/Clojure stack traces to frames belonging to `project_namespaces` while preserving
/// every exception header, `Caused by:` chain, assertion diff, and non-trace output.
/// When a stack-frame block has no project frames, keep up to the top 3 frames.
pub fn trim_stack_traces(text: &str, project_namespaces: &BTreeSet<String>) -> String {
    let mut lookup = BTreeSet::new();
    for ns in project_namespaces {
        lookup.insert(ns.clone());
        lookup.insert(ns.replace('-', "_"));
    }

    let mut out: Vec<String> = Vec::new();
    let mut block: Vec<(&str, Option<String>)> = Vec::new();

    let flush_block = |block: &mut Vec<(&str, Option<String>)>, out: &mut Vec<String>| {
        if block.is_empty() {
            return;
        }
        let mut project_lines: Vec<&str> = Vec::new();
        let mut non_project_count = 0usize;
        let mut real_frames: Vec<&str> = Vec::new();
        let mut more_count = 0usize;

        for (line, target_opt) in block.drain(..) {
            match target_opt {
                Some(ref target) => {
                    real_frames.push(line);
                    if is_project_frame(target, &lookup) {
                        project_lines.push(line);
                    } else {
                        non_project_count += 1;
                    }
                }
                None => {
                    more_count += 1;
                }
            }
        }

        if !project_lines.is_empty() {
            for line in project_lines {
                out.push(line.to_string());
            }
            let omitted = non_project_count + more_count;
            if omitted > 0 {
                let noun = if omitted == 1 { "frame" } else { "frames" };
                out.push(format!(
                    "    ... ({omitted} non-project {noun} omitted; pass --full-trace to show all)"
                ));
            }
        } else {
            const FALLBACK_KEEP: usize = 3;
            let keep = real_frames.len().min(FALLBACK_KEEP);
            for line in &real_frames[..keep] {
                out.push((*line).to_string());
            }
            let omitted = real_frames.len().saturating_sub(keep) + more_count;
            if omitted > 0 {
                let noun = if omitted == 1 { "frame" } else { "frames" };
                out.push(format!(
                    "    ... ({omitted} {noun} omitted; pass --full-trace to show all)"
                ));
            }
        }
    };

    for line in text.lines() {
        match classify_frame_line(line) {
            FrameLine::NotFrame => {
                flush_block(&mut block, &mut out);
                out.push(line.to_string());
            }
            FrameLine::MoreOmitted => block.push((line, None)),
            FrameLine::Frame(target) => block.push((line, Some(target))),
        }
    }
    flush_block(&mut block, &mut out);

    let mut joined = out.join("\n");
    if text.ends_with('\n') && !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

pub(super) fn truncate_output(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n... [truncated]", &s[..end])
}
