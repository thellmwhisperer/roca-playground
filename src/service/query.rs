//! `Service::query` and widened-pass telemetry helpers matching
//! `roca-playground/internal/service/query.go` byte-for-byte.

use std::time::Instant;

use crate::core::db::{
    PATH_ASK, PATH_KEYWORD, PluginRoute, QueryRequest, QueryResult, ensure_database_column,
    question_route, text_budget,
};
use crate::core::plugin::PROVENANCE_COLUMN;
use crate::core::query as core_query;

use super::Service;
use super::scope::insufficient_answer;

impl Service {
    pub fn query(&self, mut req: QueryRequest) -> Result<QueryResult, String> {
        let mut cb = req.progress.take();
        self.query_with_progress(req, &mut |phase| {
            if let Some(f) = cb.as_mut() {
                f(phase);
            }
        })
    }

    pub fn query_with_progress(
        &self,
        mut req: QueryRequest,
        on_progress: &mut dyn FnMut(crate::core::db::QueryPhase),
    ) -> Result<QueryResult, String> {
        let start = Instant::now();
        req.max_chars = text_budget(req.max_chars);
        core_query::validate_question(&req.question)?;

        let mut res = QueryResult {
            question: req.question.clone(),
            max_chars: req.max_chars,
            version: self.opts.core.version.clone(),
            source_sha: self.opts.core.commit.clone(),
            warnings: self.opts.providers.warnings.clone(),
            ..Default::default()
        };

        let finish = |mut r: QueryResult| -> QueryResult {
            r.latency_ms = start.elapsed().as_millis() as i64;
            r
        };

        if !self.opts.core.disable_missing_referent_ask
            && let Some(missing) = core_query::detect_missing_referent(&req.question)
        {
            res.path = PATH_ASK.to_string();
            res.message = missing.ask;
            res.clarification_required = true;
            res.missing_slot = missing.slot;
            return Ok(finish(res));
        }

        self.core.ensure_schema()?;
        let inventory = self.core.inventory_route();
        let route = question_route(&req.databases, &inventory)?;
        if self.core.plugins_active() {
            res.databases = route.consulted();
        }
        res.omitted_databases = route.omitted_sources();
        res.unused_databases = route.unused_names(&inventory);
        res.warnings.extend(route.warnings.clone());

        res = self.llm_stage(&mut req, res, &route, on_progress)?;

        if !req.sql_only && insufficient_answer(&res) && route.can_widen(&inventory) {
            let widened = inventory.clone();
            res = begin_widened_pass(&res, &widened);
            res = self.llm_stage(&mut req, res, &widened, on_progress)?;
            res.widened = true;
            res.databases = widened.consulted();
            res.unused_databases.clear();
        }

        if !route.databases.is_empty()
            && !res.widened
            && res.path == PATH_KEYWORD
            && !res.columns.iter().any(|c| c == PROVENANCE_COLUMN)
            && route.include_core
        {
            let (cols, rows) = ensure_database_column(res.columns, res.rows, "core");
            res.columns = cols;
            res.rows = rows;
        }

        Ok(finish(res))
    }
}

pub fn begin_widened_pass(first: &QueryResult, route: &PluginRoute) -> QueryResult {
    QueryResult {
        question: first.question.clone(),
        max_chars: first.max_chars,
        databases: route.consulted(),
        omitted_databases: route.omitted_sources(),
        widened: true,
        retried_sql: first.retried_sql,
        retry_type: first.retry_type.clone(),
        first_model_sql: first.first_model_sql.clone(),
        retry_reason: first.retry_reason.clone(),
        first_repaired: first.first_repaired.clone(),
        providers: first.providers.clone(),
        warnings: first.warnings.clone(),
        llm_latency_ms: first.llm_latency_ms,
        sql_retry_provider_latency_ms: first.sql_retry_provider_latency_ms,
        sql_inference_ms: first.sql_inference_ms,
        sql_retry_inference_ms: first.sql_retry_inference_ms,
        execution_ms: first.execution_ms,
        version: first.version.clone(),
        source_sha: first.source_sha.clone(),
        ..Default::default()
    }
}

pub fn merge_widened_result(first: &QueryResult, mut widened: QueryResult) -> QueryResult {
    widened.widened = true;
    let mut provs = first.providers.clone();
    provs.extend(widened.providers);
    widened.providers = provs;
    widened.llm_latency_ms += first.llm_latency_ms;
    widened.sql_retry_provider_latency_ms += first.sql_retry_provider_latency_ms;
    widened.sql_inference_ms += first.sql_inference_ms;
    widened.sql_retry_inference_ms += first.sql_retry_inference_ms;
    widened.execution_ms += first.execution_ms;
    widened.latency_ms += first.latency_ms;
    if first.retried_sql && !widened.retried_sql {
        widened.retried_sql = true;
        widened.retry_type = first.retry_type.clone();
        widened.first_model_sql = first.first_model_sql.clone();
        widened.retry_reason = first.retry_reason.clone();
        widened.first_repaired = first.first_repaired.clone();
    }
    widened
}
