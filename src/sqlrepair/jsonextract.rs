use std::collections::HashMap;

use super::parser::{BinaryOp, Expr, InRhs, SelectStatement, Source, UnaryOp, parse_select};
use super::{
    block_comment_end, bracket_end, is_word_part, is_word_start, line_comment_end, quoted_end,
};

pub fn preserve_json_extract(stmt: &str) -> (String, bool) {
    let mut result = stmt.to_string();
    let mut changed = false;
    loop {
        let (fixed, ok) = preserve_json_extract_pass(&result);
        if !ok || fixed == result {
            return (result, changed);
        }
        result = fixed;
        changed = true;
    }
}

fn preserve_json_extract_pass(stmt: &str) -> (String, bool) {
    let arrows = json_arrows(stmt);
    if arrows.is_empty() {
        return (stmt.to_string(), false);
    }
    let mut rebuilt = String::new();
    let mut changed = false;
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < stmt.len() {
        if let Some(next) = skip_quoted_or_comment(stmt, i) {
            i = next;
            continue;
        }
        let width = json_arrow_width(stmt, i);
        if width == 0 {
            i += 1;
            continue;
        }
        let Some((left_start, left_end)) = json_arrow_left(stmt, i, &arrows) else {
            i += 1;
            continue;
        };
        if left_start < cursor {
            i += 1;
            continue;
        }
        let mut expr = stmt[left_start..left_end].to_string();
        let mut chain_end = left_end;
        let mut chain_changed = false;
        let mut arrow = i;
        while let Some(operand) = arrows.get(&arrow) {
            if operand.path {
                expr = format!(
                    "json_extract({}, {})",
                    expr,
                    &stmt[operand.right_start..operand.right_end]
                );
                chain_changed = true;
            } else {
                expr.push_str(&stmt[chain_end..operand.right_end]);
            }
            chain_end = operand.right_end;
            let next = skip_space_right(stmt, operand.right_end);
            if json_arrow_width(stmt, next) == 0 {
                break;
            }
            arrow = next;
        }
        if chain_end == left_end {
            i += 1;
            continue;
        }
        if !chain_changed {
            i = chain_end;
            continue;
        }
        rebuilt.push_str(&stmt[cursor..left_start]);
        rebuilt.push_str(&expr);
        cursor = chain_end;
        i = chain_end;
        changed = true;
    }
    if !changed {
        return (stmt.to_string(), false);
    }
    rebuilt.push_str(&stmt[cursor..]);
    (rebuilt, true)
}

fn json_arrow_width(stmt: &str, i: usize) -> usize {
    let b = stmt.as_bytes();
    if i + 1 >= b.len() || b[i] != b'-' || b[i + 1] != b'>' {
        return 0;
    }
    if i + 2 < b.len() && b[i + 2] == b'>' {
        3
    } else {
        2
    }
}

fn skip_quoted_or_comment(stmt: &str, i: usize) -> Option<usize> {
    let b = stmt.as_bytes();
    match b[i] {
        b'\'' | b'"' | b'`' => Some(quoted_end(stmt, i, b[i])),
        b'[' => Some(bracket_end(stmt, i)),
        b'-' if i + 1 < b.len() && b[i + 1] == b'-' => Some(line_comment_end(stmt, i + 2)),
        b'/' if i + 1 < b.len() && b[i + 1] == b'*' => Some(block_comment_end(stmt, i + 2)),
        _ => None,
    }
}

fn json_arrow_left(
    stmt: &str,
    arrow: usize,
    arrows: &HashMap<usize, JsonArrow>,
) -> Option<(usize, usize)> {
    let end = skip_space_left(stmt, arrow);
    let operand = arrows.get(&arrow)?;
    if operand.left_start >= end {
        return None;
    }
    Some((operand.left_start, end))
}

struct JsonArrow {
    left_start: usize,
    right_start: usize,
    right_end: usize,
    path: bool,
}

fn json_arrows(stmt: &str) -> HashMap<usize, JsonArrow> {
    let Some(sel) = parse_select(stmt) else {
        return HashMap::new();
    };
    let mut arrows = HashMap::new();
    visit_select(stmt, &sel, &mut arrows);
    arrows
}

fn visit_select(stmt: &str, sel: &SelectStatement, arrows: &mut HashMap<usize, JsonArrow>) {
    for cte in &sel.with {
        visit_select(stmt, &cte.select, arrows);
    }
    for col in &sel.columns {
        if let Some(ref e) = col.expr {
            visit_expr(stmt, e, arrows);
        }
    }
    if let Some(ref src) = sel.source {
        visit_source(stmt, src, arrows);
    }
    if let Some(ref w) = sel.where_expr {
        visit_expr(stmt, w, arrows);
    }
    for g in &sel.group_by {
        visit_expr(stmt, g, arrows);
    }
    if let Some(ref h) = sel.having {
        visit_expr(stmt, h, arrows);
    }
    if let Some(ref comp) = sel.compound {
        visit_select(stmt, &comp.1, arrows);
    }
    for t in &sel.ordering_terms {
        visit_expr(stmt, &t.expr, arrows);
    }
    if let Some(ref l) = sel.limit {
        visit_expr(stmt, l, arrows);
    }
    if let Some(ref o) = sel.offset {
        visit_expr(stmt, o, arrows);
    }
}

fn visit_source(stmt: &str, src: &Source, arrows: &mut HashMap<usize, JsonArrow>) {
    match src {
        Source::Table { args, .. } => {
            for a in args {
                visit_expr(stmt, a, arrows);
            }
        }
        Source::Subquery { select, .. } => visit_select(stmt, select, arrows),
        Source::Paren(inner) => visit_source(stmt, inner, arrows),
        Source::Join {
            left, right, on, ..
        } => {
            visit_source(stmt, left, arrows);
            visit_source(stmt, right, arrows);
            if let Some(e) = on {
                visit_expr(stmt, e, arrows);
            }
        }
    }
}

fn visit_expr(stmt: &str, expr: &Expr, arrows: &mut HashMap<usize, JsonArrow>) {
    match expr {
        Expr::Binary { x, op, op_start, y } => {
            if matches!(op, BinaryOp::JsonExtractJson | BinaryOp::JsonExtractSql) {
                let left_start = x.start();
                let op_pos = *op_start;
                if json_arrow_width(stmt, op_pos) > 0
                    && let Some((right_start, right_end, path)) = json_arrow_right(stmt, y)
                {
                    arrows.insert(
                        op_pos,
                        JsonArrow {
                            left_start,
                            right_start,
                            right_end,
                            path,
                        },
                    );
                }
            }
            visit_expr(stmt, x, arrows);
            visit_expr(stmt, y, arrows);
        }
        Expr::Paren { inner, .. } => visit_expr(stmt, inner, arrows),
        Expr::ExprList { exprs, .. } => {
            for e in exprs {
                visit_expr(stmt, e, arrows);
            }
        }
        Expr::Unary { x, .. }
        | Expr::Cast { x, .. }
        | Expr::Collate { x, .. }
        | Expr::IsNull { x, .. } => visit_expr(stmt, x, arrows),
        Expr::Call {
            args, filter, over, ..
        } => {
            for a in args {
                visit_expr(stmt, a, arrows);
            }
            if let Some(f) = filter {
                visit_expr(stmt, f, arrows);
            }
            if let Some(w) = over {
                for p in &w.partition_by {
                    visit_expr(stmt, p, arrows);
                }
                for o in &w.order_by {
                    visit_expr(stmt, &o.expr, arrows);
                }
            }
        }
        Expr::Case {
            operand,
            blocks,
            else_expr,
            ..
        } => {
            if let Some(o) = operand {
                visit_expr(stmt, o, arrows);
            }
            for (c, r) in blocks {
                visit_expr(stmt, c, arrows);
                visit_expr(stmt, r, arrows);
            }
            if let Some(e) = else_expr {
                visit_expr(stmt, e, arrows);
            }
        }
        Expr::Exists { select, .. } | Expr::SelectExpr { select, .. } => {
            visit_select(stmt, select, arrows);
        }
        Expr::Range { x, low, high, .. } => {
            visit_expr(stmt, x, arrows);
            visit_expr(stmt, low, arrows);
            visit_expr(stmt, high, arrows);
        }
        Expr::In { x, rhs, .. } => {
            visit_expr(stmt, x, arrows);
            match rhs {
                InRhs::List(list) => {
                    for e in list {
                        visit_expr(stmt, e, arrows);
                    }
                }
                InRhs::Select(sel) => visit_select(stmt, sel, arrows),
                InRhs::Table(_) => {}
            }
        }
        Expr::Like {
            x, pattern, escape, ..
        } => {
            visit_expr(stmt, x, arrows);
            visit_expr(stmt, pattern, arrows);
            if let Some(e) = escape {
                visit_expr(stmt, e, arrows);
            }
        }
        _ => {}
    }
}

fn json_extract_path_expr(mut expr: &Expr) -> &Expr {
    loop {
        match expr {
            Expr::Paren { inner, .. } => expr = inner,
            Expr::Collate { x, .. } => expr = x,
            Expr::Unary {
                op: UnaryOp::Plus,
                x,
                ..
            } => expr = x,
            _ => return expr,
        }
    }
}

fn json_arrow_right(stmt: &str, expr: &Expr) -> Option<(usize, usize, bool)> {
    let i = expr.start();
    if i >= stmt.len() {
        return None;
    }
    let end = json_arrow_expr_end(stmt, expr)?;
    let path = matches!(
        json_extract_path_expr(expr),
        Expr::StringLit { value, .. } if value.starts_with('$')
    );
    Some((i, end, path))
}

fn json_arrow_expr_end(stmt: &str, expr: &Expr) -> Option<usize> {
    match expr {
        Expr::Paren { rparen, .. } => Some(*rparen + 1),
        Expr::Collate { collation, .. } => json_arrow_token_end(stmt, collation.start),
        Expr::Unary { x, .. } => json_arrow_expr_end(stmt, x),
        _ => json_arrow_token_end(stmt, expr.start()),
    }
}

fn json_arrow_token_end(stmt: &str, mut i: usize) -> Option<usize> {
    let b = stmt.as_bytes();
    if i >= b.len() {
        return None;
    }
    match b[i] {
        b'\'' | b'"' | b'`' => return Some(quoted_end(stmt, i, b[i])),
        b'[' => return Some(bracket_end(stmt, i)),
        b'(' => return matching_close_paren(stmt, i),
        _ => {}
    }
    if is_word_start(b[i]) || b[i].is_ascii_digit() {
        while i < b.len() && (is_word_part(b[i]) || b[i] == b'.') {
            i += 1;
        }
        return Some(i);
    }
    None
}

fn skip_space_left(stmt: &str, mut i: usize) -> usize {
    let b = stmt.as_bytes();
    while i > 0 && matches!(b[i - 1], b' ' | b'\t' | b'\n' | b'\r') {
        i -= 1;
    }
    i
}

fn skip_space_right(stmt: &str, mut i: usize) -> usize {
    let b = stmt.as_bytes();
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
        i += 1;
    }
    i
}

fn matching_close_paren(stmt: &str, open_at: usize) -> Option<usize> {
    let b = stmt.as_bytes();
    let mut depth = 0usize;
    let mut i = open_at;
    while i < b.len() {
        if let Some(next) = skip_quoted_or_comment(stmt, i) {
            i = next;
            continue;
        }
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i + 1);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}
