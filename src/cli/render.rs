//! Query progress mapping, result recording, and AXI query rendering matching
//! `roca-playground/internal/cli/render.go` byte-for-byte.

use std::io::Write;

use serde::Serialize;

use crate::cli::spinner::{SPINNER_COMPOSING, SPINNER_SEARCHING, SPINNER_SHAPING, Spinner};
use crate::core::axi;
use crate::core::to_go_json_pretty;
use crate::service::{
    QueryPhase, QueryRequest, QueryResult, Service, is_degraded_failure, parse_database_list,
};

#[derive(Debug, Clone, Default)]
pub struct QueryAnswer {
    pub result: QueryResult,
    pub prose: String,
    pub interpret_err: Option<String>,
}

pub fn query_phase_label(phase: QueryPhase) -> &'static str {
    match phase {
        QueryPhase::Execution => SPINNER_SEARCHING,
        QueryPhase::Interpretation => SPINNER_COMPOSING,
        QueryPhase::Sql => SPINNER_SHAPING,
    }
}

pub fn apply_query_progress(spin: &Spinner, phase: QueryPhase) {
    spin.phase(query_phase_label(phase));
}

pub fn bind_question_scope(
    req: &mut QueryRequest,
    args: &[String],
    databases: &str,
) -> Result<(), String> {
    req.question = args.join(" ");
    let names = parse_database_list(databases)?;
    req.databases = names;
    Ok(())
}

#[derive(Serialize)]
struct CliQueryEnvelope<'a> {
    #[serde(flatten)]
    result: &'a QueryResult,
    database_path: &'a str,
}

pub fn print_json<T: Serialize>(out: &mut dyn Write, value: &T) -> Result<(), String> {
    let text = to_go_json_pretty(value)?;
    writeln!(out, "{text}").map_err(|e| e.to_string())
}

pub fn record_query_result(
    out: &mut dyn Write,
    json_mode: bool,
    code: &mut i32,
    audit_query: &mut Option<QueryResult>,
    result: &QueryResult,
    svc: &Service,
) -> Result<bool, String> {
    *audit_query = Some(result.clone());
    if is_degraded_failure(&result.degraded) {
        *code = crate::cli::EXIT_ERROR;
    }
    if !json_mode {
        return Ok(false);
    }
    let env = CliQueryEnvelope {
        result,
        database_path: svc.db_path(),
    };
    print_json(out, &env)?;
    Ok(true)
}

pub fn interpretation_fallback(err: &str) -> &'static str {
    let lower = err.to_ascii_lowercase();
    if lower.contains("context deadline exceeded") || lower.contains("timed out") {
        "summary timed out; showing rows instead."
    } else {
        "summary unavailable; showing rows instead."
    }
}

pub fn axi_query(answer: &QueryAnswer) -> String {
    axi::query(&answer.result, &answer.prose)
}

pub fn render(out: &mut dyn Write, res: &QueryResult, prose: &str) {
    let _ = writeln!(out, "{}", axi::query(res, prose));
}
