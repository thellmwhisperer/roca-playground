//! Grounded concept exploration (`explore` / `explore --deep`) and deterministic
//! terrain computation matching `roca-playground/internal/service/explore.go`
//! byte-for-byte.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

use crate::core::db::{
    PATH_ASK, PATH_REFUSED, PATH_UNRESOLVED, QueryPhase, QueryRequest, QueryResult, Row, SCOPE_ALL,
    Terrain, TerrainCount,
};

use super::Service;
use super::llm::{BufferedInterpretationCallbacks, InterpretationContext, InterpretationMission};
use super::query::merge_widened_result;
use super::scope::can_widen_after_interpretation;

pub const EXPLORE_MODE_PLAIN: &str = "explore";
pub const EXPLORE_MODE_DEEP: &str = "explore_deep";

const EXPLORE_NO_MODEL: &str = "No model was available to read the returned rows, \
so no prose claim can be made beyond them.";
const EXPLORE_NO_ANSWER: &str = "The interpretation provider did not answer, \
so no prose claim can be made beyond the returned rows.";
const EXPLORE_NO_PROSE: &str = "The interpretation provider returned no usable prose, \
so no prose claim can be made beyond the returned rows.";

#[derive(Default)]
pub struct ExploreRequest {
    pub query: QueryRequest,
    pub deep: bool,
}

impl Service {
    pub fn explore(&self, mut req: ExploreRequest) -> Result<QueryResult, String> {
        let mut progress_cb = req.query.progress.take();
        self.explore_with_progress(req, move |phase| {
            if let Some(cb) = progress_cb.as_mut() {
                cb(phase);
            }
        })
    }

    /// Runs `explore` while forwarding every `QueryPhase` live to `on_progress`
    /// (used by the CLI spinner and `explore()`).
    pub fn explore_with_progress(
        &self,
        mut req: ExploreRequest,
        mut on_progress: impl FnMut(QueryPhase),
    ) -> Result<QueryResult, String> {
        req.query.sql_only = false;
        let deep = req.deep;
        let mut start_cb = req.query.interpretation_start.take();
        let mut delta_cb = req.query.interpretation_delta.take();

        let mut result = self.query_with_progress(
            QueryRequest {
                question: req.query.question.clone(),
                layer: req.query.layer.clone(),
                max_chars: req.query.max_chars,
                sql_only: false,
                databases: req.query.databases.clone(),
                progress: None,
                interpretation_start: None,
                interpretation_delta: None,
                cancel: req.query.cancel.clone(),
            },
            &mut on_progress,
        )?;

        result.mode = if deep {
            EXPLORE_MODE_DEEP.to_string()
        } else {
            EXPLORE_MODE_PLAIN.to_string()
        };
        if matches!(
            result.path.as_str(),
            PATH_ASK | PATH_REFUSED | PATH_UNRESOLVED
        ) {
            return Ok(result);
        }

        let mut terrain = terrain_from_rows(&result.question, &result.columns, &result.rows);
        result.terrain = Some(terrain.clone());
        if result.engine.is_empty() {
            result.interpretation =
                fallback_explore_interpretation(EXPLORE_NO_MODEL, &terrain, deep);
            return Ok(result);
        }
        on_progress(QueryPhase::Interpretation);

        let mission = if deep {
            InterpretationMission::ExploreDeep
        } else {
            InterpretationMission::Explore
        };

        let mut interpretation_ms: i64 = 0;
        let mut buffered = BufferedInterpretationCallbacks::default();
        let has_start = start_cb.is_some();
        let has_delta = delta_cb.is_some();

        let started = Instant::now();
        let (mut answer, mut interpret_err) = {
            let mut buf_native = false;
            let mut buf_started = false;
            let mut buf_deltas: Vec<String> = Vec::new();
            let mut rec_start = |native: bool| {
                buf_native = native;
                buf_started = true;
            };
            let mut rec_delta = |delta: &str| {
                buf_deltas.push(delta.to_string());
            };
            let on_start_opt: Option<&mut dyn FnMut(bool)> = if has_start {
                Some(&mut rec_start)
            } else {
                None
            };
            let on_delta_opt: Option<&mut dyn FnMut(&str)> = if has_delta {
                Some(&mut rec_delta)
            } else {
                None
            };
            let r = match self.interpret_stream(
                &result.question,
                &result.columns,
                &result.rows,
                Duration::from_millis(result.sql_inference_ms.max(0) as u64),
                &result.engine,
                &InterpretationContext {
                    mission,
                    terrain: terrain.clone(),
                    unused_databases: result.unused_databases.clone(),
                },
                on_start_opt,
                on_delta_opt,
            ) {
                Ok(a) => (a, None),
                Err(e) => (Default::default(), Some(e)),
            };
            buffered.buffered_native = buf_native;
            buffered.buffered_start = buf_started;
            buffered.buffered_deltas = buf_deltas;
            r
        };
        interpretation_ms += started.elapsed().as_millis() as i64;

        if interpret_err.is_none() && can_widen_after_interpretation(&result, &answer.text) {
            let first = result;
            let widened_res = self.query_with_progress(
                QueryRequest {
                    question: req.query.question.clone(),
                    layer: req.query.layer.clone(),
                    max_chars: req.query.max_chars,
                    sql_only: false,
                    databases: vec![SCOPE_ALL.to_string()],
                    progress: None,
                    interpretation_start: None,
                    interpretation_delta: None,
                    cancel: req.query.cancel.clone(),
                },
                &mut on_progress,
            )?;
            let second_sql_inference_ms = widened_res.sql_inference_ms;
            let mut widened = merge_widened_result(&first, widened_res);
            widened.mode = first.mode;
            terrain = terrain_from_rows(&widened.question, &widened.columns, &widened.rows);
            widened.terrain = Some(terrain.clone());
            result = widened;
            on_progress(QueryPhase::Interpretation);

            let started = Instant::now();
            let mut call_start = |native: bool| {
                if let Some(cb) = start_cb.as_mut() {
                    cb(native, &result);
                }
            };
            let mut call_delta = |delta: &str| {
                if let Some(cb) = delta_cb.as_mut() {
                    cb(delta);
                }
            };
            let on_start_opt: Option<&mut dyn FnMut(bool)> = if has_start {
                Some(&mut call_start)
            } else {
                None
            };
            let on_delta_opt: Option<&mut dyn FnMut(&str)> = if has_delta {
                Some(&mut call_delta)
            } else {
                None
            };
            match self.interpret_stream(
                &result.question,
                &result.columns,
                &result.rows,
                Duration::from_millis(second_sql_inference_ms.max(0) as u64),
                &result.engine,
                &InterpretationContext {
                    mission,
                    terrain: terrain.clone(),
                    unused_databases: Vec::new(),
                },
                on_start_opt,
                on_delta_opt,
            ) {
                Ok(a) => {
                    answer = a;
                    interpret_err = None;
                }
                Err(e) => {
                    answer = Default::default();
                    interpret_err = Some(e);
                }
            }
            interpretation_ms += started.elapsed().as_millis() as i64;
        } else if interpret_err.is_none() {
            let mut flush_start = |native: bool| {
                if let Some(cb) = start_cb.as_mut() {
                    cb(native, &result);
                }
            };
            let mut flush_delta = |delta: &str| {
                if let Some(cb) = delta_cb.as_mut() {
                    cb(delta);
                }
            };
            let on_start_opt: Option<&mut dyn FnMut(bool)> = if has_start {
                Some(&mut flush_start)
            } else {
                None
            };
            let on_delta_opt: Option<&mut dyn FnMut(&str)> = if has_delta {
                Some(&mut flush_delta)
            } else {
                None
            };
            buffered.flush(on_start_opt, on_delta_opt);
        }

        result.interpretation_ms = interpretation_ms;
        result.latency_ms += result.interpretation_ms;
        result.interpretation = answer.text;
        result.interpret_engine = answer.engine;
        result.interpret_model = answer.model;
        result.interpret_note = answer.note;
        if let Some(err) = interpret_err {
            result.provider_error = err;
            result.interpretation =
                fallback_explore_interpretation(EXPLORE_NO_ANSWER, &terrain, deep);
        } else if result.interpretation.trim().is_empty() {
            result.interpretation =
                fallback_explore_interpretation(EXPLORE_NO_PROSE, &terrain, deep);
        }
        Ok(result)
    }
}

pub fn fallback_explore_interpretation(reason: &str, terrain: &Terrain, deep: bool) -> String {
    let mut b = String::new();
    b.push_str(reason);
    b.push_str(&format!(
        "\n\nTerrain from {} returned rows",
        terrain.row_count
    ));
    write_terrain_sentence(&mut b, "source counts", &terrain.sources);
    write_terrain_sentence(&mut b, "date clusters", &terrain.date_clusters);
    write_terrain_sentence(&mut b, "co-occurring terms", &terrain.co_occurring_terms);
    if !terrain.negative_space.is_empty() {
        b.push_str("; negative space: ");
        b.push_str(&terrain.negative_space.join("; "));
    }
    b.push('.');
    let probes: Vec<&str> = terrain
        .co_occurring_terms
        .iter()
        .take(3)
        .map(|t| t.value.as_str())
        .collect();
    if !probes.is_empty() {
        if deep {
            b.push_str("\n\nNext probes: ");
        } else {
            b.push_str("\n\nTrail hints: ");
        }
        b.push_str(&probes.join("; "));
        b.push('.');
    }
    b
}

fn write_terrain_sentence(b: &mut String, label: &str, counts: &[TerrainCount]) {
    if counts.is_empty() {
        return;
    }
    b.push_str("; ");
    b.push_str(label);
    b.push_str(": ");
    for (i, count) in counts.iter().enumerate() {
        if i > 0 {
            b.push_str(", ");
        }
        b.push_str(&format!("{}: {}", count.value, count.count));
    }
}

pub fn terrain_from_rows(question: &str, columns: &[String], rows: &[Row]) -> Terrain {
    let mut terrain = Terrain {
        row_count: rows.len(),
        ..Default::default()
    };
    let source_column = columns
        .iter()
        .find(|c| {
            let l = c.to_lowercase();
            l == "source" || l == "database"
        })
        .cloned()
        .unwrap_or_default();
    let date_columns: Vec<String> = columns
        .iter()
        .filter(|c| {
            let l = c.to_lowercase();
            l.contains("date") || l.contains("time") || l.ends_with("_at")
        })
        .cloned()
        .collect();

    let mut sources: HashMap<String, usize> = HashMap::new();
    let mut dates: HashMap<String, usize> = HashMap::new();
    let mut terms: HashMap<String, usize> = HashMap::new();
    let question_terms = token_set(question);

    for row in rows {
        if !source_column.is_empty()
            && let Some(val) = row.get(&source_column)
        {
            let value = terrain_text(val).trim();
            if !value.is_empty() {
                *sources.entry(value.to_lowercase()).or_insert(0) += 1;
            }
        }
        let mut seen_dates = HashSet::new();
        for col in &date_columns {
            if let Some(val) = row.get(col) {
                let cluster = month_cluster(terrain_text(val));
                if !cluster.is_empty() {
                    seen_dates.insert(cluster);
                }
            }
        }
        for cluster in seen_dates {
            *dates.entry(cluster).or_insert(0) += 1;
        }

        let mut seen_terms = HashSet::new();
        for col in columns {
            let name = col.to_lowercase();
            if *col == source_column
                || date_columns.iter().any(|d| d == col)
                || terrain_provenance_column(&name)
                || name == "id"
                || name.ends_with("_id")
                || name.contains("rank")
                || name.contains("count")
            {
                continue;
            }
            if let Some(val) = row.get(col) {
                for term in token_set(terrain_text(val)) {
                    if !question_terms.contains(&term)
                        && !TERRAIN_STOP_WORDS.contains(term.as_str())
                        && term.chars().count() >= 3
                        && term.chars().any(char::is_alphabetic)
                    {
                        seen_terms.insert(term);
                    }
                }
            }
        }
        for term in seen_terms {
            *terms.entry(term).or_insert(0) += 1;
        }
    }

    terrain.sources = sorted_terrain_counts(&sources, 0);
    terrain.date_clusters = sorted_terrain_counts(&dates, 0);
    terrain.co_occurring_terms = sorted_terrain_counts(&terms, 8);

    if rows.is_empty() {
        terrain
            .negative_space
            .push("the generated SQL returned no rows".to_string());
    }
    if source_column.is_empty() {
        terrain
            .negative_space
            .push("the returned result set exposes no source labels".to_string());
    } else {
        let mut missing = Vec::new();
        for src in ["memory", "exchange", "human", "thinking"] {
            if sources.get(src).copied().unwrap_or(0) == 0 {
                missing.push(src);
            }
        }
        if !missing.is_empty() {
            terrain.negative_space.push(format!(
                "no returned rows labelled {}",
                joined_words(&missing)
            ));
        }
    }
    if dates.is_empty() {
        terrain
            .negative_space
            .push("the returned result set exposes no parseable date clusters".to_string());
    }
    if terms.is_empty() {
        terrain
            .negative_space
            .push("the returned result set exposes no adjacent content terms".to_string());
    }
    terrain
}

fn terrain_provenance_column(name: &str) -> bool {
    matches!(
        name,
        "author" | "agent" | "model" | "surface" | "provider" | "provenance"
    ) || name.starts_with("source_")
}

fn terrain_text(value: &JsonValue) -> &str {
    match value {
        JsonValue::String(s) => s.as_str(),
        _ => "",
    }
}

fn month_cluster(value: &str) -> String {
    let b = value.as_bytes();
    if b.len() < 7 {
        return String::new();
    }
    for i in 0..=b.len() - 7 {
        let c = &b[i..i + 7];
        if c[4] != b'-' || c[0] < b'1' || c[0] > b'2' {
            continue;
        }
        let valid = [0, 1, 2, 3, 5, 6]
            .iter()
            .all(|&idx| c[idx].is_ascii_digit());
        if valid {
            let month = &value[i + 5..i + 7];
            if ("01"..="12").contains(&month) {
                return value[i..i + 7].to_string();
            }
        }
    }
    String::new()
}

fn token_set(value: &str) -> HashSet<String> {
    let mut terms = HashSet::new();
    let mut word = String::new();
    for r in value.chars() {
        if r.is_alphabetic() || r.is_ascii_digit() {
            word.push(r);
        } else if !word.is_empty() {
            terms.insert(word.to_lowercase());
            word.clear();
        }
    }
    if !word.is_empty() {
        terms.insert(word.to_lowercase());
    }
    terms
}

fn sorted_terrain_counts(values: &HashMap<String, usize>, limit: usize) -> Vec<TerrainCount> {
    let mut counts: Vec<TerrainCount> = values
        .iter()
        .map(|(value, &count)| TerrainCount {
            value: value.clone(),
            count,
        })
        .collect();
    counts.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.value.cmp(&b.value)));
    if limit > 0 && counts.len() > limit {
        counts.truncate(limit);
    }
    counts
}

fn joined_words(words: &[&str]) -> String {
    if words.len() < 2 {
        return words.join("");
    }
    format!(
        "{} or {}",
        words[..words.len() - 1].join(", "),
        words[words.len() - 1]
    )
}

static TERRAIN_STOP_WORDS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    [
        "and", "are", "but", "for", "from", "has", "have", "into", "not", "that", "the", "their",
        "this", "was", "were", "what", "when", "where", "which", "with", "you", "your", "con",
        "del", "desde", "donde", "el", "ella", "en", "es", "esta", "fue", "la", "las", "los",
        "para", "por", "que", "qué", "una", "uno",
    ]
    .into_iter()
    .collect()
});
