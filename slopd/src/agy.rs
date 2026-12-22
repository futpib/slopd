//! Antigravity CLI (`agy`) hook and transcript normalization.
//!
//! agy runs as a TUI in the pane. Its hooks (`~/.gemini/config/hooks.json`)
//! send camelCase payloads and have no prompt-submit or permission hooks, so
//! slopd reads turn state from model invocations and from `Stop`. Each hook
//! names the conversation's `transcript_full.jsonl`, which slopd tails.

use serde_json::{Value, json};
use std::sync::{Arc, Weak};
use tokio::sync::oneshot;

/// A model invocation can belong to a conversation that remote control
/// replaced during startup. Only the interactive client's status callback
/// knows which conversation is still selected.
#[derive(Default)]
pub struct Session {
    settings_file: Option<tempfile::TempPath>,
    pending: Option<Pending>,
    confirmed: Option<String>,
}

struct Pending {
    prompt: Weak<String>,
    invoked: Option<String>,
    accepted: oneshot::Sender<bool>,
}

impl Session {
    pub fn cancel(&mut self) {
        self.pending = None;
    }

    pub fn pending_prompt(&self) -> Option<Arc<String>> {
        self.pending.as_ref()?.prompt.upgrade()
    }

    /// The sender owns the prompt, so a timeout or cancellation also
    /// disarms the session rebind check.
    pub fn begin(&mut self, prompt: &Arc<String>) -> oneshot::Receiver<bool> {
        let (accepted, receiver) = oneshot::channel();
        self.pending = Some(Pending {
            prompt: Arc::downgrade(prompt),
            invoked: None,
            accepted,
        });
        receiver
    }

    pub fn pre_invocation(&mut self, payload: &Value) {
        let Some(id) = hook_field(payload, "session_id", "conversationId") else {
            return;
        };
        if let Some(pending) = &mut self.pending
            && pending.invoked.is_none()
            && let Some(prompt) = pending.prompt.upgrade()
            && payload["lastUserInput"]
                .as_str()
                .is_some_and(|text| text.trim() == prompt.trim())
        {
            if self.confirmed.as_deref() == Some(id) {
                let _ = self.pending.take().unwrap().accepted.send(true);
            } else {
                pending.invoked = Some(id.to_owned());
            }
        }
    }

    /// Return whether this status can finish startup. For the first prompt
    /// of a conversation, only a status *after* PreInvocation counts.
    pub fn status(&mut self, payload: &Value, expected: Option<&str>) -> bool {
        let (Some(state), Some(id)) = (
            payload["agent_state"].as_str(),
            payload["conversation_id"].as_str(),
        ) else {
            return false;
        };
        // The interactive client has read its session settings.
        self.settings_file = None;
        if self.confirmed.as_deref() != Some(id) {
            self.confirmed = None;
        }
        if !matches!(state, "idle" | "working" | "tool_use" | "reviewing") {
            self.confirmed = None;
            return false;
        }
        if let Some(pending) = self.pending.take_if(|p| p.invoked.is_some()) {
            let matches = pending.invoked.as_deref() == Some(id);
            if pending.accepted.send(matches).is_ok() && matches {
                self.confirmed = pending.invoked;
            }
        }
        state == "idle" && expected.is_none_or(|expected| expected == id)
    }
}

/// Map an agy hook into slopd's hook vocabulary. The payload keeps agy's own
/// fields and gains `session_id` (agy's `conversationId`),
/// `transcript_path` (its `transcriptPath`), `parent_conversation_id` (its
/// `parentConversationId`), and `root_conversation_id` (its
/// `rootConversationId`). `Stop` becomes `Stop`, `StopFailure` or
/// `StopCancelled` by its `terminationReason`; a failure also gets
/// `error_code`, the lowercased reason.
pub fn normalize_hook(event: String, mut payload: Value) -> (String, Value) {
    if let Some(object) = payload.as_object_mut() {
        for (agy_key, key) in [
            ("conversationId", "session_id"),
            ("transcriptPath", "transcript_path"),
            ("parentConversationId", "parent_conversation_id"),
            ("rootConversationId", "root_conversation_id"),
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

/// Extract the conversation ID from an agy transcript path (`.../brain/<id>/...`).
pub fn conversation_id_from_transcript_path(path: &str) -> Option<&str> {
    let mut parts = std::path::Path::new(path)
        .components()
        .map(|part| part.as_os_str());
    parts.find(|part| *part == "brain")?;
    parts.next()?.to_str().filter(|id| !id.is_empty())
}

/// Return the `.../brain` directory containing an agy transcript path.
fn brain_dir_from_transcript_path(path: &str) -> Option<std::path::PathBuf> {
    let mut brain_dir = std::path::PathBuf::new();
    for component in std::path::Path::new(path).components() {
        brain_dir.push(component.as_os_str());
        if component.as_os_str() == "brain" {
            return Some(brain_dir);
        }
    }
    None
}

/// Return `true` when `child_session_id` is registered on disk as a subagent of
/// `parent_session_id` under the same `brain/` directory as `transcript_path`.
pub fn is_registered_subagent_of(
    parent_session_id: &str,
    child_session_id: &str,
    transcript_path: &str,
) -> bool {
    if parent_session_id.is_empty()
        || child_session_id.is_empty()
        || parent_session_id == child_session_id
    {
        return false;
    }
    let Some(brain_dir) = brain_dir_from_transcript_path(transcript_path) else {
        return false;
    };
    brain_dir
        .join(parent_session_id)
        .join(".system_generated")
        .join("subagents")
        .join(format!("{child_session_id}.json"))
        .is_file()
}

fn hook_field<'a>(payload: &'a Value, snake: &str, camel: &str) -> Option<&'a str> {
    payload
        .get(snake)
        .or_else(|| payload.get(camel))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

/// Return `true` when an agy hook payload belongs to a subagent/child
/// conversation rather than the pane's top-level conversation.
///
/// agy subagents inherit `TMUX_PANE` and emit the same lifecycle hooks
/// (`SessionStart`, `PreInvocation`, `PreToolUse`, `PostInvocation`, `Stop`)
/// as the main conversation. Modern agy reports the top-level
/// `rootConversationId`. Check `parentConversationId` when present and the
/// bound parent conversation's on-disk `.system_generated/subagents/` registry.
pub fn is_subagent_hook(payload: &Value, bound_session_id: Option<&str>) -> bool {
    let field = |snake: &str, camel: &str| hook_field(payload, snake, camel);
    let session_id = field("session_id", "conversationId");
    if let Some(parent_id) = field("parent_conversation_id", "parentConversationId")
        && session_id.is_none_or(|sid| parent_id != sid)
    {
        return true;
    }
    if let Some(root_id) = field("root_conversation_id", "rootConversationId")
        && session_id.is_some_and(|sid| root_id != sid)
    {
        return true;
    }
    if let (Some(bound), Some(child), Some(transcript_path)) = (
        bound_session_id.filter(|id| !id.is_empty()),
        session_id,
        field("transcript_path", "transcriptPath"),
    ) && is_registered_subagent_of(bound, child, transcript_path)
    {
        return true;
    }
    false
}

/// A fresh conversation can take over an idle pane. A resumed conversation
/// skips SessionStart, so only repair a stale binding when its first model
/// call confirms the prompt slopd is currently submitting.
pub fn accepts_hook(
    bound: Option<&str>,
    event: &str,
    payload: &Value,
    busy: bool,
    pending_prompt: Option<&str>,
) -> bool {
    if is_subagent_hook(payload, bound) {
        return false;
    }
    let (Some(bound), Some(session)) = (bound, hook_field(payload, "session_id", "conversationId"))
    else {
        return true;
    };
    if session == bound {
        return true;
    }
    let Some(path) = hook_field(payload, "transcript_path", "transcriptPath") else {
        return false;
    };
    let transcript_id = conversation_id_from_transcript_path(path);
    match event {
        "SessionStart" => !busy && transcript_id.is_none_or(|id| id == session),
        "PreInvocation" => {
            transcript_id == Some(session)
                && hook_field(payload, "parent_conversation_id", "parentConversationId").is_none()
                && hook_field(payload, "root_conversation_id", "rootConversationId")
                    == Some(session)
                && pending_prompt.is_some_and(|prompt| {
                    payload.get("lastUserInput").and_then(Value::as_str) == Some(prompt)
                })
        }
        _ => false,
    }
}

/// Resolve an agy pane's session ID during daemon recovery.
///
/// - If `@slopd_session_id` is missing, recover it from `@slopd_transcript_path`
///   (`.../brain/<id>/...`).
/// - If `@slopd_session_id` was previously hijacked by a subagent of the
///   conversation named in `@slopd_transcript_path`, heal it back to the parent.
pub fn recover_session_id(
    session_id: Option<&str>,
    transcript_path: Option<&str>,
) -> Option<String> {
    let session_id = session_id.map(str::trim).filter(|id| !id.is_empty());
    let transcript_id = transcript_path.and_then(conversation_id_from_transcript_path);
    match (session_id, transcript_id, transcript_path) {
        (None, Some(tid), _) => Some(tid.to_string()),
        (Some(sid), Some(tid), Some(tp))
            if sid != tid && is_registered_subagent_of(tid, sid, tp) =>
        {
            Some(tid.to_string())
        }
        (Some(sid), _, _) => Some(sid.to_string()),
        (None, None, _) => None,
    }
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
pub fn launch_args(
    args: Vec<String>,
    cwd: &std::path::Path,
) -> Result<(Vec<String>, Session), String> {
    let mut source = None;
    let mut rest = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            "--settings" => Some(args.next().ok_or("missing agy --settings value")?),
            other => other.strip_prefix("--settings=").map(str::to_string),
        };
        match value {
            Some(value) => source = Some(value),
            None => rest.push(arg),
        }
    }
    // agy uses only the last --settings argument. Merge a file just like
    // inline settings, without moving its contents into argv.
    let mut from_file = false;
    let mut settings: Value = match source {
        None => json!({}),
        Some(value) if value.trim_start().starts_with('{') => {
            serde_json::from_str(&value).map_err(|e| format!("invalid agy --settings JSON: {e}"))?
        }
        Some(value) => {
            from_file = true;
            let file = std::fs::File::open(cwd.join(&value))
                .map_err(|e| format!("cannot read agy settings {value}: {e}"))?;
            serde_json::from_reader(std::io::BufReader::new(file))
                .map_err(|e| format!("invalid agy settings {value}: {e}"))?
        }
    };
    let mut folders = vec![cwd.to_string_lossy().into_owned()];
    if let Ok(real) = std::fs::canonicalize(cwd) {
        folders.push(real.to_string_lossy().into_owned());
    }
    let trusted = settings
        .as_object_mut()
        .ok_or("agy --settings must contain a JSON object")?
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
    // Both commands receive the interactive client's JSON state on stdin.
    // Preserve an existing status line by using the title callback instead.
    let saved = std::env::home_dir()
        .and_then(|home| {
            std::fs::read_to_string(home.join(".gemini/antigravity-cli/settings.json")).ok()
        })
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    let command = r#""$SLOPCTL" --socket "$SLOPD_AGY_SOCKET" hook --backend agy AgyStatus"#;
    if settings.get("statusLine").is_some()
        || saved
            .as_ref()
            .is_some_and(|s| s.get("statusLine").is_some())
    {
        settings["title"] = json!({"type":"command","command":command,"enabled":true});
    } else {
        settings["statusLine"] =
            json!({"type":"command","command":command,"enabled":true,"stack_with_default":true});
    }
    let mut session = Session::default();
    let argument = if from_file {
        let file = tempfile::NamedTempFile::new_in(libslop::runtime_dir())
            .map_err(|e| format!("cannot create temporary agy settings: {e}"))?;
        serde_json::to_writer(&file, &settings)
            .map_err(|e| format!("cannot write temporary agy settings: {e}"))?;
        let path = file.path().to_string_lossy().into_owned();
        session.settings_file = Some(file.into_temp_path());
        path
    } else {
        settings.to_string()
    };
    let mut launch = vec![
        "--dangerously-skip-permissions".to_string(),
        "--settings".to_string(),
        argument,
    ];
    launch.extend(rest);
    Ok((launch, session))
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
    fn startup_requires_idle_in_the_requested_conversation() {
        let mut session = Session::default();
        for state in ["initializing", "authenticating", "error", "working"] {
            assert!(!session.status(&json!({"agent_state":state,"conversation_id":"a"}), None));
        }
        assert!(!session.status(&json!({"agent_state":"idle"}), None));
        let fresh = json!({"agent_state":"idle","conversation_id":""});
        assert!(session.status(&fresh, None));
        assert!(!session.status(&fresh, Some("a")));
        let resumed = json!({"agent_state":"idle","conversation_id":"a"});
        assert!(!session.status(&resumed, Some("b")));
        assert!(session.status(&resumed, Some("a")));
    }

    #[test]
    fn only_a_matching_invocation_and_fresh_status_confirm_the_first_prompt() {
        let mut session = Session::default();
        let prompt = Arc::new("hello".to_string());
        let invocation = json!({"conversationId":"a","lastUserInput":"hello"});
        let working = json!({"agent_state":"working","conversation_id":"a"});
        let mut ack = session.begin(&prompt);
        session.pre_invocation(&json!({"conversationId":"a","lastUserInput":"other"}));
        session.status(&working, None);
        session.pre_invocation(&invocation);
        assert_eq!(ack.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        session.status(&working, None);
        assert_eq!(ack.try_recv(), Ok(true));

        // Further sends in the same conversation need only PreInvocation.
        let mut next = session.begin(&prompt);
        session.pre_invocation(&invocation);
        assert_eq!(next.try_recv(), Ok(true));
        let empty = json!({"agent_state":"idle","conversation_id":""});
        session.status(&empty, None);
        let mut switched = session.begin(&prompt);
        session.pre_invocation(&invocation);
        session.status(&empty, None);
        assert_eq!(switched.try_recv(), Ok(false));

        let mut interrupted = session.begin(&prompt);
        session.cancel();
        assert_eq!(
            interrupted.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        let mut cancelled = session.begin(&prompt);
        drop(prompt);
        assert!(session.pending_prompt().is_none());
        session.pre_invocation(&invocation);
        session.status(&working, None);
        assert_eq!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        );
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

        let (_, subagent) = normalize_hook(
            "SessionStart".into(),
            json!({
                "conversationId": "child-1",
                "parentConversationId": "parent-1",
                "rootConversationId": "root-1",
                "transcriptPath": "/brain/child-1/.system_generated/logs/transcript_full.jsonl",
            }),
        );
        assert_eq!(subagent["session_id"], "child-1");
        assert_eq!(subagent["parent_conversation_id"], "parent-1");
        assert_eq!(subagent["root_conversation_id"], "root-1");
    }

    #[test]
    fn agy_rebind_requires_an_idle_start_or_a_matching_pending_prompt() {
        let mut payload = json!({
            "conversationId": "next",
            "rootConversationId": "next",
            "transcriptPath": "/brain/next/.system_generated/logs/transcript_full.jsonl",
            "lastUserInput": "test",
        });
        let accepts = |event, busy, prompt, payload: &Value| {
            accepts_hook(Some("old"), event, payload, busy, prompt)
        };
        assert!(accepts("SessionStart", false, None, &payload));
        assert!(!accepts("SessionStart", true, None, &payload));
        assert!(!accepts("PreInvocation", false, None, &payload));
        assert!(!accepts("PreInvocation", false, Some("other"), &payload));
        assert!(accepts("PreInvocation", false, Some("test"), &payload));
        assert!(!accepts("Stop", false, Some("test"), &payload));
        payload["transcriptPath"] = json!("/brain/other/transcript_full.jsonl");
        assert!(!accepts("SessionStart", false, None, &payload));
        assert!(!accepts("PreInvocation", false, Some("test"), &payload));
        payload["transcriptPath"] = json!("/brain/next/transcript_full.jsonl");
        payload["rootConversationId"] = Value::Null;
        assert!(!accepts("PreInvocation", false, Some("test"), &payload));
    }

    #[test]
    fn is_subagent_hook_detects_payload_lineage_and_on_disk_registry() {
        let dir = tempfile_dir();
        let brain = dir.join(".gemini/antigravity-cli/brain");
        let main_tp = brain
            .join("main-1/.system_generated/logs/transcript_full.jsonl")
            .to_string_lossy()
            .into_owned();
        let child_tp = brain
            .join("sub-1/.system_generated/logs/transcript_full.jsonl")
            .to_string_lossy()
            .into_owned();

        // Top-level conversation: rootConversationId == conversationId, no parentConversationId.
        let main_payload = json!({
            "session_id": "main-1",
            "conversationId": "main-1",
            "rootConversationId": "main-1",
            "transcript_path": main_tp,
        });
        assert!(!is_subagent_hook(&main_payload, None));
        assert!(!is_subagent_hook(&main_payload, Some("main-1")));

        // Forked/promoted subagent with agentName but no parent and root == self is NOT a subagent.
        let forked_research = json!({
            "session_id": "fork-1",
            "conversationId": "fork-1",
            "rootConversationId": "fork-1",
            "agentName": "research",
            "transcript_path": child_tp,
        });
        assert!(!is_subagent_hook(&forked_research, None));

        // Direct subagent via parentConversationId (works even when pane is unbound).
        let with_parent = json!({
            "session_id": "sub-1",
            "conversationId": "sub-1",
            "parentConversationId": "main-1",
            "rootConversationId": "main-1",
            "transcript_path": child_tp,
        });
        assert!(is_subagent_hook(&with_parent, None));
        assert!(is_subagent_hook(&with_parent, Some("main-1")));

        // Nested subagent detected via rootConversationId != conversationId alone.
        let nested_root_only = json!({
            "session_id": "sub-2",
            "rootConversationId": "main-1",
        });
        assert!(is_subagent_hook(&nested_root_only, None));

        // Legacy agy payload without parent/root fields: detected via on-disk registry.
        let legacy_sub = json!({
            "session_id": "sub-1",
            "transcript_path": child_tp,
        });
        assert!(!is_subagent_hook(&legacy_sub, Some("main-1")));
        let reg_dir = brain.join("main-1/.system_generated/subagents");
        std::fs::create_dir_all(&reg_dir).unwrap();
        std::fs::write(reg_dir.join("sub-1.json"), r#"{"conversationId":"sub-1"}"#).unwrap();
        assert!(is_subagent_hook(&legacy_sub, Some("main-1")));
        assert!(!is_subagent_hook(&legacy_sub, Some("other-parent")));

        // Recovery heals missing session_id and subagent-hijacked session_id, while preserving
        // non-subagent switches.
        assert_eq!(
            recover_session_id(None, Some(&main_tp)).as_deref(),
            Some("main-1")
        );
        assert_eq!(
            recover_session_id(Some("sub-1"), Some(&main_tp)).as_deref(),
            Some("main-1")
        );
        assert_eq!(
            recover_session_id(Some("new-top-level"), Some(&main_tp)).as_deref(),
            Some("new-top-level")
        );

        let _ = std::fs::remove_dir_all(dir);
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
        let (launch, _) = launch_args(args(&["--effort", "low", "-r", "c1"]), &dir).unwrap();
        assert_eq!(launch[0], "--dangerously-skip-permissions");
        assert_eq!(launch[1], "--settings");
        let settings: Value = serde_json::from_str(&launch[2]).unwrap();
        assert_eq!(settings["trustedWorkspaces"], json!([cwd]));
        assert_eq!(launch[3..], ["--effort", "low", "-r", "c1"]);

        // The caller's inline settings keep their keys and gain the folder.
        let (launch, _) = launch_args(
            args(&["--settings", r#"{"model":"m","trustedWorkspaces":["/a"]}"#]),
            &dir,
        )
        .unwrap();
        let settings: Value = serde_json::from_str(&launch[2]).unwrap();
        assert_eq!(settings["model"], "m");
        assert_eq!(settings["trustedWorkspaces"], json!(["/a", cwd]));
        assert_eq!(launch.len(), 3);

        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn file_settings_stay_private_and_preserve_the_custom_status_line() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile_dir();
        let original = r#"{"statusLine":{"command":"my-status"}}"#;
        std::fs::write(dir.join("s.json"), original).unwrap();
        let (args, mut session) = launch_args(vec!["--settings=s.json".into()], &dir).unwrap();
        assert_eq!(args.len(), 3);
        let path = std::path::Path::new(&args[2]);
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        let settings: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(settings["statusLine"]["command"], "my-status");
        assert!(
            settings["title"]["command"]
                .as_str()
                .unwrap()
                .contains("AgyStatus")
        );
        session.status(
            &json!({"agent_state":"initializing","conversation_id":""}),
            None,
        );
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("s.json")).unwrap(),
            original
        );
        std::fs::remove_file(dir.join("s.json")).unwrap();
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
