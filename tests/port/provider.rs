//! Standalone Rust ports of all 48 Go tests in `internal/provider/*_test.go`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

use crate::pg::core::config::ConfigFile;
use crate::pg::provider::{
    Attempt, Cascade, Catalog, ChatRequest, ChatResponse, DEFAULT_OLLAMA_MODEL, ENV_ORDER,
    LocalBinary, LocalBinaryConfig, Message, ModelReport, NAME_CLAUDE, NAME_CODEX, NAME_OLLAMA,
    Ollama, OllamaConfig, Provider, ROLE_USER, Readiness, Selection, Settings, Source,
    binary_on_path, build_cascade, build_explore_cascade, build_interpret_cascade, clean_prose,
    command_preset, command_preset_names, default_order, look_path, probe_model, resolve,
};
use crate::support::{EnvGuard, FakeHttpServer, FakeProvider, Lab};

fn provider_names(providers: &[Arc<dyn Provider>]) -> Vec<String> {
    providers.iter().map(|p| p.name().to_string()).collect()
}

fn ready_stub(name: &str, model: &str) -> Arc<FakeProvider> {
    let mut p = Arc::try_unwrap(FakeProvider::answering(name, ""))
        .ok()
        .unwrap();
    p.model = model.to_string();
    p.ready = Readiness {
        ready: true,
        model_id: model.to_string(),
        reason: String::new(),
        action: String::new(),
    };
    p.models_list = vec![model.to_string()];
    Arc::new(p)
}

fn not_ready_stub(name: &str, reason: &str, action: &str) -> Arc<FakeProvider> {
    FakeProvider::unavailable(name, reason, action)
}

fn settings_for(lab: &Lab, body: &str) -> Settings {
    let cfg_path = lab.join("config.toml");
    if !body.is_empty() {
        lab.write("config.toml", body);
    }
    let file = ConfigFile::load(&cfg_path.display().to_string()).unwrap();
    let runner = lab.join("runner");
    std::fs::create_dir_all(&runner).unwrap();
    Settings {
        file,
        runner_dir: runner.display().to_string(),
        env: Some(Arc::new(|_| String::new())),
        look_path: Some(fake_look_path(&[])),
    }
}

fn fake_look_path(names: &[&str]) -> Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync> {
    let owned: Vec<String> = names.iter().map(|s| s.to_string()).collect();
    Arc::new(move |name: &str| {
        if owned.iter().any(|c| c == name) {
            Ok(format!("/synthetic/{name}"))
        } else {
            Err("file does not exist".to_string())
        }
    })
}

#[cfg(unix)]
fn write_fake_binary(lab: &Lab) -> String {
    let script = r#"#!/bin/sh
case "$FAKE_PROVIDER_MODE" in
  json) printf '%s' '{"result":"SELECT 1"}' ;;
  malformed) printf '%s' '{not-json' ;;
  failure) printf '%s' 'synthetic failure' >&2; exit 7 ;;
  timeout) sleep 30 ;;
  oversized) dd if=/dev/zero bs=2097152 count=1 2>/dev/null ;;
  arguments) printf '%s' "$*" ;;
  longsql) printf '%s' "$FAKE_PROVIDER_SQL" ;;
  *) printf '%s' 'plain answer' ;;
esac
"#;
    lab.write_exec("fake-provider", script)
        .display()
        .to_string()
}

// =========================================================================
// provider_test.go (15 tests)
// =========================================================================

#[test]
fn TestOrderResolvesToTheProvidersItNames() {
    let mut catalog: Catalog = BTreeMap::new();
    catalog.insert(
        "codex".into(),
        Box::new(|| Ok(ready_stub("codex", "gpt-5.6-luna") as Arc<dyn Provider>)),
    );
    catalog.insert(
        "ollama".into(),
        Box::new(|| Ok(ready_stub("ollama", "qwen3.5:4b") as Arc<dyn Provider>)),
    );

    let resolved = resolve(
        &Selection {
            names: vec!["codex".into(), "ollama".into()],
            source: Source::Config,
            file: String::new(),
            key: String::new(),
        },
        &catalog,
    )
    .unwrap();
    assert_eq!(resolved.providers.len(), 2);
    assert_eq!(resolved.providers[0].name(), "codex");
    assert_eq!(resolved.providers[1].name(), "ollama");
    assert!(resolved.warnings.is_empty());
}

#[test]
fn TestAnUnknownNameFromConfigDegradesAndNamesTheRemedy() {
    let mut catalog: Catalog = BTreeMap::new();
    catalog.insert(
        "ollama".into(),
        Box::new(|| Ok(ready_stub("ollama", "qwen3.5:4b") as Arc<dyn Provider>)),
    );

    let resolved = resolve(
        &Selection {
            names: vec!["telepathy".into(), "ollama".into()],
            source: Source::Config,
            file: "/fixture/.roca/config.toml".into(),
            key: "models.order".into(),
        },
        &catalog,
    )
    .unwrap();
    assert_eq!(provider_names(&resolved.providers), vec!["ollama"]);
    assert_eq!(resolved.warnings.len(), 1);
    for piece in [
        "telepathy",
        "/fixture/.roca/config.toml",
        "models.order",
        "ollama",
    ] {
        assert!(
            resolved.warnings[0].contains(piece),
            "warning missing {piece:?}: {}",
            resolved.warnings[0]
        );
    }
}

#[test]
fn TestAnUnknownNameFromCodeIsStillAContractAndFails() {
    let mut catalog: Catalog = BTreeMap::new();
    catalog.insert(
        "ollama".into(),
        Box::new(|| Ok(ready_stub("ollama", "qwen3.5:4b") as Arc<dyn Provider>)),
    );

    let err = resolve(
        &Selection {
            names: vec!["telepathy".into()],
            source: Source::Code,
            file: String::new(),
            key: String::new(),
        },
        &catalog,
    )
    .err()
    .expect("code selection with unknown provider must fail");
    assert!(err.contains("telepathy") && err.contains("ollama"), "{err}");
}

#[test]
fn TestADuplicateInTheOrderIsAnError() {
    let mut catalog: Catalog = BTreeMap::new();
    catalog.insert(
        "ollama".into(),
        Box::new(|| Ok(ready_stub("ollama", "qwen3.5:4b") as Arc<dyn Provider>)),
    );

    let err = resolve(
        &Selection {
            names: vec!["ollama".into(), "ollama".into()],
            source: Source::Config,
            file: String::new(),
            key: String::new(),
        },
        &catalog,
    )
    .err()
    .expect("duplicate must fail");
    assert!(err.contains("ollama"), "{err}");
}

#[test]
fn TestTheDefaultOrderEndsInTheProviderThatCanExistAnywhere() {
    let missing = |_: &str| -> Result<String, String> { Err("missing".into()) };
    let order = default_order(Some(&missing));
    assert!(!order.is_empty());
    assert_eq!(order.last().map(String::as_str), Some(NAME_OLLAMA));
}

#[test]
fn TestFailedFactoryDefaultIncludesMissingBinaryDiagnostics() {
    let cascade = Cascade {
        providers: vec![not_ready_stub(
            "ollama",
            "Ollama does not answer",
            "start it",
        )],
        fallback_diagnostics: vec![Attempt {
            name: NAME_CLAUDE.into(),
            ready: false,
            model_id: String::new(),
            reason: "claude binary not found in PATH".into(),
            action: "install Claude Code or put `claude` on PATH".into(),
        }],
        ..Default::default()
    };
    let (chosen, attempts) = cascade.pick();
    assert!(chosen.is_none());
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[1].reason, "claude binary not found in PATH");
}

#[test]
fn TestNoneDisablesTheModelWithoutBeingAnUnknownName() {
    let resolved = resolve(
        &Selection {
            names: vec!["none".into()],
            source: Source::Env,
            file: String::new(),
            key: String::new(),
        },
        &BTreeMap::new(),
    )
    .unwrap();
    assert!(resolved.providers.is_empty());
    assert!(resolved.disabled);
}

#[test]
fn TestPickTakesTheFirstAvailableAndDeclaresWhyTheOthersAreNot() {
    let frontier = not_ready_stub(
        "codex",
        "there is no Codex session",
        "run `roca model check codex`",
    );
    let floor = ready_stub("ollama", "qwen3.5:4b");
    let cascade = Cascade {
        providers: vec![frontier, floor],
        ..Default::default()
    };
    let (chosen, attempts) = cascade.pick();
    let chosen = chosen.expect("must fall to floor");
    assert_eq!(chosen.name(), "ollama");
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].name, "codex");
    assert!(!attempts[0].ready);
    assert!(!attempts[0].reason.is_empty() && !attempts[0].action.is_empty());
    assert!(attempts[1].ready && attempts[1].model_id == "qwen3.5:4b");
}

#[test]
fn TestPickDoesNotAskTheOnesBehindTheChosenOne() {
    let first = ready_stub("codex", "gpt-5.6-luna");
    let second = ready_stub("ollama", "qwen3.5:4b");
    let cascade = Cascade {
        providers: vec![first, second],
        ..Default::default()
    };
    let (chosen, attempts) = cascade.pick();
    assert_eq!(chosen.unwrap().name(), "codex");
    assert_eq!(attempts.len(), 1);
}

#[test]
fn TestPickWithNobodyAvailableReturnsNothingAndTheWholeDiagnosis() {
    let cascade = Cascade {
        providers: vec![
            not_ready_stub(
                "codex",
                "there is no session",
                "run `roca model check codex`",
            ),
            not_ready_stub(
                "ollama",
                "Ollama does not answer",
                "start it with `ollama serve`",
            ),
        ],
        ..Default::default()
    };
    let (chosen, attempts) = cascade.pick();
    assert!(chosen.is_none());
    assert_eq!(attempts.len(), 2);
}

#[test]
fn TestChatIsBoundedByTheDeclaredTimeout() {
    let mut slow = Arc::try_unwrap(ready_stub("slow", "m")).ok().unwrap();
    slow.delay = Duration::from_secs(2);
    let slow: Arc<dyn Provider> = Arc::new(slow);
    let cascade = Cascade {
        providers: vec![Arc::clone(&slow)],
        timeout: Duration::from_millis(30),
        ..Default::default()
    };
    let start = Instant::now();
    let err = cascade.chat(slow.as_ref(), &ChatRequest::default());
    let elapsed = start.elapsed();
    assert!(err.is_err(), "request past budget must fail");
    assert!(
        elapsed < Duration::from_secs(1),
        "timeout did not bound: {elapsed:?}"
    );
}

#[test]
fn TestChatReturnsWhatTheProviderAnswered() {
    let mut answering = Arc::try_unwrap(ready_stub("ollama", "qwen3.5:4b"))
        .ok()
        .unwrap();
    answering.answers = vec!["SELECT 1".into()];
    let answering: Arc<dyn Provider> = Arc::new(answering);
    let cascade = Cascade {
        providers: vec![Arc::clone(&answering)],
        timeout: Duration::from_secs(1),
        ..Default::default()
    };
    let res = cascade
        .chat(answering.as_ref(), &ChatRequest::default())
        .unwrap();
    assert_eq!(res.content, "SELECT 1");
    assert!(res.latency_ms >= 0);
}

#[test]
fn TestCascadeModelsListsEachProviderAndMarksTheSelected() {
    let mut codex = Arc::try_unwrap(ready_stub("codex", "gpt-5.6-luna"))
        .ok()
        .unwrap();
    codex.models_list = vec!["gpt-5.6-luna".into()];
    let mut ollama = Arc::try_unwrap(ready_stub("ollama", "qwen3.5:4b"))
        .ok()
        .unwrap();
    ollama.models_list = vec!["qwen3.5:4b".into(), "gemma4:12b".into()];
    let cascade = Cascade {
        providers: vec![Arc::new(codex), Arc::new(ollama)],
        ..Default::default()
    };
    let listings = cascade.models();
    assert_eq!(listings.len(), 2);
    assert_eq!(listings[0].name, "codex");
    assert_eq!(listings[0].selected, "gpt-5.6-luna");
    assert!(listings[0].ready && listings[0].models.len() == 1);
    assert_eq!(listings[1].selected, "qwen3.5:4b");
    assert_eq!(listings[1].models.len(), 2);
}

#[test]
fn TestCascadeModelsCarriesTheReasonWhenAProviderIsUnreachable() {
    let down = not_ready_stub("codex", "there is no Codex session", "");
    let cascade = Cascade {
        providers: vec![down],
        ..Default::default()
    };
    let listings = cascade.models();
    assert_eq!(listings.len(), 1);
    assert!(!listings[0].ready);
    assert!(!listings[0].reason.is_empty());
}

#[test]
fn TestAProviderThatFailsToBuildIsAWarningAndNotACrash() {
    let mut catalog: Catalog = BTreeMap::new();
    catalog.insert("broken".into(), Box::new(|| Err("no api_key".into())));
    catalog.insert(
        "ollama".into(),
        Box::new(|| Ok(ready_stub("ollama", "qwen3.5:4b") as Arc<dyn Provider>)),
    );
    let resolved = resolve(
        &Selection {
            names: vec!["broken".into(), "ollama".into()],
            source: Source::Config,
            file: String::new(),
            key: String::new(),
        },
        &catalog,
    )
    .unwrap();
    assert_eq!(resolved.providers.len(), 1);
    assert_eq!(resolved.warnings.len(), 1);
    assert!(resolved.warnings[0].contains("no api_key"));
}

// =========================================================================
// localbinary_test.go (6 tests)
// =========================================================================

#[test]
fn TestLocalBinaryAnswersPlainTextAndJSON() {
    #[cfg(unix)]
    {
        let mut env = EnvGuard::lock();
        let cases: &[(&str, &str, &[&str], &str, &str)] = &[
            (
                "plain stdout",
                "",
                &["binary", "{prompt}", "--model", "{model}"],
                "",
                "plain answer",
            ),
            (
                "JSON input flag with plain stdout",
                "",
                &["binary", "--input-format", "json"],
                "",
                "plain answer",
            ),
            (
                "JSON result envelope",
                "json",
                &[
                    "binary",
                    "-p",
                    "--output-format",
                    "json",
                    "--model",
                    "{model}",
                ],
                "json",
                "SELECT 1",
            ),
        ];
        for (name, mode, cmd_tpl, fmt, want) in cases {
            env.set("FAKE_PROVIDER_MODE", mode);
            let lab = Lab::new("lb-ans");
            let mut command: Vec<String> = cmd_tpl.iter().map(|s| s.to_string()).collect();
            command[0] = write_fake_binary(&lab);
            let mut vars = BTreeMap::new();
            vars.insert("model".into(), "fixture-model".into());
            let binary = LocalBinary::new(LocalBinaryConfig {
                name: "fixture".into(),
                command,
                model: "fixture-model".into(),
                variables: vars,
                work_dir: lab.path().display().to_string(),
                response_format: (*fmt).into(),
                ..Default::default()
            })
            .unwrap();
            let ans = binary
                .chat(
                    &ChatRequest {
                        messages: vec![Message {
                            role: ROLE_USER.into(),
                            content: "question".into(),
                        }],
                        max_tokens: 0,
                    },
                    Duration::from_secs(5),
                )
                .unwrap();
            assert_eq!(ans.content, *want, "case {name}");
        }
    }
}

#[test]
fn TestLocalBinaryFailuresAreBoundedAndNamed() {
    #[cfg(unix)]
    {
        let mut env = EnvGuard::lock();
        let cases: &[(&str, &str, Duration, &str)] = &[
            (
                "non-zero exit",
                "failure",
                Duration::ZERO,
                "synthetic failure",
            ),
            ("malformed JSON", "malformed", Duration::ZERO, "valid JSON"),
            ("timeout", "timeout", Duration::from_millis(30), "timed out"),
            ("output limit", "oversized", Duration::ZERO, "output limit"),
        ];
        for (name, mode, timeout, want) in cases {
            env.set("FAKE_PROVIDER_MODE", mode);
            let lab = Lab::new("lb-fail");
            let mut vars = BTreeMap::new();
            vars.insert("model".into(), "fixture-model".into());
            let binary = LocalBinary::new(LocalBinaryConfig {
                name: "fixture".into(),
                command: vec![
                    write_fake_binary(&lab),
                    "--output-format".into(),
                    "json".into(),
                ],
                model: "fixture-model".into(),
                variables: vars,
                work_dir: lab.path().display().to_string(),
                timeout: *timeout,
                response_format: "json".into(),
                ..Default::default()
            })
            .unwrap();
            let effective = if timeout.is_zero() {
                Duration::from_secs(5)
            } else {
                *timeout
            };
            let err = binary
                .chat(&ChatRequest::default(), effective)
                .expect_err(name);
            assert!(
                err.contains(want),
                "case {name}: error {err:?} does not contain {want:?}"
            );
        }
    }
}

#[test]
fn TestLocalBinaryRejectsAnUnknownResponseFormatByName() {
    let lab = Lab::new("lb-fmt");
    let err = LocalBinary::new(LocalBinaryConfig {
        name: "fixture".into(),
        command: vec!["fixture".into()],
        response_format: "yaml".into(),
        file: "/synthetic/config.toml".into(),
        work_dir: lab.path().display().to_string(),
        ..Default::default()
    })
    .expect_err("unknown response_format must be rejected");
    for piece in [
        "fixture",
        "response_format",
        "yaml",
        "/synthetic/config.toml",
    ] {
        assert!(err.contains(piece), "error missing {piece:?}: {err}");
    }
}

#[test]
fn TestLocalBinarySubstitutesEveryDeclaredProviderValue() {
    #[cfg(unix)]
    {
        let mut env = EnvGuard::lock();
        env.set("FAKE_PROVIDER_MODE", "arguments");
        let lab = Lab::new("lb-sub");
        let mut vars = BTreeMap::new();
        vars.insert("effort".into(), "high".into());
        vars.insert("thinking".into(), "false".into());
        let binary = LocalBinary::new(LocalBinaryConfig {
            name: "fixture".into(),
            command: vec![
                write_fake_binary(&lab),
                "--effort".into(),
                "{effort}".into(),
                "--thinking={thinking}".into(),
            ],
            variables: vars,
            work_dir: lab.path().display().to_string(),
            ..Default::default()
        })
        .unwrap();
        let ans = binary
            .chat(&ChatRequest::default(), Duration::from_secs(5))
            .unwrap();
        assert_eq!(ans.content, "--effort high --thinking=false");
    }
}

#[test]
fn TestLocalBinaryRejectsAnUnknownPlaceholderByName() {
    let lab = Lab::new("lb-ph");
    let err = LocalBinary::new(LocalBinaryConfig {
        name: "fixture".into(),
        command: vec!["fixture".into(), "{effort}".into()],
        file: "/synthetic/config.toml".into(),
        work_dir: lab.path().display().to_string(),
        ..Default::default()
    })
    .expect_err("unknown placeholder must be rejected");
    for piece in ["fixture", "{effort}", "/synthetic/config.toml"] {
        assert!(err.contains(piece), "error missing {piece:?}: {err}");
    }
}

#[test]
fn TestLocalBinaryReportsAMissingExecutable() {
    let lab = Lab::new("lb-miss");
    let binary = LocalBinary::new(LocalBinaryConfig {
        name: "fixture".into(),
        command: vec!["roca-definitely-absent-binary".into()],
        model: "fixture-model".into(),
        work_dir: lab.path().display().to_string(),
        ..Default::default()
    })
    .unwrap();
    let r = binary.ready(Duration::from_secs(1));
    assert!(!r.ready);
    assert!(r.reason.contains("not found") && r.action.contains("PATH"));
    assert_eq!(
        r.reason,
        "roca-definitely-absent-binary binary not found in PATH"
    );
}

// =========================================================================
// lookpath_test.go (3 tests)
// =========================================================================

fn isolated_lookpath_home(lab: &Lab, env: &mut EnvGuard) -> std::path::PathBuf {
    env.set("HOME", &lab.path().display().to_string());
    env.set("USERPROFILE", &lab.path().display().to_string());
    env.set("PATH", "/synthetic/empty-path");
    let bin = lab.join(".local").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    bin
}

#[test]
fn TestLookPathFindsAWellKnownBinWhenPATHMisses() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("lp-wk");
    let _bin = isolated_lookpath_home(&lab, &mut env);
    let tool = lab.write_exec(
        std::path::Path::new(".local")
            .join("bin")
            .join("cursor-agent"),
        "#!/bin/sh\n",
    );

    let got = look_path("cursor-agent").unwrap();
    assert_eq!(got, tool.display().to_string());
    assert!(binary_on_path(None, "cursor-agent"));
}

#[test]
fn TestLookPathDoesNotInventAMissingBinary() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("lp-miss");
    isolated_lookpath_home(&lab, &mut env);
    assert!(look_path("cursor-agent-missing-fixture").is_err());
}

#[test]
fn TestLookPathDoesNotReinterpretAnExplicitCommandPath() {
    let mut env = EnvGuard::lock();
    let lab = Lab::new("lp-explicit");
    let _bin = isolated_lookpath_home(&lab, &mut env);
    lab.write_exec(
        std::path::Path::new(".local").join("bin").join("claude"),
        "#!/bin/sh\n",
    );
    assert!(look_path("./claude").is_err());
}

// =========================================================================
// probe_test.go (1 test)
// =========================================================================

struct ProbeRecorder {
    err: Option<String>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl Provider for ProbeRecorder {
    fn name(&self) -> &str {
        "fake"
    }
    fn model_id(&self) -> &str {
        "fake-model"
    }
    fn ready(&self, _timeout: Duration) -> Readiness {
        Readiness {
            ready: true,
            model_id: "fake-model".into(),
            reason: String::new(),
            action: String::new(),
        }
    }
    fn models(&self, _timeout: Duration) -> ModelReport {
        ModelReport {
            ready: true,
            models: vec!["fake-model".into()],
            reason: String::new(),
        }
    }
    fn chat(&self, req: &ChatRequest, _timeout: Duration) -> Result<ChatResponse, String> {
        self.requests.lock().unwrap().push(req.clone());
        match &self.err {
            Some(e) => Err(e.clone()),
            None => Ok(ChatResponse::default()),
        }
    }
}

#[test]
fn TestProbeModelUsesOneRealMinimalRequest() {
    // success
    let ok_fake = ProbeRecorder {
        err: None,
        requests: Mutex::new(Vec::new()),
    };
    probe_model(&ok_fake, Duration::from_secs(1)).unwrap();
    let reqs = ok_fake.requests.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].max_tokens, 1);
    assert_eq!(reqs[0].messages.len(), 1);
    assert_eq!(reqs[0].messages[0].role, ROLE_USER);

    // provider rejection
    let msg = r#"server said: model "fake-model" is not available"#;
    let err_fake = ProbeRecorder {
        err: Some(msg.into()),
        requests: Mutex::new(Vec::new()),
    };
    let got =
        probe_model(&err_fake, Duration::from_secs(1)).expect_err("must return provider error");
    assert_eq!(got, msg);
    assert_eq!(err_fake.requests.lock().unwrap().len(), 1);
}

// =========================================================================
// catalog_test.go (8 tests)
// =========================================================================

#[test]
fn TestFactoryOrderUsesDetectedCLIsThenOllama() {
    let cases: &[(&str, &[&str], &str)] = &[
        ("none", &[], "ollama"),
        ("codex", &["codex"], "codex,ollama"),
        ("both", &["claude", "codex"], "claude,codex,ollama"),
    ];
    for (name, detected, want) in cases {
        let lab = Lab::new("cat-fact");
        let mut s = settings_for(&lab, "");
        s.look_path = Some(fake_look_path(detected));
        let cascade = build_cascade(&s).unwrap();
        let got = provider_names(&cascade.providers).join(",");
        assert_eq!(got, *want, "case {name}");
        assert!(cascade.factory_default, "case {name}");
    }
}

#[test]
fn TestConfiguredOrderWinsAndUnknownProvidersDegrade() {
    let lab = Lab::new("cat-cfg");
    let mut s = settings_for(
        &lab,
        "[models]\norder = [\"retired\", \"ollama\", \"codex\"]\n\
         [models.codex]\ncommnad = [\"codex\"]\n\
         [models.fixture]\ncommand = [\"fixture-agent\", \"{tone}\"]\ntone = \"dry\"\n",
    );
    s.look_path = Some(fake_look_path(&["codex"]));
    let cascade = build_cascade(&s).unwrap();
    assert_eq!(provider_names(&cascade.providers).join(","), "ollama,codex");
    let warnings = cascade.warnings.join("\n");
    assert!(warnings.contains("provider \"retired\""), "{warnings}");
    assert!(
        warnings.contains("Available providers: claude, codex, fixture, ollama"),
        "{warnings}"
    );
    assert!(warnings.contains("models.codex.commnad"), "{warnings}");
    assert!(!warnings.contains("models.fixture.tone"), "{warnings}");
}

#[test]
fn TestRetiredCredentialConfigurationsNeverCrashAndDegradeHonestly() {
    let mut env = EnvGuard::lock();
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "OAuth-backed Codex",
            "[models]\norder = [\"codex\"]\n[models.codex]\nbase_url = \"https://chatgpt.com/backend-api/codex\"\napi_key = \"legacy-secret\"\n",
            "",
            "is ignored; accept or decline the migration proposal",
        ),
        (
            "API-key provider",
            "[models]\norder = [\"xai\", \"ollama\"]\n[models.xai]\napi_key = \"legacy-secret\"\n",
            NAME_OLLAMA,
            "provider \"xai\"",
        ),
        (
            "vestigial key beside a declared command",
            "[models]\norder = [\"codex\"]\n[models.codex]\ncommand = [\"synthetic-codex\", \"exec\"]\napi_key = \"legacy-secret\"\nmodel = \"gpt-preserved\"\n",
            NAME_CODEX,
            "belongs to a retired HTTP/credential transport",
        ),
    ];
    for (name, body, want_provider, want_warning) in cases {
        let lab = Lab::new("cat-ret");
        env.set("PATH", &lab.path().display().to_string());
        let mut s = settings_for(&lab, body);
        s.look_path = Some(fake_look_path(&["codex"]));
        let cascade = build_cascade(&s).unwrap();
        if want_provider.is_empty() {
            assert!(
                cascade.providers.is_empty(),
                "case {name}: want honest degradation"
            );
        } else {
            assert_eq!(cascade.providers.len(), 1, "case {name}");
            assert_eq!(cascade.providers[0].name(), *want_provider, "case {name}");
        }
        let warnings = cascade.warnings.join("\n");
        assert!(
            warnings.contains(want_warning),
            "case {name}: warnings = {warnings:?}, want {want_warning:?}"
        );
    }
}

#[test]
fn TestCustomCommandProviderRemainsSupported() {
    for (raw, resolved) in [("fixture", "fixture"), ("my_agent", "my-agent")] {
        let lab = Lab::new("cat-custom");
        let body = format!(
            "[models]\norder = [\"{raw}\"]\n[models.{raw}]\n\
             command = [\"fixture-agent\", \"{{prompt}}\"]\nmodel = \"fixture-model\"\n\
             models = [\"fixture-model\", \"fixture-other\"]\n"
        );
        let s = settings_for(&lab, &body);
        let cascade = build_cascade(&s).unwrap();
        assert_eq!(cascade.providers.len(), 1);
        assert_eq!(cascade.providers[0].name(), resolved);
        assert_eq!(cascade.providers[0].model_id(), "fixture-model");
        assert_eq!(
            s.file.models.providers.get(resolved).unwrap().table_name,
            raw
        );
        let choices = cascade.providers[0].model_choices().unwrap_or_default();
        assert!(choices.iter().any(|c| c == "fixture-other"), "{choices:?}");
        assert!(
            !cascade
                .warnings
                .join("\n")
                .contains(&format!("models.{raw}.models"))
        );
    }
}

#[test]
fn TestDeclaredModelsWidenAShippedPresetCatalogue() {
    let lab = Lab::new("cat-widen");
    let s = settings_for(
        &lab,
        "[models]\norder = [\"claude\"]\n[models.claude]\nmodel = \"sonnet\"\nmodels = [\"claude-opus-5\"]\n",
    );
    let cascade = build_cascade(&s).unwrap();
    assert_eq!(cascade.providers.len(), 1);
    let choices = cascade.providers[0].model_choices().unwrap_or_default();
    for want in ["sonnet", "opus", "haiku", "claude-opus-5"] {
        assert!(
            choices.iter().any(|c| c == want),
            "catalogue {choices:?} omits {want:?}"
        );
    }
}

#[test]
fn TestEnvironmentOrderIsAnImmediateContract() {
    let lab = Lab::new("cat-env");
    let mut s = settings_for(&lab, "[models]\norder = [\"ollama\"]\n");
    s.env = Some(Arc::new(|key: &str| {
        if key == ENV_ORDER {
            "codex,ollama".to_string()
        } else {
            String::new()
        }
    }));
    let cascade = build_cascade(&s).unwrap();
    assert_eq!(provider_names(&cascade.providers).join(","), "codex,ollama");

    s.env = Some(Arc::new(|_| "retired".to_string()));
    let err = build_cascade(&s)
        .err()
        .expect("unknown env provider must fail");
    assert!(err.contains("does not know"), "{err}");
}

#[test]
fn TestDisabledEmptyAndBudgetedOrders() {
    for (body, want_providers, want_disabled) in [
        ("[models]\norder = []\n", 0usize, false),
        ("[models]\norder = [\"off\"]\n", 0usize, true),
    ] {
        let lab = Lab::new("cat-dis");
        let cascade = build_cascade(&settings_for(&lab, body)).unwrap();
        assert_eq!(cascade.providers.len(), want_providers);
        assert_eq!(cascade.disabled, want_disabled);
    }
    let lab = Lab::new("cat-bud");
    let cascade = build_cascade(&settings_for(
        &lab,
        "[models]\norder = [\"ollama\"]\ntimeout_ms = 1250\nprobe_ms = 75\n",
    ))
    .unwrap();
    assert_eq!(cascade.timeout, Duration::from_millis(1250));
    assert_eq!(cascade.probe, Duration::from_millis(75));
}

#[test]
fn TestModelsAndInterpretationOrderUseOnlySupportedTransports() {
    let lab = Lab::new("cat-ord");
    let mut s = settings_for(
        &lab,
        "[models]\norder = [\"codex\"]\ninterpret_order = [\"retired\", \"ollama\"]\n\
         explore_order = [\"codex\"]\n[models.codex]\nmodel = \"gpt-configured\"\n",
    );
    s.look_path = Some(fake_look_path(&["codex"]));
    let main = build_cascade(&s).unwrap();
    assert_eq!(main.providers[0].model_id(), "gpt-configured");

    let interpreters = build_interpret_cascade(&s).unwrap();
    assert_eq!(provider_names(&interpreters.providers).join(","), "ollama");
    assert!(interpreters.warnings.join("\n").contains("retired"));

    let explorers = build_explore_cascade(&s).unwrap();
    assert_eq!(provider_names(&explorers.providers).join(","), "codex");
}

// =========================================================================
// text_test.go (1 test)
// =========================================================================

#[test]
fn TestCleanProse() {
    let prose = "The details:\n```\nfixture\n```\nand 23 subscribers.";
    for (raw, want) in [
        (prose, prose),
        (
            "<think>\nrows\n</think>\nThe channel has 23 subscribers.",
            "The channel has 23 subscribers.",
        ),
        ("The memory ends here;", "The memory ends here;"),
    ] {
        assert_eq!(clean_prose(raw), want);
    }
}

// =========================================================================
// ollama_test.go (11 tests)
// =========================================================================

fn ollama_posted(
    req: ChatRequest,
    answer: &str,
    tune: impl FnOnce(&mut OllamaConfig),
) -> (ChatResponse, JsonValue) {
    let posted = Arc::new(Mutex::new(JsonValue::Null));
    let posted_cb = Arc::clone(&posted);
    let ans = answer.to_string();
    let srv = FakeHttpServer::start(Arc::new(move |_method, _path, body| {
        *posted_cb.lock().unwrap() = serde_json::from_str(body).unwrap_or(JsonValue::Null);
        (
            200,
            serde_json::json!({"message": {"content": ans}}).to_string(),
        )
    }));
    let mut cfg = OllamaConfig {
        base_url: srv.url.clone(),
        model: DEFAULT_OLLAMA_MODEL.into(),
        ..Default::default()
    };
    tune(&mut cfg);
    let res = Ollama::new(cfg).chat(&req, Duration::from_secs(5)).unwrap();
    let body = posted.lock().unwrap().clone();
    (res, body)
}

#[test]
fn TestOllamaIsReadyWhenItAnswersAndCarriesTheModel() {
    let srv = FakeHttpServer::ollama(
        vec!["qwen3.5:4b".into(), "gemma4:12b".into()],
        String::new(),
    );
    let ollama = Ollama::new(OllamaConfig {
        base_url: srv.url.clone(),
        model: "qwen3.5:4b".into(),
        ..Default::default()
    });
    let r = ollama.ready(Duration::from_secs(2));
    assert!(r.ready, "{r:?}");
    assert_eq!(r.model_id, "qwen3.5:4b");
}

#[test]
fn TestOllamaWithoutTheModelDownloadedNamesTheExactCommand() {
    let srv = FakeHttpServer::ollama(vec!["gemma4:12b".into()], String::new());
    let ollama = Ollama::new(OllamaConfig {
        base_url: srv.url.clone(),
        model: "qwen3.5:4b".into(),
        ..Default::default()
    });
    let r = ollama.ready(Duration::from_secs(2));
    assert!(!r.ready);
    assert!(r.action.contains("ollama pull qwen3.5:4b"), "{}", r.action);
    assert!(r.reason.contains("qwen3.5:4b"), "{}", r.reason);
}

#[test]
fn TestOllamaThatDoesNotAnswerNamesHowToStartIt() {
    let ollama = Ollama::new(OllamaConfig {
        base_url: "http://127.0.0.1:1".into(),
        model: "qwen3.5:4b".into(),
        ..Default::default()
    });
    let r = ollama.ready(Duration::from_secs(2));
    assert!(!r.ready);
    assert!(r.action.contains("ollama serve"), "{}", r.action);
    assert!(r.reason.contains("127.0.0.1:1"), "{}", r.reason);
}

#[test]
fn TestOllamaChatReturnsTheRawContent() {
    let raw = "<think>counting</think>\n```sql\nSELECT count(*) FROM memories LIMIT 1\n```";
    let srv = FakeHttpServer::ollama(vec!["qwen3.5:4b".into()], raw.into());
    let ollama = Ollama::new(OllamaConfig {
        base_url: srv.url.clone(),
        model: "qwen3.5:4b".into(),
        ..Default::default()
    });
    let res = ollama
        .chat(
            &ChatRequest {
                messages: vec![Message {
                    role: ROLE_USER.into(),
                    content: "how many memories are there".into(),
                }],
                max_tokens: 0,
            },
            Duration::from_secs(2),
        )
        .unwrap();
    assert_eq!(res.content, raw);
    assert_eq!(res.provider, NAME_OLLAMA);
    assert_eq!(res.model_id, "qwen3.5:4b");
    let hits = srv.hits.lock().unwrap();
    assert!(hits.iter().any(|(_, p, _)| p == "/api/chat"));
    // Non-streaming chat must not set stream: true.
    for (_, p, body) in hits.iter() {
        if p == "/api/chat" {
            let v: JsonValue = serde_json::from_str(body).unwrap();
            assert_eq!(v.get("stream").and_then(|s| s.as_bool()), Some(false));
        }
    }
}

#[test]
fn TestOllamaDefaultsToTheModelTheProductShipsWith() {
    assert_eq!(
        Ollama::new(OllamaConfig::default()).model_id(),
        DEFAULT_OLLAMA_MODEL
    );
    assert_eq!(DEFAULT_OLLAMA_MODEL, "qwen3.5:4b");
}

#[test]
fn TestOllamaBaseURLAcceptsAHostWithoutAScheme() {
    let ollama = Ollama::new(OllamaConfig {
        base_url: "localhost:11434".into(),
        ..Default::default()
    });
    assert_eq!(ollama.base_url(), "http://localhost:11434");
}

#[test]
fn TestOllamaModelsListsTheDownloadedModels() {
    let srv = FakeHttpServer::ollama(
        vec!["qwen3.5:4b".into(), "gemma4:12b".into()],
        String::new(),
    );
    let ollama = Ollama::new(OllamaConfig {
        base_url: srv.url.clone(),
        model: "qwen3.5:4b".into(),
        ..Default::default()
    });
    let report = ollama.models(Duration::from_secs(2));
    assert!(report.ready, "{report:?}");
    assert_eq!(report.models.join(","), "qwen3.5:4b,gemma4:12b");
}

#[test]
fn TestOllamaModelsNamesTheReasonWhenNothingAnswers() {
    let ollama = Ollama::new(OllamaConfig {
        base_url: "http://127.0.0.1:1".into(),
        model: "qwen3.5:4b".into(),
        ..Default::default()
    });
    let report = ollama.models(Duration::from_secs(2));
    assert!(!report.ready && report.models.is_empty());
    assert!(report.reason.contains("127.0.0.1:1"), "{}", report.reason);
}

#[test]
fn TestOllamaChatOnAServerThatFailsSaysSoWithoutATraceback() {
    let srv = FakeHttpServer::start(Arc::new(|_, _, _| {
        (500, "model runner crashed".to_string())
    }));
    let ollama = Ollama::new(OllamaConfig {
        base_url: srv.url.clone(),
        model: "qwen3.5:4b".into(),
        ..Default::default()
    });
    let err = ollama
        .chat(&ChatRequest::default(), Duration::from_secs(2))
        .expect_err("500 must fail");
    assert!(err.contains("500"), "{err}");
}

#[test]
fn TestOllamaStreamsAnswerChunksAsTheyArrive() {
    let srv = FakeHttpServer::start(Arc::new(|_, _, body| {
        let req: JsonValue = serde_json::from_str(body).unwrap();
        assert_eq!(
            req.get("stream").and_then(|v| v.as_bool()),
            Some(true),
            "streaming request disabled Ollama stream"
        );
        (
            200,
            "{\"message\":{\"content\":\"first \"},\"done\":false}\n\
             {\"message\":{\"content\":\"words\"},\"done\":true}\n"
                .to_string(),
        )
    }));
    let mut chunks = Vec::new();
    let res = Ollama::new(OllamaConfig {
        base_url: srv.url.clone(),
        ..Default::default()
    })
    .chat_stream(
        &ChatRequest::default(),
        Duration::from_secs(2),
        &mut |delta| chunks.push(delta.to_string()),
    )
    .unwrap();
    assert_eq!(chunks.join("|"), "first |words");
    assert_eq!(res.content, "first words");
}

#[test]
fn TestOllamaAsksWithoutThinkingUnlessTheOperatorTurnsItOn() {
    let cases: &[(&str, Option<bool>, bool)] = &[
        ("off by default", None, false),
        ("off when the operator says so", Some(false), false),
        ("on when the operator asks for it", Some(true), true),
    ];
    for (name, setting, want) in cases {
        let (_, posted) = ollama_posted(
            ChatRequest {
                messages: vec![Message {
                    role: ROLE_USER.into(),
                    content: "interpret these rows".into(),
                }],
                max_tokens: 0,
            },
            "ok",
            |c| {
                if let Some(t) = setting {
                    c.think = *t;
                }
            },
        );
        let think = posted.get("think").and_then(|v| v.as_bool());
        assert_eq!(think, Some(*want), "case {name}: {posted}");
    }
}

// =========================================================================
// sql_length_test.go (2 tests)
// =========================================================================

fn long_sql_select() -> String {
    let mut out = String::new();
    for i in 0..48 {
        if i > 0 {
            out.push_str("UNION ALL\n");
        }
        out.push_str(&format!(
            "SELECT COALESCE(plugin_{i}.receipts.title, plugin_{i}.receipts.body, plugin_{i}.receipts.note, plugin_{i}.receipts.path, plugin_{i}.receipts.label) AS text, 'plugin-{i}' AS \"database\" FROM plugin_{i}.receipts\n"
        ));
    }
    out.push_str("LIMIT 10");
    out
}

#[test]
fn TestALongSelectSurvivesEveryProviderPathIntact() {
    const RETIRED_SQL_TOKEN_CAP: usize = 500;
    let sql = long_sql_select();
    assert!(sql.matches(' ').count() + 1 > RETIRED_SQL_TOKEN_CAP);

    // 1. HTTP Ollama omits optional num_predict and returns the full statement.
    let (res, posted) = ollama_posted(
        ChatRequest {
            messages: vec![Message {
                role: ROLE_USER.into(),
                content: "latest handoff for synthetic-orchid".into(),
            }],
            max_tokens: 0,
        },
        &sql,
        |_| {},
    );
    assert_eq!(res.content, sql);
    let options = posted.get("options").and_then(|v| v.as_object()).unwrap();
    assert!(!options.contains_key("num_predict"), "{options:?}");

    // 2. HTTP Ollama still sends the probe's one-token cap.
    let (_, posted) = ollama_posted(
        ChatRequest {
            messages: vec![Message {
                role: ROLE_USER.into(),
                content: "Reply with one character.".into(),
            }],
            max_tokens: 1,
        },
        "x",
        |_| {},
    );
    let options = posted.get("options").and_then(|v| v.as_object()).unwrap();
    assert_eq!(options.get("num_predict").and_then(|v| v.as_u64()), Some(1));

    // 3. CLI LocalBinary returns the full statement intact.
    #[cfg(unix)]
    {
        let mut env = EnvGuard::lock();
        env.set("FAKE_PROVIDER_MODE", "longsql");
        env.set("FAKE_PROVIDER_SQL", &sql);
        let lab = Lab::new("sql-len");
        let binary = LocalBinary::new(LocalBinaryConfig {
            name: "fixture".into(),
            command: vec![write_fake_binary(&lab)],
            model: "fixture-model".into(),
            work_dir: lab.path().display().to_string(),
            ..Default::default()
        })
        .unwrap();
        let ans = binary
            .chat(
                &ChatRequest {
                    messages: vec![Message {
                        role: ROLE_USER.into(),
                        content: "latest handoff for synthetic-orchid".into(),
                    }],
                    max_tokens: 0,
                },
                Duration::from_secs(5),
            )
            .unwrap();
        assert_eq!(ans.content, sql);
    }
}

#[test]
fn TestShippedCLIPresetsDoNotCapGenerationLength() {
    let banned = [
        "max-tokens",
        "max_tokens",
        "num_predict",
        "max-output",
        "max_output",
    ];
    for name in command_preset_names() {
        let preset = command_preset(name).unwrap();
        let joined = preset.command.join(" ");
        for flag in banned {
            assert!(
                !joined.contains(flag),
                "preset {name} still passes {flag}: {joined}"
            );
        }
    }
}

// =========================================================================
// localprocess_group_test.go (1 test)
// =========================================================================

#[test]
fn TestRunLocalCommandCleansProcessGroupAfterLeaderExit() {
    #[cfg(unix)]
    {
        use crate::pg::provider::run_local_command_raw;
        let args = vec![
            "-c".to_string(),
            "sleep 30 & printf '%d' \"$$\"".to_string(),
        ];
        let out = run_local_command_raw(
            "/bin/sh",
            &args,
            None,
            None,
            Duration::from_millis(500),
            65536,
            65536,
        )
        .unwrap();
        let pgid: libc::pid_t = String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("process group id");
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            let rc = unsafe { libc::kill(-pgid, 0) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::ESRCH) {
                    return;
                }
            }
            if Instant::now() >= deadline {
                panic!("process group {pgid} survived command exit");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
