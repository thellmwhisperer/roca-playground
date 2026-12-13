//! SQLite-backed read-only SQL gate matching
//! `la-roca/internal/provider/query/sqlgate` byte-for-byte.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use regex::Regex;
use rusqlite::Connection;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

use super::data::{SCHEMA_SQL, SEARCH_SQL};
use crate::sqlrepair::parser::{Expr, parse_select};

pub const MAX_LIMIT: usize = 1000;

pub const INVISIBLE_TABLES: &[&str] = &[
    "ingest_file_state",
    "search_state",
    "vector_changes",
    "plugin_schema",
    "plugin_migrations",
    "migration_batches",
    "custody_memberships",
    "corpus_source_snapshots",
    "corpus_source_tables",
    "corpus_source_rows",
    "session_versions",
    "exchange_versions",
    "tool_use_versions",
    "thinking_block_versions",
    "ingest_file_state_versions",
    "ingest_file_state_heads",
    "session_versions_fts",
    "exchange_versions_fts",
    "thinking_block_versions_fts",
    "session_version_memberships",
    "exchange_version_memberships",
    "tool_use_version_memberships",
    "thinking_block_version_memberships",
    "ingest_file_state_version_memberships",
    "memory_records",
    "memory_records_fts",
    "memory_provenance",
    "memory_compatibility",
    "dedup_runs",
    "memory_id_remaps",
    "session_id_remaps",
    "exchange_id_remaps",
    "thinking_block_id_remaps",
];

const FTS5_SHADOW_ENDINGS: &[&str] = &["_data", "_idx", "_content", "_docsize", "_config"];

static CREATE_VIRTUAL_FTS5: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?is)CREATE\s+VIRTUAL\s+TABLE\s+(?:IF\s+NOT\s+EXISTS\s+)?["'`]?(\w+)["'`]?\s+USING\s+fts5\s*\("#).unwrap()
});

static ALLOWED_FUNCTIONS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        // scalar
        "abs",
        "char",
        "coalesce",
        "concat",
        "concat_ws",
        "format",
        "glob",
        "hex",
        "ifnull",
        "iif",
        "instr",
        "length",
        "like",
        "likelihood",
        "likely",
        "lower",
        "ltrim",
        "max",
        "min",
        "nullif",
        "octet_length",
        "printf",
        "quote",
        "replace",
        "round",
        "rtrim",
        "sign",
        "soundex",
        "substr",
        "substring",
        "trim",
        "typeof",
        "unhex",
        "unicode",
        "unlikely",
        "upper",
        // date and time
        "current_date",
        "current_time",
        "current_timestamp",
        "date",
        "datetime",
        "julianday",
        "strftime",
        "time",
        "timediff",
        "unixepoch",
        // aggregate
        "avg",
        "count",
        "group_concat",
        "sum",
        "total",
        "string_agg",
        // JSON
        "json",
        "json_array",
        "json_array_length",
        "json_error_position",
        "json_extract",
        "json_group_array",
        "json_group_object",
        "json_insert",
        "json_object",
        "json_patch",
        "json_quote",
        "json_remove",
        "json_replace",
        "json_set",
        "json_type",
        "json_valid",
        "->",
        "->>",
        // window
        "cume_dist",
        "dense_rank",
        "first_value",
        "lag",
        "last_value",
        "lead",
        "nth_value",
        "ntile",
        "percent_rank",
        "rank",
        "row_number",
        // maths
        "acos",
        "asin",
        "atan",
        "atan2",
        "ceil",
        "ceiling",
        "cos",
        "degrees",
        "exp",
        "floor",
        "ln",
        "log",
        "log10",
        "log2",
        "mod",
        "pi",
        "pow",
        "power",
        "radians",
        "sin",
        "sqrt",
        "tan",
        "trunc",
        // lexical index
        "bm25",
        "highlight",
        "snippet",
        "match",
    ]
    .into_iter()
    .collect()
});

pub fn hidden_tables() -> Vec<String> {
    INVISIBLE_TABLES.iter().map(|s| (*s).to_string()).collect()
}

pub fn is_hidden_table(name: &str) -> bool {
    let lower = unqualify(name).to_lowercase();
    INVISIBLE_TABLES.contains(&lower.as_str())
        || lower.starts_with("sqlite_")
        || lower.starts_with("pragma_")
}

pub fn fts5_shadow_tables(name: &str) -> Vec<String> {
    let lower = name.to_lowercase();
    FTS5_SHADOW_ENDINGS
        .iter()
        .map(|ending| format!("{lower}{ending}"))
        .collect()
}

pub fn is_fts5_ddl(ddl: &str) -> bool {
    let words: Vec<String> = ddl
        .to_lowercase()
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if words.len() < 6 || words[0] != "create" || words[1] != "virtual" || words[2] != "table" {
        return false;
    }
    for idx in 3..words.len().saturating_sub(1) {
        if words[idx] == "using" {
            return words[idx + 1].starts_with("fts5(") || words[idx + 1] == "fts5";
        }
    }
    false
}

pub fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn unqualify(name: &str) -> &str {
    match name.rfind('.') {
        Some(idx) => &name[idx + 1..],
        None => name,
    }
}

fn qualified_fts_column(column: &str) -> Option<(&str, &str)> {
    if !column.contains('.') {
        return None;
    }
    let table = unqualify(column);
    let lower = table.to_lowercase();
    if !lower.ends_with("_fts") && !table.eq_ignore_ascii_case("documents_search") {
        return None;
    }
    let suffix = format!(".{table}");
    let alias = column.strip_suffix(&suffix)?;
    if alias.is_empty() {
        return None;
    }
    Some((alias, table))
}

#[derive(Debug, Clone)]
pub struct GateSchema {
    pub name: String,
    pub tables: Vec<GateTable>,
}

#[derive(Debug, Clone)]
pub struct GateTable {
    pub name: String,
    pub columns: Vec<String>,
    pub fts5: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct TableIdentity {
    schema: String,
    table: String,
}

#[derive(Default)]
struct AuthState {
    denial: Option<String>,
    match_pending: bool,
}

pub struct Gate {
    conn: Mutex<Connection>,
    state: Arc<Mutex<AuthState>>,
    schemas: Vec<GateSchema>,
}

impl Gate {
    pub fn open() -> Result<Self, String> {
        Self::open_with_schemas(&[])
    }

    pub fn open_with_schemas(schemas: &[GateSchema]) -> Result<Self, String> {
        Self::open_gate(true, schemas, false)
    }

    pub fn open_attached(schemas: &[GateSchema]) -> Result<Self, String> {
        Self::open_gate(false, schemas, false)
    }

    fn open_gate(
        include_core: bool,
        schemas: &[GateSchema],
        require_qualified: bool,
    ) -> Result<Self, String> {
        let conn = Connection::open_in_memory()
            .map_err(|e| format!("open the validation database: {e}"))?;
        let mut hidden_set: HashSet<TableIdentity> = HashSet::new();
        let mut fts_set: HashSet<TableIdentity> = HashSet::new();
        let mut unqualified_map: HashMap<String, String> = HashMap::new();

        let register_fts = |fts: &mut HashSet<TableIdentity>,
                            hid: &mut HashSet<TableIdentity>,
                            schema: &str,
                            table: &str| {
            fts.insert(TableIdentity {
                schema: schema.to_lowercase(),
                table: table.to_lowercase(),
            });
            for shadow in fts5_shadow_tables(table) {
                hid.insert(TableIdentity {
                    schema: schema.to_lowercase(),
                    table: shadow.to_lowercase(),
                });
            }
        };

        if include_core {
            conn.execute_batch(SCHEMA_SQL)
                .map_err(|e| format!("apply the schema to the validation database: {e}"))?;
            conn.execute_batch(SEARCH_SQL)
                .map_err(|e| format!("apply the search schema to the validation database: {e}"))?;
            for cap in CREATE_VIRTUAL_FTS5.captures_iter(SEARCH_SQL) {
                if let Some(m) = cap.get(1) {
                    register_fts(&mut fts_set, &mut hidden_set, "main", m.as_str());
                }
            }
            for table in INVISIBLE_TABLES {
                conn.execute_batch(&format!("DROP TABLE IF EXISTS {table}"))
                    .map_err(|e| format!("hide table {:?}: {e}", table))?;
            }
        }

        for schema in schemas {
            if schema.name.is_empty()
                || schema.name.eq_ignore_ascii_case("main")
                || schema.name.eq_ignore_ascii_case("temp")
            {
                return Err(format!("invalid attached schema name {:?}", schema.name));
            }
            conn.execute_batch(&format!(
                "ATTACH DATABASE ':memory:' AS {}",
                quote_identifier(&schema.name)
            ))
            .map_err(|e| format!("create validation schema {:?}: {e}", schema.name))?;
            for table in &schema.tables {
                if is_hidden_table(&table.name) {
                    continue;
                }
                if table.columns.is_empty() {
                    return Err(format!(
                        "validation table {}.{} has no columns",
                        schema.name, table.name
                    ));
                }
                let qualified = format!(
                    "{}.{}",
                    quote_identifier(&schema.name),
                    quote_identifier(&table.name)
                );
                let stmt = if table.fts5 {
                    let cols: Vec<String> =
                        table.columns.iter().map(|c| quote_identifier(c)).collect();
                    format!(
                        "CREATE VIRTUAL TABLE {qualified} USING fts5({})",
                        cols.join(", ")
                    )
                } else {
                    let cols: Vec<String> = table
                        .columns
                        .iter()
                        .map(|c| format!("{} BLOB", quote_identifier(c)))
                        .collect();
                    format!("CREATE TABLE {qualified} ({})", cols.join(", "))
                };
                conn.execute_batch(&stmt).map_err(|e| {
                    format!(
                        "create validation table {}.{}: {e}",
                        schema.name, table.name
                    )
                })?;
                if table.fts5 {
                    register_fts(&mut fts_set, &mut hidden_set, &schema.name, &table.name);
                }
            }
        }

        if require_qualified || !include_core {
            let shadow_schema = if require_qualified { "temp" } else { "main" };
            add_unqualified_shadows(
                &conn,
                schemas,
                shadow_schema,
                &mut hidden_set,
                &mut unqualified_map,
            )?;
        }

        let state = Arc::new(Mutex::new(AuthState::default()));
        let state_cb = Arc::clone(&state);
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            let schema = ctx.database_name.unwrap_or_default();
            let mut st = state_cb.lock().unwrap();
            match ctx.action {
                AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
                AuthAction::Read {
                    table_name,
                    column_name,
                } => {
                    let identity = TableIdentity {
                        schema: schema.to_lowercase(),
                        table: table_name.to_lowercase(),
                    };
                    if identity.schema == "temp"
                        && let Some(denial) = unqualified_map.get(&identity.table)
                    {
                        st.denial.get_or_insert_with(|| denial.clone());
                        return Authorization::Deny;
                    }
                    if st.match_pending {
                        st.match_pending = false;
                        if !fts_set.contains(&identity)
                            || !table_name.eq_ignore_ascii_case(column_name)
                        {
                            let msg = if let Some((alias, table)) =
                                qualified_fts_column(column_name)
                            {
                                format!(
                                    "MATCH takes the bare FTS table name: FROM {alias}.{table} WHERE {table} MATCH '...'"
                                )
                            } else if column_name.contains('.')
                                && !identity.schema.is_empty()
                                && !identity.table.is_empty()
                            {
                                format!(
                                    "MATCH takes the bare FTS table name: FROM {}.{} WHERE {} MATCH '...'",
                                    identity.schema, identity.table, identity.table
                                )
                            } else {
                                "MATCH is allowed only on a declared FTS5 table".to_string()
                            };
                            st.denial.get_or_insert(msg);
                            return Authorization::Deny;
                        }
                    }
                    if is_hidden_table(table_name) || hidden_set.contains(&identity) {
                        st.denial.get_or_insert_with(|| {
                            format!(
                                "no such table: {:?} is not a table this query can read",
                                table_name
                            )
                        });
                        return Authorization::Deny;
                    }
                    Authorization::Allow
                }
                AuthAction::Function { function_name } => {
                    if function_name.eq_ignore_ascii_case("match") {
                        st.match_pending = true;
                    }
                    if ALLOWED_FUNCTIONS.contains(function_name.to_lowercase().as_str()) {
                        Authorization::Allow
                    } else {
                        st.denial.get_or_insert_with(|| {
                            format!("Function {:?} is not allowed", function_name)
                        });
                        Authorization::Deny
                    }
                }
                _ => {
                    st.denial
                        .get_or_insert_with(|| "Only SELECT statements are allowed".to_string());
                    Authorization::Deny
                }
            }
        }))
        .map_err(|e| format!("attach the authorization callback: {e}"))?;

        Ok(Self {
            conn: Mutex::new(conn),
            state,
            schemas: schemas.to_vec(),
        })
    }

    pub fn validate(&self, stmt: &str) -> Result<String, String> {
        self.validate_inner(stmt, true)
    }

    pub fn validate_cursor(&self, stmt: &str) -> Result<String, String> {
        self.validate_inner(stmt, false)
    }

    pub fn reject_unqualified(&self, stmt: &str) -> Result<(), String> {
        reject_unqualified(stmt, &self.schemas)
    }

    fn validate_inner(&self, stmt: &str, limit_rows: bool) -> Result<String, String> {
        if stmt.contains('\0') {
            return Err("SQL parse error: embedded NUL byte".to_string());
        }
        let stmt = stmt.trim();
        if stmt.is_empty() {
            return Err("Empty SQL".to_string());
        }
        let n = statement_count(stmt);
        if n > 1 {
            return Err(format!(
                "Only one statement is allowed, and this one has {n}"
            ));
        }
        let verb = leading_verb(stmt);
        if verb != "SELECT" && verb != "WITH" {
            if verb.is_empty() {
                return Err("Empty SQL".to_string());
            }
            return Err("Only SELECT statements are allowed".to_string());
        }
        let mut clean = enforce_limit(stmt)?;
        if !limit_rows {
            clean = stmt.to_string();
        }
        if let Err(err) = self.prepare(&clean) {
            return Err(self.explain(&clean, &err));
        }
        Ok(clean)
    }

    fn prepare(&self, sql: &str) -> Result<(), String> {
        let conn = self.conn.lock().unwrap();
        {
            let mut st = self.state.lock().unwrap();
            st.denial = None;
            st.match_pending = false;
        }
        let res = conn.prepare(sql);
        let (denial, match_pending) = {
            let st = self.state.lock().unwrap();
            (st.denial.clone(), st.match_pending)
        };
        match res {
            Err(e) => {
                if let Some(d) = denial {
                    return Err(d);
                }
                let raw = match &e {
                    rusqlite::Error::SqlInputError { msg, .. } => msg.as_str(),
                    _ => "",
                };
                let owned;
                let msg = if !raw.is_empty() {
                    raw
                } else {
                    owned = e.to_string();
                    &owned
                };
                Err(translate(msg))
            }
            Ok(_stmt) => {
                if match_pending {
                    return Err("MATCH is allowed only on a declared FTS5 table".to_string());
                }
                Ok(())
            }
        }
    }

    fn explain(&self, stmt: &str, message: &str) -> String {
        if message.contains("does not exist in the referenced tables")
            && !message.contains("columns:")
        {
            let cols = self.referenced_columns(stmt);
            if !cols.is_empty() {
                return format!("{message}; columns: {cols}");
            }
        }
        message.to_string()
    }

    fn referenced_columns(&self, stmt: &str) -> String {
        let lower = stmt.to_lowercase();
        let mut parts = Vec::new();
        let mut seen = HashSet::new();
        for schema in &self.schemas {
            for table in &schema.tables {
                if is_hidden_table(&table.name) || table.columns.is_empty() {
                    continue;
                }
                let qualified = format!("{}.{}", schema.name, table.name).to_lowercase();
                if !lower.contains(&qualified) && !table_token(&lower, &table.name) {
                    continue;
                }
                let label = format!(
                    "{}.{} ({})",
                    schema.name,
                    table.name,
                    table.columns.join(", ")
                );
                if seen.insert(label.to_lowercase()) {
                    parts.push(label);
                }
            }
        }
        parts.join("; ")
    }
}

pub fn reject_unqualified(stmt: &str, schemas: &[GateSchema]) -> Result<(), String> {
    if schemas.is_empty() {
        return Ok(());
    }
    let gate = Gate::open_gate(true, schemas, true)?;
    gate.validate(stmt).map(|_| ())
}

fn add_unqualified_shadows(
    conn: &Connection,
    schemas: &[GateSchema],
    shadow_schema: &str,
    hidden_set: &mut HashSet<TableIdentity>,
    unqualified_map: &mut HashMap<String, String>,
) -> Result<(), String> {
    struct ShadowTable {
        name: String,
        columns: Vec<String>,
        seen: HashSet<String>,
    }
    let mut shadows: HashMap<String, ShadowTable> = HashMap::new();
    let mut order: Vec<String> = Vec::new();

    for schema in schemas {
        for table in &schema.tables {
            if is_hidden_table(&table.name) || table.columns.is_empty() {
                continue;
            }
            let key = table.name.to_lowercase();
            if !shadows.contains_key(&key) {
                shadows.insert(
                    key.clone(),
                    ShadowTable {
                        name: table.name.clone(),
                        columns: Vec::new(),
                        seen: HashSet::new(),
                    },
                );
                order.push(key.clone());
            }
            let shadow = shadows.get_mut(&key).unwrap();
            for col in &table.columns {
                let ck = col.to_lowercase();
                if shadow.seen.insert(ck) {
                    shadow.columns.push(col.clone());
                }
            }
        }
    }

    for key in order {
        let shadow = &shadows[&key];
        let cols: Vec<String> = shadow
            .columns
            .iter()
            .map(|c| format!("{} BLOB", quote_identifier(c)))
            .collect();
        let mut table_name = shadow.name.clone();
        if shadow_schema == "temp" {
            table_name = format!("_{key}");
            while shadows.contains_key(&table_name) || unqualified_map.contains_key(&table_name) {
                table_name = format!("_{table_name}");
            }
        }
        conn.execute_batch(&format!(
            "CREATE TABLE {shadow_schema}.{} ({})",
            quote_identifier(&table_name),
            cols.join(", ")
        ))
        .map_err(|e| format!("reserve unqualified table name {:?}: {e}", shadow.name))?;
        if shadow_schema == "temp" {
            conn.execute_batch(&format!(
                "CREATE VIEW temp.{} AS SELECT * FROM temp.{}",
                quote_identifier(&shadow.name),
                quote_identifier(&table_name)
            ))
            .map_err(|e| format!("reserve unqualified table name {:?}: {e}", shadow.name))?;
            unqualified_map.insert(
                table_name.to_lowercase(),
                format!(
                    "unqualified table {:?}; candidates: {}",
                    shadow.name,
                    qualified_candidates(&shadow.name, schemas).join(", ")
                ),
            );
        } else {
            hidden_set.insert(TableIdentity {
                schema: shadow_schema.to_lowercase(),
                table: shadow.name.to_lowercase(),
            });
        }
    }
    Ok(())
}

fn qualified_candidates(name: &str, schemas: &[GateSchema]) -> Vec<String> {
    let want = name.to_lowercase();
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for schema in schemas {
        if schema.name.is_empty()
            || schema.name.eq_ignore_ascii_case("main")
            || schema.name.eq_ignore_ascii_case("temp")
        {
            continue;
        }
        for table in &schema.tables {
            if is_hidden_table(&table.name) || table.name.to_lowercase() != want {
                continue;
            }
            let candidate = format!("{}.{}", schema.name, table.name);
            if seen.insert(candidate.to_lowercase()) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

fn table_token(sql: &str, table: &str) -> bool {
    let table = table.to_lowercase();
    for prefix in ["from ", "join "] {
        for suffix in [" ", "\n", "\t", ";", ")"] {
            if sql.contains(&format!("{prefix}{table}{suffix}")) {
                return true;
            }
        }
        if sql.ends_with(&format!("{prefix}{table}")) {
            return true;
        }
    }
    false
}

/// Reports whether the statement's sole result is `COUNT(*)`.
pub fn is_row_count(stmt: &str) -> bool {
    let Some(sel) = parse_select(stmt) else {
        return false;
    };
    if sel.columns.len() != 1 {
        return false;
    }
    match &sel.columns[0].expr {
        Some(Expr::Call { name, star, .. }) => name.name.eq_ignore_ascii_case("count") && *star,
        _ => false,
    }
}

fn translate(message: &str) -> String {
    if let Some(idx) = message.find("no such table: ") {
        let rest = &message[idx + "no such table: ".len()..];
        let table = rest.strip_suffix(" (1)").unwrap_or(rest).trim();
        return format!("no such table: {table:?} is not a table this query can read");
    }
    if let Some(idx) = message.find("no such column: ") {
        let rest = &message[idx + "no such column: ".len()..];
        let col = rest
            .strip_suffix(" (1)")
            .unwrap_or(rest)
            .trim()
            .trim_matches(['"', '\'']);
        if let Some((alias, table)) = qualified_fts_column(col) {
            return format!(
                "MATCH takes the bare FTS table name: FROM {alias}.{table} WHERE {table} MATCH '...'"
            );
        }
        return format!("no such column: {col:?} does not exist in the referenced tables");
    }
    if let Some(idx) = message.find("no such function: ") {
        let rest = &message[idx + "no such function: ".len()..];
        let name = rest.strip_suffix(" (1)").unwrap_or(rest).trim();
        return format!("Function {name:?} is not allowed");
    }
    if message.contains("ambiguous column name") {
        return message.to_string();
    }
    if message.contains("incomplete input")
        || message.contains("syntax error")
        || message.contains("unrecognized token")
    {
        return format!("SQL parse error: {message}");
    }
    format!("the database refused this statement: {message}")
}

fn enforce_limit(stmt: &str) -> Result<String, String> {
    let Some((_start, end)) = last_top_level_word(stmt, "limit") else {
        return Ok(append_limit(stmt));
    };
    let mut i = skip_space_and_comments(stmt, end);
    let (_, start1, end1) = read_number_literal(stmt, i)
        .ok_or_else(|| "LIMIT must be a numeric literal".to_string())?;
    i = skip_space_and_comments(stmt, end1);
    let (mut count_start, mut count_end) = (start1, end1);
    let b = stmt.as_bytes();
    if i < b.len() && b[i] == b',' {
        i = skip_space_and_comments(stmt, i + 1);
        let (_, start2, end2) = read_number_literal(stmt, i)
            .ok_or_else(|| "LIMIT must be a numeric literal".to_string())?;
        count_start = start2;
        count_end = end2;
        i = end2;
    } else if let Some((ws, we)) = read_word(stmt, i)
        && stmt[ws..we].eq_ignore_ascii_case("offset")
    {
        i = skip_space_and_comments(stmt, we);
        let (_, _, offset_end) = read_number_literal(stmt, i)
            .ok_or_else(|| "LIMIT must be a numeric literal".to_string())?;
        i = offset_end;
    } else {
        i = end1;
    }
    if !only_statement_tail(stmt, i) {
        return Err("LIMIT must be a numeric literal".to_string());
    }
    let requested: i64 = stmt[count_start..count_end]
        .parse()
        .map_err(|_| "LIMIT must be a numeric literal".to_string())?;
    if requested >= 0 && (requested as usize) <= MAX_LIMIT {
        return Ok(stmt.to_string());
    }
    Ok(format!(
        "{}{}{}",
        &stmt[..count_start],
        MAX_LIMIT,
        &stmt[count_end..]
    ))
}

fn append_limit(stmt: &str) -> String {
    let end = trailing_sql_code_end(stmt);
    let code = stmt[..end].trim_end_matches([';', ' ', '\t', '\r', '\n']);
    let tail = &stmt[end..];
    format!("{code} LIMIT {MAX_LIMIT}{tail}")
}

fn leading_verb(stmt: &str) -> String {
    let i = skip_space_and_comments(stmt, 0);
    match read_word(stmt, i) {
        Some((s, e)) => stmt[s..e].to_ascii_uppercase(),
        None => String::new(),
    }
}

fn statement_count(stmt: &str) -> usize {
    let b = stmt.as_bytes();
    let mut count = 0;
    let mut has_code = false;
    let mut i = 0;
    while i < b.len() {
        let next = skip_space_and_comments(stmt, i);
        if next > i {
            i = next;
            continue;
        }
        if i >= b.len() {
            break;
        }
        match b[i] {
            b'\'' | b'"' | b'`' | b'[' => {
                has_code = true;
                i = scan_quoted(stmt, i, b[i]);
            }
            b';' => {
                if has_code {
                    count += 1;
                    has_code = false;
                }
                i += 1;
            }
            _ => {
                has_code = true;
                i += 1;
            }
        }
    }
    if has_code {
        count += 1;
    }
    count
}

fn last_top_level_word(stmt: &str, want: &str) -> Option<(usize, usize)> {
    let b = stmt.as_bytes();
    let mut found = None;
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        let next = skip_space_and_comments(stmt, i);
        if next > i {
            i = next;
            continue;
        }
        if i >= b.len() {
            break;
        }
        match b[i] {
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'\'' | b'"' | b'`' | b'[' => {
                i = scan_quoted(stmt, i, b[i]);
            }
            _ => {
                if let Some((s, e)) = read_word(stmt, i) {
                    if depth == 0 && stmt[s..e].eq_ignore_ascii_case(want) {
                        found = Some((s, e));
                    }
                    i = e;
                } else {
                    i += 1;
                }
            }
        }
    }
    found
}

fn read_word(stmt: &str, mut i: usize) -> Option<(usize, usize)> {
    let b = stmt.as_bytes();
    if i >= b.len() {
        return None;
    }
    let ch = b[i];
    if ch != b'_' && !ch.is_ascii_alphabetic() {
        return None;
    }
    let start = i;
    while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric()) {
        i += 1;
    }
    Some((start, i))
}

fn read_number_literal(stmt: &str, mut i: usize) -> Option<(&str, usize, usize)> {
    let b = stmt.as_bytes();
    if i >= b.len() || !b[i].is_ascii_digit() {
        return None;
    }
    let start = i;
    while i < b.len() && b[i].is_ascii_digit() {
        i += 1;
    }
    Some((&stmt[start..i], start, i))
}

fn skip_space_and_comments(stmt: &str, mut i: usize) -> usize {
    let b = stmt.as_bytes();
    while i < b.len() {
        if matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        } else if b[i] == b'-' && i + 1 < b.len() && b[i + 1] == b'-' {
            if let Some(end) = stmt[i..].find('\n') {
                i += end + 1;
            } else {
                return b.len();
            }
        } else if b[i] == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            if let Some(end) = stmt[i + 2..].find("*/") {
                i += end + 4;
            } else {
                return b.len();
            }
        } else {
            return i;
        }
    }
    i
}

fn scan_quoted(stmt: &str, mut i: usize, quote: u8) -> usize {
    let b = stmt.as_bytes();
    let closing = if quote == b'[' { b']' } else { quote };
    i += 1;
    while i < b.len() {
        if b[i] == closing {
            if quote != b'[' && i + 1 < b.len() && b[i + 1] == closing {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    b.len()
}

fn only_statement_tail(stmt: &str, i: usize) -> bool {
    let mut i = skip_space_and_comments(stmt, i);
    let b = stmt.as_bytes();
    if i < b.len() && b[i] == b';' {
        i = skip_space_and_comments(stmt, i + 1);
    }
    i == b.len()
}

fn trailing_sql_code_end(stmt: &str) -> usize {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Normal,
        Single,
        Double,
        Backtick,
        Bracket,
        LineComment,
        BlockComment,
    }
    let b = stmt.as_bytes();
    let mut state = State::Normal;
    let mut end = 0usize;
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        match state {
            State::LineComment => {
                if ch == b'\n' {
                    state = State::Normal;
                }
                i += 1;
                continue;
            }
            State::BlockComment => {
                if ch == b'*' && i + 1 < b.len() && b[i + 1] == b'/' {
                    state = State::Normal;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            State::Single | State::Double | State::Backtick | State::Bracket => {
                end = i + 1;
                let closing = match state {
                    State::Single => b'\'',
                    State::Double => b'"',
                    State::Backtick => b'`',
                    State::Bracket => b']',
                    _ => unreachable!(),
                };
                if ch == closing {
                    if i + 1 < b.len() && b[i + 1] == closing && state != State::Bracket {
                        end = i + 2;
                        i += 2;
                        continue;
                    }
                    state = State::Normal;
                }
                i += 1;
                continue;
            }
            State::Normal => {}
        }
        if ch == b'-' && i + 1 < b.len() && b[i + 1] == b'-' {
            state = State::LineComment;
            i += 2;
            continue;
        }
        if ch == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            state = State::BlockComment;
            i += 2;
            continue;
        }
        match ch {
            b'\'' => state = State::Single,
            b'"' => state = State::Double,
            b'`' => state = State::Backtick,
            b'[' => state = State::Bracket,
            _ => {}
        }
        if !matches!(ch, b' ' | b'\t' | b'\r' | b'\n') {
            end = i + 1;
        }
        i += 1;
    }
    end
}
