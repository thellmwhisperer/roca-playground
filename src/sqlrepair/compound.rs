use std::collections::HashSet;

use super::parser::{Expr, SelectStatement, compound_expression_key, parse_select};
use super::{
    Span, Token, all_pairs, block_comment_end, bracket_end, first_pair, first_word,
    line_comment_end, quoted_end, top_level_tokens,
};

pub fn drop_repeated_order_by(stmt: &str) -> (String, bool) {
    let tokens = top_level_tokens(stmt);
    let starts = all_pairs(&tokens, 0, stmt.len(), "order", "by");
    for i in 0..starts.len().saturating_sub(1) {
        if has_set_operator_between(&tokens, starts[i], starts[i + 1]) {
            continue;
        }
        let combined = format!("{}{}", &stmt[..starts[i]], &stmt[starts[i + 1]..]);
        return (combined.trim().to_string(), true);
    }
    (stmt.to_string(), false)
}

pub fn drop_unorderable_compound_terms(stmt: &str) -> (String, bool) {
    let tokens = top_level_tokens(stmt);
    let seps = set_separators(&tokens);
    if seps.is_empty() {
        return (stmt.to_string(), false);
    }
    let last = seps[seps.len() - 1].end;
    let Some(order_at) = first_pair(&tokens, last, stmt.len(), "order", "by") else {
        return (stmt.to_string(), false);
    };
    let Some(columns) = compound_result_set(stmt, &tokens, &seps, order_at) else {
        return (stmt.to_string(), false);
    };
    let mut terms_start = None;
    for i in 0..tokens.len().saturating_sub(1) {
        if tokens[i].start == order_at && tokens[i + 1].word == "by" {
            terms_start = Some(tokens[i + 1].end);
            break;
        }
    }
    let Some(terms_start) = terms_start else {
        return (stmt.to_string(), false);
    };
    let mut terms_end = stmt.len();
    if let Some(limit_at) = first_word(&tokens, terms_start, stmt.len(), "limit") {
        terms_end = limit_at;
    } else if let Some(offset_at) = first_word(&tokens, terms_start, stmt.len(), "offset") {
        terms_end = offset_at;
    }
    let terms = split_top_level_commas(stmt, terms_start, terms_end);
    let mut kept = Vec::with_capacity(terms.len());
    for term in &terms {
        let text = stmt[term.start..term.end].trim();
        if text.is_empty() {
            continue;
        }
        if keeps_compound_order_term(text, &columns) {
            kept.push(text.to_string());
        }
    }
    if kept.len() == terms.len() {
        return (stmt.to_string(), false);
    }
    let mut rebuilt = String::new();
    rebuilt.push_str(stmt[..order_at].trim_end());
    if !kept.is_empty() {
        rebuilt.push_str(" ORDER BY ");
        rebuilt.push_str(&kept.join(", "));
    }
    let tail = stmt[terms_end..].trim_start();
    if !tail.is_empty() {
        rebuilt.push(' ');
        rebuilt.push_str(tail);
    }
    (rebuilt.trim().to_string(), true)
}

pub fn wrap_ordered_compound_branches(stmt: &str) -> (String, bool) {
    let tokens = top_level_tokens(stmt);
    let seps = set_separators(&tokens);
    if seps.is_empty() {
        return (stmt.to_string(), false);
    }
    let mut branches = Vec::with_capacity(seps.len());
    let mut start = 0;
    for sep in &seps {
        branches.push(Span {
            start,
            end: sep.start,
        });
        start = sep.end;
    }
    let mut repl: Vec<(usize, usize, String)> = Vec::new();
    for branch in branches {
        if !branch_has_order_or_limit(&tokens, branch.start, branch.end) {
            continue;
        }
        let (from, to) = trim_index(stmt, branch.start, branch.end);
        if from >= to {
            return (stmt.to_string(), false);
        }
        repl.push((from, to, format!("SELECT * FROM ({})", &stmt[from..to])));
    }
    if repl.is_empty() {
        return (stmt.to_string(), false);
    }
    let mut rebuilt = String::new();
    let mut cursor = 0;
    for (from, to, text) in repl {
        rebuilt.push_str(&stmt[cursor..from]);
        rebuilt.push_str(&text);
        cursor = to;
    }
    rebuilt.push_str(&stmt[cursor..]);
    (rebuilt.trim().to_string(), true)
}

#[derive(Default)]
struct CompoundResultColumns {
    names: HashSet<String>,
    expressions: HashSet<String>,
    count: usize,
}

fn compound_result_set(
    stmt: &str,
    tokens: &[Token],
    seps: &[Span],
    order_at: usize,
) -> Option<CompoundResultColumns> {
    let mut branches = Vec::with_capacity(seps.len() + 1);
    let mut start = 0;
    for sep in seps {
        branches.push(Span {
            start,
            end: sep.start,
        });
        start = sep.end;
    }
    branches.push(Span {
        start,
        end: order_at,
    });

    let mut combined = CompoundResultColumns::default();
    for branch in branches {
        let mut end = branch.end;
        if let Some(order) = first_pair(tokens, branch.start, end, "order", "by") {
            end = order;
        } else if let Some(limit) = first_word(tokens, branch.start, end, "limit") {
            end = limit;
        }
        let (from, to) = trim_index(stmt, branch.start, end);
        let parsed = parse_select(&stmt[from..to])?;
        let columns = result_columns(&parsed)?;
        if combined.count != 0 && columns.count != combined.count {
            return None;
        }
        if combined.count == 0 {
            combined = columns;
            continue;
        }
        combined.names.extend(columns.names);
        combined.expressions.extend(columns.expressions);
    }
    Some(combined)
}

fn result_columns(sel: &SelectStatement) -> Option<CompoundResultColumns> {
    let mut result = CompoundResultColumns {
        names: HashSet::new(),
        expressions: HashSet::new(),
        count: sel.columns.len(),
    };
    for col in &sel.columns {
        if col.star {
            return None;
        }
        let expr = col.expr.as_ref()?;
        if matches!(expr, Expr::QualifiedRef { star: true, .. }) {
            return None;
        }
        if let Some(ref alias) = col.alias {
            result.names.insert(alias.name.to_lowercase());
        }
        result.expressions.insert(compound_expression_key(expr));
        match expr {
            Expr::Ident(id) => {
                result.names.insert(id.name.to_lowercase());
            }
            Expr::QualifiedRef {
                column: Some(c), ..
            } => {
                result.names.insert(c.name.to_lowercase());
            }
            _ => {}
        }
    }
    Some(result)
}

fn keeps_compound_order_term(term: &str, columns: &CompoundResultColumns) -> bool {
    let wrapped = format!("SELECT 1 ORDER BY {term}");
    let Some(sel) = parse_select(&wrapped) else {
        return false;
    };
    if sel.ordering_terms.len() != 1 {
        return false;
    }
    let expr = &sel.ordering_terms[0].expr;
    if let Expr::NumberLit { value, .. } = expr
        && is_decimal_literal(value)
    {
        return value
            .parse::<usize>()
            .ok()
            .is_some_and(|pos| pos >= 1 && pos <= columns.count);
    }
    if columns.expressions.contains(&compound_expression_key(expr)) {
        return true;
    }
    match expr {
        Expr::Ident(id) => columns.names.contains(&id.name.to_lowercase()),
        Expr::QualifiedRef { .. } => false,
        _ => false,
    }
}

fn is_decimal_literal(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn branch_has_order_or_limit(tokens: &[Token], start: usize, end: usize) -> bool {
    first_pair(tokens, start, end, "order", "by").is_some()
        || first_word(tokens, start, end, "limit").is_some()
}

fn set_separators(tokens: &[Token]) -> Vec<Span> {
    let mut seps = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        match tokens[i].word.as_str() {
            "union" => {
                if i + 1 < tokens.len() && tokens[i + 1].word == "all" {
                    seps.push(Span {
                        start: tokens[i].start,
                        end: tokens[i + 1].end,
                    });
                    i += 2;
                    continue;
                }
                seps.push(Span {
                    start: tokens[i].start,
                    end: tokens[i].end,
                });
            }
            "intersect" | "except" => {
                seps.push(Span {
                    start: tokens[i].start,
                    end: tokens[i].end,
                });
            }
            _ => {}
        }
        i += 1;
    }
    seps
}

fn has_set_operator_between(tokens: &[Token], start: usize, end: usize) -> bool {
    tokens.iter().any(|tok| {
        tok.start >= start
            && tok.end <= end
            && matches!(tok.word.as_str(), "union" | "intersect" | "except")
    })
}

fn split_top_level_commas(stmt: &str, start: usize, end: usize) -> Vec<Span> {
    let bytes = stmt.as_bytes();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut part_start = start;
    let mut i = start;
    while i < end {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i = quoted_end(stmt, i, bytes[i]);
                continue;
            }
            b'[' => {
                i = bracket_end(stmt, i);
                continue;
            }
            b'-' if i + 1 < end && bytes[i + 1] == b'-' => {
                i = line_comment_end(stmt, i + 2);
                continue;
            }
            b'/' if i + 1 < end && bytes[i + 1] == b'*' => {
                i = block_comment_end(stmt, i + 2);
                continue;
            }
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                parts.push(Span {
                    start: part_start,
                    end: i,
                });
                part_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    parts.push(Span {
        start: part_start,
        end,
    });
    parts
}

fn trim_index(stmt: &str, mut start: usize, mut end: usize) -> (usize, usize) {
    let bytes = stmt.as_bytes();
    while start < end && (bytes[start] as char).is_whitespace() {
        start += 1;
    }
    while end > start && (bytes[end - 1] as char).is_whitespace() {
        end -= 1;
    }
    (start, end)
}
