//! Local CLI binary provider adapter with bounded I/O and process-group cleanup.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::core::config::command_placeholders;

use super::{
    ChatRequest, ChatResponse, ERROR_BODY_BUDGET, Message, ModelReport, Provider, Readiness,
    look_path, normalize, probe_model,
};

pub const DEFAULT_BINARY_TIMEOUT: Duration = Duration::from_secs(120);
pub const COMMAND_OUTPUT_BUDGET: usize = 1 << 20;
pub const COMMAND_ERROR_BUDGET: usize = 64 << 10;
pub const BINARY_RESPONSE_TEXT: &str = "text";
pub const BINARY_RESPONSE_JSON: &str = "json";

#[derive(Debug, Clone, Default)]
pub struct LocalBinaryConfig {
    pub name: String,
    pub command: Vec<String>,
    pub model: String,
    pub models: Vec<String>,
    pub variables: BTreeMap<String, String>,
    pub file: String,
    pub work_dir: String,
    pub timeout: Duration,
    pub action: String,
    pub response_format: String,
}

#[derive(Debug, Clone)]
pub struct LocalBinary {
    name: String,
    command: Vec<String>,
    model: String,
    models: Vec<String>,
    variables: BTreeMap<String, String>,
    work_dir: String,
    timeout: Duration,
    action: String,
    response_format: String,
}

impl LocalBinary {
    pub fn new(cfg: LocalBinaryConfig) -> Result<Self, String> {
        let name = normalize(&cfg.name);
        if name.is_empty() {
            return Err("a local-binary provider needs a name".into());
        }
        if cfg.command.is_empty() || cfg.command[0].trim().is_empty() {
            return Err(format!("provider {name} needs a non-empty command"));
        }
        if cfg.work_dir.trim().is_empty() {
            return Err(format!(
                "provider {name} needs La Roca's dedicated runner directory"
            ));
        }
        let mut response_format = cfg.response_format.trim().to_lowercase();
        if response_format.is_empty() {
            response_format = BINARY_RESPONSE_TEXT.to_string();
        }
        if response_format != BINARY_RESPONSE_TEXT && response_format != BINARY_RESPONSE_JSON {
            let location = if cfg.file.is_empty() {
                "the provider configuration"
            } else {
                &cfg.file
            };
            return Err(format!(
                "provider {name:?} in {location} has unknown response_format {:?}; use text or json",
                cfg.response_format
            ));
        }
        for placeholder in command_placeholders(&cfg.command) {
            if placeholder == "prompt" {
                continue;
            }
            if !cfg.variables.contains_key(&placeholder) {
                let location = if cfg.file.is_empty() {
                    "the provider configuration"
                } else {
                    &cfg.file
                };
                return Err(format!(
                    "provider {name:?} command in {location} uses unknown placeholder {{{placeholder}}}"
                ));
            }
        }
        let timeout = if cfg.timeout.is_zero() {
            DEFAULT_BINARY_TIMEOUT
        } else {
            cfg.timeout
        };
        let action = if cfg.action.is_empty() {
            let executable = render_command_value(&cfg.command[0], "", &cfg.variables);
            let base = Path::new(&executable)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or(executable);
            format!("install {base} or put {base} on PATH, or fix its command in the configuration")
        } else {
            cfg.action
        };
        Ok(Self {
            name,
            command: cfg.command,
            model: cfg.model,
            models: cfg.models,
            variables: cfg.variables,
            work_dir: cfg.work_dir,
            timeout,
            action,
            response_format,
        })
    }

    pub fn model_choices_list(&self) -> Vec<String> {
        let mut choices = Vec::with_capacity(self.models.len() + 1);
        if !self.model.is_empty() {
            choices.push(self.model.clone());
        }
        choices.extend(self.models.iter().cloned());
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(choices.len());
        for choice in choices {
            if !choice.is_empty() && seen.insert(choice.clone()) {
                out.push(choice);
            }
        }
        out
    }

    fn render_command(&self, prompt: &str) -> (Vec<String>, bool) {
        let mut cmd = Vec::with_capacity(self.command.len());
        let mut prompt_in_args = false;
        for raw in &self.command {
            if raw.contains("{prompt}") {
                prompt_in_args = true;
            }
            cmd.push(render_command_value(raw, prompt, &self.variables));
        }
        (cmd, prompt_in_args)
    }
}

impl Provider for LocalBinary {
    fn name(&self) -> &str {
        &self.name
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn request_timeout(&self) -> Option<Duration> {
        Some(self.timeout)
    }

    fn command_transport(&self) -> bool {
        true
    }

    fn model_choices(&self) -> Option<Vec<String>> {
        Some(self.model_choices_list())
    }

    fn ready(&self, _timeout: Duration) -> Readiness {
        let (command, _) = self.render_command("");
        if resolve_executable(&command[0]).is_err() {
            let base = Path::new(&command[0])
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| command[0].clone());
            return Readiness {
                ready: false,
                model_id: self.model.clone(),
                reason: format!("{base} binary not found in PATH"),
                action: self.action.clone(),
            };
        }
        Readiness {
            ready: true,
            model_id: self.model.clone(),
            reason: String::new(),
            action: String::new(),
        }
    }

    fn diagnose_ready(&self, timeout: Duration) -> Readiness {
        let ready = self.ready(timeout);
        if !ready.ready {
            return ready;
        }
        if let Err(err) = probe_model(self, timeout) {
            return Readiness {
                ready: false,
                model_id: self.model.clone(),
                reason: format!("{} account probe failed: {err}", self.name),
                action: format!(
                    "sign in with the local CLI, then run `roca model check {}` again",
                    self.name
                ),
            };
        }
        ready
    }

    fn models(&self, timeout: Duration) -> ModelReport {
        let ready = self.diagnose_ready(timeout);
        if !ready.ready {
            return ModelReport {
                ready: false,
                models: Vec::new(),
                reason: ready.reason,
            };
        }
        ModelReport {
            ready: true,
            models: self.model_choices_list(),
            reason: String::new(),
        }
    }

    fn chat(&self, req: &ChatRequest, timeout: Duration) -> Result<ChatResponse, String> {
        let effective_timeout = if timeout.is_zero() {
            self.timeout
        } else {
            timeout.min(self.timeout)
        };
        let prompt = binary_prompt(&req.messages);
        let (command, prompt_in_args) = self.render_command(&prompt);
        let executable_path = resolve_executable(&command[0]).map_err(|e| {
            format!(
                "ask {}: binary {:?} was not found: {e}",
                self.name, command[0]
            )
        })?;
        fs::create_dir_all(&self.work_dir)
            .map_err(|e| format!("prepare {} runner directory: {e}", self.name))?;
        #[cfg(unix)]
        fs::set_permissions(&self.work_dir, fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("protect {} runner directory: {e}", self.name))?;

        let stdin_data = if prompt_in_args {
            None
        } else {
            Some(prompt.as_bytes())
        };
        let out = run_local_command_raw(
            &executable_path,
            &command[1..],
            Some(Path::new(&self.work_dir)),
            stdin_data,
            effective_timeout,
            COMMAND_OUTPUT_BUDGET,
            COMMAND_ERROR_BUDGET,
        )?;
        if out.timed_out {
            return Err(format!(
                "{} command timed out: context deadline exceeded",
                self.name
            ));
        }
        if out.stdout_exceeded {
            return Err(format!(
                "{} command stdout exceeded the {COMMAND_OUTPUT_BUDGET}-byte output limit",
                self.name
            ));
        }
        if out.stderr_exceeded {
            return Err(format!(
                "{} command stderr exceeded the {COMMAND_ERROR_BUDGET}-byte output limit",
                self.name
            ));
        }
        if !out.success {
            let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if detail.is_empty() {
                out.status_desc
            } else {
                detail
            };
            return Err(format!(
                "{} command failed: {}",
                self.name,
                truncate_command_error(&detail)
            ));
        }

        let mut content = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if self.response_format == BINARY_RESPONSE_JSON {
            #[derive(Deserialize)]
            struct Envelope {
                #[serde(default)]
                result: String,
            }
            let envelope: Envelope = serde_json::from_slice(&out.stdout)
                .map_err(|e| format!("{} command did not return valid JSON: {e}", self.name))?;
            content = envelope.result.trim().to_string();
            if content.is_empty() {
                return Err(format!("{} command JSON has no result text", self.name));
            }
        }
        if content.is_empty() {
            return Err(format!("{} command returned an empty answer", self.name));
        }
        Ok(ChatResponse {
            content,
            provider: self.name.clone(),
            model_id: self.model.clone(),
            latency_ms: 0,
        })
    }
}

pub struct RawCommandOutput {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_exceeded: bool,
    pub stderr_exceeded: bool,
    pub timed_out: bool,
    pub success: bool,
    pub status_desc: String,
}

/// Runs a subprocess in its own process group (`setpgid(0, 0)`) and unconditionally
/// kills the entire process group (`kill(-pid, SIGKILL)`) on exit or timeout so
/// grandchildren never leak.
pub fn run_local_command_raw(
    program: &str,
    args: &[String],
    work_dir: Option<&Path>,
    stdin_data: Option<&[u8]>,
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<RawCommandOutput, String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(dir) = work_dir {
        cmd.current_dir(dir);
    }
    if stdin_data.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    let pid = child.id() as libc::pid_t;

    // Write stdin on a helper thread so large prompts cannot deadlock against stdout.
    let stdin_handle = if let Some(data) = stdin_data {
        let owned = data.to_vec();
        let mut stdin = child.stdin.take();
        Some(thread::spawn(move || {
            if let Some(ref mut s) = stdin {
                let _ = s.write_all(&owned);
            }
        }))
    } else {
        None
    };

    let stdout_pipe = child.stdout.take().unwrap();
    let stderr_pipe = child.stderr.take().unwrap();

    let out_handle = thread::spawn(move || read_capped(stdout_pipe, stdout_limit));
    let err_handle = thread::spawn(move || read_capped(stderr_pipe, stderr_limit));

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    #[cfg(unix)]
                    unsafe {
                        libc::kill(-pid, libc::SIGKILL);
                    }
                    #[cfg(not(unix))]
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                thread::sleep(Duration::from_millis(5));
            }
            Err(_) => {
                #[cfg(unix)]
                unsafe {
                    libc::kill(-pid, libc::SIGKILL);
                }
                #[cfg(not(unix))]
                let _ = child.kill();
                break None;
            }
        }
    };

    // Always clean up any remaining processes in the child's process group (even after normal leader exit).
    #[cfg(unix)]
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }

    if let Some(h) = stdin_handle {
        let _ = h.join();
    }
    let (stdout, stdout_exceeded) = out_handle.join().unwrap_or_default();
    let (stderr, stderr_exceeded) = err_handle.join().unwrap_or_default();

    let (success, status_desc) = match status {
        Some(st) if st.success() => (true, String::new()),
        Some(st) => {
            if let Some(code) = st.code() {
                (false, format!("exit status {code}"))
            } else {
                (false, st.to_string())
            }
        }
        None => (false, "signal: killed".to_string()),
    };

    Ok(RawCommandOutput {
        stdout,
        stderr,
        stdout_exceeded,
        stderr_exceeded,
        timed_out,
        success,
        status_desc,
    })
}

fn read_capped<R: Read>(mut reader: R, limit: usize) -> (Vec<u8>, bool) {
    let mut buf = Vec::new();
    let mut exceeded = false;
    let mut tmp = [0u8; 8192];
    loop {
        match reader.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = limit.saturating_sub(buf.len());
                if remaining == 0 {
                    exceeded = true;
                } else if n > remaining {
                    buf.extend_from_slice(&tmp[..remaining]);
                    exceeded = true;
                } else {
                    buf.extend_from_slice(&tmp[..n]);
                }
            }
            Err(_) => break,
        }
    }
    (buf, exceeded)
}

fn resolve_executable(command: &str) -> Result<String, String> {
    let path = look_path(command)?;
    let p = Path::new(&path);
    if p.is_absolute() {
        Ok(path)
    } else {
        std::path::absolute(p)
            .map(|a| a.display().to_string())
            .map_err(|e| e.to_string())
    }
}

fn render_command_value(value: &str, prompt: &str, variables: &BTreeMap<String, String>) -> String {
    let mut out = value.to_string();
    for placeholder in command_placeholders(&[value.to_string()]) {
        let replacement = if placeholder == "prompt" {
            prompt
        } else {
            variables
                .get(&placeholder)
                .map(String::as_str)
                .unwrap_or("")
        };
        out = out.replace(&format!("{{{placeholder}}}"), replacement);
    }
    out
}

pub fn binary_prompt(messages: &[Message]) -> String {
    let mut prompt = String::new();
    for message in messages {
        let role = message.role.trim().to_uppercase();
        let role = if role.is_empty() { "USER" } else { &role };
        prompt.push_str(role);
        prompt.push_str(":\n");
        prompt.push_str(&message.content);
        prompt.push_str("\n\n");
    }
    prompt.trim().to_string()
}

fn truncate_command_error(message: &str) -> String {
    if message.len() <= ERROR_BODY_BUDGET {
        return message.to_string();
    }
    // Find valid char boundary at or before ERROR_BODY_BUDGET
    let mut end = ERROR_BODY_BUDGET;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &message[..end])
}
