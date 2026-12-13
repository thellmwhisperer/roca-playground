//! Read-only data plugin discovery, manifest/semantic validation, schema composition,
//! and SQLite ATTACH/DETACH management matching `la-roca/internal/provider/plugin`
//! byte-for-byte.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::query::{Schema as QuerySchema, Table as QueryTable};
use super::sqlgate::{fts5_shadow_tables, is_fts5_ddl, is_hidden_table, quote_identifier};

pub const SEMANTIC_FILENAME: &str = "semantic.yaml";
pub const MANIFEST_FILENAME: &str = ".roca-plugin.json";
pub const PACKAGE_FILENAME: &str = "plugin.json";
pub const BUNDLED_SOURCE: &str = "bundled:roca";
pub const MAX_ATTACHED: usize = 10;
pub const PROVENANCE_COLUMN: &str = "database";
const BUSY_TIMEOUT_MS: i64 = 15_000;

pub const ATTACHMENT_ON_DEMAND: &str = "on-demand";
pub const ATTACHMENT_RESIDENT: &str = "resident";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Semantic {
    pub version: i64,
    #[serde(default)]
    pub attachment: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<String>,
    #[serde(default)]
    pub custody: bool,
    #[serde(default)]
    pub tables: Vec<SemanticTable>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticTable {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<String>,
    #[serde(default)]
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema: i64,
    pub name: String,
    pub version: String,
    pub binary: String,
    #[serde(default)]
    pub databases: Vec<DatabaseDeclaration>,
    pub semantic: SemanticFragment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<VectorFragment>,
    #[serde(default)]
    pub verbs: Vec<Verb>,
    #[serde(default)]
    pub capabilities: Vec<Capability>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub companion: Option<CompanionDeclaration>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseDeclaration {
    pub name: String,
    pub path: String,
    pub alias: String,
    pub attachment: String,
    #[serde(default)]
    pub custody: bool,
    pub retention: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SemanticFragment {
    #[serde(default)]
    pub databases: Vec<DatabaseSemantic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseSemantic {
    pub database: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<String>,
    #[serde(default)]
    pub tables: Vec<SemanticTable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorFragment {
    #[serde(default)]
    pub databases: Vec<VectorDatabase>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorDatabase {
    pub database: String,
    #[serde(default)]
    pub tables: Vec<VectorTable>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorTable {
    pub name: String,
    pub id_column: String,
    #[serde(default)]
    pub text_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub time_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_join: Option<VectorTimeJoin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chunking: Option<ChunkingHints>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VectorTimeJoin {
    pub table: String,
    pub local_column: String,
    pub foreign_column: String,
    #[serde(default)]
    pub time_columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChunkingHints {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlap_chars: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Verb {
    pub name: String,
    pub description: String,
    pub capability: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    pub name: String,
    #[serde(default)]
    pub command: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompanionDeclaration {
    pub executable: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Descriptor {
    pub name: String,
    pub directory: String,
    pub database: String,
    pub database_name: String,
    pub schema: String,
    pub retention: String,
    pub semantic: Semantic,
    pub vector_tables: Vec<VectorTable>,
    pub manifest: Option<Manifest>,
    pub source_label: String,
}

#[derive(Debug, Clone)]
pub struct PluginTable {
    pub name: String,
    pub columns: Vec<String>,
    pub description: String,
    pub questions: Vec<String>,
    pub fts5: bool,
}

#[derive(Debug, Clone)]
pub struct PluginDatabase {
    pub descriptor: Descriptor,
    pub tables: Vec<PluginTable>,
    pub orphans: Vec<String>,
}

impl Descriptor {
    pub fn source(&self) -> String {
        if !self.source_label.is_empty() {
            return self.source_label.clone();
        }
        format!("plugin:{}", self.name)
    }

    pub fn database_label(&self) -> &str {
        if !self.database_name.is_empty() {
            &self.database_name
        } else {
            &self.schema
        }
    }
}

impl PluginDatabase {
    pub fn for_serving_layout(mut self, cutover: bool) -> Self {
        if cutover || self.descriptor.name != "roca-ops" {
            return self;
        }
        self.tables.retain(|t| t.name != "core_memories");
        self.descriptor
            .semantic
            .tables
            .retain(|t| t.name != "core_memories");
        self.descriptor
            .vector_tables
            .retain(|t| t.name != "core_memories");
        self
    }

    pub fn read_only_uri(&self) -> String {
        database_uri(&self.descriptor.database)
    }
}

impl Manifest {
    pub fn has_verb(&self, name: &str) -> bool {
        self.verbs.iter().any(|v| v.name == name)
    }

    pub fn valid(&self) -> Result<(), String> {
        if self.schema != 1 {
            return Err(format!(
                "{PACKAGE_FILENAME} schema is {}, want 1",
                self.schema
            ));
        }
        if !valid_plugin_name(&self.name) {
            return Err(format!(
                "{PACKAGE_FILENAME} has invalid plugin name {:?}",
                self.name
            ));
        }
        if self.version.trim().is_empty() {
            return Err(format!("{PACKAGE_FILENAME} has no version"));
        }
        if !safe_manifest_file(&self.binary) {
            return Err(format!(
                "{PACKAGE_FILENAME} has invalid binary {:?}",
                self.binary
            ));
        }
        if self.databases.is_empty() {
            return Err(format!("{PACKAGE_FILENAME} declares no databases"));
        }
        let mut declarations: HashMap<&str, &DatabaseDeclaration> = HashMap::new();
        let mut paths: HashMap<&str, &str> = HashMap::new();
        let mut aliases: HashSet<&str> = HashSet::new();
        for db in &self.databases {
            if !valid_identifier(&db.name) || declarations.contains_key(db.name.as_str()) {
                return Err(format!(
                    "{PACKAGE_FILENAME} has invalid or repeated database name {:?}",
                    db.name
                ));
            }
            if !safe_manifest_file(&db.path) || paths.contains_key(db.path.as_str()) {
                return Err(format!(
                    "{PACKAGE_FILENAME} has invalid or repeated database path {:?}",
                    db.path
                ));
            }
            let ext = Path::new(&db.path)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();
            if ext != ".db" && ext != ".sqlite" && ext != ".sqlite3" {
                return Err(format!(
                    "database {} path {:?} is not a SQLite filename",
                    db.name, db.path
                ));
            }
            if !valid_identifier(&db.alias) || !aliases.insert(db.alias.as_str()) {
                return Err(format!(
                    "{PACKAGE_FILENAME} has invalid or repeated database alias {:?}",
                    db.alias
                ));
            }
            if db.attachment != ATTACHMENT_RESIDENT && db.attachment != ATTACHMENT_ON_DEMAND {
                return Err(format!(
                    "database {} attachment is {:?}, want {:?} or {:?}",
                    db.name, db.attachment, ATTACHMENT_RESIDENT, ATTACHMENT_ON_DEMAND
                ));
            }
            if db.retention.trim().is_empty() {
                return Err(format!(
                    "database {} has no plugin-owned retention policy",
                    db.name
                ));
            }
            declarations.insert(db.name.as_str(), db);
            paths.insert(db.path.as_str(), db.name.as_str());
        }
        for db in &self.databases {
            let ext = Path::new(&db.path)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{s}"))
                .unwrap_or_default();
            let sidecar = format!(
                "{}.vector{ext}",
                db.path.strip_suffix(&ext).unwrap_or(&db.path)
            );
            if let Some(collision) = paths.get(sidecar.as_str()) {
                return Err(format!(
                    "derived sidecar for database {:?} at {:?} collides with database {:?}",
                    db.name, sidecar, collision
                ));
            }
        }

        let mut semantics: HashSet<&str> = HashSet::new();
        let mut semantic_tables: HashMap<&str, HashMap<&str, &SemanticTable>> = HashMap::new();
        for frag in &self.semantic.databases {
            let Some(decl) = declarations.get(frag.database.as_str()) else {
                return Err(format!(
                    "semantic database {:?} has no database declaration",
                    frag.database
                ));
            };
            if !semantics.insert(frag.database.as_str()) {
                return Err(format!("semantic database {:?} is repeated", frag.database));
            }
            let sem = Semantic {
                version: 1,
                attachment: decl.attachment.clone(),
                custody: decl.custody,
                description: frag.description.clone(),
                questions: frag.questions.clone(),
                tables: frag.tables.clone(),
            };
            sem.valid_for(PACKAGE_FILENAME)
                .map_err(|e| format!("database {}: {e}", frag.database))?;
            let mut tmap = HashMap::new();
            for t in &frag.tables {
                tmap.insert(t.name.as_str(), t);
            }
            semantic_tables.insert(frag.database.as_str(), tmap);
        }
        for name in declarations.keys() {
            if !semantics.contains(name) {
                return Err(format!("database {:?} has no semantic declaration", name));
            }
        }
        if let Some(vec_frag) = &self.vector {
            vec_frag.valid(&declarations, &semantic_tables)?;
        }

        let mut caps: HashMap<&str, &Capability> = HashMap::new();
        for cap in &self.capabilities {
            if !valid_identifier(&cap.name) || caps.contains_key(cap.name.as_str()) {
                return Err(format!(
                    "{PACKAGE_FILENAME} has invalid or repeated capability {:?}",
                    cap.name
                ));
            }
            if cap.command.is_empty() {
                return Err(format!("capability {} has no command", cap.name));
            }
            for arg in &cap.command {
                if arg.trim().is_empty() {
                    return Err(format!(
                        "capability {} has an empty command argument",
                        cap.name
                    ));
                }
            }
            caps.insert(cap.name.as_str(), cap);
        }
        let mut verbs: HashSet<&str> = HashSet::new();
        for verb in &self.verbs {
            if !valid_identifier(&verb.name) || !verbs.insert(verb.name.as_str()) {
                return Err(format!(
                    "{PACKAGE_FILENAME} has invalid or repeated verb {:?}",
                    verb.name
                ));
            }
            if verb.description.trim().is_empty() {
                return Err(format!("verb {} has no description", verb.name));
            }
            if !caps.contains_key(verb.capability.as_str()) {
                return Err(format!(
                    "verb {} names missing capability {:?}",
                    verb.name, verb.capability
                ));
            }
        }
        if let Some(comp) = &self.companion {
            if !safe_manifest_file(&comp.executable) {
                return Err(format!(
                    "{PACKAGE_FILENAME} has invalid companion executable {:?}",
                    comp.executable
                ));
            }
            for arg in &comp.args {
                if arg.trim().is_empty() || arg.contains('\0') {
                    return Err(format!(
                        "{PACKAGE_FILENAME} has an empty companion argument"
                    ));
                }
            }
        }
        Ok(())
    }

    fn semantic_for(&self, name: &str) -> Option<Semantic> {
        let decl = self.databases.iter().find(|d| d.name == name)?;
        let frag = self
            .semantic
            .databases
            .iter()
            .find(|f| f.database == name)?;
        Some(Semantic {
            version: 1,
            attachment: decl.attachment.clone(),
            custody: decl.custody,
            description: frag.description.clone(),
            questions: frag.questions.clone(),
            tables: frag.tables.clone(),
        })
    }

    fn vector_for(&self, name: &str) -> Vec<VectorTable> {
        let Some(vf) = &self.vector else {
            return Vec::new();
        };
        vf.databases
            .iter()
            .find(|d| d.database == name)
            .map(|d| d.tables.clone())
            .unwrap_or_default()
    }
}

impl VectorFragment {
    fn valid(
        &self,
        declarations: &HashMap<&str, &DatabaseDeclaration>,
        semantic_tables: &HashMap<&str, HashMap<&str, &SemanticTable>>,
    ) -> Result<(), String> {
        if self.databases.is_empty() {
            return Err(format!(
                "{PACKAGE_FILENAME} vector fragment declares no databases"
            ));
        }
        let mut seen_dbs = HashSet::new();
        for db in &self.databases {
            if !declarations.contains_key(db.database.as_str()) {
                return Err(format!(
                    "vector database {:?} has no database declaration",
                    db.database
                ));
            }
            if !seen_dbs.insert(db.database.as_str()) {
                return Err(format!("vector database {:?} is repeated", db.database));
            }
            if db.tables.is_empty() {
                return Err(format!(
                    "vector database {:?} declares no tables",
                    db.database
                ));
            }
            let mut seen_tables = HashSet::new();
            for table in &db.tables {
                if !valid_identifier(&table.name) || !seen_tables.insert(table.name.as_str()) {
                    return Err(format!(
                        "vector database {:?} has an invalid or repeated table {:?}",
                        db.database, table.name
                    ));
                }
                let Some(sem) = semantic_tables
                    .get(db.database.as_str())
                    .and_then(|m| m.get(table.name.as_str()))
                else {
                    return Err(format!(
                        "vector table {}.{} has no semantic table declaration",
                        db.database, table.name
                    ));
                };
                let cols: HashSet<&str> = sem.columns.iter().map(String::as_str).collect();
                if !valid_identifier(&table.id_column) || !cols.contains(table.id_column.as_str()) {
                    return Err(format!(
                        "vector table {}.{} has invalid or missing id column {:?}",
                        db.database, table.name, table.id_column
                    ));
                }
                if table.text_columns.is_empty() {
                    return Err(format!(
                        "vector table {}.{} declares no text columns",
                        db.database, table.name
                    ));
                }
                let mut seen_cols = HashSet::new();
                for c in &table.text_columns {
                    if !valid_identifier(c)
                        || !cols.contains(c.as_str())
                        || !seen_cols.insert(c.as_str())
                    {
                        return Err(format!(
                            "vector table {}.{} has invalid, missing, or repeated text column {:?}",
                            db.database, table.name, c
                        ));
                    }
                }
                for c in &table.time_columns {
                    if !valid_identifier(c) || !cols.contains(c.as_str()) {
                        return Err(format!(
                            "vector table {}.{} has invalid or missing time column {:?}",
                            db.database, table.name, c
                        ));
                    }
                }
                if let Some(join) = &table.time_join {
                    let joined = semantic_tables
                        .get(db.database.as_str())
                        .and_then(|m| m.get(join.table.as_str()));
                    let Some(joined) = joined else {
                        return Err(format!(
                            "vector table {}.{} has an invalid chronological join",
                            db.database, table.name
                        ));
                    };
                    let jcols: HashSet<&str> = joined.columns.iter().map(String::as_str).collect();
                    if !cols.contains(join.local_column.as_str())
                        || !jcols.contains(join.foreign_column.as_str())
                        || join.time_columns.is_empty()
                    {
                        return Err(format!(
                            "vector table {}.{} has an invalid chronological join",
                            db.database, table.name
                        ));
                    }
                    for c in &join.time_columns {
                        if !valid_identifier(c) || !jcols.contains(c.as_str()) {
                            return Err(format!(
                                "vector table {}.{} has invalid joined time column {:?}",
                                db.database, table.name, c
                            ));
                        }
                    }
                }
                if let Some(ch) = &table.chunking {
                    if ch.max_chars.is_none() && ch.overlap_chars.is_none() {
                        return Err(format!(
                            "vector table {}.{} has empty chunking hints",
                            db.database, table.name
                        ));
                    }
                    if let Some(mc) = ch.max_chars
                        && mc <= 0
                    {
                        return Err(format!(
                            "vector table {}.{} max_chars must be positive",
                            db.database, table.name
                        ));
                    }
                    if let Some(oc) = ch.overlap_chars
                        && oc < 0
                    {
                        return Err(format!(
                            "vector table {}.{} overlap_chars must not be negative",
                            db.database, table.name
                        ));
                    }
                    if let (Some(mc), Some(oc)) = (ch.max_chars, ch.overlap_chars)
                        && oc >= mc
                    {
                        return Err(format!(
                            "vector table {}.{} overlap_chars must be smaller than max_chars",
                            db.database, table.name
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

impl Semantic {
    pub fn valid_for(&self, source: &str) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "{source} semantic version is {}, want 1",
                self.version
            ));
        }
        if self.attachment != ATTACHMENT_ON_DEMAND && self.attachment != ATTACHMENT_RESIDENT {
            return Err(format!(
                "{source} attachment is {:?}, want {:?} or {:?}",
                self.attachment, ATTACHMENT_RESIDENT, ATTACHMENT_ON_DEMAND
            ));
        }
        if self.description.trim().is_empty() {
            return Err(format!("{source} has no description"));
        }
        if self.tables.is_empty() {
            return Err(format!("{source} describes no tables"));
        }
        let mut serves_questions = !self.questions.is_empty();
        let mut seen = HashSet::new();
        for table in &self.tables {
            if !valid_identifier(&table.name) || !seen.insert(table.name.as_str()) {
                return Err(format!(
                    "{source} has an invalid or repeated table {:?}",
                    table.name
                ));
            }
            if table.description.trim().is_empty() || table.columns.is_empty() {
                return Err(format!(
                    "table {} needs a description and columns",
                    table.name
                ));
            }
            serves_questions = serves_questions || !table.questions.is_empty();
            let mut cols = HashSet::new();
            for col in &table.columns {
                if !valid_identifier(col) || !cols.insert(col.as_str()) {
                    return Err(format!(
                        "table {} has an invalid or repeated column {:?}",
                        table.name, col
                    ));
                }
                if col.eq_ignore_ascii_case(PROVENANCE_COLUMN) {
                    return Err(format!(
                        "table {} declares the reserved column {:?}, which carries row provenance",
                        table.name, col
                    ));
                }
            }
        }
        if !serves_questions {
            return Err(format!("{source} declares no questions it serves"));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
struct InstalledPackage {
    #[serde(default)]
    schema: i64,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    source: String,
}

fn read_installed_package(directory: &str) -> Option<InstalledPackage> {
    let raw = fs::read(Path::new(directory).join(MANIFEST_FILENAME)).ok()?;
    serde_json::from_slice(&raw).ok()
}

fn executable_package(directory: &str) -> bool {
    read_installed_package(directory).is_some_and(|m| m.schema == 1 && m.kind == "executable")
}

fn bundled_package(directory: &str) -> bool {
    read_installed_package(directory).is_some_and(|m| m.source == BUNDLED_SOURCE)
}

pub fn discover(root: &str) -> (Vec<Descriptor>, Vec<String>) {
    let (names, mut warnings) = plugin_directories(root);
    let mut found = Vec::new();
    for name in names {
        let directory = Path::new(root).join(&name).display().to_string();
        if executable_package(&directory) {
            continue;
        }
        match inspect_all(&name, &directory) {
            Ok(descriptors) => found.extend(descriptors),
            Err(err) => warnings.push(format!("plugin {name} is unavailable: {err}")),
        }
    }
    let (mut found, schema_warnings) = resolve_schemas(found);
    warnings.extend(schema_warnings);
    found.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.database_name.cmp(&b.database_name))
    });
    (found, warnings)
}

fn plugin_directories(root: &str) -> (Vec<String>, Vec<String>) {
    if root.trim().is_empty() {
        return (Vec::new(), Vec::new());
    }
    let entries = match fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return (Vec::new(), Vec::new()),
        Err(e) => {
            return (
                Vec::new(),
                vec![format!("plugins could not be discovered: {e}")],
            );
        }
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        if let Ok(ft) = entry.file_type()
            && ft.is_dir()
            && let Some(name) = entry.file_name().to_str()
            && valid_plugin_name(name)
        {
            names.push(name.to_string());
        }
    }
    names.sort();
    (names, Vec::new())
}

pub fn inspect_all(name: &str, directory: &str) -> Result<Vec<Descriptor>, String> {
    if !valid_plugin_name(name) {
        return Err(format!("invalid plugin name {:?}", name));
    }
    let manifest_path = Path::new(directory).join(PACKAGE_FILENAME);
    match fs::read(&manifest_path) {
        Ok(raw) => {
            if federated(&raw)? {
                let manifest = read_manifest(&manifest_path)?;
                if manifest.name != name {
                    return Err(format!(
                        "{PACKAGE_FILENAME} names plugin {:?}, not directory {:?}",
                        manifest.name, name
                    ));
                }
                let multiple = manifest.databases.len() > 1;
                let mut descriptors = Vec::with_capacity(manifest.databases.len());
                for decl in &manifest.databases {
                    let semantic = manifest.semantic_for(&decl.name).unwrap_or_default();
                    let source = if multiple {
                        format!("plugin:{name}/{}", decl.name)
                    } else {
                        format!("plugin:{name}")
                    };
                    descriptors.push(Descriptor {
                        name: name.to_string(),
                        directory: directory.to_string(),
                        database: Path::new(directory).join(&decl.path).display().to_string(),
                        database_name: decl.name.clone(),
                        schema: decl.alias.clone(),
                        retention: decl.retention.clone(),
                        semantic,
                        vector_tables: manifest.vector_for(&decl.name),
                        manifest: Some(manifest.clone()),
                        source_label: source,
                    });
                }
                return Ok(descriptors);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("read {PACKAGE_FILENAME}: {e}")),
    }

    let semantic = read_semantic(&Path::new(directory).join(SEMANTIC_FILENAME))?;
    let database = sole_database(directory)?;
    Ok(vec![Descriptor {
        name: name.to_string(),
        directory: directory.to_string(),
        database,
        database_name: String::new(),
        schema: schema_name(name),
        retention: String::new(),
        semantic,
        vector_tables: Vec::new(),
        manifest: None,
        source_label: String::new(),
    }])
}

fn federated(raw: &[u8]) -> Result<bool, String> {
    let shape: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(raw).map_err(|e| format!("parse {PACKAGE_FILENAME}: {e}"))?;
    Ok([
        "databases",
        "binary",
        "semantic",
        "vector",
        "verbs",
        "capabilities",
    ]
    .iter()
    .any(|part| shape.get(*part).is_some_and(|v| !v.is_null())))
}

fn read_manifest(path: &Path) -> Result<Manifest, String> {
    let raw = fs::read(path).map_err(|e| format!("read {PACKAGE_FILENAME}: {e}"))?;
    let mut de = serde_json::Deserializer::from_slice(&raw);
    let manifest =
        Manifest::deserialize(&mut de).map_err(|e| format!("parse {PACKAGE_FILENAME}: {e}"))?;
    // Ensure no trailing JSON value
    let tail = serde_json::Value::deserialize(&mut de);
    if tail.is_ok() {
        return Err(format!(
            "parse {PACKAGE_FILENAME}: contains more than one JSON value"
        ));
    }
    manifest
        .valid()
        .map_err(|e| format!("parse {PACKAGE_FILENAME}: {e}"))?;
    Ok(manifest)
}

fn disambiguate_schemas(descriptors: &mut [Descriptor]) {
    let counts = schema_counts(descriptors);
    for d in descriptors.iter_mut() {
        if d.manifest.is_some() || counts.get(&d.schema).copied().unwrap_or(0) < 2 {
            continue;
        }
        let digest = Sha256::digest(d.name.as_bytes());
        d.schema.push_str(&format!(
            "_{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        ));
    }
}

fn schema_counts(descriptors: &[Descriptor]) -> HashMap<String, usize> {
    let mut counts = HashMap::new();
    for d in descriptors {
        *counts.entry(d.schema.clone()).or_insert(0) += 1;
    }
    counts
}

fn resolve_schemas(mut descriptors: Vec<Descriptor>) -> (Vec<Descriptor>, Vec<String>) {
    disambiguate_schemas(&mut descriptors);
    let counts = schema_counts(&descriptors);
    let mut claims: BTreeMap<String, Vec<Descriptor>> = BTreeMap::new();
    let mut found = Vec::new();
    for d in descriptors {
        if counts.get(&d.schema).copied().unwrap_or(0) < 2 {
            found.push(d);
        } else {
            claims.entry(d.schema.clone()).or_default().push(d);
        }
    }
    let mut warnings = Vec::new();
    for (alias, claimants) in claims {
        let (kept, evicted) = settle_claim(claimants);
        match kept {
            None => warnings.push(format!(
                "plugin attach alias {:?} is declared by {}; those plugins are unavailable",
                alias,
                plugin_names(&evicted).join(", ")
            )),
            Some(k) => {
                warnings.push(format!(
                    "plugin attach alias {:?} belongs to the bundled {} plugin; {} is unavailable",
                    alias,
                    k.name,
                    plugin_names(&evicted).join(", ")
                ));
                found.push(k);
            }
        }
    }
    (found, warnings)
}

fn settle_claim(claimants: Vec<Descriptor>) -> (Option<Descriptor>, Vec<Descriptor>) {
    let mut bundled = Vec::new();
    let mut others = Vec::new();
    for c in claimants {
        if bundled_package(&c.directory) {
            bundled.push(c);
        } else {
            others.push(c);
        }
    }
    if bundled.len() != 1 {
        let mut all = bundled;
        all.extend(others);
        return (None, all);
    }
    (Some(bundled.remove(0)), others)
}

fn plugin_names(descriptors: &[Descriptor]) -> Vec<String> {
    let mut names = Vec::new();
    for d in descriptors {
        if !names.contains(&d.name) {
            names.push(d.name.clone());
        }
    }
    names.sort();
    names
}

fn sole_database(directory: &str) -> Result<String, String> {
    let entries = fs::read_dir(directory).map_err(|e| e.to_string())?;
    let mut dbs = Vec::new();
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let path = entry.path();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{}", s.to_lowercase()))
            .unwrap_or_default();
        if ext == ".db" || ext == ".sqlite" || ext == ".sqlite3" {
            dbs.push(path.display().to_string());
        }
    }
    dbs.sort();
    if dbs.len() != 1 {
        return Err(format!(
            "expected one .db or .sqlite database, found {}",
            dbs.len()
        ));
    }
    Ok(dbs.remove(0))
}

/// Parses `semantic.yaml` with strict known-field validation without a third-party YAML crate.
pub fn read_semantic(path: &Path) -> Result<Semantic, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("read {SEMANTIC_FILENAME}: open {}: {e}", path.display()))?;
    let mut sem = Semantic::default();
    let mut current_table: Option<usize> = None;
    let mut list_target: Option<&'static str> = None; // "questions" or "columns"

    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indent = raw_line.len() - raw_line.trim_start_matches(' ').len();
        if indent == 0 {
            current_table = None;
        }
        if let Some(rest) = trimmed.strip_prefix("- name:") {
            let name = parse_yaml_scalar(rest);
            sem.tables.push(SemanticTable {
                name,
                ..Default::default()
            });
            current_table = Some(sem.tables.len() - 1);
            list_target = None;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            let val = parse_yaml_scalar(rest);
            match (current_table, list_target) {
                (Some(idx), Some("questions")) => sem.tables[idx].questions.push(val),
                (Some(idx), Some("columns")) => sem.tables[idx].columns.push(val),
                (None, Some("questions")) => sem.questions.push(val),
                _ => {
                    return Err(format!(
                        "parse {SEMANTIC_FILENAME}: unexpected list item {trimmed:?}"
                    ));
                }
            }
            continue;
        }
        list_target = None;
        let Some((k, v)) = trimmed.split_once(':') else {
            return Err(format!(
                "parse {SEMANTIC_FILENAME}: invalid line {trimmed:?}"
            ));
        };
        let key = k.trim();
        let val = v.trim();
        if let Some(idx) = current_table {
            match key {
                "name" => sem.tables[idx].name = parse_yaml_scalar(val),
                "description" => sem.tables[idx].description = parse_yaml_scalar(val),
                "questions" => {
                    if val.is_empty() {
                        list_target = Some("questions");
                    } else {
                        sem.tables[idx].questions = parse_yaml_inline_list(val)?;
                    }
                }
                "columns" => {
                    if val.is_empty() {
                        list_target = Some("columns");
                    } else {
                        sem.tables[idx].columns = parse_yaml_inline_list(val)?;
                    }
                }
                _ => {
                    return Err(format!(
                        "parse {SEMANTIC_FILENAME}: field {key} not found in type plugin.SemanticTable"
                    ));
                }
            }
        } else {
            match key {
                "version" => {
                    sem.version = val.parse::<i64>().map_err(|e| {
                        format!("parse {SEMANTIC_FILENAME}: invalid version {val:?}: {e}")
                    })?;
                }
                "attachment" => sem.attachment = parse_yaml_scalar(val),
                "description" => sem.description = parse_yaml_scalar(val),
                "custody" => {
                    sem.custody = val.parse::<bool>().map_err(|e| {
                        format!("parse {SEMANTIC_FILENAME}: invalid custody {val:?}: {e}")
                    })?;
                }
                "questions" => {
                    if val.is_empty() {
                        list_target = Some("questions");
                    } else {
                        sem.questions = parse_yaml_inline_list(val)?;
                    }
                }
                "tables" => {
                    if !val.is_empty() && val != "[]" {
                        return Err(format!(
                            "parse {SEMANTIC_FILENAME}: invalid inline tables {val:?}"
                        ));
                    }
                }
                _ => {
                    return Err(format!(
                        "parse {SEMANTIC_FILENAME}: field {key} not found in type plugin.Semantic"
                    ));
                }
            }
        }
    }

    if sem.attachment.is_empty() {
        sem.attachment = ATTACHMENT_ON_DEMAND.to_string();
    }
    sem.valid_for(SEMANTIC_FILENAME)?;
    Ok(sem)
}

fn parse_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        if let Ok(decoded) = serde_json::from_str::<String>(s) {
            return decoded;
        }
        return s[1..s.len() - 1].to_string();
    }
    if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        return s[1..s.len() - 1].replace("''", "'");
    }
    s.to_string()
}

fn parse_yaml_inline_list(raw: &str) -> Result<Vec<String>, String> {
    let s = raw.trim();
    let Some(inner) = s.strip_prefix('[').and_then(|x| x.strip_suffix(']')) else {
        return Err(format!(
            "parse {SEMANTIC_FILENAME}: expected list, got {s:?}"
        ));
    };
    let inner = inner.trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    for ch in inner.chars() {
        if escape {
            cur.push(ch);
            escape = false;
            continue;
        }
        if let Some(q) = quote {
            if q == '"' && ch == '\\' {
                cur.push(ch);
                escape = true;
                continue;
            }
            cur.push(ch);
            if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                cur.push(ch);
            }
            ',' => {
                items.push(parse_yaml_scalar(&cur));
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    if !cur.trim().is_empty() {
        items.push(parse_yaml_scalar(&cur));
    }
    Ok(items)
}

pub fn referenced(statement: &str, candidates: &[Descriptor]) -> Vec<Descriptor> {
    let mut hits: Vec<(usize, Descriptor)> = Vec::new();
    for candidate in candidates {
        let escaped = regex::escape(&candidate.schema);
        let pat = Regex::new(&format!(r#"(?i)(?:\b{escaped}\b|"{escaped}")\s*\."#)).unwrap();
        if let Some(m) = pat.find(statement) {
            hits.push((m.start(), candidate.clone()));
        }
    }
    hits.sort_by_key(|(pos, _)| *pos);
    hits.into_iter().map(|(_, d)| d).collect()
}

pub fn validate(descriptor: Descriptor) -> Result<PluginDatabase, String> {
    let uri = database_uri(&descriptor.database);
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| format!("open plugin {} read-only: {e}", descriptor.name))?;
    conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}; PRAGMA query_only = 1;"
    ))
    .map_err(|e| format!("open plugin {} read-only: {e}", descriptor.name))?;

    let actual =
        inspect_tables(&conn).map_err(|e| format!("inspect plugin {}: {e}", descriptor.name))?;

    let mut shadows = HashSet::new();
    for (name, table) in &actual {
        if table.fts5 {
            for s in fts5_shadow_tables(name) {
                shadows.insert(s);
            }
        }
    }

    let mut declared: HashMap<&str, &SemanticTable> = HashMap::new();
    for table in &descriptor.semantic.tables {
        declared.insert(table.name.as_str(), table);
    }

    let mut orphans = Vec::new();
    // Deterministic iteration via BTreeMap
    for (name, inspected) in &actual {
        if is_hidden_table(name) || shadows.contains(&name.to_lowercase()) {
            continue;
        }
        let Some(table) = declared.get(name.as_str()) else {
            orphans.push(name.clone());
            continue;
        };
        if inspected.columns != table.columns {
            return Err(format!(
                "semantic layer columns for {name} are [{}] but the database has [{}]",
                table.columns.join(" "),
                inspected.columns.join(" ")
            ));
        }
    }
    orphans.sort();

    // Check missing declared tables in deterministic order
    for table in &descriptor.semantic.tables {
        if is_hidden_table(&table.name) || shadows.contains(&table.name.to_lowercase()) {
            continue;
        }
        if !actual.contains_key(&table.name) {
            return Err(format!(
                "semantic layer describes missing database table {}",
                table.name
            ));
        }
    }

    for vt in &descriptor.vector_tables {
        let Some(inspected) = actual.get(&vt.name) else {
            return Err(format!(
                "vector layer describes missing database table {}",
                vt.name
            ));
        };
        let cols: HashSet<&str> = inspected.columns.iter().map(String::as_str).collect();
        if !cols.contains(vt.id_column.as_str()) {
            return Err(format!(
                "vector layer id column {}.{} is missing from the database",
                vt.name, vt.id_column
            ));
        }
        for col in &vt.text_columns {
            if !cols.contains(col.as_str()) {
                return Err(format!(
                    "vector layer text column {}.{} is missing from the database",
                    vt.name, col
                ));
            }
        }
    }

    let mut tables = Vec::with_capacity(descriptor.semantic.tables.len());
    for table in &descriptor.semantic.tables {
        if is_hidden_table(&table.name) || shadows.contains(&table.name.to_lowercase()) {
            continue;
        }
        tables.push(PluginTable {
            name: table.name.clone(),
            columns: table.columns.clone(),
            description: table.description.clone(),
            questions: table.questions.clone(),
            fts5: actual.get(&table.name).is_some_and(|i| i.fts5),
        });
    }

    Ok(PluginDatabase {
        descriptor,
        tables,
        orphans,
    })
}

struct InspectedTable {
    columns: Vec<String>,
    fts5: bool,
}

fn inspect_tables(conn: &Connection) -> Result<BTreeMap<String, InspectedTable>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT name, sql FROM sqlite_schema \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            let name: String = row.get(0)?;
            let ddl: Option<String> = row.get(1)?;
            Ok((name, ddl.unwrap_or_default()))
        })
        .map_err(|e| e.to_string())?;

    let mut actual = BTreeMap::new();
    for item in rows {
        let (name, ddl) = item.map_err(|e| e.to_string())?;
        actual.insert(
            name,
            InspectedTable {
                columns: Vec::new(),
                fts5: is_fts5_ddl(&ddl),
            },
        );
    }

    let names: Vec<String> = actual.keys().cloned().collect();
    for name in names {
        let mut p = conn
            .prepare(&format!("PRAGMA table_info({})", quote_identifier(&name)))
            .map_err(|e| e.to_string())?;
        let cols = p
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        if let Some(entry) = actual.get_mut(&name) {
            entry.columns = cols;
        }
    }
    Ok(actual)
}

pub fn database_uri(path: &str) -> String {
    let abs: PathBuf = std::path::absolute(Path::new(path)).unwrap_or_else(|_| PathBuf::from(path));
    let mut encoded = String::with_capacity(abs.as_os_str().len() + 32);
    encoded.push_str("file:");
    for b in abs.to_string_lossy().as_bytes() {
        match *b {
            b'?' => encoded.push_str("%3F"),
            b'#' => encoded.push_str("%23"),
            b'%' => encoded.push_str("%25"),
            b' ' => encoded.push_str("%20"),
            _ => encoded.push(*b as char),
        }
    }
    encoded.push_str("?mode=ro");
    encoded
}

pub fn compose(base: QuerySchema, databases: &[PluginDatabase]) -> QuerySchema {
    let mut schema = base;
    for db in databases {
        for table in &db.tables {
            let mut questions = db.descriptor.semantic.questions.clone();
            questions.extend(table.questions.clone());
            schema.tables.push(QueryTable {
                name: format!("{}.{}", db.descriptor.schema, table.name),
                columns: table.columns.clone(),
                description: format!(
                    "{} {}",
                    db.descriptor.semantic.description, table.description
                ),
                questions,
                database: db.descriptor.source(),
                fts5: table.fts5,
            });
        }
    }
    schema
}

pub fn attach(conn: &Connection, databases: &[PluginDatabase]) -> Result<Vec<String>, String> {
    let mut attached = Vec::with_capacity(databases.len());
    for db in databases {
        let sql = format!(
            "ATTACH DATABASE ?1 AS {}",
            quote_identifier(&db.descriptor.schema)
        );
        if let Err(err) = conn.execute(&sql, [&db.read_only_uri()]) {
            let _ = detach(conn, &attached);
            return Err(format!(
                "attach plugin {} database {} read-only: {err}",
                db.descriptor.name,
                db.descriptor.database_label()
            ));
        }
        attached.push(db.descriptor.schema.clone());
    }
    Ok(attached)
}

pub fn detach(conn: &Connection, schemas: &[String]) -> Result<(), String> {
    let mut errs = Vec::new();
    for schema in schemas.iter().rev() {
        let sql = format!("DETACH DATABASE {}", quote_identifier(schema));
        if let Err(err) = conn.execute(&sql, []) {
            errs.push(format!("detach database {schema}: {err}"));
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(errs.join("\n"))
    }
}

pub fn schema_name(name: &str) -> String {
    let mut b = String::from("plugin_");
    for ch in name.chars() {
        if ch.is_alphabetic() || ch.is_numeric() || ch == '_' {
            b.push(ch);
        } else {
            b.push('_');
        }
    }
    b
}

pub fn valid_plugin_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('.') {
        return false;
    }
    name.chars()
        .all(|c| c.is_alphabetic() || c.is_numeric() || matches!(c, '-' | '_' | '.'))
}

pub fn valid_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|c| c.is_alphabetic() || c.is_numeric() || c == '_')
}

fn safe_manifest_file(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return false;
    }
    Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|base| base == name)
}

/// Checks whether `roca-ops` has started DATA-2 memory custody migration (writer fence).
pub fn memory_custody_writer_fenced(ops_path: &str) -> Result<bool, String> {
    if !Path::new(ops_path).is_file() {
        return Ok(false);
    }
    let conn = Connection::open_with_flags(
        database_uri(ops_path),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|e| format!("open ops writer-fence read: {e}"))?;
    let _ = conn.execute_batch(&format!(
        "PRAGMA busy_timeout = {BUSY_TIMEOUT_MS}; PRAGMA query_only = 1;"
    ));
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'plugin_migrations')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    if !has_table {
        return Ok(false);
    }
    let state: Option<String> = conn
        .query_row(
            "SELECT state FROM plugin_migrations WHERE migration = 'data2_memory_custody'",
            [],
            |r| r.get(0),
        )
        .ok();
    Ok(state.is_some_and(|s| !s.is_empty() && s != "absent"))
}
