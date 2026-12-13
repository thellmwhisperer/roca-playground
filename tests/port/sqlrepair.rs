//! Ported Go tests from `internal/query/sqlrepair/repair_test.go` (4/4).

use std::fs;
use std::path::Path;

use crate::pg::core::sqlgate::Gate;
use crate::pg::sqlrepair::{
    CODE_FENCE, FTS_OR_GROUP, JOIN_ORDER_BY, PRESERVE_JSON_EXTRACT, REPETITION_LOOP,
    SURROUNDING_PROSE, THINKING_BLOCK, TRAILING_SEMICOLON, UNION_ORDER_BY, WRAP_ORDERED_COMPOUND,
    prepare,
};

#[test]
fn TestPrepareRepairsOnlyNamedModelOutputShapes() {
    let cases: &[(&str, &str, &str, &[&str])] = &[
        (
            "SQL fence",
            "```sql\nSELECT content FROM memories LIMIT 5\n```",
            "SELECT content FROM memories LIMIT 5",
            &[CODE_FENCE],
        ),
        (
            "bare fence with prose",
            "Here is the query:\n```\nSELECT content FROM memories LIMIT 5;\n```\nThis is the result.",
            "SELECT content FROM memories LIMIT 5",
            &[CODE_FENCE, SURROUNDING_PROSE, TRAILING_SEMICOLON],
        ),
        (
            "unfenced prose",
            "The query is:\nSELECT content FROM memories LIMIT 5;\nHope this helps.",
            "SELECT content FROM memories LIMIT 5",
            &[SURROUNDING_PROSE, TRAILING_SEMICOLON],
        ),
        (
            "reasoning and repetition loop",
            "<think>draft it</think>\nSELECT content FROM memories WHERE supersedes IS NULL LIMIT 5\nSELECT content FROM memories WHERE supersedes IS NULL LIMIT 5",
            "SELECT content FROM memories WHERE supersedes IS NULL LIMIT 5",
            &[THINKING_BLOCK, REPETITION_LOOP],
        ),
        (
            "soft union repair wraps the leading branch",
            "SELECT id, created_at AS occurred_at FROM memories ORDER BY occurred_at DESC LIMIT 5 UNION ALL SELECT id, created_at AS occurred_at FROM memories ORDER BY occurred_at DESC LIMIT 7",
            "SELECT * FROM (SELECT id, created_at AS occurred_at FROM memories ORDER BY occurred_at DESC LIMIT 5) UNION ALL SELECT id, created_at AS occurred_at FROM memories ORDER BY occurred_at DESC LIMIT 7",
            &[WRAP_ORDERED_COMPOUND],
        ),
        (
            "repeated trailing ORDER BY keeps the last clause after wrap",
            "SELECT id FROM memories ORDER BY id LIMIT 5 UNION ALL SELECT id FROM exchanges ORDER BY id LIMIT 5 ORDER BY id LIMIT 9",
            "SELECT * FROM (SELECT id FROM memories ORDER BY id LIMIT 5) UNION ALL SELECT id FROM exchanges ORDER BY id LIMIT 9",
            &[UNION_ORDER_BY, WRAP_ORDERED_COMPOUND],
        ),
        (
            "FTS phrase followed by parenthesized OR group",
            r#"SELECT rowid FROM memories_fts WHERE memories_fts MATCH '"the maintainer" ("objetivo" OR "propósito" OR "carrera" OR "impulsa" OR "motivación")'"#,
            r#"SELECT rowid FROM memories_fts WHERE memories_fts MATCH '"the maintainer" AND ("objetivo" OR "propósito" OR "carrera" OR "impulsa" OR "motivación")'"#,
            &[FTS_OR_GROUP],
        ),
        (
            "qualify a unique JOIN ORDER BY column",
            "SELECT s.session_id, DATE(s.started_at) AS session_date, COUNT(*) AS tool_count FROM tool_uses tu JOIN sessions s ON tu.session_id = s.session_id GROUP BY s.session_id, DATE(s.started_at) ORDER BY session_date DESC, session_id LIMIT 1000",
            "SELECT s.session_id, DATE(s.started_at) AS session_date, COUNT(*) AS tool_count FROM tool_uses tu JOIN sessions s ON tu.session_id = s.session_id GROUP BY s.session_id, DATE(s.started_at) ORDER BY session_date DESC, s.session_id LIMIT 1000",
            &[JOIN_ORDER_BY],
        ),
        (
            "qualify several unique JOIN ORDER BY columns",
            "SELECT 'é' AS label, s.source_agent, tu.tool_name FROM tool_uses tu JOIN sessions s ON tu.session_id = s.session_id ORDER BY source_agent, tool_name LIMIT 10",
            "SELECT 'é' AS label, s.source_agent, tu.tool_name FROM tool_uses tu JOIN sessions s ON tu.session_id = s.session_id ORDER BY s.source_agent, tu.tool_name LIMIT 10",
            &[JOIN_ORDER_BY],
        ),
        (
            "leave an explicit ORDER BY alias bare",
            "SELECT s.session_id AS session_key, COUNT(*) AS cnt FROM tool_uses tu JOIN sessions s ON tu.session_id = s.session_id GROUP BY s.session_id ORDER BY session_key LIMIT 10",
            "SELECT s.session_id AS session_key, COUNT(*) AS cnt FROM tool_uses tu JOIN sessions s ON tu.session_id = s.session_id GROUP BY s.session_id ORDER BY session_key LIMIT 10",
            &[],
        ),
        (
            "leave an ambiguous JOIN ORDER BY column for the gate",
            "SELECT s.session_id, tu.session_id FROM tool_uses tu JOIN sessions s ON tu.session_id = s.session_id GROUP BY s.session_id, tu.session_id ORDER BY session_id LIMIT 10",
            "SELECT s.session_id, tu.session_id FROM tool_uses tu JOIN sessions s ON tu.session_id = s.session_id GROUP BY s.session_id, tu.session_id ORDER BY session_id LIMIT 10",
            &[],
        ),
        (
            "wrap a leading UNION branch that asked for its own LIMIT",
            "SELECT id FROM memories ORDER BY id LIMIT 5 UNION ALL SELECT id FROM exchanges ORDER BY id LIMIT 7",
            "SELECT * FROM (SELECT id FROM memories ORDER BY id LIMIT 5) UNION ALL SELECT id FROM exchanges ORDER BY id LIMIT 7",
            &[WRAP_ORDERED_COMPOUND],
        ),
        (
            "leave a trailing compound ORDER BY on a bare last branch",
            "SELECT id FROM memories UNION ALL SELECT id FROM exchanges ORDER BY id LIMIT 7",
            "SELECT id FROM memories UNION ALL SELECT id FROM exchanges ORDER BY id LIMIT 7",
            &[],
        ),
        (
            "keep a compound ORDER BY projected by a later branch",
            "SELECT id, created_at FROM memories UNION ALL SELECT id, agent_timestamp FROM exchanges ORDER BY agent_timestamp DESC LIMIT 10",
            "SELECT id, created_at FROM memories UNION ALL SELECT id, agent_timestamp FROM exchanges ORDER BY agent_timestamp DESC LIMIT 10",
            &[],
        ),
        (
            "keep a compound ORDER BY aliased by a later branch",
            "SELECT id, created_at FROM memories UNION ALL SELECT id, agent_timestamp AS occurred_at FROM exchanges ORDER BY occurred_at DESC",
            "SELECT id, created_at FROM memories UNION ALL SELECT id, agent_timestamp AS occurred_at FROM exchanges ORDER BY occurred_at DESC",
            &[],
        ),
        (
            "drop a compound ORDER BY that no branch projects",
            "SELECT id, created_at FROM memories UNION ALL SELECT id, agent_timestamp FROM exchanges ORDER BY missing_timestamp DESC LIMIT 10",
            "SELECT id, created_at FROM memories UNION ALL SELECT id, agent_timestamp FROM exchanges LIMIT 10",
            &[WRAP_ORDERED_COMPOUND],
        ),
        (
            "keep a compound ORDER BY projected expression",
            "SELECT lower(layer) FROM memories UNION ALL SELECT lower(project) FROM sessions ORDER BY lower(layer)",
            "SELECT lower(layer) FROM memories UNION ALL SELECT lower(project) FROM sessions ORDER BY lower(layer)",
            &[],
        ),
        (
            "match compound ORDER BY expression identifiers case insensitively",
            "SELECT lower(layer) FROM memories UNION ALL SELECT lower(project) FROM sessions ORDER BY LOWER(LAYER)",
            "SELECT lower(layer) FROM memories UNION ALL SELECT lower(project) FROM sessions ORDER BY LOWER(LAYER)",
            &[],
        ),
        (
            "preserve literal case when matching compound expressions",
            "SELECT CASE WHEN layer = 'A' THEN 1 END FROM memories UNION ALL SELECT 1 FROM sessions ORDER BY CASE WHEN layer = 'a' THEN 1 END",
            "SELECT CASE WHEN layer = 'A' THEN 1 END FROM memories UNION ALL SELECT 1 FROM sessions",
            &[WRAP_ORDERED_COMPOUND],
        ),
        (
            "fold identifiers inside compound scalar subqueries",
            "SELECT (SELECT layer) FROM memories UNION ALL SELECT (SELECT project) FROM sessions ORDER BY (SELECT LAYER)",
            "SELECT (SELECT layer) FROM memories UNION ALL SELECT (SELECT project) FROM sessions ORDER BY (SELECT LAYER)",
            &[],
        ),
        (
            "keep compound ORDER BY aliases and valid ordinals",
            "SELECT lower(layer) AS normalized, project FROM memories UNION ALL SELECT lower(project), agent FROM sessions ORDER BY normalized, 2",
            "SELECT lower(layer) AS normalized, project FROM memories UNION ALL SELECT lower(project), agent FROM sessions ORDER BY normalized, 2",
            &[],
        ),
        (
            "rewrite the JSON arrow shorthand to json_extract",
            "SELECT id FROM memories WHERE metadata -> '$.project' = 'client-b' LIMIT 5",
            "SELECT id FROM memories WHERE json_extract(metadata, '$.project') = 'client-b' LIMIT 5",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a complete JSON arrow chain",
            "SELECT metadata -> '$.project' ->> '$.name' FROM memories",
            "SELECT json_extract(json_extract(metadata, '$.project'), '$.name') FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a grouped JSON operand",
            "SELECT (metadata) -> '$.project' FROM memories",
            "SELECT json_extract((metadata), '$.project') FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a grouped JSON path",
            "SELECT metadata -> ('$.project') = 'client-b' FROM memories",
            "SELECT json_extract(metadata, ('$.project')) = 'client-b' FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a JSON path after a comment",
            "SELECT metadata -> /* key */ '$.project' = 'client-b' FROM memories",
            "SELECT json_extract(metadata, '$.project') = 'client-b' FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a collated JSON path",
            "SELECT metadata -> '$.project' COLLATE NOCASE = 'client-b' FROM memories",
            "SELECT json_extract(metadata, '$.project' COLLATE NOCASE) = 'client-b' FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite nested transparent JSON path wrappers",
            "SELECT metadata -> +('$.project' COLLATE NOCASE) = 'client-b' FROM memories",
            "SELECT json_extract(metadata, +('$.project' COLLATE NOCASE)) = 'client-b' FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a parenthesized JSON chain atomically",
            "SELECT (metadata -> '$.project') ->> '$.name' FROM memories",
            "SELECT json_extract((json_extract(metadata, '$.project')), '$.name') FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite nested JSON arrows in a multi-argument call",
            "SELECT COALESCE(metadata -> '$.project', '{}') -> '$.name' = 'the maintainer' FROM memories",
            "SELECT json_extract(COALESCE(json_extract(metadata, '$.project'), '{}'), '$.name') = 'the maintainer' FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a JSON arrow after a CASE expression",
            "SELECT CASE WHEN metadata IS NULL THEN '{}' ELSE metadata END -> '$.project' FROM memories",
            "SELECT json_extract(CASE WHEN metadata IS NULL THEN '{}' ELSE metadata END, '$.project') FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a JSON arrow after multibyte text",
            "SELECT 'é', metadata -> '$.project' FROM memories",
            "SELECT 'é', json_extract(metadata, '$.project') FROM memories",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "rewrite a JSON arrow inside a scalar subquery",
            "SELECT (SELECT metadata -> '$.project' FROM memories LIMIT 1)",
            "SELECT (SELECT json_extract(metadata, '$.project') FROM memories LIMIT 1)",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "leave a JSON label operand unchanged",
            "SELECT metadata ->> 'project' FROM memories",
            "SELECT metadata ->> 'project' FROM memories",
            &[],
        ),
        (
            "leave a JSON index operand unchanged",
            "SELECT metadata -> 0 FROM memories",
            "SELECT metadata -> 0 FROM memories",
            &[],
        ),
        (
            "rewrite the JSON SQL-value arrow to json_extract",
            "SELECT id FROM memories WHERE metadata ->> '$.project' = 'client-b' LIMIT 5",
            "SELECT id FROM memories WHERE json_extract(metadata, '$.project') = 'client-b' LIMIT 5",
            &[PRESERVE_JSON_EXTRACT],
        ),
        (
            "leave an existing json_extract call alone",
            "SELECT id FROM memories WHERE json_extract(metadata, '$.project') = 'client-b' LIMIT 5",
            "SELECT id FROM memories WHERE json_extract(metadata, '$.project') = 'client-b' LIMIT 5",
            &[],
        ),
    ];

    for (name, raw, want_sql, want_repairs) in cases {
        let got = prepare(raw);
        assert_eq!(got.sql, *want_sql, "case {name}: SQL mismatch");
        let want: Vec<String> = want_repairs.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(got.repairs, want, "case {name}: repairs mismatch");
    }
}

#[test]
fn TestPrepareDoesNotInventTheMissingHalfOfATruncatedUnion() {
    let raw = "WITH results AS (\n  SELECT id, content AS text FROM memories\n  UNION ALL\n  SELECT id, agent_text FROM exchanges\n  UNION ALL\n  SELECT id, human_text FROM (";
    let got = prepare(raw);
    assert_eq!(got.sql, raw);
    assert!(got.repairs.is_empty());
}

#[test]
fn TestPrepareLeavesValidSQLAndSuspiciousMultipleBlocksAlone() {
    let long = format!(
        "SELECT {}id FROM memories LIMIT 10",
        "COALESCE(content, title, path, label, text), ".repeat(80)
    );
    let cases = [
        "SELECT id FROM memories ORDER BY id LIMIT 5",
        "SELECT * FROM (SELECT id FROM memories ORDER BY id LIMIT 5) AS recent UNION ALL SELECT * FROM (SELECT id FROM memories ORDER BY id LIMIT 5) AS older",
        "```sql\nSELECT id FROM memories\n```\n```sql\nDELETE FROM memories\n```",
        "Preface on the same line: SELECT id FROM memories LIMIT 5",
        "SELECT id FROM memories UNION SELECT id FROM exchanges UNION ALL SELECT id FROM sessions ORDER BY id",
        r#"SELECT rowid FROM memories_fts WHERE memories_fts MATCH '"alpha" AND ("beta" OR "gamma")'"#,
        r#"SELECT rowid FROM memories_fts WHERE memories_fts MATCH '"alpha" NOT ("beta" OR "gamma")'"#,
        long.as_str(),
    ];
    for raw in cases {
        let got = prepare(raw);
        assert_eq!(got.sql, raw.trim(), "SQL changed for {raw:?}");
        assert!(
            got.repairs.is_empty(),
            "unexpected repairs for {raw:?}: {:?}",
            got.repairs
        );
    }
}

#[test]
fn TestPrepareKeepsRepeatedUnionCoalesceBranches() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/port/fixtures/union_coalesce");
    let mut entries: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "sql"))
        .collect();
    entries.sort();
    assert_eq!(entries.len(), 5, "fixture count mismatch");
    let _gate = Gate::open().unwrap();
    for path in entries {
        let raw = fs::read_to_string(&path).unwrap();
        let stmt = raw.trim();
        let got = prepare(stmt);
        assert_eq!(got.sql, stmt, "Prepare cropped {}", path.display());
        assert!(
            got.repairs.is_empty(),
            "unexpected repairs on {}",
            path.display()
        );
        // Verify our SQL parser accepts the intact compound statement without syntax error.
        let parsed = crate::pg::sqlrepair::parser::parse_select(&got.sql);
        assert!(
            parsed.is_some(),
            "parser rejected intact UNION {}",
            path.display()
        );
    }
}
