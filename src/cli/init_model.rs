//! Init model change guidance matching `roca-playground/internal/cli/init_model.go` byte-for-byte.

use crate::core::config::ConfigFile;
use crate::provider;

pub fn init_model_change(name: &str, model: &str, path: &str) -> String {
    let file = ConfigFile::load(path).unwrap_or_default();
    let order_override = !std::env::var(provider::ENV_ORDER)
        .unwrap_or_default()
        .trim()
        .is_empty();
    let model_overrides = init_model_environment_overrides(name, model, &file);
    let change = format!("roca model set <id> or models.{name}.model in {path}");
    let effective_change = if order_override {
        format!("models.<provider>.model in {path}")
    } else {
        change.clone()
    };

    let mut governing = Vec::new();
    let mut unset = Vec::new();
    if order_override {
        governing.push(provider::ENV_ORDER.to_string());
        unset.push(provider::ENV_ORDER.to_string());
    }
    if !model_overrides.is_empty() {
        governing.push(model_overrides[0].clone());
        unset.extend(model_overrides);
    }
    let mut guidance = if !governing.is_empty() {
        format!(
            "change {} directly; or unset {} before using {effective_change}",
            governing.join(" and "),
            unset.join(" and ")
        )
    } else {
        effective_change
    };
    if order_override {
        guidance = format!("{change}; {guidance}");
    }
    let transport = init_model_transport_override(name, path, &file);
    if !transport.is_empty() {
        guidance.push_str(&format!(
            "; transport is governed by {transport}; remove or change it to use the built-in transport"
        ));
    }
    format!("{guidance}; run roca doctor to confirm who will answer")
}

fn init_model_environment_overrides(name: &str, model: &str, file: &ConfigFile) -> Vec<String> {
    let keys: &[&str] = match name {
        provider::NAME_CODEX => &["ROCA_CODEX_MODEL"],
        provider::NAME_OLLAMA => &["ROCA_OLLAMA_MODEL", "ROCA_MODEL"],
        _ => &[],
    };
    if (name == provider::NAME_CODEX && provider::uses_command_transport(file, name))
        || (name == provider::NAME_OLLAMA
            && file
                .models
                .providers
                .get(name)
                .is_some_and(|cfg| !cfg.command.is_empty()))
    {
        return Vec::new();
    }
    let mut overrides = Vec::new();
    for key in keys {
        if !std::env::var(key).unwrap_or_default().is_empty() {
            overrides.push((*key).to_string());
        }
    }
    if !overrides.is_empty() && std::env::var(&overrides[0]).unwrap_or_default() != model {
        return Vec::new();
    }
    overrides
}

fn init_model_transport_override(name: &str, path: &str, file: &ConfigFile) -> String {
    if file
        .models
        .providers
        .get(name)
        .is_some_and(|cfg| !cfg.command.is_empty())
    {
        format!("models.{name}.command in {path}")
    } else {
        String::new()
    }
}
