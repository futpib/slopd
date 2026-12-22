use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    Backend, Executable, GraveEntry, PaneDetailedState, PaneInfo, PaneState, Record, expand_path,
    normalize_pane_title, tag_option_name,
};

/// Current version of the JSON-RPC 2.0 session provider protocol.
pub const PROVIDER_PROTOCOL_VERSION: &str = "1";

pub const PROVIDER_TOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Standard JSON-RPC 2.0 version tag.
pub const JSONRPC_VERSION: &str = "2.0";

/// Configuration for one pluggable session provider in `[providers.<name>]`.
///
/// Exactly one transport must be configured: either `command` (a local process
/// slopd spawns and speaks newline-delimited JSON-RPC 2.0 with over stdio) or
/// `socket` (a local Unix domain socket slopd connects to).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Local command slopd spawns and communicates with over stdin/stdout.
    #[serde(default)]
    pub command: Option<Executable>,
    /// Local Unix domain socket path slopd connects to.
    #[serde(default)]
    pub socket: Option<PathBuf>,
    /// Working directory for a spawned `command` provider.
    #[serde(default)]
    pub working_dir: Option<PathBuf>,
    /// Extra environment variables exported to a spawned `command` provider.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Dotenv files loaded into a spawned `command` provider's environment.
    #[serde(default)]
    pub env_files: Vec<PathBuf>,
    /// Tags automatically attached to every session surfaced by this provider.
    #[serde(default)]
    pub default_tags: Vec<String>,
    /// Set to false to keep the block in config without starting the provider.
    #[serde(default = "provider_enabled_by_default")]
    pub enabled: bool,
}

fn provider_enabled_by_default() -> bool {
    true
}

impl ProviderConfig {
    /// Validate provider name and transport settings.
    pub fn validate(&self, name: &str) -> Result<(), String> {
        if !is_valid_provider_name(name) {
            return Err(format!(
                "invalid provider name {name:?}: use 1..=32 lowercase ASCII letters, digits, '-' or '_' starting with a letter or digit (not \"tmux\" or \"local\")"
            ));
        }
        match (&self.command, &self.socket) {
            (Some(cmd), None) => {
                if matches!(cmd, Executable::Array(v) if v.is_empty())
                    || cmd.program().trim().is_empty()
                {
                    return Err(format!(
                        "provider {name:?}: command executable must not be empty"
                    ));
                }
            }
            (None, Some(sock)) => {
                if sock.as_os_str().is_empty() {
                    return Err(format!("provider {name:?}: socket path must not be empty"));
                }
            }
            (Some(_), Some(_)) => {
                return Err(format!(
                    "provider {name:?}: configure either command or socket, not both"
                ));
            }
            (None, None) => {
                return Err(format!(
                    "provider {name:?}: must configure either command (stdio) or socket (Unix socket)"
                ));
            }
        }
        for tag in &self.default_tags {
            tag_option_name(tag).map_err(|e| format!("provider {name:?}: default_tags: {e}"))?;
        }
        Ok(())
    }

    pub fn expanded_socket(&self) -> Option<PathBuf> {
        self.socket.as_deref().map(expand_path)
    }

    pub fn expanded_working_dir(&self) -> Option<PathBuf> {
        self.working_dir.as_deref().map(expand_path)
    }
}

/// Whether `pane_id` is a native tmux pane ID (`%<digits>`).
pub fn is_tmux_pane_id(pane_id: &str) -> bool {
    pane_id
        .strip_prefix('%')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `name` is a valid configured provider identifier.
pub fn is_valid_provider_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 32 || matches!(name, "tmux" | "local") {
        return false;
    }
    let bytes = name.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// Parse a provider-namespaced pane ID (`<provider>:<session_id>`).
pub fn parse_provider_pane_id(pane_id: &str) -> Option<(&str, &str)> {
    let (provider, session) = pane_id.split_once(':')?;
    if !is_valid_provider_name(provider) || !is_valid_provider_session_id(session) {
        return None;
    }
    Some((provider, session))
}

/// Whether `session_id` is a valid unprefixed provider session or grave ID.
pub fn is_valid_provider_session_id(session_id: &str) -> bool {
    !session_id.is_empty()
        && session_id.len() <= 200
        && !session_id
            .chars()
            .any(|c| c.is_whitespace() || c == ':' || c.is_control())
}

/// Format a provider-namespaced pane or grave ID.
pub fn format_provider_pane_id(provider: &str, session_id: &str) -> String {
    format!("{provider}:{session_id}")
}

/// Whether `pane_id` is either a tmux pane ID (`%146`) or a provider pane ID
/// (`vm:fix-bug-aab-1428`).
pub fn is_valid_pane_id(pane_id: &str) -> bool {
    is_tmux_pane_id(pane_id) || parse_provider_pane_id(pane_id).is_some()
}

/// JSON-RPC 2.0 request envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl JsonRpcRequest {
    pub fn new(id: u64, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            id,
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 notification envelope (no `id`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub params: Value,
}

impl JsonRpcNotification {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_string(),
            method: method.into(),
            params,
        }
    }
}

/// JSON-RPC 2.0 error object.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// JSON-RPC 2.0 response envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DaemonInfo {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeParams {
    pub protocol_version: String,
    pub daemon: DaemonInfo,
    pub provider_name: String,
}

/// Capabilities advertised by a provider during `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderCapabilities {
    #[serde(default = "default_true")]
    pub list: bool,
    #[serde(default)]
    pub transcript: bool,
    #[serde(default)]
    pub send: bool,
    #[serde(default)]
    pub interrupt: bool,
    #[serde(default)]
    pub close: bool,
    #[serde(default)]
    pub start: bool,
    #[serde(default)]
    pub fork: bool,
    #[serde(default)]
    pub closed: bool,
    #[serde(default)]
    pub recover: bool,
    #[serde(default)]
    pub tags: bool,
    #[serde(default)]
    pub events: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub protocol_version: String,
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub capabilities: ProviderCapabilities,
    /// Optional pane operations, valid only for the lifetime of this connection.
    #[serde(
        default,
        deserialize_with = "deserialize_provider_tools",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub tools: Vec<ProviderTool>,
}

/// Advertised tools keyed by the configured provider name.
pub type ProviderTools = BTreeMap<String, Vec<ProviderTool>>;

/// A provider describes its own arguments and result. Slopd supplies the
/// session ID separately, so provider data cannot replace the routing fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTool {
    pub name: String,
    pub description: String,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub input_schema: serde_json::Map<String, Value>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub output_schema: serde_json::Map<String, Value>,
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub annotations: serde_json::Map<String, Value>,
}

/// Provider and tool names are separate segments of provider.<provider>.<tool>.
pub fn is_valid_provider_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// A bad optional tool must not disable the provider's session operations.
/// Keep the configured names unambiguous even if one declaration is malformed.
fn deserialize_provider_tools<'de, D>(deserializer: D) -> Result<Vec<ProviderTool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let Value::Array(items) = Value::deserialize(deserializer)? else {
        tracing::warn!("ignoring non-array provider tools");
        return Ok(Vec::new());
    };
    let mut by_name = BTreeMap::new();
    for item in items {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| is_valid_provider_tool_name(s))
        else {
            tracing::warn!("ignoring invalid provider tool name");
            continue;
        };
        match by_name.entry(name.to_owned()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                let tool = serde_json::from_value(item).map_err(|error| {
                    tracing::warn!(tool = ?entry.key(), %error, "ignoring invalid provider tool");
                });
                entry.insert(tool.ok());
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                tracing::warn!(tool = ?entry.key(), "ignoring duplicate provider tool");
                entry.insert(None);
            }
        }
    }
    Ok(by_name.into_values().flatten().collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderToolParams {
    pub id: String,
    pub name: String,
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub arguments: Option<Value>,
}

/// Session record returned by `sessions/list` (and embedded in `sessions/list_closed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSession {
    /// Unprefixed provider-local session ID (e.g. `fix-bug-aab-1428`).
    pub id: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub last_active: u64,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default = "default_pane_state")]
    pub state: PaneState,
    #[serde(default)]
    pub detailed_state: Option<PaneDetailedState>,
    #[serde(default)]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub backend: Backend,
    #[serde(default)]
    pub title: Option<String>,
    /// Opaque session attributes supplied by the provider. Any JSON value is valid.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_attributes: Option<Value>,
}

fn default_pane_state() -> PaneState {
    PaneState::Ready
}

impl ProviderSession {
    /// Convert into a `PaneInfo` namespaced under `provider_name`.
    pub fn into_pane_info(
        self,
        provider_name: &str,
        default_tags: &[String],
        overlay_tags: &[String],
    ) -> Option<PaneInfo> {
        if !is_valid_provider_session_id(&self.id) {
            return None;
        }
        let pane_id = format_provider_pane_id(provider_name, &self.id);
        let parent_pane_id = self.parent_id.and_then(|parent| {
            if is_valid_pane_id(&parent) {
                Some(parent)
            } else if is_valid_provider_session_id(&parent) {
                Some(format_provider_pane_id(provider_name, &parent))
            } else {
                None
            }
        });
        let detailed_state = self.detailed_state.unwrap_or(match self.state {
            PaneState::BootingUp => PaneDetailedState::BootingUp,
            PaneState::Ready => PaneDetailedState::Ready,
            PaneState::Busy => PaneDetailedState::BusyProcessing,
            PaneState::AwaitingInput => PaneDetailedState::AwaitingInputElicitation,
        });
        let state = detailed_state.to_simple();
        let mut tags = Vec::new();
        for tag in self
            .tags
            .into_iter()
            .chain(default_tags.iter().cloned())
            .chain(overlay_tags.iter().cloned())
        {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
        let pane_title = self
            .title
            .as_deref()
            .and_then(normalize_pane_title)
            .or_else(|| {
                self.title
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
            });
        Some(PaneInfo {
            pane_id,
            created_at: self.created_at,
            last_active: self.last_active.max(self.created_at),
            session_id: self.session_id.or(Some(self.id)),
            parent_pane_id,
            tags,
            state,
            detailed_state,
            working_dir: self.working_dir,
            transcript_path: None,
            account: self.account.unwrap_or_else(|| provider_name.to_string()),
            backend: self.backend,
            pane_title,
            provider_attributes: self.provider_attributes,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListSessionsResult {
    #[serde(default)]
    pub sessions: Vec<ProviderSession>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptParams {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_cursor: Option<u64>,
    pub limit: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderTranscriptRecord {
    #[serde(default)]
    pub cursor: Option<u64>,
    pub event_type: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TranscriptResult {
    #[serde(default)]
    pub records: Vec<ProviderTranscriptRecord>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendParams {
    /// Provider-defined JSON, forwarded without interpretation by slopd.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Value>,
    pub id: String,
    pub prompt: String,
    pub timeout_secs: u64,
    #[serde(default)]
    pub interrupt: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterruptParams {
    /// Provider-defined JSON, forwarded without interpretation by slopd.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Value>,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseParams {
    /// Provider-defined JSON, forwarded without interpretation by slopd.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Value>,
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TagParams {
    pub id: String,
    pub tag: String,
    #[serde(default)]
    pub remove: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartParams {
    /// Provider-defined JSON, forwarded without interpretation by slopd.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Value>,
    pub account: String,
    pub backend: Backend,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StartResult {
    pub id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkParams {
    /// Provider-defined JSON, forwarded without interpretation by slopd.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Value>,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForkResult {
    pub id: String,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListClosedParams {
    pub limit: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderClosedEntry {
    pub grave_id: String,
    #[serde(default)]
    pub destroyed_at: u64,
    #[serde(default = "default_closed_cause")]
    pub cause: String,
    pub session: ProviderSession,
}

fn default_closed_cause() -> String {
    "closed".to_string()
}

impl ProviderClosedEntry {
    pub fn into_grave_entry(
        self,
        provider_name: &str,
        default_tags: &[String],
    ) -> Option<GraveEntry> {
        if !is_valid_provider_session_id(&self.grave_id) {
            return None;
        }
        let pane = self
            .session
            .into_pane_info(provider_name, default_tags, &[])?;
        Some(GraveEntry {
            grave_id: format_provider_pane_id(provider_name, &self.grave_id),
            tmux_boot_id: format!("provider:{provider_name}"),
            tmux_session_id: format!("provider:{provider_name}"),
            destroyed_at: self.destroyed_at,
            cause: self.cause,
            detected_by: format!("provider:{provider_name}"),
            pane,
            revived_at: None,
            revived_as: None,
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ListClosedResult {
    #[serde(default)]
    pub entries: Vec<ProviderClosedEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverParams {
    /// Provider-defined JSON, forwarded without interpretation by slopd.
    #[serde(
        default,
        deserialize_with = "crate::deserialize_present_json",
        skip_serializing_if = "Option::is_none"
    )]
    pub options: Option<Value>,
    pub target: String,
    #[serde(default)]
    pub env: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoverResult {
    pub id: String,
    pub grave_id: String,
}

/// Push notification from a provider (`method = "notifications/event"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEventNotification {
    pub id: String,
    /// `"hook"`, `"slopd"`, or `"transcript"`.
    pub source: String,
    pub event_type: String,
    #[serde(default)]
    pub cursor: Option<u64>,
    #[serde(default)]
    pub payload: Value,
}

impl ProviderEventNotification {
    pub fn into_record(self, provider_name: &str) -> Option<Record> {
        if !is_valid_provider_session_id(&self.id) {
            return None;
        }
        if !matches!(self.source.as_str(), "hook" | "slopd" | "transcript")
            || self.event_type.is_empty()
        {
            return None;
        }
        Some(Record {
            cursor: self.cursor,
            source: self.source,
            event_type: self.event_type,
            pane_id: Some(format_provider_pane_id(provider_name, &self.id)),
            payload: self.payload,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_advertisements_are_optional_and_bad_entries_are_isolated() {
        let mut hello = serde_json::json!({"protocolVersion":"1","name":"example"});
        let parse = |value: Value| {
            serde_json::from_value::<InitializeResult>(value)
                .unwrap()
                .tools
        };
        assert!(parse(hello.clone()).is_empty());
        hello["tools"] = Value::Null;
        assert!(parse(hello.clone()).is_empty());
        hello["tools"] = serde_json::json!([
            {"name":"wake","description":"Wake a VM"},
            {"name":"broken","description":"Broken","inputSchema":17},
            {"name":"a.b","description":"Nested"},
            {"name":"echo","description":"Echo"},
            {"name":"echo"},
            {"name":"echo","description":"Echo again"}
        ]);
        let tools = parse(hello);
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "wake");
    }

    #[test]
    fn pane_id_helpers_accept_tmux_and_provider_ids() {
        assert!(is_tmux_pane_id("%0"));
        assert!(is_tmux_pane_id("%146"));
        assert!(!is_tmux_pane_id("vm:box-1"));
        assert!(!is_tmux_pane_id("%"));

        assert_eq!(
            parse_provider_pane_id("vm:fix-bug-aab-1428"),
            Some(("vm", "fix-bug-aab-1428"))
        );
        assert_eq!(
            parse_provider_pane_id("cloud_1:sess-42"),
            Some(("cloud_1", "sess-42"))
        );
        assert_eq!(parse_provider_pane_id("tmux:1"), None);
        assert_eq!(parse_provider_pane_id("local:1"), None);
        assert_eq!(parse_provider_pane_id("VM:1"), None);
        assert_eq!(parse_provider_pane_id("vm:"), None);
        assert_eq!(parse_provider_pane_id("vm:a:b"), None);
        assert_eq!(parse_provider_pane_id("vm:a b"), None);

        assert!(is_valid_pane_id("%42"));
        assert!(is_valid_pane_id("vm:fix-bug-aab-1428"));
        assert!(!is_valid_pane_id("99ebfc7a-7100-43dd-9837-db42ae4d371c"));
        assert!(!is_valid_pane_id(""));
    }

    #[test]
    fn provider_config_requires_exactly_one_transport() {
        let stdio = ProviderConfig {
            command: Some(Executable::Array(vec![
                "node".into(),
                "/opt/provider.mjs".into(),
            ])),
            socket: None,
            working_dir: None,
            env: BTreeMap::new(),
            env_files: Vec::new(),
            default_tags: vec!["slopd-mcp".into()],
            enabled: true,
        };
        assert!(stdio.validate("vm").is_ok());
        assert!(stdio.validate("tmux").is_err());

        let empty_arr = ProviderConfig {
            command: Some(Executable::Array(vec![])),
            socket: None,
            working_dir: None,
            env: BTreeMap::new(),
            env_files: Vec::new(),
            default_tags: Vec::new(),
            enabled: true,
        };
        assert!(empty_arr.validate("vm").is_err());

        let sock = ProviderConfig {
            command: None,
            socket: Some(PathBuf::from("/tmp/provider.sock")),
            working_dir: None,
            env: BTreeMap::new(),
            env_files: Vec::new(),
            default_tags: Vec::new(),
            enabled: true,
        };
        assert!(sock.validate("remote_1").is_ok());

        let both = ProviderConfig {
            command: Some(Executable::String("provider".into())),
            socket: Some(PathBuf::from("/tmp/provider.sock")),
            working_dir: None,
            env: BTreeMap::new(),
            env_files: Vec::new(),
            default_tags: Vec::new(),
            enabled: true,
        };
        assert!(both.validate("vm").is_err());

        let neither = ProviderConfig {
            command: None,
            socket: None,
            working_dir: None,
            env: BTreeMap::new(),
            env_files: Vec::new(),
            default_tags: Vec::new(),
            enabled: true,
        };
        assert!(neither.validate("vm").is_err());
    }

    #[test]
    fn provider_session_converts_with_namespaced_id_and_merged_tags() {
        let session = ProviderSession {
            id: "fix-bug-aab-1428".into(),
            created_at: 100,
            last_active: 200,
            session_id: Some("sess-1".into()),
            parent_id: Some("parent-vm".into()),
            tags: vec!["vm".into()],
            state: PaneState::AwaitingInput,
            detailed_state: Some(PaneDetailedState::AwaitingInputElicitation),
            working_dir: Some("/home/claude/archive".into()),
            account: None,
            backend: Backend::Claude,
            title: Some("vm: AAB-1428".into()),
            provider_attributes: None,
        };
        let pane = session
            .into_pane_info("vm", &["slopd-mcp".into()], &["extra".into(), "vm".into()])
            .unwrap();
        assert_eq!(pane.pane_id, "vm:fix-bug-aab-1428");
        assert_eq!(pane.parent_pane_id.as_deref(), Some("vm:parent-vm"));
        assert_eq!(pane.account, "vm");
        assert_eq!(pane.state, PaneState::AwaitingInput);
        assert_eq!(
            pane.detailed_state,
            PaneDetailedState::AwaitingInputElicitation
        );
        assert_eq!(pane.tags, vec!["vm", "slopd-mcp", "extra"]);
    }

    #[test]
    fn session_attributes_preserve_any_json_value_and_omission() {
        for attributes in [
            None,
            Some(Value::Null),
            Some(
                serde_json::json!({"remote_url": "custom:session", "state": "custom", "nested": [true, null, 42]}),
            ),
            Some(serde_json::json!(["custom", 7])),
            Some(serde_json::json!("opaque")),
            Some(serde_json::json!(false)),
            Some(serde_json::json!(17.5)),
        ] {
            let mut wire = serde_json::json!({"id": "worker-1"});
            if let Some(attributes) = &attributes {
                wire["provider_attributes"] = attributes.clone();
            }
            let session: ProviderSession = serde_json::from_value(wire).unwrap();
            assert_eq!(session.provider_attributes, attributes);
            let serialized = serde_json::to_value(&session).unwrap();
            assert_eq!(serialized.get("provider_attributes"), attributes.as_ref());

            let pane = session.into_pane_info("example", &[], &[]).unwrap();
            assert_eq!(pane.pane_id, "example:worker-1");
            assert_eq!(pane.state, PaneState::Ready);
            let serialized = serde_json::to_value(&pane).unwrap();
            assert_eq!(serialized.get("provider_attributes"), attributes.as_ref());
            let decoded: PaneInfo = serde_json::from_value(serialized).unwrap();
            assert_eq!(decoded, pane);
        }
    }

    #[test]
    fn event_notification_maps_to_namespaced_record() {
        let ev = ProviderEventNotification {
            id: "worker-1".into(),
            source: "hook".into(),
            event_type: "Stop".into(),
            cursor: None,
            payload: serde_json::json!({ "last_assistant_message": "done" }),
        };
        let rec = ev.into_record("vm").unwrap();
        assert_eq!(rec.pane_id.as_deref(), Some("vm:worker-1"));
        assert_eq!(rec.source, "hook");
        assert_eq!(rec.event_type, "Stop");

        let bad = ProviderEventNotification {
            id: "worker-1".into(),
            source: "unknown".into(),
            event_type: "Stop".into(),
            cursor: None,
            payload: Value::Null,
        };
        assert!(bad.into_record("vm").is_none());
    }

    #[test]
    fn config_parses_providers_and_provider_backed_accounts() {
        let toml_src = r#"
[providers.vm]
command = ["node", "/opt/vm-provider.mjs"]
default_tags = ["slopd-mcp"]

[providers.sock]
socket = "/tmp/remote-provider.sock"

[accounts.vm]
backend = "claude"
provider = "vm"
"#;
        let cfg: crate::SlopdConfig = toml::from_str(toml_src).unwrap();
        assert!(cfg.validate_providers().is_ok());
        assert_eq!(cfg.providers.len(), 2);
        let resolved = cfg.resolve_account(Some("vm")).unwrap();
        assert_eq!(resolved.provider.as_deref(), Some("vm"));
        assert_eq!(resolved.backend, Backend::Claude);
        // Provider-backed accounts do not inject hooks into local settings.json.
        let paths = cfg.all_hook_paths();
        assert!(paths.len() == 1); // only default account

        let bad_toml = r#"
[accounts.vm]
backend = "claude"
provider = "missing"
"#;
        let bad_cfg: crate::SlopdConfig = toml::from_str(bad_toml).unwrap();
        assert!(bad_cfg.validate_providers().is_err());
        assert!(bad_cfg.resolve_account(Some("vm")).is_err());
    }
}
