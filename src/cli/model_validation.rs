//! Model catalogue verification, account probe, and terminal arrow picker matching
//! `roca-playground/internal/cli/model_validation.go` byte-for-byte.

use std::collections::HashSet;
use std::io::{BufReader, Read, Write};
use std::sync::Arc;
use std::time::Duration;

use crate::cli::style::{TermFd, is_terminal_fd};
use crate::core::config::{ConfigFile, Paths, go_quote};
use crate::provider::{self, Provider};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelCatalogue {
    pub ids: Vec<String>,
}

pub trait ModelValidationBackend {
    fn catalogue(&self, name: &str, current: &str) -> Result<ModelCatalogue, String>;
    fn probe(&self, name: &str, model: &str) -> Result<(), String>;
}

pub type ModelPickerFn =
    Box<dyn FnMut(&mut dyn Read, &mut dyn Write, &[String], &str) -> Result<String, String>>;

pub struct ProviderModelBackend {
    pub paths: Paths,
    pub file: ConfigFile,
}

impl ProviderModelBackend {
    pub fn new(paths: Paths, file: ConfigFile) -> Self {
        Self { paths, file }
    }

    fn timeout(&self) -> Duration {
        if self.file.models.probe_ms > 0 {
            Duration::from_millis(self.file.models.probe_ms as u64)
        } else {
            provider::PROBE_TIMEOUT
        }
    }

    fn candidate(&self, name: &str, model: &str) -> Result<Arc<dyn Provider>, String> {
        let mut file = self.file.clone();
        let entry = file.models.providers.entry(name.to_string()).or_default();
        entry.model = model.to_string();
        entry.values.insert("model".to_string(), model.to_string());
        file.models.order = Some(vec![name.to_string()]);
        let cascade = provider::build_cascade(&provider::Settings {
            file,
            runner_dir: self.paths.runner.clone(),
            env: Some(Arc::new(validation_environment)),
            look_path: None,
        })?;
        if cascade.providers.len() != 1 {
            if !cascade.warnings.is_empty() {
                return Err(format!(
                    "provider {name} cannot be built for validation: {}",
                    cascade.warnings.join("; ")
                ));
            }
            return Err(format!("provider {name} cannot be built for validation"));
        }
        Ok(Arc::clone(&cascade.providers[0]))
    }
}

impl ModelValidationBackend for ProviderModelBackend {
    fn catalogue(&self, name: &str, current: &str) -> Result<ModelCatalogue, String> {
        let candidate = self.candidate(name, current)?;
        if let Some(choices) = candidate.model_choices() {
            return Ok(ModelCatalogue {
                ids: canonical_model_ids(&choices),
            });
        }
        let report = candidate.models(self.timeout());
        if !report.ready {
            return Err(report.reason);
        }
        Ok(ModelCatalogue {
            ids: canonical_model_ids(&report.models),
        })
    }

    fn probe(&self, name: &str, model: &str) -> Result<(), String> {
        let candidate = self.candidate(name, model)?;
        let mut timeout = self.timeout();
        if let Some(rt) = candidate.request_timeout()
            && self.file.models.probe_ms <= 0
        {
            timeout = rt;
        }
        provider::probe_model(candidate.as_ref(), timeout)
    }
}

pub fn validation_environment(key: &str) -> String {
    match key {
        provider::ENV_ORDER | "ROCA_CODEX_MODEL" | "ROCA_OLLAMA_MODEL" | "ROCA_MODEL" => {
            String::new()
        }
        _ => std::env::var(key).unwrap_or_default(),
    }
}

pub fn canonical_model_ids(models: &[String]) -> Vec<String> {
    let mut seen = HashSet::with_capacity(models.len());
    let mut canonical = Vec::with_capacity(models.len());
    for model in models {
        let trimmed = model.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
            canonical.push(trimmed.to_string());
        }
    }
    canonical.sort();
    canonical
}

pub fn catalogue_remedy(file: &ConfigFile, name: &str) -> String {
    if provider::uses_command_transport(file, name) {
        format!("declare it in models.{name}.models to offer it")
    } else {
        format!("pull it into {name} first")
    }
}

#[allow(clippy::too_many_arguments)]
pub fn validated_model(
    backend_override: Option<&dyn ModelValidationBackend>,
    picker_override: Option<&mut ModelPickerFn>,
    json_mode: bool,
    in_reader: &mut dyn Read,
    in_fd: Option<TermFd>,
    err_out: &mut dyn Write,
    paths: &Paths,
    file: &ConfigFile,
    name: &str,
    requested: &str,
) -> Result<String, String> {
    let default_backend;
    let backend: &dyn ModelValidationBackend = match backend_override {
        Some(b) => b,
        None => {
            default_backend = ProviderModelBackend::new(paths.clone(), file.clone());
            &default_backend
        }
    };
    let current = file
        .models
        .providers
        .get(name)
        .map(|p| p.model.as_str())
        .unwrap_or("");
    let catalogue = backend.catalogue(name, current).map_err(|e| {
        format!("read {name}'s model catalogue: {e}; configuration was not changed")
    })?;
    if catalogue.ids.is_empty() {
        return Err(format!(
            "{name}'s model catalogue is empty; configuration was not changed"
        ));
    }

    let mut model = requested.trim().to_string();
    if model.is_empty() {
        model = if let Some(picker) = picker_override {
            picker(in_reader, err_out, &catalogue.ids, current)
                .map_err(|e| format!("choose a model: {e}; configuration was not changed"))?
        } else {
            if json_mode || !is_terminal_fd(in_fd) {
                return Err("model selection needs an interactive terminal; rerun with an explicit model ID; configuration was not changed".to_string());
            }
            terminal_arrow_model_picker(in_reader, in_fd, err_out, &catalogue.ids, current)
                .map_err(|e| format!("choose a model: {e}; configuration was not changed"))?
        };
    }

    if !catalogue.ids.iter().any(|id| id == &model) {
        return Err(format!(
            "model {} is not in {name}'s catalogue ({}); {}; configuration was not changed",
            go_quote(&model),
            catalogue.ids.join(", "),
            catalogue_remedy(file, name)
        ));
    }
    backend.probe(name, &model).map_err(|e| {
        format!("{name} model {model} failed its account probe: {e}; configuration was not changed")
    })?;
    Ok(model)
}

pub fn terminal_arrow_model_picker(
    in_reader: &mut dyn Read,
    in_fd: Option<TermFd>,
    out: &mut dyn Write,
    models: &[String],
    current: &str,
) -> Result<String, String> {
    #[cfg(unix)]
    {
        let Some(fd) = in_fd else {
            return Err("model picker needs an interactive terminal".to_string());
        };
        if !is_terminal_fd(Some(fd)) {
            return Err("model picker needs an interactive terminal".to_string());
        }
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut raw = orig;
        unsafe {
            libc::cfmakeraw(&mut raw);
        }
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let res = read_arrow_model_choice(in_reader, out, models, current);
        unsafe {
            let _ = libc::tcsetattr(fd, libc::TCSANOW, &orig);
        }
        res
    }
    #[cfg(not(unix))]
    {
        let _ = (in_reader, in_fd, out, models, current);
        Err("model picker needs an interactive terminal".to_string())
    }
}

pub fn read_arrow_model_choice(
    in_reader: &mut dyn Read,
    out: &mut dyn Write,
    models: &[String],
    current: &str,
) -> Result<String, String> {
    if models.is_empty() {
        return Err("there are no models to choose from".to_string());
    }
    let mut selected = models.iter().position(|m| m == current).unwrap_or(0);
    let mut reader = BufReader::new(in_reader);
    let mut first_draw = true;
    loop {
        if !first_draw {
            let _ = write!(out, "\x1b[{}A", models.len() + 1);
        }
        first_draw = false;
        let _ = write!(out, "Choose a model. Use ↑/↓ and Enter:\r\n");
        for (index, model) in models.iter().enumerate() {
            let marker = if index == selected { "> " } else { "  " };
            let _ = write!(out, "\x1b[2K{marker}{model}\r\n");
        }
        let _ = out.flush();

        let mut buf = [0u8; 1];
        if let Err(e) = reader.read_exact(&mut buf) {
            return Err(e.to_string());
        }
        match buf[0] {
            b'\r' | b'\n' => return Ok(models[selected].clone()),
            3 => return Err("selection canceled".to_string()),
            0x1b => {
                let mut seq = [0u8; 2];
                if reader.read_exact(&mut seq).is_err() || seq[0] != b'[' {
                    continue;
                }
                match seq[1] {
                    b'A' => selected = (selected + models.len() - 1) % models.len(),
                    b'B' => selected = (selected + 1) % models.len(),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}
