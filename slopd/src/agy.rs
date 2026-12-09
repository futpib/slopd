//! Antigravity CLI (`agy`) hook and transcript normalization.
//!
//! agy runs as a TUI in the pane. Its hooks (`~/.gemini/config/hooks.json`)
//! send camelCase payloads and have no prompt-submit or permission hooks, so
//! slopd reads turn state from model invocations and from `Stop`. Each hook
//! names the conversation's `transcript_full.jsonl`, which slopd tails.

use serde_json::{Value, json};

/// Map an agy hook into slopd's hook vocabulary. The payload keeps agy's own
/// fields and gains `session_id` (agy's `conversationId`) and
/// `transcript_path` (its `transcriptPath`). `Stop` becomes
/// `Stop`, `StopFailure` or `StopCancelled` by its `terminationReason`; a
/// failure also gets `error_code`, the lowercased reason.
pub fn normalize_hook(event: String, mut payload: Value) -> (String, Value) {
    if let Some(object) = payload.as_object_mut() {
        for (agy_key, key) in [
            ("conversationId", "session_id"),
            ("transcriptPath", "transcript_path"),
        ] {
            if let Some(value) = object.get(agy_key).cloned() {
                object.insert(key.to_string(), value);
            }
        }
    }
    if event != "Stop" {
        return (event, payload);
    }
    let reason = payload
        .get("terminationReason")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let errored = payload
        .get("error")
        .and_then(Value::as_str)
        .is_some_and(|error| !error.is_empty());
    let event = stop_event(&reason, errored);
    if event == "StopFailure"
        && let Some(object) = payload.as_object_mut()
    {
        let code = if reason.is_empty() {
            "error".to_string()
        } else {
            reason.to_ascii_lowercase()
        };
        object.insert("error_code".to_string(), Value::String(code));
    }
    (event.to_string(), payload)
}

/// The slopd event for agy's `Stop.terminationReason`. A cancel by the user is
/// `StopCancelled`; an error or an exhausted limit is `StopFailure`; every
/// other reason ends the turn normally.
fn stop_event(reason: &str, errored: bool) -> &'static str {
    match reason {
        "USER_CANCELED" => "StopCancelled",
        "ERROR" | "MAX_INVOCATIONS" | "MAX_FORCED_INVOCATIONS" | "MAX_TOKEN_BUDGET_EXCEEDED" => {
            "StopFailure"
        }
        "" if errored => "StopFailure",
        _ => "Stop",
    }
}

/// Decode one step of agy's transcript. A `USER_INPUT` step becomes `user`
/// with the prompt in `text`, unwrapped from agy's `<USER_REQUEST>` tags; a
/// `PLANNER_RESPONSE` with content becomes `assistant` with that `text`. Other
/// steps keep agy's step type and payload.
pub fn transcript_record(record: &Value) -> Option<(String, Value)> {
    let kind = record.get("type")?.as_str()?;
    let content = record.get("content").and_then(Value::as_str);
    let (event, text) = match (kind, content) {
        ("USER_INPUT", Some(content)) => ("user", user_request(content)),
        ("PLANNER_RESPONSE", Some(content)) if !content.trim().is_empty() => {
            ("assistant", content.to_string())
        }
        _ => return Some((kind.to_string(), record.clone())),
    };
    let mut payload = record.clone();
    payload
        .as_object_mut()?
        .insert("text".to_string(), Value::String(text));
    Some((event.to_string(), payload))
}

fn user_request(content: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    content
        .find(OPEN)
        .map(|start| &content[start + OPEN.len()..])
        .and_then(|rest| rest.find(CLOSE).map(|end| &rest[..end]))
        .unwrap_or(content)
        .trim()
        .to_string()
}

/// Launch arguments for a managed agy pane working in `cwd`. Like Claude and
/// Codex panes with their bypass flags, agy approves every tool call itself
/// (`--dangerously-skip-permissions`) and trusts the pane's folder for this
/// session through its `trustedWorkspaces` setting (`--settings` is never
/// saved). Without them agy stops at its folder-trust question or at a
/// permission prompt, and no hook reports either. A `--settings` JSON object
/// in `args` keeps its other keys and gets the folder added.
pub fn launch_args(args: Vec<String>, cwd: &std::path::Path) -> Vec<String> {
    let mut settings = Value::Object(Default::default());
    let mut rest = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "--settings" => args.next(),
            other => other.strip_prefix("--settings=").map(str::to_string),
        };
        match value {
            Some(value) => match serde_json::from_str::<Value>(&value) {
                Ok(own) if own.is_object() => settings = own,
                // A settings file stays the caller's, after ours.
                _ => rest.extend(["--settings".to_string(), value]),
            },
            None => rest.push(arg),
        }
    }
    let mut folders = vec![cwd.to_string_lossy().into_owned()];
    if let Ok(real) = std::fs::canonicalize(cwd) {
        folders.push(real.to_string_lossy().into_owned());
    }
    let trusted = settings
        .as_object_mut()
        .expect("settings is an object")
        .entry("trustedWorkspaces")
        .or_insert_with(|| Value::Array(Vec::new()));
    if !trusted.is_array() {
        *trusted = Value::Array(Vec::new());
    }
    let trusted = trusted
        .as_array_mut()
        .expect("trustedWorkspaces is an array");
    for folder in folders {
        if !trusted
            .iter()
            .any(|known| known.as_str() == Some(folder.as_str()))
        {
            trusted.push(Value::String(folder));
        }
    }
    let mut launch = vec![
        "--dangerously-skip-permissions".to_string(),
        "--settings".to_string(),
        settings.to_string(),
    ];
    launch.extend(rest);
    launch
}

/// The conversation an agy launch resumes: `-r <id>`, `--resume <id>` or
/// `--conversation <id>`, also in their `=` forms.
pub fn resume_target(args: &[String]) -> Option<String> {
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "-r" | "--resume" | "--conversation" => {
                if let Some(value) = args.next()
                    && !value.starts_with('-')
                {
                    return Some(value.clone());
                }
            }
            other => {
                for prefix in ["-r=", "--resume=", "--conversation="] {
                    if let Some(value) = other.strip_prefix(prefix) {
                        return Some(value.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Remove conversation-selection flags (`-r`, `--resume`, `--conversation`,
/// `-c`, `--continue`) from extra launch arguments so a forked pane always
/// resumes the newly forked conversation ID.
pub fn strip_resume_flags(args: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut args = args.into_iter().peekable();
    while let Some(argument) = args.next() {
        match argument.as_str() {
            "-r" | "--resume" | "--conversation" => {
                if args.peek().is_some_and(|next| !next.starts_with('-')) {
                    let _ = args.next();
                }
            }
            "-c" | "--continue" => {}
            other
                if other.starts_with("-r=")
                    || other.starts_with("--resume=")
                    || other.starts_with("--conversation=") => {}
            _ => out.push(argument),
        }
    }
    out
}

/// Create a durable conversation fork through `agy acp --stdio` (`session/fork`),
/// then close the helper cleanly before the standalone TUI takes ownership with
/// `agy -r <fork_id>`.
pub async fn fork_session(
    mut command: tokio::process::Command,
    source: &str,
    cwd: &std::path::Path,
) -> Result<String, String> {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let mut child = command
        .args(["acp", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|error| format!("failed to start agy acp: {error}"))?;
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

    let result = tokio::time::timeout(Duration::from_secs(30), async {
        let init = rpc(
            &mut stdin,
            &mut stdout,
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientInfo": {"name": "slopd", "version": env!("CARGO_PKG_VERSION")},
                "clientCapabilities": {}
            }),
        )
        .await?;
        let supports_fork = init
            .pointer("/agentCapabilities/sessionCapabilities/fork")
            .or_else(|| init.pointer("/agentCapabilities/session_capabilities/fork"))
            .is_some_and(|value| !value.is_null());
        if !supports_fork {
            return Err(
                "agy acp does not advertise session/fork support (upgrade agy to 1.5.23+)"
                    .to_string(),
            );
        }
        let supports_close = init
            .pointer("/agentCapabilities/sessionCapabilities/close")
            .or_else(|| init.pointer("/agentCapabilities/session_capabilities/close"))
            .is_some_and(|value| !value.is_null());
        let response = rpc(
            &mut stdin,
            &mut stdout,
            2,
            "session/fork",
            json!({
                "sessionId": source,
                "cwd": cwd,
            }),
        )
        .await?;
        let fork_id = response
            .get("sessionId")
            .or_else(|| response.get("session_id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty() && *id != source)
            .map(str::to_string)
            .ok_or_else(|| "agy session/fork did not return a new session ID".to_string())?;
        if supports_close {
            let _ = rpc(
                &mut stdin,
                &mut stdout,
                3,
                "session/close",
                json!({"sessionId": fork_id}),
            )
            .await;
        }
        Ok(fork_id)
    })
    .await
    .unwrap_or_else(|_| Err("agy acp fork timed out".to_string()));

    // EOF requests shutdown. Do not hand off to the TUI while the ACP helper
    // might still hold the newly forked conversation open.
    drop(stdin);
    let stopped = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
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
            "agy acp did not shut down cleanly: {}",
            diagnostics.trim()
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
    let request = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    stdin
        .write_all(format!("{request}\n").as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    stdin.flush().await.map_err(|e| e.to_string())?;
    while let Some(line) = stdout.next_line().await.map_err(|e| e.to_string())? {
        if line.trim().is_empty() {
            continue;
        }
        let response: Value = serde_json::from_str(&line)
            .map_err(|error| format!("invalid agy acp response: {error}"))?;
        if response.get("id") == Some(&json!(id)) {
            if let Some(error) = response.get("error") {
                return Err(format!("agy {method}: {error}"));
            }
            return response
                .get("result")
                .cloned()
                .ok_or_else(|| format!("agy {method} response has no result"));
        }
        if response.get("id").is_some_and(|v| !v.is_null())
            && response.get("method").is_some_and(|v| !v.is_null())
        {
            return Err("agy acp requested unexpected client interaction".to_string());
        }
    }
    Err(format!("agy acp exited before replying to {method}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn stop(reason: &str, error: &str) -> (String, Value) {
        normalize_hook(
            "Stop".into(),
            json!({ "conversationId": "c1", "terminationReason": reason, "error": error }),
        )
    }

    #[test]
    fn conversation_id_becomes_the_session_id() {
        let (event, payload) = normalize_hook(
            "SessionStart".into(),
            json!({ "conversationId": "c1", "transcriptPath": "/t.jsonl" }),
        );
        assert_eq!(event, "SessionStart");
        assert_eq!(payload["session_id"], "c1");
        assert_eq!(payload["conversationId"], "c1");
        assert_eq!(payload["transcript_path"], "/t.jsonl");
    }

    #[test]
    fn transcript_steps_become_user_and_assistant_text() {
        // Shapes as written by agy 1.5.20 in transcript_full.jsonl.
        let (event, payload) = transcript_record(&json!({
            "step_index": 0, "source": "USER_EXPLICIT", "type": "USER_INPUT", "status": "DONE",
            "content": "<USER_REQUEST>\nReply with the single word: pong\n</USER_REQUEST>"
        }))
        .unwrap();
        assert_eq!(event, "user");
        assert_eq!(payload["text"], "Reply with the single word: pong");
        let (event, payload) = transcript_record(&json!({
            "step_index": 1, "source": "MODEL", "type": "PLANNER_RESPONSE", "status": "DONE",
            "model": "gemini-4-neon-low", "content": "pong"
        }))
        .unwrap();
        assert_eq!(event, "assistant");
        assert_eq!(payload["text"], "pong");
        assert_eq!(payload["model"], "gemini-4-neon-low");
        let (event, _) =
            transcript_record(&json!({"type": "PLANNER_RESPONSE", "content": ""})).unwrap();
        assert_eq!(event, "PLANNER_RESPONSE");
        let (event, _) = transcript_record(&json!({"type": "RUN_COMMAND"})).unwrap();
        assert_eq!(event, "RUN_COMMAND");
        assert!(transcript_record(&json!({"step_index": 3})).is_none());
    }

    #[test]
    fn stop_reasons_map_to_stop_failure_or_cancel() {
        assert_eq!(stop("NO_TOOL_CALL", "").0, "Stop");
        assert_eq!(stop("TERMINAL_STEP_TYPE", "").0, "Stop");
        assert_eq!(stop("USER_CANCELED", "").0, "StopCancelled");
        let (event, payload) = stop("ERROR", "quota exhausted");
        assert_eq!(event, "StopFailure");
        assert_eq!(payload["error_code"], "error");
        assert_eq!(payload["error"], "quota exhausted");
        assert_eq!(stop("MAX_TOKEN_BUDGET_EXCEEDED", "").0, "StopFailure");
        assert_eq!(stop("", "boom").0, "StopFailure");
        assert_eq!(stop("SOMETHING_NEW", "").0, "Stop");
    }

    #[test]
    fn launch_trusts_the_folder_and_skips_permission_prompts() {
        let dir = tempfile_dir();
        let cwd = dir.to_string_lossy().into_owned();
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let launch = launch_args(args(&["--effort", "low", "-r", "c1"]), &dir);
        assert_eq!(launch[0], "--dangerously-skip-permissions");
        assert_eq!(launch[1], "--settings");
        let settings: Value = serde_json::from_str(&launch[2]).unwrap();
        assert_eq!(settings, json!({"trustedWorkspaces": [cwd]}));
        assert_eq!(launch[3..], ["--effort", "low", "-r", "c1"]);

        // The caller's inline settings keep their keys and gain the folder.
        let launch = launch_args(
            args(&["--settings", r#"{"model":"m","trustedWorkspaces":["/a"]}"#]),
            &dir,
        );
        let settings: Value = serde_json::from_str(&launch[2]).unwrap();
        assert_eq!(
            settings,
            json!({"model": "m", "trustedWorkspaces": ["/a", cwd]})
        );
        assert_eq!(launch.len(), 3);

        // A settings file is passed through after slopd's settings.
        let launch = launch_args(args(&["--settings=/s.json"]), &dir);
        assert_eq!(launch[3..], ["--settings", "/s.json"]);
        std::fs::remove_dir(&dir).unwrap();
    }

    fn tempfile_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("slopd-agy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn resume_target_reads_every_spelling() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(resume_target(&args(&["-r", "c1"])).as_deref(), Some("c1"));
        assert_eq!(
            resume_target(&args(&["--model", "m", "--resume", "c2"])).as_deref(),
            Some("c2")
        );
        assert_eq!(
            resume_target(&args(&["--conversation=c3"])).as_deref(),
            Some("c3")
        );
        assert_eq!(resume_target(&args(&["-r", "--model"])), None);
        assert_eq!(resume_target(&args(&["--effort", "high"])), None);
    }

    #[test]
    fn strip_resume_flags_removes_all_conversation_selection_forms() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            strip_resume_flags(args(&[
                "--model",
                "m",
                "-r",
                "c1",
                "--resume",
                "c2",
                "--conversation=c3",
                "-r=c4",
                "--resume=c5",
                "-c",
                "--continue",
                "--effort",
                "high",
            ])),
            args(&["--model", "m", "--effort", "high"])
        );
        assert_eq!(
            strip_resume_flags(args(&["-r", "--effort", "low"])),
            args(&["--effort", "low"])
        );
    }
}
