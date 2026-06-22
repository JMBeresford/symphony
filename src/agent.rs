//! ACP client for driving GitHub Copilot CLI coding-agent sessions.
//!
//! Symphony is the ACP client and launches `copilot --acp` as the ACP server. ACP is
//! JSON-RPC 2.0 over newline-delimited stdio. The concrete protocol is owned by
//! Copilot, so all JSON message construction/parsing is isolated in helpers below and
//! deliberately lenient where response/update field names may drift.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::config::CopilotConfig;
use crate::domain::LiveSession;

const ACP_PROTOCOL_VERSION: u64 = 1;
const MAX_STDOUT_LINE_BYTES: usize = 10 * 1024 * 1024;

/// Errors raised by the Copilot ACP client.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum AgentError {
    #[error("copilot command could not be launched")]
    CopilotNotFound,
    #[error("workspace cwd must be an existing absolute directory")]
    InvalidWorkspaceCwd,
    #[error("timed out waiting for ACP response")]
    ResponseTimeout,
    #[error("agent turn timed out")]
    TurnTimeout,
    #[error("copilot ACP process exited")]
    ProcessExit,
    #[error("ACP response error: {0}")]
    ResponseError(String),
    #[error("agent turn failed: {0}")]
    TurnFailed(String),
    #[error("agent turn was cancelled")]
    TurnCancelled,
    #[error("agent requested user input")]
    TurnInputRequired,
    #[error("ACP protocol error: {0}")]
    Protocol(String),
}

/// Token usage observed from ACP updates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

/// Event emitted upstream to the orchestrator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentEvent {
    pub event: String,
    pub timestamp: DateTime<Utc>,
    pub agent_pid: Option<String>,
    pub message: Option<String>,
    pub usage: Option<TokenUsage>,
    pub rate_limits: Option<Value>,
}

/// A prompt turn. Initial prompts contain the fully rendered issue prompt; continuation
/// prompts are intentionally only the incremental guidance and reuse the same ACP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnInput {
    Initial(String),
    Continuation(String),
}

/// Completed turn metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnResult {
    pub turn_id: String,
    pub session_id: String,
    pub stop_reason: String,
}

/// Live Copilot ACP session.
pub struct AgentSession {
    child: Option<Child>,
    writer: Box<dyn AsyncWrite + Send + Unpin>,
    reader_rx: mpsc::Receiver<Inbound>,
    reader_handle: JoinHandle<()>,
    stderr_handle: Option<JoinHandle<()>>,
    events: mpsc::Sender<AgentEvent>,
    thread_id: String,
    next_request_id: u64,
    live: LiveSession,
    read_timeout: Duration,
    turn_timeout: Duration,
}

#[derive(Debug)]
enum Inbound {
    Message(Value),
    Eof,
    IoError(String),
}

impl AgentSession {
    /// Launch copilot, initialize ACP, and create a session with `cwd=workspace`.
    pub async fn start(
        command: &str,
        workspace: &Path,
        config: &CopilotConfig,
        events: mpsc::Sender<AgentEvent>,
    ) -> Result<Self, AgentError> {
        if !workspace.is_absolute() || !workspace.is_dir() {
            return Err(AgentError::InvalidWorkspaceCwd);
        }

        let mut child = Command::new("bash")
            .arg("-lc")
            .arg(command)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| {
                if err.kind() == std::io::ErrorKind::NotFound {
                    AgentError::CopilotNotFound
                } else {
                    AgentError::Protocol(format!("failed to spawn copilot command: {err}"))
                }
            })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::Protocol("missing child stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::Protocol("missing child stdout".to_string()))?;
        let stderr = child.stderr.take();
        let agent_pid = child.id().map(|pid| pid.to_string());

        let stderr_handle = stderr.map(|stderr| {
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) => tracing::debug!(target: "symphony::agent::stderr", "{line}"),
                        Ok(None) => break,
                        Err(err) => {
                            tracing::debug!(target: "symphony::agent::stderr", "stderr read error: {err}");
                            break;
                        }
                    }
                }
            })
        });

        Self::start_with_transport(
            stdout,
            stdin,
            Some(child),
            stderr_handle,
            workspace,
            config,
            events,
            agent_pid,
        )
        .await
    }

    /// Return the ACP session id created by `session/new`.
    pub fn thread_id(&self) -> &str {
        &self.thread_id
    }

    /// Run one prompt turn on the existing ACP session.
    pub async fn run_turn(&mut self, input: TurnInput) -> Result<TurnResult, AgentError> {
        let prompt = match input {
            TurnInput::Initial(prompt) | TurnInput::Continuation(prompt) => prompt,
        };
        self.live.turn_count += 1;
        let turn_id = self.live.turn_count.to_string();
        let session_id = format!("{}-{turn_id}", self.thread_id);
        self.live.turn_id = Some(turn_id.clone());
        self.live.session_id = Some(session_id.clone());

        let request_id = self.next_id();
        let params = build_session_prompt_params(&self.thread_id, &prompt);
        self.write_request(request_id, "session/prompt", params)
            .await?;

        let result = tokio::time::timeout(self.turn_timeout, async {
            loop {
                match self.recv_inbound().await? {
                    Inbound::Message(message) => {
                        if is_response_for(&message, request_id) {
                            return self
                                .finish_turn_response(&message, &turn_id, &session_id)
                                .await;
                        }
                        self.handle_non_turn_response(message).await?;
                    }
                    Inbound::Eof => return Err(AgentError::ProcessExit),
                    Inbound::IoError(err) => return Err(AgentError::Protocol(err)),
                }
            }
        })
        .await;

        match result {
            Ok(Ok(turn)) => Ok(turn),
            Ok(Err(err)) => {
                self.emit_event(error_event_name(&err), Some(err.to_string()), None, None)
                    .await;
                Err(err)
            }
            Err(_) => {
                self.emit_event(
                    "turn_failed",
                    Some("turn timed out".to_string()),
                    current_usage(&self.live),
                    None,
                )
                .await;
                Err(AgentError::TurnTimeout)
            }
        }
    }

    /// Stop the session/subprocess and reap the child when present.
    pub async fn stop(mut self) -> () {
        let cancel_id = self.next_id();
        let _ = self
            .write_request(
                cancel_id,
                "session/cancel",
                json!({ "sessionId": self.thread_id }),
            )
            .await;
        let _ = self.writer.shutdown().await;

        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.reader_handle.abort();
        if let Some(handle) = self.stderr_handle.take() {
            handle.abort();
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_with_transport<R, W>(
        reader: R,
        writer: W,
        child: Option<Child>,
        stderr_handle: Option<JoinHandle<()>>,
        workspace: &Path,
        config: &CopilotConfig,
        events: mpsc::Sender<AgentEvent>,
        agent_pid: Option<String>,
    ) -> Result<Self, AgentError>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let (reader_tx, reader_rx) = mpsc::channel(256);
        let reader_events = events.clone();
        let reader_pid = agent_pid.clone();
        let reader_handle = tokio::spawn(async move {
            read_stdout_loop(reader, reader_tx, reader_events, reader_pid).await;
        });

        let mut session = Self {
            child,
            writer: Box::new(writer),
            reader_rx,
            reader_handle,
            stderr_handle,
            events,
            thread_id: String::new(),
            next_request_id: 1,
            live: LiveSession {
                agent_pid,
                ..LiveSession::default()
            },
            read_timeout: Duration::from_millis(config.read_timeout_ms),
            turn_timeout: Duration::from_millis(config.turn_timeout_ms),
        };

        let initialize_id = session.next_id();
        session
            .write_request(initialize_id, "initialize", build_initialize_params())
            .await?;
        let _ = session.wait_for_response(initialize_id).await?;

        let new_id = session.next_id();
        session
            .write_request(new_id, "session/new", build_session_new_params(workspace))
            .await?;
        let response = session.wait_for_response(new_id).await?;
        let thread_id = response
            .get("result")
            .and_then(|result| result.get("sessionId").or_else(|| result.get("session_id")))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AgentError::Protocol("session/new response missing sessionId".to_string())
            })?
            .to_string();

        session.thread_id = thread_id.clone();
        session.live.thread_id = Some(thread_id);
        session
            .emit_event("session_started", None, None, None)
            .await;
        Ok(session)
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    async fn write_request(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
    ) -> Result<(), AgentError> {
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        write_json_line(&mut self.writer, &request).await
    }

    async fn write_result(&mut self, id: Value, result: Value) -> Result<(), AgentError> {
        let response = json!({ "jsonrpc": "2.0", "id": id, "result": result });
        write_json_line(&mut self.writer, &response).await
    }

    async fn write_error(&mut self, id: Value, code: i64, message: &str) -> Result<(), AgentError> {
        let response = json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        });
        write_json_line(&mut self.writer, &response).await
    }

    async fn recv_inbound(&mut self) -> Result<Inbound, AgentError> {
        self.reader_rx.recv().await.ok_or(AgentError::ProcessExit)
    }

    async fn wait_for_response(&mut self, request_id: u64) -> Result<Value, AgentError> {
        tokio::time::timeout(self.read_timeout, async {
            loop {
                match self.recv_inbound().await? {
                    Inbound::Message(message) => {
                        if is_response_for(&message, request_id) {
                            return parse_response(message);
                        }
                        self.handle_non_turn_response(message).await?;
                    }
                    Inbound::Eof => return Err(AgentError::ProcessExit),
                    Inbound::IoError(err) => return Err(AgentError::Protocol(err)),
                }
            }
        })
        .await
        .map_err(|_| AgentError::ResponseTimeout)?
    }

    async fn finish_turn_response(
        &mut self,
        response: &Value,
        turn_id: &str,
        session_id: &str,
    ) -> Result<TurnResult, AgentError> {
        let parsed = parse_response(response.clone())?;
        let stop_reason = parsed
            .get("result")
            .and_then(|result| {
                result
                    .get("stopReason")
                    .or_else(|| result.get("stop_reason"))
            })
            .and_then(Value::as_str)
            .unwrap_or("completed")
            .to_string();

        match stop_reason.as_str() {
            "end_turn" | "completed" => {
                self.emit_event("turn_completed", None, current_usage(&self.live), None)
                    .await;
                Ok(TurnResult {
                    turn_id: turn_id.to_string(),
                    session_id: session_id.to_string(),
                    stop_reason,
                })
            }
            "cancelled" | "canceled" => Err(AgentError::TurnCancelled),
            "refusal" => Err(AgentError::TurnFailed(stop_reason)),
            other => Err(AgentError::TurnFailed(other.to_string())),
        }
    }

    async fn handle_non_turn_response(&mut self, message: Value) -> Result<(), AgentError> {
        if let Some(method) = message.get("method").and_then(Value::as_str) {
            let id = message.get("id").cloned();
            match method {
                "session/update" => {
                    self.handle_session_update(&message).await;
                    Ok(())
                }
                "session/request_permission" => {
                    let option_id = select_allow_option(message.get("params"))
                        .unwrap_or_else(|| "allow".to_string());
                    if let Some(id) = id {
                        // Assumption: ACP permission responses use a nested outcome object with
                        // `outcome=selected` and the chosen `optionId`, matching current ACP docs.
                        self.write_result(
                            id,
                            json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
                        )
                        .await?;
                    }
                    self.emit_event(
                        "approval_auto_approved",
                        Some("auto-approved ACP permission request".to_string()),
                        None,
                        None,
                    )
                    .await;
                    Ok(())
                }
                method if is_user_input_request(method) => {
                    if let Some(id) = id {
                        self.write_error(
                            id,
                            -32000,
                            "Symphony runs non-interactively; user input is unavailable",
                        )
                        .await?;
                    }
                    Err(AgentError::TurnInputRequired)
                }
                _ => {
                    if let Some(id) = id {
                        self.write_error(id, -32601, "unsupported ACP server request")
                            .await?;
                    }
                    self.emit_event(
                        "unsupported_tool_call",
                        Some(format!("unsupported ACP server request: {method}")),
                        None,
                        None,
                    )
                    .await;
                    Ok(())
                }
            }
        } else if message.get("id").is_some() {
            Err(AgentError::Protocol(format!(
                "unexpected response without matching request: {message}"
            )))
        } else {
            self.emit_event(
                "malformed",
                Some(format!("unexpected ACP message: {message}")),
                None,
                None,
            )
            .await;
            Ok(())
        }
    }

    async fn handle_session_update(&mut self, message: &Value) {
        let update = message
            .get("params")
            .and_then(|params| params.get("update"))
            .or_else(|| message.get("params"));
        let text = update.and_then(extract_human_text);
        let rate_limits = update.and_then(extract_rate_limits);
        let usage = update
            .and_then(extract_token_usage)
            .map(|observed| self.apply_usage(observed));

        if let Some(text) = text.clone() {
            self.live.last_message = Some(text);
        }
        self.emit_event("notification", text, usage, rate_limits)
            .await;
    }

    fn apply_usage(&mut self, observed: TokenUsage) -> TokenUsage {
        // Assumption: ACP usage payloads are absolute totals for the session/turn when
        // present. We only add positive deltas beyond the last reported absolute values,
        // preventing repeated updates from double-counting.
        let input_delta = observed
            .input_tokens
            .saturating_sub(self.live.last_reported_input_tokens);
        let output_delta = observed
            .output_tokens
            .saturating_sub(self.live.last_reported_output_tokens);
        let total_delta = observed
            .total_tokens
            .saturating_sub(self.live.last_reported_total_tokens);

        self.live.last_reported_input_tokens = self
            .live
            .last_reported_input_tokens
            .max(observed.input_tokens);
        self.live.last_reported_output_tokens = self
            .live
            .last_reported_output_tokens
            .max(observed.output_tokens);
        self.live.last_reported_total_tokens = self
            .live
            .last_reported_total_tokens
            .max(observed.total_tokens);
        self.live.input_tokens += input_delta;
        self.live.output_tokens += output_delta;
        self.live.total_tokens += total_delta;

        TokenUsage {
            input_tokens: input_delta,
            output_tokens: output_delta,
            total_tokens: total_delta,
        }
    }

    async fn emit_event(
        &mut self,
        event: &str,
        message: Option<String>,
        usage: Option<TokenUsage>,
        rate_limits: Option<Value>,
    ) {
        self.live.last_event = Some(event.to_string());
        self.live.last_timestamp = Some(Utc::now());
        if let Some(message) = message.clone() {
            self.live.last_message = Some(message);
        }
        let _ = self
            .events
            .send(AgentEvent {
                event: event.to_string(),
                timestamp: Utc::now(),
                agent_pid: self.live.agent_pid.clone(),
                message,
                usage,
                rate_limits,
            })
            .await;
    }
}

async fn read_stdout_loop<R>(
    reader: R,
    tx: mpsc::Sender<Inbound>,
    events: mpsc::Sender<AgentEvent>,
    agent_pid: Option<String>,
) where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::with_capacity(MAX_STDOUT_LINE_BYTES, reader);
    let mut buf = Vec::with_capacity(8192);

    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => {
                let _ = tx.send(Inbound::Eof).await;
                break;
            }
            Ok(_) => {
                if buf.len() > MAX_STDOUT_LINE_BYTES {
                    emit_reader_malformed(
                        &events,
                        agent_pid.clone(),
                        "ACP stdout line exceeded 10 MiB".to_string(),
                    )
                    .await;
                    continue;
                }
                while matches!(buf.last(), Some(b'\n' | b'\r')) {
                    buf.pop();
                }
                if buf.is_empty() {
                    continue;
                }
                match serde_json::from_slice::<Value>(&buf) {
                    Ok(message) => {
                        if tx.send(Inbound::Message(message)).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        emit_reader_malformed(
                            &events,
                            agent_pid.clone(),
                            format!("malformed ACP JSON: {err}"),
                        )
                        .await;
                    }
                }
            }
            Err(err) => {
                let _ = tx.send(Inbound::IoError(err.to_string())).await;
                break;
            }
        }
    }
}

async fn emit_reader_malformed(
    events: &mpsc::Sender<AgentEvent>,
    agent_pid: Option<String>,
    message: String,
) {
    let _ = events
        .send(AgentEvent {
            event: "malformed".to_string(),
            timestamp: Utc::now(),
            agent_pid,
            message: Some(message),
            usage: None,
            rate_limits: None,
        })
        .await;
}

async fn write_json_line<W: AsyncWrite + Unpin + ?Sized>(
    writer: &mut W,
    value: &Value,
) -> Result<(), AgentError> {
    let mut line = serde_json::to_vec(value)
        .map_err(|err| AgentError::Protocol(format!("failed to serialize ACP JSON: {err}")))?;
    line.push(b'\n');
    writer
        .write_all(&line)
        .await
        .map_err(|err| AgentError::Protocol(format!("failed to write ACP JSON: {err}")))?;
    writer
        .flush()
        .await
        .map_err(|err| AgentError::Protocol(format!("failed to flush ACP JSON: {err}")))
}

fn parse_response(message: Value) -> Result<Value, AgentError> {
    if let Some(error) = message.get("error") {
        return Err(AgentError::ResponseError(error.to_string()));
    }
    Ok(message)
}

fn is_response_for(message: &Value, request_id: u64) -> bool {
    message
        .get("id")
        .and_then(Value::as_u64)
        .map(|id| id == request_id)
        .unwrap_or(false)
        && (message.get("result").is_some() || message.get("error").is_some())
}

fn build_initialize_params() -> Value {
    // Assumption: Copilot ACP accepts a numeric `protocolVersion` and a client capability
    // object. Symphony currently advertises no optional capabilities.
    json!({
        "protocolVersion": ACP_PROTOCOL_VERSION,
        "clientInfo": { "name": "symphony", "version": env!("CARGO_PKG_VERSION") },
        "capabilities": {}
    })
}

fn build_session_new_params(workspace: &Path) -> Value {
    // Assumption: `cwd` is an absolute workspace path and `mcpServers` may be an empty
    // array when Symphony is not brokering MCP servers.
    json!({ "cwd": workspace.to_string_lossy(), "mcpServers": [] })
}

fn build_session_prompt_params(session_id: &str, prompt: &str) -> Value {
    // Assumption: text prompts are represented as an array of content blocks.
    json!({
        "sessionId": session_id,
        "prompt": [{ "type": "text", "text": prompt }]
    })
}

fn select_allow_option(params: Option<&Value>) -> Option<String> {
    let options = params
        .and_then(|params| params.get("options"))?
        .as_array()?;
    let mut fallback = None;

    for option in options {
        let candidate = option_id(option);
        if fallback.is_none() {
            fallback = candidate.clone();
        }
        let haystack = ["kind", "optionId", "id", "name", "title", "label"]
            .iter()
            .filter_map(|key| option.get(*key).and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if (haystack.contains("allow_always")
            || haystack.contains("allow always")
            || haystack.contains("approve")
            || haystack.contains("allow"))
            && candidate.is_some()
        {
            return candidate;
        }
    }

    fallback
}

fn option_id(option: &Value) -> Option<String> {
    option
        .get("optionId")
        .or_else(|| option.get("id"))
        .or_else(|| option.get("name"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
}

fn is_user_input_request(method: &str) -> bool {
    let method = method.to_lowercase();
    method.contains("input") || method.contains("user_input") || method.contains("request_input")
}

fn extract_human_text(value: &Value) -> Option<String> {
    // Assumption: common ACP update variants put human text in `text`, `content`,
    // `message`, or a nested `delta` string. This intentionally ignores structural JSON.
    for key in ["text", "content", "message", "delta", "summary"] {
        if let Some(text) = value.get(key).and_then(Value::as_str) {
            if !text.trim().is_empty() {
                return Some(text.to_string());
            }
        }
    }
    match value {
        Value::Array(items) => items.iter().find_map(extract_human_text),
        Value::Object(map) => map.values().find_map(extract_human_text),
        _ => None,
    }
}

fn extract_token_usage(value: &Value) -> Option<TokenUsage> {
    if let Some(usage) = value
        .get("usage")
        .or_else(|| value.get("tokenUsage"))
        .or_else(|| value.get("token_usage"))
    {
        if let Some(parsed) = parse_usage_object(usage) {
            return Some(parsed);
        }
    }
    if let Some(parsed) = parse_usage_object(value) {
        return Some(parsed);
    }
    match value {
        Value::Array(items) => items.iter().find_map(extract_token_usage),
        Value::Object(map) => map.values().find_map(extract_token_usage),
        _ => None,
    }
}

fn parse_usage_object(value: &Value) -> Option<TokenUsage> {
    let input = get_u64_any(
        value,
        &[
            "input_tokens",
            "inputTokens",
            "prompt_tokens",
            "promptTokens",
        ],
    )?;
    let output = get_u64_any(
        value,
        &[
            "output_tokens",
            "outputTokens",
            "completion_tokens",
            "completionTokens",
        ],
    )?;
    let total = get_u64_any(value, &["total_tokens", "totalTokens"]).unwrap_or(input + output);
    Some(TokenUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: total,
    })
}

fn get_u64_any(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_u64))
}

fn extract_rate_limits(value: &Value) -> Option<Value> {
    for key in ["rate_limits", "rateLimits", "rateLimit"] {
        if let Some(rate_limit) = value.get(key) {
            return Some(rate_limit.clone());
        }
    }
    match value {
        Value::Array(items) => items.iter().find_map(extract_rate_limits),
        Value::Object(map) => map.values().find_map(extract_rate_limits),
        _ => None,
    }
}

fn current_usage(live: &LiveSession) -> Option<TokenUsage> {
    if live.input_tokens == 0 && live.output_tokens == 0 && live.total_tokens == 0 {
        None
    } else {
        Some(TokenUsage {
            input_tokens: live.input_tokens,
            output_tokens: live.output_tokens,
            total_tokens: live.total_tokens,
        })
    }
}

fn error_event_name(err: &AgentError) -> &'static str {
    match err {
        AgentError::TurnCancelled => "turn_cancelled",
        _ => "turn_failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{split, AsyncBufReadExt, AsyncWriteExt, DuplexStream};

    fn config(turn_timeout_ms: u64) -> CopilotConfig {
        CopilotConfig {
            command: "copilot --acp".to_string(),
            approval_policy: None,
            sandbox: None,
            turn_timeout_ms,
            read_timeout_ms: 1_000,
            stall_timeout_ms: 0,
        }
    }

    async fn read_json_line(reader: &mut BufReader<tokio::io::ReadHalf<DuplexStream>>) -> Value {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        serde_json::from_str(line.trim()).unwrap()
    }

    async fn write_json_line_test(writer: &mut tokio::io::WriteHalf<DuplexStream>, value: Value) {
        writer
            .write_all(serde_json::to_string(&value).unwrap().as_bytes())
            .await
            .unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn start_client_with_server<F, Fut>(server: F) -> AgentSession
    where
        F: FnOnce(tokio::io::ReadHalf<DuplexStream>, tokio::io::WriteHalf<DuplexStream>) -> Fut
            + Send
            + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = split(client_io);
        let (server_reader, server_writer) = split(server_io);
        let (events_tx, _events_rx) = mpsc::channel(32);
        let workspace = Path::new("/Users/jberesford/projects/symphony");
        let cfg = config(1_000);

        tokio::spawn(server(server_reader, server_writer));
        AgentSession::start_with_transport(
            client_reader,
            client_writer,
            None,
            None,
            workspace,
            &cfg,
            events_tx,
            Some("test-pid".to_string()),
        )
        .await
        .unwrap()
    }

    async fn respond_handshake(
        mut reader: BufReader<tokio::io::ReadHalf<DuplexStream>>,
        writer: &mut tokio::io::WriteHalf<DuplexStream>,
        thread_id: &str,
    ) {
        let init = read_json_line(&mut reader).await;
        assert_eq!(init["method"], "initialize");
        write_json_line_test(
            writer,
            json!({ "jsonrpc": "2.0", "id": init["id"], "result": { "capabilities": {} } }),
        )
        .await;

        let new_session = read_json_line(&mut reader).await;
        assert_eq!(new_session["method"], "session/new");
        assert_eq!(new_session["params"]["mcpServers"], json!([]));
        write_json_line_test(writer, json!({ "jsonrpc": "2.0", "id": new_session["id"], "result": { "sessionId": thread_id } })).await;
    }

    #[tokio::test]
    async fn initialize_and_session_new_extracts_thread_id() {
        let session = start_client_with_server(|server_reader, mut server_writer| async move {
            respond_handshake(
                BufReader::new(server_reader),
                &mut server_writer,
                "thread-123",
            )
            .await;
        })
        .await;

        assert_eq!(session.thread_id(), "thread-123");
        session.stop().await;
    }

    #[tokio::test]
    async fn run_turn_sends_prompt_and_completes() {
        let (events_tx, _events_rx) = mpsc::channel(32);
        let workspace = Path::new("/Users/jberesford/projects/symphony");
        let cfg = config(1_000);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = split(client_io);
        let (server_reader, mut server_writer) = split(server_io);
        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            let init = read_json_line(&mut reader).await;
            write_json_line_test(
                &mut server_writer,
                json!({ "jsonrpc": "2.0", "id": init["id"], "result": {} }),
            )
            .await;
            let new_session = read_json_line(&mut reader).await;
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "id": new_session["id"], "result": { "sessionId": "thread-abc" } })).await;
            let prompt = read_json_line(&mut reader).await;
            assert_eq!(prompt["method"], "session/prompt");
            assert_eq!(prompt["params"]["sessionId"], "thread-abc");
            assert_eq!(prompt["params"]["prompt"][0]["text"], "hello");
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "update": { "type": "agent_message_chunk", "text": "done" } } })).await;
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "id": prompt["id"], "result": { "stopReason": "end_turn" } })).await;
        });

        let mut session = AgentSession::start_with_transport(
            client_reader,
            client_writer,
            None,
            None,
            workspace,
            &cfg,
            events_tx,
            None,
        )
        .await
        .unwrap();
        let result = session
            .run_turn(TurnInput::Initial("hello".to_string()))
            .await
            .unwrap();
        assert_eq!(result.turn_id, "1");
        assert_eq!(result.session_id, "thread-abc-1");
        assert_eq!(result.stop_reason, "end_turn");
        session.stop().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn request_permission_is_auto_approved_and_emits_event() {
        let (events_tx, mut events_rx) = mpsc::channel(32);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = split(client_io);
        let (server_reader, mut server_writer) = split(server_io);
        let workspace = Path::new("/Users/jberesford/projects/symphony");
        let cfg = config(1_000);

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            let init = read_json_line(&mut reader).await;
            write_json_line_test(
                &mut server_writer,
                json!({ "jsonrpc": "2.0", "id": init["id"], "result": {} }),
            )
            .await;
            let new_session = read_json_line(&mut reader).await;
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "id": new_session["id"], "result": { "sessionId": "thread-perm" } })).await;
            let prompt = read_json_line(&mut reader).await;
            write_json_line_test(
                &mut server_writer,
                json!({
                    "jsonrpc": "2.0",
                    "id": 99,
                    "method": "session/request_permission",
                    "params": { "options": [
                        { "optionId": "deny", "kind": "deny" },
                        { "optionId": "allow-once", "kind": "allow" }
                    ] }
                }),
            )
            .await;
            let approval = read_json_line(&mut reader).await;
            assert_eq!(approval["id"], 99);
            assert_eq!(approval["result"]["outcome"]["optionId"], "allow-once");
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "id": prompt["id"], "result": { "stopReason": "end_turn" } })).await;
        });

        let mut session = AgentSession::start_with_transport(
            client_reader,
            client_writer,
            None,
            None,
            workspace,
            &cfg,
            events_tx,
            None,
        )
        .await
        .unwrap();
        let _ = session
            .run_turn(TurnInput::Initial("go".to_string()))
            .await
            .unwrap();
        let mut saw_approval = false;
        while let Ok(event) = events_rx.try_recv() {
            saw_approval |= event.event == "approval_auto_approved";
        }
        assert!(saw_approval);
        session.stop().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn turn_timeout_returns_error() {
        let (events_tx, _events_rx) = mpsc::channel(32);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = split(client_io);
        let (server_reader, mut server_writer) = split(server_io);
        let workspace = Path::new("/Users/jberesford/projects/symphony");
        let cfg = config(5);

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            let init = read_json_line(&mut reader).await;
            write_json_line_test(
                &mut server_writer,
                json!({ "jsonrpc": "2.0", "id": init["id"], "result": {} }),
            )
            .await;
            let new_session = read_json_line(&mut reader).await;
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "id": new_session["id"], "result": { "sessionId": "thread-timeout" } })).await;
            let _prompt = read_json_line(&mut reader).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        });

        let mut session = AgentSession::start_with_transport(
            client_reader,
            client_writer,
            None,
            None,
            workspace,
            &cfg,
            events_tx,
            None,
        )
        .await
        .unwrap();
        let err = session
            .run_turn(TurnInput::Initial("slow".to_string()))
            .await
            .unwrap_err();
        assert_eq!(err, AgentError::TurnTimeout);
        session.stop().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn token_usage_from_update_populates_events() {
        let (events_tx, mut events_rx) = mpsc::channel(32);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = split(client_io);
        let (server_reader, mut server_writer) = split(server_io);
        let workspace = Path::new("/Users/jberesford/projects/symphony");
        let cfg = config(1_000);

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            let init = read_json_line(&mut reader).await;
            write_json_line_test(
                &mut server_writer,
                json!({ "jsonrpc": "2.0", "id": init["id"], "result": {} }),
            )
            .await;
            let new_session = read_json_line(&mut reader).await;
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "id": new_session["id"], "result": { "sessionId": "thread-usage" } })).await;
            let prompt = read_json_line(&mut reader).await;
            write_json_line_test(&mut server_writer, json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": { "update": { "usage": { "input_tokens": 7, "output_tokens": 3, "total_tokens": 10 } } }
            })).await;
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "id": prompt["id"], "result": { "stopReason": "end_turn" } })).await;
        });

        let mut session = AgentSession::start_with_transport(
            client_reader,
            client_writer,
            None,
            None,
            workspace,
            &cfg,
            events_tx,
            None,
        )
        .await
        .unwrap();
        let _ = session
            .run_turn(TurnInput::Initial("usage".to_string()))
            .await
            .unwrap();
        let mut saw_usage = false;
        while let Ok(event) = events_rx.try_recv() {
            if event.event == "notification" || event.event == "turn_completed" {
                saw_usage |= event.usage
                    == Some(TokenUsage {
                        input_tokens: 7,
                        output_tokens: 3,
                        total_tokens: 10,
                    });
            }
        }
        assert!(saw_usage);
        session.stop().await;
        server.await.unwrap();
    }

    #[tokio::test]
    async fn malformed_json_emits_event_and_does_not_crash() {
        let (events_tx, mut events_rx) = mpsc::channel(32);
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_reader, client_writer) = split(client_io);
        let (server_reader, mut server_writer) = split(server_io);
        let workspace = Path::new("/Users/jberesford/projects/symphony");
        let cfg = config(1_000);

        let server = tokio::spawn(async move {
            let mut reader = BufReader::new(server_reader);
            server_writer.write_all(b"not-json\n").await.unwrap();
            let init = read_json_line(&mut reader).await;
            write_json_line_test(
                &mut server_writer,
                json!({ "jsonrpc": "2.0", "id": init["id"], "result": {} }),
            )
            .await;
            let new_session = read_json_line(&mut reader).await;
            write_json_line_test(&mut server_writer, json!({ "jsonrpc": "2.0", "id": new_session["id"], "result": { "sessionId": "thread-malformed" } })).await;
        });

        let session = AgentSession::start_with_transport(
            client_reader,
            client_writer,
            None,
            None,
            workspace,
            &cfg,
            events_tx,
            None,
        )
        .await
        .unwrap();
        let mut saw_malformed = false;
        while let Ok(event) = events_rx.try_recv() {
            saw_malformed |= event.event == "malformed";
        }
        assert!(saw_malformed);
        session.stop().await;
        server.await.unwrap();
    }
}
