//! Standalone Rust ports of all 43 active Go tests in `internal/service/llm_test.go`
//! (excluding the 2 retired `DisableStrictInput` tests documented in `inventory.tsv`).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value as JsonValue, json};

use crate::pg::interpretation::interpretation_shape_hint;
use crate::pg::provider::{Attempt, Cascade, Provider, Readiness};
use crate::pg::service::{
    CoreOptions, DEGRADED_EXECUTION, DEGRADED_INVALID_SQL, DEGRADED_LLM_ERROR, DEGRADED_TIMEOUT,
    DEGRADED_UNAVAILABLE, ExecRequest, InterpretationContext, InterpretationMission, Options,
    PATH_ASK, PATH_KEYWORD, PATH_LLM, PATH_REFUSED, PATH_UNRESOLVED, QueryPhase, QueryRequest,
    QueryResult, RETRY_EXECUTION_ERROR, Row, Service, is_degraded_failure,
};
use crate::support::{
    FakeProvider, Lab, THE_FREE_QUESTION, THE_QUESTION_WITH_A_MATCH, USUAL_MEMORIES, cascade_of,
    seed_memory, seeded_service_with,
};

fn service_with_model(lab: &Lab, providers: Vec<Arc<dyn Provider>>) -> Service {
    seeded_service_with(lab, cascade_of(providers), None, None)
}

fn answering(name: &str, sql: &str) -> Arc<FakeProvider> {
    FakeProvider::answering(name, sql)
}

fn unavailable(name: &str, reason: &str, action: &str) -> Arc<FakeProvider> {
    FakeProvider::unavailable(name, reason, action)
}

fn sequenced(name: &str, model: &str, answers: &[&str], latency_ms: i64) -> Arc<FakeProvider> {
    let mut p = Arc::try_unwrap(FakeProvider::answering(name, ""))
        .ok()
        .unwrap();
    p.model = model.to_string();
    p.ready = Readiness {
        ready: true,
        model_id: model.to_string(),
        ..Default::default()
    };
    p.answers = answers.iter().map(|s| s.to_string()).collect();
    p.latency_ms = latency_ms;
    Arc::new(p)
}

fn row_of(pairs: &[(&str, JsonValue)]) -> Row {
    let mut r = BTreeMap::new();
    for (k, v) in pairs {
        r.insert((*k).to_string(), v.clone());
    }
    r
}

fn first_row_text(res: &QueryResult) -> String {
    assert!(!res.rows.is_empty(), "expected at least one row");
    res.rows[0]
        .get("text")
        .or_else(|| res.rows[0].get("content"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

#[test]
fn TestTheModelAnswersWhatTheCompilerDeclines() {
    let lab = Lab::new("llm-ans");
    let model = answering(
        "codex",
        "SELECT content FROM memories WHERE supersedes IS NULL LIMIT 5",
    );
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);

    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.path, PATH_LLM);
    assert_eq!(res.engine, "codex");
    assert_eq!(res.model, "codex-model");
    assert!(!res.sql.is_empty());
    assert!(res.row_count > 0);
    assert!(res.degraded.is_empty());
}

#[test]
fn TestQuestionGateStopsBeforeTheProviderIsCalled() {
    for question in [" \n\t ".to_string(), "x".repeat(1001)] {
        let lab = Lab::new("llm-qgate");
        let model = answering("codex", "SELECT content FROM memories LIMIT 5");
        let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
        assert!(
            svc.query(QueryRequest {
                question,
                ..Default::default()
            })
            .is_err()
        );
        assert_eq!(model.requests(), 0);
    }
}

#[test]
fn TestAMissingReferentIsAskedAboutByDefaultAndCanBeOptedOutOf() {
    const QUESTION: &str = "what did agents decide for a specific project?";
    for (disabled, want_reqs) in [(false, 0usize), (true, 1usize)] {
        let lab = Lab::new("llm-ref");
        let model = answering("codex", "SELECT content FROM memories LIMIT 5");
        let svc = Service::open(Options {
            core: CoreOptions {
                db_path: lab.join("roca.db").display().to_string(),
                backup_dir: lab.join("backups").display().to_string(),
                data_dir: lab.path().display().to_string(),
                disable_missing_referent_ask: disabled,
                ..Default::default()
            },
            providers: cascade_of(vec![Arc::clone(&model) as Arc<dyn Provider>]),
            ..Default::default()
        })
        .unwrap();
        svc.core.init_db().unwrap();

        let res = svc
            .query(QueryRequest {
                question: QUESTION.into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(model.requests(), want_reqs);
        if disabled {
            assert_ne!(res.path, PATH_ASK);
            assert!(!res.clarification_required);
            assert!(res.missing_slot.is_empty());
        } else {
            assert_eq!(res.path, PATH_ASK);
            assert!(res.clarification_required);
            assert_eq!(res.missing_slot, "project");
            assert!(res.sql.is_empty() && res.row_count == 0 && res.degraded.is_empty());
            assert_eq!(
                res.message,
                "Which project should I use? Please name it in the question."
            );
        }
    }
}

#[test]
fn TestTheModelsSQLAlwaysPassesTheGate() {
    for forbidden in [
        "DELETE FROM memories",
        "SELECT * FROM ingest_file_state LIMIT 1",
        "SELECT nonexistent_column FROM memories LIMIT 1",
        "SELECT count(*) FROM memories; DROP TABLE memories",
        "not sql at all, just an apology",
    ] {
        let lab = Lab::new("llm-gate");
        let model = answering("codex", forbidden);
        let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
        let res = svc
            .query(QueryRequest {
                question: THE_FREE_QUESTION.into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            res.degraded, DEGRADED_INVALID_SQL,
            "{forbidden:?} passed gate: sql={:?}",
            res.sql
        );
    }
}

#[test]
fn TestARefusalIsAnHonestNonSQLResult() {
    const ANSWER: &str = "REFUSE because the question is outside the memory database";
    let lab = Lab::new("llm-refuse");
    let model = answering("codex", ANSWER);
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);

    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(model.requests(), 1);
    assert_eq!(res.path, PATH_REFUSED);
    assert!(
        res.degraded.is_empty() && !res.retried_sql && res.sql.is_empty() && res.row_count == 0
    );
    assert!(
        !res.retried
            && res.queryplan.is_none()
            && res.match_state.is_empty()
            && res.rows.is_empty()
    );
    assert_eq!(res.model_sql, ANSWER);
    assert!(res.message.contains("outside"), "{}", res.message);
}

#[test]
fn TestTheGateAddsTheMissingLimitInsteadOfRefusing() {
    let lab = Lab::new("llm-limit");
    let model = answering(
        "codex",
        "SELECT content FROM memories WHERE supersedes IS NULL",
    );
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(res.sql.to_uppercase().contains("LIMIT"), "{}", res.sql);
}

#[test]
fn TestWithTheFrontierAvailableTheLocalOneIsNotTouched() {
    let lab = Lab::new("llm-front");
    let frontier = answering("codex", "SELECT content FROM memories LIMIT 5");
    let local = answering("ollama", "SELECT 1 LIMIT 1");
    let svc = service_with_model(
        &lab,
        vec![
            Arc::clone(&frontier) as Arc<dyn Provider>,
            Arc::clone(&local) as Arc<dyn Provider>,
        ],
    );
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.engine, "codex");
    assert_eq!(local.requests(), 0);
}

#[test]
fn TestWithoutNetworkItFallsToTheLocalFloorAndDeclaresIt() {
    let lab = Lab::new("llm-floor");
    let frontier = unavailable(
        "codex",
        "the access token expired at 100% and could not be refreshed",
        "log in again",
    );
    let second = unavailable("xai", "xAI received HTTP status 401", "log in again");
    let local = answering("ollama", "SELECT content FROM memories LIMIT 5");
    let svc = service_with_model(
        &lab,
        vec![
            frontier as Arc<dyn Provider>,
            second as Arc<dyn Provider>,
            local as Arc<dyn Provider>,
        ],
    );
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.engine, "ollama");
    assert_eq!(res.path, PATH_LLM);
    let want_note = "the providers ahead of it were not available (codex: the access token expired at 100% and could not be refreshed; xai: xAI received HTTP status 401): degraded to the local floor (ollama)";
    assert_eq!(res.provider_note, want_note);
    assert_eq!(res.providers.len(), 3);
    assert!(!res.providers[0].reason.is_empty());
}

#[test]
fn TestWithNoProviderAtAllTheFailureNamesEverythingTried() {
    let lab = Lab::new("llm-none");
    let svc = service_with_model(
        &lab,
        vec![
            unavailable(
                "codex",
                "there is no Codex session",
                "verify it with `roca model check codex`",
            ) as Arc<dyn Provider>,
            unavailable(
                "ollama",
                "Ollama does not answer at localhost:11434",
                "start the local model with `ollama serve`",
            ) as Arc<dyn Provider>,
        ],
    );
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.degraded, DEGRADED_UNAVAILABLE);
    assert_eq!(res.providers.len(), 2);
    for a in &res.providers {
        assert!(!a.reason.is_empty() && !a.action.is_empty());
    }
    assert!(res.message.contains("ollama serve"), "{}", res.message);
}

#[test]
fn TestFactoryDegradationNamesEveryMissingBinaryBeforeKeywordRescue() {
    let lab = Lab::new("llm-fact-deg");
    let svc = seeded_service_with(
        &lab,
        Cascade {
            providers: vec![unavailable(
                "ollama",
                "Ollama does not answer",
                "run `ollama serve`",
            )],
            fallback_diagnostics: vec![
                Attempt {
                    name: "claude".into(),
                    ready: false,
                    model_id: String::new(),
                    reason: "claude binary not found in PATH".into(),
                    action: "install Claude Code".into(),
                },
                Attempt {
                    name: "codex".into(),
                    ready: false,
                    model_id: String::new(),
                    reason: "codex binary not found in PATH".into(),
                    action: "install Codex CLI".into(),
                },
            ],
            factory_default: true,
            ..Default::default()
        },
        None,
        None,
    );
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.path, PATH_KEYWORD);
    assert_eq!(res.degraded, DEGRADED_UNAVAILABLE);
    for want in [
        "claude binary not found in PATH",
        "codex binary not found in PATH",
        "Ollama does not answer",
    ] {
        assert!(res.message.contains(want), "{}", res.message);
    }
}

#[test]
fn TestEveryDeclaredDegradedModeIsAFailure() {
    for mode in [
        DEGRADED_UNAVAILABLE,
        DEGRADED_LLM_ERROR,
        DEGRADED_INVALID_SQL,
        DEGRADED_EXECUTION,
        DEGRADED_TIMEOUT,
    ] {
        assert!(is_degraded_failure(mode), "{mode}");
    }
    assert!(!is_degraded_failure(""));
}

#[test]
fn TestAProviderThatFailsMidRequestDegradesToTheKeywordRescue() {
    let lab = Lab::new("llm-mid");
    let mut broken = Arc::try_unwrap(answering("codex", "")).ok().unwrap();
    broken.fail = Some("it answered 500".into());
    let broken = Arc::new(broken);
    let local = answering("ollama", "SELECT 1 LIMIT 1");
    let svc = service_with_model(
        &lab,
        vec![
            Arc::clone(&broken) as Arc<dyn Provider>,
            Arc::clone(&local) as Arc<dyn Provider>,
        ],
    );
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.degraded, DEGRADED_LLM_ERROR);
    assert_eq!(local.requests(), 0);
    assert!(res.row_count > 0);
    assert_eq!(res.path, PATH_KEYWORD);
}

#[test]
fn TestFactoryDefaultFailsForwardFromAnUnusableLocalCLI() {
    let lab = Lab::new("llm-fact-fw");
    let mut broken = Arc::try_unwrap(answering("claude", "")).ok().unwrap();
    broken.command_transport = true;
    broken.fail = Some("local CLI account is signed out".into());
    let broken = Arc::new(broken);
    let floor = answering(
        "ollama",
        "SELECT content FROM memories WHERE supersedes IS NULL LIMIT 5",
    );
    let svc = seeded_service_with(
        &lab,
        Cascade {
            providers: vec![
                Arc::clone(&broken) as Arc<dyn Provider>,
                Arc::clone(&floor) as Arc<dyn Provider>,
            ],
            factory_default: true,
            timeout: Duration::from_secs(2),
            probe: Duration::from_secs(1),
            ..Default::default()
        },
        None,
        None,
    );
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(res.degraded.is_empty());
    assert_eq!(res.engine, "ollama");
    assert_eq!(broken.requests(), 1);
    assert_eq!(floor.requests(), 1);
    assert_eq!(res.providers.len(), 2);
    assert!(!res.providers[0].ready && res.providers[0].reason.contains("signed out"));
}

#[test]
fn TestASlowProviderIsBoundedByTheBudget() {
    let lab = Lab::new("llm-slow");
    let mut slow = Arc::try_unwrap(answering("codex", "SELECT 1 LIMIT 1"))
        .ok()
        .unwrap();
    slow.delay = Duration::from_secs(3);
    let svc = seeded_service_with(
        &lab,
        Cascade {
            providers: vec![Arc::new(slow)],
            timeout: Duration::from_millis(80),
            probe: Duration::from_secs(1),
            ..Default::default()
        },
        None,
        None,
    );
    let start = Instant::now();
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(res.degraded, DEGRADED_LLM_ERROR);
}

#[test]
fn TestZeroRowsFromTheModelGoThroughTheRescue() {
    let lab = Lab::new("llm-zero");
    let model = answering(
        "codex",
        "SELECT content FROM memories WHERE content LIKE '%nothing matches this%' LIMIT 5",
    );
    let svc = service_with_model(&lab, vec![model as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(res.row_count > 0);
    assert_eq!(res.path, PATH_KEYWORD);
}

#[test]
fn TestTheRescueFindsTheEntityBehindShortWords() {
    for question in ["who is Ana", "where is Ana"] {
        let lab = Lab::new("llm-short");
        let mut broken = Arc::try_unwrap(answering("codex", "")).ok().unwrap();
        broken.fail = Some("it answered 500".into());
        let svc = service_with_model(&lab, vec![Arc::new(broken) as Arc<dyn Provider>]);
        seed_memory(
            &lab.join("roca.db"),
            "project",
            "record of the agent Ana in the system",
        );

        let res = svc
            .query(QueryRequest {
                question: question.into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(res.path, PATH_KEYWORD, "question={question}");
        assert!(res.row_count > 0, "question={question}");
        assert!(first_row_text(&res).to_lowercase().contains("ana"));
    }
}

#[test]
fn TestWithTheModelOffNoProviderIsContacted() {
    let lab = Lab::new("llm-off");
    let model = answering("codex", "SELECT 1 LIMIT 1");
    let svc = seeded_service_with(
        &lab,
        Cascade {
            providers: vec![Arc::clone(&model) as Arc<dyn Provider>],
            disabled: true,
            timeout: Duration::from_secs(2),
            probe: Duration::from_secs(1),
            ..Default::default()
        },
        None,
        None,
    );
    let res = svc
        .query(QueryRequest {
            question: "how many memories are there".into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.path, PATH_UNRESOLVED);
    assert_eq!(model.requests(), 0);
}

#[test]
fn TestTheModelReceivesTheSchemaAndTheRulesAndNeverTheDatabase() {
    let lab = Lab::new("llm-schema");
    let model = answering("codex", "SELECT content FROM memories LIMIT 5");
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    svc.query(QueryRequest {
        question: THE_FREE_QUESTION.into(),
        ..Default::default()
    })
    .unwrap();
    let prompt = model.prompt();
    for wanted in ["memories", "NOT IN (SELECT supersedes", "SELECT"] {
        assert!(prompt.contains(wanted), "missing {wanted:?}:\n{prompt}");
    }
    assert!(!prompt.contains("ingest_file_state"), "{prompt}");
}

#[test]
fn TestALayerRestrictionReachesThePrompt() {
    let lab = Lab::new("llm-layer");
    let model = answering(
        "codex",
        "SELECT content FROM memories WHERE layer = 'feedback' LIMIT 5",
    );
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    svc.query(QueryRequest {
        question: THE_FREE_QUESTION.into(),
        layer: "feedback".into(),
        ..Default::default()
    })
    .unwrap();
    assert!(model.prompt().contains("layer = 'feedback'"));
}

#[test]
fn TestTheModelTurnedOffOnPurposeIsNotAFailure() {
    let lab = Lab::new("llm-off-ok");
    let svc = seeded_service_with(
        &lab,
        Cascade {
            disabled: true,
            ..Default::default()
        },
        None,
        None,
    );
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.path, PATH_UNRESOLVED);
    assert!(res.degraded.is_empty());
}

#[test]
fn TestTheFallToTheFloorAndTheRescueAreReportedApart() {
    let lab = Lab::new("llm-apart");
    let frontier = unavailable("codex", "there is no network", "check the network");
    let floor = answering(
        "ollama",
        "SELECT content FROM memories WHERE content LIKE '%nothing at all%' LIMIT 5",
    );
    let svc = service_with_model(
        &lab,
        vec![frontier as Arc<dyn Provider>, floor as Arc<dyn Provider>],
    );
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.path, PATH_KEYWORD);
    assert_eq!(res.engine, "ollama");
    assert!(
        res.provider_note.contains("local floor"),
        "{}",
        res.provider_note
    );
    assert!(!res.message.contains("not available"), "{}", res.message);
    assert!(!res.message.is_empty());
}

#[test]
fn TestTheModelsSQLSurvivesTheRescue() {
    const GENERATED: &str =
        "SELECT content FROM memories WHERE content LIKE '%nothing at all%' LIMIT 5";
    let lab = Lab::new("llm-surv");
    let svc = service_with_model(
        &lab,
        vec![answering("ollama", GENERATED) as Arc<dyn Provider>],
    );
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.model_sql, GENERATED);
    assert_ne!(res.sql, GENERATED);
    assert!(res.row_count > 0);
}

#[test]
fn TestTheRejectedSQLTravelsInTheSameField() {
    let lab = Lab::new("llm-rej");
    let svc = service_with_model(
        &lab,
        vec![answering("ollama", "DELETE FROM memories") as Arc<dyn Provider>],
    );
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.degraded, DEGRADED_INVALID_SQL);
    assert_eq!(res.model_sql, "DELETE FROM memories");
}

#[test]
fn TestNoNoteWhenTheTitularProviderServes() {
    let lab = Lab::new("llm-nonote");
    let svc = service_with_model(
        &lab,
        vec![answering("codex", "SELECT content FROM memories LIMIT 5") as Arc<dyn Provider>],
    );
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(res.provider_note.is_empty());
}

#[test]
fn TestARejectedQueryEarnsOneRetryWithTheEnginesVerdict() {
    const FIRST: &str =
        "```sql\nSELECT tool_name FROM tool_uses WHERE source_agent = 'pi' LIMIT 10;\n```";
    const CORRECTED: &str = "SELECT content FROM memories WHERE supersedes IS NULL LIMIT 5";
    let lab = Lab::new("llm-retry1");
    let model = sequenced("ollama", "qwen3.5:4b", &[FIRST, CORRECTED], 7);
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.path, PATH_LLM);
    assert!(res.degraded.is_empty() && res.row_count > 0);
    assert_eq!(model.requests(), 2);
    assert!(res.retried_sql && res.first_model_sql == FIRST && res.model_sql == CORRECTED);
    assert_eq!(
        res.first_repaired.join(","),
        "code_fence,trailing_semicolon"
    );
    assert!(
        res.retry_reason.contains("source_agent") && res.retry_reason.contains("does not exist"),
        "{}",
        res.retry_reason
    );
    assert_eq!(res.sql_retry_provider_latency_ms, 7);
    assert_eq!(res.llm_latency_ms, 14);
    assert!(res.sql_retry_inference_ms <= res.sql_inference_ms);

    let prompts = model.prompts();
    let second = &prompts[1];
    assert!(
        second.contains("source_agent")
            && second.contains("does not exist")
            && second.contains("<schema>")
    );
}

#[test]
fn TestASecondRejectionIsNotRetriedAgain() {
    let lab = Lab::new("llm-retry2");
    let model = sequenced(
        "ollama",
        "qwen3.5:4b",
        &["DELETE FROM memories", "DROP TABLE memories"],
        0,
    );
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(model.requests(), 2);
    assert_eq!(res.degraded, DEGRADED_INVALID_SQL);
    assert_eq!(res.model_sql, "DROP TABLE memories");
    assert!(
        res.retried_sql
            && res.first_model_sql == "DELETE FROM memories"
            && !res.retry_reason.is_empty()
    );
    assert!(res.row_count > 0);
}

#[test]
fn TestAnExecutionErrorEarnsTheSameSingleCorrectionAttempt() {
    const FAILING: &str = r#"SELECT rowid FROM memories_fts WHERE memories_fts MATCH '"synthetic" ("one" OR)' LIMIT 5"#;
    const CORRECTED: &str = "SELECT content FROM memories WHERE supersedes IS NULL LIMIT 1";
    let lab = Lab::new("llm-exec-retry");
    let model = sequenced("ollama", "qwen3.5:4b", &[FAILING, CORRECTED], 0);
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(res.degraded.is_empty() && res.path == PATH_LLM && res.row_count > 0);
    assert_eq!(model.requests(), 2);
    assert!(res.retried_sql && res.retry_type == RETRY_EXECUTION_ERROR);
    assert_eq!(res.first_model_sql, FAILING);
    assert_eq!(res.model_sql, CORRECTED);
    assert!(res.retry_reason.contains(r#"fts5: syntax error near "OR""#));
    let second = &model.prompts()[1];
    assert!(
        second.contains(FAILING)
            && second.contains(r#"fts5: syntax error near "OR""#)
            && second.contains("failed during execution")
    );
}

#[test]
fn TestACancelledCallerBuysNoCorrectionAttempt() {
    let lab = Lab::new("llm-cancel");
    let model = answering(
        "ollama",
        "SELECT content FROM memories WHERE supersedes IS NULL LIMIT 5",
    );
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_cb = Arc::clone(&cancel);

    let res = svc
        .query_with_progress(
            QueryRequest {
                question: THE_FREE_QUESTION.into(),
                cancel: Some(cancel),
                ..Default::default()
            },
            &mut |phase| {
                if phase == QueryPhase::Execution {
                    cancel_cb.store(true, Ordering::SeqCst);
                }
            },
        )
        .unwrap();
    assert_eq!(model.requests(), 1);
    assert_eq!(res.degraded, DEGRADED_EXECUTION);
    assert!(!res.retried_sql && res.retry_type.is_empty());
    assert!(res.message.contains("context canceled"), "{}", res.message);
}

#[test]
fn TestAModelQueryThatExceedsTheCostBudgetHasItsOwnDegradedReason() {
    let lab = Lab::new("llm-cost");
    let model = answering(
        "ollama",
        "WITH RECURSIVE costly(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM costly WHERE n < 100000000) SELECT sum(n) FROM costly",
    );
    let db = lab.join("roca.db");
    let svc = Service::open(Options {
        core: CoreOptions {
            db_path: db.display().to_string(),
            backup_dir: lab.join("backups").display().to_string(),
            data_dir: lab.path().display().to_string(),
            query_timeout: Duration::from_millis(1),
            ..Default::default()
        },
        providers: cascade_of(vec![Arc::clone(&model) as Arc<dyn Provider>]),
        ..Default::default()
    })
    .unwrap();
    svc.core.init_db().unwrap();
    for (layer, content) in USUAL_MEMORIES {
        seed_memory(&db, layer, content);
    }

    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(model.requests(), 1);
    assert_eq!(res.degraded, DEGRADED_TIMEOUT);
    assert!(!res.retried_sql && res.retry_type.is_empty());
    assert!(res.message.contains("time limit"), "{}", res.message);
}

#[test]
fn TestExecNeverRetriesUserSuppliedSQL() {
    let lab = Lab::new("llm-exec-noret");
    let model = answering("codex", "SELECT content FROM memories LIMIT 1");
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let err = svc
        .core
        .exec(&ExecRequest {
            sql: r#"SELECT rowid FROM memories_fts WHERE memories_fts MATCH '"synthetic" ("one" OR)'"#
                .into(),
            ..Default::default()
        })
        .expect_err("FTS syntax error must fail");
    assert!(err.contains("fts5: syntax error"), "{err:?}");
    assert_eq!(model.requests(), 0);
}

#[test]
fn TestAValidQueryIsNotAskedTwice() {
    let lab = Lab::new("llm-once");
    let model = sequenced(
        "ollama",
        "qwen3.5:4b",
        &["SELECT content FROM memories LIMIT 5"],
        0,
    );
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(model.requests(), 1);
    assert!(
        !res.retried_sql
            && res.first_model_sql.is_empty()
            && res.retry_reason.is_empty()
            && res.sql_retry_inference_ms == 0
            && res.sql_retry_provider_latency_ms == 0
    );
}

#[test]
fn TestTheRetryIsBoundedToo() {
    let lab = Lab::new("llm-retry-bud");
    let mut p = Arc::try_unwrap(sequenced(
        "ollama",
        "qwen3.5:4b",
        &[
            "DELETE FROM memories",
            "SELECT content FROM memories LIMIT 5",
        ],
        0,
    ))
    .ok()
    .unwrap();
    p.delay = Duration::from_secs(3);
    let svc = seeded_service_with(
        &lab,
        Cascade {
            providers: vec![Arc::new(p)],
            timeout: Duration::from_millis(80),
            probe: Duration::from_secs(1),
            ..Default::default()
        },
        None,
        None,
    );
    let start = Instant::now();
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(!res.degraded.is_empty());
}

#[test]
fn TestInterpretPromptIsLanguageAgnostic() {
    let lab = Lab::new("llm-lang");
    let model = answering("codex", "The format was decided in a memory.");
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let prose = svc
        .interpret(
            "what was decided about the format",
            &["source".into(), "text".into()],
            &[row_of(&[
                ("source", json!("memory")),
                ("text", json!("decision about the format")),
            ])],
            Duration::ZERO,
        )
        .unwrap();
    assert_eq!(prose.text, "The format was decided in a memory.");
    let prompt = &model.prompts()[0];
    for want in [
        "<instructions>",
        "<question>\nwhat was decided about the format\n</question>",
        "columns: source, text",
        "<row>memory, decision about the format</row>",
        "Answer in the same language as the question",
        "<reinforcement>",
    ] {
        assert!(prompt.contains(want), "missing {want:?}:\n{prompt}");
    }
}

#[test]
fn TestInterpretationGuardianHoldsLiveProseBackWhateverTheColumnsAreCalled() {
    const FABRICATED: &str = "Alpha leads, more than the next two combined. Beta follows.";
    const CHECKED: &str = "Alpha leads. Beta follows.";
    for measure in ["count", "pct", "combined_total"] {
        let lab = Lab::new("llm-guard-hold");
        let mut p = Arc::try_unwrap(answering("codex", FABRICATED))
            .ok()
            .unwrap();
        p.streaming = true;
        p.stream_chunks = vec![
            "Alpha leads, more than ".into(),
            "the next two combined. Beta follows.".into(),
        ];
        let model = Arc::new(p);
        let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);

        let mut deltas = Vec::new();
        let got = svc
            .interpret_stream(
                "which names lead?",
                &["name".into(), measure.into()],
                &[
                    row_of(&[("name", json!("Alpha")), (measure, json!(30))]),
                    row_of(&[("name", json!("Beta")), (measure, json!(20))]),
                    row_of(&[("name", json!("Gamma")), (measure, json!(15))]),
                ],
                Duration::ZERO,
                "codex",
                &InterpretationContext {
                    mission: InterpretationMission::Answer,
                    ..Default::default()
                },
                None,
                Some(&mut |d| deltas.push(d.to_string())),
            )
            .unwrap();
        assert_eq!(got.text, CHECKED);
        assert_eq!(deltas.concat(), CHECKED);
        assert_eq!(deltas.len(), 1);
        assert!(model.raw_deltas().len() >= 2);
        let prompt = &model.prompts()[0];
        assert!(prompt.contains(interpretation_shape_hint(3)));
        assert!(!prompt.to_lowercase().contains("raw"));
    }
}

#[test]
fn TestTheGuardianKeepsAComparisonTheRowsSupport() {
    const CLAIM: &str = "Alpha leads, more than the next two combined. Beta follows.";
    let lab = Lab::new("llm-guard-keep");
    let model = answering("codex", CLAIM);
    let svc = service_with_model(&lab, vec![model as Arc<dyn Provider>]);
    let got = svc
        .interpret(
            "which names lead?",
            &["name".into(), "count".into()],
            &[
                row_of(&[("name", json!("Alpha")), ("count", json!(100))]),
                row_of(&[("name", json!("Beta")), ("count", json!(20))]),
                row_of(&[("name", json!("Gamma")), ("count", json!(15))]),
            ],
            Duration::ZERO,
        )
        .unwrap();
    assert_eq!(got.text, CLAIM);
}

#[test]
fn TestInterpretReusesTheSQLProviderUnlessAnExplicitOrderExists() {
    let rows = vec![row_of(&[("text", json!("decision"))])];
    for (explicit, want_engine, want_floor_calls) in
        [(false, "ollama", 1usize), (true, "split", 0usize)]
    {
        let lab = Lab::new("llm-reuse");
        let mut broken = Arc::try_unwrap(answering("claude", "")).ok().unwrap();
        broken.command_transport = true;
        broken.fail = Some("local CLI account is signed out".into());
        let broken = Arc::new(broken);
        let floor = answering("ollama", "factory summary");
        let main = Cascade {
            providers: vec![
                Arc::clone(&broken) as Arc<dyn Provider>,
                Arc::clone(&floor) as Arc<dyn Provider>,
            ],
            factory_default: true,
            timeout: Duration::from_secs(2),
            probe: Duration::from_secs(1),
            ..Default::default()
        };
        let interpreters = if explicit {
            Some(cascade_of(vec![
                answering("split", "explicit summary") as Arc<dyn Provider>
            ]))
        } else {
            None
        };
        let svc = seeded_service_with(&lab, main, interpreters, None);
        let got = svc
            .interpret_stream(
                "what was decided",
                &["text".into()],
                &rows,
                Duration::ZERO,
                "ollama",
                &InterpretationContext {
                    mission: InterpretationMission::Answer,
                    ..Default::default()
                },
                None,
                None,
            )
            .unwrap();
        assert_eq!(got.engine, want_engine);
        assert_eq!(broken.requests(), 0);
        assert_eq!(floor.requests(), want_floor_calls);
    }
}

#[test]
fn TestInterpretCapsTheRowsItHandsTheModel() {
    let lab = Lab::new("llm-cap");
    let model = answering("codex", "summary");
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let mut rows: Vec<Row> = (0..25)
        .map(|i| row_of(&[("id", json!(i)), ("text", json!(format!("row {i}")))]))
        .collect();
    rows[0].insert("text".into(), json!("x".repeat(300)));

    svc.interpret("all", &["id".into(), "text".into()], &rows, Duration::ZERO)
        .unwrap();
    let prompt = &model.prompts()[0];
    assert!(prompt.contains("row 9"));
    assert!(!prompt.contains("row 10"));
    assert!(!prompt.contains(&"x".repeat(241)));
    assert!(prompt.contains(&format!("{}…", "x".repeat(239))));
}

#[test]
fn TestInterpretFallsBackWhenNoModelServes() {
    for providers in [
        Vec::<Arc<dyn Provider>>::new(),
        vec![unavailable("codex", "no key", "roca model check codex") as Arc<dyn Provider>],
    ] {
        let lab = Lab::new("llm-nofall");
        let svc = service_with_model(&lab, providers);
        assert!(
            svc.interpret(
                "x",
                &["a".into()],
                &[row_of(&[("a", json!(1))])],
                Duration::ZERO
            )
            .is_err()
        );
    }
}

#[test]
fn TestTheModelsFencedSQLStillPassesTheGate() {
    let raw = "<think>plan the query</think>\n```sql\nSELECT content FROM memories WHERE supersedes IS NULL LIMIT 5;\n```";
    let lab = Lab::new("llm-fence");
    let svc = service_with_model(&lab, vec![answering("codex", raw) as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(res.degraded.is_empty() && res.row_count > 0);
    assert_eq!(res.model_sql, raw);
    assert_ne!(res.cleaned_sql, res.model_sql);
    assert!(res.cleaned_sql.starts_with("SELECT content"));
    assert_eq!(
        res.repaired.join(","),
        "thinking_block,code_fence,trailing_semicolon"
    );
}

#[test]
fn TestKnownUnionMistakesAreRepairedBeforeTheStrictGate() {
    let raw = "SELECT id, created_at AS occurred_at FROM memories ORDER BY occurred_at DESC LIMIT 5 UNION ALL SELECT id, created_at AS occurred_at FROM memories ORDER BY occurred_at DESC LIMIT 7";
    let lab = Lab::new("llm-union");
    let svc = service_with_model(&lab, vec![answering("codex", raw) as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            sql_only: true,
            ..Default::default()
        })
        .unwrap();
    assert!(res.degraded.is_empty(), "msg={}", res.message);
    assert_eq!(res.model_sql, raw);
    assert!(res.sql.contains("SELECT * FROM (") && res.sql.contains("LIMIT 5"));
    assert_eq!(res.repaired.join(","), "wrap_ordered_compound");
}

#[test]
fn TestTheLiveFTSORGroupIsRepairedBeforeASecondModelCall() {
    let raw = r#"SELECT content FROM memories WHERE id IN (SELECT rowid FROM memories_fts WHERE memories_fts MATCH '"the maintainer" ("objetivo" OR "propósito" OR "carrera" OR "impulsa" OR "motivación")') LIMIT 5"#;
    let lab = Lab::new("llm-fts-or");
    let model = answering("codex", raw);
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    seed_memory(&lab.join("roca.db"), "project", "the maintainer objetivo");

    let res = svc
        .query(QueryRequest {
            question: THE_FREE_QUESTION.into(),
            ..Default::default()
        })
        .unwrap();
    assert!(res.degraded.is_empty() && res.row_count > 0);
    assert_eq!(model.requests(), 1);
    assert!(!res.retried_sql && res.sql.contains(" AND ("));
    assert_eq!(res.repaired.join(","), "fts_or_group");
}

#[test]
fn TestTheLiveTruncationShapeStillTakesTheExistingDegradedPath() {
    let raw = "WITH results AS (\n  SELECT id, content AS text FROM memories\n  UNION ALL\n  SELECT id, agent_text FROM exchanges\n  UNION ALL\n  SELECT id, human_text FROM (";
    let lab = Lab::new("llm-trunc");
    let model = answering("codex", raw);
    let svc = service_with_model(&lab, vec![Arc::clone(&model) as Arc<dyn Provider>]);
    let res = svc
        .query(QueryRequest {
            question: THE_QUESTION_WITH_A_MATCH.into(),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(res.degraded, DEGRADED_INVALID_SQL);
    assert_eq!(res.model_sql, raw);
    assert!(res.repaired.is_empty());
    assert_eq!(model.requests(), 2);
    assert!(res.message.contains("SQL parse error"), "{}", res.message);
}

#[test]
fn TestInterpretKeepsProseThatQuotesAFencedBlock() {
    let prose = "The repo is:\n```\nexample-labs/synthetic-orchid\n```\nand the channel has 23 subscribers.";
    let lab = Lab::new("llm-quote-fence");
    let svc = service_with_model(
        &lab,
        vec![
            answering("codex", &format!("<think>summarize</think>\n{prose}")) as Arc<dyn Provider>,
        ],
    );
    let got = svc
        .interpret(
            "give me the details",
            &["text".into()],
            &[row_of(&[("text", json!("Synthetic Orchid Test Fixture"))])],
            Duration::ZERO,
        )
        .unwrap();
    assert_eq!(got.text, prose);
}
