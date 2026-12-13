//! Shared hermetic fixtures, env guard, fake HTTP server, and scripted providers
//! for the standalone Rust port test suite (zero Go dependency).

#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use rusqlite::Connection;
use serde_json::Value as JsonValue;

use crate::pg::core::data::{SCHEMA_SQL, SEARCH_SQL};
use crate::pg::provider::{
    Attempt, Cascade, ChatRequest, ChatResponse, ModelReport, Provider, ROLE_SYSTEM, Readiness,
};
use crate::pg::service::{CoreOptions, Options, Service};

pub fn playground_bin() -> PathBuf {
    if let Ok(p) = std::env::var("ROCA_PLAYGROUND_BIN")
        && !p.is_empty()
    {
        return PathBuf::from(p);
    }
    PathBuf::from(env!("CARGO_BIN_EXE_roca-playground"))
}

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
static ENV_MUTEX: Mutex<()> = Mutex::new(());

pub struct Lab {
    root: PathBuf,
}

impl Lab {
    pub fn new(tag: &str) -> Self {
        let n = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("roca-pg-port-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    pub fn path(&self) -> &Path {
        &self.root
    }

    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.root.join(rel)
    }

    pub fn write(&self, rel: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        let p = self.root.join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&p, content).unwrap();
        p
    }

    pub fn write_exec(&self, rel: impl AsRef<Path>, content: &str) -> PathBuf {
        let p = self.write(rel, content);
        #[cfg(unix)]
        fs::set_permissions(&p, fs::Permissions::from_mode(0o700)).unwrap();
        p
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Process-wide serialized environment guard so env-mutating tests never race.
pub struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: HashMap<String, Option<String>>,
}

impl EnvGuard {
    pub fn lock() -> Self {
        let lock = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        Self {
            _lock: lock,
            saved: HashMap::new(),
        }
    }

    pub fn set(&mut self, key: &str, val: &str) {
        self.saved
            .entry(key.to_string())
            .or_insert_with(|| std::env::var(key).ok());
        // SAFETY: serialized via ENV_MUTEX across all env-mutating tests.
        unsafe {
            std::env::set_var(key, val);
        }
    }

    pub fn remove(&mut self, key: &str) {
        self.saved
            .entry(key.to_string())
            .or_insert_with(|| std::env::var(key).ok());
        // SAFETY: serialized via ENV_MUTEX across all env-mutating tests.
        unsafe {
            std::env::remove_var(key);
        }
    }

    pub fn clear_roca_vars(&mut self) {
        for k in [
            "ROCA_DB_PATH",
            "ROCA_CONFIG",
            "ROCA_MODELS_ORDER",
            "ROCA_CODEX_MODEL",
            "ROCA_OLLAMA_MODEL",
            "ROCA_OLLAMA_URL",
            "ROCA_OLLAMA_BASE_URL",
            "ROCA_MODEL",
            "ROCA_READ_ONLY",
            "NO_COLOR",
        ] {
            self.set(k, "");
        }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in &self.saved {
            // SAFETY: serialized via ENV_MUTEX while guard is held.
            unsafe {
                match prev {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

// =========================================================================
// Fake Ollama HTTP Server
// =========================================================================

pub type OllamaHandler = Arc<dyn Fn(&str, &str, &str) -> (u16, String) + Send + Sync>;

pub struct FakeHttpServer {
    pub url: String,
    pub hits: Arc<Mutex<Vec<(String, String, String)>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl FakeHttpServer {
    pub fn start(handler: OllamaHandler) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();

        let hits = Arc::new(Mutex::new(Vec::new()));
        let hits_cb = Arc::clone(&hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_cb = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_cb.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        serve_one(stream, &handler, &hits_cb);
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            url: format!("http://127.0.0.1:{port}"),
            hits,
            stop,
            handle: Some(handle),
        }
    }

    pub fn ollama(models: Vec<String>, answer: String) -> Self {
        Self::start(Arc::new(move |_method, path, body| match path {
            "/api/tags" => {
                let list: Vec<JsonValue> = models
                    .iter()
                    .map(|m| serde_json::json!({"name": m, "model": m}))
                    .collect();
                (200, serde_json::json!({"models": list}).to_string())
            }
            "/api/chat" => {
                let parsed: JsonValue = serde_json::from_str(body).unwrap_or(JsonValue::Null);
                let is_stream = parsed
                    .get("stream")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if is_stream {
                    let l1 = serde_json::json!({
                        "message": {"role": "assistant", "content": answer},
                        "done": false
                    })
                    .to_string();
                    let l2 = serde_json::json!({
                        "message": {"role": "assistant", "content": ""},
                        "done": true
                    })
                    .to_string();
                    (200, format!("{l1}\n{l2}\n"))
                } else {
                    (
                        200,
                        serde_json::json!({
                            "message": {"role": "assistant", "content": answer},
                            "done": true
                        })
                        .to_string(),
                    )
                }
            }
            _ => (404, "not found".to_string()),
        }))
    }
}

impl Drop for FakeHttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_one(
    mut stream: TcpStream,
    handler: &OllamaHandler,
    hits: &Arc<Mutex<Vec<(String, String, String)>>>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end;
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    header_end = pos + 4;
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let first = head.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let content_len: usize = head
        .lines()
        .find_map(|line| {
            let (k, v) = line.split_once(':')?;
            if k.eq_ignore_ascii_case("content-length") {
                v.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = String::from_utf8_lossy(&buf[header_end..buf.len().min(header_end + content_len)])
        .into_owned();
    hits.lock()
        .unwrap()
        .push((method.clone(), path.clone(), body.clone()));
    let (status, resp_body) = handler(&method, &path, &body);
    let reason = if status == 200 { "OK" } else { "Error" };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
        resp_body.len()
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

// =========================================================================
// Scripted In-Memory Provider for Service / CLI Tests
// =========================================================================

pub struct FakeState {
    pub requests: usize,
    pub sql_requests: Vec<String>,
    pub prose_requests: Vec<String>,
    pub last_system: String,
    pub prompts: Vec<String>,
    pub budgets: Vec<Duration>,
    pub raw_deltas: Vec<String>,
}

pub struct FakeProvider {
    pub name: String,
    pub model: String,
    pub ready: Readiness,
    pub models_list: Vec<String>,
    pub answers: Vec<String>,
    pub prose_answers: Vec<String>,
    pub fail: Option<String>,
    pub fail_at: usize,
    pub unready_after: usize,
    pub delay: Duration,
    pub delays: Vec<Duration>,
    pub unbounded_delay_at: usize,
    pub latency_ms: i64,
    pub command_transport: bool,
    pub streaming: bool,
    pub stream_chunks: Vec<String>,
    pub state: Mutex<FakeState>,
}

impl FakeProvider {
    pub fn answering(name: &str, sql: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_string(),
            model: format!("{name}-model"),
            ready: Readiness {
                ready: true,
                model_id: format!("{name}-model"),
                reason: String::new(),
                action: String::new(),
            },
            models_list: vec![format!("{name}-model")],
            answers: vec![sql.to_string()],
            prose_answers: Vec::new(),
            fail: None,
            fail_at: 0,
            unready_after: 0,
            delay: Duration::ZERO,
            delays: Vec::new(),
            unbounded_delay_at: 0,
            latency_ms: 0,
            command_transport: false,
            streaming: false,
            stream_chunks: Vec::new(),
            state: Mutex::new(FakeState {
                requests: 0,
                sql_requests: Vec::new(),
                prose_requests: Vec::new(),
                last_system: String::new(),
                prompts: Vec::new(),
                budgets: Vec::new(),
                raw_deltas: Vec::new(),
            }),
        })
    }

    pub fn unavailable(name: &str, reason: &str, action: &str) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_string(),
            model: format!("{name}-model"),
            ready: Readiness {
                ready: false,
                model_id: String::new(),
                reason: reason.to_string(),
                action: action.to_string(),
            },
            models_list: Vec::new(),
            answers: Vec::new(),
            prose_answers: Vec::new(),
            fail: None,
            fail_at: 0,
            unready_after: 0,
            delay: Duration::ZERO,
            delays: Vec::new(),
            unbounded_delay_at: 0,
            latency_ms: 0,
            command_transport: false,
            streaming: false,
            stream_chunks: Vec::new(),
            state: Mutex::new(FakeState {
                requests: 0,
                sql_requests: Vec::new(),
                prose_requests: Vec::new(),
                last_system: String::new(),
                prompts: Vec::new(),
                budgets: Vec::new(),
                raw_deltas: Vec::new(),
            }),
        })
    }

    pub fn two_inference(sql_answers: Vec<&str>, prose: &str) -> Self {
        Self {
            name: "fake".to_string(),
            model: "fake-model".to_string(),
            ready: Readiness {
                ready: true,
                model_id: "fake-model".to_string(),
                reason: String::new(),
                action: String::new(),
            },
            models_list: vec!["fake-model".to_string()],
            answers: sql_answers.into_iter().map(str::to_string).collect(),
            prose_answers: vec![prose.to_string()],
            fail: None,
            fail_at: 0,
            unready_after: 0,
            delay: Duration::ZERO,
            delays: Vec::new(),
            unbounded_delay_at: 0,
            latency_ms: 0,
            command_transport: false,
            streaming: false,
            stream_chunks: Vec::new(),
            state: Mutex::new(FakeState {
                requests: 0,
                sql_requests: Vec::new(),
                prose_requests: Vec::new(),
                last_system: String::new(),
                prompts: Vec::new(),
                budgets: Vec::new(),
                raw_deltas: Vec::new(),
            }),
        }
    }

    pub fn requests(&self) -> usize {
        self.state.lock().unwrap().requests
    }

    pub fn prompt(&self) -> String {
        self.state.lock().unwrap().last_system.clone()
    }

    pub fn prompts(&self) -> Vec<String> {
        self.state.lock().unwrap().prompts.clone()
    }

    pub fn sql_requests(&self) -> Vec<String> {
        self.state.lock().unwrap().sql_requests.clone()
    }

    pub fn prose_requests(&self) -> Vec<String> {
        self.state.lock().unwrap().prose_requests.clone()
    }

    pub fn budgets(&self) -> Vec<Duration> {
        self.state.lock().unwrap().budgets.clone()
    }

    pub fn raw_deltas(&self) -> Vec<String> {
        self.state.lock().unwrap().raw_deltas.clone()
    }
}

impl Provider for FakeProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn command_transport(&self) -> bool {
        self.command_transport
    }

    fn supports_stream(&self) -> bool {
        self.streaming
    }

    fn ready(&self, _timeout: Duration) -> Readiness {
        let calls = self.state.lock().unwrap().requests;
        if self.unready_after > 0 && calls >= self.unready_after {
            return Readiness {
                ready: false,
                model_id: String::new(),
                reason: "synthetic provider unavailable".to_string(),
                action: String::new(),
            };
        }
        let mut r = self.ready.clone();
        if r.ready && r.model_id.is_empty() {
            r.model_id = self.model.clone();
        }
        r
    }

    fn models(&self, _timeout: Duration) -> ModelReport {
        let r = self.ready(Duration::from_secs(1));
        ModelReport {
            ready: r.ready,
            models: if self.models_list.is_empty() {
                vec![self.model.clone()]
            } else {
                self.models_list.clone()
            },
            reason: r.reason,
        }
    }

    fn chat(&self, req: &ChatRequest, timeout: Duration) -> Result<ChatResponse, String> {
        let mut whole = String::new();
        let mut sys = None;
        for m in &req.messages {
            whole.push_str(&m.content);
            whole.push('\n');
            if m.role == ROLE_SYSTEM {
                sys = Some(m.content.clone());
            }
        }
        let is_sql = sys.is_some();
        let (call_num, kind_idx) = {
            let mut st = self.state.lock().unwrap();
            st.requests += 1;
            st.prompts.push(whole.clone());
            st.budgets.push(timeout);
            if let Some(s) = sys {
                st.last_system = s;
                st.sql_requests.push(whole);
                (st.requests, st.sql_requests.len())
            } else {
                st.prose_requests.push(whole);
                (st.requests, st.prose_requests.len())
            }
        };

        let effective_delay =
            if call_num <= self.delays.len() && !self.delays[call_num - 1].is_zero() {
                self.delays[call_num - 1]
            } else {
                self.delay
            };
        if !effective_delay.is_zero() {
            if call_num == self.unbounded_delay_at {
                thread::sleep(effective_delay);
            } else if effective_delay >= timeout {
                thread::sleep(timeout);
                return Err("context deadline exceeded".to_string());
            } else {
                thread::sleep(effective_delay);
            }
        }

        if self.fail_at > 0 && call_num == self.fail_at {
            return Err(self
                .fail
                .clone()
                .unwrap_or_else(|| "interpretation unavailable".to_string()));
        }
        if let Some(ref err) = self.fail
            && self.fail_at == 0
        {
            return Err(err.clone());
        }

        let content = if !self.prose_answers.is_empty() && !is_sql {
            let i = (kind_idx - 1).min(self.prose_answers.len() - 1);
            self.prose_answers[i].clone()
        } else if !self.answers.is_empty() {
            let idx = if self.prose_answers.is_empty() {
                (call_num - 1).min(self.answers.len() - 1)
            } else {
                (kind_idx - 1).min(self.answers.len() - 1)
            };
            self.answers[idx].clone()
        } else {
            String::new()
        };

        Ok(ChatResponse {
            content,
            provider: self.name.clone(),
            model_id: self.model.clone(),
            latency_ms: self.latency_ms,
        })
    }

    fn chat_stream(
        &self,
        req: &ChatRequest,
        timeout: Duration,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ChatResponse, String> {
        let resp = self.chat(req, timeout)?;
        if !self.stream_chunks.is_empty() {
            for ch in &self.stream_chunks {
                self.state.lock().unwrap().raw_deltas.push(ch.clone());
                on_delta(ch);
            }
        } else if !resp.content.is_empty() {
            self.state
                .lock()
                .unwrap()
                .raw_deltas
                .push(resp.content.clone());
            on_delta(&resp.content);
        }
        Ok(resp)
    }
}

pub fn cascade_of(providers: Vec<Arc<dyn Provider>>) -> Cascade {
    Cascade {
        providers,
        timeout: Duration::from_secs(2),
        probe: Duration::from_secs(1),
        ..Default::default()
    }
}

// =========================================================================
// SQLite & Plugin Fixture Seeders (standalone, zero Go needed)
// =========================================================================

pub const THE_FREE_QUESTION: &str = "what decisions were made about the format";
pub const THE_QUESTION_WITH_A_MATCH: &str = "what decisions were made about the long dashes";

pub const USUAL_MEMORIES: &[(&str, &str)] = &[
    (
        "project",
        "the team hates long dashes in the generated text",
    ),
    ("feedback", "layer anchor for the layer constraint"),
    ("project", "third memory for cross-join faithfulness"),
];

pub fn init_sqlite_db(db_path: &Path) {
    if let Some(p) = db_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(SCHEMA_SQL).unwrap();
    conn.execute_batch(SEARCH_SQL).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO search_state (key, value) VALUES ('lexical_index', 'built')",
        [],
    )
    .unwrap();
}

pub fn seed_memory(db_path: &Path, layer: &str, content: &str) {
    let conn = Connection::open(db_path).unwrap();
    conn.execute(
        "INSERT INTO memories (layer, content, origin) VALUES (?1, ?2, 'agent')",
        [layer, content],
    )
    .unwrap();
}

pub fn seeded_service_with(
    lab: &Lab,
    providers: Cascade,
    interpreters: Option<Cascade>,
    explorers: Option<Cascade>,
) -> Service {
    let db = lab.join("roca.db");
    let svc = Service::open(Options {
        core: CoreOptions {
            db_path: db.display().to_string(),
            backup_dir: lab.join("backups").display().to_string(),
            data_dir: lab.path().display().to_string(),
            version: "0.0.0-test".into(),
            commit: "0123456789abcdef".into(),
            ..Default::default()
        },
        providers,
        interpreters: interpreters.unwrap_or_default(),
        explorers: explorers.unwrap_or_default(),
    })
    .unwrap();
    svc.core.init_db().unwrap();
    for (layer, content) in USUAL_MEMORIES {
        seed_memory(&db, layer, content);
    }
    svc
}

pub fn install_query_plugin(plugins_root: &Path, name: &str, semantic: &str, ddl: &str) {
    let dir = plugins_root.join(name);
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("semantic.yaml"), semantic).unwrap();
    let db = dir.join("plugin.db");
    let _ = fs::remove_file(&db);
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(ddl).unwrap();
}

pub fn ensure_roca_ops_plugin(plugins_root: &Path) -> PathBuf {
    let dir = plugins_root.join("roca-ops");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(".roca-plugin.json"),
        r#"{"schema":1,"source":"bundled:roca"}"#,
    )
    .unwrap();
    fs::write(
        dir.join("plugin.json"),
        serde_json::json!({
            "schema": 1,
            "name": "roca-ops",
            "version": "dev",
            "binary": "roca",
            "databases": [{
                "name": "ops",
                "path": "roca-ops.db",
                "alias": "plugin_roca_ops",
                "attachment": "resident",
                "custody": true,
                "retention": "The ops plugin retains operational memory until explicit expiry."
            }],
            "semantic": {
                "databases": [{
                    "database": "ops",
                    "description": "Durable operational memories.",
                    "questions": [
                        "What did agents write or hand off?",
                        "Which operational decisions, questions, reviews, or issues exist?"
                    ],
                    "tables": [
                        {
                            "name": "memories",
                            "description": "Operational memories.",
                            "questions": ["What did agents write or hand off?"],
                            "columns": ["id", "layer", "content", "metadata", "origin", "source_agent", "source_model", "source_surface", "project", "status", "supersedes", "created_at", "expires_at"]
                        },
                        {
                            "name": "memories_fts",
                            "description": "Full-text index over operational memories.",
                            "columns": ["content"]
                        },
                        {
                            "name": "layers",
                            "description": "Operational memory layers.",
                            "columns": ["name", "description", "schema_file", "access_mode", "ingest_allowed", "is_coordination", "search_excluded", "alias_of", "added_by", "deprecated", "lifecycle", "capabilities", "since_version"]
                        }
                    ]
                }]
            },
            "verbs": [
                {"name": "store", "description": "Write an operational memory.", "capability": "store"}
            ],
            "capabilities": [
                {"name": "store", "command": ["store"]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let db_path = dir.join("roca-ops.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS memories (\
            id INTEGER PRIMARY KEY AUTOINCREMENT,\
            layer TEXT NOT NULL,\
            content TEXT NOT NULL,\
            metadata TEXT DEFAULT '{}',\
            origin TEXT DEFAULT 'agent',\
            source_agent TEXT DEFAULT '',\
            source_model TEXT DEFAULT '',\
            source_surface TEXT DEFAULT '',\
            project TEXT DEFAULT '',\
            status TEXT DEFAULT 'active',\
            supersedes INTEGER,\
            created_at TEXT DEFAULT (datetime('now')),\
            expires_at TEXT\
        );\
        CREATE TABLE IF NOT EXISTS layers (\
            name TEXT PRIMARY KEY,\
            description TEXT NOT NULL,\
            schema_file TEXT NOT NULL,\
            access_mode TEXT DEFAULT 'read-write',\
            ingest_allowed INTEGER DEFAULT 1,\
            is_coordination INTEGER DEFAULT 0,\
            search_excluded INTEGER DEFAULT 0,\
            alias_of TEXT,\
            added_by TEXT DEFAULT 'kernel',\
            deprecated INTEGER DEFAULT 0,\
            lifecycle TEXT DEFAULT 'curated',\
            capabilities TEXT DEFAULT '{}',\
            since_version TEXT\
        );\
        CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(\
            content,\
            content='memories',\
            content_rowid='id',\
            tokenize='unicode61 remove_diacritics 2'\
        );\
        CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN \
            INSERT INTO memories_fts(rowid, content) VALUES (new.id, new.content);\
        END;",
    )
    .unwrap();
    db_path
}

pub fn ensure_roca_corpus_plugin(plugins_root: &Path) -> PathBuf {
    let dir = plugins_root.join("roca-corpus");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(".roca-plugin.json"),
        r#"{"schema":1,"source":"bundled:roca"}"#,
    )
    .unwrap();
    fs::write(
        dir.join("plugin.json"),
        serde_json::json!({
            "schema": 1,
            "name": "roca-corpus",
            "version": "dev",
            "binary": "roca",
            "databases": [{
                "name": "corpus",
                "path": "roca-corpus.db",
                "alias": "plugin_roca_corpus",
                "attachment": "resident",
                "custody": true,
                "retention": "The corpus plugin owns retention for its perennial archive."
            }],
            "semantic": {
                "databases": [{
                    "database": "corpus",
                    "description": "Archived conversation corpus.",
                    "questions": ["What conversations exist in the corpus?"],
                    "tables": [
                        {
                            "name": "sessions",
                            "description": "Archived sessions.",
                            "columns": ["session_id", "project", "started_at", "source_agent", "title"]
                        },
                        {
                            "name": "exchanges",
                            "description": "Archived exchanges.",
                            "columns": ["id", "session_id", "exchange_number", "human_text", "agent_text", "human_timestamp", "agent_timestamp"]
                        },
                        {
                            "name": "memories",
                            "description": "Harvested corpus memories.",
                            "columns": ["id", "layer", "content", "origin", "project", "status", "created_at"]
                        },
                        {
                            "name": "exchanges_fts",
                            "description": "Full-text index over exchanges.",
                            "columns": ["human_text", "agent_text"]
                        },
                        {
                            "name": "memories_fts",
                            "description": "Full-text index over corpus memories.",
                            "columns": ["content"]
                        }
                    ]
                }]
            },
            "verbs": [
                {"name": "ingest", "description": "Import conversations into the corpus.", "capability": "ingest"}
            ],
            "capabilities": [
                {"name": "ingest", "command": ["ingest"]}
            ]
        })
        .to_string(),
    )
    .unwrap();
    let db_path = dir.join("roca-corpus.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS sessions (\
            session_id TEXT PRIMARY KEY,\
            project TEXT DEFAULT '',\
            started_at TEXT DEFAULT '',\
            source_agent TEXT DEFAULT '',\
            title TEXT DEFAULT ''\
        );\
        CREATE TABLE IF NOT EXISTS exchanges (\
            id INTEGER PRIMARY KEY AUTOINCREMENT,\
            session_id TEXT,\
            exchange_number INTEGER,\
            human_text TEXT,\
            agent_text TEXT,\
            human_timestamp TEXT,\
            agent_timestamp TEXT\
        );\
        CREATE TABLE IF NOT EXISTS memories (\
            id INTEGER PRIMARY KEY AUTOINCREMENT,\
            layer TEXT NOT NULL,\
            content TEXT NOT NULL,\
            origin TEXT DEFAULT 'agent',\
            project TEXT DEFAULT '',\
            status TEXT DEFAULT 'active',\
            created_at TEXT DEFAULT (datetime('now'))\
        );\
        CREATE VIRTUAL TABLE IF NOT EXISTS exchanges_fts USING fts5(\
            human_text, agent_text,\
            content='exchanges', content_rowid='id',\
            tokenize='unicode61 remove_diacritics 2'\
        );\
        CREATE VIRTUAL TABLE IF NOT EXISTS memories_fts USING fts5(\
            content,\
            content='memories', content_rowid='id',\
            tokenize='unicode61 remove_diacritics 2'\
        );\
        CREATE TRIGGER IF NOT EXISTS exchanges_ai AFTER INSERT ON exchanges BEGIN \
            INSERT INTO exchanges_fts(rowid, human_text, agent_text) VALUES (new.id, new.human_text, new.agent_text);\
        END;\
        CREATE TRIGGER IF NOT EXISTS memories_ai AFTER INSERT ON memories BEGIN \
            INSERT INTO memories_fts(rowid, content) VALUES (new.id, new.content);\
        END;",
    )
    .unwrap();
    db_path
}

pub struct BinResult {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

pub fn run_playground_bin(
    args: &[&str],
    home: &Path,
    path_env: &str,
    extra_env: &[(&str, &str)],
) -> BinResult {
    let mut cmd = Command::new(playground_bin());
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", path_env)
        .env("TMPDIR", std::env::temp_dir());
    #[cfg(windows)]
    for k in ["SystemRoot", "COMSPEC", "TEMP", "TMP"] {
        if let Ok(v) = std::env::var(k) {
            cmd.env(k, v);
        }
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn roca-playground binary");
    BinResult {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

pub fn attempt_names(attempts: &[Attempt]) -> Vec<&str> {
    attempts.iter().map(|a| a.name.as_str()).collect()
}
