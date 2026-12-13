//! Human diagnosis and provider narration rendering matching
//! `roca-playground/internal/cli/diagnosis.go` byte-for-byte.

use std::io::Write;

use chrono::{DateTime, NaiveDateTime};

use crate::cli::helpers::{detected_agents_line, or_dash};
use crate::cli::init_model::init_model_change;
use crate::cli::models::{model_change, model_choice_source, render_model_detection};
use crate::cli::style::mark;
use crate::service::{Bedrock, DoctorProvider, DoctorReport, InitModel};

const SUPPORTED_AGENT_FAMILIES: &[&str] = &[
    "claude",
    "claude-desktop",
    "cowork",
    "codex",
    "opencode",
    "zcode",
    "pi",
    "hermes",
    "grok",
    "cursor",
];

pub fn missing_agent_families(detected: &[String]) -> Vec<String> {
    SUPPORTED_AGENT_FAMILIES
        .iter()
        .filter(|fam| !detected.iter().any(|d| d == *fam))
        .map(|s| (*s).to_string())
        .collect()
}

pub fn missing_agents_line(detected: &[String]) -> String {
    detected_agents_line(&missing_agent_families(detected))
}

pub fn render_doctor(out: &mut dyn Write, tty: bool, report: &DoctorReport) {
    let _ = writeln!(out, "roca {} ({})", report.version, report.source_sha);
    let _ = writeln!(
        out,
        "database: {} · {} memories",
        report.db_path, report.memories
    );
    render_bedrock(out, report.bedrock.as_ref());
    if report.config_exists {
        let _ = writeln!(out, "configuration: {}", report.config_path);
    } else {
        let _ = writeln!(
            out,
            "configuration: {} (does not exist: defaults in use)",
            report.config_path
        );
    }
    let detected_agents = report.detected_agents.as_deref().unwrap_or(&[]);
    let _ = writeln!(
        out,
        "agents detected: {}",
        detected_agents_line(detected_agents)
    );
    let _ = writeln!(
        out,
        "agents not found: {}",
        missing_agents_line(detected_agents)
    );
    render_model_detection(
        out,
        report.detected_model_binaries.as_deref().unwrap_or(&[]),
        report.missing_model_binaries.as_deref().unwrap_or(&[]),
        report.factory_default,
        &report.factory_default_provider,
    );
    let _ = writeln!(
        out,
        "authentication: local agent models use their own CLI sessions; La Roca stores no secrets"
    );

    for warning in &report.warnings {
        let _ = writeln!(out, "warning: {warning}");
    }
    if !report.layer_repairs.is_empty() {
        let _ = writeln!(out, "runtime_layers_not_in_registry: failed");
        for command in &report.layer_repairs {
            let _ = writeln!(out, "      remedy: run `{command}`");
        }
    }

    render_provider_diagnosis(out, tty, report);

    if !report.prompt_path.is_empty() {
        if report.prompt_exists {
            let _ = writeln!(
                out,
                "agent prompt: {} (paste it into agent instructions)",
                report.prompt_path
            );
        } else {
            let _ = writeln!(out, "agent prompt: missing at {}", report.prompt_path);
            let _ = writeln!(out, "      remedy: run `roca init` to generate it");
        }
    }
    if !report.capability_proposals.is_empty() {
        let _ = writeln!(out, "open capability proposals:");
        for proposal in &report.capability_proposals {
            let _ = writeln!(out, "  - {proposal}");
        }
    }
}

pub fn render_providers(
    out: &mut dyn Write,
    tty: bool,
    config_path: &str,
    providers: &[DoctorProvider],
) {
    for p in providers {
        let status = if p.ready { "working" } else { "failed" };
        let _ = writeln!(
            out,
            "  {} {} · model {} ({} · change with: {}) · probe {}",
            mark(tty, p.ready),
            p.provider,
            or_dash(&p.model),
            model_choice_source(config_path, &p.provider, &p.model),
            model_change(&p.provider, config_path),
            status
        );
        if !p.ready {
            let _ = writeln!(out, "      {}", or_dash(&p.reason));
            if !p.action.is_empty() {
                let _ = writeln!(out, "      remedy: {}", p.action);
            }
        }
    }
}

pub fn render_interpretation(out: &mut dyn Write, tty: bool, report: &DoctorReport) {
    if report.interpreters.is_empty() {
        return;
    }
    let _ = writeln!(out, "interpretation providers, in the declared order:");
    render_providers(out, tty, &report.config_path, &report.interpreters);
    if !report.interpret_provider.is_empty() {
        let _ = writeln!(
            out,
            "the one that is going to read the result rows: {} (the rows go to it and to no other provider)",
            report.interpret_provider
        );
        return;
    }
    let _ = writeln!(
        out,
        "no interpretation provider is available: the result rows fall back to the provider that writes the SQL"
    );
}

pub fn render_exploration(out: &mut dyn Write, tty: bool, report: &DoctorReport) {
    if report.explorers.is_empty() {
        return;
    }
    let _ = writeln!(out, "deep exploration providers, in the declared order:");
    render_providers(out, tty, &report.config_path, &report.explorers);
    if !report.explore_provider.is_empty() {
        let _ = writeln!(
            out,
            "the one that is going to read deep exploration rows: {}",
            report.explore_provider
        );
        return;
    }
    let _ = writeln!(
        out,
        "no deep exploration provider is available: deep mode falls back to interpretation order, then main order"
    );
}

pub fn render_init_answer(out: &mut dyn Write, config_path: &str, model: Option<&InitModel>) {
    let Some(model) = model.filter(|m| m.ready) else {
        let _ = writeln!(
            out,
            "answering: none · configuration: {config_path} · change with: models.order and models.<provider>.model in that file; run roca doctor to confirm who will answer"
        );
        return;
    };
    let mut line = format!(
        "answering: {}/{} ({}) · configuration: {config_path}",
        model.provider,
        model.model,
        model_choice_source(config_path, &model.provider, &model.model),
    );
    if model.command_transport {
        line.push_str(" · uses the existing local CLI session; confirm it with roca model check");
    }
    line.push_str(" · change with: ");
    line.push_str(&init_model_change(
        &model.provider,
        &model.model,
        config_path,
    ));
    let _ = writeln!(out, "{line}");
}

pub fn render_bootstrap(
    out: &mut dyn Write,
    config_path: &str,
    detected: &[String],
    missing: &[String],
    factory: bool,
    selected: &str,
    model: Option<&InitModel>,
) {
    render_model_detection(out, detected, missing, factory, selected);
    render_init_answer(out, config_path, model);
}

pub fn render_bedrock(out: &mut dyn Write, bedrock: Option<&Bedrock>) {
    let Some(bedrock) = bedrock else {
        let _ = writeln!(out, "bedrock: your memory has no history yet");
        return;
    };
    let date = if let Ok(dt) = DateTime::parse_from_rfc3339(&bedrock.timestamp) {
        dt.format("%d %b %Y").to_string()
    } else if let Ok(dt) = NaiveDateTime::parse_from_str(&bedrock.timestamp, "%Y-%m-%d %H:%M:%S") {
        dt.format("%d %b %Y").to_string()
    } else {
        bedrock.timestamp.clone()
    };
    if !bedrock.project.is_empty() {
        let _ = writeln!(
            out,
            "bedrock: your memory reaches back to {date} (first session: {})",
            bedrock.project
        );
    } else {
        let _ = writeln!(out, "bedrock: your memory reaches back to {date}");
    }
}

pub fn render_provider_diagnosis(out: &mut dyn Write, tty: bool, report: &DoctorReport) {
    let providers = report.providers.as_deref().unwrap_or(&[]);
    if report.model_disabled && providers.is_empty() {
        let _ = writeln!(out, "model: turned off by configuration");
    } else if providers.is_empty() {
        let _ = writeln!(out, "model: no provider declared");
    } else {
        let _ = writeln!(out, "providers, in the declared order:");
        render_providers(out, tty, &report.config_path, providers);
    }

    if !report.titular_provider.is_empty() {
        let _ = writeln!(
            out,
            "the one that is going to answer: {}",
            report.titular_provider
        );
    } else if !providers.is_empty() {
        let _ = writeln!(
            out,
            "no provider is available: questions the compiler does not resolve will fall to the keyword rescue"
        );
    }
    render_interpretation(out, tty, report);
    render_exploration(out, tty, report);
}
