//! Model adapters and the cascade that chooses between them.

pub mod catalog;
pub mod command_presets;
pub mod localbinary;
pub mod ollama;

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};

pub use catalog::{
    ENV_ORDER, Settings, build_cascade, build_explore_cascade, build_interpret_cascade,
    uses_command_transport,
};
pub use command_presets::{
    CommandPreset, DEFAULT_CODEX_MODEL, LookPathFn, binary_on_path, command_preset,
    command_preset_default_model, command_preset_names, detected_command_presets, look_path,
    missing_command_presets,
};
pub use localbinary::{
    BINARY_RESPONSE_JSON, BINARY_RESPONSE_TEXT, DEFAULT_BINARY_TIMEOUT, LocalBinary,
    LocalBinaryConfig, run_local_command_raw,
};
pub use ollama::{DEFAULT_OLLAMA_BASE_URL, DEFAULT_OLLAMA_MODEL, Ollama, OllamaConfig};

pub const NAME_OLLAMA: &str = "ollama";
pub const NAME_CODEX: &str = "codex";
pub const NAME_CLAUDE: &str = "claude";

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(90);
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

pub const ROLE_SYSTEM: &str = "system";
pub const ROLE_USER: &str = "user";
pub const ROLE_ASSISTANT: &str = "assistant";

pub const ERROR_BODY_BUDGET: usize = 300;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Readiness {
    pub ready: bool,
    #[serde(rename = "model", default, skip_serializing_if = "String::is_empty")]
    pub model_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelReport {
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, Default)]
pub struct ChatRequest {
    pub messages: Vec<Message>,
    pub max_tokens: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatResponse {
    pub content: String,
    pub provider: String,
    pub model_id: String,
    pub latency_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    #[serde(rename = "provider")]
    pub name: String,
    pub ready: bool,
    #[serde(rename = "model", default, skip_serializing_if = "String::is_empty")]
    pub model_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelsListing {
    #[serde(rename = "provider")]
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub selected: String,
    pub ready: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Code,
    Config,
    Env,
}

impl Source {
    pub fn as_str(&self) -> &'static str {
        match self {
            Source::Config => "config",
            Source::Env => "environment",
            Source::Code => "code",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Selection {
    pub names: Vec<String>,
    pub source: Source,
    pub file: String,
    pub key: String,
}

pub trait Provider: Send + Sync {
    fn name(&self) -> &str;
    fn model_id(&self) -> &str;
    fn ready(&self, timeout: Duration) -> Readiness;
    fn diagnose_ready(&self, timeout: Duration) -> Readiness {
        self.ready(timeout)
    }
    fn models(&self, timeout: Duration) -> ModelReport;
    fn chat(&self, req: &ChatRequest, timeout: Duration) -> Result<ChatResponse, String>;
    fn supports_stream(&self) -> bool {
        false
    }
    fn chat_stream(
        &self,
        req: &ChatRequest,
        timeout: Duration,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ChatResponse, String> {
        let res = self.chat(req, timeout)?;
        if !res.content.is_empty() {
            on_delta(&res.content);
        }
        Ok(res)
    }
    fn request_timeout(&self) -> Option<Duration> {
        None
    }
    fn command_transport(&self) -> bool {
        false
    }
    fn model_choices(&self) -> Option<Vec<String>> {
        None
    }
}

pub type Factory = Box<dyn Fn() -> Result<Arc<dyn Provider>, String> + Send + Sync>;
pub type Catalog = BTreeMap<String, Factory>;

pub struct Resolved {
    pub providers: Vec<Arc<dyn Provider>>,
    pub warnings: Vec<String>,
    pub dropped: Vec<String>,
    pub disabled: bool,
}

fn is_disabling_name(name: &str) -> bool {
    matches!(name, "none" | "off" | "disabled" | "false" | "0")
}

pub fn normalize(name: &str) -> String {
    name.trim().to_lowercase().replace('_', "-")
}

pub type LookPathRef<'a> = &'a (dyn Fn(&str) -> Result<String, String> + Send + Sync);
pub type LookPathArc = Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync>;
pub type EnvLookupArc = Arc<dyn Fn(&str) -> String + Send + Sync>;

pub fn default_order(look: Option<LookPathRef<'_>>) -> Vec<String> {
    default_order_from_detected(detected_command_presets(look))
}

pub(crate) fn default_order_from_detected(mut detected: Vec<String>) -> Vec<String> {
    detected.push(NAME_OLLAMA.to_string());
    detected
}

pub fn resolve(sel: &Selection, catalog: &Catalog) -> Result<Resolved, String> {
    let mut res = Resolved {
        providers: Vec::new(),
        warnings: Vec::new(),
        dropped: Vec::new(),
        disabled: false,
    };
    let mut seen = HashSet::new();

    for raw in &sel.names {
        let name = normalize(raw);
        if name.is_empty() {
            continue;
        }
        if is_disabling_name(&name) {
            res.disabled = true;
            continue;
        }
        if !seen.insert(name.clone()) {
            return Err(format!(
                "the provider order names {name:?} twice{}: leave it once, in the position you want it to be tried",
                where_sel(sel)
            ));
        }
        let Some(build) = catalog.get(&name) else {
            let avail: Vec<&str> = catalog.keys().map(String::as_str).collect();
            if sel.source == Source::Config {
                res.warnings.push(format!(
                    "this version does not know the provider {name:?}{}: it is ignored and the rest keep working. Available providers: {}",
                    where_sel(sel),
                    avail.join(", ")
                ));
                res.dropped.push(name);
                continue;
            }
            return Err(format!(
                "this version does not know the provider {name:?}{}. Available providers: {}",
                where_sel(sel),
                avail.join(", ")
            ));
        };

        match build() {
            Ok(built) => res.providers.push(built),
            Err(err) => {
                res.warnings
                    .push(format!("the provider {name:?} cannot be used: {err}"));
                res.dropped.push(name);
            }
        }
    }
    Ok(res)
}

fn where_sel(sel: &Selection) -> String {
    if !sel.file.is_empty() && !sel.key.is_empty() {
        format!(" (key {} of {})", sel.key, sel.file)
    } else if !sel.file.is_empty() {
        format!(" (in {})", sel.file)
    } else if !sel.key.is_empty() {
        format!(" (key {})", sel.key)
    } else if sel.source == Source::Env {
        " (in the environment)".to_string()
    } else {
        String::new()
    }
}

#[derive(Clone, Default)]
pub struct Cascade {
    pub providers: Vec<Arc<dyn Provider>>,
    pub detected_binaries: Vec<String>,
    pub fallback_diagnostics: Vec<Attempt>,
    pub factory_default: bool,
    pub timeout: Duration,
    pub probe: Duration,
    pub warnings: Vec<String>,
    pub dropped: Vec<String>,
    pub disabled: bool,
}

impl Cascade {
    fn ask(&self, p: &dyn Provider) -> (Attempt, bool) {
        let readiness = p.ready(self.probe_duration());
        let ready = readiness.ready;
        (
            Attempt {
                name: p.name().to_string(),
                ready,
                model_id: readiness.model_id,
                reason: readiness.reason,
                action: readiness.action,
            },
            ready,
        )
    }

    pub fn pick(&self) -> (Option<Arc<dyn Provider>>, Vec<Attempt>) {
        self.pick_from(0)
    }

    pub fn pick_after(&self, provider_name: &str) -> (Option<Arc<dyn Provider>>, Vec<Attempt>) {
        let start = self
            .providers
            .iter()
            .position(|c| c.name() == provider_name)
            .map(|i| i + 1)
            .unwrap_or(self.providers.len());
        self.pick_from(start)
    }

    fn pick_from(&self, start: usize) -> (Option<Arc<dyn Provider>>, Vec<Attempt>) {
        let mut attempts = Vec::new();
        for p in &self.providers[start..] {
            let (attempt, ready) = self.ask(p.as_ref());
            attempts.push(attempt);
            if ready {
                return (Some(Arc::clone(p)), attempts);
            }
        }
        (None, self.complete_diagnostics(attempts))
    }

    pub fn complete_diagnostics(&self, mut attempts: Vec<Attempt>) -> Vec<Attempt> {
        let mut seen: HashSet<String> = attempts.iter().map(|a| a.name.clone()).collect();
        for diag in &self.fallback_diagnostics {
            if seen.insert(diag.name.clone()) {
                attempts.push(diag.clone());
            }
        }
        attempts
    }

    pub fn diagnose(&self) -> Vec<Attempt> {
        let mut attempts = Vec::with_capacity(self.providers.len());
        for p in &self.providers {
            let timeout = self.probe_for(p.as_ref());
            let readiness = p.diagnose_ready(timeout);
            attempts.push(Attempt {
                name: p.name().to_string(),
                ready: readiness.ready,
                model_id: readiness.model_id,
                reason: readiness.reason,
                action: readiness.action,
            });
        }
        attempts
    }

    pub fn models(&self) -> Vec<ModelsListing> {
        let mut listings = Vec::with_capacity(self.providers.len());
        for p in &self.providers {
            let report = p.models(self.probe_for(p.as_ref()));
            listings.push(ModelsListing {
                name: p.name().to_string(),
                selected: p.model_id().to_string(),
                ready: report.ready,
                models: report.models,
                reason: report.reason,
            });
        }
        listings
    }

    pub fn probe_for(&self, p: &dyn Provider) -> Duration {
        if !self.probe.is_zero() {
            return self.probe;
        }
        if let Some(t) = p.request_timeout() {
            return t;
        }
        PROBE_TIMEOUT
    }

    pub fn timeout_for(&self, p: &dyn Provider) -> Duration {
        if !self.timeout.is_zero() {
            return self.timeout;
        }
        if let Some(t) = p.request_timeout() {
            return t;
        }
        DEFAULT_TIMEOUT
    }

    pub fn probe_duration(&self) -> Duration {
        if self.probe.is_zero() {
            PROBE_TIMEOUT
        } else {
            self.probe
        }
    }

    pub fn chat(&self, p: &dyn Provider, req: &ChatRequest) -> Result<ChatResponse, String> {
        let timeout = self.timeout_for(p);
        let start = Instant::now();
        let mut res = p.chat(req, timeout)?;
        if res.provider.is_empty() {
            res.provider = p.name().to_string();
        }
        if res.model_id.is_empty() {
            res.model_id = p.model_id().to_string();
        }
        if res.latency_ms == 0 {
            res.latency_ms = start.elapsed().as_millis() as i64;
        }
        Ok(res)
    }

    pub fn chat_stream(
        &self,
        p: &dyn Provider,
        req: &ChatRequest,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ChatResponse, String> {
        let timeout = self.timeout_for(p);
        let start = Instant::now();
        let mut res = p.chat_stream(req, timeout, on_delta)?;
        if res.provider.is_empty() {
            res.provider = p.name().to_string();
        }
        if res.model_id.is_empty() {
            res.model_id = p.model_id().to_string();
        }
        if res.latency_ms == 0 {
            res.latency_ms = start.elapsed().as_millis() as i64;
        }
        Ok(res)
    }
}

pub fn probe_model(candidate: &dyn Provider, timeout: Duration) -> Result<(), String> {
    let req = ChatRequest {
        messages: vec![Message {
            role: ROLE_USER.to_string(),
            content: "Reply with one character.".to_string(),
        }],
        max_tokens: 1,
    };
    candidate.chat(&req, timeout).map(|_| ())
}

static THINKING_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)<think>.*?</think>").unwrap());

pub fn clean_prose(raw: &str) -> String {
    THINKING_BLOCK_RE.replace_all(raw, "").trim().to_string()
}

pub(crate) fn first_non_empty<'a>(values: &[&'a str]) -> &'a str {
    for &v in values {
        if !v.is_empty() {
            return v;
        }
    }
    ""
}

pub(crate) fn normalize_base_url(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    if raw.contains("://") {
        raw.trim_end_matches('/').to_string()
    } else {
        format!("http://{}", raw.trim_end_matches('/'))
    }
}
