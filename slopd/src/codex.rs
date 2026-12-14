//! Codex fork API and rollout transcript normalization.
//!
//! Codex panes are deliberately standalone processes. slopd learns lifecycle
//! and transcript paths from Codex hooks, then tails each pane's rollout JSONL
//! just as it does Claude's transcript.

use serde_json::{Value, json};

pub type TranscriptRecord = (String, Value);

pub(super) const RESUME_RETRIES: u8 = 4;

/// A local session id and a raw terminal are both available while Codex is
/// still displaying "Resuming session…". That account lookup can time out
/// during boot. Wait for the composer without ever submitting a test prompt.
pub(super) fn watch_resume(
    config: &std::sync::Arc<libslop::SlopdConfig>,
    panes: &super::PaneMap,
    events: &super::EventTx,
    id: &str,
    session: &str,
    env: Vec<String>,
    remaining: Option<u8>,
) {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let state = panes.get_or_insert(id);
    state.codex_resuming.store(true, Ordering::Release);
    let id = id.to_owned();
    let session = session.to_owned();
    let config = config.clone();
    let panes = panes.clone();
    let events = events.clone();
    tokio::spawn(async move {
        let deadline = tokio::time::Instant::now() + libslop::RESTORE_READY_TIMEOUT;
        let option = libslop::TmuxOption::SlopdCodexResumeRetries.as_str();
        // None means the launch environment is known only to this process.
        let mut left = remaining.unwrap_or(RESUME_RETRIES).min(RESUME_RETRIES);
        if remaining.is_some() {
            let _ = super::tmux_set_pane_option(&config, &id, option, &left.to_string()).await;
        }
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(150)).await;
            if !panes
                .get(&id)
                .is_some_and(|current| std::sync::Arc::ptr_eq(&state, &current))
            {
                break;
            }
            let Ok(info) = super::tmux(&config)
                .args([
                    "display-message",
                    "-p",
                    "-t",
                    &id,
                    "#{pane_dead} #{pane_dead_status} #{pane_tty} #{cursor_flag} #{@slopd_session_id}",
                ])
                .output()
                .await
            else {
                break;
            };
            if !info.status.success() {
                break;
            }
            let fields = String::from_utf8_lossy(&info.stdout);
            let mut fields = fields.trim_end().splitn(5, ' ');
            let dead = fields.next() == Some("1");
            let status = fields.next();
            let tty = fields.next().unwrap_or_default();
            // A selection menu also uses › but hides the input cursor.
            let cursor = fields.next() == Some("1");
            let Some(bound) = fields.next() else { continue };
            if bound != session {
                break;
            }
            if !dead && (!cursor || !super::raw_terminal(tty)) {
                continue;
            }
            let mut capture = super::tmux(&config);
            capture.args(["capture-pane", "-p", "-t", &id]);
            if dead {
                capture.args(["-S", "-20"]);
            }
            let Ok(out) = capture.output().await else {
                break;
            };
            if !out.status.success() {
                break;
            }
            let screen = String::from_utf8_lossy(&out.stdout);
            if dead {
                // Never restart a completed session, a different error, or a
                // process the user has already interacted with.
                if status != Some("1")
                    || left == 0
                    || *state.detailed_state.lock().unwrap()
                        != libslop::PaneDetailedState::BootingUp
                    || !routing_timeout(&screen)
                {
                    break;
                }
                left -= 1;
                tracing::warn!(
                    "backup: Codex routing timed out on {id}, retrying resume ({}/{RESUME_RETRIES})",
                    RESUME_RETRIES - left
                );
                // Without -k tmux refuses to replace a process that is live.
                let mut cmd = super::tmux(&config);
                if remaining.is_some() {
                    cmd.args(["set-option", "-pt", &id, option, &left.to_string(), ";"]);
                }
                cmd.args(["respawn-pane", "-t", &id]);
                for value in &env {
                    cmd.args(["-e", value]);
                }
                if !cmd.output().await.is_ok_and(|out| out.status.success()) {
                    break;
                }
                continue;
            }
            if composer_ready(&screen) {
                super::set_pane_detailed_state(
                    &config,
                    &id,
                    &libslop::PaneDetailedState::Ready,
                    Some(&libslop::PaneDetailedState::BootingUp),
                    &events,
                    &panes,
                )
                .await;
                let _ = super::tmux_unset_pane_option(&config, &id, option).await;
                break;
            }
        }
        state.codex_resuming.store(false, Ordering::Release);
    });
}

fn composer_ready(screen: &str) -> bool {
    let mut lines = screen.lines().rev().map(str::trim);
    lines
        .find(|line| line.starts_with('›'))
        .is_some_and(|prompt| {
            let text = prompt.trim_start_matches('›').trim_start();
            !text.starts_with("Error:")
                && !text
                    .split_once(". ")
                    .is_some_and(|(number, _)| number.parse::<u32>().is_ok())
        })
        && !lines
            .find(|line| !line.is_empty() && !line.chars().all(|c| c == '─'))
            .is_some_and(|line| matches!(line, "Resuming session…" | "Resuming session..."))
}

fn routing_timeout(screen: &str) -> bool {
    // tmux may wrap the diagnostic in the middle of a word.
    let compact: String = super::dead_pane_output_tail(screen)
        .split_whitespace()
        .collect();
    compact.rsplit_once("Error:").is_some_and(|(_, error)| {
        error.starts_with(
            "account/readfailed:account/readfailed:workspaceroutingdiscoverytimedout(code-32603)",
        )
    })
}

/// A saved path may point at a different thread, including a child rollout.
/// Only bind a resumed pane to a file whose header identifies that session.
pub fn resume_offset(path: &str, session_id: &str) -> Option<u64> {
    use std::io::{BufRead, BufReader, Read};
    let file = std::fs::File::open(path).ok()?;
    let end = file.metadata().ok()?.len();
    let first = BufReader::new(file)
        .take(4 * 1024 * 1024)
        .lines()
        .next()?
        .ok()?;
    let meta: Value = serde_json::from_str(&first).ok()?;
    (meta["type"] == "session_meta" && meta["payload"]["id"] == session_id).then_some(end)
}

/// Create a durable fork through Codex's public app-server protocol, then close
/// the helper before the standalone TUI takes ownership with `codex resume`.
/// No turn is started and no shared daemon is needed.
pub async fn fork_session(
    mut command: tokio::process::Command,
    source: &str,
    source_path: Option<&str>,
    cwd: &std::path::Path,
    verify_caller: bool,
) -> Result<String, String> {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let mut child = command
        .args(["app-server", "--listen", "stdio://"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("failed to start Codex app-server: {error}"))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut stderr = child.stderr.take().unwrap();
    let mut errors = tokio::spawn(async move {
        let mut captured = Vec::new();
        let mut buffer = [0_u8; 4096];
        while let Ok(count) = stderr.read(&mut buffer).await {
            if count == 0 {
                break;
            }
            let keep = count.min(8192_usize.saturating_sub(captured.len()));
            captured.extend_from_slice(&buffer[..keep]);
        }
        String::from_utf8_lossy(&captured).into_owned()
    });
    let fork_timeout = {
        #[cfg(feature = "testing")]
        {
            std::env::var("SLOPD_TEST_CODEX_FORK_TIMEOUT_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .map(Duration::from_millis)
                .unwrap_or(Duration::from_secs(10))
        }
        #[cfg(not(feature = "testing"))]
        {
            Duration::from_secs(10)
        }
    };
    let result = tokio::time::timeout(fork_timeout, async {
        rpc(
            &mut stdin,
            &mut stdout,
            1,
            "initialize",
            json!({
                "clientInfo": {"name": "slopd", "version": env!("CARGO_PKG_VERSION")},
                "capabilities": {"experimentalApi": true}
            }),
        )
        .await?;
        stdin
            .write_all(b"{\"method\":\"initialized\"}\n")
            .await
            .map_err(|e| e.to_string())?;
        if verify_caller {
            let response = rpc(
                &mut stdin,
                &mut stdout,
                2,
                "thread/read",
                json!({
                    "threadId": source, "includeTurns": false
                }),
            )
            .await?;
            let thread = &response["thread"];
            // Source describes creation, not the current frontend: the TUI
            // can resume threads originally created by an editor or exec.
            let top_level_source = matches!(
                thread["source"].as_str(),
                Some("cli" | "vscode" | "exec" | "appServer")
            ) || thread["source"]["custom"].is_string();
            if thread["id"].as_str() != Some(source)
                || !thread["parentThreadId"].is_null()
                || !top_level_source
            {
                return Err("Codex caller identity is not a top-level thread".to_string());
            }
        }
        let response = rpc(
            &mut stdin,
            &mut stdout,
            3,
            "thread/fork",
            json!({
                "threadId": source, "path": source_path, "cwd": cwd, "excludeTurns": true,
                "deferGoalContinuation": true, "ephemeral": false
            }),
        )
        .await?;
        response
            .pointer("/thread/id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && *id != source)
            .map(str::to_string)
            .ok_or_else(|| "Codex thread/fork did not return a new thread ID".to_string())
    })
    .await
    .unwrap_or_else(|_| Err("Codex app-server fork timed out".to_string()));

    // EOF requests shutdown. Do not hand off to the TUI while the API process
    // might still own the fork or have pending writes to its history.
    drop(stdin);
    let stopped = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
    let status = match stopped {
        Ok(Ok(status)) => Some(status),
        _ => {
            let _ = child.kill().await;
            None
        }
    };
    let diagnostics = match tokio::time::timeout(Duration::from_secs(1), &mut errors).await {
        Ok(Ok(text)) => text,
        _ => {
            errors.abort();
            String::new()
        }
    };
    match result {
        Err(error) => Err(format!(
            "{error}{}",
            if diagnostics.is_empty() {
                String::new()
            } else {
                format!(": {}", diagnostics.trim())
            }
        )),
        Ok(id) if status.is_some_and(|status| status.success()) => Ok(id),
        Ok(_) => Err(format!(
            "Codex app-server did not shut down cleanly: {diagnostics}"
        )),
    }
}

async fn rpc(
    stdin: &mut tokio::process::ChildStdin,
    stdout: &mut tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value, String> {
    use tokio::io::AsyncWriteExt;
    let request = json!({"id": id, "method": method, "params": params});
    stdin
        .write_all(format!("{request}\n").as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    while let Some(line) = stdout.next_line().await.map_err(|e| e.to_string())? {
        let response: Value = serde_json::from_str(&line)
            .map_err(|error| format!("invalid Codex app-server response: {error}"))?;
        if response.get("id") == Some(&json!(id)) {
            if let Some(error) = response.get("error") {
                return Err(format!("Codex {method}: {error}"));
            }
            return response
                .get("result")
                .cloned()
                .ok_or_else(|| format!("Codex {method} response has no result"));
        }
        // Notifications can precede responses. A request for client-side work
        // is unexpected: this helper only reads metadata and forks history.
        if response.get("id").is_some() && response.get("method").is_some() {
            return Err("Codex app-server requested unexpected client interaction".to_string());
        }
    }
    Err(format!(
        "Codex app-server exited before replying to {method}"
    ))
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskFailure {
    pub error: Value,
    pub code: Option<String>,
    pub retryable: bool,
}

/// Convert one Codex rollout JSONL entry into slopd's public transcript shape.
///
/// `event_msg` user/agent messages duplicate `response_item` messages, so only
/// the latter are emitted. Metadata and lifecycle entries remain available to
/// the state backstop but are not exposed as transcript messages.
pub fn transcript_record(record: &Value) -> Option<TranscriptRecord> {
    if let Some(failure) = task_failure(record) {
        return Some((
            "turn_failed".to_string(),
            json!({
                "turn_id": record.pointer("/payload/turn_id").cloned().unwrap_or(Value::Null),
                "error": failure.error,
                "error_code": failure.code,
                "retryable": failure.retryable,
            }),
        ));
    }
    if record.get("type").and_then(Value::as_str) != Some("response_item") {
        return None;
    }
    let payload = record.get("payload")?;
    match payload.get("type").and_then(Value::as_str)? {
        "message" => {
            let role = payload.get("role").and_then(Value::as_str)?;
            let event_type = match role {
                "user" => "userMessage",
                "assistant" => "agentMessage",
                // Never expose system/developer instructions as user transcript.
                _ => return None,
            };
            let text = content_text(payload.get("content"));
            if role == "user" && text.as_deref().is_some_and(is_internal_environment_context) {
                return None;
            }
            Some((
                event_type.to_string(),
                json!({
                    "role": role,
                    "text": text,
                    "content": payload.get("content").cloned().unwrap_or(Value::Null),
                    // Keep the small, stable subset slopd-acp needs to group
                    // chunks and distinguish commentary from the final answer.
                    "id": payload.get("id").cloned().unwrap_or(Value::Null),
                    "phase": payload.get("phase").cloned().unwrap_or(Value::Null),
                }),
            ))
        }
        "reasoning" => Some((
            "reasoning".to_string(),
            json!({
                "text": content_text(payload.get("summary"))
                    .or_else(|| content_text(payload.get("content"))),
                "summary": payload.get("summary").cloned().unwrap_or(Value::Null),
                "content": payload.get("content").cloned().unwrap_or(Value::Null),
            }),
        )),
        "function_call" | "custom_tool_call" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            Some((
                tool_event_type(name).to_string(),
                json!({
                    "name": name,
                    "arguments": payload.get("arguments")
                        .or_else(|| payload.get("input"))
                        .cloned()
                        .unwrap_or(Value::Null),
                    "call_id": payload.get("call_id").cloned().unwrap_or(Value::Null),
                }),
            ))
        }
        "function_call_output" | "custom_tool_call_output" => Some((
            "toolResult".to_string(),
            json!({
                "call_id": payload.get("call_id").cloned().unwrap_or(Value::Null),
                "output": payload.get("output").cloned().unwrap_or(Value::Null),
            }),
        )),
        _ => None,
    }
}

pub fn task_failure(record: &Value) -> Option<TaskFailure> {
    if record.get("type").and_then(Value::as_str) != Some("event_msg")
        || record.pointer("/payload/type").and_then(Value::as_str) != Some("task_complete")
    {
        return None;
    }
    let error = record.pointer("/payload/error")?.clone();
    if error.is_null() {
        return None;
    }
    let code = error
        .get("codex_error_info")
        .and_then(error_info_code)
        .or_else(|| {
            error
                .get("code")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
    let retryable = code.as_deref().is_some_and(retryable_error_code)
        || code.as_deref() == Some("other")
            && error
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| {
                    message.starts_with("stream disconnected before completion")
                });
    Some(TaskFailure {
        error,
        code,
        retryable,
    })
}

pub fn task_completed_successfully(record: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some("event_msg")
        && record.pointer("/payload/type").and_then(Value::as_str) == Some("task_complete")
        && record.pointer("/payload/error").is_none_or(Value::is_null)
}

fn error_info_code(value: &Value) -> Option<String> {
    match value {
        Value::String(code) => Some(code.clone()),
        Value::Object(info) if info.len() == 1 => info.keys().next().cloned(),
        _ => None,
    }
}

fn retryable_error_code(code: &str) -> bool {
    matches!(
        code,
        "server_overloaded"
            | "server_is_overloaded"
            | "rate_limit_exceeded"
            | "usage_limit_exceeded"
            | "slow_down"
            | "connection_failed"
            | "http_connection_failed"
            | "response_stream_connection_failed"
            | "response_stream_disconnected"
            | "response_too_many_failed_attempts"
            | "server_error"
            | "internal_server_error"
            | "service_unavailable_error"
            | "request_timeout"
            | "internal_error"
            | "flex_unavailable"
    )
}

fn content_text(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(text) = value.as_str() {
        return Some(text.to_string());
    }
    let parts = value.as_array()?;
    let text = parts
        .iter()
        .filter_map(|part| {
            part.get("text")
                .and_then(Value::as_str)
                .or_else(|| part.get("input_text").and_then(Value::as_str))
                .or_else(|| part.get("output_text").and_then(Value::as_str))
        })
        .collect::<Vec<_>>()
        .join("");
    (!text.is_empty()).then_some(text)
}

fn is_internal_environment_context(text: &str) -> bool {
    let text = text.trim();
    text.starts_with("<environment_context>") && text.ends_with("</environment_context>")
}

fn tool_event_type(name: &str) -> &'static str {
    match name {
        "exec_command" | "write_stdin" => "commandExecution",
        "apply_patch" => "fileChange",
        "update_plan" => "plan",
        "web_search" | "web.run" => "webSearch",
        name if name.starts_with("mcp__") => "mcpToolCall",
        _ => "toolCall",
    }
}

/// State-machine backstop from raw rollout records. Hooks are authoritative;
/// this keeps restart recovery and a briefly missed hook correct.
pub fn transcript_state(record: &Value) -> Option<libslop::PaneDetailedState> {
    match (
        record.get("type").and_then(Value::as_str),
        record.pointer("/payload/type").and_then(Value::as_str),
    ) {
        (Some("event_msg"), Some("task_started")) => {
            Some(libslop::PaneDetailedState::BusyProcessing)
        }
        (Some("event_msg"), Some("task_complete" | "turn_aborted" | "error")) => {
            Some(libslop::PaneDetailedState::Ready)
        }
        (Some("response_item"), Some("function_call" | "custom_tool_call")) => {
            Some(libslop::PaneDetailedState::BusyToolUse)
        }
        (Some("response_item"), Some("function_call_output" | "custom_tool_call_output")) => {
            Some(libslop::PaneDetailedState::BusyProcessing)
        }
        _ => None,
    }
}

pub fn prompt_submitted(record: &Value) -> bool {
    record.get("type").and_then(Value::as_str) == Some("event_msg")
        && record.pointer("/payload/type").and_then(Value::as_str) == Some("task_started")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_waits_for_loading_and_ignores_an_older_routing_failure() {
        assert!(!composer_ready(
            "  Resuming session…\n────\n› \n ? for shortcuts"
        ));
        assert!(composer_ready("  open thread\n────\n› \n ? for shortcuts"));
        let failure = "› Error: account/read failed: account/read failed: workspace routing discovery t\nimed out (code -32603)";
        assert!(!composer_ready(failure));
        assert!(routing_timeout(failure));
        assert!(!routing_timeout(&format!(
            "{failure}\nError: missing session"
        )));
        assert!(!routing_timeout("Error: sign in required"));
    }

    #[test]
    fn resume_requires_the_live_composer_not_a_menu_or_old_message() {
        assert!(!composer_ready(
            "Hooks need review\n› 1. Review hooks\n  2. Trust all and continue"
        ));
        assert!(!composer_ready(
            "Resuming session...\n────\n› Ask Codex to do anything"
        ));
        assert!(composer_ready(
            "Resuming session…\n\n• End of previous reply\n────\n› Ask Codex to do anything"
        ));
    }

    #[test]
    fn resume_offset_requires_the_main_rollout_identity() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let path = path.to_str().unwrap();
        assert_eq!(resume_offset(path, "main"), None);
        let contents = "{\"type\":\"session_meta\",\"payload\":{\"id\":\"main\"}}\n{}\n";
        std::fs::write(path, contents).unwrap();
        assert_eq!(resume_offset(path, "main"), Some(contents.len() as u64));
        assert_eq!(resume_offset(path, "child"), None);
        std::fs::write(path, "invalid\n").unwrap();
        assert_eq!(resume_offset(path, "main"), None);
    }

    #[test]
    fn normalizes_messages_without_exposing_instructions() {
        let user = json!({
            "type": "response_item",
            "payload": {
                "type":"message",
                "role":"user",
                "id":"msg-1",
                "phase":"commentary",
                "content":[{"type":"input_text","text":"hello"}]
            }
        });
        let (kind, payload) = transcript_record(&user).unwrap();
        assert_eq!(kind, "userMessage");
        assert_eq!(payload["text"], "hello");
        assert_eq!(payload["id"], "msg-1");
        assert_eq!(payload["phase"], "commentary");

        let developer = json!({
            "type": "response_item",
            "payload": {"type":"message","role":"developer","content":[{"type":"input_text","text":"secret"}]}
        });
        assert!(transcript_record(&developer).is_none());

        let environment = json!({
            "type": "response_item",
            "payload": {
                "type":"message",
                "role":"user",
                "content":[{
                    "type":"input_text",
                    "text":"<environment_context>\n  <cwd>/work</cwd>\n</environment_context>"
                }]
            }
        });
        assert!(transcript_record(&environment).is_none());
    }

    #[test]
    fn normalizes_tools_and_lifecycle() {
        let call = json!({
            "type":"response_item",
            "payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"pwd\"}","call_id":"1"}
        });
        assert_eq!(transcript_record(&call).unwrap().0, "commandExecution");
        assert_eq!(
            transcript_state(&call),
            Some(libslop::PaneDetailedState::BusyToolUse)
        );
        let started = json!({"type":"event_msg","payload":{"type":"task_started"}});
        assert!(prompt_submitted(&started));
        assert_eq!(
            transcript_state(&started),
            Some(libslop::PaneDetailedState::BusyProcessing)
        );
    }

    #[test]
    fn classifies_structured_task_failures_without_matching_display_text() {
        for code in [
            "server_overloaded",
            "rate_limit_exceeded",
            "usage_limit_exceeded",
            "connection_failed",
            "response_stream_connection_failed",
            "response_stream_disconnected",
            "response_too_many_failed_attempts",
            "server_error",
            "internal_server_error",
            "request_timeout",
            "internal_error",
            "flex_unavailable",
        ] {
            let record = json!({
                "type":"event_msg",
                "payload":{
                    "type":"task_complete",
                    "turn_id":"turn-1",
                    "error":{"message":"localized text", "codex_error_info":code}
                }
            });
            let failure = task_failure(&record).expect("task failure");
            assert_eq!(failure.code.as_deref(), Some(code));
            assert!(failure.retryable, "{code} should be retryable");
        }

        for code in [
            "session_budget_exceeded",
            "cyber_policy",
            "bio_policy",
            "misalignment_policy_violation",
            "too_many_denials",
            "authentication_error",
            "unauthorized",
            "bad_request",
            "invalid_prompt",
            "invalid_request",
            "context_length_exceeded",
            "context_window_exceeded",
            "sandbox_error",
            "active_turn_not_steerable",
            "thread_rollback_failed",
            "executor_version_incompatible",
            "unrecognized_future_error",
        ] {
            let record = json!({
                "type":"event_msg",
                "payload":{
                    "type":"task_complete",
                    "error":{"message":"action required", "codex_error_info":code}
                }
            });
            assert!(
                !task_failure(&record).unwrap().retryable,
                "{code} should not retry"
            );
        }
    }

    #[test]
    fn accepts_object_error_info_and_legacy_disconnects() {
        for code in [
            "http_connection_failed",
            "response_stream_connection_failed",
            "response_stream_disconnected",
            "response_too_many_failed_attempts",
        ] {
            let mut connection = json!({
                "type":"event_msg",
                "payload":{
                    "type":"task_complete",
                    "error":{
                        "message":"connection failed",
                        "codex_error_info":{}
                    }
                }
            });
            connection["payload"]["error"]["codex_error_info"][code] =
                json!({"http_status_code":null});
            let failure = task_failure(&connection).unwrap();
            assert_eq!(failure.code.as_deref(), Some(code));
            assert!(failure.retryable, "{code} should be retryable");
        }

        let legacy = json!({
            "type":"event_msg",
            "payload":{
                "type":"task_complete",
                "error":{
                    "message":"stream disconnected before completion: transport closed",
                    "codex_error_info":"other"
                }
            }
        });
        assert!(task_failure(&legacy).unwrap().retryable);
    }

    #[test]
    fn exposes_failed_turns_as_durable_transcript_records() {
        let failed = json!({
            "type":"event_msg",
            "payload":{
                "type":"task_complete",
                "turn_id":"turn-capacity",
                "error":{
                    "message":"Selected model is at capacity.",
                    "codex_error_info":"server_overloaded"
                }
            }
        });
        let (kind, payload) = transcript_record(&failed).unwrap();
        assert_eq!(kind, "turn_failed");
        assert_eq!(payload["turn_id"], "turn-capacity");
        assert_eq!(payload["error_code"], "server_overloaded");
        assert_eq!(payload["retryable"], true);

        let complete = json!({"type":"event_msg","payload":{"type":"task_complete"}});
        assert!(task_completed_successfully(&complete));
        assert!(transcript_record(&complete).is_none());
    }
}
