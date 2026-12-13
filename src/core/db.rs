//! Core database, schema adoption, lexical search, plugin routing, and
//! shared service result types matching `la-roca/internal/provider/service`,
//! `internal/store`, and `internal/distribution/cli/playground.go` byte-for-byte.

use std::collections::{BTreeMap, HashSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

use super::config::{
    self, ConfigFile, ENV_CONFIG, ENV_DB_PATH, ENV_READ_ONLY, LAYOUT_CUTOVER,
    LAYOUT_LEGACY_SERVING, LAYOUT_SHADOW_EQUAL, Paths, ResolveInput,
};
use super::data::{LayerRegistry, SCHEMA_SQL, SEARCH_SQL};
use super::plugin::{
    self, ATTACHMENT_ON_DEMAND, ATTACHMENT_RESIDENT, Descriptor, MAX_ATTACHED, PROVENANCE_COLUMN,
    PluginDatabase,
};
use super::query::{self, METHOD_FTS, METHOD_LIKE, Plan, Schema as QuerySchema};
use super::sqlgate::{self, Gate, GateSchema, GateTable, quote_identifier};
use crate::interpretation::go_sprint_value;

pub const DEFAULT_MAX_CHARS: usize = 500;
pub const DEFAULT_QUERY_TIMEOUT: Duration = Duration::from_secs(5);
const BUSY_TIMEOUT_MS: i64 = 15_000;

pub const PATH_LLM: &str = "model";
pub const PATH_KEYWORD: &str = "keyword";
pub const PATH_UNRESOLVED: &str = "unresolved";
pub const PATH_REFUSED: &str = "refused";
pub const PATH_ASK: &str = "ask";

pub const MATCH_FOUND: &str = "found";
pub const MATCH_EMPTY: &str = "empty";
const NO_MATCHES: &str = "no matches in memory for that search";

pub const RETRY_GATE_REJECTION: &str = "gate_rejection";
pub const RETRY_EXECUTION_ERROR: &str = "execution_error";

pub const DEGRADED_UNAVAILABLE: &str = "model_unavailable";
pub const DEGRADED_LLM_ERROR: &str = "model_error";
pub const DEGRADED_INVALID_SQL: &str = "invalid_sql";
pub const DEGRADED_EXECUTION: &str = "sql_execution_error";
pub const DEGRADED_TIMEOUT: &str = "sql_execution_timeout";

pub const SCOPE_ALL: &str = "all";
pub const SCOPE_CORE: &str = "core";

pub const ROCA_OPS_PLUGIN: &str = "roca-ops";
pub const ROCA_CORPUS_PLUGIN: &str = "roca-corpus";
pub const STORE_VERB: &str = "store";
pub const INGEST_VERB: &str = "ingest";

pub const SURFACE_CLI: &str = "cli";
pub const SURFACE_MCP: &str = "mcp";

const KEY_LEXICAL: &str = "lexical_index";
const KEY_TOKENIZER: &str = "lexical_tokenizer";
const TOKENIZER_GENERATION: &str = "unicode61-remove-diacritics-2";
const TOKENIZER_REBUILDING: &str = "rebuilding-unicode61-remove-diacritics-2";
const LEXICAL_TABLES: &[&str] = &[
    "memories_fts",
    "exchanges_fts",
    "thinking_fts",
    "sessions_fts",
];

pub type Row = BTreeMap<String, JsonValue>;

pub fn text_budget(max_chars: usize) -> usize {
    if max_chars == 0 {
        DEFAULT_MAX_CHARS
    } else {
        max_chars
    }
}

pub fn is_degraded_failure(mode: &str) -> bool {
    matches!(
        mode,
        DEGRADED_UNAVAILABLE
            | DEGRADED_LLM_ERROR
            | DEGRADED_INVALID_SQL
            | DEGRADED_EXECUTION
            | DEGRADED_TIMEOUT
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryPhase {
    Sql,
    Execution,
    Interpretation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchProvenance {
    pub search_method: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub degraded_from: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub degraded_reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerrainCount {
    pub value: String,
    pub count: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Terrain {
    pub row_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<TerrainCount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub date_clusters: Vec<TerrainCount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub co_occurring_terms: Vec<TerrainCount>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub negative_space: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bedrock {
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub project: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorProvider {
    pub provider: String,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueryDoctor {
    pub oversample: i64,
    pub expand_templates: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub templates: Vec<String>,
    pub rrf_k: i64,
    #[serde(serialize_with = "serialize_go_f64")]
    pub min_vector_score: f64,
    pub max_rare_terms: i64,
    pub parallel_legs: bool,
}

fn serialize_go_f64<S: serde::Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 1e15 {
        s.serialize_i64(*v as i64)
    } else {
        s.serialize_f64(*v)
    }
}

impl QueryDoctor {
    pub fn defaults() -> Self {
        Self {
            oversample: 10,
            expand_templates: true,
            templates: Vec::new(),
            rrf_k: 60,
            min_vector_score: 0.35,
            max_rare_terms: 5,
            parallel_legs: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DoctorReport {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_narration: String,
    pub version: String,
    pub source_sha: String,
    #[serde(skip)]
    pub db_path: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_path: String,
    pub config_exists: bool,
    pub memories: i64,
    pub bedrock: Option<Bedrock>,
    pub detected_agents: Option<Vec<String>>,
    pub detected_model_binaries: Option<Vec<String>>,
    pub missing_model_binaries: Option<Vec<String>>,
    pub factory_default: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub factory_default_provider: String,
    pub providers: Option<Vec<DoctorProvider>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub titular_provider: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub interpreters: Vec<DoctorProvider>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub interpret_provider: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explorers: Vec<DoctorProvider>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub explore_provider: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub model_disabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub layer_repairs: Vec<String>,
    pub prompt_path: String,
    pub prompt_exists: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capability_proposals: Vec<String>,
    pub query: QueryDoctor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resident: Option<JsonValue>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InitModel {
    pub ready: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub command_transport: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueryResult {
    pub question: String,
    pub path: String,
    #[serde(skip)]
    pub max_chars: usize,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sql: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<Row>,
    pub row_count: usize,
    #[serde(rename = "match", default, skip_serializing_if = "String::is_empty")]
    pub match_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<SearchProvenance>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub clarification_required: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub missing_slot: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_databases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unused_databases: Vec<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub widened: bool,
    #[serde(
        rename = "sql_provider",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub engine: String,
    #[serde(
        rename = "sql_model",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub model: String,
    #[serde(
        rename = "sql_provider_note",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub provider_note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub degraded: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub retried: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub retried_sql: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub retry_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model_sql: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub first_model_sql: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub retry_reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repaired: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub first_repaired: Vec<String>,
    #[serde(skip)]
    pub cleaned_sql: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queryplan: Option<Plan>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<crate::provider::Attempt>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(rename = "sql_provider_latency_ms")]
    pub llm_latency_ms: i64,
    pub sql_retry_provider_latency_ms: i64,
    pub sql_inference_ms: i64,
    pub sql_retry_inference_ms: i64,
    pub execution_ms: i64,
    pub interpretation_ms: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub interpretation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terrain: Option<Terrain>,
    #[serde(
        rename = "interpretation_provider",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub interpret_engine: String,
    #[serde(
        rename = "interpretation_model",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub interpret_model: String,
    #[serde(
        rename = "interpretation_provider_note",
        default,
        skip_serializing_if = "String::is_empty"
    )]
    pub interpret_note: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provider_error: String,
    pub latency_ms: i64,
    pub version: String,
    pub source_sha: String,
}

fn is_false(v: &bool) -> bool {
    !*v
}

impl QueryResult {
    pub fn found(&mut self, columns: Vec<String>, rows: Vec<Row>) {
        self.row_count = rows.len();
        self.columns = columns;
        self.rows = rows;
        self.match_state = if self.row_count == 0 {
            if self.message.is_empty() {
                self.message = NO_MATCHES.to_string();
            }
            MATCH_EMPTY.to_string()
        } else {
            MATCH_FOUND.to_string()
        };
    }

    pub fn found_search(&mut self, columns: Vec<String>, rows: Vec<Row>) {
        let deduped = dedup_rows(&self.question, &columns, rows);
        self.found(columns, deduped);
    }

    pub fn unresolved(&mut self, and_also: &str) {
        self.path = PATH_UNRESOLVED.to_string();
        self.match_state = MATCH_EMPTY.to_string();
        self.message = format!("I cannot answer this: there is no model to ask{and_also}");
    }
}

pub fn dedup_rows(question: &str, columns: &[String], rows: Vec<Row>) -> Vec<Row> {
    if !columns.iter().any(|c| c == "source") || !columns.iter().any(|c| c == "text") {
        return rows;
    }
    let mut seen = HashSet::with_capacity(rows.len());
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(JsonValue::String(text)) = row.get("text") else {
            continue;
        };
        if text.trim().is_empty() {
            continue;
        }
        let src = go_sprint_value(row.get("source").unwrap_or(&JsonValue::Null));
        let key = format!("{src}\0{text}");
        if seen.insert(key) {
            out.push(row);
        }
    }
    out.sort_by_key(|row| relevance_rank(question, row));
    out
}

fn relevance_rank(question: &str, row: &Row) -> i32 {
    let source = go_sprint_value(row.get("source").unwrap_or(&JsonValue::Null));
    let mut rank = if source == "memory" {
        0
    } else if source.contains("thinking") {
        20
    } else {
        10
    };
    let text = query::fold(&go_sprint_value(
        row.get("text").unwrap_or(&JsonValue::Null),
    ))
    .to_lowercase();
    let wanted = query::normalize(question);
    if !wanted.is_empty()
        && (text.contains(&format!("\"{wanted}\"")) || text.contains(&format!("“{wanted}”")))
    {
        rank += 1;
    }
    rank
}

pub type InterpStartHook = Box<dyn FnMut(bool, &QueryResult) + Send>;
pub type InterpDeltaHook = Box<dyn FnMut(&str) + Send>;
type SearchResultTuple = (
    Vec<String>,
    Vec<Row>,
    String,
    Option<SearchProvenance>,
    Vec<String>,
);

#[derive(Default)]
pub struct QueryRequest {
    pub question: String,
    pub layer: String,
    pub max_chars: usize,
    pub sql_only: bool,
    pub databases: Vec<String>,
    pub progress: Option<Box<dyn FnMut(QueryPhase) + Send>>,
    pub interpretation_start: Option<InterpStartHook>,
    pub interpretation_delta: Option<InterpDeltaHook>,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone, Default)]
pub struct ExecRequest {
    pub sql: String,
    pub max_chars: usize,
    pub timeout: Duration,
    pub timeout_set: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecResult {
    pub sql: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rows: Vec<Row>,
    pub row_count: usize,
    #[serde(skip)]
    pub max_chars: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub databases: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub omitted_databases: Vec<String>,
    pub latency_ms: i64,
    pub version: String,
    pub source_sha: String,
}

#[derive(Debug, Clone, Default)]
pub struct PluginRoute {
    pub include_core: bool,
    pub databases: Vec<PluginDatabase>,
    pub omitted: Vec<Descriptor>,
    pub warnings: Vec<String>,
}

impl PluginRoute {
    pub fn consulted(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.databases.len() + 1);
        if self.include_core {
            out.push(SCOPE_CORE.to_string());
        }
        for db in &self.databases {
            out.push(db.descriptor.source());
        }
        out
    }

    pub fn omitted_sources(&self) -> Vec<String> {
        self.omitted.iter().map(Descriptor::source).collect()
    }

    pub fn unused_names(&self, inventory: &PluginRoute) -> Vec<String> {
        let mut selected = HashSet::new();
        if self.include_core {
            selected.insert(SCOPE_CORE.to_string());
        }
        for db in &self.databases {
            selected.insert(scope_name(db).to_string());
        }
        attached_names(inventory.include_core, &inventory.databases)
            .into_iter()
            .filter(|name| !selected.contains(name))
            .collect()
    }

    pub fn can_widen(&self, inventory: &PluginRoute) -> bool {
        !self.unused_names(inventory).is_empty()
    }
}

pub fn parse_database_list(raw: &str) -> Result<Vec<String>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for part in raw.split(',') {
        let name = part.trim();
        if name.is_empty() {
            return Err("empty database name in --databases".to_string());
        }
        names.push(name.to_string());
    }
    if names.iter().any(|n| n == SCOPE_ALL) && names.len() != 1 {
        return Err(format!(
            "{SCOPE_ALL} cannot be combined with other database names"
        ));
    }
    Ok(names)
}

pub fn scope_name(database: &PluginDatabase) -> &str {
    if !database.descriptor.database_name.is_empty() {
        &database.descriptor.database_name
    } else {
        &database.descriptor.name
    }
}

fn attached_names(include_core: bool, databases: &[PluginDatabase]) -> Vec<String> {
    let mut names = Vec::with_capacity(databases.len() + 1);
    if include_core {
        names.push(SCOPE_CORE.to_string());
    }
    for db in databases {
        let name = scope_name(db);
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

fn matches_scope(database: &PluginDatabase, name: &str) -> bool {
    let n = name.trim();
    n == scope_name(database)
        || n == database.descriptor.name
        || n == database.descriptor.source()
        || n == database.descriptor.schema
}

pub fn question_route(names: &[String], inventory: &PluginRoute) -> Result<PluginRoute, String> {
    let mut route = resolve_scope(names, inventory)?;
    if names.is_empty() || (names.len() == 1 && names[0] == SCOPE_ALL) {
        return Ok(route);
    }
    let mut warnings = inventory.warnings.clone();
    warnings.extend(route.warnings);
    route.warnings = warnings;
    Ok(route)
}

fn resolve_scope(names: &[String], inventory: &PluginRoute) -> Result<PluginRoute, String> {
    if names.is_empty() || (names.len() == 1 && names[0] == SCOPE_ALL) {
        return Ok(inventory.clone());
    }
    let attached = attached_names(inventory.include_core, &inventory.databases);
    let mut route = PluginRoute::default();
    let mut unknown = Vec::new();
    for name in names {
        if name == SCOPE_CORE {
            route.include_core = true;
            continue;
        }
        let matched = inventory
            .databases
            .iter()
            .find(|db| matches_scope(db, name));
        let Some(matched) = matched else {
            unknown.push(name.clone());
            continue;
        };
        if !route
            .databases
            .iter()
            .any(|db| db.descriptor.schema == matched.descriptor.schema)
        {
            route.databases.push(matched.clone());
        }
    }
    if !unknown.is_empty() {
        return Err(format!(
            "unknown database {:?}; attached databases: {}",
            unknown.join(", "),
            attached.join(", ")
        ));
    }
    Ok(route)
}

// ---- Truncation & Excerpting ----

pub fn truncate(text: &str, budget: usize, term: &str) -> String {
    let (pos, end) = match_span(text, term);
    excerpt(text, budget, pos, end)
}

pub fn excerpt(text: &str, budget: usize, match_start: isize, match_end: isize) -> String {
    let budget = if budget == 0 {
        DEFAULT_MAX_CHARS
    } else {
        budget
    };
    let runes: Vec<char> = text.chars().collect();
    if runes.len() <= budget {
        return text.to_string();
    }
    if budget == 1 {
        return "…".to_string();
    }
    if budget < 4 {
        let mut s: String = runes[..budget - 1].iter().collect();
        s.push('…');
        return s;
    }
    if match_start < 0 || (match_end as usize) < budget {
        let mut s: String = runes[..budget - 1].iter().collect();
        s.push('…');
        return s;
    }

    let head = ((budget - 2) / 2).max(1);
    let mut suffix_budget = budget - head - 1;
    let mut start = match_start as usize;
    if start + suffix_budget >= runes.len() {
        start = head.max(runes.len().saturating_sub(suffix_budget));
    }
    if start <= head {
        let mut s: String = runes[..budget - 1].iter().collect();
        s.push('…');
        return s;
    }
    let tail = start + suffix_budget < runes.len();
    if tail {
        suffix_budget -= 1;
    }
    let mut out: String = runes[..head].iter().collect();
    out.push('…');
    out.extend(runes[start..start + suffix_budget].iter());
    if tail {
        out.push('…');
    }
    out
}

fn match_span(text: &str, term: &str) -> (isize, isize) {
    let (lower, positions) = lower_with_positions(text);
    for part in term.split('+') {
        if part.is_empty() {
            continue;
        }
        let folded = part.to_lowercase();
        if let Some(i) = lower.find(&folded) {
            let last = i + folded.len() - 1;
            return (positions[i] as isize, (positions[last] + 1) as isize);
        }
    }
    (-1, -1)
}

fn lower_with_positions(text: &str) -> (String, Vec<usize>) {
    let mut lower = String::with_capacity(text.len());
    let mut positions = Vec::with_capacity(text.len());
    for (pos, ch) in text.chars().enumerate() {
        let folded: String = ch.to_lowercase().collect();
        for _ in 0..folded.len() {
            positions.push(pos);
        }
        lower.push_str(&folded);
    }
    (lower, positions)
}

// ---- Core schema singleton & plugin schema composition ----

pub fn the_models_schema() -> &'static QuerySchema {
    static SCHEMA: OnceLock<QuerySchema> = OnceLock::new();
    SCHEMA.get_or_init(|| {
        let ddl = format!("{SCHEMA_SQL}\n{SEARCH_SQL}");
        query::read_schema(&ddl, &sqlgate::hidden_tables())
    })
}

pub fn schema_with_plugins(include_core: bool, databases: &[PluginDatabase]) -> QuerySchema {
    if !include_core {
        return plugin::compose(QuerySchema::default(), databases);
    }
    let mut base = the_models_schema().clone();
    if databases.is_empty() {
        return base;
    }
    for table in &mut base.tables {
        table.database = SCOPE_CORE.to_string();
    }
    plugin::compose(base, databases)
}

pub fn ensure_database_column(
    mut columns: Vec<String>,
    mut rows: Vec<Row>,
    database: &str,
) -> (Vec<String>, Vec<Row>) {
    let present = columns.iter().any(|c| c == PROVENANCE_COLUMN);
    if !present {
        columns.push(PROVENANCE_COLUMN.to_string());
    }
    let labels: Vec<&str> = database.split('+').collect();
    let mut allowed: HashSet<&str> = labels.iter().copied().collect();
    allowed.insert(database);
    for row in &mut rows {
        let value = go_sprint_value(row.get(PROVENANCE_COLUMN).unwrap_or(&JsonValue::Null));
        if labels.len() == 1 || !present || !allowed.contains(value.as_str()) {
            row.insert(PROVENANCE_COLUMN.to_string(), json!(database));
        }
    }
    (columns, rows)
}

static TABLE_SOURCE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:from|join)\b").unwrap());
static CLAUSE_BOUNDARY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:where|group|order|limit|offset|having|window|on|using|select|values|returning|union|intersect|except)\b").unwrap()
});

pub fn fallback_database(statement: &str, databases: &[PluginDatabase]) -> String {
    let descriptors: Vec<Descriptor> = databases.iter().map(|d| d.descriptor.clone()).collect();
    let referenced = plugin::referenced(statement, &descriptors);
    let mut labels = Vec::with_capacity(referenced.len() + 1);
    if references_core_table(statement) || referenced.is_empty() {
        labels.push(SCOPE_CORE.to_string());
    }
    for d in &referenced {
        labels.push(d.source());
    }
    labels.join("+")
}

fn references_core_table(statement: &str) -> bool {
    let normalized = statement
        .to_lowercase()
        .replace(['\n', '\r', '\t'], " ")
        .replace(['"', '`'], "")
        .replace('(', " ( ")
        .replace(')', " ) ");
    let core: HashSet<&str> = the_models_schema()
        .tables
        .iter()
        .map(|t| t.name.as_str())
        .collect();
    for clause in TABLE_SOURCE_RE.split(&normalized).skip(1) {
        let clause = match CLAUSE_BOUNDARY_RE.find(clause) {
            Some(m) => &clause[..m.start()],
            None => clause,
        };
        for reference in clause.split(',') {
            if let Some(first) = reference.split_whitespace().next() {
                let name = first.strip_prefix("main.").unwrap_or(first);
                if core.contains(name) {
                    return true;
                }
            }
        }
    }
    false
}

// ---- CoreService ----

#[derive(Debug, Clone)]
pub struct CoreOptions {
    pub db_path: String,
    pub backup_dir: String,
    pub data_dir: String,
    pub version: String,
    pub commit: String,
    pub query_timeout: Duration,
    pub query_timeout_set: bool,
    pub disable_missing_referent_ask: bool,
    pub plugin_dir: String,
    pub plugins_enabled: bool,
    pub roca_ops_enabled: bool,
    pub corpus_enabled: bool,
    pub read_only: bool,
    pub config_path: String,
    pub config_exists: bool,
    pub read_layout: String,
    pub query_doctor: QueryDoctor,
}

impl Default for CoreOptions {
    fn default() -> Self {
        Self {
            db_path: String::new(),
            backup_dir: String::new(),
            data_dir: String::new(),
            version: String::new(),
            commit: String::new(),
            query_timeout: Duration::ZERO,
            query_timeout_set: false,
            disable_missing_referent_ask: false,
            plugin_dir: String::new(),
            plugins_enabled: false,
            roca_ops_enabled: false,
            corpus_enabled: false,
            read_only: false,
            config_path: String::new(),
            config_exists: false,
            read_layout: LAYOUT_LEGACY_SERVING.to_string(),
            query_doctor: QueryDoctor::defaults(),
        }
    }
}

#[derive(Debug)]
pub enum ExecError {
    Timeout(String),
    Cancelled,
    Engine(String),
    Other(String),
}

impl ExecError {
    pub fn display_msg(&self) -> String {
        match self {
            ExecError::Timeout(s) => s.clone(),
            ExecError::Cancelled => "context canceled".to_string(),
            ExecError::Engine(s) => s.clone(),
            ExecError::Other(s) => s.clone(),
        }
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, ExecError::Timeout(_))
    }
}

pub struct CoreService {
    pub opts: CoreOptions,
    db_abs_path: String,
    read_layout: String,
    registry: LayerRegistry,
    schema_ok: Mutex<bool>,
    resident: Vec<PluginDatabase>,
    resident_omitted: Vec<Descriptor>,
    resident_warnings: Vec<String>,
    layer_set: Option<PluginDatabase>,
    gate: OnceLock<Result<Gate, String>>,
}

impl CoreService {
    pub fn open(mut opts: CoreOptions) -> Result<Self, String> {
        let registry = LayerRegistry::load();
        if opts.read_layout.is_empty() {
            opts.read_layout = LAYOUT_LEGACY_SERVING.to_string();
        }
        if opts.read_layout == LAYOUT_SHADOW_EQUAL {
            return Err("shadow-equal validation is retired; select legacy-serving or cutover in layout.serving (run roca migrate before cutover)".to_string());
        }
        if opts.read_layout != LAYOUT_LEGACY_SERVING && opts.read_layout != LAYOUT_CUTOVER {
            return Err(format!("unknown serving layout {:?}", opts.read_layout));
        }

        let db_abs_path = std::path::absolute(Path::new(&opts.db_path))
            .map_err(|e| format!("resolve the database path {:?}: {e}", opts.db_path))?
            .display()
            .to_string();

        if opts.read_layout != LAYOUT_CUTOVER {
            let conn = open_sqlite_connection(&db_abs_path, opts.read_only)?;
            drop(conn);
        }

        let mut svc = Self {
            read_layout: opts.read_layout.clone(),
            opts,
            db_abs_path,
            registry,
            schema_ok: Mutex::new(false),
            resident: Vec::new(),
            resident_omitted: Vec::new(),
            resident_warnings: Vec::new(),
            layer_set: None,
            gate: OnceLock::new(),
        };

        svc.open_residents()?;
        if svc.layer_set.is_some() && !svc.opts.read_only {
            svc.sync_layers()?;
        }
        if svc.read_layout == LAYOUT_CUTOVER {
            // Verify cutover hub has both ops and corpus residents
            let ops = database_for_verb(&svc.resident, STORE_VERB, ROCA_OPS_PLUGIN);
            let corpus = database_for_verb(&svc.resident, INGEST_VERB, ROCA_CORPUS_PLUGIN);
            if ops.is_none() || corpus.is_none() {
                return Err(format!(
                    "the federation hub requires resident {ROCA_OPS_PLUGIN} and {ROCA_CORPUS_PLUGIN} databases"
                ));
            }
            *svc.schema_ok.lock().unwrap() = true;
        }
        Ok(svc)
    }

    /// Resolves paths, loads `config.toml`, enforces database existence and read-only rules,
    /// and opens the service exactly like `la-roca/internal/distribution/cli.OpenForPlugin`.
    pub fn open_for_plugin(
        version: &str,
        commit: &str,
        db_path: &str,
        force_read_only: bool,
    ) -> Result<(Self, Paths, ConfigFile), String> {
        let home = std::env::var("HOME").unwrap_or_default();
        let paths = Paths::resolve(ResolveInput {
            flag: db_path.to_string(),
            env: std::env::var(ENV_DB_PATH).unwrap_or_default(),
            home: home.clone(),
            config_env: std::env::var(ENV_CONFIG).unwrap_or_default(),
        })?;
        let file = ConfigFile::load(&paths.config)?;
        if !Path::new(&paths.db).exists() && file.layout.serving != LAYOUT_CUTOVER {
            return Err(format!(
                "no Roca database exists at {}; run `roca init` before this command",
                paths.db
            ));
        }
        let read_only = force_read_only
            || config::read_only_env(&std::env::var(ENV_READ_ONLY).unwrap_or_default());
        if !read_only && let Some(parent) = Path::new(&paths.db).parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create the database directory: {e}"))?;
            #[cfg(unix)]
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        if file.layout.serving == LAYOUT_SHADOW_EQUAL {
            return Err("shadow-equal validation is retired; select legacy-serving or cutover in layout.serving (run roca migrate before cutover)".to_string());
        }
        let plugin_dir = if home.is_empty() {
            String::new()
        } else {
            Path::new(&home)
                .join(config::DIR_OWN)
                .join("plugins")
                .display()
                .to_string()
        };
        let ops_db = if plugin_dir.is_empty() {
            String::new()
        } else {
            Path::new(&plugin_dir)
                .join(ROCA_OPS_PLUGIN)
                .join("roca-ops.db")
                .display()
                .to_string()
        };
        let writer_fenced = if !ops_db.is_empty() && Path::new(&ops_db).exists() {
            plugin::memory_custody_writer_fenced(&ops_db)
                .map_err(|e| format!("inspect the DATA SPLIT writer fence: {e}"))?
        } else {
            false
        };
        let roca_ops_enabled =
            file.features.roca_ops || file.layout.serving != LAYOUT_LEGACY_SERVING || writer_fenced;

        let mut qd = QueryDoctor::defaults();
        qd.expand_templates = false;
        if file.query.oversample_set {
            qd.oversample = file.query.oversample;
        }
        if file.query.rrf_k_set {
            qd.rrf_k = file.query.rrf_k;
        }
        if file.query.min_vector_score_set {
            qd.min_vector_score = file.query.min_vector_score;
        }
        if file.query.max_rare_terms_set {
            qd.max_rare_terms = file.query.max_rare_terms;
        }
        if file.query.parallel_legs_set {
            qd.parallel_legs = file.query.parallel_legs;
        }
        if file.query.templates_set {
            qd.expand_templates = !file.query.templates_off;
            if !file.query.templates_off {
                qd.templates = file.query.templates.clone();
            }
        }

        let opts = CoreOptions {
            db_path: paths.db.clone(),
            backup_dir: paths.backups.clone(),
            data_dir: Path::new(&paths.db)
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            version: version.to_string(),
            commit: commit.to_string(),
            query_timeout: Duration::from_millis(file.query.timeout_ms.max(0) as u64),
            query_timeout_set: file.query.timeout_set,
            disable_missing_referent_ask: !file.features.ask_missing_referent,
            plugin_dir,
            plugins_enabled: file.features.plugins,
            roca_ops_enabled,
            corpus_enabled: true,
            read_only,
            config_path: paths.config.clone(),
            config_exists: file.exists,
            read_layout: file.layout.serving.clone(),
            query_doctor: qd,
        };
        let svc = Self::open(opts)?;
        Ok((svc, paths, file))
    }

    pub fn db_path(&self) -> &str {
        &self.db_abs_path
    }

    pub fn data_dir(&self) -> String {
        if !self.opts.data_dir.is_empty() {
            return self.opts.data_dir.clone();
        }
        Path::new(&self.db_abs_path)
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    }

    pub fn layer_registry(&self) -> &LayerRegistry {
        &self.registry
    }

    pub fn plugins_active(&self) -> bool {
        self.opts.plugins_enabled || self.opts.roca_ops_enabled || self.opts.corpus_enabled
    }

    pub fn the_gate(&self) -> Result<&Gate, String> {
        self.gate
            .get_or_init(Gate::open)
            .as_ref()
            .map_err(Clone::clone)
    }

    pub fn gate_for(
        &self,
        include_core: bool,
        databases: &[PluginDatabase],
    ) -> Result<GateRef<'_>, String> {
        if databases.is_empty() && include_core {
            return Ok(GateRef::Shared(self.the_gate()?));
        }
        let schemas: Vec<GateSchema> = databases
            .iter()
            .map(|db| GateSchema {
                name: db.descriptor.schema.clone(),
                tables: db
                    .tables
                    .iter()
                    .map(|t| GateTable {
                        name: t.name.clone(),
                        columns: t.columns.clone(),
                        fts5: t.fts5,
                    })
                    .collect(),
            })
            .collect();
        let gate = if include_core {
            Gate::open_with_schemas(&schemas)?
        } else {
            Gate::open_attached(&schemas)?
        };
        Ok(GateRef::Owned(gate))
    }

    pub fn ensure_schema(&self) -> Result<(), String> {
        let mut ok = self.schema_ok.lock().unwrap();
        if *ok {
            return Ok(());
        }
        if self.opts.read_only {
            let conn = open_sqlite_connection(&self.db_abs_path, true)?;
            let verdict = inspect_schema_readonly(&conn)?;
            if let Err(reason) = verdict {
                return Err(format!(
                    "the database schema requires adoption, but La Roca is in read-only mode: {reason}"
                ));
            }
        } else {
            let conn = open_sqlite_connection(&self.db_abs_path, false)?;
            adopt_schema(&conn)?;
            ensure_tokenizer(&conn)?;
            drop(conn);
            self.sync_layers()?;
        }
        *ok = true;
        Ok(())
    }

    /// Initializes the database schema, FTS lexical index, and layer registry
    /// (for tests & direct library callers).
    pub fn init_db(&self) -> Result<(), String> {
        if self.opts.read_only {
            return Err("La Roca is in read-only mode: this operation writes".to_string());
        }
        self.ensure_schema()
    }

    /// Direct writable SQLite helper (primarily for tests & seeding).
    pub fn open_writable_connection(&self) -> Result<Connection, String> {
        open_sqlite_connection(&self.db_abs_path, false)
    }

    fn open_residents(&mut self) -> Result<(), String> {
        if !self.plugins_active() && self.opts.plugin_dir.is_empty() {
            return Ok(());
        }
        let (descriptors, warnings) = plugin::discover(&self.opts.plugin_dir);
        let cutover = self.read_layout == LAYOUT_CUTOVER;
        let mut stable_layers: Option<PluginDatabase> = None;
        if !self.opts.roca_ops_enabled {
            stable_layers = stable_layer_database(&descriptors)?;
            if let Some(sl) = stable_layers.take() {
                stable_layers = Some(sl.for_serving_layout(cutover));
            }
        }

        let mut candidates = Vec::new();
        if self.opts.roca_ops_enabled {
            for d in &descriptors {
                if owns_verb(d, STORE_VERB, ROCA_OPS_PLUGIN)
                    && d.semantic.attachment == ATTACHMENT_RESIDENT
                {
                    candidates.push(d.clone());
                }
            }
        }
        if self.opts.corpus_enabled {
            for d in &descriptors {
                if owns_verb(d, INGEST_VERB, ROCA_CORPUS_PLUGIN)
                    && d.semantic.attachment == ATTACHMENT_RESIDENT
                {
                    candidates.push(d.clone());
                }
            }
        }
        if self.opts.plugins_enabled {
            for d in &descriptors {
                if !self_gated(&d.name)
                    && !owns_verb(d, INGEST_VERB, ROCA_CORPUS_PLUGIN)
                    && d.semantic.attachment == ATTACHMENT_RESIDENT
                {
                    candidates.push(d.clone());
                }
            }
        }

        let mut limit = MAX_ATTACHED;
        if stable_layers.is_some() {
            limit = limit.saturating_sub(1);
        }
        let mut route = validate_plugin_route_limit(&candidates, &[], limit);
        for db in &mut route.databases {
            *db = db.clone().for_serving_layout(cutover);
        }
        self.resident = route.databases;
        self.resident_omitted = route.omitted;
        self.resident_warnings = route.warnings;

        let mut ops_db: Option<PluginDatabase> = None;
        if self.opts.roca_ops_enabled {
            ops_db = database_for_verb(&self.resident, STORE_VERB, ROCA_OPS_PLUGIN).cloned();
            if ops_db.is_none() {
                let mut parts = warnings.clone();
                parts.extend(self.resident_warnings.clone());
                let reason = if parts.is_empty() {
                    "the bundled plugin is not installed or is not declared resident".to_string()
                } else {
                    parts.join("; ")
                };
                return Err(format!(
                    "features.roca_ops is enabled but {ROCA_OPS_PLUGIN} is unavailable: {reason}"
                ));
            }
        }
        self.layer_set = ops_db.or(stable_layers);

        if self.opts.corpus_enabled {
            let corpus_db = database_for_verb(&self.resident, INGEST_VERB, ROCA_CORPUS_PLUGIN);
            if corpus_db.is_none() {
                let mut parts = warnings;
                parts.extend(self.resident_warnings.clone());
                let reason = if parts.is_empty() {
                    "the bundled plugin is not installed or is not declared resident".to_string()
                } else {
                    parts.join("; ")
                };
                if self.opts.read_only {
                    self.resident_warnings.push(format!(
                        "the bundled {ROCA_CORPUS_PLUGIN} plugin that owns {INGEST_VERB} is unavailable: {reason}; the answer covers core only"
                    ));
                    return Ok(());
                }
                return Err(format!(
                    "the bundled {ROCA_CORPUS_PLUGIN} plugin that owns {INGEST_VERB} is unavailable: {reason}"
                ));
            }
        }
        Ok(())
    }

    fn layer_registry_attachment_cost(&self) -> usize {
        let Some(ls) = &self.layer_set else {
            return 0;
        };
        if self
            .resident
            .iter()
            .any(|db| db.descriptor.schema == ls.descriptor.schema)
        {
            0
        } else {
            1
        }
    }

    fn sync_layers(&self) -> Result<(), String> {
        let path = if let Some(ls) = &self.layer_set {
            ls.descriptor.database.as_str()
        } else {
            self.db_abs_path.as_str()
        };
        let conn = open_sqlite_connection(path, false)?;
        let tx = conn
            .unchecked_transaction()
            .map_err(|e| format!("open a write transaction: {e}"))?;
        for layer in &self.registry.layers {
            let alias: Option<&str> = if layer.alias_of.is_empty() {
                None
            } else {
                Some(layer.alias_of)
            };
            tx.execute(
                "INSERT INTO layers (name, description, schema_file, is_coordination, \
                 search_excluded, alias_of, added_by, deprecated, lifecycle, since_version, \
                 ingest_allowed) \
                 VALUES (?1, ?2, '', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
                 ON CONFLICT(name) DO UPDATE SET \
                   description = excluded.description, \
                   is_coordination = excluded.is_coordination, \
                   search_excluded = excluded.search_excluded, \
                   alias_of = excluded.alias_of, \
                   deprecated = excluded.deprecated, \
                   lifecycle = excluded.lifecycle, \
                   since_version = excluded.since_version, \
                   ingest_allowed = excluded.ingest_allowed \
                 WHERE description IS NOT excluded.description \
                    OR is_coordination IS NOT excluded.is_coordination \
                    OR search_excluded IS NOT excluded.search_excluded \
                    OR alias_of IS NOT excluded.alias_of \
                    OR deprecated IS NOT excluded.deprecated \
                    OR lifecycle IS NOT excluded.lifecycle \
                    OR since_version IS NOT excluded.since_version \
                    OR ingest_allowed IS NOT excluded.ingest_allowed",
                params![
                    layer.name,
                    layer.description,
                    layer.is_coordination as i32,
                    layer.search_excluded as i32,
                    alias,
                    layer.added_by,
                    layer.deprecated as i32,
                    layer.lifecycle,
                    layer.since_version,
                    layer.ingest_allowed as i32,
                ],
            )
            .map_err(|e| format!("sync layer {:?}: {e}", layer.name))?;
        }
        tx.commit()
            .map_err(|e| format!("commit a write transaction: {e}"))?;
        Ok(())
    }

    pub fn inventory_route(&self) -> PluginRoute {
        if !self.plugins_active() {
            return PluginRoute {
                include_core: true,
                ..Default::default()
            };
        }
        let mut route = PluginRoute {
            include_core: true,
            databases: self.resident.clone(),
            omitted: self.resident_omitted.clone(),
            warnings: self.resident_warnings.clone(),
        };
        if !self.opts.plugins_enabled {
            return route;
        }
        let (candidates, warnings) = plugin::discover(&self.opts.plugin_dir);
        route.warnings.extend(warnings);
        let on_demand = self.on_demand(&candidates);
        let limit = MAX_ATTACHED
            .saturating_sub(route.databases.len())
            .saturating_sub(self.layer_registry_attachment_cost());
        let extra = validate_plugin_route_limit(&on_demand, &[], limit);
        route.databases.extend(extra.databases);
        route.omitted.extend(extra.omitted);
        route.warnings.extend(extra.warnings);
        route
    }

    fn on_demand(&self, candidates: &[Descriptor]) -> Vec<Descriptor> {
        candidates
            .iter()
            .filter(|c| {
                c.semantic.attachment == ATTACHMENT_ON_DEMAND
                    && !self_gated(&c.name)
                    && self.opts.plugins_enabled
            })
            .cloned()
            .collect()
    }

    fn open_query_connection(
        &self,
        extra_databases: &[PluginDatabase],
        with_hub_search: bool,
    ) -> Result<Connection, String> {
        let conn = if self.read_layout == LAYOUT_CUTOVER {
            let conn = Connection::open_in_memory()
                .map_err(|e| format!("open in-memory plugin hub: {e}"))?;
            plugin::attach(&conn, &self.resident)?;
            let ops = database_for_verb(&self.resident, STORE_VERB, ROCA_OPS_PLUGIN)
                .ok_or_else(|| "roca-ops missing in cutover hub".to_string())?;
            let corpus = database_for_verb(&self.resident, INGEST_VERB, ROCA_CORPUS_PLUGIN)
                .ok_or_else(|| "roca-corpus missing in cutover hub".to_string())?;
            install_hub_compatibility(&conn, &ops.descriptor.schema, &corpus.descriptor.schema)?;
            if with_hub_search {
                install_hub_search_views(&conn, &ops.descriptor.schema, &corpus.descriptor.schema)?;
            }
            conn.execute_batch("PRAGMA query_only = ON")
                .map_err(|e| format!("make the federation hub read-only: {e}"))?;
            conn
        } else {
            let conn = open_sqlite_connection(&self.db_abs_path, true)?;
            plugin::attach(&conn, &self.resident)?;
            if self.layer_registry_attachment_cost() != 0
                && let Some(ls) = &self.layer_set
            {
                plugin::attach(&conn, std::slice::from_ref(ls))?;
            }
            if let Some(ls) = &self.layer_set {
                expose_layer_registry(&conn, &ls.descriptor.schema)?;
            }
            conn
        };

        let on_demand: Vec<PluginDatabase> = extra_databases
            .iter()
            .filter(|db| db.descriptor.semantic.attachment != ATTACHMENT_RESIDENT)
            .cloned()
            .collect();
        if !on_demand.is_empty() {
            plugin::attach(&conn, &on_demand)?;
        }
        Ok(conn)
    }

    fn query_execution_budget(&self) -> Duration {
        if !self.opts.query_timeout.is_zero() {
            self.opts.query_timeout
        } else {
            DEFAULT_QUERY_TIMEOUT
        }
    }

    pub fn execute_with_plugins(
        &self,
        statement: &str,
        term: &str,
        max_chars: usize,
        databases: &[PluginDatabase],
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<(Vec<String>, Vec<Row>), ExecError> {
        let timeout = self.query_execution_budget();
        self.execute_with_timeout(
            statement, term, max_chars, databases, timeout, cancel, false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_with_timeout(
        &self,
        statement: &str,
        term: &str,
        max_chars: usize,
        databases: &[PluginDatabase],
        timeout: Duration,
        cancel: Option<&Arc<AtomicBool>>,
        with_hub_search: bool,
    ) -> Result<(Vec<String>, Vec<Row>), ExecError> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(ExecError::Cancelled);
        }
        let conn = self
            .open_query_connection(databases, with_hub_search)
            .map_err(ExecError::Other)?;
        let started = Instant::now();
        let cancel_clone = cancel.cloned();
        let timed_out = Arc::new(AtomicBool::new(false));
        let timed_out_cb = Arc::clone(&timed_out);
        conn.progress_handler(
            100,
            Some(move || {
                if cancel_clone
                    .as_ref()
                    .is_some_and(|c| c.load(Ordering::Relaxed))
                {
                    return true;
                }
                if started.elapsed() >= timeout {
                    timed_out_cb.store(true, Ordering::Relaxed);
                    return true;
                }
                false
            }),
        )
        .map_err(|e| ExecError::Other(e.to_string()))?;

        let map_err = |e: rusqlite::Error| -> ExecError {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return ExecError::Cancelled;
            }
            if timed_out.load(Ordering::Relaxed)
                || matches!(
                    e,
                    rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error {
                            code: rusqlite::ErrorCode::OperationInterrupted,
                            ..
                        },
                        _
                    )
                )
            {
                return ExecError::Timeout(format!(
                    "the validated SQL exceeded the time limit after {}",
                    format_go_duration(timeout)
                ));
            }
            ExecError::Engine(format_sqlite_error(&e))
        };

        let mut stmt = conn.prepare(statement).map_err(map_err)?;
        let mut columns: Vec<String> = stmt
            .column_names()
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let mut rows_cursor = stmt.query([]).map_err(map_err)?;
        let mut rows = Vec::new();
        while let Some(row) = rows_cursor.next().map_err(map_err)? {
            let mut map = Row::new();
            for (i, col) in columns.iter().enumerate() {
                let val_ref = row.get_ref(i).map_err(map_err)?;
                let val = match val_ref {
                    ValueRef::Null => JsonValue::Null,
                    ValueRef::Integer(n) => json!(n),
                    ValueRef::Real(f) => serde_json::Number::from_f64(f)
                        .map(JsonValue::Number)
                        .unwrap_or(JsonValue::Null),
                    ValueRef::Text(b) => {
                        let s = String::from_utf8_lossy(b);
                        json!(truncate(&s, max_chars, term))
                    }
                    ValueRef::Blob(b) => {
                        let s = String::from_utf8_lossy(b);
                        json!(truncate(&s, max_chars, term))
                    }
                };
                map.insert(col.clone(), val);
            }
            rows.push(map);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(ExecError::Cancelled);
        }
        if timed_out.load(Ordering::Relaxed) {
            return Err(ExecError::Timeout(format!(
                "the validated SQL exceeded the time limit after {}",
                format_go_duration(timeout)
            )));
        }
        if !databases.is_empty() {
            let db_label = fallback_database(statement, databases);
            (columns, rows) = ensure_database_column(columns, rows, &db_label);
        }
        Ok((columns, rows))
    }

    pub fn search_by_term(
        &self,
        plan: &Plan,
        method: &str,
        max_chars: usize,
        match_any: bool,
        route: &PluginRoute,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<SearchResultTuple, String> {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("context canceled".to_string());
        }
        let limit = if plan.limit == 0 { 10 } else { plan.limit };
        if !route.include_core {
            let dbs = bundled_search_databases(route);
            if dbs.is_empty() {
                return Ok((Vec::new(), Vec::new(), String::new(), None, Vec::new()));
            }
            let (mut rows, stmt, warnings) =
                self.resident_memory_rows(plan, max_chars, match_any, limit, &dbs, "", cancel)?;
            let mut columns = vec![
                "source".into(),
                "id".into(),
                "author".into(),
                "text".into(),
                "created_at".into(),
            ];
            if !rows.is_empty() {
                let db_label = fallback_database(&stmt, &dbs);
                (columns, rows) = ensure_database_column(columns, rows, &db_label);
            }
            return Ok((columns, rows, stmt, None, warnings));
        }

        let requested_method = if method.is_empty() {
            METHOD_FTS
        } else {
            method
        };
        if requested_method != METHOD_FTS && requested_method != METHOD_LIKE {
            return Err(format!(
                "there is no search method {requested_method:?}: it is {METHOD_FTS} or {METHOD_LIKE}"
            ));
        }

        let mut provenance = SearchProvenance {
            search_method: requested_method.to_string(),
            degraded_from: String::new(),
            degraded_reason: String::new(),
        };

        let gate = self.the_gate()?;
        let excluded = self.registry.search_excluded();
        let sql_lexical = if requested_method != METHOD_LIKE {
            if match_any {
                query::render_sql_fts_any(plan, &excluded, limit)?
            } else {
                query::render_sql_fts(plan, &excluded, limit)?
            }
        } else {
            String::new()
        };

        if provenance.search_method == METHOD_FTS {
            let has_index = self.has_lexical_index()?;
            if !has_index {
                provenance.degraded_from = METHOD_FTS.to_string();
                provenance.degraded_reason =
                    "the database has no lexical index yet: it needs indexing".to_string();
                provenance.search_method = METHOD_LIKE.to_string();
            }
        }

        if provenance.search_method == METHOD_LIKE {
            let like = query::render_sql_like(plan, &excluded)?;
            let validated = gate.validate(&like)?;
            let (columns, rows) = self
                .execute_with_plugins(&validated, &plan.term, max_chars, &[], cancel)
                .map_err(|e| e.display_msg())?;
            return self.with_resident_memory_search(
                plan,
                max_chars,
                false,
                limit,
                columns,
                rows,
                validated,
                Some(provenance),
                route,
                cancel,
            );
        }

        let validated = gate
            .validate(&sql_lexical)
            .map_err(|e| format!("the gate rejects the lexical search: {e}"))?;
        let conn = self.open_query_connection(&[], true)?;
        if let Some(cancel_flag) = cancel.cloned() {
            conn.progress_handler(100, Some(move || cancel_flag.load(Ordering::Relaxed)))
                .map_err(|e| format!("run the lexical search: {e}"))?;
        }
        let mut stmt = conn
            .prepare(&validated)
            .map_err(|e| format!("run the lexical search: {e}"))?;
        let mut cursor = stmt
            .query([])
            .map_err(|e| format!("run the lexical search: {e}"))?;
        let mut rows = Vec::new();
        while rows.len() < limit {
            let Some(r) = cursor
                .next()
                .map_err(|e| format!("run the lexical search: {e}"))?
            else {
                break;
            };
            let source: String = r.get(0).map_err(|e| e.to_string())?;
            let id: i64 = r.get(1).map_err(|e| e.to_string())?;
            let author: Option<String> = r.get(2).map_err(|e| e.to_string())?;
            let text: Option<String> = r.get(3).map_err(|e| e.to_string())?;
            let date: Option<String> = r.get(4).map_err(|e| e.to_string())?;
            let Some(text) = text else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            let mut map = Row::new();
            map.insert("source".into(), json!(source));
            map.insert("id".into(), json!(id));
            map.insert(
                "author".into(),
                author.map(|a| json!(a)).unwrap_or(JsonValue::Null),
            );
            map.insert("text".into(), json!(truncate(&text, max_chars, &plan.term)));
            map.insert(
                "created_at".into(),
                date.map(|d| json!(d)).unwrap_or(JsonValue::Null),
            );
            rows.push(map);
        }
        let columns = vec![
            "source".into(),
            "id".into(),
            "author".into(),
            "text".into(),
            "created_at".into(),
        ];
        self.with_resident_memory_search(
            plan,
            max_chars,
            match_any,
            limit,
            columns,
            rows,
            sql_lexical,
            Some(provenance),
            route,
            cancel,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_resident_memory_search(
        &self,
        plan: &Plan,
        max_chars: usize,
        match_any: bool,
        limit: usize,
        mut columns: Vec<String>,
        mut rows: Vec<Row>,
        stmt: String,
        provenance: Option<SearchProvenance>,
        route: &PluginRoute,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<SearchResultTuple, String> {
        let dbs = bundled_search_databases(route);
        if dbs.is_empty() {
            return Ok((columns, rows, stmt, provenance, Vec::new()));
        }
        if route.include_core {
            (columns, rows) = ensure_database_column(columns, rows, SCOPE_CORE);
        }
        let Ok((resident_rows, declared, warnings)) =
            self.resident_memory_rows(plan, max_chars, match_any, limit, &dbs, &stmt, cancel)
        else {
            return Ok((columns, rows, stmt, provenance, Vec::new()));
        };
        if resident_rows.is_empty() {
            return Ok((columns, rows, stmt, provenance, warnings));
        }
        rows.extend(resident_rows);
        rows = dedup_rows(&plan.term.replace('+', " "), &columns, rows);
        rows = limit_merged_search_rows(rows, limit);
        Ok((columns, rows, declared, provenance, warnings))
    }

    #[allow(clippy::too_many_arguments)]
    fn resident_memory_rows(
        &self,
        plan: &Plan,
        max_chars: usize,
        match_any: bool,
        limit: usize,
        databases: &[PluginDatabase],
        core: &str,
        cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<(Vec<Row>, String, Vec<String>), String> {
        let gate = self.gate_for(!core.is_empty(), databases)?;
        let mut statements = Vec::new();
        if !core.is_empty() {
            statements.push(core.to_string());
        }
        let mut rows = Vec::new();
        let mut warnings = Vec::new();
        let excluded = self.registry.search_excluded();
        for db in databases {
            let rendered = match db.descriptor.name.as_str() {
                ROCA_OPS_PLUGIN => query::render_sql_attached_memory_like(
                    plan,
                    &excluded,
                    &db.descriptor.schema,
                    limit,
                    match_any,
                ),
                ROCA_CORPUS_PLUGIN => query::render_sql_attached_corpus_like(
                    plan,
                    &excluded,
                    &db.descriptor.schema,
                    limit,
                    match_any,
                ),
                _ => continue,
            };
            let res = rendered
                .and_then(|s| gate.as_gate().validate(&s))
                .and_then(|validated| {
                    let (_, found) = self
                        .execute_with_plugins(&validated, &plan.term, max_chars, databases, cancel)
                        .map_err(|e| e.display_msg())?;
                    Ok((validated, found))
                });
            match res {
                Ok((validated, found)) => {
                    rows.extend(found);
                    statements.push(validated);
                }
                Err(err) => {
                    warnings.push(format!(
                        "{} could not be searched: {err}; the answer omits that database",
                        db.descriptor.source()
                    ));
                }
            }
        }
        let declared = declared_search_sql(gate.as_gate(), &statements, limit);
        Ok((rows, declared, warnings))
    }

    fn has_lexical_index(&self) -> Result<bool, String> {
        if self.read_layout == LAYOUT_CUTOVER {
            return Ok(true);
        }
        let conn = open_sqlite_connection(&self.db_abs_path, true)?;
        let state = read_search_state(&conn, KEY_LEXICAL, "check the lexical index")?;
        Ok(state == "built")
    }

    pub fn exec(&self, req: &ExecRequest) -> Result<ExecResult, String> {
        let started = Instant::now();
        let max_chars = text_budget(req.max_chars);
        self.ensure_schema()?;
        let route = self.plugins_for_sql(&req.sql);
        if !route.omitted.is_empty() {
            return Err(format!(
                "the SELECT references more than SQLite's {MAX_ATTACHED} attached databases; split the query (omitted: {})",
                route.omitted_sources().join(", ")
            ));
        }
        let gate = self.gate_for(route.include_core, &route.databases)?;
        gate.as_gate().reject_unqualified(&req.sql)?;
        let validated = gate.as_gate().validate(&req.sql)?;
        let timeout = if req.timeout_set {
            if !req.timeout.is_zero() {
                req.timeout
            } else {
                DEFAULT_QUERY_TIMEOUT
            }
        } else {
            self.query_execution_budget()
        };
        let (columns, rows) = self
            .execute_with_timeout(
                &validated,
                "",
                max_chars,
                &route.databases,
                timeout,
                None,
                false,
            )
            .map_err(|e| e.display_msg())?;
        let databases = if self.plugins_active() {
            route.consulted()
        } else {
            Vec::new()
        };
        Ok(ExecResult {
            sql: validated,
            row_count: rows.len(),
            columns,
            rows,
            max_chars,
            databases,
            omitted_databases: Vec::new(),
            latency_ms: started.elapsed().as_millis() as i64,
            version: self.opts.version.clone(),
            source_sha: self.opts.commit.clone(),
        })
    }

    fn plugins_for_sql(&self, statement: &str) -> PluginRoute {
        if !self.plugins_active() {
            return PluginRoute {
                include_core: true,
                ..Default::default()
            };
        }
        let (candidates, warnings) = plugin::discover(&self.opts.plugin_dir);
        let on_demand = self.on_demand(&candidates);
        let referenced = plugin::referenced(statement, &on_demand);
        let limit = MAX_ATTACHED
            .saturating_sub(self.resident.len())
            .saturating_sub(self.layer_registry_attachment_cost());
        let mut route = validate_plugin_route_limit(&referenced, &warnings, limit);
        route.include_core = true;
        if !self.resident.is_empty()
            || !self.resident_omitted.is_empty()
            || !self.resident_warnings.is_empty()
        {
            let mut dbs = self.resident.clone();
            dbs.extend(route.databases);
            route.databases = dbs;
            let mut om = self.resident_omitted.clone();
            om.extend(route.omitted);
            route.omitted = om;
            let mut w = self.resident_warnings.clone();
            w.extend(route.warnings);
            route.warnings = w;
        }
        route
    }

    pub fn doctor(&self) -> Result<DoctorReport, String> {
        self.ensure_schema()?;
        let bedrock = self.bedrock()?;
        let prompt_path = Path::new(&self.data_dir())
            .join("prompt.md")
            .display()
            .to_string();
        let prompt_exists = fs::metadata(&prompt_path)
            .map(|m| m.is_file())
            .unwrap_or(false);
        let mut layer_repairs = Vec::new();
        for name in self.unregistered_layers()? {
            layer_repairs.push(format!(
                "roca layers add {} --db-path {}",
                shell_quoted(&name),
                shell_quoted(&self.db_abs_path)
            ));
        }
        Ok(DoctorReport {
            provider_narration: String::new(),
            version: self.opts.version.clone(),
            source_sha: self.opts.commit.clone(),
            db_path: self.db_abs_path.clone(),
            config_path: self.opts.config_path.clone(),
            config_exists: self.opts.config_exists,
            memories: self.memory_count(),
            bedrock,
            detected_agents: None,
            detected_model_binaries: None,
            missing_model_binaries: None,
            factory_default: false,
            factory_default_provider: String::new(),
            providers: None,
            titular_provider: String::new(),
            interpreters: Vec::new(),
            interpret_provider: String::new(),
            explorers: Vec::new(),
            explore_provider: String::new(),
            model_disabled: false,
            warnings: self.resident_warnings.clone(),
            layer_repairs,
            prompt_path,
            prompt_exists,
            capability_proposals: Vec::new(),
            query: self.opts.query_doctor.clone(),
            resident: None,
        })
    }

    pub fn bedrock(&self) -> Result<Option<Bedrock>, String> {
        let candidate = |schema: &str| {
            let prefix = if schema.is_empty() {
                String::new()
            } else {
                format!("{}.", quote_identifier(schema))
            };
            format!(
                "SELECT started_at, project FROM {prefix}sessions WHERE julianday(started_at) IS NOT NULL \
                 UNION ALL \
                 SELECT e.human_timestamp, s.project FROM {prefix}exchanges e \
                 LEFT JOIN {prefix}sessions s ON s.session_id = e.session_id \
                 WHERE julianday(e.human_timestamp) IS NOT NULL \
                 UNION ALL \
                 SELECT e.agent_timestamp, s.project FROM {prefix}exchanges e \
                 LEFT JOIN {prefix}sessions s ON s.session_id = e.session_id \
                 WHERE julianday(e.agent_timestamp) IS NOT NULL \
                 UNION ALL \
                 SELECT created_at, project FROM {prefix}memories WHERE julianday(created_at) IS NOT NULL"
            )
        };
        let mut parts = vec![candidate("")];
        for db in &self.resident {
            if db.descriptor.name == ROCA_CORPUS_PLUGIN {
                parts.push(candidate(&db.descriptor.schema));
                break;
            }
        }
        let sql = format!(
            "WITH candidates(timestamp, project) AS ({}), \
             floor(value) AS (SELECT MIN(julianday(timestamp)) FROM candidates) \
             SELECT c.timestamp, COALESCE(c.project, '') \
             FROM candidates c, floor \
             WHERE julianday(c.timestamp) = floor.value \
             ORDER BY c.project IS NULL, c.project LIMIT 1",
            parts.join(" UNION ALL ")
        );
        let conn = self
            .open_query_connection(&[], false)
            .map_err(|e| format!("open corpus for bedrock: {e}"))?;
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| format!("read corpus bedrock: {e}"))?;
        let mut rows = stmt
            .query([])
            .map_err(|e| format!("read corpus bedrock: {e}"))?;
        match rows
            .next()
            .map_err(|e| format!("read corpus bedrock: {e}"))?
        {
            None => Ok(None),
            Some(row) => Ok(Some(Bedrock {
                timestamp: row
                    .get::<_, String>(0)
                    .map_err(|e| format!("read corpus bedrock: {e}"))?,
                project: row
                    .get::<_, String>(1)
                    .map_err(|e| format!("read corpus bedrock: {e}"))?,
            })),
        }
    }

    fn memory_count(&self) -> i64 {
        let corpus = self
            .resident
            .iter()
            .find(|db| db.descriptor.name == ROCA_CORPUS_PLUGIN)
            .map(|db| quote_identifier(&db.descriptor.schema));
        let mut statement = "SELECT COUNT(*) FROM memories".to_string();
        if let Some(ops_db) = database_for_verb(&self.resident, STORE_VERB, ROCA_OPS_PLUGIN) {
            let ops = quote_identifier(&ops_db.descriptor.schema);
            let mut core_only = format!("SELECT content FROM {ops}.core_memories");
            if self.read_layout != LAYOUT_CUTOVER {
                core_only.push_str(" UNION SELECT content FROM main.memories");
            }
            core_only.push_str(&format!(" EXCEPT SELECT content FROM {ops}.memories"));
            if let Some(ref c) = corpus {
                core_only.push_str(&format!(" EXCEPT SELECT content FROM {c}.memories"));
            }
            statement = format!(
                "SELECT COUNT(*) FROM {ops}.memories UNION ALL SELECT COUNT(*) FROM ({core_only})"
            );
        }
        if let Some(ref c) = corpus {
            statement.push_str(&format!(" UNION ALL SELECT COUNT(*) FROM {c}.memories"));
        }
        let Ok(conn) = self.open_query_connection(&[], false) else {
            return 0;
        };
        let Ok(mut stmt) = conn.prepare(&statement) else {
            return 0;
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, i64>(0)) else {
            return 0;
        };
        let mut total = 0i64;
        for item in rows {
            match item {
                Ok(n) => total += n,
                Err(_) => return 0,
            }
        }
        total
    }

    fn unregistered_layers(&self) -> Result<Vec<String>, String> {
        let layer_path = self
            .layer_set
            .as_ref()
            .map(|ls| ls.descriptor.database.as_str())
            .unwrap_or(&self.db_abs_path);
        let lconn = open_sqlite_connection(layer_path, true)?;
        let mut lstmt = lconn
            .prepare("SELECT name FROM layers ORDER BY name")
            .map_err(|e| format!("read the layer registry: {e}"))?;
        let known: HashSet<String> = lstmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("read the layer registry: {e}"))?
            .collect::<Result<HashSet<_>, _>>()
            .map_err(|e| format!("read the layer registry: {e}"))?;

        let mem_path = if self.opts.roca_ops_enabled {
            database_for_verb(&self.resident, STORE_VERB, ROCA_OPS_PLUGIN)
                .map(|db| db.descriptor.database.as_str())
                .ok_or_else(|| {
                    format!("{ROCA_OPS_PLUGIN} is unavailable for operational memory reads")
                })?
        } else {
            &self.db_abs_path
        };
        let mconn = open_sqlite_connection(mem_path, true)?;
        let mut mstmt = mconn
            .prepare("SELECT layer FROM memories GROUP BY layer ORDER BY layer")
            .map_err(|e| format!("find runtime layers absent from the registry: {e}"))?;
        let rows = mstmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("find runtime layers absent from the registry: {e}"))?;
        let mut unregistered = Vec::new();
        for item in rows {
            let name =
                item.map_err(|e| format!("find runtime layers absent from the registry: {e}"))?;
            if !known.contains(&name) {
                unregistered.push(name);
            }
        }
        Ok(unregistered)
    }
}

#[allow(clippy::large_enum_variant)]
pub enum GateRef<'a> {
    Shared(&'a Gate),
    Owned(Gate),
}

impl GateRef<'_> {
    pub fn as_gate(&self) -> &Gate {
        match self {
            GateRef::Shared(g) => g,
            GateRef::Owned(g) => g,
        }
    }
}

// ---- Helpers ----

fn owns_verb(descriptor: &Descriptor, verb: &str, package_name: &str) -> bool {
    descriptor.name == package_name
        && descriptor
            .manifest
            .as_ref()
            .is_none_or(|m| m.has_verb(verb))
}

fn self_gated(name: &str) -> bool {
    name == ROCA_OPS_PLUGIN
}

fn database_for_verb<'a>(
    databases: &'a [PluginDatabase],
    verb: &str,
    package_name: &str,
) -> Option<&'a PluginDatabase> {
    let mut selected: Option<&'a PluginDatabase> = None;
    for db in databases {
        if !owns_verb(&db.descriptor, verb, package_name) {
            continue;
        }
        if selected.is_some() {
            return None;
        }
        selected = Some(db);
    }
    selected
}

fn stable_layer_database(descriptors: &[Descriptor]) -> Result<Option<PluginDatabase>, String> {
    let mut databases = Vec::new();
    for d in descriptors {
        if !owns_verb(d, STORE_VERB, ROCA_OPS_PLUGIN)
            || d.semantic.attachment != ATTACHMENT_RESIDENT
        {
            continue;
        }
        let db = plugin::validate(d.clone())
            .map_err(|e| format!("validate {ROCA_OPS_PLUGIN} layer registry: {e}"))?;
        databases.push(db);
    }
    if databases.is_empty() {
        return Ok(None);
    }
    let selected = database_for_verb(&databases, STORE_VERB, ROCA_OPS_PLUGIN)
        .cloned()
        .ok_or_else(|| format!("{ROCA_OPS_PLUGIN} declares no single durable layer registry"))?;
    Ok(Some(selected))
}

fn validate_plugin_route_limit(
    candidates: &[Descriptor],
    warnings: &[String],
    limit: usize,
) -> PluginRoute {
    let mut route = PluginRoute {
        warnings: warnings.to_vec(),
        ..Default::default()
    };
    for candidate in candidates {
        if route.databases.len() == limit {
            route.omitted.push(candidate.clone());
            continue;
        }
        match plugin::validate(candidate.clone()) {
            Ok(db) => {
                if !db.orphans.is_empty() {
                    route.warnings.push(format!(
                        "plugin {} database carries {}, which its semantic layer does not declare; \
                         the table stays in place untouched and no answer reads it",
                        candidate.name,
                        db.orphans.join(", ")
                    ));
                }
                route.databases.push(db);
            }
            Err(err) => {
                route.warnings.push(format!(
                    "plugin {} semantic layer does not match its database: {err}; plugin skipped",
                    candidate.name
                ));
            }
        }
    }
    if !route.omitted.is_empty() {
        route.warnings.push(format!(
            "SQLite attachment limit is {MAX_ATTACHED}; omitted relevant databases: {}",
            route.omitted_sources().join(", ")
        ));
    }
    route
}

fn bundled_search_databases(route: &PluginRoute) -> Vec<PluginDatabase> {
    route
        .databases
        .iter()
        .filter(|db| {
            db.descriptor.name == ROCA_OPS_PLUGIN || db.descriptor.name == ROCA_CORPUS_PLUGIN
        })
        .cloned()
        .collect()
}

fn limit_merged_search_rows(mut rows: Vec<Row>, limit: usize) -> Vec<Row> {
    rows.sort_by(|a, b| {
        let created = |row: &Row| match row.get("created_at") {
            None | Some(JsonValue::Null) => String::new(),
            Some(v) => go_sprint_value(v),
        };
        created(b).cmp(&created(a))
    });
    if limit > 0 && rows.len() > limit {
        rows.truncate(limit);
    }
    rows
}

fn declared_search_sql(gate: &Gate, statements: &[String], limit: usize) -> String {
    if statements.is_empty() {
        return String::new();
    }
    if statements.len() < 2 {
        return statements[0].clone();
    }
    let Ok(merged) = query::render_search_union_parts(statements, limit) else {
        return statements[0].clone();
    };
    gate.validate(&merged)
        .unwrap_or_else(|_| statements[0].clone())
}

fn expose_layer_registry(conn: &Connection, schema: &str) -> Result<(), String> {
    conn.execute_batch("PRAGMA query_only = OFF")
        .map_err(|e| format!("open the layer registry compatibility view: {e}"))?;
    let res = (|| -> Result<(), String> {
        conn.execute_batch("DROP VIEW IF EXISTS temp.layers")
            .map_err(|e| format!("replace the layer registry compatibility view: {e}"))?;
        conn.execute_batch(&format!(
            "CREATE TEMP VIEW layers AS \
             SELECT name, description, schema_file, access_mode, ingest_allowed, is_coordination, \
                    search_excluded, alias_of, added_by, deprecated, lifecycle, capabilities, \
                    since_version FROM {}.layers",
            quote_identifier(schema)
        ))
        .map_err(|e| format!("compose the layer registry compatibility view: {e}"))?;
        Ok(())
    })();
    let close_res = conn
        .execute_batch("PRAGMA query_only = ON")
        .map_err(|e| format!("close the layer registry compatibility view: {e}"));
    res?;
    close_res
}

fn install_hub_compatibility(
    conn: &Connection,
    ops_schema: &str,
    corpus_schema: &str,
) -> Result<(), String> {
    let ops = quote_identifier(ops_schema);
    let corpus = quote_identifier(corpus_schema);
    let statements = [
        format!(
            "CREATE TEMP VIEW memories AS SELECT id AS rowid, id, layer, content, metadata, origin, \
             source_agent, source_model, source_surface, source_session, source_sequence, \
             project, status, supersedes, created_at \
             FROM {ops}.memory_compatibility WHERE source_database = 'core'"
        ),
        format!(
            "CREATE TEMP VIEW sessions AS SELECT rowid AS rowid, session_id, source_agent, project, started_at, \
             ended_at, duration_minutes, title, metadata, source_surface \
             FROM {corpus}.sessions"
        ),
        format!(
            "CREATE TEMP VIEW exchanges AS SELECT id AS rowid, id, session_id, \
             exchange_number, is_after_compaction, human_text, agent_text, human_timestamp, \
             agent_timestamp, response_latency_ms, model, provider, tokens_in, tokens_out, \
             tokens_reasoning, cost_usd \
             FROM {corpus}.exchanges"
        ),
        format!(
            "CREATE TEMP VIEW tool_uses AS SELECT id, session_id, \
             exchange_number, tool_name, tool_params_summary, had_error, error_message, \
             initiative_type FROM {corpus}.tool_uses"
        ),
        format!(
            "CREATE TEMP VIEW thinking_blocks AS SELECT id AS rowid, id, session_id, \
             exchange_number, position_in_session, depth, caution_ratio, word_count, \
             is_after_compaction, full_text FROM {corpus}.thinking_blocks"
        ),
        format!(
            "CREATE TEMP VIEW ingest_file_state AS SELECT path, source_kind, source_agent, \
             project, fingerprint, last_synced_at, last_error, metadata \
             FROM {corpus}.ingest_file_state"
        ),
        "CREATE TEMP TABLE layers ( \
         name TEXT PRIMARY KEY, description TEXT NOT NULL, schema_file TEXT NOT NULL, \
         access_mode TEXT, ingest_allowed INTEGER, is_coordination INTEGER, \
         search_excluded INTEGER, alias_of TEXT, added_by TEXT, deprecated INTEGER, \
         lifecycle TEXT, capabilities TEXT, since_version TEXT)"
            .to_string(),
    ];
    for s in &statements {
        conn.execute_batch(s)
            .map_err(|e| format!("compose the federation compatibility schema: {e}"))?;
    }
    conn.execute_batch(&format!(
        "INSERT INTO layers \
         (name, description, schema_file, access_mode, ingest_allowed, is_coordination, \
          search_excluded, alias_of, added_by, deprecated, lifecycle, capabilities, since_version) \
         SELECT name, description, schema_file, access_mode, ingest_allowed, is_coordination, \
          search_excluded, alias_of, added_by, deprecated, lifecycle, capabilities, since_version \
         FROM {ops}.layers"
    ))
    .map_err(|e| format!("compose the federation layer catalogue: {e}"))?;
    Ok(())
}

fn install_hub_search_views(
    conn: &Connection,
    ops_schema: &str,
    corpus_schema: &str,
) -> Result<(), String> {
    let ops = quote_identifier(ops_schema);
    let corpus = quote_identifier(corpus_schema);
    let statements = [
        format!(
            "CREATE TEMP VIEW IF NOT EXISTS memories_fts AS SELECT c.id AS rowid, f.content, \
             f.memory_records_fts AS memories_fts, f.rank \
             FROM {ops}.memory_records_fts AS f \
             JOIN {ops}.memory_compatibility AS c ON c.physical_id = f.rowid \
             WHERE c.source_database = 'core'"
        ),
        format!(
            "CREATE TEMP VIEW IF NOT EXISTS exchanges_fts AS SELECT rowid, human_text, agent_text, \
             exchanges_fts, rank FROM {corpus}.exchanges_fts"
        ),
        format!(
            "CREATE TEMP VIEW IF NOT EXISTS thinking_fts AS SELECT rowid, full_text, thinking_fts, rank \
             FROM {corpus}.thinking_fts"
        ),
        format!(
            "CREATE TEMP VIEW IF NOT EXISTS sessions_fts AS SELECT rowid, title, project, sessions_fts, rank \
             FROM {corpus}.sessions_fts"
        ),
        "CREATE TEMP VIEW IF NOT EXISTS search_state AS SELECT 'lexical_index' AS key, 'built' AS value"
            .to_string(),
    ];
    for s in &statements {
        conn.execute_batch(s).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn open_sqlite_connection(path: &str, read_only: bool) -> Result<Connection, String> {
    let abs = std::path::absolute(Path::new(path))
        .map_err(|e| format!("resolve the database path {path:?}: {e}"))?;
    if read_only {
        let uri = plugin::database_uri(&abs.display().to_string());
        let conn = Connection::open_with_flags(
            uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| {
            format!(
                "open the database {:?} read-only: {e}",
                abs.display().to_string()
            )
        })?;
        conn.execute_batch(&format!(
            "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}; PRAGMA query_only = 1;"
        ))
        .map_err(|e| {
            format!(
                "open the database {:?} read-only: {e}",
                abs.display().to_string()
            )
        })?;
        return Ok(conn);
    }

    let conn = Connection::open_with_flags(
        &abs,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
    )
    .map_err(|e| {
        format!(
            "open the database {:?}: {}",
            abs.display().to_string(),
            why_it_cannot_open(&abs, &e.to_string())
        )
    })?;
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}; PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;"
    ))
    .map_err(|e| format!("open the database {:?}: {e}", abs.display().to_string()))?;

    #[cfg(unix)]
    {
        let abs_s = abs.display().to_string();
        for artifact in [
            abs_s.clone(),
            format!("{abs_s}-wal"),
            format!("{abs_s}-shm"),
        ] {
            let p = Path::new(&artifact);
            if let Ok(meta) = fs::metadata(p)
                && (meta.permissions().mode() & 0o777) != 0o600
            {
                let _ = fs::set_permissions(p, fs::Permissions::from_mode(0o600));
            }
        }
    }
    Ok(conn)
}

fn why_it_cannot_open(abs: &Path, err: &str) -> String {
    let dir = abs.parent().unwrap_or(Path::new("."));
    if !dir.exists() {
        return format!(
            "the directory {} does not exist: create it, or name another database with --db-path",
            dir.display()
        );
    }
    err.to_string()
}

fn inspect_schema_readonly(conn: &Connection) -> Result<Result<(), String>, String> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .map_err(|e| e.to_string())?;
    let tables: HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(|e| e.to_string())?;
    if tables.is_empty() {
        return Ok(Err("new database: it has no tables yet".to_string()));
    }
    let missing: Vec<&str> = ["sessions", "memories", "exchanges"]
        .into_iter()
        .filter(|t| !tables.contains(*t))
        .collect();
    if !missing.is_empty() {
        return Ok(Err(format!(
            "not a Roca database: the identity tables are missing: {}",
            missing.join(", ")
        )));
    }
    Ok(Ok(()))
}

fn adopt_schema(conn: &Connection) -> Result<(), String> {
    // Check if database is non-empty foreign
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .map_err(|e| e.to_string())?;
    let tables: HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| e.to_string())?
        .collect::<Result<HashSet<_>, _>>()
        .map_err(|e| e.to_string())?;
    if !tables.is_empty() {
        let missing: Vec<&str> = ["sessions", "memories", "exchanges"]
            .into_iter()
            .filter(|t| !tables.contains(*t))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "not a Roca database: the identity tables are missing: {}",
                missing.join(", ")
            ));
        }
    }
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| format!("apply the v1 schema: {e}"))?;
    Ok(())
}

static CURRENT_TOKENIZER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)tokenize\s*=\s*["']unicode61\s+remove_diacritics\s+2["']"#).unwrap()
});

fn ensure_tokenizer(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(SEARCH_SQL)
        .map_err(|e| format!("apply the search schema: {e}"))?;
    let state = read_search_state(conn, KEY_TOKENIZER, "read the tokenizer generation")?;
    if state == TOKENIZER_GENERATION {
        return Ok(());
    }
    let current = tokenizer_definitions_current(conn)?;
    if current && state.is_empty() {
        let lex = read_search_state(conn, KEY_LEXICAL, "read the lexical index state")?;
        if lex != "built" {
            build_lexical_index(conn)?;
        }
        write_search_state(conn, KEY_TOKENIZER, TOKENIZER_GENERATION)?;
        return Ok(());
    }
    if !current {
        recreate_lexical_tables(conn)?;
    }
    build_lexical_index(conn)?;
    write_search_state(conn, KEY_TOKENIZER, TOKENIZER_GENERATION)?;
    Ok(())
}

fn tokenizer_definitions_current(conn: &Connection) -> Result<bool, String> {
    for table in LEXICAL_TABLES {
        let ddl: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |r| r.get(0),
            )
            .map_err(|e| format!("inspect the tokenizer of {table}: {e}"))?;
        if !ddl.to_lowercase().contains("using fts5") {
            return Err(format!(
                "inspect the tokenizer of {table}: it is not an FTS5 table"
            ));
        }
        if !CURRENT_TOKENIZER_RE.is_match(&ddl) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn recreate_lexical_tables(conn: &Connection) -> Result<(), String> {
    for table in LEXICAL_TABLES {
        conn.execute_batch(&format!("DROP TABLE {table}"))
            .map_err(|e| format!("drop the old search index {table}: {e}"))?;
    }
    conn.execute_batch(SEARCH_SQL)
        .map_err(|e| format!("create the accent-insensitive search index: {e}"))?;
    conn.execute(
        "DELETE FROM search_state WHERE key = ?1 OR key LIKE ?2",
        params![KEY_LEXICAL, format!("{KEY_LEXICAL}:%")],
    )
    .map_err(|e| format!("reset the lexical index state: {e}"))?;
    for table in LEXICAL_TABLES {
        conn.execute_batch(&format!("INSERT INTO {table}({table}) VALUES ('rebuild')"))
            .map_err(|e| format!("build the lexical index of {table}: {e}"))?;
        write_search_state(conn, &format!("{KEY_LEXICAL}:{table}"), "built")?;
    }
    write_search_state(conn, KEY_LEXICAL, "built")?;
    write_search_state(conn, KEY_TOKENIZER, TOKENIZER_REBUILDING)?;
    Ok(())
}

fn build_lexical_index(conn: &Connection) -> Result<(), String> {
    let state = read_search_state(conn, KEY_LEXICAL, "read the lexical index state")?;
    if state == "built" {
        return Ok(());
    }
    for table in LEXICAL_TABLES {
        let key = format!("{KEY_LEXICAL}:{table}");
        let done = read_search_state(
            conn,
            &key,
            &format!("read the lexical index state of {table}"),
        )?;
        if done == "built" {
            continue;
        }
        conn.execute_batch(&format!("INSERT INTO {table}({table}) VALUES ('rebuild')"))
            .map_err(|e| format!("build the lexical index of {table}: {e}"))?;
        write_search_state(conn, &key, "built")?;
    }
    write_search_state(conn, KEY_LEXICAL, "built")?;
    Ok(())
}

fn read_search_state(conn: &Connection, key: &str, doing: &str) -> Result<String, String> {
    match conn.query_row(
        "SELECT value FROM search_state WHERE key = ?1",
        [key],
        |r| r.get::<_, String>(0),
    ) {
        Ok(v) => Ok(v),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(String::new()),
        Err(e) if e.to_string().contains("no such table") => Ok(String::new()),
        Err(e) => Err(format!("{doing}: {e}")),
    }
}

fn write_search_state(conn: &Connection, key: &str, value: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO search_state (key, value, updated_at) VALUES (?1, ?2, datetime('now')) \
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        params![key, value],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn shell_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

/// Formats a `Duration` identically to Go's `time.Duration.String()`.
pub fn format_go_duration(d: Duration) -> String {
    let ns = d.as_nanos();
    if ns == 0 {
        return "0s".to_string();
    }
    if ns < 1_000 {
        return format!("{ns}ns");
    }
    if ns < 1_000_000 {
        return format!("{}µs", trim_decimal(ns, 1_000));
    }
    if ns < 1_000_000_000 {
        return format!("{}ms", trim_decimal(ns, 1_000_000));
    }
    let total_secs = ns / 1_000_000_000;
    let rem_ns = ns % 1_000_000_000;
    let hours = total_secs / 3600;
    let mins = (total_secs % 3600) / 60;
    let secs = total_secs % 60;
    let mut out = String::new();
    if hours > 0 {
        out.push_str(&format!("{hours}h"));
    }
    if hours > 0 || mins > 0 {
        out.push_str(&format!("{mins}m"));
    }
    if rem_ns == 0 {
        out.push_str(&format!("{secs}s"));
    } else {
        let frac = format!("{rem_ns:09}");
        let trimmed = frac.trim_end_matches('0');
        out.push_str(&format!("{secs}.{trimmed}s"));
    }
    out
}

fn trim_decimal(value: u128, scale: u128) -> String {
    let whole = value / scale;
    let rem = value % scale;
    if rem == 0 {
        return whole.to_string();
    }
    let width = if scale == 1_000 { 3 } else { 6 };
    let frac = format!("{rem:0width$}");
    let trimmed = frac.trim_end_matches('0');
    format!("{whole}.{trimmed}")
}

pub fn format_sqlite_error(e: &rusqlite::Error) -> String {
    let (rc, msg) = match e {
        rusqlite::Error::SqlInputError { error, msg, .. } => {
            (error.extended_code, Some(msg.as_str()))
        }
        rusqlite::Error::SqliteFailure(error, msg) => (error.extended_code, msg.as_deref()),
        _ => return e.to_string(),
    };
    let errstr = unsafe {
        let ptr = rusqlite::ffi::sqlite3_errstr(rc);
        if ptr.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    };
    let suffix = if rc == rusqlite::ffi::SQLITE_BUSY {
        " (SQLITE_BUSY)"
    } else {
        ""
    };
    match msg {
        Some(m) if m != errstr && !m.is_empty() => format!("{errstr}: {m} ({rc}){suffix}"),
        _ => format!("{errstr} ({rc}){suffix}"),
    }
}
