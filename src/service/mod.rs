//! Playground service layer: SQL query cascade, two-inference interpretation,
//! grounded exploration, provider probe, and doctor diagnosis matching
//! `roca-playground/internal/service` byte-for-byte.

pub mod explore;
pub mod llm;
pub mod query;
pub mod scope;

use std::sync::Arc;

pub use crate::core::db::{
    Bedrock, CoreOptions, CoreService, DEFAULT_MAX_CHARS, DEFAULT_QUERY_TIMEOUT,
    DEGRADED_EXECUTION, DEGRADED_INVALID_SQL, DEGRADED_LLM_ERROR, DEGRADED_TIMEOUT,
    DEGRADED_UNAVAILABLE, DoctorProvider, DoctorReport, ExecError, ExecRequest, ExecResult,
    InitModel, MATCH_EMPTY, MATCH_FOUND, PATH_ASK, PATH_KEYWORD, PATH_LLM, PATH_REFUSED,
    PATH_UNRESOLVED, PluginRoute, QueryDoctor, QueryPhase, QueryRequest, QueryResult,
    RETRY_EXECUTION_ERROR, RETRY_GATE_REJECTION, Row, SCOPE_ALL, SCOPE_CORE, SURFACE_CLI,
    SURFACE_MCP, SearchProvenance, Terrain, TerrainCount, ensure_database_column,
    is_degraded_failure, parse_database_list, question_route, schema_with_plugins, text_budget,
    truncate,
};
pub use explore::{EXPLORE_MODE_DEEP, EXPLORE_MODE_PLAIN, ExploreRequest};
pub use llm::{
    BufferedInterpretationCallbacks, Interpretation, InterpretationContext, InterpretationMission,
};
pub use query::{begin_widened_pass, merge_widened_result};
pub use scope::{can_widen_after_interpretation, insufficient_answer, widen_reply};

use crate::provider::{self, Cascade};

#[derive(Default)]
pub struct Options {
    pub core: CoreOptions,
    pub providers: Cascade,
    pub interpreters: Cascade,
    pub explorers: Cascade,
}

pub struct Service {
    pub core: CoreService,
    pub opts: Options,
}

impl Service {
    pub fn open(opts: Options) -> Result<Self, String> {
        let core = CoreService::open(opts.core.clone())?;
        Ok(Self { core, opts })
    }

    pub fn wrap(
        core: CoreService,
        providers: Cascade,
        interpreters: Cascade,
        explorers: Cascade,
    ) -> Self {
        let core_opts = core.opts.clone();
        Self {
            core,
            opts: Options {
                core: core_opts,
                providers,
                interpreters,
                explorers,
            },
        }
    }

    pub fn db_path(&self) -> &str {
        self.core.db_path()
    }

    pub fn options(&self) -> &CoreOptions {
        &self.core.opts
    }

    pub fn probe(&self, report: &mut DoctorReport) {
        let c = &self.opts.providers;
        report.model_disabled = c.disabled;
        report.warnings.extend(c.warnings.iter().cloned());
        report.detected_model_binaries = if c.detected_binaries.is_empty() {
            None
        } else {
            Some(c.detected_binaries.clone())
        };
        let missing = provider::missing_command_presets(&c.detected_binaries);
        report.missing_model_binaries = if missing.is_empty() {
            None
        } else {
            Some(missing)
        };
        report.factory_default = c.factory_default;
        let (provs, titular) = verdicts(c);
        report.providers = if provs.is_empty() { None } else { Some(provs) };
        report.titular_provider = titular;
        if c.factory_default {
            report.factory_default_provider = report.titular_provider.clone();
        }
        let (interps, interp_titular) = verdicts(&self.opts.interpreters);
        report.interpreters = interps;
        report.interpret_provider = interp_titular;
        let (expls, expl_titular) = verdicts(&self.opts.explorers);
        report.explorers = expls;
        report.explore_provider = expl_titular;
    }

    pub fn doctor(&self) -> Result<DoctorReport, String> {
        let mut report = self.core.doctor()?;
        self.probe(&mut report);
        Ok(report)
    }

    pub fn model_gate(&self) -> InitModel {
        let cascade = &self.opts.providers;
        if cascade.disabled {
            return InitModel {
                disabled: true,
                reason: "the model is turned off in the configuration".to_string(),
                ..Default::default()
            };
        }
        if cascade.providers.is_empty() {
            return InitModel {
                reason: "no model provider is configured".to_string(),
                action: format!(
                    "declare one under [models] in {}, or run `roca doctor` to see the ones this version knows",
                    self.opts.core.config_path
                ),
                ..Default::default()
            };
        }
        let mut gate = InitModel::default();
        for (i, attempt) in cascade.diagnose().into_iter().enumerate() {
            if attempt.ready {
                let cmd_transport = cascade
                    .providers
                    .get(i)
                    .is_some_and(|p| Arc::as_ref(p).command_transport());
                return InitModel {
                    ready: true,
                    provider: attempt.name,
                    model: attempt.model_id,
                    command_transport: cmd_transport,
                    ..Default::default()
                };
            }
            if gate.reason.is_empty() {
                gate.provider = attempt.name;
                gate.reason = attempt.reason;
                gate.action = attempt.action;
            }
        }
        gate
    }
}

pub fn verdicts(cascade: &Cascade) -> (Vec<DoctorProvider>, String) {
    let mut reported = Vec::new();
    let mut titular = String::new();
    for attempt in cascade.diagnose() {
        if attempt.ready && titular.is_empty() {
            titular = attempt.name.clone();
        }
        reported.push(DoctorProvider {
            provider: attempt.name,
            ready: attempt.ready,
            model: attempt.model_id,
            reason: attempt.reason,
            action: attempt.action,
        });
    }
    (reported, titular)
}
