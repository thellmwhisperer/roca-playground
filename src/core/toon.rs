//! TOON string and help primitives matching `la-roca/pkg/toon/toon.go` byte-for-byte.

use std::sync::LazyLock;

use regex::Regex;

static NUMBER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[+-]?[0-9]+(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?$").unwrap());

/// Normalises a value to a single line and quotes it when the TOON grammar requires it.
pub fn string(value: &str) -> String {
    let value = single_line(value);
    if !needs_quotes(&value) {
        return value;
    }
    quote(&value)
}

/// Collapses runs of whitespace to single spaces.
pub fn single_line(text: &str) -> String {
    text.replace('\n', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Reports whether a single-line value must be quoted in TOON.
pub fn needs_quotes(value: &str) -> bool {
    if value.is_empty()
        || value == "true"
        || value == "false"
        || value == "null"
        || value.trim_matches([' ', '\t']) != value
        || value.chars().any(|c| {
            matches!(
                c,
                ',' | ':' | '"' | '\\' | '[' | ']' | '{' | '}' | '\n' | '\r' | '\t'
            )
        })
        || value.starts_with('-')
        || value.starts_with('#')
    {
        return true;
    }
    if value.chars().any(|r| (r as u32) < 0x20) {
        return true;
    }
    NUMBER_RE.is_match(value)
}

/// Quotes a column or field name when it is not a bare TOON identifier.
pub fn key(key: &str) -> String {
    let bytes = key.as_bytes();
    if bytes.is_empty() || (!bytes[0].is_ascii_alphabetic() && bytes[0] != b'_') {
        return quote(key);
    }
    for &b in &bytes[1..] {
        if !b.is_ascii_alphabetic() && !b.is_ascii_digit() && b != b'_' && b != b'.' {
            return quote(key);
        }
    }
    key.to_string()
}

/// Wraps value in double quotes, escaping backslashes, double quotes, and control characters below 0x20.
pub fn quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for r in value.chars() {
        match r {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Paints the deterministic next-step lines that follow a row table.
pub fn render_help(lines: &[&str]) -> String {
    let mut out = format!("help[{}]:", lines.len());
    for line in lines {
        out.push_str("\n  - ");
        out.push_str(&string(line));
    }
    out
}
