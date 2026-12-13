//! Ported Go tests from `internal/reconcile/reconcile_test.go` and
//! `internal/reconcile/registry_test.go` (5/5).

use std::collections::BTreeMap;
use std::fs;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;

use crate::pg::core::config::{ChangeKind, ConfigFile, ModelsConfig};
use crate::pg::reconcile::{
    Entry, PROPOSAL_RETIRED_PROVIDER, ReconcileContext, RunOptions, open, registry,
    remove_retired_credential, retired_provider_candidates, retired_provider_changes, run,
};

use super::support::Lab;

fn legacy_api_config() -> &'static str {
    "# keep\n[models]\norder = [\"xai\", \"ollama\"]\n\n[models.xai]\nbase_url = \"https://example.invalid\"\n\"api_key\" = \"legacy-secret\"\nmodel = \"grok-legacy\"\n"
}

fn legacy_oauth_config() -> &'static str {
    "# keep\n[models]\norder = [\"codex\", \"ollama\"]\n\n[models.codex]\nbase_url = \"https://synthetic.invalid/backend-api/codex\"\nmodel = \"gpt-preserved\"\n"
}

fn legacy_command_config() -> &'static str {
    "# keep\n[models]\norder = [\"codex\", \"ollama\"]\n\n[models.codex]\ncommand = [\"synthetic-codex\", \"exec\"]\n\"api_key\" = \"legacy-secret\"\nmodel = \"gpt-preserved\"\n"
}

fn retired_entries(entries: Vec<Entry>) -> Vec<Entry> {
    let prefix = format!("{PROPOSAL_RETIRED_PROVIDER}-");
    entries
        .into_iter()
        .filter(|e| e.id.starts_with(&prefix))
        .collect()
}

fn look_path_in(dir: PathBuf) -> Arc<dyn Fn(&str) -> Result<String, String> + Send + Sync> {
    Arc::new(move |name: &str| {
        let p = dir.join(name);
        match fs::metadata(&p) {
            Ok(m) if !m.is_dir() => Ok(p.display().to_string()),
            _ => Err("not found".to_string()),
        }
    })
}

#[test]
fn TestRetiredProviderChangesEveryDeclaredOrder() {
    let mut file = ConfigFile::default();
    file.models = ModelsConfig {
        explore_order: vec!["retired".to_string()],
        ..Default::default()
    };
    let candidates = retired_provider_candidates(&ReconcileContext::default(), &file);
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].name, "retired");

    let changes = retired_provider_changes("retired", "codex", &[]);
    let mut seen = std::collections::HashSet::new();
    for ch in &changes {
        if ch.table == "models" && ch.kind == ChangeKind::ReplaceListValue {
            seen.insert(ch.key.as_str());
        }
    }
    for key in ["order", "interpret_order", "explore_order"] {
        assert!(
            seen.contains(key),
            "retired provider remains in models.{key}"
        );
    }
}

#[test]
fn TestRetiredProviderFirstRunAcceptAndDeclinePaths() {
    struct Case<'a> {
        name: &'a str,
        provider: &'a str,
        body: &'a str,
        answer: &'a str,
        want_order: &'a str,
        want_alert: &'a str,
        credential_file: &'a str,
        binaries: &'a [&'a str],
        want_kept: &'a str,
        want_legacy: bool,
        preexisting_backups: bool,
    }
    let cases = [
        Case {
            name: "API key accept with CLI",
            provider: "xai",
            body: legacy_api_config(),
            answer: "y\n",
            want_order: "codex,ollama",
            want_alert: "migrate xai to codex",
            credential_file: "xai.key",
            binaries: &["codex"],
            want_kept: "",
            want_legacy: false,
            preexisting_backups: true,
        },
        Case {
            name: "API key decline with CLI",
            provider: "xai",
            body: legacy_api_config(),
            answer: "n\n",
            want_order: "xai,ollama",
            want_alert: "migrate xai to codex",
            credential_file: "xai.key",
            binaries: &["codex"],
            want_kept: "",
            want_legacy: true,
            preexisting_backups: false,
        },
        Case {
            name: "OAuth accept with CLI",
            provider: "codex",
            body: legacy_oauth_config(),
            answer: "yes\n",
            want_order: "codex,ollama",
            want_alert: "remove the retired codex authentication settings",
            credential_file: "codex.json",
            binaries: &["codex"],
            want_kept: r#"model = "gpt-preserved""#,
            want_legacy: false,
            preexisting_backups: false,
        },
        Case {
            name: "OAuth decline with CLI",
            provider: "codex",
            body: legacy_oauth_config(),
            answer: "no\n",
            want_order: "codex,ollama",
            want_alert: "remove the retired codex authentication settings",
            credential_file: "codex.json",
            binaries: &["codex"],
            want_kept: "",
            want_legacy: true,
            preexisting_backups: false,
        },
        Case {
            name: "API key accept without CLI",
            provider: "xai",
            body: legacy_api_config(),
            answer: "y\n",
            want_order: "ollama",
            want_alert: "drop xai",
            credential_file: "xai.key",
            binaries: &[],
            want_kept: "",
            want_legacy: false,
            preexisting_backups: false,
        },
        Case {
            name: "OAuth accept without CLI",
            provider: "codex",
            body: legacy_oauth_config(),
            answer: "y\n",
            want_order: "ollama",
            want_alert: "drop codex",
            credential_file: "codex.json",
            binaries: &[],
            want_kept: "",
            want_legacy: false,
            preexisting_backups: false,
        },
        Case {
            name: "explicit command accept with another CLI",
            provider: "codex",
            body: legacy_command_config(),
            answer: "y\n",
            want_order: "codex,ollama",
            want_alert: "remove the retired codex authentication settings",
            credential_file: "codex.json",
            binaries: &["claude"],
            want_kept: r#"command = ["synthetic-codex", "exec"]"#,
            want_legacy: false,
            preexisting_backups: false,
        },
    ];

    for tc in cases {
        let lab = Lab::new("reconcile-first");
        let bin = lab.join("bin");
        fs::create_dir_all(&bin).unwrap();
        for name in tc.binaries {
            lab.write_exec(bin.join(name), "fixture");
        }
        let cfg_path = lab.write("config.toml", tc.body);
        let mut recovery_backups = Vec::new();
        if tc.preexisting_backups {
            for suffix in [".roca.bak", ".roca.bak.2"] {
                let bp = PathBuf::from(format!("{}{suffix}", cfg_path.display()));
                fs::write(&bp, tc.body).unwrap();
                recovery_backups.push(bp.display().to_string());
            }
        }
        let cred_path = lab.write(
            PathBuf::from("credentials").join(tc.credential_file),
            "legacy-file-secret",
        );
        let mut cred_map = BTreeMap::new();
        cred_map.insert(tc.provider.to_string(), cred_path.display().to_string());

        let open_ctx = ReconcileContext {
            config_path: cfg_path.display().to_string(),
            look_path: Some(look_path_in(bin.clone())),
            retired_credential_paths: cred_map.clone(),
            ..Default::default()
        };
        let entries = retired_entries(open(&open_ctx, &registry()));
        assert_eq!(entries.len(), 1, "{}: entries={entries:?}", tc.name);
        assert!(
            entries[0].proposal.alert.contains(tc.want_alert),
            "{}: alert={:?}",
            tc.name,
            entries[0].proposal.alert
        );

        let mut input = Cursor::new(tc.answer.as_bytes().to_vec());
        let mut out = Vec::new();
        let run_ctx = ReconcileContext {
            version: "v2".to_string(),
            config_path: cfg_path.display().to_string(),
            stamp_path: lab.join("stamp.json").display().to_string(),
            look_path: Some(look_path_in(bin)),
            retired_credential_paths: cred_map,
            recovery_backup_paths: recovery_backups.clone(),
            ..Default::default()
        };
        let result = run(
            &run_ctx,
            &entries,
            RunOptions {
                interactive: true,
                list_all: false,
                input: &mut input,
                output: &mut out,
            },
        )
        .unwrap();
        let want_accepted = !tc.want_legacy;
        assert_eq!(
            result.accepted == 1,
            want_accepted,
            "{}: {result:?}",
            tc.name
        );

        let text = fs::read_to_string(&cfg_path).unwrap();
        let file = ConfigFile::load(&cfg_path.display().to_string()).unwrap();
        assert_eq!(
            file.models.order.unwrap_or_default().join(","),
            tc.want_order,
            "{}:\n{text}",
            tc.name
        );
        let has_legacy = text.contains("legacy-secret") || text.contains("base_url");
        if tc.body.contains("legacy-secret") {
            assert_eq!(has_legacy, tc.want_legacy, "{}:\n{text}", tc.name);
        }
        if tc.want_legacy && tc.body.contains("gpt-preserved") {
            assert!(
                text.contains(r#"model = "gpt-preserved""#),
                "{}:\n{text}",
                tc.name
            );
        }
        if tc.want_legacy {
            assert!(cred_path.exists(), "{}: declined cred removed", tc.name);
        } else {
            assert!(!cred_path.exists(), "{}: accepted cred survived", tc.name);
        }
        if !tc.want_legacy && tc.body.contains("legacy-secret") {
            let mut all_backups = recovery_backups;
            for ch in &result.changes {
                if !ch.backup.is_empty() {
                    all_backups.push(ch.backup.clone());
                }
            }
            for bp in all_backups {
                let btext = fs::read_to_string(&bp).unwrap();
                assert!(
                    !btext.contains("legacy-secret"),
                    "{}: secret in {bp}",
                    tc.name
                );
            }
        }
        if !tc.want_kept.is_empty() {
            assert!(
                text.contains(tc.want_kept),
                "{}: lost {}",
                tc.name,
                tc.want_kept
            );
        }
        assert!(
            text.contains("# keep"),
            "{}: operator comment lost",
            tc.name
        );
    }
}

#[test]
fn TestRetiredProviderNonTTYAlertIsOneLine() {
    let lab = Lab::new("reconcile-nontty");
    let path = lab.write("config.toml", legacy_api_config());
    let empty_bin = lab.join("empty-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    let mut input = Cursor::new(Vec::new());
    let mut out = Vec::new();
    let res = run(
        &ReconcileContext {
            version: "v2".into(),
            config_path: path.display().to_string(),
            stamp_path: lab.join("stamp.json").display().to_string(),
            look_path: Some(look_path_in(empty_bin)),
            ..Default::default()
        },
        &registry(),
        RunOptions {
            interactive: false,
            list_all: false,
            input: &mut input,
            output: &mut out,
        },
    )
    .unwrap();
    assert_eq!(res.offered, 1);
    assert_eq!(res.accepted, 0);
    let rendered = String::from_utf8(out).unwrap();
    assert_eq!(rendered.trim().lines().count(), 1, "alert={rendered:?}");
    assert!(rendered.starts_with("capability: "), "alert={rendered:?}");
}

#[test]
fn TestRetiredCredentialFilesRemainDiscoverableWithoutRetiringCommands() {
    let cases = [
        (
            "orphaned artifact",
            "xai",
            "xai.key",
            "[models]\norder = [\"codex\"]\n",
            false,
        ),
        (
            "explicit command",
            "codex",
            "codex.json",
            "[models]\norder = [\"codex\"]\n\n[models.codex]\ncommand = [\"custom-codex\", \"exec\"]\nmodel = \"gpt-current\"\n",
            true,
        ),
        (
            "shipped CLI preset",
            "codex",
            "codex.json",
            "[models]\norder = [\"codex\", \"ollama\"]\n\n[models.codex]\nmodel = \"gpt-preserved\"\n",
            false,
        ),
    ];

    for (name, provider, cred_file, body, want_cmd_alert) in cases {
        let lab = Lab::new("reconcile-cred");
        let path = lab.write("config.toml", body);
        let cred = lab.write(
            PathBuf::from("credentials").join(cred_file),
            "legacy-file-secret",
        );
        let empty_bin = lab.join("empty-bin");
        fs::create_dir_all(&empty_bin).unwrap();
        let mut creds = BTreeMap::new();
        creds.insert(provider.to_string(), cred.display().to_string());
        let ctx = ReconcileContext {
            version: "v2".into(),
            config_path: path.display().to_string(),
            stamp_path: lab.join("stamp.json").display().to_string(),
            look_path: Some(look_path_in(empty_bin)),
            retired_credential_paths: creds,
            ..Default::default()
        };
        let entries = retired_entries(open(&ctx, &registry()));
        assert_eq!(entries.len(), 1, "{name}: {entries:?}");
        assert_eq!(entries[0].retired_provider, provider);
        assert!(
            entries[0]
                .proposal
                .changes
                .as_deref()
                .unwrap_or(&[])
                .is_empty()
        );
        if want_cmd_alert {
            assert!(
                entries[0]
                    .proposal
                    .alert
                    .contains("command transport remains unchanged")
            );
        }
        let mut input = Cursor::new(b"y\n".to_vec());
        let mut out = Vec::new();
        let res = run(
            &ctx,
            &entries,
            RunOptions {
                interactive: true,
                list_all: false,
                input: &mut input,
                output: &mut out,
            },
        )
        .unwrap();
        assert_eq!(res.accepted, 1);
        assert!(res.changes.is_empty());
        assert_eq!(fs::read_to_string(&path).unwrap(), body);
        assert!(!cred.exists());
    }

    remove_retired_credential("").unwrap();
    let lab = Lab::new("reconcile-direct");
    let direct = lab.write("legacy.key", "legacy-secret");
    remove_retired_credential(&direct.display().to_string()).unwrap();
    assert!(lab.path().exists(), "non-credential parent removed");
}

#[test]
fn TestRetiredProviderEditsPreserveRawTableIdentity() {
    let lab = Lab::new("reconcile-raw");
    let bin = lab.join("bin");
    fs::create_dir_all(&bin).unwrap();
    lab.write_exec(bin.join("codex"), "fixture");
    let body = "[models]\norder = [\"open_router\", \"ollama\"]\n\n[models.open_router]\napi_key = \"legacy-secret\"\nmodel = \"legacy-model\"\n";
    let path = lab.write("config.toml", body);
    let ctx = ReconcileContext {
        version: "v2".into(),
        config_path: path.display().to_string(),
        stamp_path: lab.join("stamp.json").display().to_string(),
        look_path: Some(look_path_in(bin)),
        ..Default::default()
    };
    let entries = retired_entries(open(&ctx, &registry()));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].retired_provider, "open-router");
    let mut input = Cursor::new(b"y\n".to_vec());
    let mut out = Vec::new();
    let res = run(
        &ctx,
        &entries,
        RunOptions {
            interactive: true,
            list_all: false,
            input: &mut input,
            output: &mut out,
        },
    )
    .unwrap();
    assert_eq!(res.accepted, 1);
    let updated = fs::read_to_string(&path).unwrap();
    assert!(!updated.contains("open_router"));
    assert!(!updated.contains("legacy-secret"));
    let backup = fs::read_to_string(format!("{}.roca.bak", path.display())).unwrap();
    assert!(backup.contains("[models.open_router]"));
    assert!(!backup.contains("legacy-secret"));
}
