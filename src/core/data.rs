//! Embedded La Roca v1 schema DDL, FTS5 search DDL, and layer registry
//! matching `la-roca/data/{schema.sql,search.sql,layers.yaml}` verbatim.

use std::collections::HashMap;

pub const SCHEMA_SQL: &str = r#"-- La Roca v1 schema.
--
-- Seven tables, no views. Database adoption compares structure, so an
-- "improvement" to the DDL turns a clean adoption into a migration.
--
-- Proposals, proposal_annotations, runs, run_logs, messages and layer_stats are
-- outside the v1 schema; existing databases retain those tables as orphans.

CREATE TABLE IF NOT EXISTS sessions (
  session_id    TEXT PRIMARY KEY,
  source_agent  TEXT DEFAULT 'claude-code',
  project       TEXT,
  started_at    TEXT,
  ended_at      TEXT,
  duration_minutes INTEGER,
  title         TEXT,
  metadata      TEXT DEFAULT '{}',
  source_surface TEXT,
  machine       TEXT
);

CREATE TABLE IF NOT EXISTS memories (
  id              INTEGER PRIMARY KEY AUTOINCREMENT,
  layer           TEXT NOT NULL,
  content         TEXT NOT NULL,
  metadata        TEXT DEFAULT '{}',
  origin          TEXT NOT NULL CHECK (origin IN ('human', 'agent', 'cron') OR origin GLOB 'plugin:?*'),
  source_agent    TEXT,
  source_model    TEXT,
  source_surface  TEXT,
  source_session  TEXT REFERENCES sessions(session_id),
  source_sequence INTEGER,
  project         TEXT,
  status          TEXT DEFAULT 'active' CHECK (status IN ('active', 'pending', 'resolved')),
  supersedes      INTEGER REFERENCES memories(id),
  created_at      TEXT DEFAULT (datetime('now'))
);

CREATE TABLE IF NOT EXISTS layers (
  name            TEXT PRIMARY KEY,
  description     TEXT NOT NULL,
  schema_file     TEXT NOT NULL,
  access_mode     TEXT DEFAULT 'read-write',
  ingest_allowed  INTEGER DEFAULT 1,
  is_coordination INTEGER DEFAULT 0,
  search_excluded INTEGER DEFAULT 0,
  alias_of        TEXT,
  added_by        TEXT DEFAULT 'kernel',
  deprecated      INTEGER DEFAULT 0,
  lifecycle       TEXT DEFAULT 'curated',
  capabilities    TEXT DEFAULT '{}',
  since_version   TEXT
);

-- The provenance columns say how one answer was produced: which model and
-- provider answered, what it spent, and what it cost. Every one of them is
-- nullable because they are filled from what the source itself recorded and
-- not every source records all of them; a NULL means "this source does not say",
-- never zero.
CREATE TABLE IF NOT EXISTS exchanges (
  id                    INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id            TEXT REFERENCES sessions(session_id),
  exchange_number       INTEGER,
  is_after_compaction   INTEGER DEFAULT 0,
  human_text            TEXT,
  agent_text            TEXT,
  human_timestamp       TEXT,
  agent_timestamp       TEXT,
  response_latency_ms   INTEGER,
  model                 TEXT,
  provider              TEXT,
  tokens_in             INTEGER,
  tokens_out            INTEGER,
  tokens_reasoning      INTEGER,
  cost_usd              REAL,
  machine               TEXT
);

CREATE TABLE IF NOT EXISTS tool_uses (
  id                    INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id            TEXT REFERENCES sessions(session_id),
  exchange_number       INTEGER,
  tool_name             TEXT,
  tool_params_summary   TEXT,
  had_error             INTEGER DEFAULT 0,
  error_message         TEXT,
  initiative_type       TEXT,
  machine               TEXT
);

CREATE TABLE IF NOT EXISTS thinking_blocks (
  id                    INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id            TEXT REFERENCES sessions(session_id),
  exchange_number       INTEGER,
  position_in_session   REAL,
  depth                 TEXT,
  caution_ratio         REAL,
  word_count            INTEGER,
  is_after_compaction   INTEGER DEFAULT 0,
  full_text             TEXT,
  machine               TEXT
);

-- Incremental ingest state
CREATE TABLE IF NOT EXISTS ingest_file_state (
  path           TEXT NOT NULL PRIMARY KEY,
  source_kind    TEXT NOT NULL,
  source_agent   TEXT,
  project        TEXT,
  fingerprint    TEXT,
  last_synced_at TEXT DEFAULT (datetime('now')),
  last_error     TEXT,
  metadata       TEXT DEFAULT '{}'
);

-- Query indexes
CREATE INDEX IF NOT EXISTS idx_memories_layer ON memories(layer);
CREATE INDEX IF NOT EXISTS idx_memories_status ON memories(status);
CREATE INDEX IF NOT EXISTS idx_memories_project ON memories(project);
CREATE INDEX IF NOT EXISTS idx_memories_origin ON memories(origin);
CREATE INDEX IF NOT EXISTS idx_exchanges_session ON exchanges(session_id);
CREATE INDEX IF NOT EXISTS idx_tool_uses_session ON tool_uses(session_id);
CREATE INDEX IF NOT EXISTS idx_thinking_session ON thinking_blocks(session_id);

-- Identity lookup for ingest. Payload equality, not identity alone, owns the
-- physical uniqueness law; same-identity divergent rows remain reportable.
CREATE INDEX IF NOT EXISTS idx_exchanges_identity
  ON exchanges(session_id, exchange_number);

CREATE INDEX IF NOT EXISTS idx_ingest_state_project ON ingest_file_state(project);
CREATE INDEX IF NOT EXISTS idx_ingest_state_source_agent ON ingest_file_state(source_agent);
"#;

pub const SEARCH_SQL: &str = r#"-- La Roca v1 search artefact: the FTS5 lexical index.

CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(
  content,
  content='memories',
  content_rowid='id',
  tokenize='unicode61 remove_diacritics 2'
);

CREATE VIRTUAL TABLE IF NOT EXISTS exchanges_fts USING fts5(
  human_text,
  agent_text,
  content='exchanges',
  content_rowid='id',
  tokenize='unicode61 remove_diacritics 2'
);

CREATE VIRTUAL TABLE IF NOT EXISTS thinking_fts USING fts5(
  full_text,
  content='thinking_blocks',
  content_rowid='id',
  tokenize='unicode61 remove_diacritics 2'
);

CREATE VIRTUAL TABLE IF NOT EXISTS sessions_fts USING fts5(
  title,
  project,
  content='sessions',
  tokenize='unicode61 remove_diacritics 2'
);

CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN
  INSERT INTO memories_fts(rowid, content) VALUES (new.id, new.content);
END;
CREATE TRIGGER IF NOT EXISTS memories_ad AFTER DELETE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, content) VALUES ('delete', old.id, old.content);
END;
CREATE TRIGGER IF NOT EXISTS memories_au AFTER UPDATE ON memories BEGIN
  INSERT INTO memories_fts(memories_fts, rowid, content) VALUES ('delete', old.id, old.content);
  INSERT INTO memories_fts(rowid, content) VALUES (new.id, new.content);
END;

CREATE TRIGGER IF NOT EXISTS exchanges_ai AFTER INSERT ON exchanges BEGIN
  INSERT INTO exchanges_fts(rowid, human_text, agent_text)
    VALUES (new.id, new.human_text, new.agent_text);
END;
CREATE TRIGGER IF NOT EXISTS exchanges_ad AFTER DELETE ON exchanges BEGIN
  INSERT INTO exchanges_fts(exchanges_fts, rowid, human_text, agent_text)
    VALUES ('delete', old.id, old.human_text, old.agent_text);
END;
CREATE TRIGGER IF NOT EXISTS exchanges_au AFTER UPDATE ON exchanges BEGIN
  INSERT INTO exchanges_fts(exchanges_fts, rowid, human_text, agent_text)
    VALUES ('delete', old.id, old.human_text, old.agent_text);
  INSERT INTO exchanges_fts(rowid, human_text, agent_text)
    VALUES (new.id, new.human_text, new.agent_text);
END;

CREATE TRIGGER IF NOT EXISTS thinking_ai AFTER INSERT ON thinking_blocks BEGIN
  INSERT INTO thinking_fts(rowid, full_text) VALUES (new.id, new.full_text);
END;
CREATE TRIGGER IF NOT EXISTS thinking_ad AFTER DELETE ON thinking_blocks BEGIN
  INSERT INTO thinking_fts(thinking_fts, rowid, full_text) VALUES ('delete', old.id, old.full_text);
END;
CREATE TRIGGER IF NOT EXISTS thinking_au AFTER UPDATE ON thinking_blocks BEGIN
  INSERT INTO thinking_fts(thinking_fts, rowid, full_text) VALUES ('delete', old.id, old.full_text);
  INSERT INTO thinking_fts(rowid, full_text) VALUES (new.id, new.full_text);
END;

CREATE TRIGGER IF NOT EXISTS sessions_ai AFTER INSERT ON sessions BEGIN
  INSERT INTO sessions_fts(rowid, title, project) VALUES (new.rowid, new.title, new.project);
END;
CREATE TRIGGER IF NOT EXISTS sessions_ad AFTER DELETE ON sessions BEGIN
  INSERT INTO sessions_fts(sessions_fts, rowid, title, project)
    VALUES ('delete', old.rowid, old.title, old.project);
END;
CREATE TRIGGER IF NOT EXISTS sessions_au AFTER UPDATE ON sessions BEGIN
  INSERT INTO sessions_fts(sessions_fts, rowid, title, project)
    VALUES ('delete', old.rowid, old.title, old.project);
  INSERT INTO sessions_fts(rowid, title, project) VALUES (new.rowid, new.title, new.project);
END;

CREATE TABLE IF NOT EXISTS search_state (
  key        TEXT PRIMARY KEY,
  value      TEXT NOT NULL,
  updated_at TEXT DEFAULT (datetime('now'))
);
"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layer {
    pub name: &'static str,
    pub description: &'static str,
    pub ingest_allowed: bool,
    pub is_coordination: bool,
    pub search_excluded: bool,
    pub alias_of: &'static str,
    pub deprecated: bool,
    pub added_by: &'static str,
    pub lifecycle: &'static str,
    pub since_version: &'static str,
}

#[derive(Debug, Clone)]
pub struct LayerRegistry {
    pub version: i32,
    pub layers: Vec<Layer>,
}

impl LayerRegistry {
    pub fn load() -> Self {
        Self {
            version: 1,
            layers: vec![
                Layer {
                    name: "user",
                    description: "User profile, preferences, background, and stable personal context.",
                    ingest_allowed: true,
                    is_coordination: false,
                    search_excluded: false,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "curated",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "feedback",
                    description: "Behavioral guidance and corrections for agents.",
                    ingest_allowed: true,
                    is_coordination: false,
                    search_excluded: false,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "curated",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "project",
                    description: "Project purpose, status, decisions, and roadmap.",
                    ingest_allowed: true,
                    is_coordination: false,
                    search_excluded: false,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "curated",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "pattern",
                    description: "Replicable practice validated through real tool use, with parameters, environment, and provenance.",
                    ingest_allowed: true,
                    is_coordination: false,
                    search_excluded: false,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "curated",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "pill",
                    description: "Injectable condensed artifact derived from a pattern.",
                    ingest_allowed: true,
                    is_coordination: false,
                    search_excluded: false,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "injectable",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "discovery",
                    description: "Important discoveries, gotchas, and things learned the hard way.",
                    ingest_allowed: true,
                    is_coordination: false,
                    search_excluded: false,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "curated",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "handoff",
                    description: "Session continuity context for future agents.",
                    ingest_allowed: true,
                    is_coordination: true,
                    search_excluded: false,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "coordination",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "handoff-retirement",
                    description: "Internal markers that retire branched handoff heads.",
                    ingest_allowed: false,
                    is_coordination: false,
                    search_excluded: true,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "internal",
                    since_version: "1.87.3",
                },
                Layer {
                    name: "handover",
                    description: "Accepted on ingest; normalized to handoff before write.",
                    ingest_allowed: true,
                    is_coordination: true,
                    search_excluded: false,
                    alias_of: "handoff",
                    deprecated: true,
                    added_by: "kernel",
                    lifecycle: "alias",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "question",
                    description: "Private messages and questions between humans and agents.",
                    ingest_allowed: true,
                    is_coordination: true,
                    search_excluded: true,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "inbox",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "review",
                    description: "Code review requests, review findings, and review responses.",
                    ingest_allowed: true,
                    is_coordination: true,
                    search_excluded: true,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "review",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "issue",
                    description: "Bugs, broken state, operational debt, and actionable problems.",
                    ingest_allowed: true,
                    is_coordination: true,
                    search_excluded: true,
                    alias_of: "",
                    deprecated: false,
                    added_by: "kernel",
                    lifecycle: "issue",
                    since_version: "0.1.0",
                },
                Layer {
                    name: "protocol",
                    description: "Accepted on ingest; normalized to pattern before write.",
                    ingest_allowed: true,
                    is_coordination: false,
                    search_excluded: false,
                    alias_of: "pattern",
                    deprecated: true,
                    added_by: "kernel",
                    lifecycle: "alias",
                    since_version: "0.1.0",
                },
            ],
        }
    }

    pub fn resolve(&self, name: &str, fallback: &str) -> String {
        if let Some(resolved) = self.resolve_one(name) {
            return resolved.to_string();
        }
        if let Some(resolved) = self.resolve_one(fallback) {
            return resolved.to_string();
        }
        fallback.to_string()
    }

    fn resolve_one(&self, name: &str) -> Option<&'static str> {
        if name.is_empty() {
            return None;
        }
        let by_name: HashMap<&'static str, &Layer> =
            self.layers.iter().map(|l| (l.name, l)).collect();
        let mut current = *by_name.get(name)?;
        if !current.ingest_allowed {
            return None;
        }
        for _ in 0..self.layers.len() {
            if current.alias_of.is_empty() {
                return Some(current.name);
            }
            match by_name.get(current.alias_of) {
                Some(next) => current = *next,
                None => return Some(current.name),
            }
        }
        Some(current.name)
    }

    pub fn coordination(&self) -> Vec<String> {
        self.layers
            .iter()
            .filter(|l| l.is_coordination)
            .map(|l| l.name.to_string())
            .collect()
    }

    pub fn search_excluded(&self) -> Vec<String> {
        self.layers
            .iter()
            .filter(|l| l.search_excluded)
            .map(|l| l.name.to_string())
            .collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.layers.iter().map(|l| l.name.to_string()).collect()
    }
}
