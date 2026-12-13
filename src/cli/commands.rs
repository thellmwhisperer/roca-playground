//! `playground` and `explore` command handlers and two-pass `answer_query`
//! matching `roca-playground/internal/cli/commands.go` byte-for-byte.

use std::io::Write;
use std::time::{Duration, Instant};

use crate::cli::format::{detected_terminal_width, format_interpretation, terminal_width};
use crate::cli::render::{
    QueryAnswer, apply_query_progress, axi_query, bind_question_scope, interpretation_fallback,
    record_query_result,
};
use crate::cli::spinner::{LiveInterpretation, SPINNER_SHAPING, Spinner};
use crate::cli::style::{TermFd, color_on};
use crate::core::axi;
use crate::service::{
    BufferedInterpretationCallbacks, ExploreRequest, Interpretation, InterpretationContext,
    InterpretationMission, QueryPhase, QueryRequest, QueryResult, SCOPE_ALL, Service,
    can_widen_after_interpretation, merge_widened_result,
};

#[derive(Debug, Clone, Default)]
pub struct PlaygroundFlags {
    pub layer: String,
    pub max_chars: usize,
    pub sql_only: bool,
    pub full: bool,
    pub databases: String,
}

#[derive(Debug, Clone, Default)]
pub struct ExploreFlags {
    pub layer: String,
    pub max_chars: usize,
    pub deep: bool,
    pub databases: String,
}

#[allow(clippy::too_many_arguments)]
pub fn run_playground(
    out: &mut dyn Write,
    out_fd: Option<TermFd>,
    out_tty: bool,
    err_fd: Option<TermFd>,
    err_tty: bool,
    json_mode: bool,
    code: &mut i32,
    audit_query: &mut Option<QueryResult>,
    svc: &Service,
    flags: PlaygroundFlags,
    args: &[String],
) -> Result<(), String> {
    let mut req = QueryRequest {
        layer: flags.layer,
        max_chars: flags.max_chars,
        sql_only: flags.sql_only,
        ..Default::default()
    };
    bind_question_scope(&mut req, args, &flags.databases)?;

    let spin = Spinner::start_stderr(
        SPINNER_SHAPING,
        json_mode,
        err_tty,
        detected_terminal_width(err_fd),
    );
    let live = std::cell::RefCell::new(LiveInterpretation::new(
        out_fd,
        &spin,
        flags.full,
        json_mode,
        out_tty,
        svc.db_path().to_string(),
    ));

    let answer_res = answer_query_with_hooks(
        svc,
        req,
        flags.full,
        &mut |phase| apply_query_progress(&spin, phase),
        &mut |native, res| live.borrow_mut().start(native, res.clone()),
        &mut |delta| live.borrow_mut().append(out, delta),
    );
    spin.finish();
    let mut answer = answer_res?;

    let printed = record_query_result(out, json_mode, code, audit_query, &answer.result, svc)?;
    if printed {
        return Ok(());
    }
    if live.borrow_mut().finish(out, &answer) {
        return Ok(());
    }
    let _ = writeln!(out, "database: {}", svc.db_path());
    if let Some(err) = &answer.interpret_err {
        let _ = writeln!(out, "{}", interpretation_fallback(err));
    }
    answer.prose = format_interpretation(
        &answer.prose,
        out_tty,
        terminal_width(out_fd),
        color_on(out_tty),
    );
    let _ = writeln!(out, "{}", axi_query(&answer));
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn run_explore(
    out: &mut dyn Write,
    out_fd: Option<TermFd>,
    out_tty: bool,
    err_fd: Option<TermFd>,
    err_tty: bool,
    json_mode: bool,
    code: &mut i32,
    audit_query: &mut Option<QueryResult>,
    svc: &Service,
    flags: ExploreFlags,
    args: &[String],
) -> Result<(), String> {
    let mut req = QueryRequest {
        layer: flags.layer,
        max_chars: flags.max_chars,
        ..Default::default()
    };
    bind_question_scope(&mut req, args, &flags.databases)?;

    let spin = Spinner::start_stderr(
        SPINNER_SHAPING,
        json_mode,
        err_tty,
        detected_terminal_width(err_fd),
    );
    let result_res = svc.explore_with_progress(
        ExploreRequest {
            query: req,
            deep: flags.deep,
        },
        &mut |phase| apply_query_progress(&spin, phase),
    );
    spin.finish();
    let mut result = result_res?;

    let printed = record_query_result(out, json_mode, code, audit_query, &result, svc)?;
    if printed {
        return Ok(());
    }
    result.interpretation = format_interpretation(
        &result.interpretation,
        out_tty,
        terminal_width(out_fd),
        color_on(out_tty),
    );
    let _ = writeln!(out, "{}", axi::explore(&result));
    Ok(())
}

pub fn answer_query(
    svc: &Service,
    mut req: QueryRequest,
    full: bool,
) -> Result<QueryAnswer, String> {
    let mut progress_cb = req.progress.take();
    answer_query_with_hooks(
        svc,
        req,
        full,
        &mut |phase| {
            if let Some(f) = progress_cb.as_mut() {
                f(phase);
            }
        },
        &mut |_, _| {},
        &mut |_| {},
    )
}

pub fn answer_query_with_hooks(
    svc: &Service,
    req: QueryRequest,
    full: bool,
    on_progress: &mut dyn FnMut(QueryPhase),
    on_interp_start: &mut dyn FnMut(bool, &QueryResult),
    on_interp_delta: &mut dyn FnMut(&str),
) -> Result<QueryAnswer, String> {
    let widen_req = QueryRequest {
        question: req.question.clone(),
        layer: req.layer.clone(),
        max_chars: req.max_chars,
        sql_only: req.sql_only,
        databases: vec![SCOPE_ALL.to_string()],
        cancel: req.cancel.clone(),
        ..Default::default()
    };
    let mut result = svc.query_with_progress(req, on_progress)?;
    if !full || result.engine.is_empty() || result.row_count == 0 {
        return Ok(QueryAnswer {
            result,
            prose: String::new(),
            interpret_err: None,
        });
    }

    let mut interpretation_ms: i64 = 0;
    on_progress(QueryPhase::Interpretation);

    let buffered = std::cell::RefCell::new(BufferedInterpretationCallbacks::default());
    let started = Instant::now();
    let mut interp_res = svc.interpret_stream(
        &result.question,
        &result.columns,
        &result.rows,
        Duration::from_millis(result.sql_inference_ms.max(0) as u64),
        &result.engine,
        &InterpretationContext {
            mission: InterpretationMission::Answer,
            terrain: Default::default(),
            unused_databases: result.unused_databases.clone(),
        },
        Some(&mut |native| buffered.borrow_mut().record_start(native)),
        Some(&mut |delta| buffered.borrow_mut().record_delta(delta)),
    );
    interpretation_ms += started.elapsed().as_millis() as i64;

    if let Ok(ref interp) = interp_res
        && can_widen_after_interpretation(&result, &interp.text)
    {
        let first = result;
        let widened = svc.query_with_progress(widen_req, on_progress)?;
        let second_sql_inference_ms = widened.sql_inference_ms;
        result = merge_widened_result(&first, widened);
        interp_res = Ok(Interpretation::default());
        if !result.engine.is_empty() && result.row_count > 0 {
            let started = Instant::now();
            let res_snapshot = result.clone();
            interp_res = svc.interpret_stream(
                &result.question,
                &result.columns,
                &result.rows,
                Duration::from_millis(second_sql_inference_ms.max(0) as u64),
                &result.engine,
                &InterpretationContext {
                    mission: InterpretationMission::Answer,
                    terrain: Default::default(),
                    unused_databases: Vec::new(),
                },
                Some(&mut |native| on_interp_start(native, &res_snapshot)),
                Some(on_interp_delta),
            );
            interpretation_ms += started.elapsed().as_millis() as i64;
        }
    } else if interp_res.is_ok() {
        let res_snapshot = result.clone();
        buffered.borrow().flush(
            Some(&mut |native| on_interp_start(native, &res_snapshot)),
            Some(on_interp_delta),
        );
    }

    let (interpretation, interpret_err) = match interp_res {
        Ok(i) => (i, None),
        Err(e) => (Interpretation::default(), Some(e)),
    };

    result.interpretation_ms = interpretation_ms;
    result.latency_ms += result.interpretation_ms;
    result.interpretation = interpretation.text.clone();
    result.interpret_engine = interpretation.engine;
    result.interpret_model = interpretation.model;
    result.interpret_note = interpretation.note;
    if let Some(ref e) = interpret_err {
        result.provider_error = e.clone();
    }

    Ok(QueryAnswer {
        result,
        prose: interpretation.text,
        interpret_err,
    })
}
