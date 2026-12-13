//! Narrow, deterministic repairs on model-authored SQL before the read-only gate judges it.

pub mod compound;
pub mod joinorder;
pub mod jsonextract;
pub mod parser;

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

pub const THINKING_BLOCK: &str = "thinking_block";
pub const CODE_FENCE: &str = "code_fence";
pub const SURROUNDING_PROSE: &str = "surrounding_prose";
pub const TRAILING_SEMICOLON: &str = "trailing_semicolon";
pub const REPETITION_LOOP: &str = "repetition_loop";
pub const UNION_ORDER_BY: &str = "union_order_by";
pub const FTS_OR_GROUP: &str = "fts_or_group";
pub const WRAP_ORDERED_COMPOUND: &str = "wrap_ordered_compound";
pub const JOIN_ORDER_BY: &str = "join_order_by";
pub const PRESERVE_JSON_EXTRACT: &str = "preserve_json_extract";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairResult {
    pub sql: String,
    pub repairs: Vec<String>,
}

impl RepairResult {
    fn add(&mut self, name: &str) {
        if !self.repairs.iter().any(|existing| existing == name) {
            self.repairs.push(name.to_string());
        }
    }
}

static THINKING_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<think>.*?</think>").unwrap());
static FENCED_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)```(?:sql)?[ \t]*\r?\n(.*?)\r?\n?[ \t]*```").unwrap());
static SQL_START_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(SELECT|WITH)\b").unwrap());
static MATCH_LITERAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?is)\bMATCH\s*'(?:''|[^'])*'").unwrap());
static FTS_OR_GROUP_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)("[^"]+"|[\p{L}\p{N}_]+)\s+(\(\s*(?:"[^"]+"|[\p{L}\p{N}_]+)(?:\s+OR\s+(?:"[^"]+"|[\p{L}\p{N}_]+))+\s*\))"#)
        .unwrap()
});

pub fn prepare(raw: &str) -> RepairResult {
    let mut result = RepairResult {
        sql: raw.trim().to_string(),
        repairs: Vec::new(),
    };

    let cleaned = THINKING_BLOCK_RE.replace_all(&result.sql, "");
    if cleaned != result.sql {
        result.sql = cleaned.into_owned();
        result.add(THINKING_BLOCK);
    }
    if let Some((fenced, prose)) = inside_single_fence(&result.sql) {
        result.sql = fenced;
        result.add(CODE_FENCE);
        if prose {
            result.add(SURROUNDING_PROSE);
        }
    }
    let delooped = deloop(&result.sql);
    if delooped != result.sql {
        result.sql = delooped;
        result.add(REPETITION_LOOP);
    }
    if let (fixed, true) = explicit_fts_group_conjunction(&result.sql) {
        result.sql = fixed;
        result.add(FTS_OR_GROUP);
    }

    result.sql = result.sql.trim().to_string();
    if let (cleaned, true) = strip_leading_prose(&result.sql) {
        result.sql = cleaned;
        result.add(SURROUNDING_PROSE);
    }
    if let (cleaned, true) = compound::drop_repeated_order_by(&result.sql) {
        result.sql = cleaned;
        result.add(UNION_ORDER_BY);
    }
    if let (cleaned, true) = compound::drop_unorderable_compound_terms(&result.sql) {
        result.sql = cleaned;
        result.add(WRAP_ORDERED_COMPOUND);
    }
    if let (fixed, true) = compound::wrap_ordered_compound_branches(&result.sql) {
        result.sql = fixed;
        result.add(WRAP_ORDERED_COMPOUND);
    }
    if let (fixed, true) = soft_union_order_by(&result.sql) {
        result.sql = fixed;
        result.add(UNION_ORDER_BY);
    }
    if let (cleaned, true) = strip_trailing_prose(&result.sql) {
        result.sql = cleaned;
        result.add(SURROUNDING_PROSE);
    }
    if let (cleaned, true) = strip_trailing_semicolons(&result.sql) {
        result.sql = cleaned;
        result.add(TRAILING_SEMICOLON);
    }

    if !parses_as_single_select(&result.sql)
        && let (fixed, true) = aggressive_union_order_by(&result.sql)
        && parses_as_single_select(&fixed)
    {
        result.sql = fixed;
        result.add(UNION_ORDER_BY);
    }
    if let (fixed, true) = joinorder::qualify_join_order_by(&result.sql) {
        result.sql = fixed;
        result.add(JOIN_ORDER_BY);
    }
    if let (fixed, true) = jsonextract::preserve_json_extract(&result.sql) {
        result.sql = fixed;
        result.add(PRESERVE_JSON_EXTRACT);
    }
    result.sql = result.sql.trim().to_string();
    result
}

fn explicit_fts_group_conjunction(stmt: &str) -> (String, bool) {
    let mut changed = false;
    let fixed = MATCH_LITERAL_RE.replace_all(stmt, |caps: &regex::Captures| {
        let m = caps.get(0).unwrap().as_str();
        let Some(quote) = m.find('\'') else {
            return m.to_string();
        };
        if m.len() <= quote + 1 {
            return m.to_string();
        }
        let body = &m[quote + 1..m.len() - 1];
        let repaired = FTS_OR_GROUP_RE.replace_all(body, |gc: &regex::Captures| {
            let p1 = gc.get(1).map(|x| x.as_str()).unwrap_or("");
            let p2 = gc.get(2).map(|x| x.as_str()).unwrap_or("");
            match p1.to_uppercase().as_str() {
                "AND" | "OR" | "NOT" | "NEAR" => gc.get(0).unwrap().as_str().to_string(),
                _ => format!("{p1} AND {p2}"),
            }
        });
        if repaired != body {
            changed = true;
        }
        format!("{}{repaired}'", &m[..quote + 1])
    });
    (fixed.into_owned(), changed)
}

fn inside_single_fence(text: &str) -> Option<(String, bool)> {
    let matches: Vec<_> = FENCED_BLOCK_RE.captures_iter(text).collect();
    if matches.len() != 1 {
        return None;
    }
    let caps = &matches[0];
    let full = caps.get(0)?;
    let inner = caps.get(1)?;
    let content = inner.as_str().trim();
    if !SQL_START_RE.is_match(content) {
        return None;
    }
    let prefix = text[..full.start()].trim();
    let suffix = text[full.end()..].trim();
    if prefix.contains("```") || suffix.contains("```") {
        return None;
    }
    Some((
        content.to_string(),
        !prefix.is_empty() || !suffix.is_empty(),
    ))
}

fn strip_leading_prose(text: &str) -> (String, bool) {
    let lines: Vec<&str> = text.split('\n').collect();
    for (i, line) in lines.iter().enumerate() {
        if !SQL_START_RE.is_match(line) {
            continue;
        }
        if i == 0 || !all_prose(&lines[..i]) {
            return (text.to_string(), false);
        }
        return (lines[i..].join("\n").trim().to_string(), true);
    }
    (text.to_string(), false)
}

fn strip_trailing_prose(text: &str) -> (String, bool) {
    if parses_as_single_select(text) {
        return (text.to_string(), false);
    }
    let lines: Vec<&str> = text.split('\n').collect();
    for end in (1..lines.len()).rev() {
        if !all_prose(&lines[end..]) {
            continue;
        }
        let candidate = lines[..end].join("\n").trim().to_string();
        if parses_as_single_select(&candidate) {
            return (candidate, true);
        }
    }
    (text.to_string(), false)
}

fn all_prose(lines: &[&str]) -> bool {
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("--")
            || trimmed.starts_with("/*")
            || trimmed.contains("```")
            || starts_sql_clause(trimmed)
        {
            return false;
        }
    }
    true
}

fn starts_sql_clause(line: &str) -> bool {
    let Some(first) = line.split_whitespace().next() else {
        return false;
    };
    matches!(
        first.trim_matches('(').to_uppercase().as_str(),
        "SELECT"
            | "WITH"
            | "FROM"
            | "WHERE"
            | "JOIN"
            | "LEFT"
            | "RIGHT"
            | "INNER"
            | "OUTER"
            | "CROSS"
            | "ON"
            | "UNION"
            | "INTERSECT"
            | "EXCEPT"
            | "GROUP"
            | "HAVING"
            | "ORDER"
            | "LIMIT"
            | "OFFSET"
            | "AND"
            | "OR"
            | "WHEN"
            | "ELSE"
            | "END"
    )
}

fn strip_trailing_semicolons(text: &str) -> (String, bool) {
    let mut cleaned = text.trim().to_string();
    let mut changed = false;
    while let Some(stripped) = cleaned.strip_suffix(';') {
        cleaned = stripped.trim().to_string();
        changed = true;
    }
    (cleaned, changed)
}

const LOOP_THRESHOLD: usize = 50;

fn deloop(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut previous = "";
    for (i, line) in lines.iter().enumerate() {
        let key = line.trim();
        if key.is_empty() {
            continue;
        }
        if key.len() > LOOP_THRESHOLD && key == previous {
            return lines[..i].join("\n").trim().to_string();
        }
        previous = key;
    }
    text.to_string()
}

pub fn parses_as_single_select(stmt: &str) -> bool {
    parser::parse_select(stmt).is_some()
}

#[derive(Debug, Clone)]
pub(crate) struct Token {
    pub word: String,
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Span {
    pub start: usize,
    pub end: usize,
}

fn soft_union_order_by(stmt: &str) -> (String, bool) {
    let tokens = top_level_tokens(stmt);
    let unions = union_separators(&tokens);
    if unions.is_empty() {
        return (stmt.to_string(), false);
    }
    let mut cuts = Vec::with_capacity(unions.len());
    let mut branch_start = 0;
    for union in &unions {
        if let Some(order) = first_pair(&tokens, branch_start, union.start, "order", "by") {
            if crosses_branch(&tokens, order, union.start) {
                return (stmt.to_string(), false);
            }
            cuts.push(Span {
                start: order,
                end: union.start,
            });
        }
        branch_start = union.end;
    }
    if cuts.is_empty() {
        return (stmt.to_string(), false);
    }
    let mut fixed = String::new();
    let mut cursor = 0;
    for cut in cuts {
        fixed.push_str(&stmt[cursor..cut.start]);
        cursor = cut.end;
    }
    fixed.push_str(&stmt[cursor..]);
    (fixed.trim().to_string(), true)
}

fn aggressive_union_order_by(stmt: &str) -> (String, bool) {
    let tokens = top_level_tokens(stmt);
    let unions = union_separators(&tokens);
    if unions.is_empty() {
        return (stmt.to_string(), false);
    }
    let mut boundaries = Vec::with_capacity(unions.len() + 1);
    let mut start = 0;
    for union in &unions {
        boundaries.push(Span {
            start,
            end: union.start,
        });
        start = union.end;
    }
    boundaries.push(Span {
        start,
        end: stmt.len(),
    });

    let last = boundaries[boundaries.len() - 1];
    let last_orders = all_pairs(&tokens, last.start, last.end, "order", "by");
    let final_order = if let Some(&last_pos) = last_orders.last() {
        stmt[last_pos..].trim()
    } else {
        ""
    };

    let mut parts = Vec::with_capacity(boundaries.len());
    for (i, branch) in boundaries.iter().enumerate() {
        let mut cut = branch.end;
        if let Some(order) = first_pair(&tokens, branch.start, branch.end, "order", "by") {
            cut = order;
        } else if i + 1 < boundaries.len()
            && let Some(limit) = first_word(&tokens, branch.start, branch.end, "limit")
        {
            cut = limit;
        }
        if crosses_branch(&tokens, cut, branch.end) {
            return (stmt.to_string(), false);
        }
        let part = stmt[branch.start..cut].trim();
        if part.is_empty() {
            return (stmt.to_string(), false);
        }
        parts.push(part);
    }
    let mut fixed = parts.join(" UNION ALL ");
    if !final_order.is_empty() {
        fixed.push(' ');
        fixed.push_str(final_order);
    }
    let changed = fixed != stmt.trim();
    (fixed, changed)
}

fn crosses_branch(tokens: &[Token], start: usize, end: usize) -> bool {
    tokens.iter().any(|tok| {
        tok.start >= start
            && tok.end <= end
            && matches!(
                tok.word.as_str(),
                "union" | "intersect" | "except" | "select"
            )
    })
}

fn union_separators(tokens: &[Token]) -> Vec<Span> {
    let mut unions = Vec::new();
    let mut i = 0;
    while i + 1 < tokens.len() {
        if tokens[i].word == "union" && tokens[i + 1].word == "all" {
            unions.push(Span {
                start: tokens[i].start,
                end: tokens[i + 1].end,
            });
            i += 2;
            continue;
        }
        i += 1;
    }
    unions
}

pub(crate) fn first_pair(
    tokens: &[Token],
    start: usize,
    end: usize,
    first: &str,
    second: &str,
) -> Option<usize> {
    all_pairs(tokens, start, end, first, second)
        .into_iter()
        .next()
}

pub(crate) fn all_pairs(
    tokens: &[Token],
    start: usize,
    end: usize,
    first: &str,
    second: &str,
) -> Vec<usize> {
    let mut positions = Vec::new();
    for i in 0..tokens.len().saturating_sub(1) {
        if tokens[i].start >= start
            && tokens[i + 1].end <= end
            && tokens[i].word == first
            && tokens[i + 1].word == second
        {
            positions.push(tokens[i].start);
        }
    }
    positions
}

pub(crate) fn first_word(tokens: &[Token], start: usize, end: usize, word: &str) -> Option<usize> {
    tokens
        .iter()
        .find(|tok| tok.start >= start && tok.end <= end && tok.word == word)
        .map(|tok| tok.start)
}

pub(crate) fn top_level_tokens(stmt: &str) -> Vec<Token> {
    let bytes = stmt.as_bytes();
    let mut tokens = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i = quoted_end(stmt, i, bytes[i]);
                continue;
            }
            b'[' => {
                i = bracket_end(stmt, i);
                continue;
            }
            b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
                i = line_comment_end(stmt, i + 2);
                continue;
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i = block_comment_end(stmt, i + 2);
                continue;
            }
            b'(' => {
                depth += 1;
                i += 1;
                continue;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }
        if depth == 0 && is_word_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_word_part(bytes[i]) {
                i += 1;
            }
            tokens.push(Token {
                word: stmt[start..i].to_lowercase(),
                start,
                end: i,
            });
            continue;
        }
        i += 1;
    }
    tokens
}

pub(crate) fn quoted_end(text: &str, start: usize, quote: u8) -> usize {
    let b = text.as_bytes();
    let mut i = start + 1;
    while i < b.len() {
        if b[i] != quote {
            i += 1;
            continue;
        }
        if i + 1 < b.len() && b[i + 1] == quote {
            i += 2;
            continue;
        }
        return i + 1;
    }
    b.len()
}

pub(crate) fn bracket_end(text: &str, start: usize) -> usize {
    if let Some(end) = text[start + 1..].find(']') {
        start + end + 2
    } else {
        text.len()
    }
}

pub(crate) fn line_comment_end(text: &str, start: usize) -> usize {
    if let Some(end) = text[start..].find('\n') {
        start + end + 1
    } else {
        text.len()
    }
}

pub(crate) fn block_comment_end(text: &str, start: usize) -> usize {
    if let Some(end) = text[start..].find("*/") {
        start + end + 2
    } else {
        text.len()
    }
}

pub(crate) fn is_word_start(ch: u8) -> bool {
    ch == b'_' || ch.is_ascii_alphabetic()
}

pub(crate) fn is_word_part(ch: u8) -> bool {
    is_word_start(ch) || ch.is_ascii_digit() || ch == b'$'
}
