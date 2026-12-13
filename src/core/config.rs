//! Configuration path resolution, TOML reading, warnings, and surgical edits
//! matching `internal/provider/config` byte-for-byte.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use toml::Value as TomlValue;

use super::securefile;

pub const DIR_OWN: &str = ".roca";
pub const FILE_DB: &str = "roca.db";
pub const DIR_BACKUPS: &str = "backups";
pub const DIR_RUNNER: &str = "runner";
pub const ENV_DB_PATH: &str = "ROCA_DB_PATH";
pub const FILE_CONFIG: &str = "config.toml";
pub const ENV_CONFIG: &str = "ROCA_CONFIG";
pub const ENV_READ_ONLY: &str = "ROCA_READ_ONLY";

pub const LAYOUT_LEGACY_SERVING: &str = "legacy-serving";
pub const LAYOUT_SHADOW_EQUAL: &str = "shadow-equal";
pub const LAYOUT_CUTOVER: &str = "cutover";

pub const MAX_OVERSAMPLE: i64 = 100;
pub const MAX_RRF_K: u64 = 10_000;

#[derive(Debug, Clone, Default)]
pub struct ResolveInput {
    pub flag: String,
    pub env: String,
    pub home: String,
    pub config_env: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Paths {
    pub home: String,
    pub db: String,
    pub backups: String,
    pub runner: String,
    pub artifacts: String,
    pub remotes: String,
    pub config: String,
    pub reconciliation: String,
}

impl Paths {
    pub fn resolve(input: ResolveInput) -> Result<Self, String> {
        let named = if !input.flag.is_empty() {
            Some(input.flag.as_str())
        } else if !input.env.is_empty() {
            Some(input.env.as_str())
        } else {
            None
        };
        if let Some(raw) = named {
            let abs = abs_clean(Path::new(raw))
                .map_err(|e| format!("resolve the database path {raw:?}: {e}"))?;
            let dir = abs.parent().unwrap_or(Path::new("/")).to_path_buf();
            let mut p = Paths {
                db: abs.display().to_string(),
                backups: dir.join(DIR_BACKUPS).display().to_string(),
                ..Default::default()
            };
            in_data_dir(&mut p, &dir, &input);
            return Ok(p);
        }
        if input.home.is_empty() {
            return Err(format!(
                "I do not know where your HOME is: name the database with --db-path or with {ENV_DB_PATH}"
            ));
        }
        let own_dir = Path::new(&input.home).join(DIR_OWN);
        let mut p = Paths {
            db: own_dir.join(FILE_DB).display().to_string(),
            backups: own_dir.join(DIR_BACKUPS).display().to_string(),
            ..Default::default()
        };
        in_data_dir(&mut p, &own_dir, &input);
        Ok(p)
    }

    pub fn plugin_dir(&self) -> String {
        let root = if self.home.is_empty() {
            Path::new(&self.db)
                .parent()
                .unwrap_or(Path::new("."))
                .to_path_buf()
        } else {
            Path::new(&self.home).join(DIR_OWN)
        };
        root.join("plugins").display().to_string()
    }
}

fn in_data_dir(paths: &mut Paths, data_dir: &Path, input: &ResolveInput) {
    paths.home = input.home.clone();
    paths.runner = data_dir.join(DIR_RUNNER).display().to_string();
    let state_root = if input.home.is_empty() {
        data_dir.to_path_buf()
    } else {
        Path::new(&input.home).join(DIR_OWN)
    };
    paths.artifacts = state_root.join("artifacts.json").display().to_string();
    paths.remotes = state_root.join("remotes.json").display().to_string();
    paths.config = if !input.config_env.is_empty() {
        input.config_env.clone()
    } else {
        data_dir.join(FILE_CONFIG).display().to_string()
    };
    paths.reconciliation = data_dir.join("reconciliation.json").display().to_string();
}

fn abs_clean(path: &Path) -> Result<PathBuf, std::io::Error> {
    let abs = std::path::absolute(path)?;
    let mut clean = PathBuf::new();
    for part in abs.components() {
        if part == Component::ParentDir {
            clean.pop();
        } else {
            clean.push(part);
        }
    }
    Ok(clean)
}

pub fn read_only_env(val: &str) -> bool {
    !matches!(
        val.trim().to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChangeKind {
    #[serde(rename = "set")]
    SetValue,
    #[serde(rename = "prepend-unique")]
    PrependUnique,
    #[serde(rename = "replace-table")]
    ReplaceTable,
    #[serde(rename = "replace-list-value")]
    ReplaceListValue,
    #[serde(rename = "remove-list-value")]
    RemoveListValue,
    #[serde(rename = "delete-table")]
    DeleteTable,
    #[serde(rename = "delete-value")]
    DeleteValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Field {
    #[serde(rename = "Key")]
    pub key: String,
    #[serde(rename = "Value")]
    pub value: Option<JsonValue>,
    #[serde(rename = "ValueFrom")]
    pub value_from: String,
    #[serde(rename = "Fallback")]
    pub fallback: Option<JsonValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    #[serde(rename = "Kind")]
    pub kind: ChangeKind,
    #[serde(rename = "Table")]
    pub table: String,
    #[serde(rename = "Key")]
    pub key: String,
    #[serde(rename = "Value")]
    pub value: Option<JsonValue>,
    #[serde(rename = "Old")]
    pub old: String,
    #[serde(rename = "Default")]
    pub default: Option<Vec<String>>,
    #[serde(rename = "Fields")]
    pub fields: Option<Vec<Field>>,
}

impl Change {
    pub fn set_value(table: impl Into<String>, key: impl Into<String>, value: JsonValue) -> Self {
        Self {
            kind: ChangeKind::SetValue,
            table: table.into(),
            key: key.into(),
            value: Some(value),
            old: String::new(),
            default: None,
            fields: None,
        }
    }

    pub fn prepend_unique(
        table: impl Into<String>,
        key: impl Into<String>,
        value: impl Into<String>,
        default: Vec<String>,
    ) -> Self {
        Self {
            kind: ChangeKind::PrependUnique,
            table: table.into(),
            key: key.into(),
            value: Some(JsonValue::String(value.into())),
            old: String::new(),
            default: Some(default),
            fields: None,
        }
    }

    pub fn replace_table(table: impl Into<String>, fields: Option<Vec<Field>>) -> Self {
        Self {
            kind: ChangeKind::ReplaceTable,
            table: table.into(),
            key: String::new(),
            value: None,
            old: String::new(),
            default: None,
            fields,
        }
    }

    pub fn list_change(
        kind: ChangeKind,
        table: impl Into<String>,
        key: impl Into<String>,
        old: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            table: table.into(),
            key: key.into(),
            value: Some(JsonValue::String(value.into())),
            old: old.into(),
            default: None,
            fields: None,
        }
    }

    pub fn delete_table(table: impl Into<String>) -> Self {
        Self {
            kind: ChangeKind::DeleteTable,
            table: table.into(),
            key: String::new(),
            value: None,
            old: String::new(),
            default: None,
            fields: None,
        }
    }

    pub fn delete_value(table: impl Into<String>, key: impl Into<String>) -> Self {
        Self {
            kind: ChangeKind::DeleteValue,
            table: table.into(),
            key: key.into(),
            value: None,
            old: String::new(),
            default: None,
            fields: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct QueryConfig {
    pub timeout_ms: i64,
    pub timeout_set: bool,
    pub oversample: i64,
    pub oversample_set: bool,
    pub rrf_k: i64,
    pub rrf_k_set: bool,
    pub min_vector_score: f64,
    pub min_vector_score_set: bool,
    pub max_rare_terms: i64,
    pub max_rare_terms_set: bool,
    pub parallel_legs: bool,
    pub parallel_legs_set: bool,
    pub templates: Vec<String>,
    pub templates_off: bool,
    pub templates_set: bool,
}

#[derive(Debug, Clone)]
pub struct FeaturesConfig {
    pub strict_input: bool,
    pub ask_missing_referent: bool,
    pub plugins: bool,
    pub vector: bool,
    pub vector_consent: bool,
    pub cron: bool,
    pub artifact_refresh: bool,
    pub roca_ops: bool,
    pub release_redirects: bool,
}

impl Default for FeaturesConfig {
    fn default() -> Self {
        Self {
            strict_input: true,
            ask_missing_referent: true,
            plugins: false,
            vector: false,
            vector_consent: false,
            cron: false,
            artifact_refresh: false,
            roca_ops: false,
            release_redirects: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LayoutConfig {
    pub serving: String,
}

impl Default for LayoutConfig {
    fn default() -> Self {
        Self {
            serving: LAYOUT_LEGACY_SERVING.to_string(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct RemoteSource {
    pub machine: String,
    pub root: String,
}

#[derive(Debug, Clone, Default)]
pub struct ProviderConfig {
    pub table_name: String,
    pub base_url: String,
    pub command: Vec<String>,
    pub model: String,
    pub models: Vec<String>,
    pub response_format: String,
    pub timeout_seconds: i64,
    pub retired_credential: bool,
    pub keep_alive: String,
    pub think: bool,
    pub values: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default)]
pub struct ModelsConfig {
    pub order: Option<Vec<String>>,
    pub interpret_order: Vec<String>,
    pub explore_order: Vec<String>,
    pub timeout_ms: i64,
    pub probe_ms: i64,
    pub providers: BTreeMap<String, ProviderConfig>,
}

#[derive(Debug, Clone, Default)]
pub struct ConfigFile {
    pub path: String,
    pub exists: bool,
    pub models: ModelsConfig,
    pub query: QueryConfig,
    pub features: FeaturesConfig,
    pub layout: LayoutConfig,
    pub remote_sources: Vec<RemoteSource>,
    pub warnings: Vec<String>,
    defaults: BTreeMap<String, TomlValue>,
}

impl ConfigFile {
    pub fn load(path: &str) -> Result<Self, String> {
        let mut file = ConfigFile {
            path: path.to_string(),
            features: FeaturesConfig::default(),
            layout: LayoutConfig::default(),
            ..Default::default()
        };
        let raw = match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(file),
            Err(e) => return Err(format!("read the configuration at {path}: {e}")),
        };
        file.exists = true;
        let doc: toml::Table = toml::from_str(&raw)
            .map_err(|e| format!("the configuration at {path} is not valid TOML: {e}"))?;

        if let Some(TomlValue::Table(d)) = doc.get("defaults") {
            for (k, v) in d {
                file.defaults.insert(k.clone(), v.clone());
            }
        }
        if let Some(TomlValue::Table(m)) = doc.get("models") {
            file.models = read_models(m, path, &mut file.warnings);
        }
        for (name, provider) in &file.models.providers {
            for placeholder in command_placeholders(&provider.command) {
                if placeholder == "prompt" {
                    continue;
                }
                if !provider.values.contains_key(&placeholder) {
                    return Err(format!(
                        "provider {name:?} command in {path} uses unknown placeholder {{{placeholder}}}; declare {placeholder} under models.{name}"
                    ));
                }
            }
        }
        if let Some(TomlValue::Table(q)) = doc.get("query") {
            file.query = read_query(q, path, &mut file.warnings)?;
        }
        if let Some(TomlValue::Table(f)) = doc.get("features") {
            file.features = read_features(f, path, &mut file.warnings);
        }
        if let Some(TomlValue::Table(l)) = doc.get("layout") {
            file.layout = read_layout(l, path, &mut file.warnings);
        }
        if let Some(TomlValue::Table(s)) = doc.get("sources") {
            file.remote_sources = read_remote_sources(s, path, &mut file.warnings);
        }
        Ok(file)
    }

    pub fn default_str(&self, key: &str) -> String {
        self.defaults
            .get(key)
            .map(toml_as_string)
            .unwrap_or_default()
    }

    pub fn default_list(&self, key: &str) -> Vec<String> {
        self.defaults
            .get(key)
            .map(toml_as_strings)
            .unwrap_or_default()
    }
}

pub fn normalize_provider_name(name: &str) -> String {
    name.trim().to_lowercase().replace('_', "-")
}

pub fn known_provider_key(key: &str) -> bool {
    matches!(
        key,
        "base_url"
            | "command"
            | "model"
            | "models"
            | "response_format"
            | "timeout_seconds"
            | "keep_alive"
            | "think"
            | "preset"
            | "api_key"
            | "api_key_env"
    )
}

pub fn unknown_key_warning(key: &str, path: &str) -> String {
    format!(
        "this version does not understand the key {key} of {path}: it is ignored. Remove that line, or check `roca doctor` for the keys this version does understand"
    )
}

fn invalid_value(key: &str, path: &str, want: &str) -> String {
    format!(
        "the key {key} of {path} is not {want}: it is ignored and the built-in default applies. Correct that line, or check `roca doctor` for the values this version accepts"
    )
}

fn retired_provider_key(provider: &str, key: &str, path: &str) -> String {
    format!(
        "models.{provider}.{key} in {path} belongs to a retired HTTP/credential transport: it is ignored; models authenticate through their own local CLIs"
    )
}

static COMMAND_PLACEHOLDER_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{([A-Za-z_][A-Za-z0-9_-]*)\}").unwrap());

pub fn command_placeholders(command: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for arg in command {
        for caps in COMMAND_PLACEHOLDER_RE.captures_iter(arg) {
            if let Some(m) = caps.get(1) {
                out.push(m.as_str().to_string());
            }
        }
    }
    out
}

fn read_models(section: &toml::Table, path: &str, warnings: &mut Vec<String>) -> ModelsConfig {
    let mut models = ModelsConfig::default();
    let mut keys: Vec<&String> = section.keys().collect();
    keys.sort();
    for key in keys {
        let value = &section[key];
        if let TomlValue::Table(table) = value {
            let name = normalize_provider_name(key);
            let mut provider = read_provider(table, &name, path, warnings);
            provider.table_name = key.clone();
            models.providers.insert(name, provider);
            continue;
        }
        match key.as_str() {
            "order" => models.order = read_strings_opt(value),
            "interpret_order" => models.interpret_order = read_strings(value),
            "explore_order" => models.explore_order = read_strings(value),
            "timeout_ms" => models.timeout_ms = read_int(value),
            "probe_ms" => models.probe_ms = read_int(value),
            _ => warnings.push(unknown_key_warning(&format!("models.{key}"), path)),
        }
    }
    models
}

fn read_provider(
    table: &toml::Table,
    name: &str,
    path: &str,
    warnings: &mut Vec<String>,
) -> ProviderConfig {
    let mut cfg = ProviderConfig::default();
    if let Some(v) = table.get("command") {
        cfg.command = read_strings(v);
    }
    if let Some(v) = table.get("models") {
        cfg.models = read_strings(v);
    }
    let mut keys: Vec<&String> = table.keys().collect();
    keys.sort();
    for key in keys {
        let val = &table[key];
        let text = val.as_str().unwrap_or("").to_string();
        if !matches!(
            key.as_str(),
            "command" | "models" | "api_key" | "api_key_env" | "preset" | "base_url"
        ) {
            cfg.values.insert(key.clone(), template_string(val));
        }
        match key.as_str() {
            "base_url" => {
                cfg.base_url = text;
                if name != "ollama" {
                    warnings.push(retired_provider_key(name, key, path));
                }
            }
            "command" | "models" => {}
            "model" => cfg.model = text,
            "response_format" => cfg.response_format = text,
            "timeout_seconds" => cfg.timeout_seconds = read_int(val),
            "preset" => {
                if !cfg.command.is_empty() {
                    cfg.values.insert(key.clone(), template_string(val));
                    continue;
                }
                cfg.retired_credential = true;
                warnings.push(retired_provider_key(name, key, path));
            }
            "api_key" | "api_key_env" => {
                cfg.retired_credential = true;
                warnings.push(retired_provider_key(name, key, path));
            }
            "keep_alive" => cfg.keep_alive = text,
            "think" => cfg.think = val.as_bool().unwrap_or(false),
            _ => {}
        }
    }
    cfg
}

fn template_string(value: &TomlValue) -> String {
    match value {
        TomlValue::String(s) => s.clone(),
        TomlValue::Boolean(b) => b.to_string(),
        TomlValue::Integer(i) => i.to_string(),
        TomlValue::Float(f) => crate::interpretation::format_go_float(*f),
        other => serde_json::to_string(&toml_to_json(other)).unwrap_or_default(),
    }
}

fn read_query(
    section: &toml::Table,
    path: &str,
    warnings: &mut Vec<String>,
) -> Result<QueryConfig, String> {
    let mut q = QueryConfig::default();
    let mut keys: Vec<&String> = section.keys().collect();
    keys.sort();
    for key in keys {
        let val = &section[key];
        match key.as_str() {
            "timeout_ms" => match read_number(val) {
                Some(ms) if ms >= 0 => {
                    q.timeout_ms = ms;
                    q.timeout_set = true;
                }
                _ => warnings.push(invalid_value(
                    "query.timeout_ms",
                    path,
                    "a whole number of milliseconds, zero or more",
                )),
            },
            "oversample" => match read_number(val) {
                Some(v) if (1..=MAX_OVERSAMPLE).contains(&v) => {
                    q.oversample = v;
                    q.oversample_set = true;
                }
                _ => warnings.push(invalid_value(
                    "query.oversample",
                    path,
                    "a whole number from 1 to 100",
                )),
            },
            "rrf_k" => match read_number(val) {
                Some(v) if v >= 1 && (v as u64) <= MAX_RRF_K => {
                    q.rrf_k = v;
                    q.rrf_k_set = true;
                }
                _ => {
                    return Err(format!(
                        "the key query.rrf_k of {path} must be a whole number from 1 to {MAX_RRF_K}"
                    ));
                }
            },
            "min_vector_score" => match read_float(val) {
                Some(v) if v >= 0.0 => {
                    q.min_vector_score = v;
                    q.min_vector_score_set = true;
                }
                _ => warnings.push(invalid_value(
                    "query.min_vector_score",
                    path,
                    "a finite non-negative number",
                )),
            },
            "max_rare_terms" => match read_number(val) {
                Some(v) if v >= 1 => {
                    q.max_rare_terms = v;
                    q.max_rare_terms_set = true;
                }
                _ => warnings.push(invalid_value(
                    "query.max_rare_terms",
                    path,
                    "a whole number of 1 or more",
                )),
            },
            "parallel_legs" => match val.as_bool() {
                Some(b) => {
                    q.parallel_legs = b;
                    q.parallel_legs_set = true;
                }
                None => warnings.push(invalid_value("query.parallel_legs", path, "true or false")),
            },
            "templates" => match read_templates(val) {
                Some((off, list)) => {
                    q.templates_set = true;
                    q.templates_off = off;
                    q.templates = list;
                }
                None => {
                    return Err(format!(
                        "the key query.templates of {path} must be false or a non-empty list of question wrappers that each contain %s"
                    ));
                }
            },
            _ => warnings.push(unknown_key_warning(&format!("query.{key}"), path)),
        }
    }
    Ok(q)
}

fn read_templates(val: &TomlValue) -> Option<(bool, Vec<String>)> {
    match val {
        TomlValue::Boolean(false) => Some((true, Vec::new())),
        TomlValue::Boolean(true) => None,
        TomlValue::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let text = item.as_str()?.trim();
                if text.is_empty() || !text.contains("%s") {
                    return None;
                }
                out.push(text.to_string());
            }
            if out.is_empty() {
                None
            } else {
                Some((false, out))
            }
        }
        _ => None,
    }
}

fn read_features(section: &toml::Table, path: &str, warnings: &mut Vec<String>) -> FeaturesConfig {
    let mut f = FeaturesConfig::default();
    let mut keys: Vec<&String> = section.keys().collect();
    keys.sort();
    for key in keys {
        let target: Option<&mut bool> = match key.as_str() {
            "strict_input" => Some(&mut f.strict_input),
            "ask_missing_referent" => Some(&mut f.ask_missing_referent),
            "plugins" => Some(&mut f.plugins),
            "vector" => Some(&mut f.vector),
            "vector_consent" => Some(&mut f.vector_consent),
            "cron" => Some(&mut f.cron),
            "artifact_refresh" => Some(&mut f.artifact_refresh),
            "roca_ops" => Some(&mut f.roca_ops),
            "release_redirects" => Some(&mut f.release_redirects),
            _ => None,
        };
        let Some(slot) = target else {
            warnings.push(unknown_key_warning(&format!("features.{key}"), path));
            continue;
        };
        match section[key].as_bool() {
            Some(b) => *slot = b,
            None => warnings.push(invalid_value(
                &format!("features.{key}"),
                path,
                "true or false",
            )),
        }
    }
    f
}

fn read_layout(section: &toml::Table, path: &str, warnings: &mut Vec<String>) -> LayoutConfig {
    let mut layout = LayoutConfig::default();
    let mut keys: Vec<&String> = section.keys().collect();
    keys.sort();
    for key in keys {
        if key != "serving" {
            warnings.push(unknown_key_warning(&format!("layout.{key}"), path));
            continue;
        }
        let candidate = section[key].as_str().map(str::trim).unwrap_or("");
        if matches!(
            candidate,
            LAYOUT_LEGACY_SERVING | LAYOUT_SHADOW_EQUAL | LAYOUT_CUTOVER
        ) {
            layout.serving = candidate.to_string();
        } else {
            warnings.push(invalid_value(
                "layout.serving",
                path,
                "legacy-serving, shadow-equal, or cutover",
            ));
        }
    }
    layout
}

fn read_remote_sources(
    section: &toml::Table,
    path: &str,
    warnings: &mut Vec<String>,
) -> Vec<RemoteSource> {
    let mut keys: Vec<&String> = section.keys().collect();
    keys.sort();
    for key in keys {
        if key != "remote" {
            warnings.push(unknown_key_warning(&format!("sources.{key}"), path));
        }
    }
    let Some(remote_val) = section.get("remote") else {
        return Vec::new();
    };
    let TomlValue::Array(arr) = remote_val else {
        warnings.push(invalid_value(
            "sources.remote",
            path,
            "an array of tables with machine and root",
        ));
        return Vec::new();
    };
    let mut entries = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(t) = item.as_table() else {
            warnings.push(invalid_value(
                "sources.remote",
                path,
                "an array of tables with machine and root",
            ));
            return Vec::new();
        };
        entries.push(t);
    }
    let mut remotes = Vec::new();
    let mut seen = HashSet::new();
    for entry in entries {
        let mut ekeys: Vec<&String> = entry.keys().collect();
        ekeys.sort();
        for key in ekeys {
            if key != "machine" && key != "root" {
                warnings.push(unknown_key_warning(&format!("sources.remote.{key}"), path));
            }
        }
        let machine = entry
            .get("machine")
            .map(toml_as_string)
            .unwrap_or_default()
            .trim()
            .to_string();
        let root = entry
            .get("root")
            .map(toml_as_string)
            .unwrap_or_default()
            .trim()
            .to_string();
        if machine.is_empty() || root.is_empty() {
            warnings.push(invalid_value(
                "sources.remote",
                path,
                "a table with non-empty machine and root",
            ));
            continue;
        }
        if !seen.insert(machine.clone()) {
            warnings.push(invalid_value(
                "sources.remote.machine",
                path,
                "a machine name used once",
            ));
            continue;
        }
        remotes.push(RemoteSource { machine, root });
    }
    remotes
}

fn toml_as_string(v: &TomlValue) -> String {
    match v {
        TomlValue::String(s) => s.clone(),
        TomlValue::Integer(i) => i.to_string(),
        TomlValue::Float(f) => crate::interpretation::format_go_float(*f),
        TomlValue::Boolean(b) => b.to_string(),
        _ => String::new(),
    }
}

fn toml_as_strings(v: &TomlValue) -> Vec<String> {
    match v {
        TomlValue::Array(arr) => arr
            .iter()
            .map(toml_as_string)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        TomlValue::String(s) => {
            let text = s.trim();
            if text.is_empty() {
                return Vec::new();
            }
            if text.starts_with('[') {
                if let Ok(decoded) = serde_json::from_str::<Vec<String>>(text) {
                    return decoded
                        .into_iter()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
                return Vec::new();
            }
            vec![text.to_string()]
        }
        _ => Vec::new(),
    }
}

fn read_strings_opt(v: &TomlValue) -> Option<Vec<String>> {
    let arr = v.as_array()?;
    let out = arr
        .iter()
        .filter_map(|item| item.as_str().map(str::trim))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    Some(out)
}

fn read_strings(v: &TomlValue) -> Vec<String> {
    read_strings_opt(v).unwrap_or_default()
}

fn read_int(v: &TomlValue) -> i64 {
    read_number(v).unwrap_or(0)
}

fn read_number(v: &TomlValue) -> Option<i64> {
    match v {
        TomlValue::Integer(i) => Some(*i),
        TomlValue::Float(f) => {
            if f.is_nan() || f.is_infinite() || *f != f.trunc() {
                None
            } else {
                Some(*f as i64)
            }
        }
        _ => None,
    }
}

fn read_float(v: &TomlValue) -> Option<f64> {
    match v {
        TomlValue::Integer(i) => Some(*i as f64),
        TomlValue::Float(f) if f.is_finite() => Some(*f),
        _ => None,
    }
}

fn toml_to_json(v: &TomlValue) -> JsonValue {
    match v {
        TomlValue::String(s) => JsonValue::String(s.clone()),
        TomlValue::Integer(i) => JsonValue::Number((*i).into()),
        TomlValue::Float(f) => serde_json::Number::from_f64(*f)
            .map(JsonValue::Number)
            .unwrap_or(JsonValue::Null),
        TomlValue::Boolean(b) => JsonValue::Bool(*b),
        TomlValue::Array(a) => JsonValue::Array(a.iter().map(toml_to_json).collect()),
        TomlValue::Table(t) => {
            let mut m = serde_json::Map::new();
            for (k, v) in t {
                m.insert(k.clone(), toml_to_json(v));
            }
            JsonValue::Object(m)
        }
        TomlValue::Datetime(d) => JsonValue::String(d.to_string()),
    }
}

// ---- Surgical TOML editing ----

pub fn apply_text(text: &str, changes: &[Change]) -> Result<String, String> {
    let mut doc: toml::Table = if text.trim().is_empty() {
        toml::Table::new()
    } else {
        toml::from_str(text).map_err(|e| format!("the configuration is not valid TOML: {e}"))?
    };
    let mut updated = text.to_string();
    for change in changes {
        match change.kind {
            ChangeKind::SetValue => {
                updated = set_table_value_text(
                    &updated,
                    &format!("[{}]", change.table),
                    &change.key,
                    &toml_literal(change.value.as_ref()),
                );
            }
            ChangeKind::PrependUnique => {
                let mut values = string_list_at(&doc, &change.table, &change.key)
                    .unwrap_or_else(|| change.default.clone().unwrap_or_default());
                let val_str = json_sprint(change.value.as_ref()).trim().to_string();
                values = prepend_unique(values, &val_str);
                updated = set_table_value_text(
                    &updated,
                    &format!("[{}]", change.table),
                    &change.key,
                    &toml_string_list_literal(&values),
                );
            }
            ChangeKind::ReplaceTable => {
                let mut fields = change.fields.clone().unwrap_or_default();
                for f in &mut fields {
                    if !f.value_from.is_empty() {
                        f.value = value_at(&doc, &f.value_from).map(toml_to_json);
                        if f.value.is_none() || json_sprint(f.value.as_ref()).trim().is_empty() {
                            f.value = f.fallback.clone();
                        }
                    }
                }
                updated = replace_table_text(&updated, &change.table, &fields);
            }
            ChangeKind::ReplaceListValue | ChangeKind::RemoveListValue => {
                let Some(values) = string_list_at(&doc, &change.table, &change.key) else {
                    continue;
                };
                let mut kept = Vec::with_capacity(values.len());
                let mut seen = HashSet::new();
                let old = normalize_provider_name(&change.old);
                for current in values {
                    if normalize_provider_name(&current) == old {
                        if change.kind == ChangeKind::ReplaceListValue {
                            let replacement = json_sprint(change.value.as_ref()).trim().to_string();
                            let normalized = normalize_provider_name(&replacement);
                            if !normalized.is_empty() && seen.insert(normalized) {
                                kept.push(replacement);
                            }
                        }
                        continue;
                    }
                    let normalized = normalize_provider_name(&current);
                    if normalized.is_empty() || !seen.insert(normalized) {
                        continue;
                    }
                    kept.push(current);
                }
                if kept.is_empty() {
                    updated = delete_table_value_text(&updated, &change.table, &change.key);
                } else {
                    updated = set_table_value_text(
                        &updated,
                        &format!("[{}]", change.table),
                        &change.key,
                        &toml_string_list_literal(&kept),
                    );
                }
            }
            ChangeKind::DeleteTable => {
                updated = delete_table_text(&updated, &change.table);
            }
            ChangeKind::DeleteValue => {
                updated = delete_table_value_text(&updated, &change.table, &change.key);
            }
        }
        doc = toml::from_str(&updated).map_err(|e| {
            format!(
                "configuration change for {} produced invalid TOML: {e}",
                change.table
            )
        })?;
    }
    Ok(updated)
}

pub fn redact_provider_secrets(text: &str) -> Result<String, String> {
    if text.trim().is_empty() {
        return Ok(text.to_string());
    }
    let mut doc: toml::Table =
        toml::from_str(text).map_err(|e| format!("the configuration is not valid TOML: {e}"))?;
    let mut changes = Vec::new();
    if let Some(TomlValue::Table(models)) = doc.get_mut("models") {
        let mut names: Vec<String> = models.keys().cloned().collect();
        names.sort();
        for name in names {
            if let Some(TomlValue::Table(t)) = models.get_mut(&name)
                && t.remove("api_key").is_some()
            {
                changes.push(Change::delete_value(format!("models.{name}"), "api_key"));
            }
        }
    }
    let redacted = apply_text(text, &changes)?;
    if verify_provider_secrets_redacted(&redacted).is_ok() {
        return Ok(redacted);
    }
    let encoded =
        toml::to_string(&doc).map_err(|e| format!("encode redacted configuration: {e}"))?;
    verify_provider_secrets_redacted(&encoded)?;
    Ok(encoded)
}

fn verify_provider_secrets_redacted(text: &str) -> Result<(), String> {
    let doc: toml::Table =
        toml::from_str(text).map_err(|e| format!("verify redacted configuration: {e}"))?;
    if let Some(TomlValue::Table(models)) = doc.get("models") {
        for (name, val) in models {
            if let TomlValue::Table(t) = val
                && t.contains_key("api_key")
            {
                return Err(format!(
                    "models.{name}.api_key survived provider-secret redaction"
                ));
            }
        }
    }
    Ok(())
}

pub fn set_provider_model(path: &str, provider: &str, model: &str) -> Result<(), String> {
    let provider = provider.trim().to_lowercase();
    let model = model.trim();
    if provider.is_empty()
        || model.is_empty()
        || provider.contains(['[', ']', '#', '.', '=', ' ', '\t', '\r', '\n'])
    {
        return Err("provider and model must be non-empty TOML values".into());
    }
    edit_file(path, |text| {
        set_table_value_text(
            text,
            &format!("[models.{provider}]"),
            "model",
            &go_quote(model),
        )
    })
}

pub fn set_model_order(path: &str, providers: &[String]) -> Result<(), String> {
    let mut quoted = Vec::with_capacity(providers.len());
    for name in providers {
        let name = name.trim().to_lowercase();
        if name.is_empty() || name.contains(['[', ']', '#', '.', '=', ' ', '\t', '\r', '\n']) {
            return Err("provider order contains an invalid name".into());
        }
        quoted.push(go_quote(&name));
    }
    let val = format!("[{}]", quoted.join(", "));
    edit_file(path, |text| {
        set_table_value_text(text, "[models]", "order", &val)
    })
}

fn edit_file<F: FnOnce(&str) -> String>(path: &str, update: F) -> Result<(), String> {
    let text = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("read the configuration at {path}: {e}")),
    };
    if !text.is_empty() {
        let _: toml::Table = toml::from_str(&text)
            .map_err(|e| format!("the configuration at {path} is not valid TOML: {e}"))?;
    }
    let updated = update(&text);
    securefile::write_atomic(Path::new(path), updated.as_bytes(), 0o600, 0o700)
        .map_err(|e| format!("write the configuration at {path}: {e}"))
}

fn split_after_newline(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.split_inclusive('\n').collect()
}

fn delete_table_value_text(text: &str, table: &str, key: &str) -> String {
    let want = format!("{}.{key}", table.trim().to_lowercase());
    delete_key_lines(text, |candidate| candidate == want)
}

fn delete_key_lines<F: Fn(&str) -> bool>(text: &str, claimed: F) -> String {
    let mut kept = String::new();
    let mut scope = String::new();
    for line in split_after_newline(text) {
        let clean = line.split_once('#').map_or(line, |(a, _)| a).trim();
        if clean.starts_with('[') {
            scope = header_scope(clean);
        } else if let Some((candidate, _)) = document_key(&scope, line)
            && claimed(&candidate)
        {
            continue;
        }
        kept.push_str(line);
    }
    kept
}

fn delete_table_text(text: &str, table: &str) -> String {
    let want = table.trim().to_lowercase();
    let mut start: Option<usize> = None;
    let mut end = text.len();
    let mut offset = 0usize;
    for line in split_after_newline(text) {
        let clean = line.split_once('#').map_or(line, |(a, _)| a).trim();
        let candidate = table_key(clean);
        if start.is_none() && candidate == want {
            start = Some(offset);
        } else if start.is_some() && (!candidate.is_empty() || line.trim().starts_with("[[")) {
            end = offset;
            break;
        }
        offset += line.len();
    }
    let mut working = text.to_string();
    if let Some(s) = start {
        let b = text.as_bytes();
        while end < b.len() && b[end] == b'\n' && s > 0 && b[s - 1] == b'\n' {
            end += 1;
        }
        working = format!("{}{}", &text[..s], &text[end..]);
    }
    let prefix = format!("{want}.");
    delete_key_lines(&working, |candidate| {
        candidate == want || candidate.starts_with(&prefix)
    })
}

fn replace_table_text(text: &str, table: &str, fields: &[Field]) -> String {
    let header = format!("[{table}]");
    let mut block = format!("{header}\n");
    for field in fields {
        block.push_str(&format!(
            "{} = {}\n",
            field.key,
            toml_literal(field.value.as_ref())
        ));
    }
    let want = table.to_lowercase();
    let mut start: Option<usize> = None;
    let mut end = text.len();
    let mut offset = 0usize;
    for line in split_after_newline(text) {
        let clean = line.split_once('#').map_or(line, |(a, _)| a).trim();
        let candidate = table_key(clean);
        if start.is_none() && candidate == want {
            start = Some(offset);
        } else if start.is_some() && (!candidate.is_empty() || clean.starts_with("[[")) {
            end = offset;
            break;
        }
        offset += line.len();
    }
    let Some(s) = start else {
        let prefix = format!("{want}.");
        let cleaned = delete_key_lines(text, |candidate| {
            candidate == want || candidate.starts_with(&prefix)
        });
        if cleaned.is_empty() {
            return block;
        }
        let sep = if cleaned.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        return format!("{cleaned}{sep}{block}");
    };
    if end < text.len() && !block.ends_with("\n\n") {
        block.push('\n');
    }
    format!("{}{block}{}", &text[..s], &text[end..])
}

fn set_table_value_text(text: &str, header: &str, key: &str, value: &str) -> String {
    let want = table_key(header);
    let target = format!("{want}.{key}");
    let child_prefix = format!("{want}.");
    let mut in_table: Option<usize> = None;
    let mut dotted: Option<usize> = None;
    let mut first_child: Option<usize> = None;
    let mut scope = String::new();
    let mut offset = 0usize;
    for line in split_after_newline(text) {
        let clean = line.split_once('#').map_or(line, |(a, _)| a).trim();
        if clean.starts_with('[') {
            scope = header_scope(clean);
            if scope == want && in_table.is_none() {
                in_table = Some(offset + line.len());
            } else if first_child.is_none() && scope.starts_with(&child_prefix) {
                first_child = Some(offset);
            }
            offset += line.len();
            continue;
        }
        if let Some((candidate, eq)) = document_key(&scope, line) {
            if candidate == target {
                let mut at = offset + eq + 1;
                let b = text.as_bytes();
                while at < b.len() && matches!(b[at], b' ' | b'\t') {
                    at += 1;
                }
                let end = at + toml_value_end(&text[at..]);
                return format!("{}{value}{}", &text[..at], &text[end..]);
            }
            if dotted.is_none() && scope.len() < want.len() && candidate.starts_with(&child_prefix)
            {
                dotted = Some(offset);
            }
        }
        offset += line.len();
    }
    let block = format!("{header}\n{key} = {value}\n");
    if let Some(pos) = in_table {
        if pos == text.len() {
            return format!("{text}\n{key} = {value}\n");
        }
        return format!("{}{key} = {value}\n{}", &text[..pos], &text[pos..]);
    }
    if let Some(pos) = dotted {
        return format!("{}{want}.{key} = {value}\n{}", &text[..pos], &text[pos..]);
    }
    if let Some(pos) = first_child {
        return format!("{}{block}\n{}", &text[..pos], &text[pos..]);
    }
    if text.is_empty() {
        return block;
    }
    let sep = if text.ends_with('\n') { "\n" } else { "\n\n" };
    format!("{text}{sep}{block}")
}

fn table_key(line: &str) -> String {
    let line = line.trim();
    if !line.starts_with('[') || !line.ends_with(']') || line.starts_with("[[") {
        return String::new();
    }
    let inner = line[1..line.len() - 1].trim();
    if inner.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    for r in inner.chars() {
        if let Some(q) = quote {
            if r == q {
                quote = None;
                continue;
            }
            current.push(r);
        } else if r == '"' || r == '\'' {
            quote = Some(r);
        } else if r == '.' {
            parts.push(current.trim().to_string());
            current.clear();
        } else {
            current.push(r);
        }
    }
    if quote.is_some() {
        return String::new();
    }
    parts.push(current.trim().to_string());
    if parts.iter().any(|p| p.is_empty()) {
        return String::new();
    }
    parts.join(".").to_lowercase()
}

fn header_scope(clean: &str) -> String {
    let scope = table_key(clean);
    if !scope.is_empty() {
        scope
    } else {
        clean.to_string()
    }
}

fn document_key(scope: &str, line: &str) -> Option<(String, usize)> {
    let (mut path, eq) = toml_assignment(line)?;
    if !scope.is_empty() {
        path = format!("{scope}.{path}");
    }
    if let Some(cut) = path.rfind('.')
        && cut > 0
    {
        path = format!("{}{}", path[..cut].to_lowercase(), &path[cut..]);
    }
    Some((path, eq))
}

fn toml_assignment(line: &str) -> Option<(String, usize)> {
    let b = line.as_bytes();
    let mut quote = 0u8;
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        if quote != 0 {
            if quote == b'"' && ch == b'\\' {
                i += 2;
                continue;
            }
            if ch == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match ch {
            b'\'' | b'"' => quote = ch,
            b'#' => return None,
            b'=' => {
                let raw = line[..i].trim();
                if raw.is_empty() {
                    return None;
                }
                let doc: toml::Table = toml::from_str(&format!("{raw} = 0")).ok()?;
                let mut path = Vec::new();
                let mut current = &doc;
                while current.len() == 1 {
                    let (k, v) = current.iter().next()?;
                    path.push(k.clone());
                    if let TomlValue::Table(nested) = v {
                        current = nested;
                    } else {
                        return Some((path.join("."), i));
                    }
                }
                return None;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn toml_value_end(value: &str) -> usize {
    let b = value.as_bytes();
    let mut depth = 0i32;
    let mut quote = 0u8;
    let mut comment = false;
    let mut i = 0;
    while i < b.len() {
        let ch = b[i];
        if comment {
            comment = ch != b'\n';
            i += 1;
            continue;
        }
        if quote != 0 {
            if quote == b'"' && ch == b'\\' {
                i += 2;
                continue;
            }
            if ch == quote {
                quote = 0;
                if depth == 0 {
                    return i + 1;
                }
            }
            i += 1;
            continue;
        }
        match ch {
            b'#' => comment = true,
            b'\'' | b'"' => quote = ch,
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            b'\n' => {
                if depth == 0 {
                    return value[..i].trim_end_matches([' ', '\t', '\r']).len();
                }
            }
            _ => {}
        }
        i += 1;
    }
    value.trim_end_matches([' ', '\t', '\r', '\n']).len()
}

fn prepend_unique(values: Vec<String>, value: &str) -> Vec<String> {
    let mut out = vec![value.to_string()];
    let want = normalize_provider_name(value);
    for current in values {
        if normalize_provider_name(&current) != want {
            out.push(current);
        }
    }
    out
}

fn string_list_at(doc: &toml::Table, table: &str, key: &str) -> Option<Vec<String>> {
    let val = value_at(doc, &format!("{table}.{key}"))?;
    read_strings_opt(val)
}

fn value_at<'a>(doc: &'a toml::Table, path: &str) -> Option<&'a TomlValue> {
    let mut parts = path.split('.');
    let first = parts.next()?;
    let mut cur = doc.get(first)?;
    for part in parts {
        cur = cur.as_table()?.get(part)?;
    }
    Some(cur)
}

fn json_sprint(v: Option<&JsonValue>) -> String {
    match v {
        None => "<nil>".to_string(),
        Some(v) => crate::interpretation::go_sprint_value(v),
    }
}

fn toml_literal(value: Option<&JsonValue>) -> String {
    match value {
        Some(JsonValue::String(s)) => go_quote(s),
        Some(JsonValue::Array(arr)) => {
            if arr.iter().all(|v| v.is_string()) {
                let items: Vec<String> = arr
                    .iter()
                    .map(|v| go_quote(v.as_str().unwrap_or("")))
                    .collect();
                format!("[{}]", items.join(", "))
            } else {
                serde_json::to_string(arr).unwrap_or_else(|_| "[]".into())
            }
        }
        Some(JsonValue::Bool(b)) => b.to_string(),
        Some(JsonValue::Number(n)) => n.to_string(),
        Some(other) => serde_json::to_string(other).unwrap_or_else(|_| "null".into()),
        None => "null".to_string(),
    }
}

fn toml_string_list_literal(values: &[String]) -> String {
    let quoted: Vec<String> = values.iter().map(|s| go_quote(s)).collect();
    format!("[{}]", quoted.join(", "))
}

pub fn go_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 || c == '\x7f' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
