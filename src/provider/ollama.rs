//! Ollama native HTTP adapter using pure `std::net::TcpStream` (zero HTTP crates).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::core::to_go_json_compact;

use super::{
    ChatRequest, ChatResponse, ERROR_BODY_BUDGET, ModelReport, NAME_OLLAMA, Provider, Readiness,
    first_non_empty, normalize_base_url,
};

pub const DEFAULT_OLLAMA_MODEL: &str = "qwen3.5:4b";
pub const DEFAULT_OLLAMA_BASE_URL: &str = "http://localhost:11434";

#[derive(Debug, Clone, Default)]
pub struct OllamaConfig {
    pub base_url: String,
    pub model: String,
    pub keep_alive: String,
    pub think: bool,
}

#[derive(Debug, Clone)]
pub struct Ollama {
    base_url: String,
    model: String,
    keep_alive: String,
    think: bool,
}

#[derive(Debug, Deserialize)]
struct OllamaTag {
    #[serde(default)]
    name: String,
    #[serde(default)]
    model: String,
}

#[derive(Debug, Deserialize)]
struct TagsResponse {
    #[serde(default)]
    models: Vec<OllamaTag>,
}

#[derive(Debug, Deserialize)]
struct ChatChunk {
    #[serde(default)]
    message: ChatChunkMessage,
}

#[derive(Debug, Default, Deserialize)]
struct ChatChunkMessage {
    #[serde(default)]
    content: String,
}

impl Ollama {
    pub fn new(cfg: OllamaConfig) -> Self {
        Self {
            base_url: normalize_base_url(first_non_empty(&[
                &cfg.base_url,
                DEFAULT_OLLAMA_BASE_URL,
            ])),
            model: first_non_empty(&[&cfg.model, DEFAULT_OLLAMA_MODEL]).to_string(),
            keep_alive: cfg.keep_alive,
            think: cfg.think,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn install_action(&self) -> String {
        "start the local model with `ollama serve` (if you do not have it, install it from https://ollama.com/download)".to_string()
    }

    fn tags(&self, timeout: Duration) -> Result<Vec<OllamaTag>, String> {
        let url = format!("{}/api/tags", self.base_url);
        let resp = http_request("GET", &url, None, timeout).map_err(|_| {
            format!(
                "Ollama does not answer at {}",
                self.base_url.trim_start_matches("http://")
            )
        })?;
        if resp.status != 200 {
            return Err(format!(
                "Ollama at {} answered {}",
                self.base_url, resp.status
            ));
        }
        let body: TagsResponse = serde_json::from_slice(&resp.body).map_err(|_| {
            format!(
                "Ollama at {} answered something that is not its model list",
                self.base_url
            )
        })?;
        Ok(body.models)
    }

    fn build_chat_body(&self, req: &ChatRequest, stream: bool) -> Result<Vec<u8>, String> {
        // Use BTreeMap so JSON keys are sorted identically to Go's encoding/json map[string]any.
        let mut options: BTreeMap<&str, Value> = BTreeMap::new();
        options.insert("temperature", json!(0));
        if req.max_tokens > 0 {
            options.insert("num_predict", json!(req.max_tokens));
        }
        let mut body: BTreeMap<&str, Value> = BTreeMap::new();
        if !self.keep_alive.is_empty() {
            body.insert("keep_alive", json!(self.keep_alive));
        }
        // In Go, nil []Message encodes as null while empty non-nil encodes as [].
        // Always pass messages as JSON array (or null only when nil, though tests pass slice).
        body.insert("messages", serde_json::to_value(&req.messages).unwrap());
        body.insert("model", json!(self.model));
        body.insert("options", serde_json::to_value(&options).unwrap());
        body.insert("stream", json!(stream));
        body.insert("think", json!(self.think));

        let encoded = to_go_json_compact(&body)?;
        Ok(encoded.into_bytes())
    }
}

impl Provider for Ollama {
    fn name(&self) -> &str {
        NAME_OLLAMA
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn ready(&self, timeout: Duration) -> Readiness {
        let tags = match self.tags(timeout) {
            Ok(t) => t,
            Err(reason) => {
                return Readiness {
                    ready: false,
                    model_id: String::new(),
                    reason,
                    action: self.install_action(),
                };
            }
        };
        for tag in &tags {
            if tag.name == self.model || tag.model == self.model {
                return Readiness {
                    ready: true,
                    model_id: self.model.clone(),
                    reason: String::new(),
                    action: String::new(),
                };
            }
        }
        Readiness {
            ready: false,
            model_id: self.model.clone(),
            reason: format!(
                "Ollama is running but does not have the model {}",
                self.model
            ),
            action: format!("download it with `ollama pull {}`", self.model),
        }
    }

    fn models(&self, timeout: Duration) -> ModelReport {
        let tags = match self.tags(timeout) {
            Ok(t) => t,
            Err(reason) => {
                return ModelReport {
                    ready: false,
                    models: Vec::new(),
                    reason,
                };
            }
        };
        let names: Vec<String> = tags
            .into_iter()
            .filter(|t| !t.name.is_empty())
            .map(|t| t.name)
            .collect();
        ModelReport {
            ready: true,
            models: names,
            reason: String::new(),
        }
    }

    fn chat(&self, req: &ChatRequest, timeout: Duration) -> Result<ChatResponse, String> {
        let payload = self.build_chat_body(req, false)?;
        let url = format!("{}/api/chat", self.base_url);
        let resp = http_request("POST", &url, Some(&payload), timeout)
            .map_err(|e| format!("ask Ollama at {}: {e}", self.base_url))?;
        if resp.status != 200 {
            let excerpt = excerpt_bytes(&resp.body);
            return Err(format!(
                "ask Ollama at {}: it answered {}: {excerpt}",
                self.base_url, resp.status
            ));
        }
        let chunk: ChatChunk = serde_json::from_slice(&resp.body)
            .map_err(|e| format!("ask Ollama at {}: {e}", self.base_url))?;
        Ok(ChatResponse {
            content: chunk.message.content,
            provider: NAME_OLLAMA.to_string(),
            model_id: self.model.clone(),
            latency_ms: 0,
        })
    }

    fn supports_stream(&self) -> bool {
        true
    }

    fn chat_stream(
        &self,
        req: &ChatRequest,
        timeout: Duration,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<ChatResponse, String> {
        let payload = self.build_chat_body(req, true)?;
        let url = format!("{}/api/chat", self.base_url);
        let mut content = String::new();
        let status_res = http_request_stream("POST", &url, Some(&payload), timeout, |line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                return Ok(());
            }
            let chunk: ChatChunk =
                serde_json::from_str(trimmed).map_err(|e| format!("read Ollama's answer: {e}"))?;
            content.push_str(&chunk.message.content);
            if !chunk.message.content.is_empty() {
                on_delta(&chunk.message.content);
            }
            Ok(())
        });
        match status_res {
            Ok((status, err_body)) => {
                if !(200..300).contains(&status) {
                    return Err(format!(
                        "ask Ollama at {}: it answered {status}: {}",
                        self.base_url,
                        excerpt_bytes(&err_body)
                    ));
                }
                Ok(ChatResponse {
                    content,
                    provider: NAME_OLLAMA.to_string(),
                    model_id: self.model.clone(),
                    latency_ms: 0,
                })
            }
            Err(e) => Err(e),
        }
    }
}

fn excerpt_bytes(raw: &[u8]) -> String {
    let slice = &raw[..raw.len().min(ERROR_BODY_BUDGET)];
    String::from_utf8_lossy(slice).trim().to_string()
}

struct ParsedUrl {
    host: String,
    port: u16,
    host_header: String,
    path: String,
}

fn parse_http_url(url: &str) -> Result<ParsedUrl, String> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("unsupported URL scheme in {url}"))?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let (host, port) = if authority.starts_with('[') {
        // IPv6 literal: [::1]:11434
        let end = authority
            .find(']')
            .ok_or_else(|| format!("invalid URL {url}"))?;
        let h = &authority[1..end];
        let p = authority[end + 1..]
            .strip_prefix(':')
            .map(|s| {
                s.parse::<u16>()
                    .map_err(|_| format!("invalid port in {url}"))
            })
            .transpose()?
            .unwrap_or(80);
        (h.to_string(), p)
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| format!("invalid port in {url}"))?;
        (h.to_string(), p)
    } else {
        (authority.to_string(), 80)
    };
    Ok(ParsedUrl {
        host,
        port,
        host_header: authority.to_string(),
        path: path.to_string(),
    })
}

struct HttpResponse {
    status: u16,
    body: Vec<u8>,
}

fn connect_with_timeout(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("resolve {host}:{port}: {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("resolve {host}:{port}: no addresses"));
    }
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "connection failed".into()))
}

fn write_http_request(
    stream: &mut TcpStream,
    method: &str,
    parsed: &ParsedUrl,
    body: Option<&[u8]>,
) -> Result<(), String> {
    let mut header = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nAccept-Encoding: identity\r\n",
        parsed.path, parsed.host_header
    );
    if let Some(b) = body {
        header.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            b.len()
        ));
    }
    header.push_str("\r\n");
    stream
        .write_all(header.as_bytes())
        .map_err(|e| e.to_string())?;
    if let Some(b) = body {
        stream.write_all(b).map_err(|e| e.to_string())?;
    }
    stream.flush().map_err(|e| e.to_string())
}

struct ResponseHead {
    status: u16,
    chunked: bool,
    content_length: Option<usize>,
}

fn read_response_head<R: BufRead>(reader: &mut R) -> Result<ResponseHead, String> {
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .map_err(|e| e.to_string())?;
    if n == 0 {
        return Err("unexpected EOF reading HTTP status".into());
    }
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("malformed HTTP status line: {}", status_line.trim()))?;
    let mut chunked = false;
    let mut content_length = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim().to_ascii_lowercase();
            let v = v.trim();
            if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            } else if k == "content-length" {
                content_length = v.parse().ok();
            }
        }
    }
    Ok(ResponseHead {
        status,
        chunked,
        content_length,
    })
}

fn read_chunked_all<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let mut size_line = String::new();
        let n = reader
            .read_line(&mut size_line)
            .map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let hex = size_line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(hex, 16).map_err(|e| e.to_string())?;
        if size == 0 {
            break;
        }
        let mut chunk = vec![0u8; size];
        reader.read_exact(&mut chunk).map_err(|e| e.to_string())?;
        out.extend_from_slice(&chunk);
        let mut crlf = String::new();
        let _ = reader.read_line(&mut crlf);
    }
    Ok(out)
}

fn http_request(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    let parsed = parse_http_url(url)?;
    let deadline = Instant::now() + timeout;
    let mut stream = connect_with_timeout(&parsed.host, parsed.port, timeout)?;
    let rem = deadline.saturating_duration_since(Instant::now());
    let _ = stream.set_write_timeout(Some(rem.max(Duration::from_millis(1))));
    let _ = stream.set_read_timeout(Some(rem.max(Duration::from_millis(1))));
    write_http_request(&mut stream, method, &parsed, body)?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader)?;
    let resp_body = if head.chunked {
        read_chunked_all(&mut reader)?
    } else if let Some(len) = head.content_length {
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).map_err(|e| e.to_string())?;
        buf
    } else {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        buf
    };
    Ok(HttpResponse {
        status: head.status,
        body: resp_body,
    })
}

fn http_request_stream<F>(
    method: &str,
    url: &str,
    body: Option<&[u8]>,
    timeout: Duration,
    mut on_line: F,
) -> Result<(u16, Vec<u8>), String>
where
    F: FnMut(&str) -> Result<(), String>,
{
    let parsed = parse_http_url(url)?;
    let deadline = Instant::now() + timeout;
    let mut stream = connect_with_timeout(&parsed.host, parsed.port, timeout)
        .map_err(|e| format!("ask Ollama at {}: {e}", url.trim_end_matches("/api/chat")))?;
    let rem = deadline.saturating_duration_since(Instant::now());
    let _ = stream.set_write_timeout(Some(rem.max(Duration::from_millis(1))));
    let _ = stream.set_read_timeout(Some(rem.max(Duration::from_millis(1))));
    write_http_request(&mut stream, method, &parsed, body)
        .map_err(|e| format!("ask Ollama at {}: {e}", url.trim_end_matches("/api/chat")))?;

    let mut reader = BufReader::new(stream);
    let head = read_response_head(&mut reader)
        .map_err(|e| format!("ask Ollama at {}: {e}", url.trim_end_matches("/api/chat")))?;
    if !(200..300).contains(&head.status) {
        let err_body = if head.chunked {
            read_chunked_all(&mut reader).unwrap_or_default()
        } else {
            let mut buf = Vec::new();
            let _ = reader.take(ERROR_BODY_BUDGET as u64).read_to_end(&mut buf);
            buf
        };
        return Ok((head.status, err_body));
    }

    if head.chunked {
        let mut pending = String::new();
        loop {
            let mut size_line = String::new();
            let n = reader
                .read_line(&mut size_line)
                .map_err(|e| format!("read Ollama's answer: {e}"))?;
            if n == 0 {
                break;
            }
            let hex = size_line.trim().split(';').next().unwrap_or("");
            let size =
                usize::from_str_radix(hex, 16).map_err(|e| format!("read Ollama's answer: {e}"))?;
            if size == 0 {
                break;
            }
            let mut chunk = vec![0u8; size];
            reader
                .read_exact(&mut chunk)
                .map_err(|e| format!("read Ollama's answer: {e}"))?;
            let mut crlf = String::new();
            let _ = reader.read_line(&mut crlf);
            pending.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(nl) = pending.find('\n') {
                let line = pending[..nl].to_string();
                pending.drain(..=nl);
                on_line(&line)?;
            }
        }
        if !pending.trim().is_empty() {
            on_line(&pending)?;
        }
    } else {
        loop {
            let mut line = String::new();
            let n = reader
                .read_line(&mut line)
                .map_err(|e| format!("read Ollama's answer: {e}"))?;
            if n == 0 {
                break;
            }
            on_line(&line)?;
        }
    }
    Ok((head.status, Vec::new()))
}
