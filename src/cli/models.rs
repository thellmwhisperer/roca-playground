//! `models`, `login`, `model check`, and `model set` commands matching
//! `roca-playground/internal/cli/models.go` byte-for-byte.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::Arc;

use serde::Serialize;

use crate::cli::helpers::{detected_agents_line, or_dash};
use crate::cli::model_validation::{
    ModelPickerFn, ModelValidationBackend, ProviderModelBackend, validated_model,
};
use crate::cli::render::print_json;
use crate::cli::style::{TermFd, mark};
use crate::core::config::{self, Change, ConfigFile, Paths, go_quote};
use crate::core::securefile;
use crate::provider::{self, Cascade, ModelsListing};

pub const ERR_NO_PROVIDER_DECLARED: &str = "no provider is declared";
pub const ERR_NO_PROVIDER_USABLE: &str = "no declared provider can be used by this build";

#[derive(Serialize)]
struct ModelsJsonEnvelope<'a> {
    providers: &'a [ModelsListing],
    reason: String,
    source_sha: &'a str,
    version: &'a str,
    warnings: &'a [String],
}

#[derive(Serialize)]
struct ModelCheckJsonEnvelope<'a> {
    configuration_changed: bool,
    model: &'a str,
    provider: &'a str,
    ready: bool,
    reason: &'a str,
    warnings: &'a [String],
}

#[derive(Serialize)]
struct ModelSetJsonEnvelope<'a> {
    configuration: &'a str,
    model: &'a str,
    provider: &'a str,
    source: &'a str,
}

pub fn run_models(
    out: &mut dyn Write,
    out_tty: bool,
    json_mode: bool,
    version: &str,
    commit: &str,
    paths: &Paths,
) -> Result<(), String> {
    let file = ConfigFile::load(&paths.config)?;
    let cascade = provider::build_cascade(&provider::Settings {
        file,
        runner_dir: paths.runner.clone(),
        env: Some(Arc::new(|k| std::env::var(k).unwrap_or_default())),
        look_path: None,
    })?;
    let listings = cascade.models();
    if json_mode {
        let env = ModelsJsonEnvelope {
            providers: &listings,
            reason: empty_cascade_text(&cascade, &listings),
            source_sha: commit,
            version,
            warnings: &cascade.warnings,
        };
        return print_json(out, &env);
    }
    render_models(out, out_tty, &cascade, &listings);
    Ok(())
}

pub fn render_models(
    out: &mut dyn Write,
    out_tty: bool,
    cascade: &Cascade,
    listings: &[ModelsListing],
) {
    print_cascade_warnings(out, &cascade.warnings);
    if listings.is_empty() {
        let _ = writeln!(out, "{}", empty_cascade_reason(cascade));
        return;
    }
    let _ = writeln!(out, "providers, in the declared order:");
    for listing in listings {
        let _ = writeln!(
            out,
            "  {} {} · model {}",
            mark(out_tty, listing.ready),
            listing.name,
            or_dash(&listing.selected)
        );
        if !listing.ready {
            let _ = writeln!(out, "      {}", or_dash(&listing.reason));
            continue;
        }
        if listing.models.is_empty() {
            let _ = writeln!(out, "      no models reported");
            continue;
        }
        for model in &listing.models {
            if model == &listing.selected {
                let _ = writeln!(out, "      {model} (selected)");
            } else {
                let _ = writeln!(out, "      {model}");
            }
        }
    }
}

pub fn render_model_detection(
    out: &mut dyn Write,
    detected: &[String],
    missing: &[String],
    factory: bool,
    selected: &str,
) {
    let _ = writeln!(
        out,
        "model binaries detected: {}",
        detected_agents_line(detected)
    );
    let _ = writeln!(
        out,
        "model binaries not found: {}",
        detected_agents_line(missing)
    );
    if !factory {
        return;
    }
    if selected.is_empty() {
        let _ = writeln!(
            out,
            "factory default selected: none (no model provider is ready)"
        );
    } else if detected.iter().any(|d| d == selected) {
        let _ = writeln!(
            out,
            "factory default selected: {selected} (existing local CLI session; confirm it with roca model check {selected})"
        );
    } else {
        let _ = writeln!(out, "factory default selected: {selected} (local runtime)");
    }
}

pub fn model_change(name: &str, path: &str) -> String {
    if provider::command_preset_names().contains(&name) {
        format!("roca model set <id> or models.{name}.model in {path}")
    } else {
        format!("models.{name}.model in {path}")
    }
}

pub fn model_choice_source(path: &str, name: &str, model: &str) -> String {
    if name == provider::NAME_OLLAMA {
        for key in ["ROCA_OLLAMA_MODEL", "ROCA_MODEL"] {
            if std::env::var(key).unwrap_or_default() == model {
                return format!("from {key}");
            }
        }
    }
    let preset = provider::command_preset_names().contains(&name);
    if let Ok(file) = ConfigFile::load(path) {
        let cfg_model = file
            .models
            .providers
            .get(name)
            .map(|p| p.model.as_str())
            .unwrap_or("");
        if cfg_model == model
            || file.default_str(&format!("{name}_model")) == model
            || (!preset && file.default_str("model") == model)
        {
            return format!("from {path}");
        }
    }
    "built-in default".to_string()
}

pub fn run_model_check(
    out: &mut dyn Write,
    json_mode: bool,
    backend_override: Option<&dyn ModelValidationBackend>,
    paths: &Paths,
    args: &[String],
) -> Result<(), String> {
    let file = ConfigFile::load(&paths.config)?;
    let (name, model, warnings) = match effective_model_target(paths, &file, args) {
        Ok(ok) => ok,
        Err(EmptyOrErr::Empty(reason, warnings)) => {
            return report_nothing_to_check(out, json_mode, reason, &warnings);
        }
        Err(EmptyOrErr::Err(e)) => return Err(e),
    };
    if !json_mode {
        print_cascade_warnings(out, &warnings);
    }
    let default_backend;
    let backend: &dyn ModelValidationBackend = match backend_override {
        Some(b) => b,
        None => {
            default_backend = ProviderModelBackend::new(paths.clone(), file);
            &default_backend
        }
    };
    backend.probe(&name, &model).map_err(|e| {
        format!("{name} model {model} failed its account probe: {e}; configuration was not changed")
    })?;
    if json_mode {
        let env = ModelCheckJsonEnvelope {
            configuration_changed: false,
            model: &model,
            provider: &name,
            ready: true,
            reason: "",
            warnings: &warnings,
        };
        return print_json(out, &env);
    }
    let _ = writeln!(
        out,
        "{name} model {model} answered the probe; configuration was not changed"
    );
    let _ = writeln!(
        out,
        "authentication: {name} answers through its own CLI session; La Roca stores no secrets"
    );
    Ok(())
}

fn report_nothing_to_check(
    out: &mut dyn Write,
    json_mode: bool,
    reason: &str,
    warnings: &[String],
) -> Result<(), String> {
    if json_mode {
        let env = ModelCheckJsonEnvelope {
            configuration_changed: false,
            model: "",
            provider: "",
            ready: false,
            reason,
            warnings,
        };
        return print_json(out, &env);
    }
    print_cascade_warnings(out, warnings);
    let _ = writeln!(
        out,
        "{reason}, so there is no model to probe; configuration was not changed"
    );
    Ok(())
}

pub fn print_cascade_warnings(out: &mut dyn Write, warnings: &[String]) {
    for warning in warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
}

enum EmptyOrErr {
    Empty(&'static str, Vec<String>),
    Err(String),
}

fn effective_model_target(
    paths: &Paths,
    file: &ConfigFile,
    args: &[String],
) -> Result<(String, String, Vec<String>), EmptyOrErr> {
    if args.is_empty() {
        return first_cascade_provider(paths, file);
    }
    let name = args[0].trim().to_lowercase();
    let known = known_provider_names(file);
    if !known.iter().any(|k| k == &name) {
        return Err(EmptyOrErr::Err(format!(
            "there is no provider {}\n\n{}",
            go_quote(&args[0]),
            known_providers_help(&known)
        )));
    }
    let (model, warnings) =
        effective_provider_model(paths, file, &name).map_err(EmptyOrErr::Err)?;
    Ok((name, model, warnings))
}

fn first_cascade_provider(
    paths: &Paths,
    file: &ConfigFile,
) -> Result<(String, String, Vec<String>), EmptyOrErr> {
    let cascade = provider::build_cascade(&provider::Settings {
        file: file.clone(),
        runner_dir: paths.runner.clone(),
        env: Some(Arc::new(|k| std::env::var(k).unwrap_or_default())),
        look_path: None,
    })
    .map_err(EmptyOrErr::Err)?;
    if cascade.providers.is_empty() {
        let reason = empty_cascade_reason(&cascade);
        return Err(EmptyOrErr::Empty(reason, cascade.warnings));
    }
    Ok((
        cascade.providers[0].name().to_string(),
        cascade.providers[0].model_id().to_string(),
        cascade.warnings,
    ))
}

pub fn empty_cascade_reason(cascade: &Cascade) -> &'static str {
    if cascade.disabled || cascade.dropped.is_empty() {
        ERR_NO_PROVIDER_DECLARED
    } else {
        ERR_NO_PROVIDER_USABLE
    }
}

pub fn empty_cascade_text(cascade: &Cascade, listings: &[ModelsListing]) -> String {
    if !listings.is_empty() {
        return String::new();
    }
    empty_cascade_reason(cascade).to_string()
}

fn effective_provider_model(
    paths: &Paths,
    file: &ConfigFile,
    name: &str,
) -> Result<(String, Vec<String>), String> {
    let mut cloned = file.clone();
    cloned.models.order = Some(vec![name.to_string()]);
    let cascade = provider::build_cascade(&provider::Settings {
        file: cloned,
        runner_dir: paths.runner.clone(),
        env: Some(Arc::new(|key| {
            if key == provider::ENV_ORDER {
                String::new()
            } else {
                std::env::var(key).unwrap_or_default()
            }
        })),
        look_path: None,
    })?;
    for candidate in &cascade.providers {
        if candidate.name() == name {
            return Ok((candidate.model_id().to_string(), cascade.warnings));
        }
    }
    Err(format!(
        "provider {name} cannot be built for a model check{}",
        warning_detail(&cascade.warnings)
    ))
}

pub fn warning_detail(warnings: &[String]) -> String {
    if warnings.is_empty() {
        String::new()
    } else {
        format!(": {}", warnings.join("; "))
    }
}

#[allow(clippy::too_many_arguments)]
pub fn run_model_set(
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    in_reader: &mut dyn Read,
    in_fd: Option<TermFd>,
    json_mode: bool,
    backend_override: Option<&dyn ModelValidationBackend>,
    picker_override: Option<&mut ModelPickerFn>,
    paths: &Paths,
    args: &[String],
) -> Result<(), String> {
    match args.len() {
        0 => model_set_current_input(
            out,
            err_out,
            in_reader,
            in_fd,
            json_mode,
            backend_override,
            picker_override,
            paths,
            "",
        ),
        1 => model_set_argument(
            out,
            err_out,
            in_reader,
            in_fd,
            json_mode,
            backend_override,
            picker_override,
            paths,
            &args[0],
        ),
        _ => model_set_context(
            out,
            err_out,
            in_reader,
            in_fd,
            json_mode,
            backend_override,
            picker_override,
            paths,
            &args[0],
            &args[1],
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn model_set_current_input(
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    in_reader: &mut dyn Read,
    in_fd: Option<TermFd>,
    json_mode: bool,
    backend_override: Option<&dyn ModelValidationBackend>,
    picker_override: Option<&mut ModelPickerFn>,
    paths: &Paths,
    model: &str,
) -> Result<(), String> {
    let file = ConfigFile::load(&paths.config)?;
    let (name, _, _) = match first_cascade_provider(paths, &file) {
        Ok(ok) => ok,
        Err(EmptyOrErr::Empty(reason, warnings)) => {
            return Err(format!(
                "there is no provider to set a model for: {reason}{}; run `roca doctor` to inspect the configuration",
                warning_detail(&warnings)
            ));
        }
        Err(EmptyOrErr::Err(e)) => return Err(e),
    };
    model_set_context(
        out,
        err_out,
        in_reader,
        in_fd,
        json_mode,
        backend_override,
        picker_override,
        paths,
        &name,
        model,
    )
}

#[allow(clippy::too_many_arguments)]
fn model_set_argument(
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    in_reader: &mut dyn Read,
    in_fd: Option<TermFd>,
    json_mode: bool,
    backend_override: Option<&dyn ModelValidationBackend>,
    picker_override: Option<&mut ModelPickerFn>,
    paths: &Paths,
    argument: &str,
) -> Result<(), String> {
    let file = ConfigFile::load(&paths.config)?;
    let name = argument.trim().to_lowercase();
    if known_provider_names(&file).iter().any(|k| k == &name) {
        return model_set_context(
            out,
            err_out,
            in_reader,
            in_fd,
            json_mode,
            backend_override,
            picker_override,
            paths,
            &name,
            "",
        );
    }
    model_set_current_input(
        out,
        err_out,
        in_reader,
        in_fd,
        json_mode,
        backend_override,
        picker_override,
        paths,
        argument,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn model_set_context(
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    in_reader: &mut dyn Read,
    in_fd: Option<TermFd>,
    json_mode: bool,
    backend_override: Option<&dyn ModelValidationBackend>,
    picker_override: Option<&mut ModelPickerFn>,
    paths: &Paths,
    raw_name: &str,
    model_id: &str,
) -> Result<(), String> {
    let name = raw_name.trim().to_lowercase();
    let file = ConfigFile::load(&paths.config)?;
    let known = known_provider_names(&file);
    if !known.iter().any(|k| k == &name) {
        return Err(format!(
            "there is no provider {}\n\n{}",
            go_quote(raw_name),
            known_providers_help(&known)
        ));
    }
    let model = validated_model(
        backend_override,
        picker_override,
        json_mode,
        in_reader,
        in_fd,
        err_out,
        paths,
        &file,
        &name,
        model_id,
    )?;
    config::set_provider_model(&paths.config, &name, &model)?;
    let source = model_choice_source(&paths.config, &name, &model);
    if json_mode {
        let env = ModelSetJsonEnvelope {
            configuration: &paths.config,
            model: &model,
            provider: &name,
            source: &source,
        };
        return print_json(out, &env);
    }
    let _ = writeln!(out, "{name} model set to {model} ({source})");
    Ok(())
}

pub fn known_provider_names(file: &ConfigFile) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut names = Vec::new();
    let mut add = |raw: &str| {
        let name = raw.trim().to_lowercase();
        if !name.is_empty() && seen.insert(name.clone()) {
            names.push(name);
        }
    };
    add(provider::NAME_CODEX);
    add(provider::NAME_OLLAMA);
    for name in provider::command_preset_names() {
        add(name);
    }
    for name in file.models.providers.keys() {
        add(name);
    }
    for name in file.models.order.as_deref().unwrap_or(&[]) {
        add(name);
    }
    names
}

pub fn known_providers_help(names: &[String]) -> String {
    format!(
        "Known providers: {}\n\nSee the configured providers with `roca doctor`.",
        names.join(", ")
    )
}

pub fn write_init_model_choice(
    paths: &Paths,
    provider_name: &str,
    model: &str,
) -> Result<securefile::Outcome, String> {
    let mut outcome = securefile::Outcome {
        runtime: "roca".to_string(),
        path: paths.config.clone(),
        changed: false,
        backup: String::new(),
    };
    let previous = std::fs::read(&paths.config)
        .map_err(|e| format!("read the init-owned configuration at {}: {e}", paths.config))?;
    let prev_str = String::from_utf8_lossy(&previous).into_owned();
    let changes = vec![
        Change::prepend_unique(
            "models",
            "order",
            provider_name,
            provider::default_order(None),
        ),
        Change::set_value(
            format!("models.{provider_name}"),
            "model",
            serde_json::Value::String(model.to_string()),
        ),
    ];
    let updated = config::apply_text(&prev_str, &changes)?;
    if updated == prev_str {
        return Ok(outcome);
    }
    securefile::replace(
        std::path::Path::new(&paths.config),
        updated.as_bytes(),
        Some(&previous),
    )?;
    outcome.changed = true;
    Ok(outcome)
}
