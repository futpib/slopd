//! Antigravity CLI (`agy`) hook normalization.
//!
//! agy runs as a TUI in the pane. Its hooks (`~/.gemini/config/hooks.json`)
//! send camelCase payloads and have no prompt-submit or permission hooks, so
//! slopd reads turn state from model invocations and from `Stop`.

use serde_json::Value;

/// Map an agy hook into slopd's hook vocabulary. The payload keeps agy's own
/// fields and gains `session_id` (agy's `conversationId`). `Stop` becomes
/// `Stop`, `StopFailure` or `StopCancelled` by its `terminationReason`; a
/// failure also gets `error_code`, the lowercased reason.
pub fn normalize_hook(event: String, mut payload: Value) -> (String, Value) {
    if let Some(object) = payload.as_object_mut()
        && let Some(conversation) = object.get("conversationId").cloned()
    {
        object.insert("session_id".to_string(), conversation);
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
        assert!(
            payload.get("transcript_path").is_none(),
            "agy transcripts are not tailed yet"
        );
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
}
