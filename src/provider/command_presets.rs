use std::env;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use super::{BINARY_RESPONSE_JSON, NAME_CLAUDE, NAME_CODEX};

pub const DEFAULT_CODEX_MODEL: &str = "gpt-5.6-luna";

#[derive(Debug, Clone)]
pub struct CommandPreset {
    pub command: Vec<String>,
    pub model: String,
    pub models: Vec<String>,
    pub timeout_seconds: i64,
    pub action: String,
    pub response_format: String,
}

pub fn command_preset(name: &str) -> Option<CommandPreset> {
    match name {
        NAME_CLAUDE => Some(CommandPreset {
            command: vec![
                "claude",
                "-p",
                "--output-format",
                "json",
                "--model",
                "{model}",
                "--safe-mode",
                "--strict-mcp-config",
                "--mcp-config",
                r#"{"mcpServers":{}}"#,
                "--tools",
                "",
                "--disable-slash-commands",
                "--no-session-persistence",
                "--no-chrome",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            model: "sonnet".to_string(),
            models: vec!["sonnet".into(), "opus".into(), "haiku".into()],
            timeout_seconds: 120,
            action: "install Claude Code or put `claude` on PATH".to_string(),
            response_format: BINARY_RESPONSE_JSON.to_string(),
        }),
        NAME_CODEX => Some(CommandPreset {
            command: vec![
                "codex",
                "exec",
                "--model",
                "{model}",
                "--sandbox",
                "read-only",
                "--ephemeral",
                "--skip-git-repo-check",
                "--ignore-user-config",
                "--ignore-rules",
                "--color",
                "never",
                "-",
            ]
            .into_iter()
            .map(str::to_string)
            .collect(),
            model: DEFAULT_CODEX_MODEL.to_string(),
            models: vec![DEFAULT_CODEX_MODEL.to_string()],
            timeout_seconds: 120,
            action: "install Codex CLI or put `codex` on PATH".to_string(),
            response_format: String::new(),
        }),
        _ => None,
    }
}

pub fn command_preset_names() -> Vec<&'static str> {
    vec![NAME_CLAUDE, NAME_CODEX]
}

pub fn command_preset_default_model(name: &str) -> Option<String> {
    command_preset(name).map(|p| p.model)
}

pub type LookPathFn = Box<dyn Fn(&str) -> Result<String, String> + Send + Sync>;

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        fs::metadata(path)
            .ok()
            .is_some_and(|m| !m.is_dir() && (m.permissions().mode() & 0o111) != 0)
    }
    #[cfg(not(unix))]
    {
        fs::metadata(path).ok().is_some_and(|m| m.is_file())
    }
}

fn find_executable_in_dir(dir: &Path, name: &str) -> Option<PathBuf> {
    let candidate = dir.join(name);
    if is_executable_file(&candidate) {
        return Some(candidate);
    }
    #[cfg(windows)]
    if Path::new(name).extension().is_none() {
        for ext in ["exe", "cmd", "bat"] {
            let with_ext = dir.join(format!("{name}.{ext}"));
            if is_executable_file(&with_ext) {
                return Some(with_ext);
            }
        }
    }
    None
}

fn find_on_path(name: &str) -> Result<String, String> {
    if name.contains('/') || name.contains('\\') {
        let p = Path::new(name);
        if is_executable_file(p) {
            return Ok(name.to_string());
        }
        return Err(format!(
            "exec: {name:?}: executable file not found in $PATH"
        ));
    }
    let path_var = env::var("PATH").unwrap_or_default();
    for dir in env::split_paths(&path_var) {
        let base = if dir.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            dir
        };
        if let Some(found) = find_executable_in_dir(&base, name) {
            return Ok(found.display().to_string());
        }
    }
    Err(format!(
        "exec: {name:?}: executable file not found in $PATH"
    ))
}

pub fn look_path(name: &str) -> Result<String, String> {
    if let Ok(found) = find_on_path(name) {
        return Ok(found);
    }
    if Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy() != name)
        .unwrap_or(true)
        || name.contains('/')
        || name.contains('\\')
    {
        return Err(format!(
            "exec: {name:?}: executable file not found in $PATH"
        ));
    }
    let home = env::var("HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("USERPROFILE").ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();
    if home.is_empty() {
        return Err(format!(
            "exec: {name:?}: executable file not found in $PATH"
        ));
    }
    for dir in [
        Path::new(&home).join(".local").join("bin"),
        Path::new(&home).join("bin"),
    ] {
        if let Some(found) = find_executable_in_dir(&dir, name) {
            return Ok(found.display().to_string());
        }
    }
    Err(format!(
        "exec: {name:?}: executable file not found in $PATH"
    ))
}

pub fn binary_on_path(look: Option<super::LookPathRef<'_>>, name: &str) -> bool {
    match look {
        Some(f) => f(name).is_ok(),
        None => look_path(name).is_ok(),
    }
}

pub fn detected_command_presets(look: Option<super::LookPathRef<'_>>) -> Vec<String> {
    let mut detected = Vec::new();
    for name in command_preset_names() {
        let preset = command_preset(name).unwrap();
        if binary_on_path(look, &preset.command[0]) {
            detected.push(name.to_string());
        }
    }
    detected
}

pub fn missing_command_presets(detected: &[String]) -> Vec<String> {
    let mut missing = Vec::new();
    for name in command_preset_names() {
        if !detected.iter().any(|d| d == name) {
            missing.push(name.to_string());
        }
    }
    missing
}
