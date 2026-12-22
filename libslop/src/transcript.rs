//! Conversation text from individual transcript records, independent of turn boundaries.

use crate::Record;
use serde_json::Value;

pub struct Message {
    pub role: &'static str,
    pub text: String,
    pub progress: bool,
}

pub fn message(record: &Record) -> Option<Message> {
    let role = conversation_role(record)?;
    let mut text = if record.event_type == "attachment" {
        text_value(record.payload.pointer("/attachment/prompt")?)?
    } else {
        transcript_text(&record.payload)?
    };
    if role == "user" {
        if !prompt_record(record) {
            return None;
        }
        text = without_paste_markers(&user_text(record, &text)?);
    }
    Some(Message {
        role,
        text,
        progress: progress_record(record),
    })
}

pub fn conversation_role(record: &Record) -> Option<&'static str> {
    match record.event_type.as_str() {
        "attachment" => {
            let attachment = record.payload.get("attachment")?;
            (attachment.get("type")?.as_str()? == "queued_command"
                && attachment
                    .get("commandMode")
                    .and_then(Value::as_str)
                    .is_none_or(|mode| mode == "prompt")
                && attachment.pointer("/origin/kind").and_then(Value::as_str)
                    != Some("task-notification"))
            .then_some("user")
        }
        "user" | "userMessage" | "user_message_chunk" => Some("user"),
        "assistant" | "agentMessage" | "agent_message_chunk" => Some("assistant"),
        "PLANNER_RESPONSE" if agy_tool_calls(&record.payload).is_some() => Some("assistant"),
        _ => match record.payload.get("role").and_then(Value::as_str) {
            Some("user") => Some("user"),
            Some("assistant") => Some("assistant"),
            _ => None,
        },
    }
}

/// A user-role record that is a prompt: not one of Claude's tool results or
/// injected meta messages, which share the user role but sit inside a turn.
fn prompt_record(record: &Record) -> bool {
    record.payload.get("toolUseResult").is_none()
        && record.payload.get("isMeta").and_then(Value::as_bool) != Some(true)
        && !record
            .payload
            .pointer("/message/content")
            .and_then(Value::as_array)
            .is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block.get("type").and_then(Value::as_str) == Some("tool_result"))
            })
}

/// A prompt as the user wrote it, without the paste markers Claude Code
/// records around pasted text, so callers never see or speak them.
pub fn without_paste_markers(text: &str) -> String {
    if !text.contains("pasted_content") {
        // Leave other text, including streamed chunks, exactly as recorded.
        return text.to_string();
    }
    let mut unwrapped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = [rest.find("<pasted_content"), rest.find("</pasted_content")]
        .into_iter()
        .flatten()
        .min()
    {
        let Some(end) = rest[start..].find('>') else {
            break;
        };
        unwrapped.push_str(&rest[..start]);
        unwrapped.push(' ');
        rest = &rest[start + end + 1..];
    }
    unwrapped.push_str(rest);
    unwrapped.trim().to_string()
}

/// The text of a prompt as the person or agent who sent it wrote it, or None
/// for the user-role records Claude Code adds itself: background-task
/// notifications, compaction summaries, interruptions, shell-command echoes,
/// and local slash commands. A slash command with arguments is a real task.
fn user_text(record: &Record, text: &str) -> Option<String> {
    let flagged = |key: &str| record.payload.get(key).and_then(Value::as_bool) == Some(true);
    if flagged("isCompactSummary") || flagged("isVisibleInTranscriptOnly") || internal_text(text) {
        return None;
    }
    let trimmed = text.trim_start();
    if trimmed.starts_with("<command-name>") || trimmed.starts_with("<command-message>") {
        let name = tag_text(trimmed, "command-name")?;
        let args = tag_text(trimmed, "command-args").filter(|args| !args.is_empty())?;
        return Some(format!("{name} {args}"));
    }
    const GENERATED: &[&str] = &[
        "<task-notification>",
        "<bash-input>",
        "<bash-stdout>",
        "<bash-stderr>",
        "<local-command-",
        "<system-reminder>",
        "<artifact-content-authored-by-others",
        "<user-prompt-submit-hook>",
        "Caveat: The messages below were generated",
        "[Request interrupted by user",
        "This session is being continued from a previous conversation",
    ];
    (!GENERATED.iter().any(|prefix| trimmed.starts_with(prefix))).then(|| text.to_string())
}

fn tag_text<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&format!("</{tag}>"))? + start;
    Some(text[start..end].trim())
}

fn progress_record(record: &Record) -> bool {
    record.payload.get("phase").and_then(Value::as_str) == Some("commentary")
        || record
            .payload
            .pointer("/message/stop_reason")
            .and_then(Value::as_str)
            == Some("tool_use")
        || record
            .payload
            .pointer("/info/finish")
            .and_then(Value::as_str)
            == Some("tool-calls")
        || agy_tool_calls(&record.payload).is_some()
}

/// The tool calls of an agy model step. slopd passes agy's transcript steps
/// through with their own fields; a `PLANNER_RESPONSE` that calls tools is
/// work in progress, and any text on it is commentary, not the reply.
pub fn agy_tool_calls(payload: &Value) -> Option<&[Value]> {
    if payload.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
        return None;
    }
    payload
        .get("tool_calls")?
        .as_array()
        .map(Vec::as_slice)
        .filter(|calls| !calls.is_empty())
}

fn internal_text(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("# AGENTS.md instructions")
        || text.starts_with("<environment_context>")
        || text.starts_with("<permissions instructions>")
}

pub fn transcript_text(payload: &Value) -> Option<String> {
    [
        "/text",
        "/message/content",
        "/content",
        "/parts",
        "/part/text",
        "/params/update/content/text",
        "/delta/text",
    ]
    .into_iter()
    .find_map(|path| payload.pointer(path).and_then(text_value))
}

fn text_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Array(items) => {
            let text = items
                .iter()
                .filter_map(text_value)
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then_some(text)
        }
        Value::Object(object)
            if matches!(
                object.get("type").and_then(Value::as_str),
                Some(
                    "thinking"
                        | "reasoning"
                        | "tool"
                        | "tool_result"
                        | "tool_use"
                        | "redacted_thinking"
                )
            ) =>
        {
            None
        }
        Value::Object(object) => object
            .get("text")
            .and_then(text_value)
            .or_else(|| object.get("content").and_then(text_value)),
        _ => None,
    }
}
