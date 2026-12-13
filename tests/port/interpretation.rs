//! Ported Go tests from `internal/query/interpretation_test.go` (2/2)
//! plus the standalone regression test for the discovered Go em-dash UTF-8 bug.

use serde_json::{Map, Value as JsonValue, json};

use crate::pg::interpretation::{interpretation_shape_hint, sanitize_interpretation};

fn measured(column: &str, values: &[JsonValue]) -> Vec<Map<String, JsonValue>> {
    let names = ["Alpha", "Beta", "Gamma", "Delta"];
    values
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let mut m = Map::new();
            m.insert("project".to_string(), json!(names[i]));
            m.insert(column.to_string(), v.clone());
            m
        })
        .collect()
}

fn counted(values: &[i64]) -> Vec<Map<String, JsonValue>> {
    let vals: Vec<JsonValue> = values.iter().map(|v| json!(v)).collect();
    measured("sessions", &vals)
}

#[test]
fn TestInterpretationGuardianKeepsOnlyProvenComparisons() {
    let cols = |xs: &[&str]| -> Vec<String> { xs.iter().map(|s| (*s).to_string()).collect() };
    let row = |pairs: &[(&str, JsonValue)]| -> Map<String, JsonValue> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect()
    };

    let cases: Vec<(&str, Vec<String>, Vec<Map<String, JsonValue>>, &str, &str)> = vec![
        (
            "the named subject's own numbers contradict it",
            cols(&["project", "sessions"]),
            counted(&[30, 20, 15]),
            "Alpha leads, more than the next two combined. Beta follows.",
            "Alpha leads. Beta follows.",
        ),
        (
            "the named subject's own numbers prove it",
            cols(&["project", "sessions"]),
            counted(&[100, 20, 15]),
            "Alpha leads, more than the next two combined. Beta follows.",
            "Alpha leads, more than the next two combined. Beta follows.",
        ),
        (
            "a named subject below the leader is read at its own rank",
            cols(&["project", "sessions"]),
            counted(&[100, 50, 20, 10]),
            "Alpha leads. Beta is more than the next two combined.",
            "Alpha leads. Beta is more than the next two combined.",
        ),
        (
            "a false claim about a named subject is not saved by the leader",
            cols(&["project", "sessions"]),
            counted(&[100, 20, 15, 10]),
            "Alpha leads. Beta is more than the next two combined.",
            "Alpha leads.",
        ),
        (
            "a deletion mid-sentence takes the clause that leaned on it",
            cols(&["project", "sessions"]),
            counted(&[100, 20, 15, 10]),
            "Alpha leads, Beta is more than the next two combined, and Gamma trails.",
            "Alpha leads, and Gamma trails.",
        ),
        (
            "the sentences around a deleted one are left as they were",
            cols(&["project", "sessions"]),
            counted(&[100, 20, 15, 10]),
            "Alpha leads. Beta is more than the next two combined. Gamma trails.",
            "Alpha leads. Gamma trails.",
        ),
        (
            "a remainder left hanging from a conjunction goes with its sentence",
            cols(&["project", "sessions"]),
            counted(&[100, 20, 15, 10]),
            "Beta is more than the next two combined, and Gamma trails. Alpha leads.",
            "Alpha leads.",
        ),
        (
            "a deleted sentence that had a line to itself takes the line",
            cols(&["project", "sessions"]),
            counted(&[100, 20, 15, 10]),
            "Alpha leads.\nBeta is more than the next two combined.\nGamma trails.",
            "Alpha leads.\nGamma trails.",
        ),
        (
            "an unrelated numeric column proves nothing",
            cols(&["project", "sessions", "tokens"]),
            vec![
                row(&[
                    ("project", json!("Alpha")),
                    ("sessions", json!(30)),
                    ("tokens", json!(5000)),
                ]),
                row(&[
                    ("project", json!("Beta")),
                    ("sessions", json!(20)),
                    ("tokens", json!(100)),
                ]),
                row(&[
                    ("project", json!("Gamma")),
                    ("sessions", json!(15)),
                    ("tokens", json!(50)),
                ]),
            ],
            "Alpha leads, more than the next two combined. Beta follows.",
            "Alpha leads. Beta follows.",
        ),
        (
            "a coincidental maximum with no subject named proves nothing",
            cols(&["project", "sessions"]),
            counted(&[100, 20, 15]),
            "The leader is more than the next two combined.",
            "",
        ),
        (
            "no measured quantity at all",
            cols(&["project", "note"]),
            vec![
                row(&[("project", json!("Alpha")), ("note", json!("one"))]),
                row(&[("project", json!("Beta")), ("note", json!("two"))]),
            ],
            "Alpha leads, more than the next two combined. Beta follows.",
            "Alpha leads. Beta follows.",
        ),
        (
            "numbers the driver returned as text",
            cols(&["project", "sessions"]),
            measured("sessions", &[json!("100"), json!("20"), json!("15")]),
            "Alpha leads, more than the next two combined. Beta follows.",
            "Alpha leads, more than the next two combined. Beta follows.",
        ),
        (
            "double comparison the subject's numbers contradict",
            cols(&["project", "sessions"]),
            counted(&[30, 25]),
            "Alpha leads — nearly double the next item. Beta follows.",
            "Alpha leads. Beta follows.",
        ),
        (
            "double comparison the subject's numbers prove",
            cols(&["project", "sessions"]),
            counted(&[30, 12]),
            "Alpha leads — nearly double the next item. Beta follows.",
            "Alpha leads — nearly double the next item. Beta follows.",
        ),
        (
            "comparison is the whole answer",
            cols(&["project", "sessions"]),
            counted(&[30, 20, 15]),
            "More than the next two combined.",
            "",
        ),
        (
            "a column the model called combined does not vouch for its own claim",
            cols(&["project", "combined_total"]),
            measured("combined_total", &[json!(30), json!(20), json!(15)]),
            "Alpha leads, more than the next two combined. Beta follows.",
            "Alpha leads. Beta follows.",
        ),
        (
            "a column the model called ratio is still read as the measure",
            cols(&["project", "ratio"]),
            measured("ratio", &[json!(100), json!(20), json!(15)]),
            "Alpha leads, more than the next two combined. Beta follows.",
            "Alpha leads, more than the next two combined. Beta follows.",
        ),
        (
            "an alias beside the real measure leaves the quantity ambiguous",
            cols(&["project", "sessions", "pct"]),
            vec![
                row(&[
                    ("project", json!("Alpha")),
                    ("sessions", json!(100)),
                    ("pct", json!(1)),
                ]),
                row(&[
                    ("project", json!("Beta")),
                    ("sessions", json!(20)),
                    ("pct", json!(1)),
                ]),
                row(&[
                    ("project", json!("Gamma")),
                    ("sessions", json!(15)),
                    ("pct", json!(1)),
                ]),
            ],
            "Alpha leads, more than the next two combined. Beta follows.",
            "Alpha leads. Beta follows.",
        ),
        (
            "ordinary language",
            cols(&["project", "sessions"]),
            counted(&[30, 20, 15]),
            "The next two entries are shown below.",
            "The next two entries are shown below.",
        ),
    ];

    for (name, columns, rows, text, want) in cases {
        let got = sanitize_interpretation(text, &columns, &rows);
        assert_eq!(got, want, "case {name}: mismatch");
    }
}

#[test]
fn TestTheShapeHintBoundsClaimsWithoutDenyingWhatTheQueryComputed() {
    let hint = interpretation_shape_hint(3);
    assert!(!hint.is_empty());
    for denial in ["raw", "no explicit", "without"] {
        assert!(
            !hint.to_lowercase().contains(denial),
            "hint calls computed value absent ({denial:?}): {hint:?}"
        );
    }
    for want in ["is evidence", "more than the next two combined"] {
        assert!(hint.contains(want), "hint missing {want:?}: {hint:?}");
    }
    assert_eq!(interpretation_shape_hint(1), "");
}

/// Regression test for the Go UTF-8 bug fixed in Rust (`internal/query/interpretation.go:152`
/// did `clause.start = at + 1` on a 3-byte em-dash `—`, corrupting UTF-8 into `U+FFFD`).
#[test]
fn go_bug_em_dash_clause_cut_preserves_valid_utf8() {
    let cols = vec!["project".to_string(), "sessions".to_string()];
    let rows = counted(&[100, 30, 25]);
    let text = "Alpha leads — Beta is nearly double the next item — Gamma trails.";
    let got = sanitize_interpretation(text, &cols, &rows);
    assert_eq!(got, "Alpha leads — Gamma trails.");
    assert!(!got.contains('\u{FFFD}'));
}
