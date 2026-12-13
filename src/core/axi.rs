//! AXI TOON text renderer matching `la-roca/internal/distribution/axi/` byte-for-byte.

use std::collections::HashSet;

use serde_json::Value as JsonValue;

use crate::core::db::{
    DEFAULT_MAX_CHARS, PATH_ASK, PATH_REFUSED, PATH_UNRESOLVED, QueryResult, RETRY_EXECUTION_ERROR,
    Row, excerpt as service_excerpt,
};
use crate::core::query as core_query;
use crate::core::toon;

pub const FIELD_WIDTH: usize = 160;

pub fn row_output(columns: &[String], rows: &[Row], terms: &[&str]) -> String {
    row_output_with_budget(columns, rows, FIELD_WIDTH, terms)
}

pub fn row_output_with_budget(
    columns: &[String],
    rows: &[Row],
    mut budget: usize,
    terms: &[&str],
) -> String {
    if budget == 0 {
        budget = DEFAULT_MAX_CHARS;
    }
    if rows.is_empty() {
        return String::new();
    }
    if rows.len() == 1
        && columns.len() == 1
        && rows[0].len() == 1
        && let Some(value) = rows[0].get(&columns[0])
        && !value.is_null()
    {
        if matches!(value, JsonValue::Number(_) | JsonValue::Bool(_)) {
            return toon_value(value, "", budget);
        }
        return trim(&as_text(value), budget);
    }

    let order = column_order(columns, rows);
    let term = terms.join("+");
    toon_rows("rows", &order, rows, |_col, value| {
        toon_value(value, &term, budget)
    })
}

fn toon_rows<F>(name: &str, order: &[String], rows: &[Row], format: F) -> String
where
    F: Fn(&str, &JsonValue) -> String,
{
    let mut out = format!("{name}[{}]{{", rows.len());
    for (i, column) in order.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&toon::key(column));
    }
    out.push_str("}:");
    let null = JsonValue::Null;
    for row in rows {
        out.push_str("\n  ");
        for (i, column) in order.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            let val = row.get(column).unwrap_or(&null);
            out.push_str(&format(column, val));
        }
    }
    out
}

fn column_order(columns: &[String], rows: &[Row]) -> Vec<String> {
    let mut present = HashSet::new();
    for row in rows {
        for column in row.keys() {
            present.insert(column.as_str());
        }
    }
    let mut seed: Vec<&str> = Vec::with_capacity(columns.len() + 4);
    if present.contains("source")
        && present.contains("id")
        && present.contains("created_at")
        && present.contains("text")
    {
        seed.extend(["source", "id", "created_at", "text"]);
    }
    for col in columns {
        seed.push(col.as_str());
    }
    let mut declared = HashSet::with_capacity(present.len());
    let mut order = Vec::with_capacity(present.len());
    for column in seed {
        if present.contains(column) && declared.insert(column) {
            order.push(column.to_string());
        }
    }
    let mut extras: Vec<String> = present
        .into_iter()
        .filter(|col| !declared.contains(col))
        .map(|col| col.to_string())
        .collect();
    extras.sort();
    order.extend(extras);
    order
}

fn toon_value(value: &JsonValue, term: &str, budget: usize) -> String {
    match value {
        JsonValue::Null => "null".to_string(),
        JsonValue::String(s) => toon::string(&excerpt(s, term, budget)),
        JsonValue::Bool(b) => b.to_string(),
        JsonValue::Number(n) => {
            let raw = n.to_string();
            if !raw.contains('.')
                && !raw.contains('e')
                && !raw.contains('E')
                && let Ok(i) = raw.parse::<i64>()
            {
                return toon_integer(i);
            }
            if let Some(f) = n.as_f64() {
                return format_go_float_g6(f);
            }
            raw
        }
        other => toon::string(&excerpt(&as_text(other), term, budget)),
    }
}

fn toon_integer(n: i64) -> String {
    let text = n.to_string();
    const MAX_SAFE: i64 = (1_i64 << 53) - 1;
    if !(-MAX_SAFE..=MAX_SAFE).contains(&n) {
        return toon::quote(&text);
    }
    text
}

pub fn render_help(lines: &[&str]) -> String {
    toon::render_help(lines)
}

pub fn query_help(res: &QueryResult) -> String {
    let question = shell_arg(&res.question);
    let json_line =
        format!("Run `roca playground {question} --json` for the complete result envelope");
    if res.row_count == 0 {
        let broaden = "Run `roca playground \"<shorter keywords>\"` to broaden the search";
        let inspect =
            format!("Run `roca playground {question} --json` to inspect the route and SQL");
        return render_help(&[broaden, &inspect]);
    }
    let expand = format!(
        "Run `roca playground {question} --sql-only`, then `roca exec \"<SELECT>\" --max-chars 2000` to inspect or expand rows"
    );
    render_help(&[&json_line, &expand])
}

pub fn shell_arg(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            '`' => out.push_str("\\`"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn as_text(value: &JsonValue) -> String {
    match value {
        JsonValue::String(s) => toon::single_line(s),
        JsonValue::Number(n) => {
            let raw = n.to_string();
            if !raw.contains('.') && !raw.contains('e') && !raw.contains('E') {
                return raw;
            }
            if let Some(f) = n.as_f64() {
                return format_go_float_g6(f);
            }
            raw
        }
        other => toon::single_line(&crate::interpretation::go_sprint_value(other)),
    }
}

/// Formats `f64` identically to Go's `strconv.FormatFloat(v, 'g', 6, 64)`.
pub fn format_go_float_g6(v: f64) -> String {
    if v.is_nan() {
        return "NaN".to_string();
    }
    if v.is_infinite() {
        return if v.is_sign_positive() {
            "+Inf".to_string()
        } else {
            "-Inf".to_string()
        };
    }
    if v == 0.0 {
        return if v.is_sign_negative() {
            "-0".to_string()
        } else {
            "0".to_string()
        };
    }
    let sign = if v.is_sign_negative() { "-" } else { "" };
    let abs = v.abs();
    let sci = format!("{abs:.5e}");
    let (mantissa, exp_str) = sci.split_once('e').unwrap();
    let exp: i32 = exp_str.parse().unwrap();
    let digits: String = mantissa.chars().filter(|c| c.is_ascii_digit()).collect();
    if (-4..6).contains(&exp) {
        let body = if exp < 0 {
            let zeros = (-exp - 1) as usize;
            let s = format!("0.{}{}", "0".repeat(zeros), digits);
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            let split = (exp + 1) as usize;
            if split >= digits.len() {
                format!("{}{}", digits, "0".repeat(split - digits.len()))
            } else {
                let int_part = &digits[..split];
                let frac_part = digits[split..].trim_end_matches('0');
                if frac_part.is_empty() {
                    int_part.to_string()
                } else {
                    format!("{int_part}.{frac_part}")
                }
            }
        };
        format!("{sign}{body}")
    } else {
        let int_part = &digits[..1];
        let frac_part = digits[1..].trim_end_matches('0');
        let exp_sign = if exp >= 0 { '+' } else { '-' };
        let exp_abs = exp.unsigned_abs();
        if frac_part.is_empty() {
            format!("{sign}{int_part}e{exp_sign}{exp_abs:02}")
        } else {
            format!("{sign}{int_part}.{frac_part}e{exp_sign}{exp_abs:02}")
        }
    }
}

fn excerpt(text: &str, terms: &str, width: usize) -> String {
    let text = toon::single_line(text);
    let (position, matched) = match_position(&text, terms);
    if position < 0 {
        service_excerpt(&text, width, -1, -1)
    } else {
        service_excerpt(&text, width, position, position + matched)
    }
}

fn match_position(text: &str, terms: &str) -> (isize, isize) {
    let mut tokens: Vec<String> = core_query::normalize(terms)
        .replace('+', " ")
        .split_whitespace()
        .map(str::to_string)
        .collect();
    tokens.sort_by_key(|b| std::cmp::Reverse(b.chars().count()));
    let plain = core_query::fold(&text.to_lowercase());
    for token in &tokens {
        if let Some(byte_at) = plain.find(token.as_str()) {
            let char_at = plain[..byte_at].chars().count() as isize;
            let char_len = token.chars().count() as isize;
            return (char_at, char_len);
        }
    }
    (-1, 0)
}

fn trim(text: &str, width: usize) -> String {
    let runes: Vec<char> = text.chars().collect();
    if runes.len() <= width {
        return text.to_string();
    }
    let mut out: String = runes[..width.saturating_sub(1)].iter().collect();
    out.push('…');
    out
}

fn append_line(b: &mut String, line: &str) {
    if line.is_empty() {
        return;
    }
    if !b.is_empty() {
        b.push('\n');
    }
    b.push_str(line);
}

pub fn query_preamble(res: &QueryResult) -> String {
    let mut b = String::new();
    for warning in &res.warnings {
        append_line(&mut b, &format!("warning: {warning}"));
    }
    append_line(&mut b, &res.provider_note);
    if !res.databases.is_empty() {
        append_line(&mut b, &format!("databases: {}", res.databases.join(", ")));
    }
    if !res.omitted_databases.is_empty() {
        append_line(
            &mut b,
            &format!("databases omitted: {}", res.omitted_databases.join(", ")),
        );
    }
    append_line(&mut b, &format!("route {}", res.path));
    if !res.engine.is_empty() {
        append_line(
            &mut b,
            &format!(
                "SQL · provider {} · model {} · {}",
                res.engine,
                res.model,
                duration(res.sql_inference_ms)
            ),
        );
    }
    if res.retried_sql {
        let reason = if res.retry_type == RETRY_EXECUTION_ERROR {
            "execution error"
        } else {
            "gate rejection"
        };
        append_line(
            &mut b,
            &format!(
                "SQL retry after {reason} · {}",
                duration(res.sql_retry_inference_ms)
            ),
        );
    }
    if !res.match_state.is_empty() {
        append_line(&mut b, &format!("search · {}", duration(res.execution_ms)));
    }
    append_line(&mut b, &res.interpret_note);
    if !res.interpret_engine.is_empty() {
        append_line(
            &mut b,
            &format!(
                "answer · provider {} · model {} · {}",
                res.interpret_engine,
                res.interpret_model,
                duration(res.interpretation_ms)
            ),
        );
    }
    if !res.degraded.is_empty() {
        append_line(&mut b, &format!("degraded: {}", res.degraded));
    }
    if !res.repaired.is_empty() {
        append_line(&mut b, &format!("repaired: {}", res.repaired.join(", ")));
    }
    if !res.message.is_empty() && res.row_count > 0 {
        append_line(&mut b, &res.message);
    }
    b
}

fn query_tail(res: &QueryResult) -> String {
    let mut b = String::new();
    append_line(
        &mut b,
        &row_output_with_budget(&res.columns, &res.rows, res.max_chars, &[&res.question]),
    );
    if !(res.row_count == 1 && res.columns.len() == 1) {
        append_line(&mut b, &query_help(res));
    }
    b
}

pub fn query(res: &QueryResult, prose: &str) -> String {
    if res.path == PATH_UNRESOLVED || res.path == PATH_ASK {
        return res.message.clone();
    }
    let mut b = String::new();
    append_line(&mut b, &query_preamble(res));
    if res.path == PATH_REFUSED {
        append_line(&mut b, &res.message);
        return b;
    }
    if res.match_state.is_empty() {
        append_line(&mut b, &res.sql);
    } else if res.row_count == 0 {
        append_line(&mut b, &res.message);
        append_line(&mut b, &query_help(res));
    } else if !prose.is_empty() {
        append_line(&mut b, prose);
    } else {
        append_line(&mut b, &query_tail(res));
    }
    b
}

pub fn explore(res: &QueryResult) -> String {
    let mut b = String::new();
    append_line(&mut b, &format!("mode: {}", res.mode));
    if res.path == PATH_UNRESOLVED || res.path == PATH_ASK {
        append_line(&mut b, &res.message);
        return b;
    }
    append_line(&mut b, &query_preamble(res));
    if res.path == PATH_REFUSED {
        append_line(&mut b, &res.message);
        return b;
    }
    let generated = if !res.sql.is_empty() {
        res.sql.as_str()
    } else if !res.cleaned_sql.is_empty() {
        res.cleaned_sql.as_str()
    } else {
        res.model_sql.as_str()
    };
    if !generated.is_empty() {
        append_line(&mut b, &format!("generated SQL:\n{generated}"));
    }
    if !res.interpretation.is_empty() {
        append_line(&mut b, &res.interpretation);
        return b;
    }
    if res.row_count == 0 {
        append_line(&mut b, &res.message);
        return b;
    }
    append_line(
        &mut b,
        &row_output_with_budget(&res.columns, &res.rows, res.max_chars, &[&res.question]),
    );
    b
}

pub fn duration(milliseconds: i64) -> String {
    if milliseconds < 1000 {
        format!("{milliseconds} ms")
    } else if milliseconds < 10000 {
        format!("{:.1} s", milliseconds as f64 / 1000.0)
    } else {
        format!("{:.0} s", milliseconds as f64 / 1000.0)
    }
}

pub fn number(value: i64) -> String {
    let mut digits = value.to_string();
    let sign = if digits.starts_with('-') {
        digits.remove(0);
        "-"
    } else {
        ""
    };
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    out.push_str(sign);
    let len = digits.len();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (len - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

pub fn quantity(value: i64, noun: &str, irregular_plural: Option<&str>) -> String {
    if value == 1 || value == -1 {
        format!("{} {noun}", number(value))
    } else if let Some(plural) = irregular_plural {
        format!("{} {plural}", number(value))
    } else {
        format!("{} {noun}s", number(value))
    }
}
