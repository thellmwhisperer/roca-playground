//! Configuration-to-cascade builder matching `internal/provider/catalog.go`.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::core::config::{
    ConfigFile, ProviderConfig, command_placeholders, known_provider_key, unknown_key_warning,
};

use super::{
    Attempt, Cascade, Catalog, CommandPreset, Factory, LocalBinary, LocalBinaryConfig, NAME_OLLAMA,
    Ollama, OllamaConfig, Provider, Selection, Source, command_preset, command_preset_names,
    default_order_from_detected, detected_command_presets, first_non_empty,
    missing_command_presets, normalize, resolve,
};

pub const ENV_ORDER: &str = "ROCA_MODELS_ORDER";

const ERR_RETIRED_TRANSPORT: &str = "its retired authentication transport is still configured and is ignored; accept or decline the migration proposal before using this provider";

pub struct Settings {
    pub file: ConfigFile,
    pub runner_dir: String,
    pub env: Option<super::EnvLookupArc>,
    pub look_path: Option<super::LookPathArc>,
}

impl Settings {
    pub fn from_env(file: ConfigFile, runner_dir: String) -> Self {
        Self {
            file,
            runner_dir,
            env: Some(Arc::new(|k| std::env::var(k).unwrap_or_default())),
            look_path: None,
        }
    }

    fn env_first(&self, keys: &[&str]) -> String {
        let Some(ref env_fn) = self.env else {
            return String::new();
        };
        for &k in keys {
            let v = env_fn(k);
            if !v.is_empty() {
                return v;
            }
        }
        String::new()
    }

    fn look_ref(&self) -> Option<super::LookPathRef<'_>> {
        self.look_path.as_deref()
    }

    fn catalog(&self) -> Catalog {
        let mut catalog: Catalog = BTreeMap::new();
        // Ollama
        {
            let file = self.file.clone();
            let runner_dir = self.runner_dir.clone();
            let env_fn = self.env.clone();
            catalog.insert(
                NAME_OLLAMA.to_string(),
                Box::new(move || {
                    let s = Settings {
                        file: file.clone(),
                        runner_dir: runner_dir.clone(),
                        env: env_fn.clone(),
                        look_path: None,
                    };
                    s.build_with_command(NAME_OLLAMA, true)
                }),
            );
        }
        // Shipped command presets
        for name in command_preset_names() {
            let preset = command_preset(name).unwrap();
            let file = self.file.clone();
            let runner_dir = self.runner_dir.clone();
            let pname = name.to_string();
            catalog.insert(
                pname.clone(),
                Box::new(move || build_binary_preset(&file, &runner_dir, &pname, &preset)),
            );
        }
        // Custom command providers
        for (name, cfg) in &self.file.models.providers {
            if !catalog.contains_key(name) && !cfg.command.is_empty() {
                let file = self.file.clone();
                let runner_dir = self.runner_dir.clone();
                let env_fn = self.env.clone();
                let pname = name.clone();
                let factory: Factory = Box::new(move || {
                    let s = Settings {
                        file: file.clone(),
                        runner_dir: runner_dir.clone(),
                        env: env_fn.clone(),
                        look_path: None,
                    };
                    s.build_with_command(&pname, false)
                });
                catalog.insert(name.clone(), factory);
            }
        }
        catalog
    }

    fn build_with_command(
        &self,
        name: &str,
        ollama_fallback: bool,
    ) -> Result<Arc<dyn Provider>, String> {
        let cfg = self
            .file
            .models
            .providers
            .get(name)
            .cloned()
            .unwrap_or_default();
        if retired_provider_config(name, &cfg) {
            return Err(ERR_RETIRED_TRANSPORT.to_string());
        }
        if cfg.command.is_empty() {
            if !ollama_fallback {
                return Err(format!(
                    "models.{name} declares no command and this build has no built-in transport for it"
                ));
            }
            return Ok(self.build_ollama());
        }
        let d_name = self.file.default_str(&format!("{name}_model"));
        let d_model = self.file.default_str("model");
        let model = first_non_empty(&[&cfg.model, &d_name, &d_model]).to_string();
        build_local_binary(
            &self.file.path,
            &self.runner_dir,
            name,
            cfg.command,
            model,
            cfg.models,
            cfg.values,
            cfg.timeout_seconds,
            String::new(),
            cfg.response_format,
        )
    }

    fn build_ollama(&self) -> Arc<dyn Provider> {
        let cfg = self
            .file
            .models
            .providers
            .get(NAME_OLLAMA)
            .cloned()
            .unwrap_or_default();
        let env_url = self.env_first(&["ROCA_OLLAMA_BASE_URL", "OLLAMA_HOST"]);
        let d_url = self.file.default_str("ollama_base_url");
        let env_model = self.env_first(&["ROCA_OLLAMA_MODEL", "ROCA_MODEL"]);
        let d_om = self.file.default_str("ollama_model");
        let d_m = self.file.default_str("model");
        let d_ka = self.file.default_str("ollama_keep_alive");
        Arc::new(Ollama::new(OllamaConfig {
            base_url: first_non_empty(&[&env_url, &cfg.base_url, &d_url]).to_string(),
            model: first_non_empty(&[&env_model, &cfg.model, &d_om, &d_m]).to_string(),
            keep_alive: first_non_empty(&[&cfg.keep_alive, &d_ka]).to_string(),
            think: cfg.think,
        }))
    }

    fn selection(&self, catalog: &Catalog, detected: &[String]) -> Selection {
        let raw = self.env_first(&[ENV_ORDER]);
        if !raw.is_empty() {
            return Selection {
                names: split_list(&raw),
                source: Source::Env,
                file: String::new(),
                key: ENV_ORDER.to_string(),
            };
        }
        if let Some(ref order) = self.file.models.order {
            return Selection {
                names: order.clone(),
                source: Source::Config,
                file: self.file.path.clone(),
                key: "models.order".to_string(),
            };
        }
        let default = default_order_from_detected(detected.to_vec());
        let names = default
            .into_iter()
            .filter(|n| catalog.contains_key(n))
            .collect();
        Selection {
            names,
            source: Source::Code,
            file: String::new(),
            key: String::new(),
        }
    }

    fn provider_key_warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        for (name, cfg) in &self.file.models.providers {
            let cmd = if !cfg.command.is_empty() {
                cfg.command.clone()
            } else {
                command_preset(name).map(|p| p.command).unwrap_or_default()
            };
            let templated: HashSet<String> = command_placeholders(&cmd).into_iter().collect();
            for key in cfg.values.keys() {
                if !known_provider_key(key) && !templated.contains(key) {
                    warnings.push(unknown_key_warning(
                        &format!("models.{name}.{key}"),
                        &self.file.path,
                    ));
                }
            }
        }
        warnings
    }

    fn budgeted(&self, mut cascade: Cascade) -> Cascade {
        if self.file.models.timeout_ms > 0 {
            cascade.timeout = Duration::from_millis(self.file.models.timeout_ms as u64);
        }
        if self.file.models.probe_ms > 0 {
            cascade.probe = Duration::from_millis(self.file.models.probe_ms as u64);
        }
        cascade
    }

    fn ordered_cascade(&self, order: &[String], key: &str) -> Result<Cascade, String> {
        if order.is_empty() {
            return Ok(Cascade::default());
        }
        let sel = Selection {
            names: order.to_vec(),
            source: Source::Config,
            file: self.file.path.clone(),
            key: key.to_string(),
        };
        let resolved = resolve(&sel, &self.catalog())?;
        Ok(self.budgeted(Cascade {
            providers: resolved.providers,
            warnings: resolved.warnings,
            dropped: resolved.dropped,
            ..Default::default()
        }))
    }
}

pub fn build_cascade(s: &Settings) -> Result<Cascade, String> {
    let catalog = s.catalog();
    let detected = detected_command_presets(s.look_ref());
    let selection = s.selection(&catalog, &detected);
    let resolved = resolve(&selection, &catalog)?;
    let mut warnings = s.file.warnings.clone();
    warnings.extend(s.provider_key_warnings());
    warnings.extend(resolved.warnings);
    let cascade = Cascade {
        providers: resolved.providers,
        detected_binaries: detected.clone(),
        fallback_diagnostics: missing_binary_diagnostics(&detected),
        disabled: resolved.disabled,
        warnings,
        dropped: resolved.dropped,
        factory_default: selection.source == Source::Code,
        ..Default::default()
    };
    Ok(s.budgeted(cascade))
}

pub fn build_interpret_cascade(s: &Settings) -> Result<Cascade, String> {
    s.ordered_cascade(&s.file.models.interpret_order, "models.interpret_order")
}

pub fn build_explore_cascade(s: &Settings) -> Result<Cascade, String> {
    s.ordered_cascade(&s.file.models.explore_order, "models.explore_order")
}

pub fn uses_command_transport(file: &ConfigFile, name: &str) -> bool {
    let name = normalize(name);
    if file
        .models
        .providers
        .get(&name)
        .is_some_and(|c| !c.command.is_empty())
    {
        return true;
    }
    command_preset(&name).is_some()
}

fn missing_binary_diagnostics(detected: &[String]) -> Vec<Attempt> {
    let mut out = Vec::new();
    for name in missing_command_presets(detected) {
        let preset = command_preset(&name).unwrap();
        let base = Path::new(&preset.command[0])
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| preset.command[0].clone());
        out.push(Attempt {
            name,
            ready: false,
            model_id: preset.model,
            reason: format!("{base} binary not found in PATH"),
            action: preset.action,
        });
    }
    out
}

fn build_binary_preset(
    file: &ConfigFile,
    runner_dir: &str,
    name: &str,
    preset: &CommandPreset,
) -> Result<Arc<dyn Provider>, String> {
    let cfg = file.models.providers.get(name).cloned().unwrap_or_default();
    if retired_provider_config(name, &cfg) {
        return Err(ERR_RETIRED_TRANSPORT.to_string());
    }
    let (command, action, response_format) = if cfg.command.is_empty() {
        let rf = if cfg.response_format.is_empty() {
            preset.response_format.clone()
        } else {
            cfg.response_format.clone()
        };
        (preset.command.clone(), preset.action.clone(), rf)
    } else {
        (
            cfg.command.clone(),
            String::new(),
            cfg.response_format.clone(),
        )
    };
    let d_name = file.default_str(&format!("{name}_model"));
    let model = first_non_empty(&[&cfg.model, &d_name, &preset.model]).to_string();
    let models = declared_models(&preset.models, &cfg.models);
    let timeout_seconds = if cfg.timeout_seconds > 0 {
        cfg.timeout_seconds
    } else {
        preset.timeout_seconds
    };
    build_local_binary(
        &file.path,
        runner_dir,
        name,
        command,
        model,
        models,
        cfg.values,
        timeout_seconds,
        action,
        response_format,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_local_binary(
    file_path: &str,
    runner_dir: &str,
    name: &str,
    command: Vec<String>,
    model: String,
    models: Vec<String>,
    mut variables: BTreeMap<String, String>,
    timeout_seconds: i64,
    action: String,
    response_format: String,
) -> Result<Arc<dyn Provider>, String> {
    variables.insert("model".to_string(), model.clone());
    let timeout = if timeout_seconds > 0 {
        Duration::from_secs(timeout_seconds as u64)
    } else {
        Duration::ZERO
    };
    let lb = LocalBinary::new(LocalBinaryConfig {
        name: name.to_string(),
        command,
        model,
        models,
        variables,
        file: file_path.to_string(),
        work_dir: runner_dir.to_string(),
        timeout,
        action,
        response_format,
    })?;
    Ok(Arc::new(lb))
}

fn declared_models(shipped: &[String], declared: &[String]) -> Vec<String> {
    if declared.is_empty() {
        return shipped.to_vec();
    }
    let mut out = shipped.to_vec();
    out.extend(declared.iter().cloned());
    out
}

fn retired_provider_config(name: &str, cfg: &ProviderConfig) -> bool {
    if name == NAME_OLLAMA || !cfg.command.is_empty() {
        return false;
    }
    !cfg.base_url.is_empty() || cfg.retired_credential
}

fn split_list(raw: &str) -> Vec<String> {
    raw.replace(',', " ")
        .split_whitespace()
        .map(str::to_string)
        .collect()
}
