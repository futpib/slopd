use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use rmcp::handler::server::ServerHandler;
use rmcp::model::{
    CacheScope, CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams,
    ContentBlock, CreateTaskResult, DetailedTask, GetTaskParams, GetTaskResult, Implementation,
    ListResourceTemplatesResult, ListResourcesResult, ListToolsResult, ReadResourceRequestParams,
    ReadResourceResponse, ReadResourceResult, Resource, ResourceContents, ResourceTemplate,
    ResourceUpdatedNotificationParam, ServerCapabilities, ServerInfo, SubscribeRequestParams,
    SubscriptionFilter, Task, TaskPayload, TaskStatus, Tool, UnsubscribeRequestParams,
};
use rmcp::service::{RequestContext, SubscriptionContext};
use rmcp::{ErrorData as McpError, RoleServer};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::net::UnixStream;
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::TagLimits;
use crate::memory::MemoryStore;
use crate::notifications::{
    AGENT_EVENTS_URI, AgentEventFeed, EventContextCache, Notifications, enrich_record, event_kind,
};
use crate::request_store::{RequestStore, StoredRequest, StoredStatus};
use crate::scopes::{
    SessionScopes, UNSCOPED_SENTINEL, matches_scope, parse_scope_events_uri, scope_events_uri,
    scope_tag, scopes_for_tags, scopes_from_panes, validate_scope_name,
};

const MCP_PANE_TAG: &str = "slopd-mcp";
const MAILBOX_LIMIT: usize = 100;
const REQUEST_RESOURCE_PREFIX: &str = "slopd://requests/";
const MAILBOX_DEDUPE_WINDOW_MS: u64 = 60_000;
const MAILBOX_WORKER_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
const TASK_POLL_INTERVAL_MS: u64 = 2_000;
/// Re-read a pending request's pane at least this often, so a missed or
/// coalesced event cannot leave a finished request pending.
const MAILBOX_RECHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Wait before reconnecting a request watcher whose slopd connection dropped.
const MAILBOX_RECONNECT_DELAY: Duration = Duration::from_secs(5);
/// A request watcher's first read of a refresh. Most refreshes find a few new
/// records, and a page of screenshots can be megabytes, so pages start small
/// and double up to TRANSCRIPT_TAIL_PAGE_LIMIT while every record is new.
const TRANSCRIPT_TAIL_FIRST_PAGE: u64 = 8;
const TRANSCRIPT_TAIL_PAGE_LIMIT: u64 = 200;
const READ_REPLY_DEFAULT_CHARS: u64 = 6_000;
const READ_REPLY_MAX_CHARS: u64 = 50_000;
/// How far back read_agent_reply looks for the turn's prompt (500 records each).
const READ_REPLY_MAX_PAGES: usize = 40;
const OVERVIEW_CONTEXT_LIMIT: u64 = 100;
const OVERVIEW_PAGE_LIMIT: u64 = 500;
const OVERVIEW_MAX_PAGES: usize = 3;
const OVERVIEW_DEEP_MAX_PAGES: usize = 6;
const OVERVIEW_MAX_PAGE_LIMIT: u64 = 8000;
const OVERVIEW_PARALLEL_READS: usize = 8;
/// Graveyard records read per page when looking for closed agents.
const CLOSED_AGENT_PAGE_LIMIT: usize = 500;
/// Graveyard pages read at most per call, so a huge graveyard cannot stall it.
const CLOSED_AGENT_MAX_PAGES: usize = 20;
const CLOSED_AGENT_DEFAULT_LIMIT: u64 = 10;
const CLOSED_AGENT_MAX_LIMIT: u64 = 50;
const RECOVER_READY_TIMEOUT_SECS: u64 = 30;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolSurface {
    Simple,
    Full,
}

/// The arguments of dispatch_tool: the tool to call and its own arguments.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchToolArguments {
    name: String,
    arguments: Map<String, Value>,
}

#[derive(Clone, Copy)]
enum AgentTarget {
    Automatic,
    New,
    Existing,
    /// A new agent forked from the explicit pane_id, which names the source.
    Fork,
}

impl AgentTarget {
    fn key(self) -> &'static str {
        match self {
            Self::Automatic => "automatic",
            Self::New => "new",
            Self::Existing => "existing",
            Self::Fork => "fork",
        }
    }
}

#[derive(Clone, Default)]
struct Mailbox {
    entries: Arc<Mutex<VecDeque<Arc<MailboxEntry>>>>,
    /// Signalled on every change that the request store must save.
    changed: Arc<Notify>,
}

struct MailboxEntry {
    request_id: String,
    pane_id: Mutex<Option<String>>,
    prompt: String,
    tags: Vec<String>,
    selector_key: String,
    dedupe_key: String,
    created_at_unix_ms: u64,
    updated_at_unix_ms: Mutex<u64>,
    delivery: Mutex<Option<Delivery>>,
    state: watch::Sender<MailboxState>,
    changed: Arc<Notify>,
}

/// slopd confirmed the prompt was submitted. The reply is the first matching
/// prompt after `after_cursor` (None: the transcript was empty) and what follows.
#[derive(Clone, Copy)]
struct Delivery {
    after_cursor: Option<u64>,
}

#[derive(Clone)]
enum MailboxState {
    Pending,
    Completed(String),
    Failed(String),
    Cancelled,
}

enum MailboxInsert {
    Accepted(Arc<MailboxEntry>, bool),
    Blocked(Arc<MailboxEntry>),
}

impl Mailbox {
    fn entry(&self, prompt: String, selector_key: String, dedupe_key: String) -> MailboxEntry {
        MailboxEntry::new(prompt, selector_key, dedupe_key, Arc::clone(&self.changed))
    }

    /// Load requests saved by an earlier process and keep saving every change.
    fn persist(&self, store: RequestStore, requests: Vec<StoredRequest>) {
        {
            let mut entries = self.entries.lock().unwrap_or_else(|lock| lock.into_inner());
            let skip = requests.len().saturating_sub(MAILBOX_LIMIT);
            entries.extend(requests.into_iter().skip(skip).map(|request| {
                Arc::new(MailboxEntry::restored(request, Arc::clone(&self.changed)))
            }));
        }
        let mailbox = self.clone();
        let store = Arc::new(store);
        tokio::spawn(async move {
            loop {
                mailbox.changed.notified().await;
                let requests = mailbox.stored();
                let store = Arc::clone(&store);
                match tokio::task::spawn_blocking(move || store.save(requests)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => tracing::warn!("failed to save request mailbox: {error}"),
                    Err(error) => tracing::warn!("failed to save request mailbox: {error}"),
                }
            }
        });
        self.changed.notify_one();
    }

    fn stored(&self) -> Vec<StoredRequest> {
        self.entries
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .iter()
            .map(|entry| entry.stored())
            .collect()
    }

    fn insert(&self, entry: Arc<MailboxEntry>, block_on_pending: bool) -> MailboxInsert {
        let mut entries = self.entries.lock().unwrap_or_else(|lock| lock.into_inner());
        if let Some(existing) = entries.iter().rev().find(|existing| {
            existing.dedupe_key == entry.dedupe_key
                && entry
                    .created_at_unix_ms
                    .saturating_sub(existing.created_at_unix_ms)
                    <= MAILBOX_DEDUPE_WINDOW_MS
        }) {
            return MailboxInsert::Accepted(Arc::clone(existing), true);
        }
        let scopes = scopes_for_tags(&entry.tags);
        if block_on_pending
            && let Some(existing) = entries.iter().rev().find(|existing| {
                matches!(existing.state(), MailboxState::Pending)
                    && (scopes.is_empty()
                        || scopes
                            .iter()
                            .any(|scope| matches_scope(scope, &existing.tags)))
            })
        {
            return MailboxInsert::Blocked(Arc::clone(existing));
        }
        while entries.len() >= MAILBOX_LIMIT {
            entries.pop_front();
        }
        entries.push_back(Arc::clone(&entry));
        self.changed.notify_one();
        MailboxInsert::Accepted(entry, false)
    }

    fn get(&self, request_id: &str) -> Option<Arc<MailboxEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .iter()
            .find(|entry| entry.request_id == request_id)
            .cloned()
    }

    fn recent(&self, pane_id: Option<&str>, limit: usize) -> Vec<Arc<MailboxEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .iter()
            .rev()
            .filter(|entry| {
                pane_id.is_none_or(|pane_id| entry.pane_id().as_deref() == Some(pane_id))
            })
            .take(limit)
            .cloned()
            .collect()
    }

    fn previous_for_selector(
        &self,
        selector_key: &str,
        request_id: &str,
    ) -> Option<Arc<MailboxEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .iter()
            .rev()
            .find(|entry| entry.selector_key == selector_key && entry.request_id != request_id)
            .cloned()
    }

    fn recent_pane_ids(&self) -> Vec<String> {
        let entries = self.entries.lock().unwrap_or_else(|lock| lock.into_inner());
        let mut pane_ids = Vec::new();
        for entry in entries.iter().rev() {
            let Some(pane_id) = entry.pane_id() else {
                continue;
            };
            if !pane_ids.contains(&pane_id) {
                pane_ids.push(pane_id);
            }
        }
        pane_ids
    }
}

impl MailboxEntry {
    fn new(prompt: String, selector_key: String, dedupe_key: String, changed: Arc<Notify>) -> Self {
        let now = unix_ms();
        Self {
            request_id: uuid::Uuid::new_v4().to_string(),
            pane_id: Mutex::new(None),
            prompt,
            tags: Vec::new(),
            selector_key,
            dedupe_key,
            created_at_unix_ms: now,
            updated_at_unix_ms: Mutex::new(now),
            delivery: Mutex::new(None),
            state: watch::channel(MailboxState::Pending).0,
            changed,
        }
    }

    fn restored(request: StoredRequest, changed: Arc<Notify>) -> Self {
        let state = match request.status {
            StoredStatus::Pending => MailboxState::Pending,
            StoredStatus::Completed => MailboxState::Completed(request.reply.unwrap_or_default()),
            StoredStatus::Failed => MailboxState::Failed(request.error.unwrap_or_default()),
            StoredStatus::Cancelled => MailboxState::Cancelled,
        };
        Self {
            request_id: request.request_id,
            pane_id: Mutex::new(request.pane_id),
            prompt: request.prompt,
            tags: request.tags,
            selector_key: request.selector_key,
            dedupe_key: request.dedupe_key,
            created_at_unix_ms: request.created_at_unix_ms,
            updated_at_unix_ms: Mutex::new(request.created_at_unix_ms),
            delivery: Mutex::new(request.delivered.then_some(Delivery {
                after_cursor: request.after_cursor,
            })),
            state: watch::channel(state).0,
            changed,
        }
    }

    fn stored(&self) -> StoredRequest {
        let delivery = self.delivery();
        let (status, reply, error) = match self.state() {
            MailboxState::Pending => (StoredStatus::Pending, None, None),
            MailboxState::Completed(reply) => (StoredStatus::Completed, Some(reply), None),
            MailboxState::Failed(error) => (StoredStatus::Failed, None, Some(error)),
            MailboxState::Cancelled => (StoredStatus::Cancelled, None, None),
        };
        StoredRequest {
            request_id: self.request_id.clone(),
            pane_id: self.pane_id(),
            prompt: self.prompt.clone(),
            tags: self.tags.clone(),
            selector_key: self.selector_key.clone(),
            dedupe_key: self.dedupe_key.clone(),
            created_at_unix_ms: self.created_at_unix_ms,
            delivered: delivery.is_some(),
            after_cursor: delivery.and_then(|delivery| delivery.after_cursor),
            status,
            reply,
            error,
        }
    }

    fn touch(&self) {
        *self
            .updated_at_unix_ms
            .lock()
            .unwrap_or_else(|lock| lock.into_inner()) = unix_ms();
    }

    fn updated_at_unix_ms(&self) -> u64 {
        *self
            .updated_at_unix_ms
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
    }

    fn delivery(&self) -> Option<Delivery> {
        *self
            .delivery
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
    }

    fn set_delivered(&self, after_cursor: Option<u64>) {
        *self
            .delivery
            .lock()
            .unwrap_or_else(|lock| lock.into_inner()) = Some(Delivery { after_cursor });
        self.touch();
        self.changed.notify_one();
    }

    fn pane_id(&self) -> Option<String> {
        self.pane_id
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .clone()
    }

    fn set_pane_id(&self, pane_id: String) {
        *self.pane_id.lock().unwrap_or_else(|lock| lock.into_inner()) = Some(pane_id);
        self.touch();
        self.changed.notify_one();
    }

    fn state(&self) -> MailboxState {
        self.state.borrow().clone()
    }

    fn finish(&self, state: MailboxState) -> bool {
        let finished = self.state.send_if_modified(|current| {
            if matches!(current, MailboxState::Pending) {
                *current = state;
                true
            } else {
                false
            }
        });
        if finished {
            self.touch();
            self.changed.notify_one();
        }
        finished
    }

    fn resource_uri(&self) -> String {
        format!("{REQUEST_RESOURCE_PREFIX}{}", self.request_id)
    }

    fn resource(&self) -> Resource {
        Resource::new(
            self.resource_uri(),
            format!("Agent request {}", self.request_id),
        )
        .with_description("An agent request's status and its reply or error. Subscribe to be notified when it finishes.")
        .with_mime_type("application/json")
    }

    /// The request's facts: what it is, where it runs, and how it ended.
    /// Fields that do not apply (a reply before completion, an error without
    /// a failure, a pane before one was allocated) are left out.
    fn json(&self) -> Value {
        let mut result = json!({
            "request_id": self.request_id,
            "resource_uri": self.resource_uri(),
        });
        if let Some(pane_id) = self.pane_id() {
            result["pane_id"] = json!(pane_id);
        }
        let (status, finished) = match self.state() {
            MailboxState::Pending => ("pending", false),
            MailboxState::Completed(reply) => {
                result["reply"] = json!(reply);
                ("completed", true)
            }
            MailboxState::Failed(error) => {
                result["error"] = json!(error);
                ("failed", true)
            }
            MailboxState::Cancelled => ("cancelled", true),
        };
        result["status"] = json!(status);
        result["finished"] = json!(finished);
        result
    }

    fn tool_result(&self, request_reused: bool) -> Result<CallToolResult, McpError> {
        let mut value = self.json();
        if request_reused {
            value["request_reused"] = json!(true);
        }
        let mut result = ok_json(value)?;
        result
            .content
            .push(ContentBlock::resource_link(self.resource()));
        Ok(result)
    }

    fn mcp_task(&self) -> Task {
        let (status, message) = match self.state() {
            MailboxState::Pending => (
                TaskStatus::Working,
                match self.pane_id() {
                    Some(pane_id) => format!("Working in pane {pane_id}"),
                    None => "Starting agent".to_string(),
                },
            ),
            MailboxState::Completed(_) => (TaskStatus::Completed, "Completed".to_string()),
            MailboxState::Failed(error) => (TaskStatus::Failed, error),
            MailboxState::Cancelled => (TaskStatus::Cancelled, "Cancelled".to_string()),
        };
        Task::new(
            self.request_id.clone(),
            status,
            format_rfc3339_utc(self.created_at_unix_ms),
            format_rfc3339_utc(self.updated_at_unix_ms()),
        )
        .with_status_message(message)
        .with_ttl_ms(MAILBOX_WORKER_TIMEOUT.as_millis() as u64)
        .with_poll_interval_ms(TASK_POLL_INTERVAL_MS)
    }

    fn detailed_task(&self) -> Result<DetailedTask, McpError> {
        let task = self.mcp_task();
        let payload = match self.state() {
            MailboxState::Pending => TaskPayload::Working,
            MailboxState::Completed(_) => {
                let call_result = self.tool_result(false)?;
                let result = serde_json::to_value(call_result)
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                    .ok_or_else(|| {
                        McpError::internal_error("failed to serialize task tool result", None)
                    })?;
                TaskPayload::Completed { result }
            }
            MailboxState::Failed(error) => {
                let err = McpError::internal_error(error, None);
                let error = serde_json::to_value(err)
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                    .ok_or_else(|| {
                        McpError::internal_error("failed to serialize task error", None)
                    })?;
                TaskPayload::Failed { error }
            }
            MailboxState::Cancelled => TaskPayload::Cancelled,
        };
        Ok(DetailedTask::new(task, payload))
    }
}

#[derive(Default)]
struct ResourceSubscriptions(Mutex<HashMap<String, JoinHandle<()>>>);

enum ResourceChanges {
    Request(Option<watch::Receiver<MailboxState>>),
    Events {
        changes: watch::Receiver<Value>,
        initial: bool,
    },
    ScopedEvents {
        changes: watch::Receiver<Value>,
        scope: EventScope,
        last_seen_seq: u64,
    },
}

enum EventScope {
    Named(String),
    Session(Arc<Mutex<Option<String>>>),
}

impl ResourceChanges {
    async fn next(&mut self) -> bool {
        match self {
            Self::Request(changes) => match changes.take() {
                Some(changes) => wait_for_completion(changes).await,
                None => false,
            },
            Self::Events { changes, initial } => {
                if *initial {
                    *initial = false;
                    changes.borrow_and_update();
                    true
                } else if !changes.has_changed().unwrap_or(false)
                    && changes.borrow()["active"] == false
                {
                    false
                } else {
                    changes.changed().await.is_ok()
                }
            }
            Self::ScopedEvents {
                changes,
                scope,
                last_seen_seq,
            } => loop {
                if changes.changed().await.is_err() {
                    return false;
                }
                let snapshot = changes.borrow_and_update().clone();
                let current_seq = snapshot["sequence"].as_u64().unwrap_or(*last_seen_seq);
                let prev_seq = *last_seen_seq;
                *last_seen_seq = current_seq;
                let scope_name = match scope {
                    EventScope::Named(name) => Some(name.clone()),
                    EventScope::Session(cell) => {
                        cell.lock().unwrap_or_else(|lock| lock.into_inner()).clone()
                    }
                };
                if snapshot["events"].as_array().is_some_and(|events| {
                    events.iter().any(|ev| {
                        ev["sequence"].as_u64().is_some_and(|seq| seq > prev_seq)
                            && scope_name
                                .as_deref()
                                .is_none_or(|name| event_matches_scope(ev, name))
                    })
                }) {
                    return true;
                }
            },
        }
    }
}

impl Drop for ResourceSubscriptions {
    fn drop(&mut self) {
        for task in self
            .0
            .get_mut()
            .unwrap_or_else(|lock| lock.into_inner())
            .values()
        {
            task.abort();
        }
    }
}

#[derive(Clone)]
pub struct SlopdMcp {
    socket: PathBuf,
    tag_limits: TagLimits,
    memory: Option<MemoryStore>,
    session_scopes: SessionScopes,
    session_scope: Arc<Mutex<Option<String>>>,
    mailbox: Mailbox,
    spawn_lock: Arc<tokio::sync::Mutex<()>>,
    surface: ToolSurface,
    resource_subscriptions: Arc<ResourceSubscriptions>,
    notifications: Notifications,
    agent_events: AgentEventFeed,
    overview_seen: OverviewSeen,
}

impl SlopdMcp {
    pub fn new(socket: PathBuf) -> Self {
        let session_scopes = SessionScopes::default();
        let session_scope = session_scopes.new_cell();
        Self {
            socket,
            tag_limits: TagLimits::default(),
            memory: None,
            session_scopes,
            session_scope,
            mailbox: Mailbox::default(),
            spawn_lock: Arc::new(tokio::sync::Mutex::new(())),
            surface: ToolSurface::Full,
            resource_subscriptions: Arc::default(),
            notifications: Notifications::default(),
            agent_events: AgentEventFeed::default(),
            overview_seen: OverviewSeen::default(),
        }
    }

    pub(crate) fn start_agent_event_feed(&self) {
        self.agent_events.ensure_started(self.socket.clone());
    }

    pub fn with_tag_limits(mut self, limits: TagLimits) -> std::io::Result<Self> {
        limits.validate()?;
        self.tag_limits = limits;
        Ok(self)
    }

    pub(crate) fn with_memory(mut self, memory: MemoryStore) -> Self {
        self.memory = Some(memory);
        self
    }

    pub(crate) fn with_surface(&self, surface: ToolSurface) -> Self {
        let mut handler = self.clone();
        handler.surface = surface;
        handler
    }

    pub fn tools(&self) -> Vec<Tool> {
        match self.surface {
            ToolSurface::Simple => crate::tools::simple(),
            ToolSurface::Full => crate::tools::all(),
        }
    }

    pub(crate) fn for_connection(&self) -> Self {
        Self {
            resource_subscriptions: Arc::default(),
            session_scope: self.session_scopes.new_cell(),
            ..self.clone()
        }
    }

    fn current_session_scope(&self) -> Option<String> {
        self.session_scope
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .clone()
    }

    fn set_session_scope(&self, scope: Option<String>) {
        *self
            .session_scope
            .lock()
            .unwrap_or_else(|lock| lock.into_inner()) = scope;
    }

    fn resolve_scope(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<Option<String>, McpError> {
        match arguments.and_then(|args| args.get("scope")) {
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed == UNSCOPED_SENTINEL {
                    return Ok(None);
                }
                Ok(Some(
                    validate_scope_name(trimmed).map_err(invalid_argument)?,
                ))
            }
            Some(Value::Null) | None => Ok(self.current_session_scope()),
            Some(_) => Err(invalid_argument("scope must be a string")),
        }
    }

    async fn live_pane_map(&self) -> Result<HashMap<String, libslop::PaneInfo>, McpError> {
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        self.agent_events.remember_panes(&panes);
        Ok(panes
            .into_iter()
            .map(|pane| (pane.pane_id.clone(), pane))
            .collect())
    }

    fn grave_matches_scope(&self, entry: &libslop::GraveEntry, scope: &str) -> bool {
        if matches_scope(scope, &entry.pane.tags) {
            return true;
        }
        if let Some(cached) = self.agent_events.cached_pane(&entry.pane.pane_id)
            && (cached.session_id.is_none()
                || entry.pane.session_id.is_none()
                || cached.session_id == entry.pane.session_id)
            && matches_scope(scope, &cached.tags)
        {
            return true;
        }
        false
    }

    async fn ensure_pane_in_scope(
        &self,
        scope: &str,
        pane_id: &str,
        action: &str,
    ) -> Result<(), McpError> {
        let live_panes = self.live_pane_map().await?;
        let Some(pane) = live_panes.get(pane_id) else {
            return Ok(());
        };
        if matches_scope(scope, &pane.tags) {
            return Ok(());
        }
        let other_scopes = scopes_for_tags(&pane.tags);
        let membership = if other_scopes.is_empty() {
            "none".to_string()
        } else {
            other_scopes.join(", ")
        };
        let title = pane.pane_title.as_deref().unwrap_or("untitled");
        Err(actionable_invalid_params(
            "out_of_scope",
            format!(
                "Refused to {action} pane {pane_id} ({title}): it is outside scope {scope:?} (member of: {membership}). Pass scope=\"*\" for an explicit unscoped call, or switch/unscope with set_scope."
            ),
            Some("list_scopes"),
            Vec::new(),
        ))
    }

    fn entry_matches_scope(
        &self,
        entry: &MailboxEntry,
        live_panes: &HashMap<String, libslop::PaneInfo>,
        scope: &str,
    ) -> bool {
        if let Some(pid) = entry.pane_id() {
            if let Some(pane) = live_panes.get(&pid) {
                return matches_scope(scope, &pane.tags);
            }
            if let Some(pane) = self.agent_events.cached_pane(&pid) {
                return matches_scope(scope, &pane.tags);
            }
        }
        matches_scope(scope, &entry.tags)
    }

    async fn ensure_request_in_scope(
        &self,
        entry: &MailboxEntry,
        scope: &str,
    ) -> Result<(), McpError> {
        let live_panes = self.live_pane_map().await?;
        if self.entry_matches_scope(entry, &live_panes, scope) {
            return Ok(());
        }
        Err(actionable_invalid_params(
            "out_of_scope",
            format!(
                "Request {} is outside scope {scope:?}. Pass scope=\"*\" for an explicit unscoped call.",
                entry.request_id
            ),
            Some("list_scopes"),
            Vec::new(),
        ))
    }

    fn resource_entry(&self, uri: &str) -> Result<Arc<MailboxEntry>, McpError> {
        uri.strip_prefix(REQUEST_RESOURCE_PREFIX)
            .and_then(|request_id| self.mailbox.get(request_id))
            .ok_or_else(|| {
                McpError::resource_not_found(
                    "Unknown agent result resource",
                    Some(json!({"uri": uri})),
                )
            })
    }

    fn resource_changes(&self, uri: &str) -> Result<ResourceChanges, McpError> {
        if let Some(scope_name) = parse_scope_events_uri(uri) {
            self.start_agent_event_feed();
            let changes = self.agent_events.subscribe();
            let last_seen_seq = changes.borrow()["sequence"].as_u64().unwrap_or(0);
            Ok(ResourceChanges::ScopedEvents {
                changes,
                scope: EventScope::Named(scope_name.to_owned()),
                last_seen_seq,
            })
        } else if uri == AGENT_EVENTS_URI {
            self.start_agent_event_feed();
            let changes = self.agent_events.subscribe();
            let last_seen_seq = changes.borrow()["sequence"].as_u64().unwrap_or(0);
            Ok(ResourceChanges::ScopedEvents {
                changes,
                scope: EventScope::Session(Arc::clone(&self.session_scope)),
                last_seen_seq,
            })
        } else if let Some(watch) = self.notifications.resource(uri) {
            Ok(ResourceChanges::Events {
                changes: watch.state.subscribe(),
                initial: true,
            })
        } else {
            Ok(ResourceChanges::Request(Some(
                self.resource_entry(uri)?.state.subscribe(),
            )))
        }
    }

    /// Turn a dispatch_tool call into a call of the tool it names, keeping the
    /// request's metadata, so that tool passes the same checks and runs the
    /// same handler as a direct call.
    fn forwarded_tool_request(
        &self,
        mut request: CallToolRequestParams,
    ) -> Result<CallToolRequestParams, McpError> {
        let arguments: DispatchToolArguments =
            serde_json::from_value(Value::Object(request.arguments.take().unwrap_or_default()))
                .map_err(|error| {
                    invalid_argument(format!("invalid dispatch_tool arguments: {error}"))
                })?;
        if matches!(arguments.name.as_str(), "discover_tools" | "dispatch_tool") {
            return Err(invalid_argument(
                "dispatch_tool cannot call discover_tools or dispatch_tool; call them directly",
            ));
        }
        if !self.tools().iter().any(|tool| tool.name == arguments.name) {
            return Err(invalid_argument(format!(
                "tool {:?} is not on this endpoint; call discover_tools for the current tool names",
                arguments.name
            )));
        }
        request.name = arguments.name.into();
        request.arguments = Some(arguments.arguments);
        Ok(request)
    }

    async fn dispatch(
        &self,
        request: CallToolRequestParams,
        client: u64,
        supports_tasks: bool,
        stateful_session: bool,
    ) -> Result<CallToolResponse, McpError> {
        let request = if request.name == "dispatch_tool" {
            self.forwarded_tool_request(request)?
        } else {
            request
        };
        let name = request.name.as_ref();
        if self.surface == ToolSurface::Simple && !crate::tools::simple_names().contains(&name) {
            return Err(invalid_argument(format!(
                "unknown tool {name}; it is not available on this endpoint"
            )));
        }
        if matches!(name, "collect_events" | "wait_for_event")
            && !optional_bool(request.arguments.as_ref(), "advanced")?.unwrap_or(false)
        {
            return Err(invalid_argument(format!(
                "{name} is an advanced tool; pass advanced=true to use raw event access"
            )));
        }
        match name {
            "start_new_agent" => {
                return self
                    .start_new_agent(request.arguments.as_ref(), supports_tasks)
                    .await;
            }
            "fork_agent" => {
                return self
                    .fork_agent(request.arguments.as_ref(), supports_tasks)
                    .await;
            }
            "message_existing_agent" => {
                return self
                    .message_existing_agent(request.arguments.as_ref(), supports_tasks)
                    .await;
            }
            "ask_or_tell_agent" => {
                return self
                    .ask_agent(request.arguments.as_ref(), supports_tasks)
                    .await;
            }
            _ => {}
        }
        let result = match name {
            "save_memory" | "get_memory" | "search_memories" | "delete_memory" => {
                let memory = self.memory.as_ref().ok_or_else(|| {
                    McpError::internal_error("memory storage is not configured", None)
                })?;
                ok_json(memory.call(name, request.arguments.as_ref()).await?)
            }
            "discover_tools" => {
                if request
                    .arguments
                    .as_ref()
                    .is_some_and(|arguments| !arguments.is_empty())
                {
                    return Err(invalid_argument("discover_tools takes no arguments"));
                }
                ok_json(json!({
                    "tools": self.tools(),
                    "dispatch_excluded": ["discover_tools", "dispatch_tool"],
                }))
            }
            "get_status" => self.status().await,
            "switch_tmux_focus" => self.switch_tmux_focus(request.arguments.as_ref()).await,
            "list_scopes" => {
                self.list_scopes(request.arguments.as_ref(), stateful_session)
                    .await
            }
            "set_scope" => {
                self.set_scope(request.arguments.as_ref(), stateful_session)
                    .await
            }
            "rename_scope" => self.rename_scope(request.arguments.as_ref()).await,
            "delete_scope" => self.delete_scope(request.arguments.as_ref()).await,
            "add_to_scope" => self.add_to_scope(request.arguments.as_ref()).await,
            "remove_from_scope" => self.remove_from_scope(request.arguments.as_ref()).await,
            "get_work_overview" => self.overview(request.arguments.as_ref(), client).await,
            "list_panes" => self.ps(request.arguments.as_ref()).await,
            "fork_pane" => self.fork(request.arguments.as_ref()).await,
            "kill_pane" => self.kill(request.arguments.as_ref()).await,
            "read_transcript" => self.transcript(request.arguments.as_ref()).await,
            "interrupt_agent" => self.interrupt_agent(request.arguments.as_ref()).await,
            "close_agent" => self.close_agent(request.arguments.as_ref()).await,
            "list_closed_agents" => self.list_closed_agents(request.arguments.as_ref()).await,
            "recover_agent" => self.recover_agent(request.arguments.as_ref()).await,
            "get_agent_result" => self.get_agent_result(request.arguments.as_ref()).await,
            "read_agent_reply" => self.read_agent_reply(request.arguments.as_ref()).await,
            "configure_notifications" => {
                self.configure_notifications(request.arguments.as_ref())
                    .await
            }
            "send_prompt" => self.send(request.arguments.as_ref()).await,
            "wait_for_reply" => self.wait_for_reply(request.arguments.as_ref()).await,
            "interrupt_pane" => self.interrupt(request.arguments.as_ref()).await,
            "collect_events" => self.listen(request.arguments.as_ref()).await,
            "wait_for_event" => self.wait(request.arguments.as_ref()).await,
            "add_tag" => self.tag(request.arguments.as_ref()).await,
            "remove_tag" => self.untag(request.arguments.as_ref()).await,
            "list_tags" => self.tags(request.arguments.as_ref()).await,
            "create_backup" => self.backup().await,
            "restore_backup" => self.restore().await,
            "list_dead_panes" => self.graveyard(request.arguments.as_ref()).await,
            "revive_pane" => self.revive(request.arguments.as_ref()).await,
            "create_pane" => self.run(request.arguments.as_ref()).await,
            name => Err(invalid_argument(format!("unknown tool {name}"))),
        };
        result.map(CallToolResponse::Complete)
    }

    async fn status(&self) -> Result<CallToolResult, McpError> {
        let mut client = connect(&self.socket).await?;
        let result = client.status().await;
        let state = self.slopd_result(result).await?;
        ok_json(json!({
            "uptime_secs": state.uptime_secs,
            "subscriber_count": state.subscriber_count,
            "config_generation": state.config_generation,
            "pending_restore": state.pending_restore,
        }))
    }

    async fn switch_tmux_focus(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        if let Some(arguments) = arguments {
            for (key, value) in arguments {
                if !matches!(key.as_str(), "window_id" | "pane_id") || !value.is_string() {
                    return Err(invalid_argument(
                        "switch_tmux_focus accepts only window_id and pane_id strings",
                    ));
                }
            }
        }
        let window_id = arguments.and_then(|args| args.get("window_id")?.as_str());
        let pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        libslop::validate_tmux_focus_target(window_id, pane_id.as_deref())
            .map_err(invalid_argument)?;
        let mut client = connect(&self.socket).await?;
        let result = client
            .switch_tmux_focus(window_id.map(str::to_owned), pane_id)
            .await;
        let focus = self.slopd_result(result).await?;
        ok_json(json!(focus))
    }

    async fn list_scopes(
        &self,
        arguments: Option<&Map<String, Value>>,
        stateful_session: bool,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(arguments, "list_scopes", &[])?;
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        self.agent_events.remember_panes(&panes);
        let names = scopes_from_panes(&panes);
        let scopes: Vec<Value> = names
            .iter()
            .map(|name| scope_summary_json(name, &panes))
            .collect();
        let unscoped_agents: Vec<Value> = panes
            .iter()
            .filter(|pane| scopes_for_tags(&pane.tags).is_empty())
            .map(scope_agent_json)
            .collect();
        ok_json(json!({
            "current_scope": self.current_session_scope(),
            "stateless_client": !stateful_session,
            "count": scopes.len(),
            "scopes": scopes,
            "unscoped_count": unscoped_agents.len(),
            "unscoped_agents": unscoped_agents,
        }))
    }

    async fn set_scope(
        &self,
        arguments: Option<&Map<String, Value>>,
        stateful_session: bool,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(arguments, "set_scope", &["scope"])?;
        let requested = match arguments.and_then(|args| args.get("scope")) {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed == UNSCOPED_SENTINEL {
                    None
                } else {
                    Some(validate_scope_name(trimmed).map_err(invalid_argument)?)
                }
            }
            Some(_) => return Err(invalid_argument("scope must be a string or null")),
        };
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        self.agent_events.remember_panes(&panes);
        match requested {
            None => {
                if stateful_session {
                    self.set_session_scope(None);
                }
                let instruction = if stateful_session {
                    "Session unscoped; subsequent calls see all agents."
                } else {
                    "Stateless MCP client: omit scope (or pass scope=\"*\") on subsequent tool calls to see all agents."
                };
                ok_json(json!({
                    "scope": Value::Null,
                    "scoped": false,
                    "persisted_in_session": stateful_session,
                    "stateless_client": !stateful_session,
                    "mode": if stateful_session { "session" } else { "explicit_arg" },
                    "instruction": instruction,
                    "events_resource_uri": AGENT_EVENTS_URI,
                    "live_count": panes.len(),
                    "agents": panes.iter().map(scope_agent_json).collect::<Vec<_>>(),
                }))
            }
            Some(name) => {
                if stateful_session {
                    self.set_session_scope(Some(name.clone()));
                }
                let matching: Vec<&libslop::PaneInfo> = panes
                    .iter()
                    .filter(|pane| matches_scope(&name, &pane.tags))
                    .collect();
                let uri = scope_events_uri(&name);
                let instruction = if stateful_session {
                    format!(
                        "Session scoped to {name:?}. Subsequent calls in this MCP session default to {name:?}; pass scope=\"*\" for an explicit unscoped call, or call set_scope with scope=null to unscope."
                    )
                } else {
                    format!(
                        "Stateless MCP client (no Mcp-Session-Id): pass scope={name:?} on every subsequent slopd tool call in this chat to stay scoped to {name:?}, and subscribe to {uri} for scoped events. Omit scope (or pass scope=\"*\") to unscope."
                    )
                };
                ok_json(json!({
                    "scope": name,
                    "scoped": true,
                    "persisted_in_session": stateful_session,
                    "stateless_client": !stateful_session,
                    "mode": if stateful_session { "session" } else { "explicit_arg" },
                    "instruction": instruction,
                    "events_resource_uri": uri,
                    "live_count": matching.len(),
                    "agents": matching.into_iter().map(scope_agent_json).collect::<Vec<_>>(),
                }))
            }
        }
    }

    async fn rename_scope(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(arguments, "rename_scope", &["name", "new_name"])?;
        let old_name =
            validate_scope_name(&required_string(arguments, "name")?).map_err(invalid_argument)?;
        let new_name = validate_scope_name(&required_string(arguments, "new_name")?)
            .map_err(invalid_argument)?;
        let mut client = connect(&self.socket).await?;
        let mut tagged_panes = Vec::new();
        let mut failures = Vec::new();
        if old_name != new_name {
            let old_tag = scope_tag(&old_name);
            let new_tag = validate_tag(&scope_tag(&new_name), self.tag_limits)?;
            let result = client.ps().await;
            let panes = self.slopd_result(result).await?;
            for pane in panes
                .into_iter()
                .filter(|pane| pane.tags.contains(&old_tag))
            {
                let pane_id = pane.pane_id;
                // Never remove membership unless its replacement was added.
                if let Err(error) = client.tag(pane_id.clone(), new_tag.clone()).await {
                    failures.push(
                        json!({"pane_id": pane_id, "operation": "tag", "error": error.to_string()}),
                    );
                    continue;
                }
                tagged_panes.push(pane_id.clone());
                if let Err(error) = client.untag(pane_id.clone(), old_tag.clone()).await {
                    failures.push(json!({"pane_id": pane_id, "operation": "untag", "error": error.to_string()}));
                }
            }
            if failures.is_empty() {
                self.session_scopes.rename_active(&old_name, &new_name);
            }
        }
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        self.agent_events.remember_panes(&panes);
        let body = json!({
            "scope": scope_summary_json(&new_name, &panes),
            "renamed": failures.is_empty(),
            "tagged_panes": tagged_panes,
            "failures": failures,
        });
        if failures.is_empty() {
            ok_json(body)
        } else {
            tool_json_error(body)
        }
    }

    async fn delete_scope(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(arguments, "delete_scope", &["name"])?;
        let name =
            validate_scope_name(&required_string(arguments, "name")?).map_err(invalid_argument)?;
        let tag = scope_tag(&name);
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        let mut untagged_panes = Vec::new();
        let mut failures = Vec::new();
        for pane in panes.into_iter().filter(|pane| pane.tags.contains(&tag)) {
            let pane_id = pane.pane_id;
            match client.untag(pane_id.clone(), tag.clone()).await {
                Ok(_) => untagged_panes.push(pane_id),
                Err(error) => failures.push(
                    json!({"pane_id": pane_id, "operation": "untag", "error": error.to_string()}),
                ),
            }
        }
        let result = client.ps().await;
        self.agent_events
            .remember_panes(&self.slopd_result(result).await?);
        let body = json!({
            "name": name,
            "deleted": failures.is_empty(),
            "untagged_panes": untagged_panes,
            "failures": failures,
        });
        if failures.is_empty() {
            ok_json(body)
        } else {
            tool_json_error(body)
        }
    }

    async fn add_to_scope(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(arguments, "add_to_scope", &["scope", "pane_id", "pane_ids"])?;
        let scope_name =
            validate_scope_name(&required_string(arguments, "scope")?).map_err(invalid_argument)?;
        let pane_ids = optional_pane_ids(arguments)?;
        if pane_ids.is_empty() {
            return Err(invalid_argument(
                "add_to_scope requires pane_id or pane_ids",
            ));
        }
        let tag = validate_tag(&scope_tag(&scope_name), self.tag_limits)?;
        let mut client = connect(&self.socket).await?;
        let mut tagged_panes = Vec::new();
        for pid in pane_ids {
            let result = client.tag(pid.clone(), tag.clone()).await;
            self.slopd_result(result).await?;
            tagged_panes.push(pid);
        }
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        self.agent_events.remember_panes(&panes);
        ok_json(json!({
            "scope": scope_summary_json(&scope_name, &panes),
            "tagged_panes": tagged_panes,
        }))
    }

    async fn remove_from_scope(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(
            arguments,
            "remove_from_scope",
            &["scope", "pane_id", "pane_ids"],
        )?;
        let scope_name =
            validate_scope_name(&required_string(arguments, "scope")?).map_err(invalid_argument)?;
        let pane_ids = optional_pane_ids(arguments)?;
        if pane_ids.is_empty() {
            return Err(invalid_argument(
                "remove_from_scope requires pane_id or pane_ids",
            ));
        }
        let tag = scope_tag(&scope_name);
        let mut client = connect(&self.socket).await?;
        let mut untagged_panes = Vec::new();
        for pid in &pane_ids {
            let result = client.untag(pid.clone(), tag.clone()).await;
            self.slopd_result(result).await?;
            untagged_panes.push(pid.clone());
        }
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        self.agent_events.remember_panes(&panes);
        ok_json(json!({
            "scope": scope_summary_json(&scope_name, &panes),
            "untagged_panes": untagged_panes,
        }))
    }

    async fn configure_notifications(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        if optional_bool(arguments, "enabled")? == Some(false) {
            let id = required_string(arguments, "watch_id")?;
            let watch = self
                .notifications
                .get(&id)
                .ok_or_else(|| invalid_argument("unknown notification watch_id"))?;
            watch.stop();
            return ok_json(watch.state.borrow().clone());
        }
        if optional_string(arguments, "watch_id").is_some() {
            return Err(invalid_argument(
                "To change a watch, disable it with enabled=false and watch_id, then create a new watch with the desired filters",
            ));
        }
        let request_id = optional_string(arguments, "request_id");
        let pane_ids = optional_string_array(arguments, "pane_ids")?;
        let all_agents = optional_bool(arguments, "all_agents")?.unwrap_or(false);
        let active_scope = self.resolve_scope(arguments)?;
        if usize::from(request_id.is_some())
            + usize::from(!pane_ids.is_empty())
            + usize::from(all_agents)
            != 1
        {
            return Err(invalid_argument(
                "Choose exactly one of request_id, nonempty pane_ids, or all_agents=true",
            ));
        }
        if pane_ids.len() > 100 || pane_ids.iter().any(|id| !libslop::is_valid_pane_id(id)) {
            return Err(invalid_argument(
                "pane_ids must contain at most 100 exact pane IDs such as %30 or vm:worker-1",
            ));
        }
        if let Some(ref scope) = active_scope {
            for pid in &pane_ids {
                self.ensure_pane_in_scope(scope, pid, "watch notifications for")
                    .await?;
            }
        }
        let mut events = optional_string_array(arguments, "events")?;
        if events.is_empty() {
            if arguments.is_some_and(|args| args.contains_key("events")) {
                return Err(invalid_argument("events must not be empty"));
            }
            events = vec!["completed".into(), "failed".into()];
        }
        if events.iter().any(|event| {
            !matches!(
                event.as_str(),
                "completed" | "failed" | "awaiting_input" | "closed"
            )
        }) || (request_id.is_some()
            && events
                .iter()
                .any(|event| matches!(event.as_str(), "closed" | "awaiting_input")))
        {
            return Err(invalid_argument(
                "events may contain completed, failed, awaiting_input, or closed; request_id supports completed and failed",
            ));
        }
        let duration = optional_u64(arguments, "duration_seconds")?.unwrap_or(3600);
        if !(1..=86400).contains(&duration) {
            return Err(invalid_argument(
                "duration_seconds must be between 1 and 86400",
            ));
        }
        let scope_name = active_scope.clone();
        let configuration = json!({"request_id": request_id, "pane_ids": pane_ids, "all_agents": all_agents, "scope": scope_name, "events": events, "duration_seconds": duration});
        let watch;
        if let Some(id) = request_id {
            let entry = self
                .mailbox
                .get(&id)
                .ok_or_else(|| invalid_argument("unknown agent request_id"))?;
            if let Some(ref scope) = active_scope {
                self.ensure_request_in_scope(&entry, scope).await?;
            }
            let changes = entry.state.subscribe();
            watch = self
                .notifications
                .create(scope_name.clone(), configuration, duration)
                .map_err(invalid_argument)?;
            let weak = Arc::downgrade(&watch);
            watch.start(tokio::spawn(async move {
                let completed = tokio::time::timeout(Duration::from_secs(duration), wait_for_completion(changes)).await;
                if let Some(watch) = weak.upgrade() {
                    if matches!(completed, Ok(true)) {
                        let kind = match entry.state() { MailboxState::Completed(_) => "completed", _ => "failed" };
                        if events.iter().any(|event| event == kind) {
                            watch.push(json!({"kind": kind, "request_id": entry.request_id, "pane_id": entry.pane_id(), "result": entry.json()}));
                        }
                        watch.close("request_finished");
                    } else {
                        watch.close("expired");
                    }
                }
            }));
        } else {
            let mut client = connect(&self.socket).await?;
            let panes: Vec<Option<String>> = if all_agents {
                vec![None]
            } else {
                pane_ids.into_iter().map(Some).collect()
            };
            let mut filters = Vec::new();
            for pane_id in &panes {
                for kind in &events {
                    let pairs: &[(&str, &str)] = match kind.as_str() {
                        "completed" => &[("hook", "Stop")],
                        "failed" => &[("hook", "StopFailure")],
                        "awaiting_input" => &[
                            ("hook", "PreToolUse"),
                            ("hook", "PermissionRequest"),
                            ("hook", "Elicitation"),
                            ("slopd", "DetailedStateChange"),
                        ],
                        _ => &[("slopd", "PaneDestroyed")],
                    };
                    for &(source, event_type) in pairs {
                        filters.push(libslop::EventFilter {
                            source: Some(source.into()),
                            event_type: Some(event_type.into()),
                            pane_id: pane_id.clone(),
                            ..Default::default()
                        });
                    }
                }
            }
            let result = client.subscribe(filters).await;
            let mut subscription = self.slopd_result(result).await?;
            watch = self
                .notifications
                .create(scope_name.clone(), configuration, duration)
                .map_err(invalid_argument)?;
            let weak = Arc::downgrade(&watch);
            let socket = self.socket.clone();
            let watched_events = events;
            let watch_scope_name = scope_name;
            watch.start(tokio::spawn(async move {
                let _client = client;
                let mut cache = EventContextCache::default();
                let expired = tokio::time::sleep(Duration::from_secs(duration));
                tokio::pin!(expired);
                let reason = loop {
                    tokio::select! {
                        _ = &mut expired => break "expired",
                        item = subscription.next() => match item {
                            Ok(Some(libslopctl::SubscriptionItem::Record(record))) => {
                                cache.observe(&record);
                                if let Some(kind) = event_kind(&record)
                                    && watched_events.iter().any(|wanted| wanted == kind)
                                {
                                    let Some(watch) = weak.upgrade() else { return; };
                                    let event = enrich_record(&socket, &mut cache, kind, &record).await;
                                    if let Some(ref scope) = watch_scope_name
                                        && !event_matches_scope(&event, scope)
                                    {
                                        continue;
                                    }
                                    watch.push(event);
                                }
                            }
                            Ok(Some(libslopctl::SubscriptionItem::Subscribed)) => {}
                            _ => break "event_stream_closed",
                        }
                    }
                };
                if let Some(watch) = weak.upgrade() { watch.close(reason); }
            }));
        }
        let mut result = ok_json(watch.state.borrow().clone())?;
        result
            .content
            .push(rmcp::model::ContentBlock::resource_link(watch.resource()));
        Ok(result)
    }

    async fn overview(
        &self,
        arguments: Option<&Map<String, Value>>,
        client: u64,
    ) -> Result<CallToolResult, McpError> {
        let pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        let active_scope = self.resolve_scope(arguments)?;
        let context_before = overview_context_limit(arguments, "context_before")?;
        let context_after = overview_context_limit(arguments, "context_after")?;
        let detail = optional_bool(arguments, "detail")?
            .unwrap_or(pane_id.is_some() || context_before > 0 || context_after > 0);
        let filters = pane_filters(arguments)?;
        let every_pane = pane_id.is_none() && filters.is_empty();
        let mut client_connection = connect(&self.socket).await?;
        let result = client_connection.ps().await;
        let panes = self.slopd_result(result).await?;
        self.agent_events.remember_panes(&panes);
        drop(client_connection);
        let panes = libslopctl::apply_filters(panes, &filters)
            .into_iter()
            .filter(|pane| {
                pane_id
                    .as_ref()
                    .is_none_or(|pane_id| &pane.pane_id == pane_id)
                    && active_scope
                        .as_deref()
                        .is_none_or(|scope| matches_scope(scope, &pane.tags))
            })
            .collect::<Vec<_>>();
        let state_counts = pane_state_counts(&panes);
        let max_pages = if pane_id.is_some() && (context_before > 0 || context_after > 0) {
            OVERVIEW_DEEP_MAX_PAGES
        } else {
            OVERVIEW_MAX_PAGES
        };
        // Each pane reads its transcript on its own connection, a few at a
        // time, so one long transcript does not hold up the rest.
        let permits = Arc::new(tokio::sync::Semaphore::new(OVERVIEW_PARALLEL_READS));
        let mut reads = JoinSet::new();
        for (index, pane) in panes.iter().enumerate() {
            let (socket, pane_id, permits) =
                (self.socket.clone(), pane.pane_id.clone(), permits.clone());
            reads.spawn(async move {
                let _permit = permits.acquire_owned().await;
                let loaded =
                    overview_records(&socket, &pane_id, max_pages, context_before, detail).await;
                (index, loaded)
            });
        }
        let mut loaded = panes
            .iter()
            .map(|_| OverviewLoaded::default())
            .collect::<Vec<_>>();
        while let Some(read) = reads.join_next().await {
            match read {
                Ok((index, read)) => loaded[index] = read,
                Err(error) => tracing::warn!(%error, "overview transcript read failed"),
            }
        }
        let mut briefs = Vec::with_capacity(panes.len());
        let mut overview = Vec::with_capacity(panes.len());
        for (pane, loaded) in panes.iter().zip(loaded) {
            let brief = overview_brief(pane, &loaded.records, loaded.reached_start);
            let mut record = if detail {
                let mut record = overview_pane(
                    pane,
                    &loaded.records,
                    context_before,
                    context_after,
                    loaded.error,
                );
                record["title"] = json!(brief.title);
                record["pane_title"] = json!(pane.pane_title);
                record["summary"] = json!(brief.summary);
                record
            } else {
                json!({
                    "pane_id": pane.pane_id,
                    "title": brief.title,
                    "state": pane.state,
                    "summary": brief.summary,
                })
            };
            add_provider_attributes(&mut record, pane);
            overview.push(record);
            briefs.push(brief);
        }
        let changes =
            self.overview_seen
                .compare((client, active_scope.clone()), &briefs, every_pane);
        for (record, changed) in overview.iter_mut().zip(changes.panes) {
            if !changed.is_empty() {
                record["changed"] = json!(changed);
            }
        }
        let mut result = json!({
            "count": overview.len(),
            "state_counts": state_counts,
            "panes": overview,
        });
        if let Some(scope) = active_scope {
            result["scope"] = json!(scope);
        }
        if changes.first {
            result["first_overview"] = json!(true);
        }
        if !changes.closed.is_empty() {
            result["closed_since_last"] = json!(changes.closed);
        }
        ok_json(result)
    }

    async fn ps(&self, arguments: Option<&Map<String, Value>>) -> Result<CallToolResult, McpError> {
        let filters = pane_filters(arguments)?;
        let active_scope = self.resolve_scope(arguments)?;
        let raw = optional_bool(arguments, "raw")?.unwrap_or(false);
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        let mut panes = libslopctl::apply_filters(panes, &filters);
        if let Some(ref scope) = active_scope {
            panes.retain(|pane| matches_scope(scope, &pane.tags));
        }
        let count = panes.len();
        let state_counts = pane_state_counts(&panes);
        let panes = if raw {
            serde_json::to_value(panes).unwrap_or_default()
        } else {
            Value::Array(panes.iter().map(compact_pane).collect())
        };
        let mut body = json!({ "count": count, "state_counts": state_counts, "panes": panes });
        if let Some(scope) = active_scope {
            body["scope"] = json!(scope);
        }
        ok_json(body)
    }

    async fn fork(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let source_pane_id = self.required_pane_id(arguments, "pane_id").await?;
        let active_scope = self.resolve_scope(arguments)?;
        if let Some(ref scope) = active_scope {
            self.ensure_pane_in_scope(scope, &source_pane_id, "fork")
                .await?;
        }
        let spawn = spawn_arguments(arguments)?;
        let mut client = connect(&self.socket).await?;
        let mut subscription = if spawn.no_wait {
            None
        } else {
            let result = client.subscribe(ready_event_filters()).await;
            Some(self.slopd_result(result).await?)
        };
        let result = client
            .fork_with_tags(
                source_pane_id,
                spawn.start_directory,
                spawn.env,
                spawn.extra_args,
                creation_tags_with_scope(arguments, self.tag_limits, active_scope.as_deref())?,
                provider_options(arguments),
            )
            .await;
        let (pane_id, session_id) = self.slopd_result(result).await?;
        if let Some(subscription) = subscription.as_mut()
            && let Err(message) = wait_pane_ready(subscription, &pane_id, spawn.ready_timeout).await
        {
            return tool_json_error(json!({
                "pane_id": pane_id,
                "session_id": session_id,
                "ready": false,
                "error": message,
            }));
        }
        ok_json(json!({
            "pane_id": pane_id,
            "session_id": session_id,
            "ready": !spawn.no_wait,
        }))
    }

    async fn kill(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let pane_id = self.required_pane_id(arguments, "pane_id").await?;
        if let Some(scope) = self.resolve_scope(arguments)? {
            self.ensure_pane_in_scope(&scope, &pane_id, "close").await?;
        }
        let mut client = connect(&self.socket).await?;
        let result = client
            .kill_with_options(pane_id, provider_options(arguments))
            .await;
        let pane_id = self.slopd_result(result).await?;
        ok_json(json!({ "pane_id": pane_id }))
    }

    async fn close_agent(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let pane_id = self.required_pane_id(arguments, "pane_id").await?;
        if let Some(scope) = self.resolve_scope(arguments)? {
            self.ensure_pane_in_scope(&scope, &pane_id, "kill").await?;
        }
        let mut client = connect(&self.socket).await?;
        let result = client
            .kill_with_options(pane_id, provider_options(arguments))
            .await;
        let pane_id = self.slopd_result(result).await?;
        ok_json(json!({ "pane_id": pane_id, "closed": true }))
    }

    /// One recoverable conversation per entry, newest closed first. A
    /// conversation that is open again in a live pane, or that slopd cannot
    /// resume, is left out.
    async fn list_closed_agents(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(
            arguments,
            "list_closed_agents",
            &["query", "limit", "scope"],
        )?;
        let active_scope = self.resolve_scope(arguments)?;
        let query = optional_text(arguments, "query")?.unwrap_or_default();
        let terms = query
            .split_whitespace()
            .map(str::to_lowercase)
            .collect::<Vec<_>>();
        let limit = optional_u64(arguments, "limit")?.unwrap_or(CLOSED_AGENT_DEFAULT_LIMIT);
        if !(1..=CLOSED_AGENT_MAX_LIMIT).contains(&limit) {
            return Err(invalid_argument(format!(
                "limit must be between 1 and {CLOSED_AGENT_MAX_LIMIT}"
            )));
        }
        let limit = limit as usize;
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let live_sessions = self
            .slopd_result(result)
            .await?
            .into_iter()
            .filter_map(|pane| pane.session_id)
            .collect::<std::collections::HashSet<_>>();
        let filter = libslop::GraveyardFilter {
            unrevived_only: true,
            ..Default::default()
        };
        let mut seen = std::collections::HashSet::new();
        let mut agents = Vec::new();
        let mut more = false;
        let mut cursor = None;
        'pages: for page in 0..CLOSED_AGENT_MAX_PAGES {
            let result = client
                .graveyard_page(None, CLOSED_AGENT_PAGE_LIMIT, filter.clone(), cursor.take())
                .await;
            let (entries, next_cursor) = self.slopd_result(result).await?;
            for entry in entries {
                let Some(session_id) = entry.pane.session_id.clone() else {
                    continue;
                };
                // The newest grave of a conversation stands for it, even when
                // it does not match the query.
                if live_sessions.contains(&session_id) || !seen.insert(session_id) {
                    continue;
                }
                if let Some(ref scope) = active_scope
                    && !self.grave_matches_scope(&entry, scope)
                {
                    continue;
                }
                if !closed_agent_matches(&entry, &terms) {
                    continue;
                }
                if agents.len() == limit {
                    more = true;
                    break 'pages;
                }
                agents.push(entry);
            }
            match next_cursor {
                Some(next_cursor) if page + 1 < CLOSED_AGENT_MAX_PAGES => {
                    cursor = Some(next_cursor);
                }
                Some(_) => more = true,
                None => break,
            }
        }
        let now = unix_ms() / 1000;
        let mut body = json!({
            "count": agents.len(),
            "agents": agents.iter().map(|entry| closed_agent(entry, now)).collect::<Vec<_>>(),
            "more": more,
        });
        if let Some(scope) = active_scope {
            body["scope"] = json!(scope);
        }
        ok_json(body)
    }

    /// Reopen a closed agent's conversation in a new pane through the daemon's
    /// graveyard revive, and wait until it can take a prompt. A conversation
    /// that is already open is returned as it is, so a repeated call never
    /// opens a second agent on it.
    async fn recover_agent(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(
            arguments,
            "recover_agent",
            &[
                "grave_id",
                "pane_id",
                "provider_options",
                "tag",
                "tags",
                "scope",
            ],
        )?;
        let active_scope = self.resolve_scope(arguments)?;
        let tags = creation_tags_with_scope(arguments, self.tag_limits, active_scope.as_deref())?;
        let grave_id = optional_text(arguments, "grave_id")?;
        let pane_id = optional_text(arguments, "pane_id")?;
        if let Some(pane_id) = &pane_id
            && !valid_pane_id(pane_id)
        {
            return Err(actionable_invalid_params(
                "invalid_pane_id",
                format!(
                    "Invalid pane_id {pane_id:?}. Expected \"%<digits>\" (such as \"%170\") or \"<provider>:<id>\" (such as \"vm:worker-1\"). Copy grave_id or pane_id unchanged from list_closed_agents."
                ),
                Some("list_closed_agents"),
                Vec::new(),
            ));
        }
        if grave_id.is_none() && pane_id.is_none() {
            return Err(actionable_invalid_params(
                "missing_closed_agent",
                "recover_agent needs the grave_id or pane_id of a closed agent; call list_closed_agents to find it".into(),
                Some("list_closed_agents"),
                Vec::new(),
            ));
        }
        let _guard = self.spawn_lock.lock().await;
        let mut client = connect(&self.socket).await?;
        let graves = self.all_graves(&mut client).await?;
        let target = select_closed_agent(&graves, grave_id.as_deref(), pane_id.as_deref())?;
        if let Some(ref scope) = active_scope
            && !self.grave_matches_scope(target, scope)
        {
            return Err(actionable_invalid_params(
                "out_of_scope",
                format!(
                    "Refused to recover closed agent {} ({}): it is outside scope {scope:?}. Pass scope=\"*\" for an explicit unscoped call.",
                    target.pane.pane_id,
                    target.pane.pane_title.as_deref().unwrap_or("untitled")
                ),
                Some("list_scopes"),
                Vec::new(),
            ));
        }
        let Some(session_id) = target.pane.session_id.as_deref() else {
            return Err(internal_failure(format!(
                "the agent closed in pane {} cannot be recovered: slopd recorded no conversation it can resume",
                target.pane.pane_id
            )));
        };
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        if let Some(live) = panes
            .iter()
            .find(|pane| pane.session_id.as_deref() == Some(session_id))
        {
            let mut live = live.clone();
            if arguments.is_some_and(|args| args.contains_key("tag") || args.contains_key("tags")) {
                for tag in &tags {
                    if !live.tags.contains(tag) {
                        let result = client.tag(live.pane_id.clone(), tag.clone()).await;
                        self.slopd_result(result).await?;
                        live.tags.push(tag.clone());
                    }
                }
            }
            let ready = live.state != libslop::PaneState::BootingUp;
            return ok_json(recovered_agent(target, &live, true, ready));
        }
        // An older grave of this conversation may already be marked revived;
        // its newest unrevived grave is the one the daemon can resume.
        let grave = graves
            .iter()
            .find(|grave| {
                grave.revived_at.is_none() && grave.pane.session_id.as_deref() == Some(session_id)
            })
            .ok_or_else(|| {
                internal_failure(format!(
                    "the agent closed in pane {} was already recovered once and that pane is gone without a newer record; it cannot be recovered again",
                    target.pane.pane_id
                ))
            })?;
        let result = client.subscribe(ready_event_filters()).await;
        let mut subscription = self.slopd_result(result).await?;
        let result = client
            .revive_with_tags(
                Some(grave.grave_id.clone()),
                None,
                Vec::new(),
                tags,
                provider_options(arguments),
            )
            .await;
        let (new_pane_id, _) = self.slopd_result(result).await?;
        let waited =
            wait_pane_ready(&mut subscription, &new_pane_id, RECOVER_READY_TIMEOUT_SECS).await;
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        let Some(live) = panes.iter().find(|pane| pane.pane_id == new_pane_id) else {
            let reason = waited
                .err()
                .unwrap_or_else(|| "it is no longer running".into());
            return Err(internal_failure(format!(
                "reopened the agent closed in pane {} as pane {new_pane_id}, but it closed again: {reason}",
                grave.pane.pane_id
            )));
        };
        ok_json(recovered_agent(grave, live, false, waited.is_ok()))
    }

    /// Every retained graveyard record, newest first, read in bounded pages.
    async fn all_graves(
        &self,
        client: &mut libslopctl::Client<
            tokio::net::unix::OwnedReadHalf,
            tokio::net::unix::OwnedWriteHalf,
        >,
    ) -> Result<Vec<libslop::GraveEntry>, McpError> {
        let mut graves = Vec::new();
        let mut cursor = None;
        for _ in 0..CLOSED_AGENT_MAX_PAGES {
            let result = client
                .graveyard_page(
                    None,
                    CLOSED_AGENT_PAGE_LIMIT,
                    libslop::GraveyardFilter::default(),
                    cursor.take(),
                )
                .await;
            let (entries, next_cursor) = self.slopd_result(result).await?;
            graves.extend(entries);
            match next_cursor {
                Some(next_cursor) => cursor = Some(next_cursor),
                None => break,
            }
        }
        Ok(graves)
    }

    async fn transcript(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let pane_id = self.required_pane_id(arguments, "pane_id").await?;
        let advanced = optional_bool(arguments, "advanced")?.unwrap_or(false);
        if !advanced
            && arguments
                .is_some_and(|values| values.contains_key("before") || values.contains_key("raw"))
        {
            return Err(invalid_argument(
                "read_transcript only accepts pane_id and limit by default; pass advanced=true for cursors and raw records",
            ));
        }
        let limit = optional_u64(arguments, "limit")?.unwrap_or(if advanced { 50 } else { 20 });
        let mut client = connect(&self.socket).await?;
        let result = if advanced {
            client
                .read_transcript(
                    pane_id,
                    optional_u64(arguments, "before")?,
                    limit.clamp(1, 500),
                )
                .await
        } else {
            client.read_transcript(pane_id, None, 500).await
        };
        let records = self.slopd_result(result).await?;
        let records = if advanced {
            if optional_bool(arguments, "raw")?.unwrap_or(true) {
                serde_json::to_value(records).unwrap_or_default()
            } else {
                Value::Array(records.iter().map(compact_record).collect())
            }
        } else {
            let mut records = records.iter().filter_map(simple_record).collect::<Vec<_>>();
            let keep = limit.clamp(1, 100) as usize;
            if records.len() > keep {
                records.drain(..records.len() - keep);
            }
            Value::Array(records)
        };
        let count = records.as_array().map_or(0, Vec::len);
        ok_json(json!({ "count": count, "records": records }))
    }

    async fn ask_agent(
        &self,
        arguments: Option<&Map<String, Value>>,
        supports_tasks: bool,
    ) -> Result<CallToolResponse, McpError> {
        reject_unknown_arguments(
            arguments,
            "ask_or_tell_agent",
            &[
                "pane_id",
                "tag",
                "backend",
                "account",
                "model",
                "effort",
                "prompt",
                "interrupt",
                "new_agent",
                "provider_options",
                "tags",
                "scope",
            ],
        )?;
        let target = if optional_bool(arguments, "new_agent")?.unwrap_or(false) {
            AgentTarget::New
        } else {
            AgentTarget::Automatic
        };
        self.agent_request(arguments, target, false, supports_tasks)
            .await
    }

    async fn start_new_agent(
        &self,
        arguments: Option<&Map<String, Value>>,
        supports_tasks: bool,
    ) -> Result<CallToolResponse, McpError> {
        if arguments.is_some_and(|arguments| {
            arguments.contains_key("pane_id") || arguments.contains_key("new_agent")
        }) {
            return Err(invalid_argument(
                "start_new_agent does not accept pane_id or new_agent; it always creates exactly one new agent",
            ));
        }
        reject_unknown_arguments(
            arguments,
            "start_new_agent",
            &[
                "tag",
                "backend",
                "account",
                "model",
                "effort",
                "prompt",
                "parallel",
                "provider_options",
                "tags",
                "scope",
            ],
        )?;
        let block_on_pending = !optional_bool(arguments, "parallel")?.unwrap_or(false);
        self.agent_request(
            arguments,
            AgentTarget::New,
            block_on_pending,
            supports_tasks,
        )
        .await
    }

    async fn fork_agent(
        &self,
        arguments: Option<&Map<String, Value>>,
        supports_tasks: bool,
    ) -> Result<CallToolResponse, McpError> {
        reject_unknown_arguments(
            arguments,
            "fork_agent",
            &[
                "pane_id",
                "prompt",
                "provider_options",
                "tag",
                "tags",
                "scope",
            ],
        )?;
        self.required_pane_id(arguments, "pane_id").await?;
        self.agent_request(arguments, AgentTarget::Fork, false, supports_tasks)
            .await
    }

    async fn message_existing_agent(
        &self,
        arguments: Option<&Map<String, Value>>,
        supports_tasks: bool,
    ) -> Result<CallToolResponse, McpError> {
        if arguments.is_some_and(|arguments| arguments.contains_key("new_agent")) {
            return Err(invalid_argument(
                "message_existing_agent does not accept new_agent; it never creates an agent",
            ));
        }
        // Let agent_request emit its specific guidance for model/effort before generic unknown-arg rejection.
        reject_unknown_arguments(
            arguments,
            "message_existing_agent",
            &[
                "pane_id",
                "tag",
                "backend",
                "account",
                "prompt",
                "interrupt",
                "model",
                "effort",
                "provider_options",
                "scope",
            ],
        )?;
        self.agent_request(arguments, AgentTarget::Existing, false, supports_tasks)
            .await
    }

    async fn agent_request(
        &self,
        arguments: Option<&Map<String, Value>>,
        target: AgentTarget,
        block_on_pending: bool,
        supports_tasks: bool,
    ) -> Result<CallToolResponse, McpError> {
        let prompt = required_string(arguments, "prompt")?;
        if prompt.trim().is_empty() {
            return tool_error("prompt must not be empty").map(CallToolResponse::Complete);
        }
        let interrupt = optional_bool(arguments, "interrupt")?.unwrap_or(false);
        let explicit_pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        let active_scope = self.resolve_scope(arguments)?;
        if let Some(ref scope) = active_scope
            && let Some(ref pane_id) = explicit_pane_id
        {
            self.ensure_pane_in_scope(scope, pane_id, "message or fork")
                .await?;
        }
        pane_filters(arguments)?;
        if matches!(target, AgentTarget::New) && explicit_pane_id.is_some() {
            return Err(invalid_argument(
                "a new-agent request cannot include pane_id; omit pane_id to create exactly one new agent",
            ));
        }
        // A running agent's model and effort cannot be changed safely: Claude's
        // `/model` and `/effort` also rewrite the account's default for every
        // new session, and Codex has no argument form. Fail rather than ignore.
        let model = agent_model(arguments)?;
        let effort = agent_effort(arguments)?;
        if (model.is_some() || effort.is_some()) && !matches!(target, AgentTarget::New) {
            return Err(invalid_argument(
                "model and effort apply only when a new agent is created (start_new_agent, or ask_or_tell_agent with new_agent=true); an existing agent keeps the model and effort it started with, so no message was sent",
            ));
        }
        if effort.is_some() {
            // Reject an effort the backend would ignore before accepting work.
            self.launch_args(arguments).await?;
        }
        if matches!(target, AgentTarget::New) {
            self.validate_provider_account_backend(arguments).await?;
        }
        if arguments.is_some_and(|args| args.contains_key("tags"))
            && !matches!(target, AgentTarget::New | AgentTarget::Fork)
        {
            return Err(invalid_argument(
                "tags apply to creation; use new_agent=true or add_tag for an existing pane",
            ));
        }
        let tags = if matches!(target, AgentTarget::Existing) {
            let mut tags = creation_tags(arguments, self.tag_limits)?;
            if let Some(scope) = active_scope.as_deref() {
                tags.push(scope_tag(scope));
            }
            tags.sort();
            tags.dedup();
            tags
        } else {
            creation_tags_with_scope(arguments, self.tag_limits, active_scope.as_deref())?
        };
        let selector_key = agent_selector_key(
            arguments,
            explicit_pane_id.as_deref(),
            active_scope.as_deref(),
        );
        let mut dedupe_key = format!(
            "{selector_key}\ntarget={}\ninterrupt={interrupt}\nmodel={model:?}\neffort={effort:?}\nprompt={prompt}",
            target.key()
        );
        if !optional_string_array(arguments, "tags")?.is_empty() {
            dedupe_key.push_str(&format!("\ntags={tags:?}"));
        }
        if let Some(options) = provider_options(arguments) {
            dedupe_key.push_str(&format!(
                "\nprovider_options={:016x}",
                text_hash(&options.to_string())
            ));
        }
        let mut candidate = self
            .mailbox
            .entry(prompt.clone(), selector_key.clone(), dedupe_key);
        candidate.tags = tags;
        let candidate = Arc::new(candidate);
        if !matches!(target, AgentTarget::Fork | AgentTarget::New)
            && let Some(pane_id) = explicit_pane_id.as_ref()
        {
            candidate.set_pane_id(pane_id.clone());
        }
        let candidate_id = candidate.request_id.clone();
        let (entry, request_reused) = match self.mailbox.insert(candidate, block_on_pending) {
            MailboxInsert::Accepted(entry, request_reused) => (entry, request_reused),
            MailboxInsert::Blocked(entry) => {
                let pane_id = entry.pane_id();
                let target = pane_id.as_deref().unwrap_or("the current agent");
                let message = format!(
                    "Agent {target} already has pending work. Message it with message_existing_agent, or pass parallel=true to start another agent alongside it."
                );
                return tool_json_error(json!({
                    "message": message,
                    "status": "blocked_pending_agent",
                    "pane_id": pane_id,
                    "request_id": entry.request_id,
                }))
                .map(CallToolResponse::Complete);
            }
        };
        debug_assert_eq!(request_reused, entry.request_id != candidate_id);

        if !request_reused {
            let handler = self.for_connection();
            let arguments = arguments.cloned();
            let worker_entry = Arc::clone(&entry);
            let worker_scope = active_scope.clone();
            tokio::spawn(async move {
                if let Err(error) = handler
                    .start_agent_request(
                        arguments.as_ref(),
                        explicit_pane_id,
                        target,
                        &selector_key,
                        Arc::clone(&worker_entry),
                        interrupt,
                        worker_scope.as_deref(),
                    )
                    .await
                {
                    worker_entry.finish(MailboxState::Failed(error.message.into_owned()));
                }
            });
        }

        if supports_tasks {
            Ok(CallToolResponse::Task(CreateTaskResult::new(
                entry.mcp_task(),
            )))
        } else {
            entry
                .tool_result(request_reused)
                .map(CallToolResponse::Complete)
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_agent_request(
        &self,
        arguments: Option<&Map<String, Value>>,
        explicit_pane_id: Option<String>,
        target: AgentTarget,
        selector_key: &str,
        entry: Arc<MailboxEntry>,
        interrupt: bool,
        active_scope: Option<&str>,
    ) -> Result<(), McpError> {
        let (pane_id, created) = self
            .resolve_agent_pane(
                arguments,
                explicit_pane_id,
                target,
                selector_key,
                &entry,
                active_scope,
            )
            .await?;
        entry.set_pane_id(pane_id.clone());
        let mut client = connect(&self.socket).await?;
        let after_cursor = client
            .read_transcript(pane_id.clone(), None, 20)
            .await
            .unwrap_or_default()
            .iter()
            .filter_map(|record| record.cursor)
            .max();
        let result = client
            .send_prompt_with_options(
                pane_id.clone(),
                entry.prompt.clone(),
                60,
                interrupt,
                if created {
                    None
                } else {
                    provider_options(arguments)
                },
            )
            .await;
        self.slopd_result(result).await?;
        entry.set_delivered(after_cursor);
        tokio::spawn(watch_request(
            self.socket.clone(),
            entry,
            pane_id,
            after_cursor,
        ));
        Ok(())
    }

    /// Restore the request mailbox saved by an earlier slopd-mcp and resume
    /// watching every delivered request that was still pending, so a restart
    /// does not strand work that finishes while the server is down.
    pub(crate) fn with_request_store(self, path: PathBuf) -> std::io::Result<Self> {
        let (store, requests) = RequestStore::open(path)?;
        self.mailbox.persist(store, requests);
        for entry in self.mailbox.recent(None, MAILBOX_LIMIT) {
            if !matches!(entry.state(), MailboxState::Pending) {
                continue;
            }
            match (entry.pane_id(), entry.delivery()) {
                (Some(pane_id), Some(delivery)) => {
                    tokio::spawn(watch_request(
                        self.socket.clone(),
                        entry,
                        pane_id,
                        delivery.after_cursor,
                    ));
                }
                (pane_id, _) => {
                    let target = pane_id.map_or_else(
                        || "an agent".to_string(),
                        |pane_id| format!("pane {pane_id}"),
                    );
                    entry.finish(MailboxState::Failed(format!(
                        "slopd-mcp restarted before it confirmed this prompt reached {target}; check get_work_overview before sending it again"
                    )));
                }
            }
        }
        Ok(self)
    }

    async fn resolve_agent_pane(
        &self,
        arguments: Option<&Map<String, Value>>,
        explicit_pane_id: Option<String>,
        target: AgentTarget,
        selector_key: &str,
        entry: &MailboxEntry,
        active_scope: Option<&str>,
    ) -> Result<(String, bool), McpError> {
        if matches!(target, AgentTarget::Fork) {
            let source = explicit_pane_id
                .ok_or_else(|| invalid_argument("fork_agent requires the source pane_id"))?;
            let _guard = self.spawn_lock.lock().await;
            return self
                .fork_agent_pane(
                    source,
                    entry,
                    creation_tags_with_scope(arguments, self.tag_limits, active_scope)?,
                    provider_options(arguments),
                )
                .await
                .map(|id| (id, true));
        }
        if let Some(pane_id) = explicit_pane_id {
            return Ok((pane_id, false));
        }
        if matches!(target, AgentTarget::New) {
            let _guard = self.spawn_lock.lock().await;
            return self
                .create_agent_pane(
                    arguments,
                    Some(entry),
                    provider_options(arguments),
                    active_scope,
                )
                .await
                .map(|id| (id, true));
        }
        let existing = if matches!(target, AgentTarget::Existing) {
            self.find_existing_agent_pane(arguments, active_scope)
                .await?
        } else {
            self.find_agent_pane(arguments, active_scope).await?
        };
        if let Some(pane_id) = existing {
            return Ok((pane_id, false));
        }
        if matches!(target, AgentTarget::Existing) {
            if let Some(previous) = self
                .mailbox
                .previous_for_selector(selector_key, &entry.request_id)
            {
                let target = previous.pane_id().map_or_else(
                    || "the previous agent".to_string(),
                    |pane_id| {
                        entry.set_pane_id(pane_id.clone());
                        format!("pane {pane_id}")
                    },
                );
                return Err(internal_failure(format!(
                    "{target} is no longer running, so no message was sent and no new agent was created"
                )));
            }
            let scope_hint = active_scope
                .map(|s| format!(" in scope {s:?}"))
                .unwrap_or_default();
            return Err(internal_failure(format!(
                "no existing agent matched{scope_hint}, so no message was sent and no new agent was created; use get_work_overview to identify an existing pane"
            )));
        }
        let _guard = self.spawn_lock.lock().await;
        if let Some(pane_id) = self.find_agent_pane(arguments, active_scope).await? {
            return Ok((pane_id, false));
        }
        if let Some(previous) = self
            .mailbox
            .previous_for_selector(selector_key, &entry.request_id)
        {
            let target = previous.pane_id().map_or_else(
                || "the previous agent".to_string(),
                |pane_id| {
                    entry.set_pane_id(pane_id.clone());
                    format!("pane {pane_id}")
                },
            );
            return Err(internal_failure(format!(
                "{target} is no longer running, so no follow-up was sent and no new pane was created; set new_agent=true only when the user explicitly asks for a new agent"
            )));
        }
        self.create_agent_pane(
            arguments,
            Some(entry),
            provider_options(arguments),
            active_scope,
        )
        .await
        .map(|id| (id, true))
    }

    async fn resolve_send_pane(
        &self,
        arguments: Option<&Map<String, Value>>,
        active_scope: Option<&str>,
    ) -> Result<String, McpError> {
        if let Some(pane_id) = self.find_agent_pane(arguments, active_scope).await? {
            return Ok(pane_id);
        }
        let _guard = self.spawn_lock.lock().await;
        if let Some(pane_id) = self.find_agent_pane(arguments, active_scope).await? {
            return Ok(pane_id);
        }
        self.create_agent_pane(arguments, None, None, active_scope)
            .await
    }

    async fn find_agent_pane(
        &self,
        arguments: Option<&Map<String, Value>>,
        active_scope: Option<&str>,
    ) -> Result<Option<String>, McpError> {
        let filters = pane_filters(arguments)?;
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let mut panes = libslopctl::apply_filters(self.slopd_result(result).await?, &filters);
        if let Some(scope) = active_scope {
            panes.retain(|pane| matches_scope(scope, &pane.tags));
        }
        Ok(preferred_mcp_pane_id(
            panes,
            &self.mailbox.recent_pane_ids(),
        ))
    }

    async fn find_existing_agent_pane(
        &self,
        arguments: Option<&Map<String, Value>>,
        active_scope: Option<&str>,
    ) -> Result<Option<String>, McpError> {
        let filters = pane_filters(arguments)?;
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let mut panes = libslopctl::apply_filters(self.slopd_result(result).await?, &filters);
        if let Some(scope) = active_scope {
            panes.retain(|pane| matches_scope(scope, &pane.tags));
        }
        Ok(preferred_existing_pane_id(
            panes,
            &self.mailbox.recent_pane_ids(),
        ))
    }

    /// Launch flags for a new agent's `model` and `effort`, in the form its
    /// backend's CLI takes them.
    async fn launch_args(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<Vec<String>, McpError> {
        let mut args = Vec::new();
        if let Some(model) = agent_model(arguments)? {
            args.extend(["--model".to_string(), model]);
        }
        if let Some(effort) = agent_effort(arguments)? {
            let backend = self.launch_backend(arguments).await?;
            args.extend(effort_args(backend, &effort).map_err(invalid_argument)?);
        }
        Ok(args)
    }

    /// Reject contradictory `account` + `backend` pairs on provider-backed accounts
    /// (for example `account="vm"` with `backend="agy"`) up front before queueing work.
    async fn validate_provider_account_backend(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<(), McpError> {
        let Some(account_name) = optional_string(arguments, "account") else {
            return Ok(());
        };
        let Some(backend_name) = optional_string(arguments, "backend") else {
            return Ok(());
        };
        let requested_backend = parse_backend(&backend_name).map_err(invalid_argument)?;
        let mut client = connect(&self.socket).await?;
        let result = client.accounts().await;
        let accounts = self.slopd_result(result).await?;
        check_provider_account_backend(&accounts, &account_name, requested_backend)
            .map_err(invalid_argument)
    }

    /// The backend a new pane will run: the explicit backend, else the named
    /// account's, else the default account's (as the daemon resolves `run`).
    async fn launch_backend(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<libslop::Backend, McpError> {
        if let Some(name) = optional_string(arguments, "backend") {
            return parse_backend(&name).map_err(invalid_argument);
        }
        let account = optional_string(arguments, "account");
        let mut client = connect(&self.socket).await?;
        let result = client.accounts().await;
        let accounts = self.slopd_result(result).await?;
        let found = match &account {
            Some(name) => accounts.iter().find(|info| &info.name == name),
            None => accounts
                .iter()
                .find(|info| info.is_default)
                .or_else(|| accounts.iter().find(|info| info.name == "default")),
        };
        found.map(|info| info.backend).ok_or_else(|| {
            invalid_argument(match account {
                Some(name) => format!("unknown account {name:?}"),
                None => "slopd has no default account".to_string(),
            })
        })
    }

    async fn create_agent_pane(
        &self,
        arguments: Option<&Map<String, Value>>,
        entry: Option<&MailboxEntry>,
        options: Option<Value>,
        active_scope: Option<&str>,
    ) -> Result<String, McpError> {
        let mut account = optional_string(arguments, "account");
        let backend = match optional_string(arguments, "backend") {
            Some(name) => Some(parse_backend(&name).map_err(invalid_argument)?),
            None => None,
        };
        let tags = creation_tags_with_scope(arguments, self.tag_limits, active_scope)?;
        let extra_args = self.launch_args(arguments).await?;
        let mut client = connect(&self.socket).await?;
        if account.is_none()
            && let Some(backend) = backend
        {
            let result = client.accounts().await;
            account = account_for_backend(&self.slopd_result(result).await?, backend);
        }
        let result = client.subscribe(ready_event_filters()).await;
        let mut subscription = self.slopd_result(result).await?;
        let result = client
            .run_with_tags(
                None,
                extra_args,
                None,
                Vec::new(),
                account,
                backend,
                tags,
                options,
            )
            .await;
        let pane_id = self.slopd_result(result).await?;
        if let Some(entry) = entry {
            entry.set_pane_id(pane_id.clone());
        }
        if let Err(message) = wait_pane_ready(&mut subscription, &pane_id, 30).await {
            let _ = client.kill(pane_id.clone()).await;
            return Err(internal_failure(format!(
                "created pane {pane_id} but it did not become ready: {message}"
            )));
        }
        Ok(pane_id)
    }

    /// Fork `source` into a new MCP-owned pane that resumes a copy of its
    /// conversation, and wait until the fork can take a prompt. The source
    /// pane is left as it was.
    async fn fork_agent_pane(
        &self,
        source: String,
        entry: &MailboxEntry,
        tags: Vec<String>,
        options: Option<Value>,
    ) -> Result<String, McpError> {
        let mut client = connect(&self.socket).await?;
        let result = client.subscribe(ready_event_filters()).await;
        let mut subscription = self.slopd_result(result).await?;
        let result = client
            .fork_with_tags(source.clone(), None, Vec::new(), Vec::new(), tags, options)
            .await;
        let (pane_id, _session_id) = self.slopd_result(result).await?;
        entry.set_pane_id(pane_id.clone());
        if let Err(message) = wait_pane_ready(&mut subscription, &pane_id, 30).await {
            let _ = client.kill(pane_id.clone()).await;
            return Err(internal_failure(format!(
                "forked {source} into pane {pane_id} but it did not become ready: {message}"
            )));
        }
        Ok(pane_id)
    }

    async fn get_agent_result(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(
            arguments,
            "get_agent_result",
            &["request_id", "pane_id", "scope"],
        )?;
        let request_id = optional_string(arguments, "request_id");
        let pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        let active_scope = self.resolve_scope(arguments)?;

        let entry = if let Some(request_id) = request_id {
            Some(self.mailbox.get(&request_id).ok_or_else(|| {
                invalid_argument(format!(
                    "unknown agent request_id {request_id:?}; omit request_id to get the latest agent result"
                ))
            })?)
        } else if let Some(ref scope) = active_scope {
            let live_panes = self.live_pane_map().await?;
            self.mailbox
                .recent(pane_id.as_deref(), MAILBOX_LIMIT)
                .into_iter()
                .find(|entry| self.entry_matches_scope(entry, &live_panes, scope))
        } else {
            self.mailbox
                .recent(pane_id.as_deref(), 1)
                .into_iter()
                .next()
        };
        let Some(entry) = entry else {
            return ok_json(json!({ "status": "not_found" }));
        };
        entry.tool_result(false)
    }

    /// The complete final reply of a request or of a pane's latest turn,
    /// paged by character offset so a long write-up can be read in parts.
    async fn read_agent_reply(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let request_id = optional_string(arguments, "request_id");
        let pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        let offset = optional_u64(arguments, "offset")?.unwrap_or(0) as usize;
        let max_chars = optional_u64(arguments, "max_chars")?
            .unwrap_or(READ_REPLY_DEFAULT_CHARS)
            .clamp(1, READ_REPLY_MAX_CHARS) as usize;

        let (pane_id, status, text, error) = if let Some(request_id) = request_id.as_deref() {
            let entry = self.mailbox.get(request_id).ok_or_else(|| {
                invalid_argument(format!(
                    "unknown agent request_id {request_id:?}; pass pane_id to read that agent's latest reply"
                ))
            })?;
            match entry.state() {
                MailboxState::Completed(reply) => (entry.pane_id(), "completed", Some(reply), None),
                MailboxState::Pending => (entry.pane_id(), "pending", None, None),
                MailboxState::Failed(error) => (entry.pane_id(), "failed", None, Some(error)),
                MailboxState::Cancelled => (entry.pane_id(), "cancelled", None, None),
            }
        } else {
            let pane_id = pane_id.ok_or_else(|| {
                invalid_argument("pass request_id or pane_id to choose whose reply to read")
            })?;
            let (status, text, error) = self.latest_pane_reply(&pane_id).await?;
            (Some(pane_id), status, text, error)
        };

        let total_chars = text.as_deref().map_or(0, |text| text.chars().count());
        let page = text.as_deref().map(|text| {
            text.chars()
                .skip(offset)
                .take(max_chars)
                .collect::<String>()
        });
        let end = offset.saturating_add(page.as_deref().map_or(0, |page| page.chars().count()));
        let next_offset = (end < total_chars).then_some(end);
        ok_json(json!({
            "request_id": request_id,
            "pane_id": pane_id,
            "status": status,
            "text": page,
            "offset": offset,
            "next_offset": next_offset,
            "total_chars": total_chars,
            "error": error,
        }))
    }

    /// The reply to a pane's latest prompt: status, text, and failure message.
    async fn latest_pane_reply(
        &self,
        pane_id: &str,
    ) -> Result<(&'static str, Option<String>, Option<String>), McpError> {
        let mut client = connect(&self.socket).await?;
        let result = client.ps().await;
        let panes = self.slopd_result(result).await?;
        let pane = panes
            .into_iter()
            .find(|pane| pane.pane_id == pane_id)
            .ok_or_else(|| invalid_argument(format!("pane {pane_id} no longer exists")))?;
        let latest_prompt = |records: &[libslop::Record]| {
            records.iter().rposition(|record| {
                prompt_record(record)
                    && transcript_text(&record.payload).is_some_and(|text| !internal_text(&text))
            })
        };
        let mut records = Vec::new();
        let mut before = None;
        for _ in 0..READ_REPLY_MAX_PAGES {
            let result = client
                .read_transcript(pane_id.to_string(), before, OVERVIEW_PAGE_LIMIT)
                .await;
            let mut older = self.slopd_result(result).await?;
            if older.is_empty() {
                break;
            }
            let next_before = older.first().and_then(|record| record.cursor);
            older.append(&mut records);
            records = older;
            if latest_prompt(&records).is_some() || next_before.is_none() || next_before == before {
                break;
            }
            before = next_before;
        }
        let snapshot = match latest_prompt(&records) {
            Some(index) => reply_snapshot_from(&records, index),
            None => reply_snapshot(&records),
        };
        if let Some(failure) = snapshot.failure.as_ref() {
            return Ok((
                "failed",
                snapshot.reply,
                Some(reply_failure_message(failure)),
            ));
        }
        let status = match snapshot.reply {
            None => "no_reply",
            Some(_) if snapshot.explicit_complete || pane.state == libslop::PaneState::Ready => {
                "completed"
            }
            Some(_) => "in_progress",
        };
        Ok((status, snapshot.reply, None))
    }

    async fn send(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let prompt = required_string(arguments, "prompt")?;
        if prompt.trim().is_empty() {
            return tool_error("prompt must not be empty");
        }
        let interrupt = optional_bool(arguments, "interrupt")?.unwrap_or(false);
        let timeout = optional_u64(arguments, "timeout")?
            .unwrap_or(60)
            .clamp(1, 300);
        let select = parse_select(optional_string(arguments, "select").as_deref())?;
        let pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        let active_scope = self.resolve_scope(arguments)?;
        if let Some(ref scope) = active_scope
            && let Some(ref pid) = pane_id
        {
            self.ensure_pane_in_scope(scope, pid, "send a prompt to")
                .await?;
        }
        let mut client = connect(&self.socket).await?;
        let pane_ids = if let Some(pane_id) = pane_id {
            let result = client
                .send_prompt_with_options(
                    pane_id,
                    prompt,
                    timeout,
                    interrupt,
                    provider_options(arguments),
                )
                .await;
            vec![self.slopd_result(result).await?]
        } else {
            match select {
                libslopctl::SelectMode::One => {
                    let pane_id = self
                        .resolve_send_pane(arguments, active_scope.as_deref())
                        .await?;
                    let result = client
                        .send_prompt_with_options(
                            pane_id,
                            prompt,
                            timeout,
                            interrupt,
                            provider_options(arguments),
                        )
                        .await;
                    vec![self.slopd_result(result).await?]
                }
                libslopctl::SelectMode::Any | libslopctl::SelectMode::All => {
                    let mut filters = pane_filters(arguments)?;
                    filters.push(("tag".into(), MCP_PANE_TAG.into()));
                    if let Some(ref scope) = active_scope {
                        filters.push(("tag".into(), scope_tag(scope)));
                    }
                    let result = client.ps().await;
                    let matches =
                        libslopctl::apply_filters(self.slopd_result(result).await?, &filters);
                    if matches.is_empty() {
                        let pane_id = self
                            .resolve_send_pane(arguments, active_scope.as_deref())
                            .await?;
                        let result = client
                            .send_prompt_with_options(
                                pane_id,
                                prompt,
                                timeout,
                                interrupt,
                                provider_options(arguments),
                            )
                            .await;
                        vec![self.slopd_result(result).await?]
                    } else {
                        let result = client
                            .send_filtered_with_options(
                                &filters,
                                &prompt,
                                &select,
                                timeout,
                                interrupt,
                                provider_options(arguments),
                            )
                            .await;
                        self.slopd_result(result).await?
                    }
                }
            }
        };
        ok_json(json!({ "pane_ids": pane_ids }))
    }

    async fn wait_for_reply(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let pane_id = self.required_pane_id(arguments, "pane_id").await?;
        let timeout = optional_u64(arguments, "timeout")?
            .unwrap_or(120)
            .clamp(1, 300);
        let mut client = connect(&self.socket).await?;
        let result = client.subscribe(reply_event_filters(&pane_id)).await;
        let mut subscription = self.slopd_result(result).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout);
        let mut retry_pending = false;

        loop {
            let result = client.read_transcript(pane_id.clone(), None, 500).await;
            let records = self.slopd_result(result).await?;
            let snapshot = reply_snapshot(&records);
            let result = client.ps().await;
            let panes = self.slopd_result(result).await?;
            let pane = panes
                .iter()
                .find(|pane| pane.pane_id == pane_id)
                .ok_or_else(|| invalid_argument(format!("pane {pane_id} no longer exists")))?;
            if let Some(failure) = snapshot.failure.as_ref() {
                if failure_retry_scheduled(failure) == Some(false) || !failure_retryable(failure) {
                    return tool_error(reply_failure_message(failure));
                }
                if failure_retry_scheduled(failure) == Some(true) {
                    retry_pending = true;
                }
            } else if let Some(reply) = snapshot.reply
                && !retry_pending
                && (snapshot.explicit_complete || pane.state == libslop::PaneState::Ready)
            {
                return ok_json(json!({ "pane_id": pane_id, "reply": reply }));
            }

            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return tool_error(format!(
                    "timed out after {timeout}s waiting for pane {pane_id} to finish; do not resend the prompt automatically"
                ));
            }
            match tokio::time::timeout(remaining, subscription.next()).await {
                Ok(Ok(Some(libslopctl::SubscriptionItem::Record(record))))
                    if record.source == "slopd" && record.event_type == "PaneDestroyed" =>
                {
                    return tool_error(format!("pane {pane_id} exited before replying"));
                }
                Ok(Ok(Some(libslopctl::SubscriptionItem::Record(record))))
                    if record.source == "hook" && record.event_type == "StopFailure" =>
                {
                    if failure_retry_scheduled(&record.payload) != Some(true) {
                        return tool_error(reply_failure_message(&record.payload));
                    }
                    retry_pending = true;
                }
                Ok(Ok(Some(libslopctl::SubscriptionItem::Record(record)))) => {
                    if event_starts_retry(&record) {
                        retry_pending = false;
                    }
                }
                Ok(Ok(Some(libslopctl::SubscriptionItem::Subscribed))) => {}
                Ok(Ok(None)) | Ok(Err(_)) => {
                    return Err(internal_failure("reply subscription closed"));
                }
                Err(_) => {
                    return tool_error(format!(
                        "timed out after {timeout}s waiting for pane {pane_id} to finish; do not resend the prompt automatically"
                    ));
                }
            }
        }
    }

    async fn interrupt_agent(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        reject_unknown_arguments(
            arguments,
            "interrupt_agent",
            &[
                "pane_id",
                "tag",
                "backend",
                "account",
                "provider_options",
                "scope",
            ],
        )?;
        let explicit_pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        let active_scope = self.resolve_scope(arguments)?;
        if let Some(ref scope) = active_scope
            && let Some(ref pane_id) = explicit_pane_id
        {
            self.ensure_pane_in_scope(scope, pane_id, "message or fork")
                .await?;
        }
        let active_scope = self.resolve_scope(arguments)?;
        pane_filters(arguments)?;
        let pane_id = match explicit_pane_id {
            Some(pane_id) => {
                if let Some(ref scope) = active_scope {
                    self.ensure_pane_in_scope(scope, &pane_id, "interrupt")
                        .await?;
                }
                pane_id
            }
            None => match self
                .find_existing_agent_pane(arguments, active_scope.as_deref())
                .await?
            {
                Some(pane_id) => pane_id,
                None => {
                    let scope_hint = active_scope
                        .as_deref()
                        .map(|s| format!(" in scope {s:?}"))
                        .unwrap_or_default();
                    return tool_error(format!(
                        "no existing agent matched{scope_hint}; use get_work_overview to identify an existing pane"
                    ));
                }
            },
        };
        let mut client = connect(&self.socket).await?;
        let result = client
            .interrupt_with_options(pane_id, provider_options(arguments))
            .await;
        let pane_id = self.slopd_result(result).await?;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            let result = client.ps().await;
            let panes = self.slopd_result(result).await?;
            let Some(pane) = panes.into_iter().find(|pane| pane.pane_id == pane_id) else {
                return tool_error(format!(
                    "pane {pane_id} is no longer running after interrupt"
                ));
            };
            let ready = pane.state == libslop::PaneState::Ready;
            if ready || tokio::time::Instant::now() >= deadline {
                return ok_json(json!({
                    "pane_id": pane_id,
                    "state": pane.state.as_str(),
                    "detailed_state": pane.detailed_state.as_str(),
                    "ready": ready,
                }));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn interrupt(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let pane_id = self.required_pane_id(arguments, "pane_id").await?;
        if let Some(scope) = self.resolve_scope(arguments)? {
            self.ensure_pane_in_scope(&scope, &pane_id, "interrupt")
                .await?;
        }
        let mut client = connect(&self.socket).await?;
        let result = client
            .interrupt_with_options(pane_id, provider_options(arguments))
            .await;
        let pane_id = self.slopd_result(result).await?;
        ok_json(json!({ "pane_id": pane_id }))
    }

    async fn listen(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let mut events = event_arguments(arguments)?;
        events.pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        let replay = optional_u64(arguments, "replay")?;
        let limit = optional_u64(arguments, "limit")?
            .unwrap_or(50)
            .clamp(1, 500) as usize;
        let where_parsed = libslopctl::parse_payload_predicates(events.where_preds.clone())
            .map_err(slopd_error)?;
        let (pane_id, session_id) = libslopctl::resolve_pane_id_or_session(
            events.pane_id.clone(),
            events.session_id.clone(),
        )
        .map_err(slopd_error)?;
        let mut client = connect(&self.socket).await?;
        let mut subscription = if let Some(last_n) = replay {
            if !where_parsed.is_empty() {
                return Err(invalid_argument("where is incompatible with replay"));
            }
            let pane_id = pane_id.ok_or_else(|| invalid_argument("replay requires pane_id"))?;
            let result = client.subscribe_transcript(pane_id, last_n).await;
            self.slopd_result(result).await?
        } else {
            let filters = libslopctl::build_listen_filters(
                events.hooks,
                events.events,
                events.transcripts,
                pane_id,
                session_id,
                where_parsed,
            );
            let result = client.subscribe(filters).await;
            self.slopd_result(result).await?
        };

        let deadline = (events.timeout != 0)
            .then(|| tokio::time::Instant::now() + Duration::from_secs(events.timeout));
        let mut records = Vec::new();
        let mut timed_out = false;
        while records.len() < limit {
            let next = async { subscription.next().await.map_err(slopd_error) };
            let item = if let Some(deadline) = deadline {
                match tokio::time::timeout_at(deadline, next).await {
                    Ok(result) => result?,
                    Err(_) => {
                        timed_out = true;
                        break;
                    }
                }
            } else {
                next.await?
            };
            match item {
                Some(libslopctl::SubscriptionItem::Record(record)) => records.push(record),
                Some(libslopctl::SubscriptionItem::Subscribed) => {}
                None => break,
            }
        }
        ok_json(json!({ "records": records, "timed_out": timed_out }))
    }

    async fn wait(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let mut events = event_arguments(arguments)?;
        events.pane_id = self.optional_pane_id(arguments, "pane_id").await?;
        let until =
            libslopctl::parse_payload_predicates(optional_string_array(arguments, "until")?)
                .map_err(slopd_error)?;
        let where_parsed = libslopctl::parse_payload_predicates(events.where_preds.clone())
            .map_err(slopd_error)?;
        let (pane_id, session_id) = libslopctl::resolve_pane_id_or_session(
            events.pane_id.clone(),
            events.session_id.clone(),
        )
        .map_err(slopd_error)?;
        let filters = libslopctl::build_listen_filters(
            events.hooks.clone(),
            events.events.clone(),
            expand_wait_transcripts(events.transcripts.clone()),
            pane_id.clone(),
            session_id.clone(),
            where_parsed.clone(),
        );
        let mut client = connect(&self.socket).await?;
        let result = client.subscribe(filters).await;
        let mut subscription = self.slopd_result(result).await?;

        if !optional_bool(arguments, "no_snapshot")?.unwrap_or(false)
            && (pane_id.is_some() || session_id.is_some())
            && events.hooks.is_empty()
            && events.transcripts.is_empty()
            && state_events_requested(&events.events)
        {
            let result = client.ps().await;
            let panes = self.slopd_result(result).await?;
            if let Some(pane) = panes.iter().find(|pane| {
                pane_id
                    .as_ref()
                    .is_none_or(|expected| pane.pane_id == *expected)
                    && session_id.as_ref().is_none_or(|expected| {
                        pane.session_id.as_deref() == Some(expected.as_str())
                    })
            }) {
                let record = current_state_record(pane);
                if libslop::predicates_match(&record.payload, &where_parsed)
                    && libslop::predicates_match(&record.payload, &until)
                {
                    return ok_json(json!({ "record": record, "snapshot": true }));
                }
            }
        }

        let wait_for_match = async {
            loop {
                match subscription.next().await.map_err(slopd_error)? {
                    Some(libslopctl::SubscriptionItem::Record(record)) => {
                        if libslop::predicates_match(&record.payload, &until) {
                            return Ok::<_, McpError>(record);
                        }
                    }
                    Some(libslopctl::SubscriptionItem::Subscribed) => {}
                    None => {
                        return Err(internal_failure("event subscription closed"));
                    }
                }
            }
        };
        let record = if events.timeout == 0 {
            wait_for_match.await?
        } else {
            match tokio::time::timeout(Duration::from_secs(events.timeout), wait_for_match).await {
                Ok(result) => result?,
                Err(_) => {
                    return tool_error(format!(
                        "timed out after {}s waiting for a matching event",
                        events.timeout
                    ));
                }
            }
        };
        ok_json(json!({ "record": record, "snapshot": false }))
    }

    async fn tag(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        self.change_tag(arguments, false).await
    }

    async fn untag(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        self.change_tag(arguments, true).await
    }

    async fn change_tag(
        &self,
        arguments: Option<&Map<String, Value>>,
        remove: bool,
    ) -> Result<CallToolResult, McpError> {
        let pane_id = self.required_pane_id(arguments, "pane_id").await?;
        let tag = required_string(arguments, "tag")?;
        let mut client = connect(&self.socket).await?;
        let result = if remove {
            client.untag(pane_id, tag).await
        } else {
            client.tag(pane_id, tag).await
        };
        let (pane_id, tag) = self.slopd_result(result).await?;
        ok_json(json!({ "pane_id": pane_id, "tag": tag }))
    }

    async fn tags(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let pane_id = self.required_pane_id(arguments, "pane_id").await?;
        let mut client = connect(&self.socket).await?;
        let result = client.tags(pane_id.clone()).await;
        let tags = self.slopd_result(result).await?;
        ok_json(json!({ "pane_id": pane_id, "tags": tags }))
    }

    async fn backup(&self) -> Result<CallToolResult, McpError> {
        let mut client = connect(&self.socket).await?;
        let result = client.backup().await;
        let count = self.slopd_result(result).await?;
        ok_json(json!({ "count": count }))
    }

    async fn restore(&self) -> Result<CallToolResult, McpError> {
        let mut client = connect(&self.socket).await?;
        let result = client.restore().await;
        let restored = self.slopd_result(result).await?;
        ok_json(json!({ "restored": restored }))
    }

    async fn graveyard(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let boot = optional_i32(arguments, "boot")?;
        let limit = optional_u64(arguments, "limit")?
            .unwrap_or(50)
            .clamp(1, 500) as usize;
        let raw = optional_bool(arguments, "raw")?.unwrap_or(false);
        let mut client = connect(&self.socket).await?;
        let result = client.graveyard(boot, limit).await;
        let entries = self.slopd_result(result).await?;
        let count = entries.len();
        let entries = if raw {
            serde_json::to_value(entries).unwrap_or_default()
        } else {
            Value::Array(entries.iter().map(compact_grave).collect())
        };
        ok_json(json!({ "count": count, "entries": entries }))
    }

    async fn revive(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        let target = optional_string(arguments, "target");
        let boot = optional_i32(arguments, "boot")?;
        let env = environment(arguments)?;
        let active_scope = self.resolve_scope(arguments)?;
        let mut client = connect(&self.socket).await?;
        let result = client
            .revive_with_tags(
                target,
                boot,
                env,
                creation_tags_with_scope(arguments, self.tag_limits, active_scope.as_deref())?,
                provider_options(arguments),
            )
            .await;
        let (pane_id, grave_id) = self.slopd_result(result).await?;
        ok_json(json!({ "pane_id": pane_id, "grave_id": grave_id }))
    }

    async fn run(
        &self,
        arguments: Option<&Map<String, Value>>,
    ) -> Result<CallToolResult, McpError> {
        if arguments.is_some_and(|arguments| arguments.contains_key("prompt")) {
            return Err(invalid_argument(
                "create_pane does not accept a prompt; use one ask_or_tell_agent call for agent work",
            ));
        }
        let spawn = spawn_arguments(arguments)?;
        let parent_pane_id = self.optional_pane_id(arguments, "parent_pane_id").await?;
        let active_scope = self.resolve_scope(arguments)?;
        let account = optional_string(arguments, "account");
        let backend = match optional_string(arguments, "backend") {
            Some(name) => Some(parse_backend(&name).map_err(invalid_argument)?),
            None => None,
        };
        let mut client = connect(&self.socket).await?;
        let mut subscription = if spawn.no_wait {
            None
        } else {
            let result = client.subscribe(ready_event_filters()).await;
            Some(self.slopd_result(result).await?)
        };
        let result = client
            .run_with_tags(
                parent_pane_id,
                spawn.extra_args,
                spawn.start_directory,
                spawn.env,
                account,
                backend,
                creation_tags_with_scope(arguments, self.tag_limits, active_scope.as_deref())?,
                provider_options(arguments),
            )
            .await;
        let pane_id = self.slopd_result(result).await?;
        if let Some(subscription) = subscription.as_mut()
            && let Err(message) = wait_pane_ready(subscription, &pane_id, spawn.ready_timeout).await
        {
            return tool_json_error(json!({
                "pane_id": pane_id,
                "ready": false,
                "error": message,
            }));
        }
        ok_json(json!({
            "pane_id": pane_id,
            "ready": !spawn.no_wait,
        }))
    }

    async fn required_pane_id(
        &self,
        arguments: Option<&Map<String, Value>>,
        key: &str,
    ) -> Result<String, McpError> {
        match arguments.and_then(|values| values.get(key)) {
            None | Some(Value::Null) => {
                let valid_panes = self.valid_pane_ids().await;
                Err(actionable_invalid_params(
                    "missing_pane_id",
                    format!(
                        "Missing {key}. Copy a pane_id exactly from list_panes, including its leading %."
                    ),
                    Some("list_panes"),
                    valid_panes,
                ))
            }
            Some(Value::String(value)) if valid_pane_id(value) => Ok(value.clone()),
            Some(value) => Err(self.invalid_pane_id(key, value).await),
        }
    }

    async fn optional_pane_id(
        &self,
        arguments: Option<&Map<String, Value>>,
        key: &str,
    ) -> Result<Option<String>, McpError> {
        match arguments.and_then(|values| values.get(key)) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(value)) if valid_pane_id(value) => Ok(Some(value.clone())),
            Some(value) => Err(self.invalid_pane_id(key, value).await),
        }
    }

    async fn invalid_pane_id(&self, key: &str, value: &Value) -> McpError {
        let shown = value.as_str().unwrap_or_else(|| value_type(value));
        let message = format!(
            "Invalid {key} {shown:?}: a pane ID is \"%\" followed by digits, for example \"%151\"."
        );
        actionable_invalid_params(
            "invalid_pane_id",
            message,
            Some("list_panes"),
            self.valid_pane_ids().await,
        )
    }

    async fn valid_pane_ids(&self) -> Vec<String> {
        let Ok(mut client) = connect(&self.socket).await else {
            return Vec::new();
        };
        let Ok(panes) = client.ps().await else {
            return Vec::new();
        };
        let mut pane_ids = panes
            .into_iter()
            .map(|pane| pane.pane_id)
            .collect::<Vec<_>>();
        pane_ids.sort();
        pane_ids
    }

    async fn slopd_result<T>(&self, result: Result<T, libslopctl::Error>) -> Result<T, McpError> {
        match result {
            Ok(value) => Ok(value),
            Err(error) => Err(slopd_error_with_panes(error, self.valid_pane_ids().await)),
        }
    }
}

impl ServerHandler for SlopdMcp {
    fn get_info(&self) -> ServerInfo {
        let instructions = match self.surface {
            ToolSurface::Simple => {
                "Supervisor for slopd coding agents, each running in a tmux pane or session provider. start_new_agent starts an agent, fork_agent starts one from a copy of another agent's conversation, and message_existing_agent gives an existing agent more work; get_work_overview shows what each agent is doing. Those three return right away with a pending request_id and subscribable resource (slopd://requests/<id>), or an MCP task handle when the client supports io.modelcontextprotocol/tasks. Subscribe to slopd://requests/<id> or slopd://events/agents for push updates, or follow up with get_agent_result rather than sending the prompt again. read_agent_reply returns whole replies, interrupt_agent interrupts the current turn without sending a prompt, close_agent closes an agent, and list_closed_agents and recover_agent reopen one."
            }
            ToolSurface::Full => {
                "Full slopctl-compatible control of slopd agent panes. start_new_agent, fork_agent, message_existing_agent, and ask_or_tell_agent (which picks or creates an agent and sends it a prompt in one call) return right away with a pending request_id and subscribable resource (slopd://requests/<id>), or an MCP task handle when the client supports io.modelcontextprotocol/tasks. Subscribe to slopd://requests/<id> or slopd://events/agents for push updates, or follow up with get_agent_result rather than sending the prompt again. get_work_overview shows what each agent is doing, interrupt_agent interrupts the current turn without sending a prompt, and list_closed_agents and recover_agent reopen a closed one. create_pane, send_prompt, wait_for_reply, list_dead_panes, and revive_pane are the low-level controls."
            }
        };
        ServerInfo::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_resources_subscribe()
                .enable_tasks()
                .build(),
        )
        .with_server_info(Implementation::new("slopd-mcp", env!("CARGO_PKG_VERSION")))
        .with_instructions(format!("{instructions} Agent scopes map 1-to-1 to pane tags (derived directly from live panes, no separate state file; an agent may belong to multiple scopes). Use list_scopes to see active scopes with their agents and counts, set_scope to focus on one scope or unscope (default: unscoped), and add_to_scope / remove_from_scope / rename_scope / delete_scope to manage membership. Stateful MCP sessions remember set_scope; stateless callers (such as claude.ai chats over MCP 2026-07-28) pass scope=\"<name>\" on each scoped tool call so concurrent chats hold independent scopes, and subscribe to slopd://scopes/<name>/events for scoped live events. When scoped, messaging, interrupting, closing, forking, and recovering agents refuse out-of-scope targets (pass scope=\"*\" for an explicit unscoped call), and start_new_agent / fork_agent auto-join new agents to the active scope. Tools added after this conversation started are missing from your tool list: discover_tools lists them and dispatch_tool calls them. configure_notifications creates filtered subscribable watch resources. The memory tools keep owner-shared facts across scopes (use namespace and tags to organize project notes)."))
    }

    async fn list_tools(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        // Protocol 2026-07-28 requires ttlMs and cacheScope on every list
        // result; clients that parse it strictly reject a list without them.
        // A zero TTL makes a redeploy's tools visible on the next listing.
        Ok(ListToolsResult::with_all_items(self.tools())
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let templates = vec![
            ResourceTemplate::new(
                "slopd://requests/{request_id}",
                "Agent request result",
            )
            .with_title("Agent request result")
            .with_description(
                "Status and final reply or error of an async agent request. Subscribe for notifications/resources/updated when it finishes.",
            )
            .with_mime_type("application/json"),
            ResourceTemplate::new(
                "slopd://notifications/{watch_id}",
                "Agent notification watch",
            )
            .with_title("Agent notification watch")
            .with_description(
                "Events captured by a configure_notifications watch. Subscribe for notifications/resources/updated and deduplicate by sequence.",
            )
            .with_mime_type("application/json"),
            ResourceTemplate::new(
                "slopd://scopes/{scope}/events",
                "Scoped live agent events",
            )
            .with_title("Scoped live agent events")
            .with_description(
                "Live lifecycle events filtered to agents belonging to the named scope. Subscribe for notifications/resources/updated and deduplicate by sequence.",
            )
            .with_mime_type("application/json"),
        ];
        Ok(ListResourceTemplatesResult::with_all_items(templates)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools().into_iter().find(|tool| tool.name == name)
    }

    async fn list_resources(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let session_scope = self.current_session_scope();
        let live_panes = self.live_pane_map().await.unwrap_or_default();
        let scope_resources: Vec<Resource> = if let Some(ref scope) = session_scope {
            vec![AgentEventFeed::scoped_resource(scope)]
        } else {
            let panes_vec: Vec<libslop::PaneInfo> = live_panes.values().cloned().collect();
            scopes_from_panes(&panes_vec)
                .into_iter()
                .map(|name| AgentEventFeed::scoped_resource(&name))
                .collect()
        };
        let request_resources: Vec<Resource> = self
            .mailbox
            .recent(None, MAILBOX_LIMIT)
            .into_iter()
            .filter(|entry| {
                session_scope
                    .as_deref()
                    .is_none_or(|scope| self.entry_matches_scope(entry, &live_panes, scope))
            })
            .map(|entry| entry.resource())
            .collect();
        let resources = std::iter::once(AgentEventFeed::resource())
            .chain(scope_resources)
            .chain(request_resources)
            .chain(
                self.notifications
                    .resources_for_scope(session_scope.as_deref()),
            )
            .collect();
        Ok(ListResourcesResult::with_all_items(resources)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let value = if let Some(scope_name) = parse_scope_events_uri(&request.uri) {
            self.start_agent_event_feed();
            filtered_events_snapshot(self.agent_events.snapshot(), &request.uri, scope_name)
        } else if request.uri == AGENT_EVENTS_URI {
            self.start_agent_event_feed();
            let snapshot = self.agent_events.snapshot();
            if let Some(scope_name) = self.current_session_scope() {
                filtered_events_snapshot(snapshot, AGENT_EVENTS_URI, &scope_name)
            } else {
                snapshot
            }
        } else if let Some(watch) = self.notifications.resource(&request.uri) {
            watch.state.borrow().clone()
        } else {
            self.resource_entry(&request.uri)?.json()
        };
        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(value.to_string(), request.uri)
                .with_mime_type("application/json"),
        ])
        .with_ttl_ms(0)
        .with_cache_scope(CacheScope::Private)
        .into())
    }

    async fn subscribe(
        &self,
        request: SubscribeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let mut changes = self.resource_changes(&request.uri)?;
        let mut subscriptions = self
            .resource_subscriptions
            .0
            .lock()
            .unwrap_or_else(|lock| lock.into_inner());
        subscriptions.retain(|_, task| !task.is_finished());
        if !subscriptions.contains_key(&request.uri) {
            let uri = request.uri.clone();
            subscriptions.insert(request.uri, tokio::spawn(async move {
                while changes.next().await {
                    match tokio::time::timeout(Duration::from_secs(2), context.peer.notify_resource_updated(ResourceUpdatedNotificationParam::new(uri.clone()))).await {
                        Ok(Ok(())) => tracing::debug!("sent MCP agent result notification"),
                        Ok(Err(error)) => { tracing::debug!(%error, "MCP agent result notification not delivered"); break; }
                        Err(_) => { tracing::warn!("MCP agent result notification timed out"); break; }
                    }
                }
            }));
        }
        Ok(())
    }

    async fn unsubscribe(
        &self,
        request: UnsubscribeRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        if let Some(task) = self
            .resource_subscriptions
            .0
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .remove(&request.uri)
        {
            task.abort();
        }
        Ok(())
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        let mut accepted = requested.supported_by(&self.get_info().capabilities);
        if let Some(uris) = &mut accepted.resource_subscriptions {
            uris.retain(|uri| self.resource_changes(uri).is_ok());
            uris.sort();
            uris.dedup();
        }
        Some(accepted)
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), McpError> {
        let mut resources = JoinSet::new();
        for uri in context.accepted().resource_subscriptions.iter().flatten() {
            let mut changes = self.resource_changes(uri)?;
            let uri = uri.clone();
            let sink = context.sink().clone();
            resources.spawn(async move {
                while changes.next().await {
                    tokio::time::timeout(
                        Duration::from_secs(2),
                        sink.notify_resource_updated(uri.clone()),
                    )
                    .await
                    .map_err(|_| {
                        McpError::internal_error("agent result notification timed out", None)
                    })?
                    .map_err(|error| McpError::internal_error(error.to_string(), None))?;
                    tracing::debug!("sent MCP agent result subscription notification");
                }
                Ok::<_, McpError>(())
            });
        }
        loop {
            tokio::select! {
                _ = context.cancelled() => return Ok(()),
                Some(result) = resources.join_next(), if !resources.is_empty() => {
                    result.map_err(|error| McpError::internal_error(error.to_string(), None))??;
                }
            }
        }
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let supports_tasks = context
            .client_capabilities()
            .is_some_and(|caps| caps.supports_tasks());
        let stateful = has_session_id(&context);
        self.dispatch(request, client_key(&context), supports_tasks, stateful)
            .await
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, McpError> {
        let entry = self
            .mailbox
            .get(&request.task_id)
            .ok_or_else(|| invalid_argument(format!("unknown task_id {:?}", request.task_id)))?;
        Ok(GetTaskResult::new(entry.detailed_task()?))
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        let entry = self
            .mailbox
            .get(&request.task_id)
            .ok_or_else(|| invalid_argument(format!("unknown task_id {:?}", request.task_id)))?;
        if entry.finish(MailboxState::Cancelled)
            && let Some(pane_id) = entry.pane_id()
        {
            let socket = self.socket.clone();
            tokio::spawn(async move {
                if let Ok(mut client) = connect(&socket).await {
                    let _ = client.interrupt(pane_id).await;
                }
            });
        }
        Ok(())
    }
}

async fn connect(
    socket: &Path,
) -> Result<
    libslopctl::Client<tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf>,
    McpError,
> {
    let stream = UnixStream::connect(socket).await.map_err(|error| {
        let message = format!("failed to connect to {}: {error}", socket.display());
        McpError::internal_error(
            message.clone(),
            Some(actionable_error(
                "slopd_unavailable",
                message,
                Some("get_status"),
                Vec::new(),
            )),
        )
    })?;
    let (reader, writer) = stream.into_split();
    Ok(libslopctl::Client::new(reader, writer))
}

/// Follow a delivered request until its reply, a terminal failure, or the
/// 24-hour deadline (counted from when the request was made, so a resumed
/// request keeps its original deadline). A dropped slopd connection reconnects
/// instead of failing the request: the agent keeps working without us.
async fn watch_request(
    socket: PathBuf,
    entry: Arc<MailboxEntry>,
    pane_id: String,
    after_cursor: Option<u64>,
) {
    let age = Duration::from_millis(unix_ms().saturating_sub(entry.created_at_unix_ms));
    let deadline = tokio::time::Instant::now() + MAILBOX_WORKER_TIMEOUT.saturating_sub(age);
    let mut tail = TranscriptTail::new(after_cursor);
    let mut done_watch = entry.state.subscribe();
    let state = loop {
        let result = tokio::select! {
            _ = wait_for_completion(done_watch.clone()) => return,
            result = wait_for_mailbox_reply(&socket, &pane_id, &entry.prompt, &mut tail, deadline) => result,
        };
        match result {
            Ok(reply) => break MailboxState::Completed(reply),
            Err(ReplyWait::Failed(error)) => break MailboxState::Failed(error),
            Err(ReplyWait::Disconnected(error)) => {
                if tokio::time::Instant::now() >= deadline {
                    break MailboxState::Failed(format!(
                        "pane {pane_id} did not reply within 24 hours"
                    ));
                }
                tracing::warn!(
                    "request {} lost its slopd connection ({error}); reconnecting",
                    entry.request_id
                );
                tokio::select! {
                    _ = wait_for_completion(done_watch.clone()) => return,
                    _ = tokio::time::sleep(MAILBOX_RECONNECT_DELAY) => {}
                }
            }
        }
        // Refresh watch receiver before looping.
        done_watch.borrow_and_update();
    };
    entry.finish(state);
}

enum ReplyWait {
    /// The request is over without a reply.
    Failed(String),
    /// slopd went away; the agent may still be working.
    Disconnected(String),
}

async fn wait_for_mailbox_reply(
    socket: &Path,
    pane_id: &str,
    prompt: &str,
    tail: &mut TranscriptTail,
    deadline: tokio::time::Instant,
) -> Result<String, ReplyWait> {
    let mut client = connect(socket)
        .await
        .map_err(|error| ReplyWait::Disconnected(error.message.into_owned()))?;
    // Subscribe before the first read so nothing between them is missed.
    let mut subscription = client
        .subscribe(reply_event_filters(pane_id))
        .await
        .map_err(|error| ReplyWait::Disconnected(error.to_string()))?;
    let mut retry_pending = false;
    loop {
        if let Err(error) = tail.refresh(&mut client, pane_id).await {
            tracing::debug!("failed to read transcript of {pane_id}: {error}");
        }
        let snapshot = request_reply_snapshot(&tail.records, prompt);
        let panes = client
            .ps()
            .await
            .map_err(|error| ReplyWait::Disconnected(error.to_string()))?;
        let pane = panes
            .iter()
            .find(|pane| pane.pane_id == pane_id)
            .ok_or_else(|| ReplyWait::Failed(format!("pane {pane_id} no longer exists")))?;
        if let Some(failure) = snapshot.failure.as_ref() {
            if failure_retry_scheduled(failure) == Some(false) || !failure_retryable(failure) {
                return Err(ReplyWait::Failed(reply_failure_message(failure)));
            }
            if failure_retry_scheduled(failure) == Some(true) {
                retry_pending = true;
            }
        } else if let Some(reply) = snapshot.reply
            && !retry_pending
            && (snapshot.explicit_complete || pane.state == libslop::PaneState::Ready)
        {
            return Ok(reply);
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(ReplyWait::Failed(format!(
                "pane {pane_id} did not reply within 24 hours"
            )));
        }
        // A timeout is the periodic re-check; the deadline is tested at the top
        // of the loop.
        if let Ok(item) =
            tokio::time::timeout(remaining.min(MAILBOX_RECHECK_INTERVAL), subscription.next()).await
        {
            reply_event(item, pane_id, &mut retry_pending)?;
            // Take everything else already queued before re-checking once. The
            // queue is unbounded and each item is a whole transcript record, so
            // re-checking per item let a busy pane outrun the watcher.
            while let Some(item) = subscription.next().now_or_never() {
                reply_event(item, pane_id, &mut retry_pending)?;
            }
        }
    }
}

/// Apply one item of a request's reply subscription: a terminal event ends
/// the wait, and retry events update `retry_pending`.
fn reply_event(
    item: Result<Option<libslopctl::SubscriptionItem>, libslopctl::Error>,
    pane_id: &str,
    retry_pending: &mut bool,
) -> Result<(), ReplyWait> {
    match item {
        Ok(Some(libslopctl::SubscriptionItem::Record(record)))
            if record.source == "slopd" && record.event_type == "PaneDestroyed" =>
        {
            Err(ReplyWait::Failed(format!(
                "pane {pane_id} exited before replying"
            )))
        }
        Ok(Some(libslopctl::SubscriptionItem::Record(record)))
            if record.source == "hook" && record.event_type == "StopFailure" =>
        {
            if failure_retry_scheduled(&record.payload) != Some(true) {
                return Err(ReplyWait::Failed(reply_failure_message(&record.payload)));
            }
            *retry_pending = true;
            Ok(())
        }
        Ok(Some(libslopctl::SubscriptionItem::Record(record))) => {
            if event_starts_retry(&record) {
                *retry_pending = false;
            }
            Ok(())
        }
        Ok(Some(libslopctl::SubscriptionItem::Subscribed)) => Ok(()),
        Ok(None) | Err(_) => Err(ReplyWait::Disconnected("reply subscription closed".into())),
    }
}

trait TranscriptPages {
    /// Up to `limit` records strictly before `before` (newest when None), oldest first.
    async fn page(
        &mut self,
        pane_id: &str,
        before: Option<u64>,
        limit: u64,
    ) -> Result<Vec<libslop::Record>, String>;
}

impl TranscriptPages
    for libslopctl::Client<tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf>
{
    async fn page(
        &mut self,
        pane_id: &str,
        before: Option<u64>,
        limit: u64,
    ) -> Result<Vec<libslop::Record>, String> {
        self.read_transcript(pane_id.to_string(), before, limit)
            .await
            .map_err(|error| error.to_string())
    }
}

/// The transcript records after a request's starting cursor that can decide
/// its reply, oldest first, each cut down by `reply_record`. A request can
/// stay pending for hours on a pane whose transcript grows by megabytes of
/// tool output and screenshots, so only this text is kept. A refresh pages
/// backwards from the newest record only until it reaches what was already
/// read, so a long turn can never push the request's own prompt out of a
/// fixed-size window (Claude writes ~10 records per step).
struct TranscriptTail {
    /// The newest cursor read so far; the request's starting cursor at first.
    read_through: Option<u64>,
    records: Vec<libslop::Record>,
}

impl TranscriptTail {
    fn new(after_cursor: Option<u64>) -> Self {
        Self {
            read_through: after_cursor,
            records: Vec::new(),
        }
    }

    async fn refresh(
        &mut self,
        pages: &mut impl TranscriptPages,
        pane_id: &str,
    ) -> Result<(), String> {
        let known = self.read_through;
        let is_new = |record: &libslop::Record| {
            record
                .cursor
                .is_some_and(|cursor| known.is_none_or(|known| cursor > known))
        };
        let mut newer: Vec<libslop::Record> = Vec::new();
        let mut newest = known;
        let mut before = None;
        let mut limit = TRANSCRIPT_TAIL_FIRST_PAGE;
        loop {
            let page = pages.page(pane_id, before, limit).await?;
            let oldest = page.first().and_then(|record| record.cursor);
            let exhausted = (page.len() as u64) < limit
                || page.first().is_none_or(|record| !is_new(record))
                || oldest.is_none()
                || oldest == before;
            newest = newest.max(page.iter().filter_map(|record| record.cursor).max());
            let mut page = page
                .into_iter()
                .filter(is_new)
                .filter_map(reply_record)
                .collect::<Vec<_>>();
            page.append(&mut newer);
            newer = page;
            if exhausted {
                break;
            }
            before = oldest;
            limit = (limit * 2).min(TRANSCRIPT_TAIL_PAGE_LIMIT);
        }
        self.records.append(&mut newer);
        self.read_through = newest;
        Ok(())
    }
}

/// `record` with only what `request_reply_snapshot` reads, or None when the
/// record cannot change a request's reply: tool results, meta messages,
/// commentary, assistant records without text, and bookkeeping records.
fn reply_record(record: libslop::Record) -> Option<libslop::Record> {
    let payload = if matches!(record.event_type.as_str(), "turn_failed" | "turn_completed") {
        record.payload
    } else if prompt_record(&record) {
        let mut payload = json!({ "role": "user" });
        if let Some(text) = transcript_text(&record.payload) {
            payload["text"] = json!(text);
        }
        payload
    } else if conversation_role(&record) == Some("assistant") && !progress_record(&record) {
        let mut payload = json!({ "role": "assistant", "text": transcript_text(&record.payload)? });
        if let Some(phase) = record.payload.get("phase") {
            payload["phase"] = phase.clone();
        }
        payload
    } else {
        return None;
    };
    Some(libslop::Record { payload, ..record })
}

async fn wait_for_completion(mut changes: watch::Receiver<MailboxState>) -> bool {
    loop {
        if !matches!(*changes.borrow_and_update(), MailboxState::Pending) {
            return true;
        }
        if changes.changed().await.is_err() {
            return false;
        }
    }
}

struct SpawnArguments {
    start_directory: Option<PathBuf>,
    env: Vec<(String, String)>,
    extra_args: Vec<String>,
    no_wait: bool,
    ready_timeout: u64,
}

fn spawn_arguments(arguments: Option<&Map<String, Value>>) -> Result<SpawnArguments, McpError> {
    let start_directory = optional_string(arguments, "start_directory").map(PathBuf::from);
    if let Some(path) = start_directory.as_ref() {
        let raw = path.to_string_lossy();
        if !path.is_absolute() && !raw.starts_with('~') && !raw.contains('$') {
            return Err(invalid_argument(
                "start_directory must be absolute or start with ~ or $VAR",
            ));
        }
    }
    Ok(SpawnArguments {
        start_directory,
        env: environment(arguments)?,
        extra_args: optional_string_array(arguments, "extra_args")?,
        no_wait: optional_bool(arguments, "no_wait")?.unwrap_or(false),
        ready_timeout: optional_u64(arguments, "ready_timeout")?
            .unwrap_or(30)
            .clamp(1, 300),
    })
}

fn environment(arguments: Option<&Map<String, Value>>) -> Result<Vec<(String, String)>, McpError> {
    let env = optional_string_array(arguments, "env")?;
    let env_files = optional_string_array(arguments, "env_files")?
        .into_iter()
        .map(PathBuf::from)
        .collect::<Vec<_>>();
    libslopctl::build_cli_env(&env_files, &env).map_err(slopd_error)
}

struct EventArguments {
    hooks: Vec<String>,
    events: Vec<String>,
    transcripts: Vec<String>,
    pane_id: Option<String>,
    session_id: Option<String>,
    where_preds: Vec<String>,
    timeout: u64,
}

fn event_arguments(arguments: Option<&Map<String, Value>>) -> Result<EventArguments, McpError> {
    Ok(EventArguments {
        hooks: optional_string_array(arguments, "hooks")?,
        events: optional_string_array(arguments, "events")?,
        transcripts: optional_string_array(arguments, "transcripts")?,
        pane_id: optional_string(arguments, "pane_id"),
        session_id: optional_string(arguments, "session_id"),
        where_preds: optional_string_array(arguments, "where")?,
        timeout: optional_u64(arguments, "timeout")?.unwrap_or(60).min(300),
    })
}

fn expand_wait_transcripts(transcripts: Vec<String>) -> Vec<String> {
    let mut expanded = Vec::new();
    for transcript in transcripts {
        let aliases: &[&str] = match transcript.as_str() {
            "assistant" => &["assistant", "agentMessage", "turn_completed"],
            "user" => &["user", "userMessage", "user_message_chunk"],
            _ => {
                if !expanded.contains(&transcript) {
                    expanded.push(transcript);
                }
                continue;
            }
        };
        for alias in aliases {
            if !expanded.iter().any(|existing| existing == alias) {
                expanded.push((*alias).to_string());
            }
        }
    }
    expanded
}

fn ready_event_filters() -> Vec<libslop::EventFilter> {
    vec![
        libslop::EventFilter {
            source: Some("slopd".into()),
            event_type: Some("DetailedStateChange".into()),
            ..Default::default()
        },
        libslop::EventFilter {
            source: Some("slopd".into()),
            event_type: Some("PaneDestroyed".into()),
            ..Default::default()
        },
        libslop::EventFilter {
            source: Some("hook".into()),
            event_type: Some("SessionEnd".into()),
            ..Default::default()
        },
    ]
}

static RUN_SETTLE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(3000);

#[doc(hidden)]
pub fn set_test_run_settle_ms(ms: u64) {
    RUN_SETTLE_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
}

async fn wait_pane_ready(
    subscription: &mut libslopctl::Subscription,
    pane_id: &str,
    timeout_secs: u64,
) -> Result<(), String> {
    let overall_deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let mut settle_deadline = None;
    loop {
        let deadline = settle_deadline.unwrap_or(overall_deadline);
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return if settle_deadline.is_some() {
                Ok(())
            } else {
                Err(format!(
                    "timed out after {timeout_secs}s waiting for pane {pane_id} to become ready"
                ))
            };
        }
        match tokio::time::timeout(remaining, subscription.next()).await {
            Err(_) => {}
            Ok(Ok(Some(libslopctl::SubscriptionItem::Record(record)))) => {
                if record.pane_id.as_deref() != Some(pane_id) {
                    continue;
                }
                match (record.source.as_str(), record.event_type.as_str()) {
                    ("hook", "SessionEnd") => {
                        let reason = record
                            .payload
                            .get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown reason");
                        return Err(format!("pane {pane_id} ended before ready: {reason}"));
                    }
                    ("slopd", "PaneDestroyed") => {
                        let status = record
                            .payload
                            .get("exit_status")
                            .and_then(Value::as_i64)
                            .map(|value| format!(" with exit status {value}"))
                            .unwrap_or_default();
                        let output = record
                            .payload
                            .get("output")
                            .and_then(Value::as_str)
                            .filter(|output| !output.trim().is_empty())
                            .map(|output| format!(": {output}"))
                            .unwrap_or_default();
                        return Err(format!("pane {pane_id} died before ready{status}{output}"));
                    }
                    ("slopd", "DetailedStateChange") => {
                        let live = record
                            .payload
                            .get("detailed_state")
                            .and_then(Value::as_str)
                            .is_some_and(|state| {
                                state != libslop::PaneDetailedState::BootingUp.as_str()
                            });
                        if live && settle_deadline.is_none() {
                            let settle_ms =
                                RUN_SETTLE_MS.load(std::sync::atomic::Ordering::Relaxed);
                            settle_deadline = Some(
                                tokio::time::Instant::now() + Duration::from_millis(settle_ms),
                            );
                        }
                    }
                    _ => {}
                }
            }
            Ok(Ok(Some(libslopctl::SubscriptionItem::Subscribed))) => {}
            Ok(Ok(None)) | Ok(Err(_)) => {
                return Err(format!(
                    "lost connection while waiting for pane {pane_id} to become ready"
                ));
            }
        }
    }
}

fn state_events_requested(events: &[String]) -> bool {
    events.is_empty()
        || events.iter().any(|event| {
            matches!(
                event.as_str(),
                "CurrentState" | "StateChange" | "DetailedStateChange"
            )
        })
}

fn current_state_record(pane: &libslop::PaneInfo) -> libslop::Record {
    libslop::Record {
        cursor: None,
        source: "slopd".into(),
        event_type: "CurrentState".into(),
        pane_id: Some(pane.pane_id.clone()),
        payload: json!({
            "state": pane.state.as_str(),
            "detailed_state": pane.detailed_state.as_str(),
            "session_id": pane.session_id,
            "seeded_current": true,
        }),
    }
}

fn compact_pane(pane: &libslop::PaneInfo) -> Value {
    let mut record = json!({
        "pane_id": pane.pane_id,
        "backend": pane.backend,
        "account": pane.account,
        "state": pane.state,
        "detailed_state": pane.detailed_state,
        "tags": pane.tags,
        "title": pane.pane_title,
        "working_dir": pane.working_dir,
        "parent_pane_id": pane.parent_pane_id,
    });
    add_provider_attributes(&mut record, pane);
    record
}

fn add_provider_attributes(record: &mut Value, pane: &libslop::PaneInfo) {
    if let Some(attributes) = &pane.provider_attributes {
        record["provider_attributes"] = attributes.clone();
    }
}

fn pane_state_counts(panes: &[libslop::PaneInfo]) -> Value {
    json!({
        "busy": panes.iter().filter(|pane| pane.state == libslop::PaneState::Busy).count(),
        "ready": panes.iter().filter(|pane| pane.state == libslop::PaneState::Ready).count(),
        "awaiting_input": panes.iter().filter(|pane| pane.state == libslop::PaneState::AwaitingInput).count(),
        "booting_up": panes.iter().filter(|pane| pane.state == libslop::PaneState::BootingUp).count(),
    })
}

#[derive(Clone)]
struct OverviewMessage {
    source_index: usize,
    role: &'static str,
    kind: &'static str,
    text: String,
    chunked: bool,
}

fn overview_pane(
    pane: &libslop::PaneInfo,
    records: &[libslop::Record],
    context_before: usize,
    context_after: usize,
    transcript_error: Option<String>,
) -> Value {
    let messages = overview_messages(records);
    let last_user = messages.iter().rposition(|message| message.role == "user");
    let last_request = last_user.map(|index| brief(&messages[index].text));
    let task_context = last_user.and_then(|index| {
        messages[..index]
            .iter()
            .rev()
            .find(|message| message.role == "assistant")
            .map(|message| brief(&message.text))
    });
    let current_activity = last_user.and_then(|index| {
        messages[index + 1..]
            .iter()
            .rev()
            .find(|message| message.kind == "progress")
            .map(|message| brief(&message.text))
    });
    let latest_tool_name = last_user.and_then(|index| {
        records[messages[index].source_index + 1..]
            .iter()
            .rev()
            .find_map(tool_name)
    });
    let (before, after, more_before, more_after) = if let Some(index) = last_user {
        let earlier = &messages[..index];
        let later = &messages[index + 1..];
        let before_start = earlier.len().saturating_sub(context_before);
        let after_start = later.len().saturating_sub(context_after);
        (
            earlier[before_start..]
                .iter()
                .map(overview_context)
                .collect(),
            later[after_start..].iter().map(overview_context).collect(),
            earlier.len() > context_before,
            later.len() > context_after,
        )
    } else {
        (Vec::new(), Vec::new(), false, false)
    };
    let reply = reply_snapshot(records);
    let latest_reply = reply.reply.as_deref().map(brief);
    let latest_reply_truncated = reply.reply.as_deref().is_some_and(|text| {
        latest_reply.as_deref().map(str::len)
            != Some(text.split_whitespace().collect::<Vec<_>>().join(" ").len())
    });
    let reply_complete = reply.failure.is_none()
        && (reply.explicit_complete
            || (latest_reply.is_some() && pane.state == libslop::PaneState::Ready));
    json!({
        "pane_id": pane.pane_id,
        "backend": pane.backend,
        "account": pane.account,
        "state": pane.state,
        "detailed_state": pane.detailed_state,
        "tags": pane.tags,
        "title": pane.pane_title,
        "working_dir": pane.working_dir,
        "last_request_excerpt": last_request,
        "task_context_excerpt": task_context,
        "current_activity_excerpt": current_activity,
        "latest_tool_name": latest_tool_name,
        "latest_reply_excerpt": latest_reply,
        "latest_reply_truncated": latest_reply_truncated,
        "reply_complete": reply_complete,
        "turn_failure": reply.failure,
        "context_before": before,
        "context_after": after,
        "more_before": more_before,
        "more_after": more_after,
        "transcript_error": transcript_error,
    })
}

fn overview_messages(records: &[libslop::Record]) -> Vec<OverviewMessage> {
    let mut messages: Vec<OverviewMessage> = Vec::new();
    for (source_index, record) in records.iter().enumerate() {
        let Some(role) = conversation_role(record) else {
            continue;
        };
        if role == "user" && !prompt_record(record) {
            continue;
        }
        let Some(text) = transcript_text(&record.payload) else {
            continue;
        };
        let text = if role == "user" {
            match overview_prompt_text(record, &text) {
                Some(text) => without_paste_markers(&text),
                None => continue,
            }
        } else {
            text
        };
        let kind = if role == "user" {
            "request"
        } else if progress_record(record) {
            "progress"
        } else {
            "reply"
        };
        let chunked = record.event_type.ends_with("_chunk");
        if chunked
            && messages.last().is_some_and(|message| {
                message.chunked && message.role == role && message.kind == kind
            })
        {
            let message = messages.last_mut().unwrap();
            message.text.push_str(&text);
            message.source_index = source_index;
            continue;
        }
        messages.push(OverviewMessage {
            source_index,
            role,
            kind,
            text,
            chunked,
        });
    }
    messages
}

fn overview_context(message: &OverviewMessage) -> Value {
    json!({
        "role": message.role,
        "kind": message.kind,
        "text": brief(&message.text),
    })
}

fn tool_name(record: &libslop::Record) -> Option<String> {
    if let Some(calls) = agy_tool_calls(&record.payload) {
        return calls
            .iter()
            .rev()
            .find_map(|call| call.get("name").and_then(Value::as_str))
            .map(str::to_string);
    }
    if conversation_role(record).is_some() {
        return None;
    }
    record
        .payload
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
fn latest_user_request(records: &[libslop::Record]) -> Option<String> {
    overview_messages(records)
        .into_iter()
        .rev()
        .find(|message| message.role == "user")
        .map(|message| message.text)
}

fn brief(text: &str) -> String {
    const LIMIT: usize = 400;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some((cutoff, _)) = text.char_indices().nth(LIMIT) else {
        return text;
    };
    let prefix = &text[..cutoff];
    if let Some((end, character)) = prefix
        .char_indices()
        .rev()
        .find(|(_, character)| matches!(character, '.' | '!' | '?'))
    {
        let end = end + character.len_utf8();
        if prefix[..end].chars().count() >= LIMIT / 3 {
            return prefix[..end].trim_end().into();
        }
    }
    let end = prefix
        .char_indices()
        .rev()
        .find(|(_, character)| character.is_whitespace())
        .map_or(prefix.len(), |(index, _)| index);
    prefix[..end].trim_end().into()
}

/// The text of a prompt as the person or agent who sent it wrote it, or None
/// for the user-role records Claude Code adds itself: background-task
/// notifications, compaction summaries, interruptions, shell-command echoes,
/// and local slash commands. A slash command with arguments is a real task.
fn overview_prompt_text(record: &libslop::Record, text: &str) -> Option<String> {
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

#[derive(Default)]
struct OverviewLoaded {
    records: Vec<libslop::Record>,
    reached_start: bool,
    error: Option<String>,
}

/// Read a pane's transcript backwards until the latest real request is
/// loaded: with `detail`, also `context_before` earlier messages and an agent
/// message before it; without, also a request that names a task. slopd scans
/// the file up to the cursor for every page, so pages grow fourfold.
async fn overview_records(
    socket: &Path,
    pane_id: &str,
    max_pages: usize,
    context_before: usize,
    detail: bool,
) -> OverviewLoaded {
    let mut loaded = OverviewLoaded {
        records: Vec::new(),
        reached_start: false,
        error: None,
    };
    let mut client = match connect(socket).await {
        Ok(client) => client,
        Err(error) => {
            loaded.error = Some(error.message.to_string());
            return loaded;
        }
    };
    let mut before = None;
    for page in 0..max_pages {
        let limit = (OVERVIEW_PAGE_LIMIT << (2 * page)).min(OVERVIEW_MAX_PAGE_LIMIT);
        let result = client
            .read_transcript(pane_id.to_string(), before, limit)
            .await;
        let mut older = match result {
            Ok(records) if records.is_empty() => {
                loaded.reached_start = true;
                break;
            }
            Ok(records) => records,
            Err(error) => {
                loaded.error = Some(error.to_string());
                break;
            }
        };
        let next_before = older.first().and_then(|record| record.cursor);
        older.append(&mut loaded.records);
        loaded.records = older;
        let messages = overview_messages(&loaded.records);
        let enough = match messages.iter().rposition(|message| message.role == "user") {
            Some(last_user) if detail => {
                let before_messages = &messages[..last_user];
                before_messages.len() > context_before
                    && before_messages
                        .iter()
                        .any(|message| message.role == "assistant")
            }
            Some(_) => messages
                .iter()
                .any(|message| message.role == "user" && substantial_request(&message.text)),
            None => false,
        };
        if enough {
            break;
        }
        if next_before.is_none() || next_before == before {
            loaded.reached_start = true;
            break;
        }
        before = next_before;
    }
    loaded
}

/// What one overview line says about a pane, and what get compared between
/// one client's overviews to tell it what changed.
struct OverviewBrief {
    pane_id: String,
    title: Option<String>,
    summary: Option<String>,
    state: libslop::PaneState,
    request: u64,
    reply: u64,
    complete: bool,
    failed: bool,
}

fn overview_brief(
    pane: &libslop::PaneInfo,
    records: &[libslop::Record],
    reached_start: bool,
) -> OverviewBrief {
    let messages = overview_messages(records);
    let last_user = messages.iter().rposition(|message| message.role == "user");
    let tasks = messages
        .iter()
        .filter(|message| message.role == "user" && substantial_request(&message.text))
        .collect::<Vec<_>>();
    // The agent's own title describes its first task. Once it has moved on
    // to another, the latest substantial request names the work better.
    let title = match (tasks.last(), pane.pane_title.as_deref()) {
        (Some(task), Some(title))
            if !(reached_start && tasks.len() == 1) && !title_fits_task(title, &task.text) =>
        {
            Some(task_label(&task.text))
        }
        (Some(task), None) => Some(task_label(&task.text)),
        _ => pane.pane_title.clone(),
    };
    let latest_text = last_user.and_then(|index| {
        messages[index + 1..]
            .iter()
            .rev()
            .find(|message| message.role == "assistant")
    });
    let snapshot = reply_snapshot(records);
    let complete = snapshot.failure.is_none()
        && (snapshot.explicit_complete
            || (latest_text.is_some() && pane.state == libslop::PaneState::Ready));
    let summary = if let Some(failure) = &snapshot.failure {
        let message = failure
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("the turn failed");
        Some(format!("Failed: {}", summary_sentence(message)))
    } else if let Some(message) = latest_text {
        Some(summary_sentence(&message.text))
    } else {
        last_user.map(|index| summary_sentence(&messages[index].text))
    };
    OverviewBrief {
        pane_id: pane.pane_id.clone(),
        title,
        summary: summary.filter(|summary| !summary.is_empty()),
        state: pane.state.clone(),
        request: last_user.map_or(0, |index| text_hash(&messages[index].text)),
        reply: latest_text.map_or(0, |message| text_hash(&message.text)),
        complete,
        failed: snapshot.failure.is_some(),
    }
}

fn provider_options(arguments: Option<&Map<String, Value>>) -> Option<Value> {
    arguments
        .and_then(|arguments| arguments.get("provider_options"))
        .cloned()
}

fn text_hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn has_session_id(context: &RequestContext<RoleServer>) -> bool {
    match context.extensions.get::<http::request::Parts>() {
        Some(parts) => parts.headers.contains_key("mcp-session-id"),
        // In-process handler calls without HTTP transport are stateful.
        None => true,
    }
}

/// Whom an overview is for: the bearer credential the client presented, or
/// the client name it gave on initialize when there is none.
fn client_key(context: &RequestContext<RoleServer>) -> u64 {
    let session = context
        .extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.headers.get("mcp-session-id"))
        .and_then(|value| value.to_str().ok());
    if let Some(session) = session {
        return text_hash(session);
    }
    let authorization = context
        .extensions
        .get::<http::request::Parts>()
        .and_then(|parts| parts.headers.get(http::header::AUTHORIZATION))
        .and_then(|value| value.to_str().ok());
    match authorization {
        Some(authorization) => text_hash(authorization),
        None => context
            .peer
            .peer_info()
            .map_or(0, |info| text_hash(&info.client_info.name)),
    }
}

/// A request that names work, as opposed to a short go-ahead such as "yes",
/// "go", or "Roman says: do it" that continues the task before it.
fn substantial_request(text: &str) -> bool {
    task_sentence(text).is_some()
}

/// The first sentence of a request that names a task, without a lead-in
/// such as "Task from Roman:" or an aside such as "(From Claude, not Roman)".
fn task_sentence(text: &str) -> Option<String> {
    let paragraph = first_paragraph(text);
    let mut rest = paragraph.as_str();
    while !rest.is_empty() {
        let end = sentence_end(rest).unwrap_or(rest.len());
        let mut sentence = rest[..end].trim();
        rest = rest[end..].trim_start();
        if sentence.starts_with('(')
            && let Some(close) = sentence.find(')')
            && close < 40
        {
            sentence = sentence[close + 1..].trim_start();
        }
        if let Some((lead, task)) = sentence.split_once(": ")
            && lead.chars().count() <= 40
        {
            sentence = task;
        }
        let sentence = sentence.trim_end_matches(['.', '!', '?', ':', ';', ',']);
        if sentence.split_whitespace().count() >= 4 {
            let mut characters = sentence.chars();
            let first = characters.next()?;
            return Some(first.to_uppercase().chain(characters).collect());
        }
    }
    None
}

/// Whether most words of the agent's own title occur in `task`, so the
/// title still names it.
fn title_fits_task(title: &str, task: &str) -> bool {
    let task = task.to_lowercase();
    let words = title
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| word.chars().count() >= 4)
        .map(str::to_lowercase)
        .filter(|word| {
            !["with", "from", "into", "that", "this", "when", "about"].contains(&word.as_str())
        })
        .collect::<Vec<_>>();
    let found = words
        .iter()
        .filter(|word| task.contains(word.as_str()))
        .count();
    !words.is_empty() && found * 3 >= words.len() * 2
}

/// A short label for a task: its task sentence, at most 60 characters.
fn task_label(text: &str) -> String {
    bounded(
        &task_sentence(text).unwrap_or_else(|| first_sentence(text)),
        60,
    )
}

/// One complete sentence about a message: its first sentence, or, when that
/// runs long, its first clause, marked with an ellipsis.
fn summary_sentence(text: &str) -> String {
    let mut sentence = first_sentence(text);
    // "Done:" followed by a list says nothing alone; add the first item.
    if sentence.ends_with(':') && sentence.chars().count() < 40 {
        let rest = text
            .split_once(sentence.trim_end_matches(':'))
            .map(|(_, rest)| rest.trim_start_matches(':'))
            .unwrap_or_default();
        let next = first_sentence(rest);
        if !next.is_empty() {
            sentence = format!("{sentence} {next}");
        }
    }
    bounded(&sentence, 180)
}

/// `text` when it fits in `limit` characters; otherwise cut after its last
/// clause or word that fits, and end with an ellipsis.
fn bounded(text: &str, limit: usize) -> String {
    let Some((cutoff, _)) = text.char_indices().nth(limit) else {
        return text.to_string();
    };
    let prefix = &text[..cutoff];
    let clause = ["; ", " — ", " - ", ": ", ", ", " ("]
        .iter()
        .filter_map(|separator| prefix.rfind(separator))
        .max()
        .filter(|end| prefix[..*end].chars().count() >= limit / 2);
    let end = clause.unwrap_or_else(|| prefix.rfind(char::is_whitespace).unwrap_or(prefix.len()));
    format!(
        "{}…",
        prefix[..end].trim_end_matches([',', ';', ':', ' ', '-', '—', '('])
    )
}

/// The first sentence of the first prose paragraph.
fn first_sentence(text: &str) -> String {
    let paragraph = first_paragraph(text);
    match sentence_end(&paragraph) {
        Some(end) => paragraph[..end].to_string(),
        None => paragraph,
    }
}

/// The first prose paragraph, in plain text on one line: code, tables,
/// headings, and markdown markup are skipped. A list item is a paragraph.
fn first_paragraph(text: &str) -> String {
    let text = without_paste_markers(text);
    let mut paragraph = String::new();
    let mut heading = None;
    let mut in_code = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code = !in_code;
            if !paragraph.is_empty() {
                break;
            }
            continue;
        }
        if in_code {
            continue;
        }
        let rule =
            !trimmed.is_empty() && trimmed.chars().all(|character| "-*_= ".contains(character));
        if trimmed.is_empty() || trimmed.starts_with('|') || rule {
            if !paragraph.is_empty() {
                break;
            }
            continue;
        }
        if trimmed.starts_with('#') {
            if !paragraph.is_empty() {
                break;
            }
            heading.get_or_insert_with(|| plain_inline(trimmed.trim_start_matches('#')));
            continue;
        }
        let item = list_item(trimmed);
        if item.is_some() && !paragraph.is_empty() {
            break;
        }
        let content = plain_inline(item.unwrap_or(trimmed).trim_start_matches('>').trim());
        if content.is_empty() {
            continue;
        }
        if !paragraph.is_empty() {
            paragraph.push(' ');
        }
        paragraph.push_str(&content);
        if item.is_some() {
            break;
        }
    }
    if paragraph.is_empty() {
        paragraph = heading.unwrap_or_default();
    }
    paragraph.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn list_item(line: &str) -> Option<&str> {
    if let Some(rest) = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .or_else(|| line.strip_prefix("+ "))
    {
        return Some(rest);
    }
    let digits = line.chars().take_while(char::is_ascii_digit).count();
    (digits > 0)
        .then(|| &line[digits..])
        .and_then(|rest| rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")))
}

/// Markdown emphasis, code spans, and links reduced to their text.
fn plain_inline(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(open) = rest.find('[') {
        let link = rest[open..].find("](").and_then(|middle| {
            let close = rest[open + middle..].find(')')?;
            Some((open + middle, open + middle + close))
        });
        let Some((middle, close)) = link else {
            break;
        };
        plain.push_str(&rest[..open]);
        plain.push_str(&rest[open + 1..middle]);
        rest = &rest[close + 1..];
    }
    plain.push_str(rest);
    plain
        .replace("**", "")
        .replace("__", "")
        .replace('`', "")
        .trim()
        .to_string()
}

/// Where the first sentence of `text` ends: after a full stop, question
/// mark, or exclamation mark followed by a space and a capital, digit, or
/// opening mark, and not after a common abbreviation.
fn sentence_end(text: &str) -> Option<usize> {
    const ABBREVIATIONS: &[&str] = &["e.g", "i.e", "etc", "vs", "approx", "incl", "no"];
    let characters = text.char_indices().collect::<Vec<_>>();
    for (position, &(index, character)) in characters.iter().enumerate() {
        if !matches!(character, '.' | '!' | '?') {
            continue;
        }
        let end = index + character.len_utf8();
        let Some(&(_, space)) = characters.get(position + 1) else {
            return Some(end);
        };
        if !space.is_whitespace() {
            continue;
        }
        let Some(&(_, next)) = characters.get(position + 2) else {
            return Some(end);
        };
        if !(next.is_uppercase() || next.is_ascii_digit() || "\"'(`*[".contains(next)) {
            continue;
        }
        let word = text[..index]
            .rsplit(char::is_whitespace)
            .next()
            .unwrap_or_default()
            .to_lowercase();
        if character == '.' && ABBREVIATIONS.contains(&word.trim_start_matches('(')) {
            continue;
        }
        return Some(end);
    }
    None
}

#[derive(Clone)]
struct SeenPane {
    title: Option<String>,
    state: libslop::PaneState,
    request: u64,
    reply: u64,
    complete: bool,
    failed: bool,
}

#[derive(Default)]
struct SeenClient {
    panes: HashMap<String, SeenPane>,
    used: u64,
}

/// What each client saw in its previous overview, so the next one can mark
/// what changed. Kept in memory for the most recent clients only.
#[derive(Clone, Default)]
struct OverviewSeen(Arc<Mutex<(u64, OverviewSeenMap)>>);
type OverviewSeenMap = HashMap<(u64, Option<String>), SeenClient>;

struct OverviewChanges {
    first: bool,
    panes: Vec<Vec<&'static str>>,
    closed: Vec<Value>,
}

impl OverviewSeen {
    const CLIENTS: usize = 32;

    /// Compare `briefs` with what `client` saw last and remember them. When
    /// `every_pane` is false only the listed panes are updated and none are
    /// reported closed.
    fn compare(
        &self,
        client: (u64, Option<String>),
        briefs: &[OverviewBrief],
        every_pane: bool,
    ) -> OverviewChanges {
        let mut guard = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let (clock, clients) = &mut *guard;
        *clock += 1;
        if !clients.contains_key(&client) && clients.len() >= Self::CLIENTS {
            let oldest = clients
                .iter()
                .min_by_key(|(_, seen)| seen.used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                clients.remove(&oldest);
            }
        }
        let first = !clients.contains_key(&client);
        let seen = clients.entry(client).or_default();
        seen.used = *clock;
        let panes = briefs
            .iter()
            .map(|brief| {
                if first {
                    Vec::new()
                } else {
                    overview_changes(seen.panes.get(&brief.pane_id), brief)
                }
            })
            .collect();
        let mut closed = Vec::new();
        if every_pane {
            let live = briefs
                .iter()
                .map(|brief| brief.pane_id.as_str())
                .collect::<std::collections::HashSet<_>>();
            closed = seen
                .panes
                .iter()
                .filter(|(pane_id, _)| !live.contains(pane_id.as_str()))
                .map(|(pane_id, pane)| json!({ "pane_id": pane_id, "title": pane.title }))
                .collect();
            seen.panes.clear();
        }
        for brief in briefs {
            seen.panes.insert(
                brief.pane_id.clone(),
                SeenPane {
                    title: brief.title.clone(),
                    state: brief.state.clone(),
                    request: brief.request,
                    reply: brief.reply,
                    complete: brief.complete,
                    failed: brief.failed,
                },
            );
        }
        OverviewChanges {
            first,
            panes,
            closed,
        }
    }
}

fn overview_changes(previous: Option<&SeenPane>, brief: &OverviewBrief) -> Vec<&'static str> {
    let Some(previous) = previous else {
        return vec!["new_agent"];
    };
    let mut changed = Vec::new();
    if brief.request != previous.request {
        changed.push("new_task");
    }
    if brief.failed && !previous.failed {
        changed.push("failed");
    } else if brief.complete && (!previous.complete || brief.reply != previous.reply) {
        changed.push("finished");
    } else if brief.reply != previous.reply
        && brief.reply != 0
        && !matches!(
            brief.state,
            libslop::PaneState::Busy | libslop::PaneState::BootingUp
        )
    {
        changed.push("new_reply");
    }
    if changed.is_empty() && brief.state != previous.state {
        changed.push("state_changed");
    }
    changed
}

fn preferred_mcp_pane_id(panes: Vec<libslop::PaneInfo>, recent: &[String]) -> Option<String> {
    let priority = |pane: &libslop::PaneInfo| {
        let used = recent
            .iter()
            .position(|pane_id| pane_id == &pane.pane_id)
            .map_or(0, |index| recent.len() - index);
        (
            used,
            pane.last_active,
            pane.created_at,
            pane.pane_id.clone(),
        )
    };
    panes
        .into_iter()
        .filter(|pane| pane.tags.iter().any(|tag| tag == MCP_PANE_TAG))
        .max_by(|left, right| priority(left).cmp(&priority(right)))
        .map(|pane| pane.pane_id)
}

fn preferred_existing_pane_id(panes: Vec<libslop::PaneInfo>, recent: &[String]) -> Option<String> {
    for pane_id in recent {
        if panes.iter().any(|pane| &pane.pane_id == pane_id) {
            return Some(pane_id.clone());
        }
    }
    preferred_mcp_pane_id(panes, recent)
}

fn compact_grave(entry: &libslop::GraveEntry) -> Value {
    let mut record = json!({
        "grave_id": entry.grave_id,
        "destroyed_at": entry.destroyed_at,
        "cause": entry.cause,
        "pane_id": entry.pane.pane_id,
        "backend": entry.pane.backend,
        "account": entry.pane.account,
        "title": entry.pane.pane_title,
        "working_dir": entry.pane.working_dir,
        "revived_at": entry.revived_at,
        "revived_as": entry.revived_as,
    });
    add_provider_attributes(&mut record, &entry.pane);
    record
}

fn closed_agent(entry: &libslop::GraveEntry, now_secs: u64) -> Value {
    let mut record = json!({
        "grave_id": entry.grave_id,
        "pane_id": entry.pane.pane_id,
        "title": entry.pane.pane_title,
        "backend": entry.pane.backend,
        "account": entry.pane.account,
        "working_dir": entry.pane.working_dir,
        "closed_at_unix_ms": entry.destroyed_at.saturating_mul(1000),
        "closed_ago": elapsed_phrase(now_secs.saturating_sub(entry.destroyed_at)),
        "cause": entry.cause,
    });
    add_provider_attributes(&mut record, &entry.pane);
    record
}

/// Every query term occurs in the title or working directory, ignoring case.
fn closed_agent_matches(entry: &libslop::GraveEntry, terms: &[String]) -> bool {
    let haystack = format!(
        "{} {}",
        entry.pane.pane_title.as_deref().unwrap_or_default(),
        entry.pane.working_dir.as_deref().unwrap_or_default()
    )
    .to_lowercase();
    terms.iter().all(|term| haystack.contains(term.as_str()))
}

fn elapsed_phrase(seconds: u64) -> String {
    let (count, unit) = match seconds {
        0..60 => return "just now".into(),
        60..3_600 => (seconds / 60, "minute"),
        3_600..86_400 => (seconds / 3_600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

/// The grave named by grave_id (full or unique prefix), else the newest grave
/// of the pane_id the agent had. When both are given they must agree.
fn select_closed_agent<'a>(
    graves: &'a [libslop::GraveEntry],
    grave_id: Option<&str>,
    pane_id: Option<&str>,
) -> Result<&'a libslop::GraveEntry, McpError> {
    let unknown = |target: String| {
        actionable_invalid_params(
            "unknown_closed_agent",
            format!(
                "No closed agent matches {target}. Call list_closed_agents and copy the grave_id of the agent to recover."
            ),
            Some("list_closed_agents"),
            Vec::new(),
        )
    };
    let selected = match grave_id {
        Some(grave_id) => {
            if let Some(exact) = graves.iter().find(|grave| grave.grave_id == grave_id) {
                exact
            } else {
                let matches = graves
                    .iter()
                    .filter(|grave| grave.grave_id.starts_with(grave_id))
                    .collect::<Vec<_>>();
                match matches.as_slice() {
                    [] => return Err(unknown(format!("grave_id {grave_id:?}"))),
                    [only] => *only,
                    _ => {
                        return Err(actionable_invalid_params(
                            "ambiguous_grave_id",
                            format!(
                                "grave_id {grave_id:?} matches {} closed agents. Copy the full grave_id from list_closed_agents.",
                                matches.len()
                            ),
                            Some("list_closed_agents"),
                            Vec::new(),
                        ));
                    }
                }
            }
        }
        None => {
            let pane_id = pane_id.unwrap_or_default();
            graves
                .iter()
                .find(|grave| grave.pane.pane_id == pane_id)
                .ok_or_else(|| unknown(format!("pane_id {pane_id}")))?
        }
    };
    if let Some(pane_id) = pane_id
        && selected.pane.pane_id != pane_id
    {
        return Err(invalid_argument(format!(
            "grave_id {} belongs to the agent closed in pane {}, not {pane_id}; pass only grave_id",
            selected.grave_id, selected.pane.pane_id
        )));
    }
    Ok(selected)
}

fn recovered_agent(
    grave: &libslop::GraveEntry,
    live: &libslop::PaneInfo,
    already_open: bool,
    ready: bool,
) -> Value {
    let title = live
        .pane_title
        .clone()
        .or_else(|| grave.pane.pane_title.clone());
    let pane_id = &live.pane_id;
    let mut record = json!({
        "pane_id": pane_id,
        "recovered_from_pane_id": grave.pane.pane_id,
        "grave_id": grave.grave_id,
        "title": title,
        "backend": live.backend,
        "account": live.account,
        "working_dir": live.working_dir.clone().or_else(|| grave.pane.working_dir.clone()),
        "already_open": already_open,
        "ready": ready,
        "state": live.state,
    });
    add_provider_attributes(&mut record, live);
    record
}

struct ReplySnapshot {
    reply: Option<String>,
    explicit_complete: bool,
    failure: Option<Value>,
}

fn reply_event_filters(pane_id: &str) -> Vec<libslop::EventFilter> {
    vec![
        libslop::EventFilter {
            source: Some("transcript".into()),
            pane_id: Some(pane_id.into()),
            ..Default::default()
        },
        libslop::EventFilter {
            source: Some("slopd".into()),
            event_type: Some("DetailedStateChange".into()),
            pane_id: Some(pane_id.into()),
            ..Default::default()
        },
        libslop::EventFilter {
            source: Some("slopd".into()),
            event_type: Some("PaneDestroyed".into()),
            pane_id: Some(pane_id.into()),
            ..Default::default()
        },
        libslop::EventFilter {
            source: Some("hook".into()),
            event_type: Some("StopFailure".into()),
            pane_id: Some(pane_id.into()),
            ..Default::default()
        },
    ]
}

fn reply_snapshot(records: &[libslop::Record]) -> ReplySnapshot {
    let last_user = records.iter().rposition(|record| {
        conversation_role(record) == Some("user")
            && transcript_text(&record.payload).is_some_and(|text| !internal_text(&text))
    });
    let Some(last_user) = last_user else {
        return ReplySnapshot {
            reply: None,
            explicit_complete: false,
            failure: None,
        };
    };
    reply_snapshot_from(records, last_user)
}

/// The reply to `prompt`, searched for in records that all follow the point
/// where it was sent.
fn request_reply_snapshot(records: &[libslop::Record], prompt: &str) -> ReplySnapshot {
    let matching_user = records.iter().position(|record| {
        prompt_record(record)
            && transcript_text(&record.payload).is_some_and(|text| same_prompt(&text, prompt))
    });
    let Some(matching_user) = matching_user else {
        return ReplySnapshot {
            reply: None,
            explicit_complete: false,
            failure: None,
        };
    };
    reply_snapshot_from(records, matching_user)
}

fn reply_snapshot_from(records: &[libslop::Record], user_index: usize) -> ReplySnapshot {
    let mut reply = None;
    let mut chunks = String::new();
    let mut explicit_complete = false;
    let mut failure = None;
    for record in records.iter().skip(user_index + 1) {
        if record.event_type == "turn_failed" {
            failure = Some(record.payload.clone());
            explicit_complete = false;
            continue;
        }
        if record.event_type == "turn_completed" {
            failure = None;
            explicit_complete = true;
            break;
        }
        if prompt_record(record) {
            let retry_continuation = failure.is_some()
                && transcript_text(&record.payload)
                    .is_some_and(|text| text.trim().eq_ignore_ascii_case("continue"));
            if retry_continuation {
                failure = None;
                explicit_complete = false;
                continue;
            }
            if reply.is_some() || failure.is_some() {
                break;
            }
        }
        if conversation_role(record) != Some("assistant") || progress_record(record) {
            continue;
        }
        let Some(text) = transcript_text(&record.payload) else {
            continue;
        };
        if record.event_type == "agent_message_chunk" {
            chunks.push_str(&text);
            reply = Some(chunks.clone());
        } else {
            reply = Some(text);
        }
        if record.payload.get("phase").and_then(Value::as_str) == Some("final_answer") {
            failure = None;
            explicit_complete = true;
            break;
        }
    }
    ReplySnapshot {
        reply,
        explicit_complete,
        failure,
    }
}

fn failure_retry_scheduled(payload: &Value) -> Option<bool> {
    payload.get("retry_scheduled").and_then(Value::as_bool)
}

fn failure_retryable(payload: &Value) -> bool {
    payload
        .get("retryable")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn reply_failure_message(payload: &Value) -> String {
    let code = payload
        .get("error_code")
        .and_then(Value::as_str)
        .unwrap_or("turn_failed");
    let message = payload
        .pointer("/error/message")
        .or_else(|| payload.get("error"))
        .and_then(Value::as_str)
        .filter(|message| !message.is_empty())
        .unwrap_or("the underlying agent turn failed");
    format!("underlying agent turn failed ({code}): {message}")
}

fn event_starts_retry(record: &libslop::Record) -> bool {
    if record.source == "slopd" && record.event_type == "DetailedStateChange" {
        return record
            .payload
            .get("detailed_state")
            .and_then(Value::as_str)
            .is_some_and(|state| state.starts_with("busy_"));
    }
    record.source == "transcript"
        && conversation_role(record) == Some("user")
        && transcript_text(&record.payload)
            .is_some_and(|text| text.trim().eq_ignore_ascii_case("continue"))
}

fn simple_record(record: &libslop::Record) -> Option<Value> {
    let role = conversation_role(record)?;
    if progress_record(record) {
        return None;
    }
    let text = transcript_text(&record.payload)?;
    if role == "user" && internal_text(&text) {
        return None;
    }
    let text = if role == "user" {
        without_paste_markers(&text)
    } else {
        text
    };
    Some(json!({ "role": role, "text": text }))
}

fn conversation_role(record: &libslop::Record) -> Option<&'static str> {
    match record.event_type.as_str() {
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
fn prompt_record(record: &libslop::Record) -> bool {
    conversation_role(record) == Some("user")
        && record.payload.get("toolUseResult").is_none()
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

/// Whether a recorded prompt is the one slopd-mcp sent. Claude Code records
/// a pasted prompt wrapped in `<pasted_content id="…">…</pasted_content id="…">`
/// and may re-flow whitespace, so compare text with both removed.
fn same_prompt(recorded: &str, prompt: &str) -> bool {
    fn normalized(text: &str) -> String {
        without_paste_markers(text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
    normalized(recorded) == normalized(prompt)
}

/// A prompt as the user wrote it, without the paste markers Claude Code
/// records around pasted text, so callers never see or speak them.
fn without_paste_markers(text: &str) -> String {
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

pub(crate) fn latest_reply_text(records: &[libslop::Record]) -> Option<String> {
    reply_snapshot(records).reply
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Format Unix milliseconds as an RFC 3339 UTC timestamp (YYYY-MM-DDTHH:MM:SS.mmmZ).
fn format_rfc3339_utc(unix_ms: u64) -> String {
    let total_secs = unix_ms / 1000;
    let millis = unix_ms % 1000;
    let days = (total_secs / 86_400) as i64;
    let secs_of_day = total_secs % 86_400;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn progress_record(record: &libslop::Record) -> bool {
    record.payload.get("phase").and_then(Value::as_str) == Some("commentary")
        || agy_tool_calls(&record.payload).is_some()
}

/// The tool calls of an agy model step. slopd passes agy's transcript steps
/// through with their own fields; a `PLANNER_RESPONSE` that calls tools is
/// work in progress, and any text on it is commentary, not the reply.
fn agy_tool_calls(payload: &Value) -> Option<&[Value]> {
    if payload.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
        return None;
    }
    payload
        .get("tool_calls")?
        .as_array()
        .map(Vec::as_slice)
        .filter(|calls| !calls.is_empty())
}

/// What an agy model step is doing, in a few words per tool call: agy's own
/// `toolSummary`, the current step of an `update_steps` plan, else the tool
/// name and its file, command, query or prompt.
fn agy_activity(payload: &Value) -> Option<String> {
    let activities: Vec<String> = agy_tool_calls(payload)?
        .iter()
        .filter_map(agy_tool_activity)
        .collect();
    (!activities.is_empty()).then(|| activities.join("; "))
}

fn agy_tool_activity(call: &Value) -> Option<String> {
    let name = call.get("name")?.as_str()?;
    let args = call.get("args");
    let arg = |key: &str| {
        args.and_then(|args| args.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    if let Some(summary) = arg("toolSummary") {
        return Some(summary.to_string());
    }
    if name == "update_steps"
        && let Some(steps) = args
            .and_then(|args| args.get("steps"))
            .and_then(Value::as_array)
        && let Some((index, title)) = steps.iter().enumerate().find_map(|(index, step)| {
            (step.get("status").and_then(Value::as_str) == Some("in_progress"))
                .then(|| step.get("title").and_then(Value::as_str))
                .flatten()
                .map(|title| (index, title))
        })
    {
        return Some(format!("Step {}/{}: {title}", index + 1, steps.len()));
    }
    let detail = ["CommandLine", "Path", "query", "Prompt", "Action"]
        .into_iter()
        .find_map(arg)
        .and_then(|detail| detail.lines().next());
    Some(match detail {
        Some(detail) => format!("{name} {detail}"),
        None => name.to_string(),
    })
}

fn internal_text(text: &str) -> bool {
    let text = text.trim_start();
    text.starts_with("# AGENTS.md instructions")
        || text.starts_with("<environment_context>")
        || text.starts_with("<permissions instructions>")
}

fn compact_record(record: &libslop::Record) -> Value {
    json!({
        "cursor": record.cursor,
        "type": record.event_type,
        "text": transcript_text(&record.payload),
    })
}

fn transcript_text(payload: &Value) -> Option<String> {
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
    .or_else(|| agy_activity(payload))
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
        Value::Object(object) => object
            .get("text")
            .and_then(text_value)
            .or_else(|| object.get("content").and_then(text_value)),
        _ => None,
    }
}

fn pane_filters(arguments: Option<&Map<String, Value>>) -> Result<Vec<(String, String)>, McpError> {
    let mut filters = Vec::new();
    if let Some(tag) = optional_string(arguments, "tag") {
        libslop::tag_option_name(&tag).map_err(invalid_argument)?;
        filters.push(("tag".into(), tag));
    }
    if let Some(backend) = optional_string(arguments, "backend") {
        parse_backend(&backend).map_err(invalid_argument)?;
        filters.push(("backend".into(), backend));
    }
    if let Some(account) = optional_string(arguments, "account") {
        filters.push(("account".into(), account));
    }
    Ok(filters)
}

/// The optional `model` for a new agent, validated so it can only ever become
/// the value of the agent CLI's `--model` flag, never another flag.
fn agent_model(arguments: Option<&Map<String, Value>>) -> Result<Option<String>, McpError> {
    let model = match arguments.and_then(|arguments| arguments.get("model")) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(model)) if model.is_empty() => return Ok(None),
        Some(Value::String(model)) => model.trim(),
        Some(other) => {
            return Err(invalid_argument(format!(
                "model must be a string, got {other}"
            )));
        }
    };
    if model.is_empty() || model.starts_with('-') || model.chars().any(char::is_whitespace) {
        return Err(invalid_argument(format!(
            "invalid model {model:?}: expected a model name such as haiku, without spaces or a leading '-'"
        )));
    }
    Ok(Some(model.to_string()))
}

/// The optional reasoning `effort` for a new agent, lowercased. Which levels
/// are valid depends on the backend; see `effort_args`.
fn agent_effort(arguments: Option<&Map<String, Value>>) -> Result<Option<String>, McpError> {
    match arguments.and_then(|arguments| arguments.get("effort")) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(effort)) if effort.trim().is_empty() => Ok(None),
        Some(Value::String(effort)) => Ok(Some(effort.trim().to_ascii_lowercase())),
        Some(other) => Err(invalid_argument(format!(
            "effort must be a string, got {other}"
        ))),
    }
}

/// Launch flags for `effort` on `backend`. Validated here because neither CLI
/// rejects a bad level at launch: Claude warns and falls back to its default,
/// and Codex sends the value to the API, failing only on the first turn.
fn effort_args(backend: libslop::Backend, effort: &str) -> Result<Vec<String>, String> {
    let (levels, args): (&[&str], Vec<String>) = match backend {
        libslop::Backend::Claude => (
            &["low", "medium", "high", "xhigh", "max"],
            vec!["--effort".to_string(), effort.to_string()],
        ),
        libslop::Backend::Codex => (
            &["none", "minimal", "low", "medium", "high", "xhigh", "max"],
            vec!["-c".to_string(), format!("model_reasoning_effort={effort}")],
        ),
        libslop::Backend::Agy => (
            &["low", "medium", "high", "xhigh", "max"],
            vec!["--effort".to_string(), effort.to_string()],
        ),
        other => {
            return Err(format!(
                "effort is not supported for the {} backend; omit effort",
                other.canonical_executable()
            ));
        }
    };
    if !levels.contains(&effort) {
        return Err(format!(
            "effort {effort:?} is not valid for the {} backend; expected one of {}",
            backend.canonical_executable(),
            levels.join(", ")
        ));
    }
    Ok(args)
}

fn validate_tag(raw: &str, limits: TagLimits) -> Result<String, McpError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > limits.max_tag_length {
        return Err(invalid_argument(format!(
            "tag must be 1..={} bytes after trimming",
            limits.max_tag_length
        )));
    }
    libslop::tag_option_name(trimmed).map_err(invalid_argument)?;
    Ok(trimmed.to_string())
}

fn optional_pane_ids(arguments: Option<&Map<String, Value>>) -> Result<Vec<String>, McpError> {
    let mut ids = optional_string_array(arguments, "pane_ids")?;
    if let Some(single) = optional_string(arguments, "pane_id")
        && !ids.contains(&single)
    {
        ids.push(single);
    }
    if ids.len() > 100 {
        return Err(invalid_argument(
            "at most 100 pane_ids may be passed at once",
        ));
    }
    for id in &ids {
        if !valid_pane_id(id) {
            return Err(invalid_argument(format!(
                "invalid pane_id {id:?}; expected \"%<digits>\" or \"<provider>:<id>\""
            )));
        }
    }
    Ok(ids)
}

fn scope_agent_json(pane: &libslop::PaneInfo) -> Value {
    json!({
        "pane_id": pane.pane_id,
        "title": pane.pane_title,
        "state": pane.state,
        "backend": pane.backend,
        "account": pane.account,
        "tags": pane.tags,
    })
}

fn scope_summary_json(name: &str, panes: &[libslop::PaneInfo]) -> Value {
    let matching: Vec<libslop::PaneInfo> = panes
        .iter()
        .filter(|pane| matches_scope(name, &pane.tags))
        .cloned()
        .collect();
    let state_counts = pane_state_counts(&matching);
    let agents: Vec<Value> = matching.iter().map(scope_agent_json).collect();
    json!({
        "name": name,
        "events_resource_uri": scope_events_uri(name),
        "live_count": matching.len(),
        "state_counts": state_counts,
        "agents": agents,
    })
}

fn event_matches_scope(event: &Value, scope: &str) -> bool {
    let tags: Vec<String> = event
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    matches_scope(scope, &tags)
}

fn filtered_events_snapshot(mut snapshot: Value, uri: &str, scope: &str) -> Value {
    snapshot["resource_uri"] = json!(uri);
    snapshot["scope"] = json!(scope);
    if let Some(events) = snapshot.get_mut("events").and_then(Value::as_array_mut) {
        events.retain(|ev| event_matches_scope(ev, scope));
    }
    snapshot
}

fn creation_tags(
    arguments: Option<&Map<String, Value>>,
    limits: TagLimits,
) -> Result<Vec<String>, McpError> {
    let mut tags = optional_string_array(arguments, "tags")?
        .iter()
        .map(|tag| validate_tag(tag, limits))
        .collect::<Result<Vec<_>, _>>()?;
    if let Some(value) = arguments.and_then(|args| args.get("tag"))
        && !value.is_null()
    {
        let tag = value
            .as_str()
            .ok_or_else(|| invalid_argument("tag must be a string"))?;
        if !tag.trim().is_empty() {
            tags.push(validate_tag(tag, limits)?);
        }
    }
    tags.push(MCP_PANE_TAG.into());
    tags.sort();
    tags.dedup();
    if limits.max_tags != 0 && tags.len() - 1 > limits.max_tags {
        return Err(invalid_argument(format!(
            "tag and tags may contain at most {} distinct caller tags",
            limits.max_tags
        )));
    }
    Ok(tags)
}

fn creation_tags_with_scope(
    arguments: Option<&Map<String, Value>>,
    limits: TagLimits,
    scope: Option<&str>,
) -> Result<Vec<String>, McpError> {
    let mut tags = creation_tags(arguments, limits)?;
    if let Some(scope) = scope {
        tags.push(validate_tag(&scope_tag(scope), limits)?);
        tags.sort();
        tags.dedup();
    }
    Ok(tags)
}

fn agent_selector_key(
    arguments: Option<&Map<String, Value>>,
    pane_id: Option<&str>,
    scope: Option<&str>,
) -> String {
    let mut key = json!({
        "pane_id": pane_id,
        "tag": optional_string(arguments, "tag"),
        "backend": optional_string(arguments, "backend"),
        "account": optional_string(arguments, "account"),
    });
    // Preserve selectors persisted before scopes for unscoped follow-ups.
    if let Some(scope) = scope {
        key["scope"] = json!(scope);
    }
    key.to_string()
}

/// Reject contradictory `account` + `backend` pairs on provider-backed accounts
/// (such as `account="vm"` with `backend="agy"`, since worker VMs only run Claude).
fn check_provider_account_backend(
    accounts: &[libslop::AccountInfo],
    account_name: &str,
    requested_backend: libslop::Backend,
) -> Result<(), String> {
    if let Some(info) = accounts.iter().find(|info| info.name == account_name)
        && let Some(provider_name) = info.provider.as_deref()
        && info.backend != requested_backend
    {
        return Err(format!(
            "account {:?} (provider {:?}) only supports backend {}, not {}",
            info.name,
            provider_name,
            info.backend.canonical_executable(),
            requested_backend.canonical_executable(),
        ));
    }
    Ok(())
}

/// The account a new pane of `backend` runs under when no account is named:
/// the backend's `[default_accounts]` entry; else the default account when it
/// already runs that backend; else the account named after the backend, else
/// the first account configured for it. Without one the daemon flips the
/// default account, which keeps that account's executable when it is a wrapper.
fn account_for_backend(
    accounts: &[libslop::AccountInfo],
    backend: libslop::Backend,
) -> Option<String> {
    if let Some(info) = accounts
        .iter()
        .find(|info| info.backend_default && info.backend == backend)
    {
        return Some(info.name.clone());
    }
    let default = accounts
        .iter()
        .find(|info| info.is_default)
        .or_else(|| accounts.iter().find(|info| info.name == "default"));
    if default.is_some_and(|info| info.backend == backend) {
        return None;
    }
    let mut matching = accounts.iter().filter(|info| info.backend == backend);
    let first = matching.clone().next();
    matching
        .find(|info| info.name == backend.canonical_executable())
        .or(first)
        .map(|info| info.name.clone())
}

pub fn parse_backend(name: &str) -> Result<libslop::Backend, String> {
    match name {
        "claude" => Ok(libslop::Backend::Claude),
        "opencode" => Ok(libslop::Backend::Opencode),
        "codex" => Ok(libslop::Backend::Codex),
        "grok" => Ok(libslop::Backend::Grok),
        "agy" => Ok(libslop::Backend::Agy),
        other => Err(format!(
            "unknown backend {other:?}; expected claude, opencode, codex, grok, or agy"
        )),
    }
}

fn optional_string(arguments: Option<&Map<String, Value>>, key: &str) -> Option<String> {
    arguments?
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

fn required_string(arguments: Option<&Map<String, Value>>, key: &str) -> Result<String, McpError> {
    optional_string(arguments, key).ok_or_else(|| invalid_argument(format!("{key} is required")))
}

/// Like optional_string, but a value of another type is an error, not absent.
fn optional_text(
    arguments: Option<&Map<String, Value>>,
    key: &str,
) -> Result<Option<String>, McpError> {
    match arguments.and_then(|args| args.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone()).filter(|value| !value.is_empty())),
        Some(_) => Err(invalid_argument(format!("{key} must be a string"))),
    }
}

fn reject_unknown_arguments(
    arguments: Option<&Map<String, Value>>,
    tool: &str,
    allowed: &[&str],
) -> Result<(), McpError> {
    let unknown = arguments
        .into_iter()
        .flat_map(Map::keys)
        .find(|key| !allowed.contains(&key.as_str()));
    match unknown {
        Some(key) => Err(invalid_argument(format!(
            "{tool} does not accept {key}; it accepts only {}",
            allowed.join(" and ")
        ))),
        None => Ok(()),
    }
}

fn valid_pane_id(pane_id: &str) -> bool {
    libslop::is_valid_pane_id(pane_id)
}

fn value_type(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn optional_bool(
    arguments: Option<&Map<String, Value>>,
    key: &str,
) -> Result<Option<bool>, McpError> {
    match arguments.and_then(|args| args.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(invalid_argument(format!("{key} must be a boolean"))),
    }
}

fn optional_u64(
    arguments: Option<&Map<String, Value>>,
    key: &str,
) -> Result<Option<u64>, McpError> {
    match arguments.and_then(|args| args.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .ok_or_else(|| invalid_argument(format!("{key} must be a non-negative integer")))
            .map(Some),
        Some(_) => Err(invalid_argument(format!(
            "{key} must be a non-negative integer"
        ))),
    }
}

fn overview_context_limit(
    arguments: Option<&Map<String, Value>>,
    key: &str,
) -> Result<usize, McpError> {
    let value = optional_u64(arguments, key)?.unwrap_or(0);
    if value > OVERVIEW_CONTEXT_LIMIT {
        return Err(invalid_argument(format!(
            "{key} must be between 0 and {OVERVIEW_CONTEXT_LIMIT}; retry with a smaller value"
        )));
    }
    Ok(value as usize)
}

fn optional_i32(
    arguments: Option<&Map<String, Value>>,
    key: &str,
) -> Result<Option<i32>, McpError> {
    match arguments.and_then(|args| args.get(key)) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .ok_or_else(|| invalid_argument(format!("{key} must be a 32-bit integer")))
            .map(Some),
        Some(_) => Err(invalid_argument(format!("{key} must be an integer"))),
    }
}

fn parse_select(value: Option<&str>) -> Result<libslopctl::SelectMode, McpError> {
    match value.unwrap_or("one") {
        "one" => Ok(libslopctl::SelectMode::One),
        "any" => Ok(libslopctl::SelectMode::Any),
        "all" => Ok(libslopctl::SelectMode::All),
        other => Err(invalid_argument(format!(
            "unknown select mode {other:?}; expected one, any, or all"
        ))),
    }
}

fn optional_string_array(
    arguments: Option<&Map<String, Value>>,
    key: &str,
) -> Result<Vec<String>, McpError> {
    match arguments.and_then(|args| args.get(key)) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| invalid_argument(format!("{key} items must be strings")))
            })
            .collect(),
        Some(_) => Err(invalid_argument(format!(
            "{key} must be an array of strings"
        ))),
    }
}

fn slopd_error(error: libslopctl::Error) -> McpError {
    slopd_error_with_panes(error, Vec::new())
}

fn slopd_error_with_panes(error: libslopctl::Error, valid_panes: Vec<String>) -> McpError {
    let message = error.to_string();
    match error {
        libslopctl::Error::SelectError(_) => actionable_invalid_params(
            "invalid_selection",
            message,
            Some("list_panes"),
            valid_panes,
        ),
        libslopctl::Error::FilterError(_) => {
            actionable_invalid_params("invalid_filter", message, Some("list_panes"), valid_panes)
        }
        libslopctl::Error::Server(ref server_message)
            if server_message.contains("not managed by slopd")
                || server_message.contains("unknown pane") =>
        {
            actionable_invalid_params("unknown_pane_id", message, Some("list_panes"), valid_panes)
        }
        libslopctl::Error::Timeout => McpError::internal_error(
            message.clone(),
            Some(actionable_error(
                "slopd_timeout",
                message,
                Some("get_status"),
                valid_panes,
            )),
        ),
        libslopctl::Error::Io(_) | libslopctl::Error::ConnectionClosed => McpError::internal_error(
            message.clone(),
            Some(actionable_error(
                "slopd_unavailable",
                message,
                Some("get_status"),
                valid_panes,
            )),
        ),
        _ => McpError::internal_error(
            message.clone(),
            Some(actionable_error(
                "slopd_error",
                message,
                Some("get_status"),
                valid_panes,
            )),
        ),
    }
}

fn ok_json(value: Value) -> Result<CallToolResult, McpError> {
    Ok(CallToolResult::structured(value))
}

fn tool_error(message: impl Into<String>) -> Result<CallToolResult, McpError> {
    tool_json_error(json!({ "message": message.into() }))
}

fn tool_json_error(value: Value) -> Result<CallToolResult, McpError> {
    let mut object = value.as_object().cloned().unwrap_or_default();
    let message = object
        .remove("message")
        .or_else(|| object.remove("error"))
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "tool operation failed".to_string());
    object.insert("code".into(), json!("operation_failed"));
    object.insert("message".into(), json!(message));
    object.insert("retry_with".into(), Value::Null);
    object.insert("valid_panes".into(), json!([]));
    Ok(CallToolResult::structured_error(Value::Object(object)))
}

fn actionable_invalid_params(
    code: &str,
    message: String,
    retry_tool: Option<&str>,
    valid_panes: Vec<String>,
) -> McpError {
    McpError::invalid_params(
        message.clone(),
        Some(actionable_error(code, message, retry_tool, valid_panes)),
    )
}

fn invalid_argument(message: impl Into<String>) -> McpError {
    actionable_invalid_params("invalid_argument", message.into(), None, Vec::new())
}

fn internal_failure(message: impl Into<String>) -> McpError {
    let message = message.into();
    McpError::internal_error(
        message.clone(),
        Some(actionable_error(
            "slopd_error",
            message,
            Some("get_status"),
            Vec::new(),
        )),
    )
}

fn actionable_error(
    code: &str,
    message: String,
    retry_tool: Option<&str>,
    valid_panes: Vec<String>,
) -> Value {
    json!({
        "code": code,
        "message": message,
        "retry_with": retry_tool.map(|tool| json!({ "tool": tool, "arguments": {} })),
        "valid_panes": valid_panes,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        OverviewBrief, OverviewSeen, SlopdMcp, TranscriptPages, TranscriptTail,
        account_for_backend, brief, closed_agent, closed_agent_matches, effort_args,
        elapsed_phrase, expand_wait_transcripts, failure_retry_scheduled, latest_user_request,
        overview_brief, overview_pane, parse_backend, preferred_mcp_pane_id, recovered_agent,
        reply_failure_message, reply_record, reply_snapshot, request_reply_snapshot, same_prompt,
        select_closed_agent, simple_record, substantial_request, summary_sentence, task_label,
        transcript_text, valid_pane_id,
    };
    use serde_json::{Value, json};
    use std::collections::BTreeSet;

    fn transcript(cursor: u64, event_type: &str, payload: Value) -> libslop::Record {
        libslop::Record {
            cursor: Some(cursor),
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%87".into()),
            payload,
        }
    }

    /// The shape Claude Code 2.1.330 writes for a long prompt slopd typed in
    /// and the tool-using turn that answered it (pane %87, request 4903ab83).
    #[test]
    fn request_reply_matches_a_pasted_prompt_and_waits_past_tool_results() {
        let prompt = "Figure out how the pipeline works.\nKeep it short.";
        let records = [
            transcript(
                1726,
                "user",
                json!({"type": "user", "message": {"role": "user", "content":
                "\n\n<pasted_content id=\"32fb\">\nFigure out how the pipeline works.\nKeep it short.\n</pasted_content id=\"32fb\">\n"}}),
            ),
            transcript(
                1800,
                "assistant",
                json!({"message": {"role": "assistant", "content": [{"type": "thinking", "thinking": "..."}]}}),
            ),
            transcript(
                2000,
                "assistant",
                json!({"message": {"role": "assistant", "content": [{"type": "text", "text": "Reading the repo first."}]}}),
            ),
            transcript(
                2100,
                "assistant",
                json!({"message": {"role": "assistant", "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {}}]}}),
            ),
            transcript(
                2200,
                "user",
                json!({"type": "user", "toolUseResult": {"stdout": "src"}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "src"}]}}),
            ),
            transcript(
                2300,
                "user",
                json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": [{"type": "text", "text": "Base directory for this skill"}]}}),
            ),
            transcript(
                2400,
                "assistant",
                json!({"message": {"role": "assistant", "content": [{"type": "text", "text": "The picture you described is right."}]}}),
            ),
            transcript(
                2500,
                "system",
                json!({"type": "system", "subtype": "stop_hook_summary"}),
            ),
        ];
        let snapshot = request_reply_snapshot(&records, prompt);
        assert_eq!(
            snapshot.reply.as_deref(),
            Some("The picture you described is right.")
        );
        assert!(snapshot.failure.is_none());

        let other = request_reply_snapshot(&records, "a different prompt");
        assert!(other.reply.is_none());
    }

    #[test]
    fn overview_and_transcript_hide_paste_markers() {
        let records = [transcript(
            1,
            "user",
            json!({"message": {"role": "user", "content": "\n<pasted_content id=\"32fb\">\nCheck the picture.\n</pasted_content id=\"32fb\">\n"}}),
        )];
        assert_eq!(
            latest_user_request(&records).as_deref(),
            Some("Check the picture.")
        );
        assert_eq!(
            simple_record(&records[0]).unwrap()["text"],
            "Check the picture."
        );
    }

    #[test]
    fn same_prompt_ignores_paste_markers_and_whitespace_only() {
        assert!(same_prompt(
            "<pasted_content id=\"a1\">\nfix  the\nbug\n</pasted_content id=\"a1\">",
            "fix the bug"
        ));
        assert!(same_prompt(
            "please <pasted_content id=\"b\">fix it</pasted_content id=\"b\">",
            "please fix it"
        ));
        assert!(!same_prompt("fix the bug now", "fix the bug"));
    }

    /// A pager over a fixed transcript, newest page first, like ReadTranscript.
    /// It counts the pages read and how many records they returned.
    struct Pages(Vec<libslop::Record>, usize, usize);

    impl TranscriptPages for Pages {
        async fn page(
            &mut self,
            _pane_id: &str,
            before: Option<u64>,
            limit: u64,
        ) -> Result<Vec<libslop::Record>, String> {
            self.1 += 1;
            self.2 += self
                .0
                .iter()
                .filter(|record| before.is_none_or(|before| record.cursor.unwrap() < before))
                .count()
                .min(limit as usize);
            let older = self
                .0
                .iter()
                .filter(|record| before.is_none_or(|before| record.cursor.unwrap() < before))
                .cloned()
                .collect::<Vec<_>>();
            let skip = older.len().saturating_sub(limit as usize);
            Ok(older.into_iter().skip(skip).collect())
        }
    }

    /// Pane %86 finished with 614 records after its prompt, which a single
    /// 500-record read of the newest records no longer reached.
    #[tokio::test]
    async fn transcript_tail_keeps_the_prompt_of_a_long_turn() {
        let prompt = "add model selection";
        let mut records = vec![
            transcript(0, "mode", json!({"type": "mode"})),
            transcript(
                10,
                "user",
                json!({"message": {"role": "user", "content": prompt}}),
            ),
        ];
        for index in 2..614 {
            records.push(transcript(
                index * 10,
                "last-prompt",
                json!({"type": "last-prompt"}),
            ));
        }
        records.push(transcript(
            6140,
            "assistant",
            json!({"message": {"role": "assistant", "content": "done"}}),
        ));
        let mut pages = Pages(records, 0, 0);
        let mut tail = TranscriptTail::new(Some(0));
        tail.refresh(&mut pages, "%86").await.unwrap();
        assert_eq!(
            request_reply_snapshot(&tail.records, prompt)
                .reply
                .as_deref(),
            Some("done")
        );
        // Only the prompt and the reply are held, not the 612 records between.
        assert_eq!(tail.records.len(), 2);

        // Later refreshes read only what is new, in one small page, even when
        // the records since the reply are not held.
        for count in [20, 1] {
            for _ in 0..count {
                let cursor = pages.0.last().unwrap().cursor.unwrap() + 10;
                pages
                    .0
                    .push(transcript(cursor, "system", json!({"type": "system"})));
            }
            (pages.1, pages.2) = (0, 0);
            tail.refresh(&mut pages, "%86").await.unwrap();
            assert_eq!(tail.records.len(), 2);
        }
        assert_eq!((pages.1, pages.2), (1, 8));

        // An empty transcript at send time (no cursor) admits every record.
        let mut tail = TranscriptTail::new(None);
        tail.refresh(&mut pages, "%86").await.unwrap();
        assert_eq!(
            request_reply_snapshot(&tail.records, prompt)
                .reply
                .as_deref(),
            Some("done")
        );
        assert_eq!(tail.records.len(), 2);
    }

    /// Pane %223 took screenshots for hours while 41 requests to it were
    /// pending, and slopd-mcp held every screenshot once per request until
    /// earlyoom killed it at 13.6 GB.
    #[tokio::test]
    async fn transcript_tail_holds_text_not_tool_output() {
        let prompt = "play the next game";
        let screenshot = "A".repeat(1 << 20);
        let mut records = vec![transcript(
            10,
            "user",
            json!({"type": "user", "message": {"role": "user", "content": prompt}}),
        )];
        for step in 0..20u64 {
            let cursor = 100 + step * 10;
            records.push(transcript(
                cursor,
                "assistant",
                json!({"message": {"role": "assistant", "content": [{"type": "tool_use", "id": format!("t{step}"), "name": "Read", "input": {}}]}}),
            ));
            records.push(transcript(
                cursor + 5,
                "user",
                json!({"type": "user", "toolUseResult": {"file": {"base64": screenshot}}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": format!("t{step}"), "content": [{"type": "image", "source": {"type": "base64", "data": screenshot}}]}]}}),
            ));
        }
        records.push(transcript(
            400,
            "assistant",
            json!({"message": {"role": "assistant", "content": [{"type": "text", "text": "The game ran."}]}}),
        ));
        let mut pages = Pages(records, 0, 0);
        let mut tail = TranscriptTail::new(Some(0));
        tail.refresh(&mut pages, "%223").await.unwrap();
        let held = tail
            .records
            .iter()
            .map(|record| record.payload.to_string().len())
            .sum::<usize>();
        assert!(held < 1_000, "the tail holds {held} bytes of payload");
        assert_eq!(
            request_reply_snapshot(&tail.records, prompt)
                .reply
                .as_deref(),
            Some("The game ran.")
        );
    }

    /// `reply_record` drops and trims records without changing any reply.
    #[test]
    fn reply_records_keep_the_request_reply() {
        let message = |event_type: &str, payload: Value| libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload,
            cursor: Some(1),
        };
        let failure = json!({
            "error": {"message": "at capacity"},
            "error_code": "server_overloaded",
            "retryable": true,
            "retry_scheduled": true,
        });
        let transcripts = [
            vec![
                transcript(
                    1,
                    "user",
                    json!({"type": "user", "message": {"role": "user", "content":
                    "\n\n<pasted_content id=\"32fb\">\nquestion\n</pasted_content id=\"32fb\">\n"}}),
                ),
                transcript(
                    2,
                    "assistant",
                    json!({"message": {"role": "assistant", "content": [{"type": "thinking", "thinking": "..."}]}}),
                ),
                transcript(
                    3,
                    "assistant",
                    json!({"message": {"role": "assistant", "content": [{"type": "text", "text": "Reading first."}]}}),
                ),
                transcript(
                    4,
                    "user",
                    json!({"type": "user", "toolUseResult": {"stdout": "src"}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "src"}]}}),
                ),
                transcript(
                    5,
                    "user",
                    json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": [{"type": "text", "text": "question"}]}}),
                ),
                transcript(
                    6,
                    "assistant",
                    json!({"message": {"role": "assistant", "content": [{"type": "text", "text": "answer"}]}}),
                ),
                transcript(
                    7,
                    "user",
                    json!({"type": "user", "message": {"role": "user", "content": "next question"}}),
                ),
                transcript(
                    8,
                    "assistant",
                    json!({"message": {"role": "assistant", "content": "next answer"}}),
                ),
            ],
            vec![
                message("userMessage", json!({ "text": "question" })),
                message(
                    "agentMessage",
                    json!({ "text": "working", "phase": "commentary" }),
                ),
                message("turn_failed", failure.clone()),
                message("userMessage", json!({ "text": "continue" })),
                message(
                    "agentMessage",
                    json!({ "text": "answer", "phase": "final_answer" }),
                ),
            ],
            vec![
                message("userMessage", json!({ "text": "question" })),
                message("turn_failed", failure),
            ],
            vec![
                message(
                    "user_message_chunk",
                    json!({ "params": { "update": { "content": { "text": "question" } } } }),
                ),
                message(
                    "agent_message_chunk",
                    json!({ "params": { "update": { "content": { "text": "an" } } } }),
                ),
                message(
                    "agent_message_chunk",
                    json!({ "params": { "update": { "content": { "text": "swer" } } } }),
                ),
                message("turn_completed", json!({})),
            ],
            vec![
                message(
                    "message",
                    json!({ "role": "user", "parts": [{ "text": "question" }] }),
                ),
                message(
                    "message",
                    json!({ "role": "assistant", "parts": [{ "text": "answer" }] }),
                ),
            ],
        ];
        for records in transcripts {
            let kept = records
                .iter()
                .cloned()
                .filter_map(reply_record)
                .collect::<Vec<_>>();
            assert!(kept.len() <= records.len());
            for prompt in ["question", "next question", "continue", "missing"] {
                let full = request_reply_snapshot(&records, prompt);
                let trimmed = request_reply_snapshot(&kept, prompt);
                assert_eq!(full.reply, trimmed.reply, "{prompt}");
                assert_eq!(
                    full.explicit_complete, trimmed.explicit_complete,
                    "{prompt}"
                );
                assert_eq!(full.failure, trimmed.failure, "{prompt}");
            }
        }
    }

    #[test]
    fn a_backend_without_an_account_runs_under_that_backends_account() {
        use libslop::Backend::{Agy, Claude, Codex, Grok};
        let account = |name: &str, backend, is_default| libslop::AccountInfo {
            mcp: true,
            name: name.into(),
            backend,
            config_dir: None,
            is_default,
            backend_default: false,
            provider: None,
        };
        let accounts = [
            account("claude", Claude, true),
            account("codex-futpib", Codex, false),
            account("codex", Codex, false),
            account("agy", Agy, false),
        ];
        assert_eq!(account_for_backend(&accounts, Claude), None);
        assert_eq!(account_for_backend(&accounts, Agy).as_deref(), Some("agy"));
        assert_eq!(
            account_for_backend(&accounts, Codex).as_deref(),
            Some("codex")
        );
        assert_eq!(account_for_backend(&accounts, Grok), None);
        let accounts = [account("main", Claude, true), account("work", Agy, false)];
        assert_eq!(account_for_backend(&accounts, Agy).as_deref(), Some("work"));

        // [default_accounts] wins over the default account and the name.
        let mut roman = account("claude-roman", Claude, false);
        roman.backend_default = true;
        let accounts = [
            account("agy", Agy, true),
            account("claude", Claude, false),
            roman,
        ];
        assert_eq!(
            account_for_backend(&accounts, Claude).as_deref(),
            Some("claude-roman")
        );
        assert_eq!(account_for_backend(&accounts, Agy), None);
    }

    #[test]
    fn provider_account_rejects_mismatched_backend() {
        use libslop::Backend::{Agy, Claude};
        let accounts = [
            libslop::AccountInfo {
                mcp: true,
                name: "vm".into(),
                backend: Claude,
                config_dir: None,
                is_default: false,
                backend_default: false,
                provider: Some("vm".into()),
            },
            libslop::AccountInfo {
                mcp: true,
                name: "claude-roman.geints.c".into(),
                backend: Claude,
                config_dir: None,
                is_default: true,
                backend_default: true,
                provider: None,
            },
        ];
        let err = super::check_provider_account_backend(&accounts, "vm", Agy).unwrap_err();
        assert!(
            err.contains("only supports backend claude, not agy"),
            "got: {err}"
        );
        assert!(super::check_provider_account_backend(&accounts, "vm", Claude).is_ok());
        // Local non-provider accounts keep existing --backend override semantics.
        assert!(
            super::check_provider_account_backend(&accounts, "claude-roman.geints.c", Agy).is_ok()
        );
    }

    #[test]
    fn parse_backend_accepts_canonical_names() {
        assert_eq!(parse_backend("grok").unwrap(), libslop::Backend::Grok);
        assert_eq!(parse_backend("agy").unwrap(), libslop::Backend::Agy);
        assert_eq!(
            effort_args(libslop::Backend::Agy, "xhigh").unwrap(),
            ["--effort", "xhigh"]
        );
        assert!(effort_args(libslop::Backend::Agy, "minimal").is_err());
        assert!(parse_backend("claude-code").is_err());
    }

    #[test]
    fn overview_snippets_are_compact() {
        let text = "word ".repeat(200);
        let snippet = brief(&text);
        assert!(snippet.chars().count() <= 400);
        assert!(!snippet.ends_with('…'));
        assert!(!snippet.contains("  "));

        let text = format!("{} done. {}", "x".repeat(150), "later ".repeat(100));
        assert_eq!(brief(&text), format!("{} done.", "x".repeat(150)));
    }

    #[test]
    fn overview_finds_the_latest_useful_request_in_a_page() {
        let record = |event_type: &str, text: &str| libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload: json!({ "text": text }),
            cursor: Some(1),
        };
        let records = [
            record("userMessage", "older"),
            record("userMessage", "# AGENTS.md instructions\ninternal"),
            record("userMessage", "current request"),
            record("toolCall", "ignored"),
        ];
        assert_eq!(
            latest_user_request(&records).as_deref(),
            Some("current request")
        );
    }

    #[test]
    fn overview_resolves_references_and_exposes_bounded_progress() {
        let record = |event_type: &str, payload: Value| libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload,
            cursor: Some(1),
        };
        let records = [
            record(
                "userMessage",
                json!({ "text": "Which design should we use?" }),
            ),
            record(
                "agentMessage",
                json!({ "text": "Option 4 is the lifecycle coordinator.", "phase": "final_answer" }),
            ),
            record(
                "user_message_chunk",
                json!({ "params": { "update": { "content": { "text": "do option " } } } }),
            ),
            record(
                "user_message_chunk",
                json!({ "params": { "update": { "content": { "text": "4" } } } }),
            ),
            record(
                "agentMessage",
                json!({ "text": "Implementing lifecycle events.", "phase": "commentary" }),
            ),
            record("toolCall", json!({ "name": "exec" })),
            record(
                "agentMessage",
                json!({ "text": "Testing reaction aggregation.", "phase": "commentary" }),
            ),
        ];
        let pane = libslop::PaneInfo {
            pane_id: "%1".into(),
            created_at: 1,
            last_active: 1,
            session_id: None,
            parent_pane_id: None,
            tags: Vec::new(),
            state: libslop::PaneState::Busy,
            detailed_state: libslop::PaneDetailedState::BusyToolUse,
            working_dir: Some("/work".into()),
            transcript_path: None,
            account: "codex".into(),
            backend: libslop::Backend::Codex,
            pane_title: None,
            provider_attributes: None,
        };

        let overview = overview_pane(&pane, &records, 1, 1, None);
        assert_eq!(overview["last_request_excerpt"], "do option 4");
        assert_eq!(
            overview["task_context_excerpt"],
            "Option 4 is the lifecycle coordinator."
        );
        assert_eq!(
            overview["current_activity_excerpt"],
            "Testing reaction aggregation."
        );
        assert_eq!(overview["latest_tool_name"], "exec");
        assert_eq!(overview["context_before"][0]["kind"], "reply");
        assert_eq!(
            overview["context_after"][0]["text"],
            "Testing reaction aggregation."
        );
        assert_eq!(overview["more_before"], true);
        assert_eq!(overview["more_after"], true);
    }

    /// agy steps reach slopd-mcp as slopd decodes them: prompts as `user`,
    /// model steps with text as `assistant`, other steps under agy's own type
    /// with agy's fields. Shapes as written by agy 1.5.20.
    #[test]
    fn agy_model_steps_show_activity_tools_and_replies() {
        let record = |event_type: &str, payload: Value| libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload,
            cursor: Some(1),
        };
        let mut records = vec![
            record(
                "user",
                json!({ "type": "USER_INPUT", "text": "Fix the call",
                        "content": "<USER_REQUEST>\nFix the call\n</USER_REQUEST>" }),
            ),
            record(
                "PLANNER_RESPONSE",
                json!({ "type": "PLANNER_RESPONSE", "thinking": "Plan the fix.",
                        "tool_calls": [{ "name": "update_steps", "args": { "steps": [
                            { "status": "done", "title": "Find the cause" },
                            { "status": "in_progress", "title": "Add health checks" },
                            { "status": "pending", "title": "Verify" }
                        ] } }] }),
            ),
            record(
                "GENERIC",
                json!({ "type": "GENERIC", "status": "DONE", "content": "Updated steps" }),
            ),
            record(
                "assistant",
                json!({ "type": "PLANNER_RESPONSE", "content": "Found it: the app crashed.",
                        "text": "Found it: the app crashed.",
                        "tool_calls": [{ "name": "read_file", "args": { "Path": "/a.kt" } }] }),
            ),
            record(
                "PLANNER_RESPONSE",
                json!({ "type": "PLANNER_RESPONSE", "tool_calls": [
                    { "name": "read_file", "args": { "Path": "/b.kt" } },
                    { "name": "run_command", "args": { "CommandLine": "node t.mjs",
                                                       "toolSummary": "Run the stall test" } }
                ] }),
            ),
        ];
        let mut pane = ready_pane(None);
        pane.state = libslop::PaneState::Busy;
        pane.detailed_state = libslop::PaneDetailedState::BusyProcessing;
        pane.backend = libslop::Backend::Agy;
        pane.account = "agy".into();

        let overview = overview_pane(&pane, &records, 0, 5, None);
        assert_eq!(overview["last_request_excerpt"], "Fix the call");
        assert_eq!(
            overview["current_activity_excerpt"],
            "read_file /b.kt; Run the stall test"
        );
        assert_eq!(overview["latest_tool_name"], "run_command");
        assert_eq!(overview["latest_reply_excerpt"], Value::Null);
        let after: Vec<(&str, &str)> = overview["context_after"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| (m["kind"].as_str().unwrap(), m["text"].as_str().unwrap()))
            .collect();
        assert_eq!(
            after,
            [
                ("progress", "Step 2/3: Add health checks"),
                ("progress", "Found it: the app crashed."),
                ("progress", "read_file /b.kt; Run the stall test"),
            ]
        );

        records.push(record(
            "assistant",
            json!({ "type": "PLANNER_RESPONSE", "content": "Fixed.", "text": "Fixed." }),
        ));
        let overview = overview_pane(&ready_pane(None), &records, 0, 0, None);
        assert_eq!(overview["latest_reply_excerpt"], "Fixed.");
        assert_eq!(overview["reply_complete"], true);
        assert_eq!(overview["latest_tool_name"], "run_command");

        // agy's Stop error arrives as a plain string on StopFailure.
        assert_eq!(
            reply_failure_message(&json!({ "error_code": "error", "error": "quota exhausted" })),
            "underlying agent turn failed (error): quota exhausted"
        );
    }

    /// The overview pane schema forbids unlisted fields, and clients that
    /// validate structured content reject the whole get_work_overview result
    /// when a pane carries one. turn_failure once shipped without a schema
    /// entry and Claude.ai failed every overview call.
    #[test]
    fn overview_panes_emit_exactly_the_schema_fields() {
        let record = |event_type: &str, payload: Value| libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload,
            cursor: Some(1),
        };
        let records = [
            record("userMessage", json!({ "text": "question" })),
            record(
                "turn_failed",
                json!({
                    "error": { "message": "at capacity" },
                    "error_code": "server_overloaded",
                    "retryable": false,
                    "retry_scheduled": false,
                }),
            ),
        ];
        let pane = libslop::PaneInfo {
            pane_id: "%1".into(),
            created_at: 1,
            last_active: 1,
            session_id: None,
            parent_pane_id: None,
            tags: Vec::new(),
            state: libslop::PaneState::Ready,
            detailed_state: libslop::PaneDetailedState::Ready,
            working_dir: None,
            transcript_path: None,
            account: "codex".into(),
            backend: libslop::Backend::Codex,
            pane_title: None,
            provider_attributes: None,
        };

        let overview = overview_pane(&pane, &records, 0, 0, None);
        let schema = crate::tools::overview_pane_schema();
        let emitted = overview
            .as_object()
            .unwrap()
            .keys()
            .collect::<BTreeSet<_>>();
        let listed = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<BTreeSet<_>>();
        let required = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| key.as_str().unwrap().to_string())
            .collect::<BTreeSet<_>>();
        assert_eq!(schema["additionalProperties"], false);
        // A detailed pane gets pane_title and summary added by overview(),
        // changed only when something changed, and optional provider attributes.
        let mut detailed = emitted
            .iter()
            .map(|key| key.to_string())
            .collect::<BTreeSet<_>>();
        detailed.extend([
            "pane_title".to_string(),
            "summary".to_string(),
            "changed".to_string(),
            "provider_attributes".to_string(),
        ]);
        assert_eq!(detailed, listed.iter().map(|key| key.to_string()).collect());
        assert!(required.iter().all(|key| detailed.contains(key)));
        assert_eq!(overview["turn_failure"]["error_code"], "server_overloaded");
    }

    fn transcript_record(event_type: &str, payload: Value) -> libslop::Record {
        libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload,
            cursor: Some(1),
        }
    }

    fn user(text: &str) -> libslop::Record {
        transcript_record("user", json!({ "message": { "content": text } }))
    }

    fn assistant(text: &str) -> libslop::Record {
        transcript_record(
            "assistant",
            json!({ "message": { "content": [{ "type": "text", "text": text }] } }),
        )
    }

    fn ready_pane(title: Option<&str>) -> libslop::PaneInfo {
        libslop::PaneInfo {
            pane_id: "%1".into(),
            created_at: 1,
            last_active: 1,
            session_id: None,
            parent_pane_id: None,
            tags: Vec::new(),
            state: libslop::PaneState::Ready,
            detailed_state: libslop::PaneDetailedState::Ready,
            working_dir: None,
            transcript_path: None,
            account: "claude".into(),
            backend: libslop::Backend::Claude,
            pane_title: title.map(str::to_string),
            provider_attributes: None,
        }
    }

    /// Claude Code records background-task notifications, compaction
    /// summaries, interruptions, and shell echoes as user prompts; the
    /// overview's latest request is the task a person or agent actually sent.
    #[test]
    fn overview_request_skips_generated_prompts() {
        let records = [
            user("Fix the overview tool so it stays short."),
            assistant("Working on it."),
            user(
                "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n</task-notification>",
            ),
            assistant("The build finished."),
            transcript_record(
                "user",
                json!({ "isCompactSummary": true, "message": { "content": "This session is being continued from a previous conversation that ran out of context." } }),
            ),
            user("[Request interrupted by user]"),
            user("<bash-input>slopctl fork</bash-input>"),
            user("<bash-stdout>%155</bash-stdout><bash-stderr></bash-stderr>"),
            user(
                "<command-name>/effort</command-name>\n<command-message>effort</command-message>\n<command-args></command-args>",
            ),
            user("<local-command-stdout>Set effort level to high</local-command-stdout>"),
            assistant("Done: the overview is compact now."),
        ];
        assert_eq!(
            latest_user_request(&records).as_deref(),
            Some("Fix the overview tool so it stays short.")
        );
        let overview = overview_pane(&ready_pane(None), &records, 0, 0, None);
        assert_eq!(
            overview["last_request_excerpt"],
            "Fix the overview tool so it stays short."
        );
        let with_args = user(
            "<command-message>review</command-message>\n<command-name>/review</command-name>\n<command-args>PR 216</command-args>",
        );
        assert_eq!(
            latest_user_request(&[with_args]).as_deref(),
            Some("/review PR 216")
        );
    }

    #[test]
    fn summaries_are_one_complete_sentence() {
        assert_eq!(
            summary_sentence(
                "Deployed slopd-mcp 4f2a1c0. The voice call kept its connector, e.g. no reconnect. Tests: 212 passed."
            ),
            "Deployed slopd-mcp 4f2a1c0."
        );
        assert_eq!(
            summary_sentence(
                "## Result\n\n**Fixed** the `overview` tool, e.g. by caching. More later."
            ),
            "Fixed the overview tool, e.g. by caching."
        );
        assert_eq!(
            summary_sentence("Done:\n- compact default\n- per-client changes"),
            "Done: compact default"
        );
        assert_eq!(
            summary_sentence(
                "```rust\nfn main() {}\n```\nSee [the PR](https://example.com/1) for details."
            ),
            "See the PR for details."
        );
        let long = "The overview now returns one line per agent with its current title, its state, and a sentence about its latest reply; detail mode keeps the request and reply excerpts and the surrounding messages for when the assistant needs them";
        let summary = summary_sentence(long);
        assert_eq!(
            summary,
            "The overview now returns one line per agent with its current title, its state, and a sentence about its latest reply…"
        );
        assert!(summary.chars().count() <= 181, "{summary}");
    }

    #[test]
    fn titles_follow_the_latest_task() {
        let first = [
            user("Measure the Quest 3 optical focal distance."),
            assistant("About 1.3 m."),
        ];
        let brief = overview_brief(&ready_pane(Some("Quest focal distance")), &first, true);
        assert_eq!(brief.title.as_deref(), Some("Quest focal distance"));
        assert_eq!(brief.summary.as_deref(), Some("About 1.3 m."));

        let moved_on = [
            first[0].clone(),
            first[1].clone(),
            user(
                "(From Claude, not Roman) Now port the voice tab to the Flutter bridge app and test it on every screen size.",
            ),
            assistant("Ported."),
            user("yes"),
            assistant("Committed it as 1a2b3c4. Nothing left to do."),
        ];
        assert!(
            overview_brief(&ready_pane(Some("Quest focal distance")), &first, false)
                .title
                .as_deref()
                == Some("Quest focal distance")
        );
        let brief = overview_brief(&ready_pane(Some("Quest focal distance")), &moved_on, true);
        assert_eq!(
            brief.title.as_deref(),
            Some("Now port the voice tab to the Flutter bridge app and test…")
        );
        assert_eq!(
            task_label(
                "Roman says: do it. Start the native stereo VR port of Beyond All Reason: build the engine."
            ),
            "Start the native stereo VR port of Beyond All Reason…"
        );
        assert_eq!(
            task_label("Task from Roman: improve slopd-mcp's get_work_overview tool (slopd repo)."),
            "Improve slopd-mcp's get_work_overview tool (slopd repo)"
        );
        assert!(!substantial_request("Roman says: do it"));
        assert!(!substantial_request("do option 4"));
        assert_eq!(brief.summary.as_deref(), Some("Committed it as 1a2b3c4."));
        assert!(brief.complete);
    }

    #[test]
    fn each_client_sees_what_changed_since_its_last_overview() {
        let seen = OverviewSeen::default();
        let brief =
            |pane_id: &str, state: libslop::PaneState, request: u64, reply: u64| OverviewBrief {
                pane_id: pane_id.into(),
                title: Some(format!("task {pane_id}")),
                summary: None,
                complete: state == libslop::PaneState::Ready && reply != 0,
                state,
                request,
                reply,
                failed: false,
            };
        use libslop::PaneState::{Busy, Ready};
        let first = seen.compare(
            (1, None),
            &[brief("%1", Busy, 1, 0), brief("%2", Ready, 2, 2)],
            true,
        );
        assert!(first.first);
        assert!(first.panes.iter().all(Vec::is_empty));

        let second = seen.compare(
            (1, None),
            &[brief("%1", Ready, 1, 5), brief("%3", Busy, 3, 0)],
            true,
        );
        assert!(!second.first);
        assert_eq!(second.panes, vec![vec!["finished"], vec!["new_agent"]]);
        assert_eq!(
            second.closed,
            vec![json!({ "pane_id": "%2", "title": "task %2" })]
        );

        // Another client keeps its own baseline.
        assert!(
            seen.compare((2, None), &[brief("%1", Ready, 1, 5)], true)
                .first
        );

        // A one-pane overview updates that pane only and reports nothing closed.
        let third = seen.compare((1, None), &[brief("%1", Busy, 7, 5)], false);
        assert_eq!(third.panes, vec![vec!["new_task"]]);
        assert!(third.closed.is_empty());
        let fourth = seen.compare(
            (1, None),
            &[brief("%1", Ready, 7, 8), brief("%3", Busy, 3, 0)],
            true,
        );
        assert_eq!(fourth.panes, vec![vec!["finished"], Vec::<&str>::new()]);
    }

    #[test]
    fn wait_transcript_aliases_cover_backend_event_names() {
        assert_eq!(
            expand_wait_transcripts(vec!["assistant".into()]),
            ["assistant", "agentMessage", "turn_completed"]
        );
        assert_eq!(
            expand_wait_transcripts(vec!["user".into()]),
            ["user", "userMessage", "user_message_chunk"]
        );
    }

    /// dispatch_tool hands the named tool the same request a direct call
    /// would carry, including metadata and multi-round continuation fields.
    #[test]
    fn dispatch_tool_forwards_request_metadata_and_continuation_fields() {
        let handler = SlopdMcp::new("/unused.sock".into());
        let request: rmcp::model::CallToolRequestParams = serde_json::from_value(json!({
            "name": "dispatch_tool",
            "arguments": {"name": "get_agent_result", "arguments": {"request_id": "literal $(text)"}},
            "_meta": {"progressToken": "progress-1", "example.com/approval": {"ticket": "approved-context"}},
            "requestState": "opaque-state",
            "inputResponses": {}
        }))
        .unwrap();
        let mut expected = serde_json::to_value(&request).unwrap();
        expected["name"] = json!("get_agent_result");
        expected["arguments"] = expected["arguments"]["arguments"].clone();
        assert_eq!(
            serde_json::to_value(handler.forwarded_tool_request(request).unwrap()).unwrap(),
            expected
        );
    }

    #[test]
    fn format_rfc3339_utc_formats_epoch_and_modern_timestamps() {
        assert_eq!(super::format_rfc3339_utc(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            super::format_rfc3339_utc(1_764_600_000_123),
            "2025-12-01T14:40:00.123Z"
        );
        assert_eq!(
            super::format_rfc3339_utc(1_796_136_000_000),
            "2026-12-01T14:40:00.000Z"
        );
    }

    #[test]
    fn pane_ids_keep_the_tmux_prefix() {
        assert!(valid_pane_id("%146"));
        assert!(!valid_pane_id("146"));
        assert!(!valid_pane_id("percent146"));
    }

    #[test]
    fn implicit_agent_selection_ignores_unowned_panes() {
        let pane = |pane_id: &str, last_active: u64, tags: &[&str]| libslop::PaneInfo {
            pane_id: pane_id.into(),
            created_at: last_active,
            last_active,
            session_id: None,
            parent_pane_id: None,
            tags: tags.iter().map(|tag| (*tag).into()).collect(),
            state: libslop::PaneState::Ready,
            detailed_state: libslop::PaneDetailedState::Ready,
            working_dir: None,
            transcript_path: None,
            account: "codex".into(),
            backend: libslop::Backend::Codex,
            pane_title: None,
            provider_attributes: None,
        };
        let panes = || {
            vec![
                pane("%1", 30, &[]),
                pane("%2", 20, &["slopd-mcp"]),
                pane("%3", 10, &[]),
                pane("%4", 5, &["slopd-mcp"]),
            ]
        };

        assert_eq!(preferred_mcp_pane_id(panes(), &[]).as_deref(), Some("%2"));
        assert_eq!(
            preferred_mcp_pane_id(panes(), &["%3".into(), "%1".into()]).as_deref(),
            Some("%2")
        );
        assert_eq!(
            preferred_mcp_pane_id(panes(), &["%4".into()]).as_deref(),
            Some("%4")
        );
    }

    #[test]
    fn transcript_text_normalizes_supported_backends() {
        assert_eq!(
            transcript_text(&serde_json::json!({ "text": "codex" })).as_deref(),
            Some("codex")
        );
        assert_eq!(
            transcript_text(&serde_json::json!({
                "message": { "content": [{ "type": "text", "text": "claude" }] }
            }))
            .as_deref(),
            Some("claude")
        );
        assert_eq!(
            transcript_text(&serde_json::json!({ "part": { "text": "opencode" } })).as_deref(),
            Some("opencode")
        );
    }

    #[test]
    fn simple_transcript_keeps_only_conversation_text() {
        let record = |event_type: &str, payload: Value| libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload,
            cursor: Some(1),
        };
        assert!(
            simple_record(&record(
                "userMessage",
                json!({ "text": "# AGENTS.md instructions\nprivate" }),
            ))
            .is_none()
        );
        assert!(
            simple_record(&record(
                "agentMessage",
                json!({ "text": "working", "phase": "commentary" }),
            ))
            .is_none()
        );
        assert_eq!(
            simple_record(&record(
                "agentMessage",
                json!({ "text": "done", "phase": "final_answer" }),
            )),
            Some(json!({ "role": "assistant", "text": "done" }))
        );
        assert!(simple_record(&record("toolCall", json!({ "name": "exec" }))).is_none());
    }

    #[test]
    fn reply_snapshot_ignores_progress_and_joins_grok_chunks() {
        let record = |event_type: &str, payload: Value| libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload,
            cursor: Some(1),
        };
        let codex = reply_snapshot(&[
            record("userMessage", json!({ "text": "question" })),
            record(
                "agentMessage",
                json!({ "text": "working", "phase": "commentary" }),
            ),
            record(
                "agentMessage",
                json!({ "text": "answer", "phase": "final_answer" }),
            ),
        ]);
        assert_eq!(codex.reply.as_deref(), Some("answer"));
        assert!(codex.explicit_complete);
        assert!(codex.failure.is_none());

        let grok = reply_snapshot(&[
            record(
                "user_message_chunk",
                json!({ "params": { "update": { "content": { "text": "question" } } } }),
            ),
            record(
                "agent_message_chunk",
                json!({ "params": { "update": { "content": { "text": "an" } } } }),
            ),
            record(
                "agent_message_chunk",
                json!({ "params": { "update": { "content": { "text": "swer" } } } }),
            ),
            record("turn_completed", json!({})),
        ]);
        assert_eq!(grok.reply.as_deref(), Some("answer"));
        assert!(grok.explicit_complete);
        assert!(grok.failure.is_none());
    }

    #[test]
    fn reply_snapshot_does_not_complete_failed_commentary_as_an_answer() {
        let record = |event_type: &str, payload: Value| libslop::Record {
            source: "transcript".into(),
            event_type: event_type.into(),
            pane_id: Some("%1".into()),
            payload,
            cursor: Some(1),
        };
        let failed = reply_snapshot(&[
            record("userMessage", json!({ "text": "question" })),
            record(
                "agentMessage",
                json!({ "text": "working", "phase": "commentary" }),
            ),
            record(
                "turn_failed",
                json!({
                    "error": {"message": "at capacity"},
                    "error_code": "server_overloaded",
                    "retryable": true,
                    "retry_scheduled": true,
                }),
            ),
        ]);
        assert!(failed.reply.is_none());
        assert!(!failed.explicit_complete);
        assert_eq!(
            failed.failure.as_ref().and_then(failure_retry_scheduled),
            Some(true)
        );

        let recovered = reply_snapshot(&[
            record("userMessage", json!({ "text": "question" })),
            record(
                "agentMessage",
                json!({ "text": "working", "phase": "commentary" }),
            ),
            record(
                "turn_failed",
                json!({
                    "error": {"message": "at capacity"},
                    "error_code": "server_overloaded",
                    "retryable": true,
                    "retry_scheduled": true,
                }),
            ),
            record("userMessage", json!({ "text": "continue" })),
            record(
                "agentMessage",
                json!({ "text": "answer", "phase": "final_answer" }),
            ),
        ]);
        assert_eq!(recovered.reply.as_deref(), Some("answer"));
        assert!(recovered.explicit_complete);
        assert!(recovered.failure.is_none());

        let terminal = reply_snapshot(&[
            record("userMessage", json!({ "text": "question" })),
            record(
                "turn_failed",
                json!({
                    "error": {"message": "usage limit"},
                    "error_code": "usage_limit_exceeded",
                    "retryable": false,
                    "retry_scheduled": false,
                }),
            ),
        ]);
        assert_eq!(
            terminal.failure.as_ref().map(reply_failure_message),
            Some("underlying agent turn failed (usage_limit_exceeded): usage limit".to_string())
        );
    }

    fn grave(
        grave_id: &str,
        pane_id: &str,
        session: Option<&str>,
        destroyed_at: u64,
    ) -> libslop::GraveEntry {
        libslop::GraveEntry {
            grave_id: grave_id.into(),
            tmux_boot_id: "boot".into(),
            tmux_session_id: "$0".into(),
            destroyed_at,
            cause: "deliberate_kill".into(),
            detected_by: "kill_rpc".into(),
            pane: libslop::PaneInfo {
                pane_id: pane_id.into(),
                created_at: 1,
                last_active: 1,
                session_id: session.map(str::to_string),
                parent_pane_id: None,
                tags: Vec::new(),
                state: libslop::PaneState::Ready,
                detailed_state: libslop::PaneDetailedState::Ready,
                working_dir: Some("/home/user/code/quest".into()),
                transcript_path: None,
                account: "default".into(),
                backend: libslop::Backend::Claude,
                pane_title: Some("Quest focal distance".into()),
                provider_attributes: None,
            },
            revived_at: None,
            revived_as: None,
        }
    }

    fn keys(value: &Value) -> BTreeSet<String> {
        value.as_object().unwrap().keys().cloned().collect()
    }

    /// Clients that validate structured content reject a whole result when an
    /// item carries a field its schema does not list, so a closed agent emits
    /// the required fields plus any optional provider attributes.
    #[test]
    fn closed_agents_emit_exactly_the_schema_fields() {
        let entry = closed_agent(&grave("g1", "%170", Some("s1"), 1_000), 1_090);
        let schema = crate::tools::closed_agent_schema();
        let required = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|key| key.as_str().unwrap().to_string())
            .collect::<BTreeSet<_>>();
        assert_eq!(schema["additionalProperties"], false);
        let mut possible = keys(&entry);
        possible.insert("provider_attributes".into());
        assert_eq!(possible, keys(&schema["properties"]));
        assert_eq!(keys(&entry), required);
        assert!(entry.get("provider_attributes").is_none());
        assert_eq!(entry["pane_id"], "%170");
        assert_eq!(entry["closed_at_unix_ms"], 1_000_000);
        assert_eq!(entry["closed_ago"], "1 minute ago");
    }

    /// recover_agent's result lists every field it emits in its output schema.
    #[test]
    fn recovered_agents_emit_only_schema_fields() {
        let grave = grave("g1", "%170", Some("s1"), 1_000);
        let mut live = grave.pane.clone();
        live.pane_id = "%175".into();
        live.provider_attributes = Some(json!(["opaque", null]));
        let recovered = recovered_agent(&grave, &live, false, true);
        let tool = crate::tools::all()
            .into_iter()
            .find(|tool| tool.name == "recover_agent")
            .unwrap();
        let schema = Value::Object((*tool.output_schema.unwrap()).clone());
        assert_eq!(keys(&recovered), keys(&schema["properties"]));
        assert_eq!(recovered["pane_id"], "%175");
        assert_eq!(recovered["recovered_from_pane_id"], "%170");
        assert_eq!(recovered["already_open"], false);
        assert_eq!(recovered["ready"], true);
        assert_eq!(recovered["provider_attributes"], json!(["opaque", null]));
        let open = recovered_agent(&grave, &live, true, true);
        assert_eq!(open["pane_id"], "%175");
        assert_eq!(open["already_open"], true);
        live.provider_attributes = None;
        assert!(
            recovered_agent(&grave, &live, false, true)
                .get("provider_attributes")
                .is_none()
        );
    }

    #[test]
    fn elapsed_phrases_read_naturally() {
        assert_eq!(elapsed_phrase(0), "just now");
        assert_eq!(elapsed_phrase(59), "just now");
        assert_eq!(elapsed_phrase(60), "1 minute ago");
        assert_eq!(elapsed_phrase(3_599), "59 minutes ago");
        assert_eq!(elapsed_phrase(3_600), "1 hour ago");
        assert_eq!(elapsed_phrase(7_200), "2 hours ago");
        assert_eq!(elapsed_phrase(86_400), "1 day ago");
        assert_eq!(elapsed_phrase(3 * 86_400 + 5), "3 days ago");
    }

    #[test]
    fn closed_agent_queries_match_every_word_in_title_or_directory() {
        let entry = grave("g1", "%170", Some("s1"), 1_000);
        let terms = |query: &str| {
            query
                .split_whitespace()
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
        };
        assert!(closed_agent_matches(&entry, &terms("")));
        assert!(closed_agent_matches(&entry, &terms("FOCAL quest")));
        assert!(closed_agent_matches(&entry, &terms("code focal")));
        assert!(!closed_agent_matches(&entry, &terms("focal sunshine")));
    }

    /// grave_id matches exactly or by unique prefix; a bare old pane_id means
    /// the newest agent closed in it, because tmux reuses pane IDs.
    #[test]
    fn closed_agent_selection_by_grave_id_or_old_pane_id() {
        let graves = [
            grave("01a2-bbbb", "%170", Some("new"), 300),
            grave("01a2-aaaa", "%169", Some("other"), 200),
            grave("0199-cccc", "%170", Some("old"), 100),
        ];
        let select = |grave_id: Option<&str>, pane_id: Option<&str>| {
            select_closed_agent(&graves, grave_id, pane_id).map(|grave| grave.grave_id.clone())
        };
        assert_eq!(select(Some("01a2-aaaa"), None).unwrap(), "01a2-aaaa");
        assert_eq!(select(Some("0199"), None).unwrap(), "0199-cccc");
        assert_eq!(select(None, Some("%170")).unwrap(), "01a2-bbbb");
        assert_eq!(
            select(Some("0199-cccc"), Some("%170")).unwrap(),
            "0199-cccc"
        );

        let ambiguous = select(Some("01a2"), None).unwrap_err();
        assert_eq!(
            ambiguous.data.as_ref().unwrap()["code"],
            "ambiguous_grave_id"
        );
        let unknown = select(Some("ffff"), None).unwrap_err();
        assert_eq!(
            unknown.data.as_ref().unwrap()["code"],
            "unknown_closed_agent"
        );
        assert_eq!(
            unknown.data.as_ref().unwrap()["retry_with"]["tool"],
            "list_closed_agents"
        );
        assert!(select(None, Some("%999")).is_err());
        let mismatch = select(Some("01a2-aaaa"), Some("%170")).unwrap_err();
        assert!(
            mismatch
                .message
                .contains("belongs to the agent closed in pane %169")
        );
    }

    #[test]
    fn creation_tags_handles_null_empty_and_enforces_limits() {
        let limits = crate::TagLimits::default();
        let args = json!({ "tag": null, "tags": ["  alpha ", "alpha"] });
        assert_eq!(
            super::creation_tags(args.as_object(), limits).unwrap(),
            vec!["alpha".to_string(), super::MCP_PANE_TAG.to_string()]
        );

        let empty_tag = json!({ "tag": "   " });
        assert_eq!(
            super::creation_tags(empty_tag.as_object(), limits).unwrap(),
            vec![super::MCP_PANE_TAG.to_string()]
        );

        let bad_type = json!({ "tag": 123 });
        assert!(super::creation_tags(bad_type.as_object(), limits).is_err());

        let too_many = json!({
            "tags": (0..=limits.max_tags).map(|i| format!("t{i}")).collect::<Vec<_>>()
        });
        assert!(super::creation_tags(too_many.as_object(), limits).is_err());

        let too_long = json!({ "tag": "a".repeat(limits.max_tag_length + 1) });
        assert!(super::creation_tags(too_long.as_object(), limits).is_err());
    }

    #[test]
    fn creation_tags_count_distinct_caller_tags_with_configured_limits() {
        let limits = crate::TagLimits {
            max_tags: 32,
            max_tag_length: 128,
        };
        let long_tag = "a".repeat(limits.max_tag_length);
        let mut tags: Vec<_> = (0..31).map(|i| format!("t{i}")).collect();
        tags.extend(["t0".into(), super::MCP_PANE_TAG.into()]);
        let mut args = json!({"tag":format!(" {long_tag} "), "tags":tags});
        assert_eq!(
            super::creation_tags(args.as_object(), limits)
                .unwrap()
                .len(),
            33
        );
        args["tags"].as_array_mut().unwrap().push(json!("extra"));
        assert!(super::creation_tags(args.as_object(), limits).is_err());
        let unlimited = crate::TagLimits {
            max_tags: 0,
            ..limits
        };
        assert_eq!(
            super::creation_tags(args.as_object(), unlimited)
                .unwrap()
                .len(),
            34
        );
        args["tag"] = json!("a".repeat(129));
        assert!(super::creation_tags(args.as_object(), unlimited).is_err());
        args["tag"] = json!("invalid tag");
        assert!(super::creation_tags(args.as_object(), unlimited).is_err());
    }
    #[test]
    fn automatic_scope_tags_obey_length_limits_without_using_caller_slots() {
        use super::{TagLimits, creation_tags_with_scope};
        let limits = TagLimits {
            max_tags: 1,
            max_tag_length: 10,
        };
        let args = json!({"tags": ["caller"]});
        assert_eq!(
            creation_tags_with_scope(args.as_object(), limits, Some("work")).unwrap(),
            ["caller", "scope-work", "slopd-mcp"]
        );
        assert!(creation_tags_with_scope(args.as_object(), limits, Some("longer")).is_err());
        assert!(
            creation_tags_with_scope(json!({"tags":["a","b"]}).as_object(), limits, Some("work"))
                .is_err()
        );
        let limits = TagLimits {
            max_tags: 0,
            max_tag_length: TagLimits::TMUX_MAX_TAG_LENGTH,
        };
        let longest = "a".repeat(limits.max_tag_length - 6);
        assert!(creation_tags_with_scope(None, limits, Some(&longest)).is_ok());
        assert!(creation_tags_with_scope(None, limits, Some(&(longest + "a"))).is_err());
    }

    #[test]
    fn pending_requests_block_only_the_selected_scope_and_dedupe_separately() {
        use super::{Mailbox, MailboxInsert, agent_selector_key, scope_tag};
        use std::sync::Arc;
        assert_eq!(
            agent_selector_key(None, None, None),
            json!({"pane_id":null,"tag":null,"backend":null,"account":null}).to_string()
        );
        let mailbox = Mailbox::default();
        let candidate = |scope: Option<&str>, prompt: &str| {
            let key = agent_selector_key(None, None, scope);
            let mut entry = mailbox.entry(prompt.into(), key.clone(), format!("{key}:{prompt}"));
            entry.tags = scope.map(scope_tag).into_iter().collect();
            Arc::new(entry)
        };
        assert!(matches!(
            mailbox.insert(candidate(Some("work"), "first"), true),
            MailboxInsert::Accepted(_, false)
        ));
        assert!(matches!(
            mailbox.insert(candidate(Some("pets"), "first"), true),
            MailboxInsert::Accepted(_, false)
        ));
        assert!(matches!(
            mailbox.insert(candidate(Some("work"), "first"), true),
            MailboxInsert::Accepted(_, true)
        ));
        assert!(matches!(
            mailbox.insert(candidate(Some("work"), "next"), true),
            MailboxInsert::Blocked(_)
        ));
        assert!(matches!(
            mailbox.insert(candidate(None, "next"), true),
            MailboxInsert::Blocked(_)
        ));
    }

    #[tokio::test]
    async fn event_subscriptions_follow_session_selection_and_rename() {
        use super::{EventScope, ResourceChanges, SessionScopes};
        use std::{sync::Arc, time::Duration};
        let sessions = SessionScopes::default();
        let cell = sessions.new_cell();
        *cell.lock().unwrap() = Some("work".into());
        let (tx, rx) = tokio::sync::watch::channel(json!({"sequence":0,"events":[]}));
        let mut changes = ResourceChanges::ScopedEvents {
            changes: rx,
            scope: EventScope::Session(Arc::clone(&cell)),
            last_seen_seq: 0,
        };
        let event = |seq, tag| json!({"sequence":seq,"events":[{"sequence":seq,"tags":[tag]}]});
        tx.send(event(1, "scope-pets")).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), changes.next())
                .await
                .is_err()
        );
        tx.send(event(2, "scope-work")).unwrap();
        assert!(changes.next().await);
        *cell.lock().unwrap() = Some("pets".into());
        tx.send(event(3, "scope-work")).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(10), changes.next())
                .await
                .is_err()
        );
        sessions.rename_active("pets", "archive");
        tx.send(event(4, "scope-archive")).unwrap();
        assert!(changes.next().await);
        *cell.lock().unwrap() = None;
        tx.send(event(5, "scope-work")).unwrap();
        assert!(changes.next().await);
    }

    #[tokio::test]
    async fn scope_edits_report_partial_failures_preserve_membership_and_allow_retry() {
        use libslop::{Request, RequestBody, Response, ResponseBody};
        use std::time::Duration;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixListener;
        for (delete, fail_remove) in [(false, false), (false, true), (true, true)] {
            let dir = libsloptest::tempfile::tempdir().unwrap();
            let socket = dir.path().join("control.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let handler = SlopdMcp::new(socket);
            handler.set_session_scope(Some("work".into()));
            let mut panes: Vec<_> = ["%1", "%2"]
                .into_iter()
                .map(|id| {
                    let mut pane = ready_pane(None);
                    pane.pane_id = id.into();
                    pane.tags = vec!["scope-work".into()];
                    pane
                })
                .collect();
            let server = tokio::spawn(async move {
                for attempt in 0..2 {
                    let (stream, _) = listener.accept().await.unwrap();
                    let (reader, mut writer) = stream.into_split();
                    let mut lines = BufReader::new(reader).lines();
                    while let Some(line) = lines.next_line().await.unwrap() {
                        let request: Request = serde_json::from_str(&line).unwrap();
                        let body = match request.body {
                            RequestBody::Ps => ResponseBody::Ps {
                                panes: panes.clone(),
                            },
                            RequestBody::Tag {
                                pane_id,
                                tag,
                                remove,
                            } => {
                                let pane = panes
                                    .iter_mut()
                                    .find(|pane| pane.pane_id == pane_id)
                                    .unwrap();
                                if attempt == 0 && pane_id == "%2" && remove == fail_remove {
                                    ResponseBody::Error {
                                        message: "injected tag failure".into(),
                                    }
                                } else if remove {
                                    // A failed replacement must never lead to loss of the old tag.
                                    if !delete {
                                        assert!(pane.tags.contains(&"scope-archive".into()));
                                    }
                                    pane.tags.retain(|value| value != &tag);
                                    ResponseBody::Untagged { pane_id, tag }
                                } else {
                                    if !pane.tags.contains(&tag) {
                                        pane.tags.push(tag.clone());
                                    }
                                    ResponseBody::Tagged { pane_id, tag }
                                }
                            }
                            other => panic!("unexpected request {other:?}"),
                        };
                        let response = serde_json::to_string(&Response {
                            id: request.id,
                            body,
                        })
                        .unwrap();
                        writer
                            .write_all(format!("{response}\n").as_bytes())
                            .await
                            .unwrap();
                    }
                }
                panes
            });
            let args = if delete {
                json!({"name":"work"})
            } else {
                json!({"name":"work","new_name":"archive"})
            };
            for attempt in 0..2 {
                let result = if delete {
                    handler.delete_scope(args.as_object()).await
                } else {
                    handler.rename_scope(args.as_object()).await
                }
                .unwrap();
                assert_eq!(result.is_error.unwrap_or(false), attempt == 0);
                let body = result.structured_content.unwrap();
                let status = if delete { "deleted" } else { "renamed" };
                assert_eq!(body[status], attempt == 1);
                if attempt == 0 {
                    assert_eq!(body["failures"][0]["pane_id"], "%2");
                    assert_eq!(handler.current_session_scope().as_deref(), Some("work"));
                }
            }
            let panes = tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
            for pane in panes {
                assert!(!pane.tags.contains(&"scope-work".into()));
                assert_eq!(pane.tags.contains(&"scope-archive".into()), !delete);
            }
            assert_eq!(
                handler.current_session_scope().as_deref(),
                Some(if delete { "work" } else { "archive" })
            );
        }
    }
}
