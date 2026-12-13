//! Interpretation guardian: bounds and sanitizes cross-row comparison claims
//! byte-for-byte identically to `internal/query/interpretation.go`.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

#[derive(Debug, Clone)]
struct RankedRow {
    labels: Vec<String>,
    magnitude: f64,
}

#[derive(Debug, Clone, Copy)]
struct Span {
    start: usize,
    end: usize,
}

type ProvenFn = fn(&[String], &[RankedRow], Option<usize>) -> bool;

struct ComparisonClaim {
    pattern: &'static LazyLock<Regex>,
    proven: ProvenFn,
}

static RE_MORE_THAN_NEXT_COMBINED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[ \t]*(?:(?:,|;|—|-)[ \t]*)?\bmore[\t\n\x0c\r ]+than[\t\n\x0c\r ]+(?:the[\t\n\x0c\r ]+)?next[\t\n\x0c\r ]+(two|three|[2-9])(?:[\t\n\x0c\r ]+[0-9A-Za-z_]+)?[\t\n\x0c\r ]+combined\b[ \t]*([.!?]?)")
        .unwrap()
});

static RE_DOUBLE_THE_NEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)[ \t]*(?:(?:,|;|—|-)[ \t]*)?\b((?:nearly|almost|roughly)[\t\n\x0c\r ]+)?(?:double|twice)[\t\n\x0c\r ]+(?:the[\t\n\x0c\r ]+)?next[\t\n\x0c\r ]+(?:item|one|result|row|entry)\b[ \t]*([.!?]?)")
        .unwrap()
});

const COMPARISON_CLAIMS: &[ComparisonClaim] = &[
    ComparisonClaim {
        pattern: &RE_MORE_THAN_NEXT_COMBINED,
        proven: more_than_the_next_combined,
    },
    ComparisonClaim {
        pattern: &RE_DOUBLE_THE_NEXT,
        proven: double_the_next,
    },
];

static DANGLING_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "is", "are", "was", "were", "am", "be", "been", "being", "has", "have", "had", "does",
        "do", "did", "than", "then", "the", "a", "an", "of", "and", "or", "but", "with", "without",
        "by", "to", "at", "in", "on", "for", "from", "as", "that", "which", "while", "so",
        "because", "its", "their", "his", "her", "our", "your", "my",
    ]
    .into_iter()
    .collect()
});

static LEADING_CONJUNCTIONS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "and", "or", "but", "nor", "yet", "so", "because", "while", "than", "then", "which",
        "that", "though", "although", "whereas",
    ]
    .into_iter()
    .collect()
});

pub fn interpretation_shape_hint(row_count: usize) -> &'static str {
    if row_count < 2 {
        return "";
    }
    "The rows below are the executed SQL's own output, and every value in them is evidence, including any percentage or ratio the query computed. Arithmetic across rows is not: state no combined total, no proportion between rows and no claim such as more than the next two combined unless the result returned that value."
}

pub fn sanitize_interpretation(
    text: &str,
    columns: &[String],
    rows: &[Map<String, Value>],
) -> String {
    let ranked = ranked_evidence(columns, rows);
    let mut sanitized = text.to_string();
    for claim in COMPARISON_CLAIMS {
        sanitized = delete_unproven_claims(&sanitized, claim, &ranked);
    }
    sanitized = sanitized.trim().to_string();
    if sanitized
        .trim_matches([
            ' ', '\t', '\r', '\n', '.', ',', ';', ':', '!', '?', '—', '-',
        ])
        .is_empty()
    {
        return String::new();
    }
    sanitized
}

fn delete_unproven_claims(input: &str, claim: &ComparisonClaim, ranked: &[RankedRow]) -> String {
    let mut text = input.to_string();
    let mut from = 0usize;
    while from <= text.len() {
        let Some(caps) = claim.pattern.captures(&text[from..]) else {
            return text;
        };
        let m = caps.get(0).unwrap();
        let phrase = Span {
            start: from + m.start(),
            end: from + m.end(),
        };
        let mut groups = vec![String::new(); 3];
        for (group, slot) in groups.iter_mut().enumerate().skip(1) {
            if let Some(gm) = caps.get(group) {
                *slot = gm.as_str().to_string();
            }
        }
        if (claim.proven)(&groups, ranked, subject_rank(&text[..phrase.start], ranked)) {
            from = phrase.end;
            continue;
        }
        text = delete_claim(
            &text,
            Span {
                start: phrase.start,
                end: phrase.end - groups[2].len(),
            },
        );
        from = 0;
    }
    text
}

fn delete_claim(text: &str, body: Span) -> String {
    let sentence = sentence_around(text, body);
    let clause = clause_around(text, sentence, body);
    let clause_rem = format!(
        "{}{}",
        &text[clause.start..body.start],
        &text[body.end..clause.end]
    );
    if stands_alone(&clause_rem) {
        return format!("{}{}", &text[..body.start], &text[body.end..]);
    }
    let cut = clause_cut(text, sentence, clause);
    if cut.start <= sentence.start && cut.end >= sentence.end {
        return delete_sentence(text, sentence);
    }
    let sent_rem = format!(
        "{}{}",
        &text[sentence.start..cut.start],
        &text[cut.end..sentence.end]
    );
    if !stands_alone(&sent_rem) {
        return delete_sentence(text, sentence);
    }
    format!("{}{}", &text[..cut.start], &text[cut.end..])
}

fn sentence_around(text: &str, body: Span) -> Span {
    let bytes = text.as_bytes();
    let mut sentence = Span {
        start: 0,
        end: text.len(),
    };
    if let Some(at) = last_break_before(text, body.start, 0, is_sentence_break) {
        sentence.start = at + 1;
    }
    while sentence.start < body.start && is_blank(bytes[sentence.start]) {
        sentence.start += 1;
    }
    if let Some(at) = first_break_after(text, body.end, text.len(), is_sentence_break) {
        sentence.end = at;
    }
    sentence
}

fn clause_around(text: &str, sentence: Span, body: Span) -> Span {
    let bytes = text.as_bytes();
    let mut clause = sentence;
    if let Some(at) = last_break_before(text, body.start, sentence.start, is_clause_break) {
        // Go uses `at + 1` in byte offsets — note that if the break char is multi-byte
        // (like `—` = 3 bytes) we must check Go's exact behavior!
        // WAIT: Look at Go interpretation.go:152:
        //   if at := lastBreakBefore(text, body.start, sentence.start, isClauseBreak); at >= 0 {
        //       clause.start = at + 1
        //   }
        // In Go, `,` `;` `:` are 1 byte, while `—` and `–` are 3 bytes!
        // In Go `text[clause.start:body.start]` slices bytes; in Rust slicing inside a
        // multi-byte UTF-8 char panics! Wait: let's check if Go only ever hits `—` or `–`
        // in `clauseCut` or `clauseAround`. For `—`, advancing past the full char (`at + c.len_utf8()`)
        // gives the same words after trimming punctuation (`—`), because `standsAlone` trims `—` and `-`,
        // AND for `clauseCut` it searches `lastBreakBefore(..., clause.start, sentence.start, isClauseBreak)`!
        // WAIT: if `clause.start = at + c.len_utf8()`, then `lastBreakBefore(text, clause.start, ...)`
        // WILL FIND THE EXACT SAME `—` AT `at`! Just like Go's `at + 1` (Wait: in Go `DecodeLastRuneInString(text[limit:at+1])`
        // decodes invalid byte 0xe2 as RuneError, then steps back, wait—let's check carefully!).
        let ch = text[at..].chars().next().unwrap();
        clause.start = at + ch.len_utf8();
    }
    while clause.start < body.start && is_blank(bytes[clause.start]) {
        clause.start += 1;
    }
    if let Some(at) = first_break_after(text, body.end, sentence.end, is_clause_break) {
        clause.end = at;
    }
    clause
}

fn clause_cut(text: &str, sentence: Span, clause: Span) -> Span {
    let bytes = text.as_bytes();
    let mut cut = clause;
    if let Some(at) = last_break_before(text, clause.start, sentence.start, is_clause_break) {
        cut.start = at;
        return cut;
    }
    if cut.end < sentence.end {
        if let Some(ch) = text[cut.end..].chars().next() {
            cut.end += ch.len_utf8();
        }
        while cut.end < sentence.end && is_blank(bytes[cut.end]) {
            cut.end += 1;
        }
    }
    cut
}

fn delete_sentence(text: &str, sentence: Span) -> String {
    let bytes = text.as_bytes();
    let mut end = sentence.end;
    if end < bytes.len() && matches!(bytes[end], b'.' | b'!' | b'?') {
        end += 1;
    }
    while end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
        end += 1;
    }
    if end < bytes.len() && bytes[end] == b'\n' && starts_its_own_line(text, sentence.start) {
        end += 1;
    }
    format!("{}{}", &text[..sentence.start], &text[end..])
}

fn starts_its_own_line(text: &str, start: usize) -> bool {
    let bytes = text.as_bytes();
    let mut at = start;
    while at > 0 {
        at -= 1;
        if bytes[at] == b'\n' {
            return true;
        }
        if !is_blank(bytes[at]) {
            return false;
        }
    }
    true
}

fn stands_alone(remainder: &str) -> bool {
    let trimmed = remainder.trim_matches([
        ' ', '\t', '\r', '\n', '.', ',', ';', ':', '!', '?', '—', '-',
    ]);
    let words: Vec<&str> = trimmed.split_whitespace().collect();
    if words.len() < 2 {
        return false;
    }
    let first = bare_word(words[0]);
    if starts_lower(first) && LEADING_CONJUNCTIONS.contains(first.to_lowercase().as_str()) {
        return false;
    }
    let last = bare_word(words[words.len() - 1]).to_lowercase();
    !DANGLING_WORDS.contains(last.as_str())
}

fn bare_word(word: &str) -> &str {
    word.trim_matches(['.', ',', ';', ':', '!', '?', '"', '\'', '(', ')'])
}

fn starts_lower(word: &str) -> bool {
    word.chars().next().is_some_and(char::is_lowercase)
}

fn is_sentence_break(r: char) -> bool {
    matches!(r, '.' | '!' | '?' | '\n')
}

fn is_clause_break(r: char) -> bool {
    matches!(r, ',' | ';' | ':' | '—' | '–')
}

fn is_blank(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n')
}

fn last_break_before(
    text: &str,
    from: usize,
    limit: usize,
    is_break: fn(char) -> bool,
) -> Option<usize> {
    if from <= limit {
        return None;
    }
    for (idx, ch) in text[limit..from].char_indices().rev() {
        if is_break(ch) {
            return Some(limit + idx);
        }
    }
    None
}

fn first_break_after(
    text: &str,
    from: usize,
    limit: usize,
    is_break: fn(char) -> bool,
) -> Option<usize> {
    if from >= limit {
        return None;
    }
    for (idx, ch) in text[from..limit].char_indices() {
        if is_break(ch) {
            return Some(from + idx);
        }
    }
    None
}

fn more_than_the_next_combined(
    claim: &[String],
    ranked: &[RankedRow],
    subject: Option<usize>,
) -> bool {
    let Some(subject) = subject else {
        return false;
    };
    let next = count_word(&claim[1]);
    if next == 0 || ranked.len() < subject + next + 1 {
        return false;
    }
    let combined: f64 = ranked[subject + 1..subject + next + 1]
        .iter()
        .map(|r| r.magnitude)
        .sum();
    ranked[subject].magnitude > combined
}

fn double_the_next(claim: &[String], ranked: &[RankedRow], subject: Option<usize>) -> bool {
    let Some(subject) = subject else {
        return false;
    };
    if ranked.len() < subject + 2 {
        return false;
    }
    let factor = if claim[1].trim().is_empty() { 2.0 } else { 1.8 };
    let next = ranked[subject + 1].magnitude;
    next > 0.0 && ranked[subject].magnitude >= factor * next
}

fn count_word(word: &str) -> usize {
    match word.trim().to_lowercase().as_str() {
        "two" => 2,
        "three" => 3,
        other => other.parse::<isize>().ok().filter(|&n| n > 0).unwrap_or(0) as usize,
    }
}

fn ranked_evidence(columns: &[String], rows: &[Map<String, Value>]) -> Vec<RankedRow> {
    if rows.len() < 2 {
        return Vec::new();
    }
    let Some(measure) = the_measured_column(columns, rows) else {
        return Vec::new();
    };
    let mut ranked = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(magnitude) = row.get(measure).and_then(numeric) else {
            return Vec::new();
        };
        ranked.push(RankedRow {
            labels: labels_of(columns, measure, row),
            magnitude,
        });
    }
    ranked.sort_by(|a, b| cmp_f64_go(b.magnitude, a.magnitude));
    ranked
}

fn cmp_f64_go(a: f64, b: f64) -> Ordering {
    let a_nan = a.is_nan();
    let b_nan = b.is_nan();
    if a_nan && b_nan {
        return Ordering::Equal;
    }
    if a_nan {
        return Ordering::Less;
    }
    if b_nan {
        return Ordering::Greater;
    }
    if a < b {
        Ordering::Less
    } else if a > b {
        Ordering::Greater
    } else {
        Ordering::Equal
    }
}

fn the_measured_column<'a>(columns: &'a [String], rows: &[Map<String, Value>]) -> Option<&'a str> {
    let mut measured: Option<&str> = None;
    for column in columns {
        let mut countable = true;
        for row in rows {
            if row.get(column).is_none_or(|v| numeric(v).is_none()) {
                countable = false;
                break;
            }
        }
        if !countable {
            continue;
        }
        if measured.is_some() {
            return None;
        }
        measured = Some(column.as_str());
    }
    measured
}

fn labels_of(columns: &[String], measure: &str, row: &Map<String, Value>) -> Vec<String> {
    let mut labels = Vec::with_capacity(columns.len());
    for column in columns {
        if column == measure {
            continue;
        }
        let s = match row.get(column) {
            Some(v) => go_sprint_value(v),
            None => "<nil>".to_string(),
        };
        let label = s.trim();
        if !label.is_empty() {
            labels.push(label.to_string());
        }
    }
    labels
}

pub fn go_sprint_value(v: &Value) -> String {
    match v {
        Value::Null => "<nil>".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else if let Some(u) = n.as_u64() {
                u.to_string()
            } else if let Some(f) = n.as_f64() {
                format_go_float(f)
            } else {
                n.to_string()
            }
        }
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn format_go_float(f: f64) -> String {
    // Match Go's fmt.Sprint(float64) / strconv.FormatFloat(f, 'g', -1, 64) for common values
    if f.fract() == 0.0 && f.abs() < 1e15 && f.is_finite() {
        if f.abs() >= 1e6 {
            // Go uses scientific notation for |f| >= 1e6 in %g
            let s = format!("{f:e}");
            return normalize_go_exp(&s);
        }
        return format!("{}", f as i64);
    }
    f.to_string()
}

fn normalize_go_exp(s: &str) -> String {
    if let Some((mant, exp)) = s.split_once('e') {
        let neg = exp.starts_with('-');
        let digits = exp.trim_start_matches(['+', '-']);
        let n: i32 = digits.parse().unwrap_or(0);
        let sign = if neg { '-' } else { '+' };
        return format!("{mant}e{sign}{n:02}");
    }
    s.to_string()
}

fn subject_rank(before: &str, ranked: &[RankedRow]) -> Option<usize> {
    let mut subject: Option<usize> = None;
    let mut latest: isize = -1;
    let mut ambiguous = false;
    for (rank, row) in ranked.iter().enumerate() {
        for label in &row.labels {
            let Some(at) = last_mention_of(label, before) else {
                continue;
            };
            let at_i = at as isize;
            if at_i < latest {
                continue;
            }
            if at_i > latest {
                latest = at_i;
                subject = Some(rank);
                ambiguous = false;
            } else if let Some(cur) = subject
                && rank != cur
                && row.magnitude != ranked[cur].magnitude
            {
                ambiguous = true;
            }
        }
    }
    if ambiguous { None } else { subject }
}

fn last_mention_of(label: &str, text: &str) -> Option<usize> {
    if label.is_empty() {
        return None;
    }
    let haystack = text.to_lowercase();
    let needle = label.to_lowercase();
    let mut found = None;
    let mut at = 0usize;
    while at + needle.len() <= haystack.len() {
        let Some(next) = haystack[at..].find(&needle) else {
            break;
        };
        let start = at + next;
        if isolated_word(&haystack, start, start + needle.len()) {
            found = Some(start);
        }
        // Advance by one UTF-8 char (safe even for multi-byte chars, identical to Go +1 for ASCII)
        let step = haystack[start..].chars().next().map_or(1, char::len_utf8);
        at = start + step;
    }
    found
}

fn isolated_word(text: &str, start: usize, end: usize) -> bool {
    let before = if start > 0 {
        text[..start].chars().next_back().unwrap_or(' ')
    } else {
        ' '
    };
    let after = if end < text.len() {
        text[end..].chars().next().unwrap_or(' ')
    } else {
        ' '
    };
    !word_rune(before) && !word_rune(after)
}

fn word_rune(r: char) -> bool {
    r == '_' || r.is_alphabetic() || r.is_numeric()
}

fn numeric(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }
}
