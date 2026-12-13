use std::collections::{HashMap, HashSet};

use super::parser::{Expr, Source, parse_select};
use super::{first_pair, first_word, top_level_tokens};

pub fn qualify_join_order_by(stmt: &str) -> (String, bool) {
    let Some(sel) = parse_select(stmt) else {
        return (stmt.to_string(), false);
    };
    if sel.compound.is_some()
        || sel.ordering_terms.is_empty()
        || !sel.source.as_ref().is_some_and(source_has_join)
    {
        return (stmt.to_string(), false);
    }
    let mut aliases: HashSet<String> = HashSet::new();
    let mut candidates: HashMap<String, Vec<String>> = HashMap::new();
    for col in &sel.columns {
        if let Some(ref alias) = col.alias {
            aliases.insert(alias.name.to_lowercase());
        }
        if let Some(ref expr) = col.expr {
            add_order_candidate(&mut candidates, expr);
        }
    }
    for expr in &sel.group_by {
        add_order_candidate(&mut candidates, expr);
    }

    let mut qualify: HashMap<String, String> = HashMap::new();
    for term in &sel.ordering_terms {
        let Expr::Ident(ref ident) = term.expr else {
            continue;
        };
        let name = ident.name.to_lowercase();
        if aliases.contains(&name) {
            continue;
        }
        if let Some(tables) = candidates.get(&name)
            && tables.len() == 1
        {
            qualify.insert(name, tables[0].clone());
        }
    }
    if qualify.is_empty() {
        return (stmt.to_string(), false);
    }

    let tokens = top_level_tokens(stmt);
    let Some(order_at) = first_pair(&tokens, 0, stmt.len(), "order", "by") else {
        return (stmt.to_string(), false);
    };
    let mut end = stmt.len();
    if let Some(limit_at) = first_word(&tokens, order_at, stmt.len(), "limit") {
        end = limit_at;
    } else if let Some(offset_at) = first_word(&tokens, order_at, stmt.len(), "offset") {
        end = offset_at;
    }

    let bytes = stmt.as_bytes();
    let mut prefixes: Vec<(usize, String)> = Vec::new();
    for tok in &tokens {
        if tok.start < order_at || tok.end > end {
            continue;
        }
        let Some(table) = qualify.get(&tok.word) else {
            continue;
        };
        if tok.start > 0 && bytes[tok.start - 1] == b'.' {
            continue;
        }
        if tok.end < bytes.len() && bytes[tok.end] == b'.' {
            continue;
        }
        prefixes.push((tok.start, table.clone()));
    }
    if prefixes.is_empty() {
        return (stmt.to_string(), false);
    }
    let mut out = stmt.to_string();
    for (at, table) in prefixes.into_iter().rev() {
        out.insert_str(at, &format!("{table}."));
    }
    (out, true)
}

fn add_order_candidate(candidates: &mut HashMap<String, Vec<String>>, expr: &Expr) {
    let Expr::QualifiedRef {
        table,
        column: Some(column),
        star: false,
        ..
    } = expr
    else {
        return;
    };
    let name = column.name.to_lowercase();
    let entry = candidates.entry(name).or_default();
    if !entry
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&table.name))
    {
        entry.push(table.name.clone());
    }
}

fn source_has_join(src: &Source) -> bool {
    match src {
        Source::Join { .. } => true,
        Source::Paren(inner) => source_has_join(inner),
        _ => false,
    }
}
