//! Command-line surface for `roca-playground` matching
//! `roca-playground/internal/cli` byte-for-byte.

pub mod commands;
pub mod diagnosis;
pub mod format;
pub mod helpers;
pub mod init_model;
pub mod model_validation;
pub mod models;
pub mod render;
pub mod spinner;
pub mod style;

use std::io::{Read, Write};
use std::sync::Arc;

use serde::Serialize;

use crate::cli::commands::{ExploreFlags, PlaygroundFlags, run_explore, run_playground};
use crate::cli::diagnosis::render_provider_diagnosis;
use crate::cli::helpers::reconciliation_context_for;
use crate::cli::model_validation::{ModelPickerFn, ModelValidationBackend};
use crate::cli::models::{run_model_check, run_model_set, run_models};
use crate::cli::render::print_json;
use crate::cli::style::{TermFd, is_terminal_fd};
use crate::core::config::{ConfigFile, ENV_CONFIG, ENV_DB_PATH, Paths, ResolveInput, go_quote};
use crate::core::db::{CoreService, DEFAULT_MAX_CHARS};
use crate::core::to_go_json_compact;
use crate::provider::{self, Cascade};
use crate::reconcile;
use crate::service::{DoctorReport, QueryResult, Service};

pub const EXIT_ERROR: i32 = 1;

#[derive(Debug, Clone, Default)]
pub struct Build {
    pub version: String,
    pub commit: String,
}

#[derive(Default)]
pub struct CliHooks<'a> {
    pub in_fd: Option<TermFd>,
    pub out_fd: Option<TermFd>,
    pub err_fd: Option<TermFd>,
    pub model_backend: Option<&'a dyn ModelValidationBackend>,
    pub model_picker: Option<ModelPickerFn>,
}

#[derive(Serialize)]
struct TransportWire {
    stderr: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    query: Option<QueryResult>,
    #[serde(skip_serializing_if = "String::is_empty")]
    cleaned_sql: String,
}

pub fn execute(
    build: Build,
    args: &[String],
    in_reader: &mut dyn Read,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    hooks: CliHooks<'_>,
) -> (i32, Result<(), String>) {
    let transport = args.first().is_some_and(|a| a == "--transport");
    let effective_args = if transport { &args[1..] } else { args };

    let mut diagnostics: Vec<u8> = Vec::new();
    let mut code = 0i32;
    let mut audit_query: Option<QueryResult> = None;

    let res = if transport {
        let mut inner_hooks = hooks;
        inner_hooks.err_fd = None;
        dispatch(
            &build,
            effective_args,
            in_reader,
            out,
            &mut diagnostics,
            &mut code,
            &mut audit_query,
            inner_hooks,
        )
    } else {
        dispatch(
            &build,
            effective_args,
            in_reader,
            out,
            err_out,
            &mut code,
            &mut audit_query,
            hooks,
        )
    };

    if transport {
        if let Err(err) = res {
            let _ = writeln!(diagnostics, "{err}");
            code = EXIT_ERROR;
        }
        let mut cleaned = String::new();
        let query = audit_query.map(|mut q| {
            cleaned = q.cleaned_sql.clone();
            q.rows.clear();
            q.columns.clear();
            q
        });
        let wire = TransportWire {
            stderr: String::from_utf8_lossy(&diagnostics).into_owned(),
            query,
            cleaned_sql: cleaned,
        };
        let encode_res = to_go_json_compact(&wire)
            .and_then(|s| writeln!(err_out, "{s}").map_err(|e| e.to_string()));
        return (code, encode_res);
    }

    match res {
        Ok(()) => (code, Ok(())),
        Err(e) => (1, Err(e)),
    }
}

pub fn resolve_paths(db_path: &str) -> Result<Paths, String> {
    let home = std::env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USERPROFILE").ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    Paths::resolve(ResolveInput {
        flag: db_path.to_string(),
        env: std::env::var(ENV_DB_PATH).unwrap_or_default(),
        home,
        config_env: std::env::var(ENV_CONFIG).unwrap_or_default(),
    })
}

pub fn build_providers(file: &ConfigFile, paths: &Paths) -> (Cascade, Cascade, Cascade) {
    let mk_settings = || provider::Settings {
        file: file.clone(),
        runner_dir: paths.runner.clone(),
        env: Some(Arc::new(|k| std::env::var(k).unwrap_or_default())),
        look_path: None,
    };
    let mut a = match provider::build_cascade(&mk_settings()) {
        Ok(c) => c,
        Err(e) => Cascade {
            warnings: vec![e],
            ..Default::default()
        },
    };
    let b = match provider::build_interpret_cascade(&mk_settings()) {
        Ok(c) => c,
        Err(e) => {
            a.warnings.push(e);
            Cascade::default()
        }
    };
    let c = match provider::build_explore_cascade(&mk_settings()) {
        Ok(c) => c,
        Err(e) => {
            a.warnings.push(e);
            Cascade::default()
        }
    };
    (a, b, c)
}

pub fn open_service(
    build: &Build,
    db_path: &str,
    force_read_only: bool,
) -> Result<Service, String> {
    let (inner, paths, file) =
        CoreService::open_for_plugin(&build.version, &build.commit, db_path, force_read_only)?;
    let (a, b, c) = build_providers(&file, &paths);
    Ok(Service::wrap(inner, a, b, c))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandId {
    Root,
    Playground,
    Explore,
    Model,
    ModelCheck,
    ModelSet,
    Models,
    Login,
    Probe,
    Capabilities,
    Help,
}

#[derive(Default)]
struct GlobalFlags {
    db_path: String,
    json: bool,
    read_only: bool,
    help: bool,
}

#[allow(clippy::too_many_arguments)]
fn dispatch(
    build: &Build,
    args: &[String],
    in_reader: &mut dyn Read,
    out: &mut dyn Write,
    err_out: &mut dyn Write,
    code: &mut i32,
    audit_query: &mut Option<QueryResult>,
    mut hooks: CliHooks<'_>,
) -> Result<(), String> {
    let (cmd_id, remaining) = select_command(args);

    match cmd_id {
        CommandId::Root => {
            let mut g = GlobalFlags::default();
            let pos = parse_flags(remaining, &mut g, &mut [], false)?;
            if g.help || pos.is_empty() {
                write!(out, "{HELP_ROOT}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            Err(format!(
                "unknown command {} for \"roca-playground\"",
                go_quote(&pos[0])
            ))
        }
        CommandId::Help => {
            let mut g = GlobalFlags::default();
            let pos = parse_flags(remaining, &mut g, &mut [], false)?;
            if g.help {
                write!(out, "{HELP_HELP}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            let target = match pos.as_slice() {
                [] => HELP_ROOT,
                [a] if a == "playground" => HELP_PLAYGROUND,
                [a] if a == "explore" => HELP_EXPLORE,
                [a] if a == "model" => HELP_MODEL,
                [a, b] if a == "model" && b == "check" => HELP_MODEL_CHECK,
                [a, b] if a == "model" && b == "set" => HELP_MODEL_SET,
                [a] if a == "models" => HELP_MODELS,
                [a] if a == "login" => HELP_LOGIN,
                [a] if a == "probe" => HELP_PROBE,
                [a] if a == "capabilities" => HELP_CAPABILITIES,
                _ => {
                    return Err(format!("Unknown help topic {:?}", pos));
                }
            };
            write!(out, "{target}").map_err(|e| e.to_string())?;
            Ok(())
        }
        CommandId::Playground => {
            let mut g = GlobalFlags::default();
            let mut layer = String::new();
            let mut max_chars = DEFAULT_MAX_CHARS as i64;
            let mut sql_only = false;
            let mut full = false;
            let mut databases = String::new();
            let mut specs = [
                FlagSpec::Str("layer", &mut layer),
                FlagSpec::Int("max-chars", &mut max_chars),
                FlagSpec::Bool("sql-only", &mut sql_only),
                FlagSpec::Bool("full", &mut full),
                FlagSpec::Str("databases", &mut databases),
            ];
            let pos = parse_flags(remaining, &mut g, &mut specs, false)?;
            if g.help {
                write!(out, "{HELP_PLAYGROUND}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            if pos.is_empty() {
                return Err("requires at least 1 arg(s), only received 0".to_string());
            }
            let svc = open_service(build, &g.db_path, g.read_only)?;
            let out_tty = is_terminal_fd(hooks.out_fd);
            let err_tty = is_terminal_fd(hooks.err_fd);
            run_playground(
                out,
                hooks.out_fd,
                out_tty,
                hooks.err_fd,
                err_tty,
                g.json,
                code,
                audit_query,
                &svc,
                PlaygroundFlags {
                    layer,
                    max_chars: max_chars.max(0) as usize,
                    sql_only,
                    full,
                    databases,
                },
                &pos,
            )
        }
        CommandId::Explore => {
            let mut g = GlobalFlags::default();
            let mut layer = String::new();
            let mut max_chars = DEFAULT_MAX_CHARS as i64;
            let mut deep = false;
            let mut databases = String::new();
            let mut specs = [
                FlagSpec::Str("layer", &mut layer),
                FlagSpec::Int("max-chars", &mut max_chars),
                FlagSpec::Bool("deep", &mut deep),
                FlagSpec::Str("databases", &mut databases),
            ];
            let pos = parse_flags(remaining, &mut g, &mut specs, false)?;
            if g.help {
                write!(out, "{HELP_EXPLORE}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            if pos.is_empty() {
                return Err("requires at least 1 arg(s), only received 0".to_string());
            }
            let svc = open_service(build, &g.db_path, g.read_only)?;
            let out_tty = is_terminal_fd(hooks.out_fd);
            let err_tty = is_terminal_fd(hooks.err_fd);
            run_explore(
                out,
                hooks.out_fd,
                out_tty,
                hooks.err_fd,
                err_tty,
                g.json,
                code,
                audit_query,
                &svc,
                ExploreFlags {
                    layer,
                    max_chars: max_chars.max(0) as usize,
                    deep,
                    databases,
                },
                &pos,
            )
        }
        CommandId::Model => {
            let mut g = GlobalFlags::default();
            let _pos = parse_flags(remaining, &mut g, &mut [], false)?;
            write!(out, "{HELP_MODEL}").map_err(|e| e.to_string())?;
            Ok(())
        }
        CommandId::ModelCheck => {
            let mut g = GlobalFlags::default();
            let pos = parse_flags(remaining, &mut g, &mut [], false)?;
            if g.help {
                write!(out, "{HELP_MODEL_CHECK}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            if pos.len() > 1 {
                return Err(format!("accepts at most 1 arg(s), received {}", pos.len()));
            }
            let paths = resolve_paths(&g.db_path)?;
            run_model_check(out, g.json, hooks.model_backend, &paths, &pos)
        }
        CommandId::ModelSet => {
            let mut g = GlobalFlags::default();
            let pos = parse_flags(remaining, &mut g, &mut [], false)?;
            if g.help {
                write!(out, "{HELP_MODEL_SET}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            if pos.len() > 2 {
                return Err(format!("accepts at most 2 arg(s), received {}", pos.len()));
            }
            let paths = resolve_paths(&g.db_path)?;
            run_model_set(
                out,
                err_out,
                in_reader,
                hooks.in_fd,
                g.json,
                hooks.model_backend,
                hooks.model_picker.as_mut(),
                &paths,
                &pos,
            )
        }
        CommandId::Models => {
            let mut g = GlobalFlags::default();
            let _pos = parse_flags(remaining, &mut g, &mut [], false)?;
            if g.help {
                write!(out, "{HELP_MODELS}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            let paths = resolve_paths(&g.db_path)?;
            let out_tty = is_terminal_fd(hooks.out_fd);
            run_models(out, out_tty, g.json, &build.version, &build.commit, &paths)
        }
        CommandId::Login => {
            let mut g = GlobalFlags::default();
            let pos = parse_flags(remaining, &mut g, &mut [], false)?;
            if g.help {
                write!(out, "{HELP_LOGIN}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            if pos.len() > 1 {
                return Err(format!("accepts at most 1 arg(s), received {}", pos.len()));
            }
            let paths = resolve_paths(&g.db_path)?;
            run_model_check(out, g.json, hooks.model_backend, &paths, &pos)
        }
        CommandId::Probe => {
            let mut g = GlobalFlags::default();
            let _pos = parse_flags(remaining, &mut g, &mut [], false)?;
            if g.help {
                write!(out, "{HELP_PROBE}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            let svc = open_service(build, &g.db_path, g.read_only)?;
            let mut report = DoctorReport::default();
            svc.probe(&mut report);
            report.config_path = svc.options().config_path.clone();
            let mut narration = Vec::new();
            render_provider_diagnosis(&mut narration, false, &report);
            report.provider_narration = String::from_utf8_lossy(&narration).into_owned();
            print_json(out, &report)
        }
        CommandId::Capabilities => {
            let mut g = GlobalFlags::default();
            let _pos = parse_flags(remaining, &mut g, &mut [], false)?;
            if g.help {
                write!(out, "{HELP_CAPABILITIES}").map_err(|e| e.to_string())?;
                return Ok(());
            }
            let paths = resolve_paths(&g.db_path)?;
            let ctx = reconciliation_context_for(&build.version, &paths)?;
            let open = reconcile::open(&ctx, &reconcile::registry());
            if open.is_empty() {
                writeln!(out, "null").map_err(|e| e.to_string())
            } else {
                print_json(out, &open)
            }
        }
    }
}

/// Finds the subcommand while skipping leading persistent flags (exact Cobra traversal).
fn select_command(args: &[String]) -> (CommandId, Vec<String>) {
    let mut prefix_flags = Vec::new();
    let mut i = 0usize;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--" {
            prefix_flags.extend_from_slice(&args[i..]);
            return (CommandId::Root, prefix_flags);
        }
        if tok == "--db-path" {
            prefix_flags.push(tok.clone());
            if i + 1 < args.len() {
                prefix_flags.push(args[i + 1].clone());
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if tok.starts_with('-') && tok != "-" {
            prefix_flags.push(tok.clone());
            i += 1;
            continue;
        }
        let (cmd, consumed) = match tok.as_str() {
            "playground" => (CommandId::Playground, 1),
            "explore" => (CommandId::Explore, 1),
            "models" => (CommandId::Models, 1),
            "login" => (CommandId::Login, 1),
            "probe" => (CommandId::Probe, 1),
            "capabilities" => (CommandId::Capabilities, 1),
            "help" => (CommandId::Help, 1),
            "model" => {
                // Scan past persistent flags after `model` for `check` / `set`
                let mut sub_prefix = prefix_flags;
                let mut j = i + 1;
                while j < args.len() {
                    let t = &args[j];
                    if t == "--" {
                        sub_prefix.extend_from_slice(&args[j..]);
                        return (CommandId::Model, sub_prefix);
                    }
                    if t == "--db-path" {
                        sub_prefix.push(t.clone());
                        if j + 1 < args.len() {
                            sub_prefix.push(args[j + 1].clone());
                            j += 2;
                        } else {
                            j += 1;
                        }
                        continue;
                    }
                    if t.starts_with('-') && t != "-" {
                        sub_prefix.push(t.clone());
                        j += 1;
                        continue;
                    }
                    if t == "check" {
                        sub_prefix.extend_from_slice(&args[j + 1..]);
                        return (CommandId::ModelCheck, sub_prefix);
                    }
                    if t == "set" {
                        sub_prefix.extend_from_slice(&args[j + 1..]);
                        return (CommandId::ModelSet, sub_prefix);
                    }
                    sub_prefix.extend_from_slice(&args[j..]);
                    return (CommandId::Model, sub_prefix);
                }
                return (CommandId::Model, sub_prefix);
            }
            _ => {
                prefix_flags.extend_from_slice(&args[i..]);
                return (CommandId::Root, prefix_flags);
            }
        };
        prefix_flags.extend_from_slice(&args[i + consumed..]);
        return (cmd, prefix_flags);
    }
    (CommandId::Root, prefix_flags)
}

enum FlagSpec<'a> {
    Bool(&'static str, &'a mut bool),
    Str(&'static str, &'a mut String),
    Int(&'static str, &'a mut i64),
}

fn parse_pflag_bool(flag_name: &str, raw: &str) -> Result<bool, String> {
    match raw {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(false),
        _ => Err(format!(
            "invalid argument {} for \"--{flag_name}\" flag: strconv.ParseBool: parsing {}: invalid syntax",
            go_quote(raw),
            go_quote(raw)
        )),
    }
}

fn parse_pflag_int(flag_name: &str, raw: &str) -> Result<i64, String> {
    raw.parse::<i64>().map_err(|_| {
        format!(
            "invalid argument {} for \"--{flag_name}\" flag: strconv.ParseInt: parsing {}: invalid syntax",
            go_quote(raw),
            go_quote(raw)
        )
    })
}

fn parse_flags(
    args: Vec<String>,
    g: &mut GlobalFlags,
    locals: &mut [FlagSpec<'_>],
    _allow_unknown: bool,
) -> Result<Vec<String>, String> {
    let mut pos = Vec::new();
    let mut i = 0usize;
    let mut stop_flags = false;

    while i < args.len() {
        let tok = &args[i];
        if stop_flags || !tok.starts_with('-') || tok == "-" {
            pos.push(tok.clone());
            i += 1;
            continue;
        }
        if tok == "--" {
            stop_flags = true;
            i += 1;
            continue;
        }
        if let Some(long) = tok.strip_prefix("--") {
            let (name, eq_val) = match long.split_once('=') {
                Some((n, v)) => (n, Some(v)),
                None => (long, None),
            };
            match name {
                "db-path" => {
                    let v = match eq_val {
                        Some(v) => v.to_string(),
                        None => {
                            i += 1;
                            if i >= args.len() {
                                return Err("flag needs an argument: --db-path".to_string());
                            }
                            args[i].clone()
                        }
                    };
                    g.db_path = v;
                    i += 1;
                    continue;
                }
                "json" => {
                    g.json = match eq_val {
                        Some(v) => parse_pflag_bool("json", v)?,
                        None => true,
                    };
                    i += 1;
                    continue;
                }
                "read-only" => {
                    g.read_only = match eq_val {
                        Some(v) => parse_pflag_bool("read-only", v)?,
                        None => true,
                    };
                    i += 1;
                    continue;
                }
                "help" => {
                    g.help = match eq_val {
                        Some(v) => parse_pflag_bool("help", v)?,
                        None => true,
                    };
                    i += 1;
                    continue;
                }
                _ => {}
            }
            let mut matched = false;
            for spec in locals.iter_mut() {
                match spec {
                    FlagSpec::Bool(n, target) if *n == name => {
                        **target = match eq_val {
                            Some(v) => parse_pflag_bool(n, v)?,
                            None => true,
                        };
                        matched = true;
                        break;
                    }
                    FlagSpec::Str(n, target) if *n == name => {
                        let v = match eq_val {
                            Some(v) => v.to_string(),
                            None => {
                                i += 1;
                                if i >= args.len() {
                                    return Err(format!("flag needs an argument: --{n}"));
                                }
                                args[i].clone()
                            }
                        };
                        **target = v;
                        matched = true;
                        break;
                    }
                    FlagSpec::Int(n, target) if *n == name => {
                        let raw = match eq_val {
                            Some(v) => v.to_string(),
                            None => {
                                i += 1;
                                if i >= args.len() {
                                    return Err(format!("flag needs an argument: --{n}"));
                                }
                                args[i].clone()
                            }
                        };
                        **target = parse_pflag_int(n, &raw)?;
                        matched = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !matched {
                return Err(format!("unknown flag: --{name}"));
            }
            i += 1;
        } else {
            let short = &tok[1..];
            for ch in short.chars() {
                if ch == 'h' {
                    g.help = true;
                } else {
                    return Err(format!("unknown shorthand flag: '{ch}' in -{short}"));
                }
            }
            i += 1;
        }
    }
    Ok(pos)
}

const HELP_ROOT: &str = "\
Usage:
  roca-playground [command]

Available Commands:
  completion   Generate the autocompletion script for the specified shell
  explore      Investigate one concept through grounded memory
  help         Help about any command
  login        Compatibility alias for model check
  model        Check or set a provider's answering model
  models       List the models each configured provider offers
  playground   Human reading room: natural-language SQL and optional prose
  probe        

Flags:
      --db-path string   database to use
  -h, --help             help for roca-playground
      --json             JSON output
      --read-only        refuse writes

Use \"roca-playground [command] --help\" for more information about a command.
";

const HELP_PLAYGROUND: &str = "\
Compile a question into SQL with the answering model and optionally explain the rows. Agents search with `roca query`; this room is for humans. Questions must contain text and may be at most 1000 characters.

Usage:
  roca-playground playground <question> [flags]

Flags:
      --databases string   comma-separated database names or all
      --full               add a prose interpretation for human reading
  -h, --help               help for playground
      --layer string       restrict the answer to one layer
      --max-chars int      character budget per text field (default 500)
      --sql-only           return the SQL without running it

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";

const HELP_EXPLORE: &str = "\
Investigate one concept with prose, deterministic terrain facts, and the generated SQL. Use --deep for the full terrain map and 2-3 next probes.

Usage:
  roca-playground explore <term> [flags]

Flags:
      --databases string   comma-separated database names or all
      --deep               use the full terrain map and propose 2-3 next probes
  -h, --help               help for explore
      --layer string       restrict the investigation to one layer
      --max-chars int      character budget per text field (default 500)

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";

const HELP_MODEL: &str = "\
Check or set a provider's answering model

Usage:
  roca-playground model [command]

Available Commands:
  check       Probe whether a provider's configured model answers
  set         Set a provider's answering model in the configuration

Flags:
  -h, --help   help for model

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes

Use \"roca-playground model [command] --help\" for more information about a command.
";

const HELP_MODEL_CHECK: &str = "\
Probes the configured model through the provider's existing CLI session.
Models authenticate through their own CLIs; La Roca stores no secrets.
The probe never writes configuration or changes provider order.

Usage:
  roca-playground model check [provider] [flags]

Flags:
  -h, --help   help for check

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";

const HELP_MODEL_SET: &str = "\
Validates a model for the first provider in the configured order, then
writes models.<provider>.model in ~/.roca/config.toml and leaves every
other setting — the provider order and unrelated tables —
exactly where it was. It is the way to switch the answering model without
changing the provider CLI session. With no ID, an interactive terminal chooses
from the first provider's catalogue; name a provider to choose from its catalogue.

  roca model set gpt-5.6-luna
  roca model set claude
  roca model set ollama qwen3.5:4b

Usage:
  roca-playground model set [model-id] | <provider> [model-id] [flags]

Flags:
  -h, --help   help for set

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";

const HELP_MODELS: &str = "\
List the models each configured provider offers, and mark the one that is
going to answer.

  roca models           # every provider in the declared order

A provider is asked for its catalogue through its local agent CLI, or
through /api/tags for Ollama. One that does not answer is shown as
unavailable with its reason and the rest keep going: the command never
fails on the first provider that is down. It needs no database, so it
runs before `roca init`.

Usage:
  roca-playground models [flags]

Flags:
  -h, --help   help for models

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";

const HELP_LOGIN: &str = "\
Compatibility alias for `roca model check`. It probes the configured
model through the provider's existing CLI session and never writes configuration.
Models authenticate through their own CLIs; La Roca stores no secrets.

Usage:
  roca-playground login [provider] [flags]

Flags:
  -h, --help   help for login

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";

const HELP_PROBE: &str = "\
Usage:
  roca-playground probe [flags]

Flags:
  -h, --help   help for probe

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";

const HELP_CAPABILITIES: &str = "\
Usage:
  roca-playground capabilities [flags]

Flags:
  -h, --help   help for capabilities

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";

const HELP_HELP: &str = "\
Help provides help for any command in the application.
Simply type roca-playground help [path to command] for full details.

Usage:
  roca-playground help [command] [flags]

Flags:
  -h, --help   help for help

Global Flags:
      --db-path string   database to use
      --json             JSON output
      --read-only        refuse writes
";
