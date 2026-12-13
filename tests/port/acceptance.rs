//! Standalone Rust port of `test/acceptance/provider_acceptance_test.go`
//! (`TestProviderAcceptanceSuite`), executing all 26 scenarios from
//! `features/provider/{config,credentials,plugins,query,selection}.feature`
//! against the compiled standalone Rust `roca-playground` binary and library
//! with zero Go dependency.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rusqlite::Connection;
use serde_json::{Value as JsonValue, json};

use crate::pg::cli::diagnosis::render_doctor;
use crate::pg::cli::helpers::reconciliation_context_for;
use crate::pg::core::config::{ConfigFile, Paths, ResolveInput};
use crate::pg::core::db::{CoreOptions, CoreService, ExecRequest};
use crate::pg::reconcile;
use crate::support::{
    BinResult, FakeHttpServer, Lab, ensure_roca_corpus_plugin, ensure_roca_ops_plugin,
    init_sqlite_db, run_playground_bin, seed_memory,
};

const DEAD_ENDPOINT: &str = "http://127.0.0.1:1";

struct World {
    lab: Lab,
    home: PathBuf,
    bin_dir: PathBuf,
    extra_env: Vec<(String, String)>,
    plugins_enabled: bool,
    servers: Vec<FakeHttpServer>,
}

impl World {
    fn new(tag: &str) -> Self {
        let lab = Lab::new(tag);
        let home = lab.join("home");
        let bin_dir = lab.join("bin");
        fs::create_dir_all(home.join(".roca")).unwrap();
        fs::create_dir_all(&bin_dir).unwrap();
        let w = Self {
            lab,
            home,
            bin_dir,
            extra_env: Vec::new(),
            plugins_enabled: false,
            servers: Vec::new(),
        };
        w.write_config("[models]\norder = []\n");
        let plugins = w.home.join(".roca").join("plugins");
        ensure_roca_corpus_plugin(&plugins);
        ensure_roca_ops_plugin(&plugins);
        init_sqlite_db(&w.db_path());
        w
    }

    fn db_path(&self) -> PathBuf {
        self.home.join(".roca").join("roca.db")
    }

    fn config_path(&self) -> PathBuf {
        self.home.join(".roca").join("config.toml")
    }

    fn write_config(&self, body: &str) {
        let final_body = if self.plugins_enabled && !body.contains("[features]") {
            format!("{body}\n[features]\nplugins = true\n")
        } else {
            body.to_string()
        };
        if let Some(p) = self.config_path().parent() {
            fs::create_dir_all(p).unwrap();
        }
        fs::write(self.config_path(), final_body).unwrap();
    }

    fn remove_config(&mut self) {
        self.set_env("ROCA_OLLAMA_BASE_URL", DEAD_ENDPOINT);
        self.set_env("ROCA_CODEX_BASE_URL", DEAD_ENDPOINT);
        let _ = fs::remove_file(self.config_path());
    }

    fn set_env(&mut self, k: &str, v: &str) {
        self.extra_env.retain(|(ek, _)| ek != k);
        self.extra_env.push((k.to_string(), v.to_string()));
    }

    fn write_fake_cli(&self, name: &str, unix_body: &str, win_body: &str) -> PathBuf {
        #[cfg(unix)]
        {
            let _ = win_body;
            self.lab
                .write_exec(format!("bin/{name}"), &format!("#!/bin/sh\n{unix_body}\n"))
        }
        #[cfg(not(unix))]
        {
            let _ = unix_body;
            self.lab.write(format!("bin/{name}.cmd"), win_body)
        }
    }

    fn install_synthetic_plugin(&mut self, name: &str) {
        self.plugins_enabled = true;
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("testdata")
            .join("plugin-standard")
            .join(name);
        let dst = self.home.join(".roca").join("plugins").join(name);
        fs::create_dir_all(&dst).unwrap();
        let semantic = fs::read_to_string(src.join("semantic.yaml")).unwrap();
        fs::write(dst.join("semantic.yaml"), semantic).unwrap();
        let ddl = fs::read_to_string(src.join("schema.sql")).unwrap();
        let conn = Connection::open(dst.join("plugin.db")).unwrap();
        conn.execute_batch(&ddl).unwrap();
    }

    fn add_memory(&self, content: &str) {
        seed_memory(&self.db_path(), "project", content);
    }

    fn configure_providers(
        &mut self,
        specs: &[(&str, &str, bool)],
        model_sql: &str,
        extra_models_keys: &str,
    ) {
        let mut body = String::from("[models]\norder = [");
        for (i, (name, _, _)) in specs.iter().enumerate() {
            if i > 0 {
                body.push_str(", ");
            }
            body.push_str(&format!("{name:?}"));
        }
        body.push_str("]\ntimeout_ms = 250\nprobe_ms = 100\n");
        body.push_str(extra_models_keys);

        for &(name, model, ready) in specs {
            let base_url = if ready {
                let srv = FakeHttpServer::ollama(vec![model.to_string()], model_sql.to_string());
                let u = srv.url.clone();
                self.servers.push(srv);
                u
            } else {
                DEAD_ENDPOINT.to_string()
            };
            body.push_str(&format!("\n[models.{name}]\nmodel = {model:?}\n"));
            if name == "ollama" {
                body.push_str(&format!("base_url = {base_url:?}\n"));
            }
        }
        self.write_config(&body);
    }

    fn run(&self, args: &[&str]) -> BinResult {
        let env_refs: Vec<(&str, &str)> = self
            .extra_env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        run_playground_bin(
            args,
            &self.home,
            &self.bin_dir.display().to_string(),
            &env_refs,
        )
    }

    fn run_probe_json(&self) -> (BinResult, JsonValue) {
        let res = self.run(&["probe"]);
        let doc: JsonValue =
            serde_json::from_str(&res.stdout).expect("probe must return valid JSON");
        (res, doc)
    }

    fn open_core(&self) -> CoreService {
        let cfg = ConfigFile::load(&self.config_path().display().to_string()).unwrap();
        CoreService::open(CoreOptions {
            db_path: self.db_path().display().to_string(),
            backup_dir: self
                .home
                .join(".roca")
                .join("backups")
                .display()
                .to_string(),
            config_path: self.config_path().display().to_string(),
            config_exists: cfg.exists,
            plugin_dir: self
                .home
                .join(".roca")
                .join("plugins")
                .display()
                .to_string(),
            data_dir: self.home.join(".roca").display().to_string(),
            plugins_enabled: cfg.features.plugins,
            roca_ops_enabled: cfg.features.roca_ops,
            corpus_enabled: true,
            ..Default::default()
        })
        .unwrap()
    }

    fn memory_count(&self) -> i64 {
        let conn = Connection::open(self.db_path()).unwrap();
        conn.query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
            .unwrap()
    }

    fn write_legacy_config(&self, kind: &str) -> (String, String, PathBuf) {
        let (legacy_provider, table, cred_file, budgets) = match kind {
            "OAuth" => (
                "codex",
                "[models.codex]\nbase_url = \"https://synthetic.invalid/backend-api/codex\"\nmodel = \"gpt-legacy\"\n",
                "codex.json",
                "timeout_ms = 250\nprobe_ms = 100\n",
            ),
            "stale credential" => (
                "codex",
                "[models.codex]\nmodel = \"gpt-legacy\"\n",
                "codex.json",
                "timeout_ms = 5000\nprobe_ms = 5000\n",
            ),
            _ => (
                "xai",
                "[models.xai]\nbase_url = \"https://example.invalid/v1\"\napi_key = \"legacy-acceptance-secret\"\nmodel = \"grok-legacy\"\n",
                "xai.key",
                "timeout_ms = 250\nprobe_ms = 100\n",
            ),
        };
        let cred_dir = self.home.join(".roca").join("credentials");
        fs::create_dir_all(&cred_dir).unwrap();
        let cred_path = cred_dir.join(cred_file);
        fs::write(&cred_path, "legacy-acceptance-secret").unwrap();
        let body = format!(
            "# operator note\n[models]\norder = [{legacy_provider:?}, \"ollama\"]\n{budgets}\n{table}\n[models.ollama]\nbase_url = {DEAD_ENDPOINT:?}\nmodel = \"local-acceptance\"\n"
        );
        self.write_config(&body);
        (legacy_provider.to_string(), body, cred_path)
    }

    fn run_migration_interactive(&self, accept: bool) {
        let paths = Paths::resolve(ResolveInput {
            home: self.home.display().to_string(),
            ..Default::default()
        })
        .unwrap();
        let mut ctx = reconciliation_context_for("0.1.1-test", &paths).unwrap();
        ctx.retired_credential_paths.insert(
            "xai".to_string(),
            self.home
                .join(".roca")
                .join("credentials")
                .join("xai.key")
                .display()
                .to_string(),
        );
        let bin = self.bin_dir.clone();
        ctx.look_path = Some(Arc::new(move |name: &str| {
            let p = bin.join(name);
            if p.is_file() {
                return Ok(p.display().to_string());
            }
            #[cfg(windows)]
            {
                let cmd = bin.join(format!("{name}.cmd"));
                if cmd.is_file() {
                    return Ok(cmd.display().to_string());
                }
            }
            Err("not found".into())
        }));
        let answer = if accept { b"y\nn\n" } else { b"n\nn\n" };
        let mut input = Cursor::new(answer.to_vec());
        let mut out = Vec::new();
        reconcile::run(
            &ctx,
            &reconcile::registry(),
            reconcile::RunOptions {
                interactive: true,
                list_all: false,
                input: &mut input,
                output: &mut out,
            },
        )
        .unwrap();
    }
}

fn provider_order_of(doc: &JsonValue) -> String {
    doc["providers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["provider"].as_str().unwrap())
        .collect::<Vec<_>>()
        .join(", ")
}

// =========================================================================
// Feature: Provider configuration (4 scenarios)
// =========================================================================

fn feature_config() {
    // 1. The provider order in config decides who is asked first
    {
        let mut w = World::new("acc-cfg-1");
        w.write_fake_cli("codex", "printf '%s' 'SELECT 1'", "@echo SELECT 1\r\n");
        w.configure_providers(
            &[
                ("ollama", "local-acceptance", false),
                ("codex", "frontier-contract", false),
            ],
            "",
            "",
        );
        let (res, doc) = w.run_probe_json();
        assert_eq!(res.code, 0, "stderr={}", res.stderr);
        assert_eq!(provider_order_of(&doc), "ollama, codex");
    }

    // 2. An unknown config key warns by its own name and is ignored
    {
        let mut w = World::new("acc-cfg-2");
        w.configure_providers(
            &[("ollama", "local-acceptance", false)],
            "",
            "experimental_retries = 7\n",
        );
        let (res, doc) = w.run_probe_json();
        assert_eq!(res.code, 0, "stderr={}", res.stderr);
        let warnings = doc["warnings"].as_array().unwrap();
        assert!(
            warnings.iter().any(|x| x
                .as_str()
                .unwrap_or("")
                .contains("models.experimental_retries")),
            "{warnings:?}"
        );
        assert_eq!(provider_order_of(&doc), "ollama");
    }

    // 3. A missing config file means defaults, not a failure
    {
        let mut w = World::new("acc-cfg-3");
        w.remove_config();
        let (res, doc) = w.run_probe_json();
        assert_eq!(res.code, 0, "stderr={}", res.stderr);
        assert!(!w.config_path().exists());
        assert_eq!(provider_order_of(&doc), "ollama");
    }

    // 4. A detected agent CLI becomes the zero-login factory default
    {
        let mut w = World::new("acc-cfg-4");
        w.write_fake_cli("codex", "printf '%s' 'SELECT 1'", "@echo SELECT 1\r\n");
        w.remove_config();
        let (res, doc) = w.run_probe_json();
        assert_eq!(res.code, 0, "stderr={}", res.stderr);
        assert_eq!(provider_order_of(&doc), "codex, ollama");
        assert_eq!(doc["titular_provider"].as_str(), Some("codex"));
    }
}

// =========================================================================
// Feature: Legacy provider authentication migration (9 scenarios)
// =========================================================================

fn feature_credentials() {
    // 1. A pre-existing API-key provider config degrades honestly without crashing
    {
        let w = World::new("acc-cred-1");
        let (legacy, _, _) = w.write_legacy_config("API key");
        let res = w.run(&["playground", "a question requiring a model", "--json"]);
        assert_eq!(res.code, 1, "stdout={} stderr={}", res.stdout, res.stderr);
        let all = format!("{}{}", res.stdout, res.stderr).to_lowercase();
        for want in [legacy.as_str(), "ignored", "no model"] {
            assert!(all.contains(want), "missing {want:?} in {all}");
        }
        assert!(!all.contains("panic:"));
    }

    // 2. A pre-existing OAuth provider config degrades honestly without crashing
    {
        let w = World::new("acc-cred-2");
        let (legacy, _, _) = w.write_legacy_config("OAuth");
        w.write_fake_cli("codex", "printf '%s' 'SELECT 1'", "@echo SELECT 1\r\n");
        let res = w.run(&["playground", "a question requiring a model", "--json"]);
        assert_eq!(res.code, 1, "stdout={} stderr={}", res.stdout, res.stderr);
        let all = format!("{}{}", res.stdout, res.stderr).to_lowercase();
        for want in [legacy.as_str(), "ignored", "no model"] {
            assert!(all.contains(want), "missing {want:?} in {all}");
        }
        assert!(!all.contains("panic:"));
    }

    // 3. A stale credential file alone never disables a detected local CLI
    {
        let w = World::new("acc-cred-3");
        let (legacy, _, _) = w.write_legacy_config("stale credential");
        w.write_fake_cli("codex", "printf '%s' 'SELECT 1'", "@echo SELECT 1\r\n");
        let (res, doc) = w.run_probe_json();
        assert_eq!(res.code, 0, "stderr={}", res.stderr);
        let providers = doc["providers"].as_array().unwrap();
        let entry = providers
            .iter()
            .find(|p| p["provider"].as_str() == Some(legacy.as_str()))
            .expect("legacy provider must remain in cascade");
        assert_eq!(entry["ready"].as_bool(), Some(true), "{entry}");

        let caps = w.run(&["capabilities"]);
        assert_eq!(caps.code, 0, "stderr={}", caps.stderr);
        let proposals: Vec<JsonValue> = serde_json::from_str(&caps.stdout).unwrap();
        let about: Vec<String> = proposals
            .iter()
            .filter_map(|p| p["Proposal"]["Alert"].as_str().map(str::to_string))
            .filter(|a| a.contains(&legacy))
            .collect();
        assert_eq!(about.len(), 1, "{about:?}");
        assert!(
            about[0].contains(&format!(
                "Retired provider credential file detected for {legacy}"
            )),
            "{about:?}"
        );
    }

    // 4 & 5: API-key proposal accept and decline
    // 6 & 7: OAuth proposal accept and decline
    for (kind, accept) in [
        ("API key", true),
        ("API key", false),
        ("OAuth", true),
        ("OAuth", false),
    ] {
        let w = World::new("acc-cred-mig");
        let (legacy, before, cred_path) = w.write_legacy_config(kind);
        w.write_fake_cli("codex", "printf '%s' 'SELECT 1'", "@echo SELECT 1\r\n");
        w.run_migration_interactive(accept);
        let after = fs::read_to_string(w.config_path()).unwrap();
        if accept {
            assert!(after.contains("# operator note"), "{after}");
            assert!(after.contains(r#"order = ["codex"#), "{after}");
            for retired in [
                "legacy-acceptance-secret",
                r#"base_url = "https://synthetic.invalid"#,
                "[models.xai]",
            ] {
                assert!(
                    !after.contains(retired),
                    "retired {retired:?} survived:\n{after}"
                );
            }
            assert!(!cred_path.exists(), "credential survived");
            if legacy != "codex" {
                let bak =
                    fs::read_to_string(format!("{}.roca.bak", w.config_path().display())).unwrap();
                assert!(!bak.contains("legacy-acceptance-secret"));
            }
        } else {
            assert_eq!(after, before);
            assert!(cred_path.exists());
        }
    }

    // 8. Model check and Doctor explain the external authentication boundary
    {
        let w = World::new("acc-cred-help");
        let check_help = w.run(&["model", "check", "--help"]);
        assert_eq!(check_help.code, 0);
        let mut doctor_out = Vec::new();
        render_doctor(&mut doctor_out, false, &Default::default());
        let combined = format!(
            "{}\n{}",
            check_help.stdout.to_lowercase(),
            String::from_utf8(doctor_out).unwrap().to_lowercase()
        );
        assert!(combined.contains("through their own cli"), "{combined}");
        assert!(
            combined.matches("stores no secrets").count() >= 2,
            "{combined}"
        );
        for retired in ["api key", "oauth", "credentials directory", "roca logout"] {
            assert!(
                !combined.contains(retired),
                "retired {retired:?} in {combined}"
            );
        }
    }

    // 9. Claude model check only verifies the existing local session
    #[cfg(unix)]
    {
        let w = World::new("acc-cred-claude");
        w.write_fake_cli("claude", r#"printf '%s' '{"result":"SELECT 1"}'"#, "");
        let res = w.run(&["model", "check", "claude"]);
        assert_eq!(res.code, 0, "stdout={} stderr={}", res.stdout, res.stderr);
        let all = format!("{}{}", res.stdout, res.stderr).to_lowercase();
        assert!(all.contains("configuration was not changed"), "{all}");
        assert!(all.contains("stores no secrets"), "{all}");
        assert!(!w.home.join(".roca").join("credentials").exists());
    }
}

// =========================================================================
// Feature: Querying isolated plugin databases (2 scenarios)
// =========================================================================

fn feature_plugins() {
    // 1. A valid plugin joins the default whole-federation answer
    {
        let mut w = World::new("acc-pl-1");
        w.install_synthetic_plugin("well-formed");
        w.configure_providers(
            &[("ollama", "plugin-acceptance", true)],
            "SELECT 1 AS answer LIMIT 1",
            "",
        );
        let res = w.run(&["playground", "Which receipts were recorded?", "--json"]);
        assert_eq!(res.code, 0, "stdout={} stderr={}", res.stdout, res.stderr);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        let dbs: Vec<&str> = doc["databases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(
            dbs.join(", "),
            "core, plugin:roca-corpus, plugin:well-formed"
        );
    }

    // 2. A lying semantic layer degrades with a warning instead of becoming queryable
    {
        let mut w = World::new("acc-pl-2");
        w.install_synthetic_plugin("lying");
        w.add_memory("synthetic core fallback");
        w.configure_providers(
            &[("ollama", "plugin-acceptance", true)],
            "SELECT 1 AS answer LIMIT 1",
            "",
        );
        let res = w.run(&[
            "playground",
            "Which synthetic invoices are outstanding?",
            "--json",
        ]);
        assert_eq!(res.code, 0, "stdout={} stderr={}", res.stdout, res.stderr);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        let dbs: Vec<&str> = doc["databases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(dbs.join(", "), "core, plugin:roca-corpus");
        let warnings = doc["warnings"].as_array().unwrap();
        assert!(
            warnings.iter().any(|x| {
                let s = x.as_str().unwrap_or("");
                s.contains("lying") && s.contains("outstanding_cents")
            }),
            "{warnings:?}"
        );
    }
}

// =========================================================================
// Feature: Honest queries without a model (8 scenarios)
// =========================================================================

fn feature_query() {
    // 1. A question with no model still answers rows via literal search, exit 1
    {
        let mut w = World::new("acc-q-1");
        w.add_memory("provider acceptance sentinel");
        w.configure_providers(
            &[
                ("codex", "frontier-acceptance", false),
                ("ollama", "local-acceptance", false),
            ],
            "",
            "",
        );
        let res = w.run(&["playground", "provider acceptance sentinel", "--json"]);
        assert_eq!(res.code, 1, "stdout={} stderr={}", res.stdout, res.stderr);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        assert_eq!(doc["path"], "keyword");
        assert_eq!(doc["retried"], true);
        let rows = doc["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(
            rows[0]["text"]
                .as_str()
                .unwrap()
                .contains("provider acceptance sentinel")
        );
    }

    // 2. Only SELECT ever reaches the database; the gate blocks everything else
    {
        let w = World::new("acc-q-2");
        w.add_memory("provider acceptance sentinel");
        let core = w.open_core();
        let ok = core.exec(&ExecRequest {
            sql: "SELECT COUNT(*) FROM main.memories".into(),
            ..Default::default()
        });
        assert!(ok.is_ok(), "{ok:?}");
        let blocked = core.exec(&ExecRequest {
            sql: "DELETE FROM memories".into(),
            ..Default::default()
        });
        let err = blocked.expect_err("DELETE must be blocked");
        assert!(err.contains("Only SELECT"), "{err}");
        assert_eq!(w.memory_count(), 1);
    }

    // 3. A SELECT without LIMIT comes back with one
    {
        let w = World::new("acc-q-3");
        w.add_memory("provider acceptance sentinel");
        let core = w.open_core();
        let res = core
            .exec(&ExecRequest {
                sql: "SELECT id FROM main.memories".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(res.sql.contains("LIMIT 1000"), "{}", res.sql);
    }

    // 4. --sql-only prints the SQL and touches nothing
    {
        let mut w = World::new("acc-q-4");
        w.add_memory("provider acceptance sentinel");
        w.configure_providers(
            &[
                ("codex", "frontier-acceptance", false),
                ("ollama", "local-acceptance", false),
            ],
            "",
            "",
        );
        let res = w.run(&[
            "playground",
            "provider acceptance sentinel",
            "--sql-only",
            "--json",
        ]);
        assert_eq!(res.code, 1);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        assert!(
            doc["sql"]
                .as_str()
                .unwrap()
                .trim()
                .to_uppercase()
                .starts_with("SELECT")
        );
        assert_eq!(doc["row_count"], 0);
        assert!(doc.get("rows").is_none() || doc["rows"].as_array().unwrap().is_empty());
        assert!(doc.get("match").is_none());
        assert_eq!(w.memory_count(), 1);
    }

    // 5. Zero rows is an honest zero, with the rescue tried first
    {
        let mut w = World::new("acc-q-5");
        w.add_memory("provider acceptance sentinel");
        w.configure_providers(
            &[
                ("codex", "frontier-acceptance", false),
                ("ollama", "local-acceptance", false),
            ],
            "",
            "",
        );
        let res = w.run(&["playground", "words absent from every memory", "--json"]);
        assert_eq!(res.code, 1);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        assert_eq!(doc["row_count"], 0);
        assert_eq!(doc["match"], "empty");
        assert!(
            doc["message"]
                .as_str()
                .unwrap()
                .contains("falling back to literal term search")
        );
    }

    // 6. Model SQL passes the gate, executes, and returns its rows
    {
        let mut w = World::new("acc-q-6");
        w.add_memory("provider acceptance sentinel");
        w.configure_providers(
            &[("ollama", "gate-acceptance", true)],
            "SELECT id, content AS text FROM memories ORDER BY id LIMIT 1",
            "",
        );
        let res = w.run(&["playground", "provider acceptance sentinel", "--json"]);
        assert_eq!(res.code, 0, "stdout={} stderr={}", res.stdout, res.stderr);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        assert_eq!(doc["path"], "model");
        assert!(!doc["sql"].as_str().unwrap().trim().is_empty());
        assert_eq!(doc["row_count"], 1);
        assert!(
            doc["rows"][0]["text"]
                .as_str()
                .unwrap()
                .contains("provider acceptance sentinel")
        );
    }

    // 7. A provider backed by a local binary answers the query
    #[cfg(unix)]
    {
        let mut w = World::new("acc-q-7");
        w.add_memory("provider acceptance sentinel");
        let sql = "SELECT id, content AS text FROM memories ORDER BY id LIMIT 1";
        let bin = w.write_fake_cli(
            "local-provider",
            r#"printf '%s' "$FAKE_PROVIDER_RESULT""#,
            "",
        );
        w.set_env("FAKE_PROVIDER_RESULT", sql);
        w.write_config(&format!(
            "[models]\norder = [\"local-binary\"]\n\n[models.local-binary]\ncommand = [{:?}]\nmodel = \"binary-acceptance\"\ntimeout_seconds = 2\n",
            bin.display().to_string()
        ));
        let res = w.run(&["playground", "provider acceptance sentinel", "--json"]);
        assert_eq!(res.code, 0, "stdout={} stderr={}", res.stdout, res.stderr);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        assert_eq!(doc["path"], "model");
        assert_eq!(doc["row_count"], 1);
        assert!(
            doc["rows"][0]["text"]
                .as_str()
                .unwrap()
                .contains("provider acceptance sentinel")
        );
    }

    // 8. Model SQL rejected by the gate never executes
    {
        let mut w = World::new("acc-q-8");
        w.add_memory("provider acceptance sentinel");
        w.configure_providers(
            &[("ollama", "gate-acceptance", true)],
            "DELETE FROM memories",
            "",
        );
        let res = w.run(&["playground", "gate rejection absent terms", "--json"]);
        assert_eq!(res.code, 1);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        assert_eq!(doc["degraded"], "invalid_sql");
        assert_eq!(doc["row_count"], 0);
        assert_eq!(doc["match"], "empty");
        assert_eq!(w.memory_count(), 1);
    }
}

// =========================================================================
// Feature: Provider selection (3 scenarios)
// =========================================================================

fn feature_selection() {
    // 1. Doctor names which model is going to answer, and why
    {
        let mut w = World::new("acc-sel-1");
        w.configure_providers(
            &[
                ("codex", "frontier-acceptance", false),
                ("ollama", "local-acceptance", true),
            ],
            "",
            "",
        );
        let (res, doc) = w.run_probe_json();
        assert_eq!(res.code, 0);
        let providers = doc["providers"].as_array().unwrap();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0]["provider"], "codex");
        assert_eq!(providers[0]["ready"], false);
        assert!(!providers[0]["reason"].as_str().unwrap_or("").is_empty());
        assert_eq!(providers[1]["provider"], "ollama");
        assert_eq!(providers[1]["model"], "local-acceptance");
        assert_eq!(providers[1]["ready"], true);
        assert_eq!(doc["titular_provider"], "ollama");
    }

    // 2. An unavailable frontier falls to the local floor, and says so
    {
        let mut w = World::new("acc-sel-2");
        w.configure_providers(
            &[
                ("codex", "frontier-acceptance", false),
                ("ollama", "local-acceptance", true),
            ],
            "",
            "",
        );
        let (res, doc) = w.run_probe_json();
        assert_eq!(res.code, 0);
        assert_eq!(doc["titular_provider"], "ollama");
        let providers = doc["providers"].as_array().unwrap();
        assert_eq!(providers[0]["provider"], "codex");
        assert_eq!(providers[0]["ready"], false);
        assert_eq!(providers[1]["provider"], "ollama");
        assert_eq!(providers[1]["ready"], true);
    }

    // 3. With no provider at all, the failure names everything tried
    {
        let mut w = World::new("acc-sel-3");
        w.configure_providers(
            &[
                ("codex", "frontier-acceptance", false),
                ("ollama", "local-acceptance", false),
            ],
            "",
            "",
        );
        let res = w.run(&["playground", "a question with no matching memory", "--json"]);
        assert_eq!(res.code, 1);
        let doc: JsonValue = serde_json::from_str(&res.stdout).unwrap();
        let providers = doc["providers"].as_array().unwrap();
        assert!(providers.len() >= 2);
        assert_eq!(providers[0]["provider"], "codex");
        assert_eq!(providers[1]["provider"], "ollama");
        for p in providers {
            assert_eq!(p["ready"], false);
            assert!(!p["reason"].as_str().unwrap_or("").is_empty());
        }
    }
}

#[test]
fn TestProviderAcceptanceSuite() {
    feature_config();
    feature_credentials();
    feature_plugins();
    feature_query();
    feature_selection();
    let _ = json!({});
}
