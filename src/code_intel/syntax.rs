//! Failing `deftest` source extraction and delimiter/syntax diagnostics.

use super::scan::{FileIntel, new_parser, truncate_chars};
use serde::Serialize;
use tree_sitter::Node;

// ---------------------------------------------------------------------------------------------
// 4. Failing deftest snippets
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct FailingTestSnippet {
    pub test_name: String,
    pub file: String,
    pub start_line: usize,
    pub end_line: usize,
    pub source: String,
}

const FAILING_SNIPPET_MAX_LINES: usize = 40;

const FAILING_SNIPPET_MAX_TESTS: usize = 3;

/// Test names from `FAIL in (name)` / `ERROR in (name)` lines, in order, deduplicated.
pub fn failing_test_names(output: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in output.lines() {
        for marker in ["FAIL in (", "ERROR in ("] {
            if let Some(i) = line.find(marker) {
                let rest = &line[i + marker.len()..];
                if let Some(end) = rest.find(')') {
                    // Nested `testing` / composed tests print `(outer inner)`; the last is the deftest.
                    if let Some(name) = rest[..end].split_whitespace().last()
                        && !names.iter().any(|n: &String| n == name)
                    {
                        names.push(name.to_string());
                    }
                }
            }
        }
    }
    names
}

pub fn failing_test_snippets(file: &FileIntel, output: &str) -> Vec<FailingTestSnippet> {
    failing_test_names(output)
        .into_iter()
        .filter_map(|name| {
            file.defs
                .iter()
                .find(|d| matches!(d.kind.as_str(), "deftest" | "defspec") && d.name == name)
        })
        .take(FAILING_SNIPPET_MAX_TESTS)
        .map(|d| {
            let total = d.source.lines().count();
            let mut source = d
                .source
                .lines()
                .take(FAILING_SNIPPET_MAX_LINES)
                .collect::<Vec<_>>()
                .join("\n");
            if total > FAILING_SNIPPET_MAX_LINES {
                source.push_str(&format!(
                    "\n;; ... [{} more lines]",
                    total - FAILING_SNIPPET_MAX_LINES
                ));
            }
            FailingTestSnippet {
                test_name: d.name.clone(),
                file: d.rel_path.clone(),
                start_line: d.start_line,
                end_line: d.end_line,
                source,
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// 5. Syntax diagnostics
// ---------------------------------------------------------------------------------------------

/// Delimiter balance of Clojure source, skipping strings, comments, and character literals.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DelimiterBalance {
    /// Opened/closed counts for `(`/`)`, `[`/`]`, `{`/`}`.
    pub counts: [(usize, usize); 3],
    /// Unclosed openers: `(delimiter, line, col)` (1-based).
    pub unclosed: Vec<(char, usize, usize)>,
    /// Unexpected or mismatched closers: `(delimiter, line, col)`.
    pub unexpected: Vec<(char, usize, usize)>,
}

pub fn delimiter_balance(src: &str) -> DelimiterBalance {
    let mut bal = DelimiterBalance::default();
    let mut stack: Vec<(char, usize, usize)> = Vec::new();
    let (mut line, mut col) = (1usize, 0usize);
    let mut chars = src.chars().peekable();
    let advance = |c: char, line: &mut usize, col: &mut usize| {
        if c == '\n' {
            *line += 1;
            *col = 0;
        } else {
            *col += 1;
        }
    };
    while let Some(c) = chars.next() {
        advance(c, &mut line, &mut col);
        match c {
            ';' => {
                while let Some(&n) = chars.peek() {
                    if n == '\n' {
                        break;
                    }
                    chars.next();
                    advance(n, &mut line, &mut col);
                }
            }
            '"' => {
                while let Some(n) = chars.next() {
                    advance(n, &mut line, &mut col);
                    if n == '\\' {
                        if let Some(e) = chars.next() {
                            advance(e, &mut line, &mut col);
                        }
                    } else if n == '"' {
                        break;
                    }
                }
            }
            '\\' => {
                if let Some(n) = chars.next() {
                    advance(n, &mut line, &mut col);
                }
            }
            '(' | '[' | '{' => {
                let i = "([{".find(c).unwrap_or(0);
                bal.counts[i].0 += 1;
                stack.push((c, line, col));
            }
            ')' | ']' | '}' => {
                let i = ")]}".find(c).unwrap_or(0);
                bal.counts[i].1 += 1;
                let want = ['(', '[', '{'][i];
                match stack.last() {
                    Some((open, _, _)) if *open == want => {
                        stack.pop();
                    }
                    _ => bal.unexpected.push((c, line, col)),
                }
            }
            _ => {}
        }
    }
    bal.unclosed = stack;
    bal
}

/// `None` when `src` parses without errors; otherwise a one-line diagnostic with up to 5
/// tree-sitter error/missing positions and the delimiter balance.
pub fn syntax_diagnostics(src: &str) -> Result<Option<String>, String> {
    let mut parser = new_parser()?;
    let tree = parser
        .parse(src, None)
        .ok_or_else(|| "failed to parse source".to_string())?;
    if !tree.root_node().has_error() {
        return Ok(None);
    }
    let mut errors = Vec::new();
    collect_error_nodes(tree.root_node(), &mut errors);
    let bal = delimiter_balance(src);
    let mut parts = Vec::new();
    for (open, l, c) in bal.unclosed.iter().rev().take(3) {
        parts.push(format!("unclosed `{open}` opened at {l}:{c}"));
    }
    for (close, l, c) in bal.unexpected.iter().take(3) {
        parts.push(format!("unmatched `{close}` at {l}:{c}"));
    }
    if !errors.is_empty() {
        parts.push(format!("parse errors at {}", errors.join(", ")));
    }
    let [p, b, br] = bal.counts;
    parts.push(format!(
        "balance: ( {} vs ) {}, [ {} vs ] {}, {{ {} vs }} {}",
        p.0, p.1, b.0, b.1, br.0, br.1
    ));
    Ok(Some(parts.join("; ")))
}

/// A syntax error located at one `line:col` (1-based) with a numbered 5-line snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxErrorReport {
    pub line: usize,
    pub col: usize,
    /// One-line diagnostic (see [`syntax_diagnostics`]).
    pub message: String,
    /// `L<n>: <text>` lines around `line` (the error line marked with `>>`).
    pub snippet: String,
}

/// `None` when `src` parses cleanly; otherwise the most likely error position: the first
/// unmatched closer, else the innermost unclosed opener, else the first tree-sitter error.
pub fn syntax_error_report(src: &str) -> Result<Option<SyntaxErrorReport>, String> {
    let Some(message) = syntax_diagnostics(src)? else {
        return Ok(None);
    };
    let bal = delimiter_balance(src);
    let pos = bal
        .unexpected
        .first()
        .or(bal.unclosed.last())
        .map(|(_, l, c)| (*l, *c))
        .or_else(|| {
            let mut parser = new_parser().ok()?;
            let tree = parser.parse(src, None)?;
            let mut errs = Vec::new();
            collect_error_nodes(tree.root_node(), &mut errs);
            let first = errs.first()?;
            let mut it = first.split([':', ' ']);
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .unwrap_or((1, 1));
    let lines: Vec<&str> = src.lines().collect();
    let (line, col) = pos;
    let lo = line.saturating_sub(2).max(1);
    let hi = (line + 2).min(lines.len().max(1));
    let snippet = (lo..=hi)
        .filter_map(|n| {
            let text = lines.get(n - 1)?;
            let mark = if n == line { ">>" } else { "  " };
            Some(format!("{mark}L{n}: {}", truncate_chars(text, 160)))
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(Some(SyntaxErrorReport {
        line,
        col,
        message,
        snippet,
    }))
}

fn collect_error_nodes(node: Node<'_>, out: &mut Vec<String>) {
    if out.len() >= 5 {
        return;
    }
    if node.is_missing() {
        let p = node.start_position();
        out.push(format!(
            "{}:{} (missing `{}`)",
            p.row + 1,
            p.column + 1,
            node.kind()
        ));
        return;
    }
    if node.is_error() {
        let p = node.start_position();
        out.push(format!("{}:{}", p.row + 1, p.column + 1));
    }
    if !node.has_error() {
        return;
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        collect_error_nodes(child, out);
    }
}

// ---------------------------------------------------------------------------------------------
// 6. Hub namespaces (background preload)
// ---------------------------------------------------------------------------------------------

fn skip_ws_and_comments(src: &str, mut i: usize) -> usize {
    while i < src.len() {
        let Some(ch) = src[i..].chars().next() else {
            break;
        };
        if ch.is_whitespace() || ch == ',' {
            i += ch.len_utf8();
        } else if ch == ';' {
            i = src[i..].find('\n').map_or(src.len(), |nl| i + nl + 1);
        } else {
            break;
        }
    }
    i
}

fn skip_string_body(src: &str, start_after_quote: usize) -> Option<usize> {
    let mut it = src[start_after_quote..].char_indices();
    while let Some((off, ch)) = it.next() {
        if ch == '\\' {
            it.next();
        } else if ch == '"' {
            return Some(start_after_quote + off + 1);
        }
    }
    None
}

fn read_next_live_form_span(src: &str, mut i: usize) -> Option<(usize, usize)> {
    loop {
        i = skip_ws_and_comments(src, i);
        if i >= src.len() {
            return None;
        }
        let rest = &src[i..];
        if rest.starts_with("#_") || rest.starts_with("#^") {
            let (_, after) = read_next_live_form_span(src, i + 2)?;
            i = after;
            continue;
        }
        if rest.starts_with('^') {
            let (_, after) = read_next_live_form_span(src, i + 1)?;
            i = after;
            continue;
        }
        if let Some(prefix_len) = ["~@", "#'", "'", "`", "~", "@"]
            .into_iter()
            .find_map(|p| rest.starts_with(p).then_some(p.len()))
        {
            let (_, end) = read_next_live_form_span(src, i + prefix_len)?;
            return Some((i, end));
        }
        if rest.starts_with('"') {
            let end = skip_string_body(src, i + 1)?;
            return Some((i, end));
        }
        if rest.starts_with("#\"") {
            let end = skip_string_body(src, i + 2)?;
            return Some((i, end));
        }
        if let Some(after_bs) = rest.strip_prefix('\\') {
            let mut chars = after_bs.char_indices();
            let (_, first_ch) = chars.next()?;
            let mut end = i + 1 + first_ch.len_utf8();
            if first_ch.is_alphanumeric() {
                for (off, ch) in chars {
                    if ch.is_whitespace()
                        || matches!(
                            ch,
                            ',' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';' | '\\'
                        )
                    {
                        break;
                    }
                    end = i + 1 + off + ch.len_utf8();
                }
            }
            return Some((i, end));
        }
        if rest.starts_with(['(', '[', '{']) {
            let len = balanced_end(rest)?;
            return Some((i, i + len));
        }
        if let Some(after_hash) = rest.strip_prefix('#').filter(|s| s.starts_with(['(', '{'])) {
            let len = balanced_end(after_hash)?;
            return Some((i, i + 1 + len));
        }
        if let Some(rc_len) = ["#?@(", "#?("]
            .into_iter()
            .find_map(|p| rest.starts_with(p).then_some(p.len() - 1))
        {
            let len = balanced_end(&rest[rc_len..])?;
            return Some((i, i + rc_len + len));
        }
        if let Some(after_hash) = rest.strip_prefix('#') {
            let mut tag_end = i + 1;
            for (off, ch) in after_hash.char_indices() {
                if ch.is_whitespace()
                    || matches!(
                        ch,
                        ',' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';' | '\\'
                    )
                {
                    break;
                }
                tag_end = i + 1 + off + ch.len_utf8();
            }
            if tag_end > i + 1 {
                let (_, end) = read_next_live_form_span(src, tag_end)?;
                return Some((i, end));
            }
        }
        let mut end = i;
        for (off, ch) in rest.char_indices() {
            if ch.is_whitespace()
                || matches!(
                    ch,
                    ',' | '(' | ')' | '[' | ']' | '{' | '}' | '"' | ';' | '\\'
                )
            {
                break;
            }
            end = i + off + ch.len_utf8();
        }
        if end == i {
            let ch = rest.chars().next()?;
            end = i + ch.len_utf8();
        }
        return Some((i, end));
    }
}

/// Text of the file's leading live `(ns ...)` form, skipping comments, `#_` reader discards,
/// strings, character literals, quoted forms, and preceding top-level forms.
pub(super) fn ns_form_slice(src: &str) -> Option<&str> {
    let mut pos = 0;
    while let Some((start, end)) = read_next_live_form_span(src, pos) {
        pos = end;
        let form = &src[start..end];
        if let Some(after_ns) = form.strip_prefix("(ns")
            && after_ns.starts_with(|c: char| c.is_whitespace() || matches!(c, ',' | '^'))
        {
            return Some(form);
        }
        if form.starts_with("#?(") && form.contains("(ns") {
            return Some(form);
        }
    }
    None
}

/// Byte length of the balanced form starting at `s[0]`.
fn balanced_end(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut it = s.char_indices();
    while let Some((i, c)) = it.next() {
        match c {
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
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i + c.len_utf8());
                }
            }
            _ => {}
        }
    }
    None
}
