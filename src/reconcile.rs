//! Capability reconciliation matching `internal/reconcile/reconcile.go` and
//! `internal/distribution/reconcile/reconcile.go` byte-for-byte.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;

use crate::core::config::{
    Change, ChangeKind, ConfigFile, ProviderConfig, apply_text, normalize_provider_name,
    redact_provider_secrets,
};
use crate::core::securefile::{self, Outcome};
use crate::provider::{
    NAME_CLAUDE, NAME_OLLAMA, binary_on_path, default_order, detected_command_presets,
    uses_command_transport,
};

pub const PROPOSAL_CLAUDE_CLI: &str = "claude-cli-provider";
pub const PROPOSAL_RETIRED_PROVIDER: &str = "retired-provider";
pub const PROVIDER_UNAVAILABLE: &str = "unavailable";
const INPUT_VALUE: &str = "{operator-input}";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Detection {
    #[serde(rename = "Capability")]
    pub capability: String,
    #[serde(rename = "Binary")]
    pub binary: String,
    #[serde(rename = "Provider")]
    pub provider: String,
    #[serde(rename = "ProviderState")]
    pub provider_state: String,
    #[serde(rename = "RetiredProvider")]
    pub retired_provider: bool,
    #[serde(rename = "DefaultListEmpty")]
    pub default_list_empty: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Proposal {
    #[serde(rename = "Alert")]
    pub alert: String,
    #[serde(rename = "Prompt")]
    pub prompt: String,
    #[serde(rename = "InputPrompt")]
    pub input_prompt: String,
    #[serde(rename = "Changes")]
    pub changes: Option<Vec<Change>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Entry {
    #[serde(rename = "ID")]
    pub id: String,
    #[serde(rename = "Detection")]
    pub detection: Detection,
    #[serde(rename = "Proposal")]
    pub proposal: Proposal,
    #[serde(rename = "RetiredProvider")]
    pub retired_provider: String,
}

#[derive(Clone, Default)]
pub struct ReconcileContext {
    pub version: String,
    pub config_path: String,
    pub stamp_path: String,
    pub look_path: Option<crate::provider::LookPathArc>,
    pub env: Option<crate::provider::EnvLookupArc>,
    pub file: ConfigFile,
    pub capabilities: HashMap<String, bool>,
    pub retired_credential_paths: BTreeMap<String, String>,
    pub recovery_backup_paths: Vec<String>,
}

impl ReconcileContext {
    fn look_ref(&self) -> Option<crate::provider::LookPathRef<'_>> {
        self.look_path.as_deref()
    }
}

pub struct RunOptions<'a> {
    pub interactive: bool,
    pub list_all: bool,
    pub input: &'a mut dyn Read,
    pub output: &'a mut dyn Write,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunResult {
    pub pending: usize,
    pub offered: usize,
    pub accepted: usize,
    pub changes: Vec<Outcome>,
}

pub fn registry() -> Vec<Entry> {
    vec![
        Entry {
            id: PROPOSAL_CLAUDE_CLI.to_string(),
            detection: Detection {
                binary: NAME_CLAUDE.to_string(),
                provider: NAME_CLAUDE.to_string(),
                provider_state: PROVIDER_UNAVAILABLE.to_string(),
                ..Default::default()
            },
            proposal: Proposal {
                alert: "Claude Code is on PATH but no usable Claude provider is configured; model sonnet can answer through the existing local CLI session.".to_string(),
                prompt: "Enable the Claude provider?".to_string(),
                input_prompt: String::new(),
                changes: Some(vec![
                    Change::prepend_unique("models", "order", NAME_CLAUDE, default_order(None)),
                    Change::replace_table("models.claude", None),
                ]),
            },
            retired_provider: String::new(),
        },
        Entry {
            id: PROPOSAL_RETIRED_PROVIDER.to_string(),
            detection: Detection {
                retired_provider: true,
                ..Default::default()
            },
            proposal: Proposal::default(),
            retired_provider: String::new(),
        },
    ]
}

pub fn open(ctx: &ReconcileContext, reg: &[Entry]) -> Vec<Entry> {
    let file = if ctx.file.path.is_empty() && !ctx.config_path.is_empty() {
        match ConfigFile::load(&ctx.config_path) {
            Ok(loaded) => loaded,
            Err(_) => return Vec::new(),
        }
    } else {
        ctx.file.clone()
    };
    let mut result = Vec::new();
    for entry in reg {
        if entry.id == PROPOSAL_RETIRED_PROVIDER && entry.detection.retired_provider {
            result.extend(retired_provider_entries(ctx, &file));
            continue;
        }
        if detected(ctx, &file, &entry.detection) {
            result.push(entry.clone());
        }
    }
    result
}

fn detected(ctx: &ReconcileContext, file: &ConfigFile, detection: &Detection) -> bool {
    if !detection.capability.is_empty()
        && !ctx
            .capabilities
            .get(&detection.capability)
            .copied()
            .unwrap_or(false)
    {
        return false;
    }
    if !detection.binary.is_empty() && !binary_on_path(ctx.look_ref(), &detection.binary) {
        return false;
    }
    if !detection.default_list_empty.is_empty()
        && !file.default_list(&detection.default_list_empty).is_empty()
    {
        return false;
    }
    if !detection.provider.is_empty() {
        let order = file
            .models
            .order
            .clone()
            .unwrap_or_else(|| default_order(ctx.look_ref()));
        let declared = order.iter().any(|p| p == &detection.provider);
        if detection.provider_state == PROVIDER_UNAVAILABLE
            && provider_usable(ctx, file, &detection.provider, declared)
        {
            return false;
        }
    }
    true
}

fn provider_usable(ctx: &ReconcileContext, file: &ConfigFile, name: &str, declared: bool) -> bool {
    if !declared {
        return false;
    }
    if uses_command_transport(file, name) {
        let cmd = file
            .models
            .providers
            .get(name)
            .and_then(|p| p.command.first())
            .map(String::as_str)
            .unwrap_or(name);
        return binary_on_path(ctx.look_ref(), cmd);
    }
    false
}

#[derive(Debug, Clone)]
pub struct RetiredProviderCandidate {
    pub name: String,
    pub tables: Vec<String>,
    pub retire_configuration: bool,
}

fn retired_provider_entries(ctx: &ReconcileContext, file: &ConfigFile) -> Vec<Entry> {
    let candidates = retired_provider_candidates(ctx, file);
    let detected = detected_command_presets(ctx.look_ref());
    let mut entries = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let name = candidate.name;
        let (configured, declared) = provider_configuration(file, &name);
        let own_command = declared && !configured.command.is_empty();
        if !candidate.retire_configuration {
            let alert = if own_command {
                format!(
                    "Retired provider credential file detected for {name}; its configured command transport remains unchanged."
                )
            } else {
                format!(
                    "Retired provider credential file detected for {name}; no model configuration changes are needed."
                )
            };
            entries.push(Entry {
                id: format!("{PROPOSAL_RETIRED_PROVIDER}-credential-{name}"),
                detection: Detection::default(),
                proposal: Proposal {
                    alert,
                    prompt: format!("Remove the retired {name} credential file?"),
                    input_prompt: String::new(),
                    changes: None,
                },
                retired_provider: name,
            });
            continue;
        }
        let target = if own_command || detected.iter().any(|d| d == &name) {
            name.clone()
        } else if let Some(first) = detected.first() {
            first.clone()
        } else {
            String::new()
        };
        let changes = retired_provider_changes(&name, &target, &candidate.tables);
        let (alert, prompt) = if target.is_empty() {
            (
                format!(
                    "Retired credential-backed model provider detected: drop {name} from the provider order; no local agent CLI is on PATH."
                ),
                format!("Drop {name} from the model configuration?"),
            )
        } else if target == name {
            (
                format!(
                    "Retired credential-backed model provider detected: remove the retired {name} authentication settings and keep the rest of its table; {name} authenticates through its own CLI."
                ),
                format!("Remove the retired {name} authentication settings?"),
            )
        } else {
            (
                format!(
                    "Retired credential-backed model provider detected: migrate {name} to {target}, which authenticates through its own CLI."
                ),
                format!("Migrate {name} to the {target} local CLI?"),
            )
        };
        entries.push(Entry {
            id: format!("{PROPOSAL_RETIRED_PROVIDER}-{name}"),
            detection: Detection::default(),
            proposal: Proposal {
                alert,
                prompt,
                input_prompt: String::new(),
                changes: Some(changes),
            },
            retired_provider: name,
        });
    }
    entries
}

pub fn retired_provider_candidates(
    ctx: &ReconcileContext,
    file: &ConfigFile,
) -> Vec<RetiredProviderCandidate> {
    let mut candidates: BTreeMap<String, RetiredProviderCandidate> = BTreeMap::new();
    let mut add = |name: &str, table: &str| {
        let normalized = normalize_provider_name(name);
        if normalized.is_empty() || !retired_provider_configuration(file, name) {
            return;
        }
        let entry =
            candidates
                .entry(normalized.clone())
                .or_insert_with(|| RetiredProviderCandidate {
                    name: normalized,
                    tables: Vec::new(),
                    retire_configuration: false,
                });
        entry.retire_configuration = true;
        if !table.is_empty() && !entry.tables.iter().any(|t| t == table) {
            entry.tables.push(table.to_string());
        }
    };
    let mut declared = file.models.order.clone().unwrap_or_default();
    declared.extend(file.models.interpret_order.iter().cloned());
    declared.extend(file.models.explore_order.iter().cloned());
    for name in &declared {
        add(name, "");
    }
    for (name, configured) in &file.models.providers {
        let table = if configured.table_name.is_empty() {
            name.as_str()
        } else {
            configured.table_name.as_str()
        };
        add(name, table);
    }
    for (name, path) in &ctx.retired_credential_paths {
        if regular_file(path) {
            let normalized = normalize_provider_name(name);
            if normalized.is_empty() {
                continue;
            }
            candidates
                .entry(normalized.clone())
                .or_insert_with(|| RetiredProviderCandidate {
                    name: normalized,
                    tables: Vec::new(),
                    retire_configuration: false,
                });
        }
    }
    let mut ordered: Vec<RetiredProviderCandidate> = candidates.into_values().collect();
    for c in &mut ordered {
        c.tables.sort();
    }
    ordered.sort_by(|a, b| a.name.cmp(&b.name));
    ordered
}

pub fn retired_provider_configuration(file: &ConfigFile, name: &str) -> bool {
    let normalized = normalize_provider_name(name);
    if normalized.is_empty() || normalized == NAME_OLLAMA {
        return false;
    }
    let (cfg, declared) = provider_configuration(file, name);
    if !cfg.command.is_empty() || uses_command_transport(file, &normalized) {
        return declared && (!cfg.base_url.is_empty() || cfg.retired_credential);
    }
    true
}

fn provider_configuration(file: &ConfigFile, name: &str) -> (ProviderConfig, bool) {
    let key = name.trim().to_lowercase();
    if let Some(cfg) = file.models.providers.get(&key) {
        return (cfg.clone(), true);
    }
    let normalized = normalize_provider_name(name);
    for (candidate, cfg) in &file.models.providers {
        if normalize_provider_name(candidate) == normalized {
            return (cfg.clone(), true);
        }
    }
    (ProviderConfig::default(), false)
}

fn regular_file(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    fs::symlink_metadata(path)
        .ok()
        .is_some_and(|m| m.file_type().is_file())
}

pub fn retired_provider_changes(name: &str, target: &str, tables: &[String]) -> Vec<Change> {
    let kind = if target.is_empty() {
        ChangeKind::RemoveListValue
    } else {
        ChangeKind::ReplaceListValue
    };
    let mut changes = vec![
        Change::list_change(kind.clone(), "models", "order", name, target),
        Change::list_change(kind.clone(), "models", "interpret_order", name, target),
        Change::list_change(kind, "models", "explore_order", name, target),
    ];
    if target == name {
        for table in tables {
            for key in ["base_url", "api_key", "api_key_env", "preset"] {
                changes.push(Change::delete_value(format!("models.{table}"), key));
            }
        }
    } else {
        for table in tables {
            changes.push(Change::delete_table(format!("models.{table}")));
        }
    }
    changes
}

pub fn run(
    ctx: &ReconcileContext,
    reg: &[Entry],
    opts: RunOptions<'_>,
) -> Result<RunResult, String> {
    let mut entries = open(ctx, reg);
    for e in &mut entries {
        e.detection = Detection::default();
    }
    run_core(ctx, &entries, opts)
}

fn run_core(
    ctx: &ReconcileContext,
    entries: &[Entry],
    opts: RunOptions<'_>,
) -> Result<RunResult, String> {
    let mut result = RunResult::default();
    let open_entries = open_core(ctx, entries);
    result.pending = open_entries.len();
    let mut stamps = read_stamps(&ctx.stamp_path)?;
    let mut reader = BufReader::new(opts.input);

    for entry in open_entries {
        if !opts.list_all && stamps.get(&entry.id).map(String::as_str) == Some(&ctx.version) {
            continue;
        }
        result.offered += 1;
        let _ = writeln!(opts.output, "capability: {}", entry.proposal.alert);
        if !opts.interactive {
            if !opts.list_all {
                stamps.insert(entry.id.clone(), ctx.version.clone());
            }
            continue;
        }
        let accepted = ask_yes_no(&mut reader, opts.output, &entry.proposal.prompt);
        if !opts.list_all {
            stamps.insert(entry.id.clone(), ctx.version.clone());
        }
        if !accepted {
            continue;
        }
        let mut input_val = String::new();
        if !entry.proposal.input_prompt.is_empty() {
            let _ = write!(opts.output, "{}", entry.proposal.input_prompt);
            let _ = opts.output.flush();
            let mut line = String::new();
            let n = reader.read_line(&mut line).unwrap_or(0);
            input_val = line.trim().to_string();
            if n == 0 && input_val.is_empty() {
                return Err(format!("no value was supplied for {}", entry.id));
            }
            if input_val.is_empty() {
                return Err(format!("the value for {} is empty", entry.id));
            }
        }
        if !entry.retired_provider.is_empty() {
            redact_recovery_backups(&ctx.recovery_backup_paths)?;
        }
        let changes =
            substitute_input(entry.proposal.changes.as_deref().unwrap_or(&[]), &input_val);
        let mut outcome = Outcome::default();
        if !changes.is_empty() {
            outcome = securefile::edit_with_backup(
                "roca",
                Path::new(&ctx.config_path),
                |text| apply_text(text, &changes),
                Some(redact_provider_secrets),
                true,
            )?;
        }
        if !entry.retired_provider.is_empty()
            && let Some(cred_path) = ctx.retired_credential_paths.get(&entry.retired_provider)
        {
            remove_retired_credential(cred_path)?;
        }
        result.accepted += 1;
        if !changes.is_empty() {
            let path_display = outcome.path.clone();
            let backup_display = outcome.backup.clone();
            result.changes.push(outcome);
            let _ = write!(opts.output, "configuration updated: {path_display}");
            if !backup_display.is_empty() {
                let _ = write!(opts.output, " (backup: {backup_display})");
            }
            let _ = writeln!(opts.output);
        } else if !entry.retired_provider.is_empty() {
            let cred_path = ctx
                .retired_credential_paths
                .get(&entry.retired_provider)
                .map(String::as_str)
                .unwrap_or("");
            let _ = writeln!(opts.output, "retired credential removed: {cred_path}");
        }
    }
    if !opts.list_all && result.offered > 0 {
        write_stamps(&ctx.stamp_path, &stamps)?;
    }
    Ok(result)
}

fn open_core(ctx: &ReconcileContext, entries: &[Entry]) -> Vec<Entry> {
    let file = if ctx.file.path.is_empty() && !ctx.config_path.is_empty() {
        match ConfigFile::load(&ctx.config_path) {
            Ok(f) => f,
            Err(_) => return Vec::new(),
        }
    } else {
        ctx.file.clone()
    };
    entries
        .iter()
        .filter(|e| detected(ctx, &file, &e.detection))
        .cloned()
        .collect()
}

pub fn redact_recovery_backups(paths: &[String]) -> Result<(), String> {
    for path in paths {
        securefile::rewrite(Path::new(path), redact_provider_secrets)
            .map_err(|e| format!("redact provider secrets from recovery backup {path}: {e}"))?;
    }
    Ok(())
}

pub fn remove_retired_credential(path: &str) -> Result<(), String> {
    if path.is_empty() {
        return Ok(());
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("delete retired provider credential {path}: {e}")),
    }
    if let Some(dir) = Path::new(path).parent()
        && dir.file_name().is_some_and(|n| n == "credentials")
    {
        let _ = fs::remove_dir(dir);
    }
    Ok(())
}

fn ask_yes_no<R: BufRead>(reader: &mut R, out: &mut dyn Write, prompt: &str) -> bool {
    let _ = write!(out, "{prompt} [y/N]: ");
    let _ = out.flush();
    let mut line = String::new();
    let n = reader.read_line(&mut line).unwrap_or(0);
    let answer = line.trim().to_lowercase();
    if n == 0 && answer.is_empty() {
        return false;
    }
    answer == "y" || answer == "yes"
}

fn substitute_input(changes: &[Change], input: &str) -> Vec<Change> {
    let mut resolved = changes.to_vec();
    for ch in &mut resolved {
        ch.value = ch.value.clone().map(|v| replace_input_val(v, input));
        if let Some(ref mut fields) = ch.fields {
            for f in fields {
                f.value = f.value.clone().map(|v| replace_input_val(v, input));
            }
        }
    }
    resolved
}

fn replace_input_val(v: JsonValue, input: &str) -> JsonValue {
    match v {
        JsonValue::String(s) if s == INPUT_VALUE => JsonValue::String(input.to_string()),
        JsonValue::Array(arr) => JsonValue::Array(
            arr.into_iter()
                .map(|x| match x {
                    JsonValue::String(s) if s == INPUT_VALUE => {
                        JsonValue::String(input.to_string())
                    }
                    other => other,
                })
                .collect(),
        ),
        other => other,
    }
}

fn read_stamps(path: &str) -> Result<BTreeMap<String, String>, String> {
    if path.is_empty() {
        return Ok(BTreeMap::new());
    }
    match fs::read_to_string(path) {
        Ok(raw) => serde_json::from_str(&raw)
            .map_err(|e| format!("read capability reconciliation stamps at {path}: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!(
            "read capability reconciliation stamps at {path}: {e}"
        )),
    }
}

fn write_stamps(path: &str, stamps: &BTreeMap<String, String>) -> Result<(), String> {
    if path.is_empty() {
        return Ok(());
    }
    let mut raw = crate::core::to_go_json_compact(stamps)?;
    raw.push('\n');
    securefile::write_atomic(Path::new(path), raw.as_bytes(), 0o600, 0o700)
        .map_err(|e| format!("write capability reconciliation stamps at {path}: {e}"))
}
