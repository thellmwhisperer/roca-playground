//! Standalone Rust ports of all 51 Go tests in `internal/cli/*_test.go`.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map as JsonMap, Value as JsonValue, json};

use crate::pg::cli::commands::{answer_query, answer_query_with_hooks};
use crate::pg::cli::diagnosis::{render_bootstrap, render_doctor};
use crate::pg::cli::model_validation::{
    ModelCatalogue, ModelValidationBackend, canonical_model_ids, read_arrow_model_choice,
};
use crate::pg::cli::models::write_init_model_choice;
use crate::pg::cli::render::{QueryAnswer, axi_query, interpretation_fallback, print_json, render};
use crate::pg::cli::spinner::{ProseStreamWriter, str_width, wants_live_interpretation};
use crate::pg::cli::{Build, CliHooks, EXIT_ERROR, build_providers, execute, resolve_paths};
use crate::pg::core::axi::row_output;
use crate::pg::core::config::{ConfigFile, Paths, set_provider_model};
use crate::pg::provider::{Cascade, Provider, Readiness};
use crate::pg::service::{
    CoreOptions, DEGRADED_UNAVAILABLE, DoctorProvider, DoctorReport, InitModel, MATCH_EMPTY,
    MATCH_FOUND, Options, PATH_KEYWORD, PATH_LLM, QueryPhase, QueryRequest, QueryResult, Service,
    is_degraded_failure,
};
use crate::support::{
    EnvGuard, FakeProvider, Lab, ensure_roca_corpus_plugin, ensure_roca_ops_plugin,
};

struct TestModelBackend;

impl ModelValidationBackend for TestModelBackend {
    fn catalogue(&self, _name: &str, current: &str) -> Result<ModelCatalogue, String> {
        let mut models: Vec<String> = vec![
            "claude-test",
            "deepseek-chat",
            "gpt-5.6-luna",
            "gpt-5.6-sol",
            "grok-4",
            "grok-chosen",
            "internal-7b",
            "qwen3.5:4b",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        if !current.is_empty() && !models.iter().any(|m| m == current) {
            models.push(current.to_string());
        }
        Ok(ModelCatalogue {
            ids: canonical_model_ids(&models),
        })
    }

    fn probe(&self, _name: &str, _model: &str) -> Result<(), String> {
        Ok(())
    }
}

struct FakePickerBackend {
    models: Vec<String>,
    probe_err: Option<String>,
    probes: Mutex<Vec<(String, String)>>,
}

impl FakePickerBackend {
    fn new(models: &[&str], probe_err: Option<&str>) -> Self {
        Self {
            models: models.iter().map(|s| s.to_string()).collect(),
            probe_err: probe_err.map(str::to_string),
            probes: Mutex::new(Vec::new()),
        }
    }

    fn probes(&self) -> Vec<(String, String)> {
        self.probes.lock().unwrap().clone()
    }
}

impl ModelValidationBackend for FakePickerBackend {
    fn catalogue(&self, _name: &str, _current: &str) -> Result<ModelCatalogue, String> {
        Ok(ModelCatalogue {
            ids: canonical_model_ids(&self.models),
        })
    }

    fn probe(&self, name: &str, model: &str) -> Result<(), String> {
        self.probes
            .lock()
            .unwrap()
            .push((name.to_string(), model.to_string()));
        match &self.probe_err {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }
}

fn isolated_login_home(lab: &Lab, env: &mut EnvGuard) -> PathBuf {
    let home = lab.join("home");
    let bin = lab.join("bin");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    lab.write_exec("bin/codex", "fixture");
    env.set("HOME", &home.display().to_string());
    env.set("USERPROFILE", &home.display().to_string());
    env.set("PATH", &bin.display().to_string());
    env.clear_roca_vars();
    home
}

fn model_config_path(home: &Path) -> PathBuf {
    home.join(".roca").join("config.toml")
}

fn write_config(home: &Path, body: &str) -> PathBuf {
    let path = model_config_path(home);
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(&path, body).unwrap();
    path
}

fn write_command_provider_config(lab: &Lab, home: &Path, name: &str, model: &str, available: bool) {
    #[cfg(unix)]
    {
        let command = format!("{name}-agent");
        if available {
            lab.write_exec(
                format!("bin/{command}"),
                "#!/bin/sh\nprintf 'SELECT 1\\n'\n",
            );
        }
        write_config(
            home,
            &format!(
                "[models]\norder = [{name:?}]\n\n[models.{name}]\ncommand = [{command:?}, \"{{prompt}}\"]\nmodel = {model:?}\n"
            ),
        );
    }
    #[cfg(not(unix))]
    {
        let command = if available {
            let cmd = format!("{name}-agent.cmd");
            lab.write(format!("bin/{cmd}"), "@echo SELECT 1\r\n");
            cmd
        } else {
            format!("{name}-agent")
        };
        write_config(
            home,
            &format!(
                "[models]\norder = [{name:?}]\n\n[models.{name}]\ncommand = [{command:?}, \"{{prompt}}\"]\nmodel = {model:?}\n"
            ),
        );
    }
}

fn init_provider_fixture(home: &Path) {
    let plugins = home.join(".roca").join("plugins");
    ensure_roca_corpus_plugin(&plugins);
    ensure_roca_ops_plugin(&plugins);
    let svc = Service::open(Options {
        core: CoreOptions {
            db_path: home.join(".roca").join("roca.db").display().to_string(),
            backup_dir: home.join(".roca").join("backups").display().to_string(),
            data_dir: home.join(".roca").display().to_string(),
            plugin_dir: plugins.display().to_string(),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    svc.core.init_db().unwrap();
}

fn run_root_err_with(
    build: Build,
    args: &[&str],
    hooks: CliHooks<'_>,
) -> (String, String, i32, Result<(), String>) {
    let args_vec: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    let mut input = Cursor::new(Vec::<u8>::new());
    let mut out = Vec::new();
    let mut err_out = Vec::new();
    let (code, res) = execute(build, &args_vec, &mut input, &mut out, &mut err_out, hooks);
    (
        String::from_utf8_lossy(&out).into_owned(),
        String::from_utf8_lossy(&err_out).into_owned(),
        code,
        res,
    )
}

fn run_root_err(build: Build, args: &[&str]) -> (String, Result<(), String>) {
    let backend = TestModelBackend;
    let picker = Box::new(
        |_r: &mut dyn std::io::Read,
         _w: &mut dyn std::io::Write,
         models: &[String],
         current: &str| {
            if models.iter().any(|m| m == current) {
                Ok(current.to_string())
            } else {
                Ok(models[0].clone())
            }
        },
    );
    let (out, _err, _code, res) = run_root_err_with(
        build,
        args,
        CliHooks {
            model_backend: Some(&backend),
            model_picker: Some(picker),
            ..Default::default()
        },
    );
    (out, res)
}

fn run_root(build: Build, args: &[&str]) -> String {
    let (out, res) = run_root_err(build, args);
    assert!(res.is_ok(), "roca {args:?} failed: {res:?}\n{out}");
    out.trim().to_string()
}

fn must_json(out: &str) -> JsonMap<String, JsonValue> {
    let v: JsonValue = serde_json::from_str(out).expect("valid JSON");
    v.as_object().expect("JSON object").clone()
}

// =========================================================================
// init_model_chooser_test.go (1 test)
// =========================================================================

#[test]
fn TestInitOwnedModelChoiceWritesWithoutRecoveryBackup() {
    let lab = Lab::new("init-choice");
    let cfg = lab.join("config.toml");
    let paths = Paths {
        db: lab.join("roca.db").display().to_string(),
        config: cfg.display().to_string(),
        ..Default::default()
    };
    std::fs::write(
        &cfg,
        "[features]\nplugins = true\nroca_ops = true\ncron = true\nvector = false\n",
    )
    .unwrap();
    let outcome = write_init_model_choice(&paths, "codex", "gpt-current").unwrap();
    assert!(outcome.changed && outcome.backup.is_empty());
    let file = ConfigFile::load(&paths.config).unwrap();
    assert_eq!(file.models.providers["codex"].model, "gpt-current");
    assert!(
        file.features.plugins
            && file.features.roca_ops
            && file.features.cron
            && !file.features.vector
    );
    assert!(!Path::new(&format!("{}.roca.bak", paths.config)).exists());
}

// =========================================================================
// live_interpretation_test.go (3 tests)
// =========================================================================

#[test]
fn TestProseStreamWrapsWordsAcrossProviderChunks() {
    let mut output = Vec::new();
    let mut stream = ProseStreamWriter::new(40);
    for delta in [
        "Actual prose arrives in inconvenient chu",
        "nks but wraps at the terminal boundary without a sliding preview.",
    ] {
        stream.append(&mut output, delta);
    }
    stream.finish(&mut output);
    let got = String::from_utf8(output).unwrap();
    assert_eq!(
        got.replace('\n', " "),
        "Actual prose arrives in inconvenient chunks but wraps at the terminal boundary without a sliding preview. "
    );
    for line in got.trim_end_matches('\n').split('\n') {
        assert!(str_width(line) < 40, "line too wide: {line:?}");
    }
}

#[test]
fn TestProseStreamPreservesParagraphs() {
    let mut output = Vec::new();
    let mut stream = ProseStreamWriter::new(80);
    stream.append(&mut output, "First paragraph.\n\n- second");
    stream.append(&mut output, " paragraph");
    stream.finish(&mut output);
    assert_eq!(
        String::from_utf8(output).unwrap(),
        "First paragraph.\n\n- second paragraph\n"
    );
}

#[test]
fn TestLiveInterpretationRequiresFullTTYHumanOutput() {
    for (name, full, json, tty, want) in [
        ("full tty", true, false, true, true),
        ("default tty", false, false, true, false),
        ("full pipe", true, false, false, false),
        ("full json tty", true, true, true, false),
    ] {
        assert_eq!(
            wants_live_interpretation(full, json, tty),
            want,
            "case {name}"
        );
    }
}

// =========================================================================
// agents_test.go (1 test)
// =========================================================================

#[test]
fn TestDoctorExplainsTheZeroLoginFactorySelection() {
    let mut output = Vec::new();
    render_doctor(
        &mut output,
        false,
        &DoctorReport {
            detected_model_binaries: Some(vec!["claude".into(), "codex".into()]),
            factory_default: true,
            factory_default_provider: "claude".into(),
            ..Default::default()
        },
    );
    let out = String::from_utf8(output).unwrap();
    for want in [
        "model binaries detected: claude, codex",
        "factory default selected: claude",
        "confirm it with roca model check claude",
    ] {
        assert!(out.contains(want), "missing {want:?}:\n{out}");
    }
}

// =========================================================================
// models_test.go (6 tests)
// =========================================================================

#[test]
fn TestModelsListsEachProviderAndMarksTheSelected() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-models");
    let home = isolated_login_home(&lab, &mut env);
    write_command_provider_config(&lab, &home, "mycorp", "mycorp-7b", true);

    let out = run_root(
        Build {
            version: "test".into(),
            commit: "abc123".into(),
        },
        &["models"],
    );
    for want in ["[ok] mycorp", "mycorp-7b (selected)"] {
        assert!(out.contains(want), "missing {want:?}:\n{out}");
    }
}

#[test]
fn TestModelsKeepsGoingPastAProviderThatDoesNotAnswer() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-models-down");
    let home = isolated_login_home(&lab, &mut env);
    write_command_provider_config(&lab, &home, "alpha", "alpha-1", false);

    let out = run_root(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["models"],
    );
    assert!(out.contains("[no] alpha"), "{out}");
    assert!(
        out.contains("alpha-agent binary not found in PATH"),
        "{out}"
    );
}

#[test]
fn TestModelsJSONContract() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-models-json");
    let home = isolated_login_home(&lab, &mut env);
    write_command_provider_config(&lab, &home, "mycorp", "mycorp-7b", true);

    let out = run_root(
        Build {
            version: "test".into(),
            commit: "abc123".into(),
        },
        &["--json", "models"],
    );
    let result = must_json(&out);
    assert_eq!(result.get("version").and_then(|v| v.as_str()), Some("test"));
    assert_eq!(
        result.get("source_sha").and_then(|v| v.as_str()),
        Some("abc123")
    );
    let providers = result["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 1);
    let row = providers[0].as_object().unwrap();
    assert_eq!(row["provider"], "mycorp");
    assert_eq!(row["selected"], "mycorp-7b");
    assert_eq!(row["ready"], true);
    assert_eq!(row["models"].as_array().unwrap().len(), 1);
    assert!(result["warnings"].as_array().unwrap().is_empty());
    assert_eq!(result["reason"], "");
}

#[test]
fn TestModelsNamesWhichEmptyCascadeItIs() {
    let mut env = EnvGuard::lock();
    for (name, env_order, file_body, want) in [
        (
            "the order is turned off",
            "none",
            "",
            "no provider is declared",
        ),
        (
            "an empty order beside a warning about a provider it never named",
            "",
            "[models]\norder = []\n\n[models.codex]\napi_key = \"synthetic-not-a-key\"\n",
            "no provider is declared",
        ),
        (
            "every declared provider was dropped",
            "",
            "[models]\norder = [\"nosuch\"]\n",
            "no declared provider can be used by this build",
        ),
    ] {
        let lab = Lab::new("cli-models-empty");
        let home = isolated_login_home(&lab, &mut env);
        if !env_order.is_empty() {
            env.set("ROCA_MODELS_ORDER", env_order);
        }
        if !file_body.is_empty() {
            write_config(&home, file_body);
        }
        let build = Build {
            version: "test".into(),
            commit: String::new(),
        };
        let out = run_root(build.clone(), &["models"]);
        assert!(out.contains(want), "case {name}: {out}");

        let machine = run_root(build, &["--json", "models"]);
        let result = must_json(&machine);
        assert!(result["providers"].as_array().unwrap().is_empty());
        assert_eq!(
            result.get("reason").and_then(|v| v.as_str()),
            Some(want),
            "case {name}"
        );
    }
}

#[test]
fn TestDoctorReportsTheConfiguredInterpretationProvider() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-doctor-interp");
    let home = isolated_login_home(&lab, &mut env);
    write_config(
        &home,
        "[models]\norder = [\"mycorp\"]\ninterpret_order = [\"ollama\"]\nexplore_order = [\"claude\"]\nprobe_ms = 200\n\
         \n[models.mycorp]\ncommand = [\"missing-mycorp-cli\", \"{prompt}\"]\nmodel = \"mycorp-7b\"\n\
         \n[models.ollama]\nbase_url = \"http://127.0.0.1:1\"\nmodel = \"qwen3.5:4b\"\n",
    );
    init_provider_fixture(&home);
    let paths = resolve_paths(&home.join(".roca").join("roca.db").display().to_string()).unwrap();
    let file = ConfigFile::load(&paths.config).unwrap();
    let (providers, interpreters, explorers) = build_providers(&file, &paths);
    let svc = Service::open(Options {
        core: CoreOptions {
            db_path: paths.db.clone(),
            backup_dir: paths.backups.clone(),
            config_path: paths.config.clone(),
            config_exists: file.exists,
            plugin_dir: home.join(".roca").join("plugins").display().to_string(),
            data_dir: home.join(".roca").display().to_string(),
            version: "test".into(),
            commit: "abc123".into(),
            ..Default::default()
        },
        providers,
        interpreters,
        explorers,
    })
    .unwrap();
    let report = svc.doctor().unwrap();
    let mut output = Vec::new();
    render_doctor(&mut output, false, &report);
    let out = String::from_utf8(output).unwrap();
    for want in [
        "interpretation providers, in the declared order:",
        "[no] ollama",
        "remedy: start the local model with `ollama serve`",
        "no interpretation provider is available: the result rows fall back to",
        "deep exploration providers, in the declared order:",
        "[no] claude",
        "no deep exploration provider is available: deep mode falls back to interpretation order, then main order",
    ] {
        assert!(out.contains(want), "doctor missing {want:?}:\n{out}");
    }
}

#[test]
fn TestTransportCarriesRowFreeAuditBesideJSONOutput() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-transport-ok");
    let home = isolated_login_home(&lab, &mut env);
    init_provider_fixture(&home);
    write_command_provider_config(&lab, &home, "mycorp", "mycorp-7b", true);

    let (out, diagnostics, code, res) = run_root_err_with(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["--transport", "playground", "synthetic question", "--json"],
        CliHooks::default(),
    );
    assert_eq!(code, 0, "stderr={diagnostics} stdout={out}");
    assert!(res.is_ok(), "{res:?}");
    let result: QueryResult = serde_json::from_str(&out).unwrap();
    let audit: JsonValue = serde_json::from_str(&diagnostics).unwrap();
    assert_eq!(result.row_count, 1);
    let audit_query: QueryResult = serde_json::from_value(audit["query"].clone()).unwrap();
    assert_eq!(audit_query.engine, "mycorp");
    assert_eq!(
        audit.get("cleaned_sql").and_then(|v| v.as_str()),
        Some("SELECT 1")
    );
    assert!(audit_query.rows.is_empty());
    assert!(audit_query.columns.is_empty());
}

// =========================================================================
// model_set_test.go (6 tests)
// =========================================================================

#[test]
fn TestModelSetWritesTheModelAndPreservesTheRest() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-mset-pres");
    let home = isolated_login_home(&lab, &mut env);
    let path = write_config(&home, "# keep this note\nworkspace_roots = [\"/work\"]\n");

    let out = run_root(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["model", "set", "codex", "gpt-5.6-sol"],
    );
    assert!(out.contains("gpt-5.6-sol"), "{out}");
    let file = ConfigFile::load(&path.display().to_string()).unwrap();
    assert_eq!(file.models.providers["codex"].model, "gpt-5.6-sol");
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("# keep this note"));
    assert!(raw.contains("workspace_roots = [\"/work\"]"));
    assert!(!raw.contains("order"));
}

#[test]
fn TestModelSetNarratesTheModelAndItsSource() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-mset-nar");
    let home = isolated_login_home(&lab, &mut env);
    let path = model_config_path(&home);
    let out = run_root(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["model", "set", "ollama", "qwen3.5:4b"],
    );
    let want = format!("ollama model set to qwen3.5:4b (from {})", path.display());
    assert_eq!(out, want);
    let file = ConfigFile::load(&path.display().to_string()).unwrap();
    assert_eq!(file.models.providers["ollama"].model, "qwen3.5:4b");
}

#[test]
fn TestModelSetAnswersAJSONEnvelope() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-mset-json");
    let home = isolated_login_home(&lab, &mut env);
    let path = model_config_path(&home);
    let out = run_root(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["--json", "model", "set", "codex", "gpt-5.6-sol"],
    );
    let doc = must_json(&out);
    assert_eq!(doc["provider"], "codex");
    assert_eq!(doc["model"], "gpt-5.6-sol");
    assert_eq!(doc["source"], format!("from {}", path.display()));
    assert_eq!(doc["configuration"], path.display().to_string());
}

#[test]
fn TestModelSetRefusesAnIDOutsideTheTargetCatalogue() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-mset-refuse");
    let home = isolated_login_home(&lab, &mut env);
    let before = "[models]\norder = [\"mycorp\"]\n\n[models.mycorp]\nbase_url = \"https://llm.invalid/v1\"\nmodel = \"internal-7b\"\n";
    let path = write_config(&home, before);

    let (_, res) = run_root_err(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["model", "set", "mycorp", "internal-9b"],
    );
    let err = res.expect_err("unknown ID must fail");
    assert!(
        err.contains(r#"model "internal-9b" is not in mycorp's catalogue"#),
        "{err}"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
}

#[test]
fn TestModelSetUnknownProviderListsKnownAndSuggestsDoctor() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-mset-unk");
    let _home = isolated_login_home(&lab, &mut env);

    let (_, res) = run_root_err(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["model", "set", "nope", "x"],
    );
    let msg = res.expect_err("unknown provider must fail");
    assert!(msg.starts_with(r#"there is no provider "nope""#), "{msg}");
    for name in ["codex", "claude", "ollama"] {
        assert!(msg.contains(name), "{msg}");
    }
    assert!(msg.contains("roca doctor"), "{msg}");
}

#[test]
fn TestModelSetUnknownProviderListsKnownOnJSON() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-mset-unk-json");
    let _home = isolated_login_home(&lab, &mut env);

    let (out, _err, _code, res) = run_root_err_with(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["--json", "model", "set", "nope", "x"],
        CliHooks::default(),
    );
    let msg = res.expect_err("unknown provider must fail");
    assert!(msg.starts_with(r#"there is no provider "nope""#), "{msg}");
    assert!(out.is_empty(), "error polluted stdout: {out:?}");
}

// =========================================================================
// relevance_test.go (6 tests)
// =========================================================================

#[test]
fn TestSearchExcerptKeepsTheMatchVisible() {
    let full = format!(
        "{}the resonancia result is genuinely relevant {}",
        "irrelevant preamble ".repeat(30),
        "tail ".repeat(30)
    );
    let mut row = BTreeMap::new();
    row.insert("source".into(), json!("exchange"));
    row.insert("text".into(), json!(full));
    let rows = vec![row];

    let line = row_output(&["source".into(), "text".into()], &rows, &["resonancia"]);
    assert!(line.contains("resonancia"), "{line}");
    assert!(!line.contains(",…"), "{line}");
    assert!(line.contains('…'), "{line}");
    assert_eq!(rows[0]["text"], full);
}

#[test]
fn TestKeywordRescueRendersItsRouteAndRows() {
    let mut row = BTreeMap::new();
    row.insert("source".into(), json!("memory"));
    row.insert("id".into(), json!(2));
    row.insert("created_at".into(), json!("2026-08-07 10:23:35"));
    row.insert("text".into(), json!("La Roca v1 scope is memory and query"));
    let mut output = Vec::new();
    render(
        &mut output,
        &QueryResult {
            question: "what is v1 scope".into(),
            path: PATH_KEYWORD.into(),
            match_state: MATCH_FOUND.into(),
            latency_ms: 3,
            columns: vec![
                "source".into(),
                "id".into(),
                "text".into(),
                "created_at".into(),
            ],
            row_count: 1,
            rows: vec![row],
            ..Default::default()
        },
        "",
    );
    let got = String::from_utf8(output).unwrap();
    assert!(got.contains("route keyword"), "{got}");
    assert!(
        got.contains("La Roca v1 scope is memory and query"),
        "{got}"
    );
}

#[test]
fn TestEmptySearchSuggestsHowToBroadenIt() {
    let mut output = Vec::new();
    render(
        &mut output,
        &QueryResult {
            question: "photosynthesis of Dutch tulips".into(),
            path: PATH_KEYWORD.into(),
            match_state: MATCH_EMPTY.into(),
            message: "no matches in memory for that search".into(),
            ..Default::default()
        },
        "",
    );
    let got = String::from_utf8(output).unwrap();
    assert!(
        got.contains("no matches in memory for that search"),
        "{got}"
    );
    assert!(got.contains("broaden the search"), "{got}");
}

#[test]
fn TestQueryResultCarriesBuildIdentityWithoutSurfaceData() {
    let mut row = BTreeMap::new();
    row.insert("source".into(), json!("memory"));
    row.insert("id".into(), json!(2));
    row.insert("created_at".into(), json!("2026-08-07 10:23:35"));
    row.insert("text".into(), json!("v1 scope"));
    let result = QueryResult {
        question: "what is v1 scope".into(),
        path: PATH_KEYWORD.into(),
        columns: vec![
            "source".into(),
            "id".into(),
            "text".into(),
            "created_at".into(),
        ],
        rows: vec![row],
        row_count: 1,
        match_state: MATCH_FOUND.into(),
        latency_ms: 3,
        version: "v1".into(),
        source_sha: "abc".into(),
        ..Default::default()
    };
    let mut output = Vec::new();
    print_json(&mut output, &result).unwrap();
    let body = String::from_utf8(output).unwrap();
    for want in [
        r#""path": "keyword""#,
        r#""version": "v1""#,
        r#""source_sha": "abc""#,
        r#""row_count": 1"#,
    ] {
        assert!(body.contains(want), "missing {want}:\n{body}");
    }
    let loose = must_json(&body);
    for banned in ["confidence", "fallback_reason", "refusal"] {
        assert!(!loose.contains_key(banned), "banned field {banned}");
    }
}

#[test]
fn TestRenderUsesProseWithoutRows() {
    let mut row = BTreeMap::new();
    row.insert("text".into(), json!("raw row"));
    let mut output = Vec::new();
    render(
        &mut output,
        &QueryResult {
            question: "what was decided about the format".into(),
            path: PATH_LLM.into(),
            engine: "codex".into(),
            model: "codex-model".into(),
            match_state: MATCH_FOUND.into(),
            row_count: 1,
            columns: vec!["text".into()],
            rows: vec![row],
            ..Default::default()
        },
        "The format was decided in a memory.",
    );
    let got = String::from_utf8(output).unwrap();
    assert!(got.contains("The format was decided in a memory."), "{got}");
    assert!(!got.contains("raw row") && !got.contains("rows["), "{got}");
}

#[test]
fn TestRenderFallsBackToRowsWhenThereIsNoProse() {
    let mut row = BTreeMap::new();
    row.insert("text".into(), json!("v1 scope is memory"));
    let mut output = Vec::new();
    render(
        &mut output,
        &QueryResult {
            question: "what is v1 scope".into(),
            path: PATH_LLM.into(),
            engine: "codex".into(),
            match_state: MATCH_FOUND.into(),
            row_count: 1,
            columns: vec!["text".into()],
            rows: vec![row],
            ..Default::default()
        },
        "",
    );
    let got = String::from_utf8(output).unwrap();
    assert!(got.contains("v1 scope is memory"), "{got}");
}

// =========================================================================
// login_test.go (3 tests)
// =========================================================================

#[test]
fn TestLoginHelpDeclaresTheReadOnlyCompatibilityAlias() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-login-help");
    let _home = isolated_login_home(&lab, &mut env);

    let out = run_root(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["login", "--help"],
    );
    let lower = out.to_lowercase();
    for retired in [
        "api key",
        "oauth",
        "credentials directory",
        "model set",
        "--model",
    ] {
        assert!(!lower.contains(retired), "still mentions {retired}:\n{out}");
    }
    for want in [
        "compatibility alias",
        "roca model check",
        "never writes configuration",
        "authenticate through their own cli",
    ] {
        assert!(lower.contains(want), "missing {want}:\n{out}");
    }
}

#[test]
fn TestLoginModelFlagIsRetiredWithoutWriting() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-login-flag");
    let home = isolated_login_home(&lab, &mut env);
    let before = "[models]\norder = [\"ollama\", \"codex\"]\n";
    let path = write_config(&home, before);

    let (_, res) = run_root_err(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["login", "codex", "--model", "invented"],
    );
    let err = res.expect_err("retired flag must fail");
    assert!(err.contains("unknown flag: --model"), "{err}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
}

#[test]
fn TestBareLoginJSONIsAReadOnlyModelCheck() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-login-bare");
    let home = isolated_login_home(&lab, &mut env);

    let (out, res) = run_root_err(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["login", "--json"],
    );
    assert!(res.is_ok(), "{res:?}\n{out}");
    let doc = must_json(&out);
    assert_eq!(doc["provider"], "codex");
    assert_eq!(doc["ready"], true);
    assert_eq!(doc["configuration_changed"], false);
    assert!(!model_config_path(&home).exists());
}

// =========================================================================
// model_validation_test.go (8 tests)
// =========================================================================

#[test]
fn TestModelSetNeverWritesBeforeCatalogueAndProbePass() {
    let mut env = EnvGuard::lock();
    let cases: &[(&str, &str, Option<&str>, Option<&str>, bool)] = &[
        (
            "unknown ID",
            "luna",
            None,
            Some(r#"model "luna" is not in codex's catalogue"#),
            false,
        ),
        (
            "account rejection",
            "grok-green",
            Some("server said: model is not enabled"),
            Some("server said: model is not enabled"),
            false,
        ),
        ("green probe", "grok-green", None, None, true),
    ];
    for (name, model, probe_err, want_err, want_writes) in cases {
        let lab = Lab::new("cli-mv-never");
        let home = isolated_login_home(&lab, &mut env);
        let before = "# untouched\n[models.codex]\nmodel = \"grok-old\"\n";
        let path = write_config(&home, before);
        let fake = FakePickerBackend::new(&["grok-green", "grok-other"], *probe_err);

        let (_out, _err, _code, res) = run_root_err_with(
            Build {
                version: "test".into(),
                commit: String::new(),
            },
            &["model", "set", "codex", model],
            CliHooks {
                model_backend: Some(&fake),
                ..Default::default()
            },
        );
        if let Some(we) = want_err {
            let err = res.expect_err(name);
            assert!(err.contains(we), "case {name}: {err}");
        } else {
            assert!(res.is_ok(), "case {name}: {res:?}");
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        if *want_writes {
            assert!(
                raw.contains(r#"model = "grok-green""#),
                "case {name}: {raw}"
            );
            assert_eq!(fake.probes().len(), 1);
        } else {
            assert_eq!(raw, before, "case {name}");
            if *model == "luna" {
                assert!(fake.probes().is_empty());
            }
        }
    }
}

#[test]
fn TestModelSetOneArgumentTargetsTheFirstConfiguredProvider() {
    let mut env = EnvGuard::lock();
    for (name, env_order, want) in [
        ("configured order", "", "codex"),
        ("environment order wins", "claude", "claude"),
    ] {
        let lab = Lab::new("cli-mv-one");
        let home = isolated_login_home(&lab, &mut env);
        let path = write_config(&home, "[models]\norder = [\"codex\", \"ollama\"]\n");
        if !env_order.is_empty() {
            env.set("ROCA_MODELS_ORDER", env_order);
        }
        let fake = FakePickerBackend::new(&["grok-green"], None);
        let (_out, _err, _code, res) = run_root_err_with(
            Build {
                version: "test".into(),
                commit: String::new(),
            },
            &["model", "set", "grok-green"],
            CliHooks {
                model_backend: Some(&fake),
                ..Default::default()
            },
        );
        assert!(res.is_ok(), "case {name}: {res:?}");
        let file = ConfigFile::load(&path.display().to_string()).unwrap();
        assert_eq!(
            file.models.providers[want].model, "grok-green",
            "case {name}"
        );
    }
}

#[test]
fn TestModelCheckAndLoginAliasProbeWithoutWriting() {
    let mut env = EnvGuard::lock();
    let cases: &[(&str, &[&str], Option<&str>, Option<&str>)] = &[
        ("model check", &["model", "check", "codex"], None, None),
        ("login alias", &["login", "codex"], None, None),
        (
            "rejected probe",
            &["model", "check", "codex"],
            Some("account cannot reach it"),
            Some("codex model grok-green failed its account probe: account cannot reach it"),
        ),
        (
            "unknown provider",
            &["model", "check", "nosuch"],
            None,
            Some(r#"there is no provider "nosuch""#),
        ),
    ];
    for (name, command, probe_err, want_err) in cases {
        let lab = Lab::new("cli-mv-chk");
        let home = isolated_login_home(&lab, &mut env);
        let before = "# preserve the operator's order\n[models]\norder = [\"ollama\", \"codex\"]\n\n[models.codex]\nmodel = \"grok-green\"\n";
        let path = write_config(&home, before);
        let fake = FakePickerBackend::new(&["grok-green", "grok-other"], *probe_err);

        let (_out, _err, _code, res) = run_root_err_with(
            Build {
                version: "test".into(),
                commit: String::new(),
            },
            command,
            CliHooks {
                model_backend: Some(&fake),
                ..Default::default()
            },
        );
        if let Some(we) = want_err {
            let err = res.expect_err(name);
            assert!(err.contains(we), "case {name}: {err}");
        } else {
            assert!(res.is_ok(), "case {name}: {res:?}");
            let probes = fake.probes();
            assert_eq!(probes.len(), 1);
            assert_eq!(probes[0].1, "grok-green");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
    }
}

#[test]
fn TestModelCheckAnswersAnEmptyCascadeWithoutFailing() {
    let mut env = EnvGuard::lock();
    let cases = [
        (
            "the order is turned off",
            "none",
            "",
            "no provider is declared",
            "no provider is declared, so there is no model to probe",
        ),
        (
            "every declared provider was dropped",
            "",
            "[models]\norder = [\"nosuch\"]\n",
            "no declared provider can be used by this build",
            r#"this version does not know the provider "nosuch""#,
        ),
        (
            "an empty order beside a warning about a provider it never named",
            "",
            "[models]\norder = []\n\n[models.codex]\napi_key = \"synthetic-not-a-key\"\n",
            "no provider is declared",
            "no provider is declared, so there is no model to probe",
        ),
    ];
    for (name, env_order, file_body, want_reason, want_human) in cases {
        for machine in [false, true] {
            let lab = Lab::new("cli-mv-empty");
            let home = isolated_login_home(&lab, &mut env);
            if !env_order.is_empty() {
                env.set("ROCA_MODELS_ORDER", env_order);
            }
            if !file_body.is_empty() {
                write_config(&home, file_body);
            }
            let args: &[&str] = if machine {
                &["model", "check", "--json"]
            } else {
                &["model", "check"]
            };
            let (out, res) = run_root_err(
                Build {
                    version: "test".into(),
                    commit: String::new(),
                },
                args,
            );
            assert!(res.is_ok(), "case {name}/json={machine}: {res:?}\n{out}");
            if !machine {
                assert!(out.contains(want_human), "case {name}: {out}");
            } else {
                let doc = must_json(&out);
                assert_eq!(doc["ready"], false);
                assert_eq!(doc["configuration_changed"], false);
                assert_eq!(doc["reason"], want_reason);
                if !file_body.is_empty() {
                    assert!(!doc["warnings"].as_array().unwrap().is_empty());
                }
            }
        }
    }
}

#[test]
fn TestModelSetRefusesAnEmptyCascadeWithoutWriting() {
    let mut env = EnvGuard::lock();
    for (name, env_order, file_body, want_err) in [
        (
            "the order is turned off",
            "none",
            "",
            "there is no provider to set a model for: no provider is declared;",
        ),
        (
            "every declared provider was dropped",
            "",
            "[models]\norder = [\"nosuch\"]\n",
            r#"there is no provider to set a model for: no declared provider can be used by this build: this version does not know the provider "nosuch""#,
        ),
    ] {
        let lab = Lab::new("cli-mv-set-empty");
        let home = isolated_login_home(&lab, &mut env);
        let path = model_config_path(&home);
        if !env_order.is_empty() {
            env.set("ROCA_MODELS_ORDER", env_order);
        }
        if !file_body.is_empty() {
            write_config(&home, file_body);
        }
        let (_out, res) = run_root_err(
            Build {
                version: "test".into(),
                commit: String::new(),
            },
            &["model", "set", "grok-green"],
        );
        let err = res.expect_err(name);
        assert!(err.contains(want_err), "case {name}: {err}");
        if file_body.is_empty() {
            assert!(!path.exists());
        } else {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), file_body);
        }
    }
}

#[test]
fn TestModelCheckNamesWhyADeclaredProviderCannotBeBuilt() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-mv-unbuilt");
    let home = isolated_login_home(&lab, &mut env);
    write_config(&home, "[models]\norder = [\"nosuch\"]\n");
    let (_out, res) = run_root_err(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["model", "check", "nosuch"],
    );
    let err = res.expect_err("unusable provider must fail");
    assert!(
        err.contains("nosuch") && err.contains("does not know the provider"),
        "{err}"
    );
}

#[test]
fn TestModelSetWithoutAnIDPicksFromTheTargetCatalogue() {
    let mut env = EnvGuard::lock();
    for (name, provider_name, args) in [
        ("first configured provider", "codex", &["model", "set"][..]),
        ("named provider", "claude", &["model", "set", "claude"][..]),
    ] {
        let lab = Lab::new("cli-mv-pick");
        let home = isolated_login_home(&lab, &mut env);
        let path = write_config(
            &home,
            "[models]\norder = [\"codex\", \"claude\"]\n\n[models.codex]\nmodel = \"grok-green\"\n\n[models.claude]\nmodel = \"grok-green\"\n",
        );
        let fake = FakePickerBackend::new(&["grok-green", "grok-other"], None);
        let (_out, _err, _code, res) = run_root_err_with(
            Build {
                version: "test".into(),
                commit: String::new(),
            },
            args,
            CliHooks {
                model_backend: Some(&fake),
                model_picker: Some(Box::new(|_, _, _, _| Ok("grok-other".to_string()))),
                ..Default::default()
            },
        );
        assert!(res.is_ok(), "case {name}: {res:?}");
        let file = ConfigFile::load(&path.display().to_string()).unwrap();
        assert_eq!(file.models.providers[provider_name].model, "grok-other");
    }
}

#[test]
fn TestArrowModelPickerSelectsOnlyAListedID() {
    let mut input = Cursor::new(b"\x1b[B\r".to_vec());
    let mut output = Vec::new();
    let chosen = read_arrow_model_choice(
        &mut input,
        &mut output,
        &["gpt-first".into(), "gpt-second".into()],
        "gpt-first",
    )
    .unwrap();
    assert_eq!(chosen, "gpt-second");
    let rendered = String::from_utf8(output).unwrap();
    assert!(rendered.contains("Use ↑/↓"), "{rendered:?}");
}

// =========================================================================
// transport_test.go (2 tests)
// =========================================================================

#[test]
fn TestTransportPreservesProviderFailure() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-tr-fail");
    let home = isolated_login_home(&lab, &mut env);
    init_provider_fixture(&home);
    write_command_provider_config(&lab, &home, "unavailable", "synthetic-model", false);

    let (out, diagnostics, code, res) = run_root_err_with(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["--transport", "playground", "synthetic sentinel", "--json"],
        CliHooks::default(),
    );
    assert!(res.is_ok());
    assert_eq!(code, EXIT_ERROR);
    let result: QueryResult = serde_json::from_str(&out).unwrap();
    let envelope: JsonValue = serde_json::from_str(&diagnostics).unwrap();
    assert!(is_degraded_failure(&result.degraded));
    let audit = envelope.get("query").and_then(|v| v.as_object()).unwrap();
    assert_eq!(
        audit.get("degraded").and_then(|v| v.as_str()),
        Some(result.degraded.as_str())
    );
    assert_eq!(
        audit.get("question").and_then(|v| v.as_str()),
        Some(result.question.as_str())
    );
    assert!(!audit["providers"].as_array().unwrap().is_empty());
    assert!(
        audit
            .get("rows")
            .and_then(|v| v.as_array())
            .is_none_or(|a| a.is_empty())
    );
    assert!(
        audit
            .get("columns")
            .and_then(|v| v.as_array())
            .is_none_or(|a| a.is_empty())
    );
}

#[test]
fn TestTransportArgumentErrorUsesOneEnvelope() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("cli-tr-arg");
    let _home = isolated_login_home(&lab, &mut env);

    let (out, diagnostics, code, res) = run_root_err_with(
        Build {
            version: "test".into(),
            commit: String::new(),
        },
        &["--transport", "playground"],
        CliHooks::default(),
    );
    assert!(res.is_ok());
    assert_eq!(code, EXIT_ERROR);
    assert!(out.is_empty());
    let envelope: JsonValue = serde_json::from_str(&diagnostics).unwrap();
    assert!(!envelope["stderr"].as_str().unwrap_or("").is_empty());
    assert!(envelope.get("query").is_none());
}

// =========================================================================
// query_mode_test.go (11 tests)
// =========================================================================

const QUERY_MODE_SQL: &str = "SELECT 'memory' AS source, 1 AS id, 'raw evidence' AS text LIMIT 1";
const QUERY_MODE_QUESTION: &str = "what decisions were made about the format";
const QUERY_MODE_PROSE: &str = "The evidence says the format is rows.";

fn query_mode_service(
    lab: &Lab,
    model: Arc<dyn Provider>,
    timeout: Duration,
    interpreters: Vec<Arc<dyn Provider>>,
) -> Service {
    let svc = Service::open(Options {
        core: CoreOptions {
            db_path: lab.join("roca.db").display().to_string(),
            backup_dir: lab.join("backups").display().to_string(),
            data_dir: lab.path().display().to_string(),
            ..Default::default()
        },
        providers: Cascade {
            providers: vec![model],
            timeout,
            probe: Duration::from_secs(1),
            ..Default::default()
        },
        interpreters: Cascade {
            providers: interpreters,
            timeout,
            probe: Duration::from_secs(1),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    svc.core.init_db().unwrap();
    svc
}

fn scoped_query_mode_service(lab: &Lab, model: Arc<dyn Provider>) -> Service {
    let plugins = lab.join("plugins");
    ensure_roca_ops_plugin(&plugins);
    ensure_roca_corpus_plugin(&plugins);
    let svc = Service::open(Options {
        core: CoreOptions {
            db_path: lab.join("roca.db").display().to_string(),
            backup_dir: lab.join("backups").display().to_string(),
            data_dir: lab.path().display().to_string(),
            plugin_dir: plugins.display().to_string(),
            roca_ops_enabled: true,
            corpus_enabled: true,
            ..Default::default()
        },
        providers: Cascade {
            providers: vec![model],
            timeout: Duration::from_secs(2),
            probe: Duration::from_secs(1),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    svc.core.init_db().unwrap();
    svc
}

fn run_query_mode(
    lab: &Lab,
    full: bool,
    fail_at: usize,
) -> (Arc<FakeProvider>, QueryAnswer, String) {
    let mut model = FakeProvider::two_inference(vec![QUERY_MODE_SQL], QUERY_MODE_PROSE);
    model.fail_at = fail_at;
    let model = Arc::new(model);
    let svc = query_mode_service(
        lab,
        Arc::clone(&model) as Arc<dyn Provider>,
        Duration::ZERO,
        vec![],
    );
    let answer = answer_query(
        &svc,
        QueryRequest {
            question: QUERY_MODE_QUESTION.into(),
            ..Default::default()
        },
        full,
    )
    .unwrap();
    let rendered = axi_query(&answer);
    (model, answer, rendered)
}

#[test]
fn TestQueryDefaultsToOneInferenceAndRows() {
    let lab = Lab::new("qm-default");
    let (model, _, got) = run_query_mode(&lab, false, 0);
    assert_eq!(model.requests(), 1);
    assert!(
        got.contains("rows[1]{source,id,text}") && got.contains("raw evidence"),
        "{got}"
    );
}

#[test]
fn TestQueryFullAddsOneInterpretationWithoutEvidence() {
    let lab = Lab::new("qm-full");
    let (model, answer, got) = run_query_mode(&lab, true, 0);
    assert_eq!(model.requests(), 2);
    for want in [
        "route model",
        "SQL · provider fake · model fake-model",
        "answer · provider fake · model fake-model",
        "The evidence says the format is rows.",
    ] {
        assert!(got.contains(want), "missing {want:?}:\n{got}");
    }
    assert_eq!(answer.result.interpretation, QUERY_MODE_PROSE);
    for banned in ["rows[", "raw evidence", "evidence:", "rows total"] {
        assert!(!got.contains(banned), "leaked {banned}:\n{got}");
    }
}

#[test]
fn TestQueryFullJSONKeepsTheCompleteRowsEnvelope() {
    let lab = Lab::new("qm-json");
    let (_, mut answer, _) = run_query_mode(&lab, true, 0);
    answer.result.row_count = 5;
    for (id, txt) in [(2, "second"), (3, "third"), (4, "fourth"), (5, "fifth")] {
        let mut r = BTreeMap::new();
        r.insert("source".into(), json!("memory"));
        r.insert("id".into(), json!(id));
        r.insert("text".into(), json!(txt));
        answer.result.rows.push(r);
    }
    let mut output = Vec::new();
    print_json(&mut output, &answer.result).unwrap();
    let doc = must_json(&String::from_utf8(output).unwrap());
    assert_eq!(doc["row_count"], 5);
    assert_eq!(doc["rows"].as_array().unwrap().len(), 5);
    assert_eq!(doc["interpretation"], QUERY_MODE_PROSE);
}

#[test]
fn TestQueryFullStreamsOnlyNativeProvidersAndReportsEveryPhase() {
    for native in [false, true] {
        let lab = Lab::new("qm-stream");
        let mut base = FakeProvider::two_inference(vec![QUERY_MODE_SQL], QUERY_MODE_PROSE);
        base.streaming = native;
        let model = Arc::new(base);
        let svc = query_mode_service(
            &lab,
            Arc::clone(&model) as Arc<dyn Provider>,
            Duration::ZERO,
            vec![],
        );
        let mut phases = Vec::new();
        let mut deltas = Vec::new();
        let mut announced = false;
        let answer = answer_query_with_hooks(
            &svc,
            QueryRequest {
                question: QUERY_MODE_QUESTION.into(),
                ..Default::default()
            },
            true,
            &mut |phase| phases.push(phase),
            &mut |stream, _| announced = stream,
            &mut |delta| deltas.push(delta.to_string()),
        )
        .unwrap();
        assert_eq!(
            phases,
            vec![
                QueryPhase::Sql,
                QueryPhase::Execution,
                QueryPhase::Interpretation
            ]
        );
        assert_eq!(announced, native);
        let want_deltas = if native { QUERY_MODE_PROSE } else { "" };
        assert_eq!(deltas.concat(), want_deltas);
        assert_eq!(answer.prose, QUERY_MODE_PROSE);
        assert_eq!(model.requests(), 2);
        assert!(answer.result.latency_ms >= answer.result.interpretation_ms);
    }
}

#[test]
fn TestQueryFullFallsBackToRowsWhenInterpretationFails() {
    let lab = Lab::new("qm-fall");
    let (model, answer, got) = run_query_mode(&lab, true, 2);
    assert_eq!(model.requests(), 2);
    assert!(answer.interpret_err.is_some());
    assert!(
        got.contains("rows[1]{source,id,text}") && got.contains("raw evidence"),
        "{got}"
    );
}

#[test]
fn TestQueryFullAdoptsADegradedEmptyWidenedResult() {
    let lab = Lab::new("qm-widen-deg");
    let mut model = FakeProvider::two_inference(vec![QUERY_MODE_SQL], "WIDEN");
    model.unready_after = 2;
    let model = Arc::new(model);
    let svc = scoped_query_mode_service(&lab, Arc::clone(&model) as Arc<dyn Provider>);

    let answer = answer_query(
        &svc,
        QueryRequest {
            question: QUERY_MODE_QUESTION.into(),
            databases: vec!["corpus".into()],
            ..Default::default()
        },
        true,
    )
    .unwrap();
    assert!(answer.result.widened);
    assert_eq!(answer.result.degraded, DEGRADED_UNAVAILABLE);
    assert_eq!(answer.result.row_count, 0);
    assert_ne!(answer.prose, "WIDEN");
    assert_eq!(model.requests(), 2);
    assert!(
        answer
            .result
            .databases
            .iter()
            .any(|d| d == "plugin:roca-ops"),
        "{:?}",
        answer.result.databases
    );
}

#[test]
fn TestQueryFullBuffersWidenAndMergesQueryTelemetry() {
    let lab = Lab::new("qm-widen-buf");
    let mut base = FakeProvider::two_inference(vec![QUERY_MODE_SQL, QUERY_MODE_SQL], "WIDEN");
    base.prose_answers = vec!["WIDEN".into(), QUERY_MODE_PROSE.into()];
    base.delays = vec![Duration::ZERO, Duration::ZERO, Duration::from_millis(250)];
    base.latency_ms = 7;
    base.streaming = true;
    let model = Arc::new(base);
    let svc = scoped_query_mode_service(&lab, Arc::clone(&model) as Arc<dyn Provider>);

    let mut deltas = Vec::new();
    let answer = answer_query_with_hooks(
        &svc,
        QueryRequest {
            question: QUERY_MODE_QUESTION.into(),
            databases: vec!["corpus".into()],
            ..Default::default()
        },
        true,
        &mut |_| {},
        &mut |_, _| {},
        &mut |d| deltas.push(d.to_string()),
    )
    .unwrap();
    let published = deltas.concat();
    assert_eq!(published, QUERY_MODE_PROSE);
    assert!(!published.contains("WIDEN"));
    assert!(answer.result.widened);
    assert_eq!(model.requests(), 4);
    assert_eq!(answer.result.providers.len(), 2);
    assert_eq!(answer.result.llm_latency_ms, 14);
    assert!(answer.result.interpretation_ms < 200);
    assert!(answer.result.latency_ms >= 250);
}

#[test]
fn TestQueryFullAdaptsTheInterpretationDeadlineAndReportsItsTimeout() {
    let lab = Lab::new("qm-timeout");
    let mut base = FakeProvider::two_inference(vec![QUERY_MODE_SQL], QUERY_MODE_PROSE);
    base.delays = vec![Duration::from_millis(20), Duration::from_millis(200)];
    base.unbounded_delay_at = 1;
    let model = Arc::new(base);
    let svc = query_mode_service(
        &lab,
        Arc::clone(&model) as Arc<dyn Provider>,
        Duration::from_millis(40),
        vec![],
    );
    let answer = answer_query(
        &svc,
        QueryRequest {
            question: QUERY_MODE_QUESTION.into(),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    let budgets = model.budgets();
    assert_eq!(budgets.len(), 2);
    assert!(
        budgets[1] >= Duration::from_millis(50) && budgets[1] > budgets[0],
        "budgets = {budgets:?}"
    );
    let err = answer.interpret_err.as_deref().unwrap_or("");
    let got = format!("{}\n{}", interpretation_fallback(err), axi_query(&answer));
    for want in [
        "summary timed out; showing rows instead.",
        "rows[1]{source,id,text}",
        "raw evidence",
    ] {
        assert!(got.contains(want), "missing {want:?}:\n{got}");
    }
    assert!(!got.contains("context deadline exceeded"), "{got}");
}

#[test]
fn TestPlaygroundHelpTeachesDataHumanAndSQLModes() {
    let (out, _err, code, res) = run_root_err_with(
        Build::default(),
        &["playground", "--help"],
        CliHooks::default(),
    );
    assert!(res.is_ok() && code == 0);
    for want in ["answering model", "--full", "--sql-only", "--databases"] {
        assert!(out.contains(want), "missing {want:?}:\n{out}");
    }
}

#[test]
fn TestExploreHelpDeclaresItsDeepMode() {
    let (out, _err, code, res) = run_root_err_with(
        Build::default(),
        &["explore", "--help"],
        CliHooks::default(),
    );
    assert!(res.is_ok() && code == 0);
    for want in ["Investigate one concept", "--deep", "full terrain map"] {
        assert!(out.contains(want), "missing {want:?}:\n{out}");
    }
}

#[test]
fn TestQueryFullNamesTheProviderThatReadTheRows() {
    let lab = Lab::new("qm-split");
    let mut frontier = Arc::try_unwrap(FakeProvider::answering("codex", QUERY_MODE_SQL))
        .ok()
        .unwrap();
    frontier.model = "gpt-frontier".into();
    frontier.ready = Readiness {
        ready: true,
        model_id: "gpt-frontier".into(),
        ..Default::default()
    };
    let frontier = Arc::new(frontier);

    let mut local = FakeProvider::two_inference(vec![], QUERY_MODE_PROSE);
    local.name = "ollama".into();
    local.model = "qwen-local".into();
    local.ready = Readiness {
        ready: true,
        model_id: "qwen-local".into(),
        ..Default::default()
    };
    let local = Arc::new(local);

    let svc = query_mode_service(
        &lab,
        Arc::clone(&frontier) as Arc<dyn Provider>,
        Duration::ZERO,
        vec![Arc::clone(&local) as Arc<dyn Provider>],
    );
    let answer = answer_query(
        &svc,
        QueryRequest {
            question: QUERY_MODE_QUESTION.into(),
            ..Default::default()
        },
        true,
    )
    .unwrap();
    assert_eq!(frontier.requests(), 1);
    assert_eq!(local.requests(), 1);
    assert_eq!(answer.result.engine, "codex");
    assert_eq!(answer.result.interpret_engine, "ollama");
    assert_eq!(answer.result.interpret_model, "qwen-local");
    assert!(answer.result.interpret_note.is_empty());
    let rendered = axi_query(&answer);
    assert!(
        rendered.contains("answer · provider ollama · model qwen-local"),
        "{rendered}"
    );
}

// =========================================================================
// model_choice_test.go (4 tests)
// =========================================================================

#[test]
fn TestInitAndDoctorNarrateTheModelSourceAndExactChangePaths() {
    let mut env = EnvGuard::lock();
    env.set("ROCA_CODEX_MODEL", "");
    let lab = Lab::new("mc-nar");
    let path = lab.join("config.toml").display().to_string();
    set_provider_model(&path, "codex", "gpt-operator").unwrap();

    // init
    let mut init_out = Vec::new();
    let init_model = InitModel {
        ready: true,
        provider: "codex".into(),
        model: "gpt-operator".into(),
        ..Default::default()
    };
    render_bootstrap(&mut init_out, &path, &[], &[], false, "", Some(&init_model));
    let init_str = String::from_utf8(init_out).unwrap();

    // doctor
    let mut doc_out = Vec::new();
    render_doctor(
        &mut doc_out,
        false,
        &DoctorReport {
            config_path: path.clone(),
            providers: Some(vec![DoctorProvider {
                provider: "codex".into(),
                ready: true,
                model: "gpt-operator".into(),
                ..Default::default()
            }]),
            titular_provider: "codex".into(),
            ..Default::default()
        },
    );
    let doc_str = String::from_utf8(doc_out).unwrap();

    for (label, text) in [("init", &init_str), ("doctor", &doc_str)] {
        for want in [
            "gpt-operator".to_string(),
            format!("from {path}"),
            "models.codex.model".to_string(),
            "roca model set <id>".to_string(),
        ] {
            assert!(text.contains(&want), "{label} missing {want:?}:\n{text}");
        }
    }
}

#[test]
fn TestBuiltInModelSourceIsVisible() {
    let mut env = EnvGuard::lock();
    env.set("ROCA_CODEX_MODEL", "");
    env.set("ROCA_OLLAMA_MODEL", "");

    // 1. Positive: built-in when nothing configured
    let mut out = Vec::new();
    let m = InitModel {
        ready: true,
        provider: "codex".into(),
        model: "gpt-5.6-luna".into(),
        ..Default::default()
    };
    render_bootstrap(&mut out, "", &[], &[], false, "", Some(&m));
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("built-in default"), "{text}");

    // 2. Negative: config source is not built-in
    let lab = Lab::new("mc-builtin");
    let path = lab.join("config.toml").display().to_string();
    set_provider_model(&path, "codex", "gpt-custom").unwrap();
    let mut out = Vec::new();
    let m = InitModel {
        ready: true,
        provider: "codex".into(),
        model: "gpt-custom".into(),
        ..Default::default()
    };
    render_bootstrap(&mut out, &path, &[], &[], false, "", Some(&m));
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("built-in default"), "{text}");
    assert!(text.contains(&format!("from {path}")), "{text}");

    // 3. Env override rules: ollama reads ROCA_OLLAMA_MODEL; codex ignores ROCA_CODEX_MODEL
    for (key, prov, want) in [
        ("ROCA_OLLAMA_MODEL", "ollama", "from ROCA_OLLAMA_MODEL"),
        ("ROCA_CODEX_MODEL", "codex", "built-in default"),
    ] {
        env.set(key, "env-model");
        let mut out = Vec::new();
        let m = InitModel {
            ready: true,
            provider: prov.into(),
            model: "env-model".into(),
            ..Default::default()
        };
        render_bootstrap(&mut out, "", &[], &[], false, "", Some(&m));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(want), "{prov} missing {want:?}:\n{text}");
        env.set(key, "");
    }
}

#[test]
fn TestInitSaysDetectedLocalCLIIsReadyWithoutRocaLogin() {
    let mut out = Vec::new();
    let m = InitModel {
        ready: true,
        provider: "claude".into(),
        model: "factory-model".into(),
        command_transport: true,
        ..Default::default()
    };
    render_bootstrap(
        &mut out,
        "",
        &["claude".into(), "codex".into()],
        &[],
        true,
        "claude",
        Some(&m),
    );
    let text = String::from_utf8(out).unwrap();
    for want in [
        "model binaries detected: claude, codex",
        "factory default selected: claude",
        "confirm it with roca model check",
        "uses the existing local CLI session",
    ] {
        assert!(text.contains(want), "missing {want:?}:\n{text}");
    }
}

#[test]
fn TestDoctorExactProviderProbeNarration() {
    let mut env = EnvGuard::lock();
    env.set("ROCA_CODEX_MODEL", "");
    let mut out = Vec::new();
    render_doctor(
        &mut out,
        false,
        &DoctorReport {
            version: "test".into(),
            source_sha: "sha".into(),
            db_path: "/data/roca.db".into(),
            config_path: "/data/config.toml".into(),
            providers: Some(vec![DoctorProvider {
                provider: "codex".into(),
                model: "gpt-test".into(),
                reason: "codex binary not found in PATH".into(),
                action: "install Codex CLI".into(),
                ..Default::default()
            }]),
            ..Default::default()
        },
    );
    let want_line = "  [no] codex · model gpt-test (built-in default · change with: roca model set <id> or models.codex.model in /data/config.toml) · probe failed\n      codex binary not found in PATH\n      remedy: install Codex CLI\n";
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains(want_line), "got:\n{text}");
}
