use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rmcp::model::Resource;
use serde_json::{Value, json};
use tokio::net::UnixStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const PREFIX: &str = "slopd://notifications/";
pub(crate) const AGENT_EVENTS_URI: &str = "slopd://events/agents";
const LIMIT: usize = 100;
const CONTEXT_TTL: Duration = Duration::from_secs(10 * 60);
const RECONNECT_INITIAL: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const METADATA_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Default)]
pub(crate) struct Notifications(Arc<Mutex<VecDeque<Arc<Watch>>>>);

pub(crate) struct Watch {
    pub(crate) id: String,
    pub(crate) state: watch::Sender<Value>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if let Some(task) = self
            .task
            .get_mut()
            .unwrap_or_else(|lock| lock.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

impl Notifications {
    pub(crate) fn create(
        &self,
        configuration: Value,
        duration_seconds: u64,
    ) -> Result<Arc<Watch>, &'static str> {
        let mut watches = self.0.lock().unwrap_or_else(|lock| lock.into_inner());
        while watches.len() >= LIMIT {
            let Some(index) = watches
                .iter()
                .position(|watch| watch.state.borrow()["active"] == false)
            else {
                return Err("Too many active notification watches; disable a watch first");
            };
            watches.remove(index);
        }
        let id = uuid::Uuid::new_v4().to_string();
        let watch = Arc::new(Watch {
            state: watch::channel(json!({
                "watch_id": id,
                "resource_uri": format!("{PREFIX}{id}"),
                "active": true,
                "configuration": configuration,
                "expires_at_unix_ms": now_ms() + duration_seconds * 1000,
                "sequence": 0,
                "events": []
            }))
            .0,
            id,
            task: Mutex::new(None),
        });
        watches.push_back(Arc::clone(&watch));
        Ok(watch)
    }

    pub(crate) fn get(&self, id: &str) -> Option<Arc<Watch>> {
        self.0
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .iter()
            .find(|watch| watch.id == id)
            .cloned()
    }

    pub(crate) fn resource(&self, uri: &str) -> Option<Arc<Watch>> {
        self.get(uri.strip_prefix(PREFIX)?)
    }

    pub(crate) fn resources_for_scope(&self, scope: Option<&str>) -> Vec<Resource> {
        self.0
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .iter()
            .filter(|watch| scope.is_none_or(|want| watch.scope().as_deref() == Some(want)))
            .map(|watch| watch.resource())
            .collect()
    }

    pub(crate) fn rename_scope(&self, old_name: &str, new_name: &str) {
        let watches = self.0.lock().unwrap_or_else(|lock| lock.into_inner());
        for watch in watches.iter() {
            watch.state.send_if_modified(|state| {
                if state["configuration"]["scope"] != old_name {
                    return false;
                }
                state["configuration"]["scope"] = json!(new_name);
                true
            });
        }
    }
}

impl Watch {
    pub(crate) fn scope(&self) -> Option<String> {
        self.state.borrow()["configuration"]["scope"]
            .as_str()
            .map(str::to_owned)
    }

    pub(crate) fn resource(&self) -> Resource {
        Resource::new(format!("{PREFIX}{}", self.id), format!("Agent notifications {}", self.id))
            .with_description("Configured slopd events. Subscribe to this resource, then read updated events and deduplicate by sequence. The latest 100 matching events are retained.")
            .with_mime_type("application/json")
    }

    pub(crate) fn start(&self, task: JoinHandle<()>) {
        *self.task.lock().unwrap_or_else(|lock| lock.into_inner()) = Some(task);
    }

    pub(crate) fn push(&self, event: Value) {
        push_event(&self.state, event);
    }

    pub(crate) fn close(&self, reason: &str) {
        self.state.send_modify(|state| {
            state["active"] = json!(false);
            state["closed_reason"] = json!(reason);
        });
    }

    pub(crate) fn stop(&self) {
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .take()
        {
            task.abort();
        }
        self.close("disabled");
    }
}

fn push_event(state: &watch::Sender<Value>, event: Value) {
    state.send_modify(|state| {
        let sequence = state["sequence"].as_u64().unwrap() + 1;
        state["sequence"] = json!(sequence);
        let events = state["events"].as_array_mut().unwrap();
        if events.len() >= LIMIT {
            events.remove(0);
        }
        let mut event = event;
        event["sequence"] = json!(sequence);
        event["observed_at_unix_ms"] = json!(now_ms());
        events.push(event);
    });
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(crate) fn event_kind(record: &libslop::Record) -> Option<&'static str> {
    match (record.source.as_str(), record.event_type.as_str()) {
        ("hook", "Stop") => Some("completed"),
        ("hook", "StopFailure")
            if record.payload.get("retry_scheduled") == Some(&Value::Bool(false)) =>
        {
            Some("failed")
        }
        ("slopd", "DetailedStateChange") => {
            let detailed = record
                .payload
                .get("detailed_state")
                .and_then(Value::as_str)?;
            let previous = record
                .payload
                .get("previous_detailed_state")
                .and_then(Value::as_str);
            if matches!(
                detailed,
                "awaiting_input_permission" | "awaiting_input_elicitation"
            ) && previous != Some(detailed)
            {
                Some("awaiting_input")
            } else {
                None
            }
        }
        ("slopd", "PaneDestroyed") => Some("closed"),
        _ => None,
    }
}

#[derive(Clone)]
struct CachedTool {
    name: String,
    input: Value,
    at: Instant,
}

#[derive(Clone)]
struct CachedElicitation {
    message: Option<String>,
    at: Instant,
}

#[derive(Default)]
pub(crate) struct EventContextCache {
    last_tool: HashMap<String, CachedTool>,
    last_elicitation: HashMap<String, CachedElicitation>,
    panes: HashMap<String, libslop::PaneInfo>,
}

impl EventContextCache {
    pub(crate) fn observe(&mut self, record: &libslop::Record) {
        let Some(pane_id) = record.pane_id.as_deref() else {
            return;
        };
        if record.source == "hook"
            && matches!(
                record.event_type.as_str(),
                "PreToolUse" | "PermissionRequest"
            )
        {
            if let Some(name) = record.payload.get("tool_name").and_then(Value::as_str) {
                let input = record
                    .payload
                    .get("tool_input")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                self.last_tool.insert(
                    pane_id.to_owned(),
                    CachedTool {
                        name: name.to_owned(),
                        input,
                        at: Instant::now(),
                    },
                );
            }
        } else if record.source == "hook" && record.event_type == "Elicitation" {
            let message = record
                .payload
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned);
            self.last_elicitation.insert(
                pane_id.to_owned(),
                CachedElicitation {
                    message,
                    at: Instant::now(),
                },
            );
        }
    }

    pub(crate) fn update_panes(&mut self, panes: Vec<libslop::PaneInfo>) {
        for pane in panes {
            self.panes.insert(pane.pane_id.clone(), pane);
        }
    }

    pub(crate) fn cached_pane(&self, pane_id: &str) -> Option<&libslop::PaneInfo> {
        self.panes.get(pane_id)
    }

    pub(crate) fn enrich(
        &self,
        kind: &str,
        record: &libslop::Record,
        pane: Option<&libslop::PaneInfo>,
        reply: Option<String>,
    ) -> Value {
        let pane_id = record.pane_id.as_deref();
        let pane = pane.or_else(|| pane_id.and_then(|id| self.cached_pane(id)));
        let mut event = json!({
            "kind": kind,
            "pane_id": record.pane_id,
            "record": record,
        });
        if let Some(pane) = pane {
            event["title"] = json!(pane.pane_title);
            event["tags"] = json!(pane.tags);
            event["backend"] = json!(pane.backend);
            event["account"] = json!(pane.account);
            if let Some(attributes) = &pane.provider_attributes {
                event["provider_attributes"] = attributes.clone();
            }
        }
        match kind {
            "completed" => {
                if let Some(reply) = reply.filter(|text| !text.trim().is_empty()) {
                    event["reply"] = json!(reply);
                }
            }
            "failed" => {
                if let Some(reply) = reply.filter(|text| !text.trim().is_empty()) {
                    event["reply"] = json!(reply);
                }
                if let Some(error) = record.payload.get("error") {
                    event["error"] = error.clone();
                }
                if let Some(details) = record.payload.get("error_details") {
                    event["error_details"] = details.clone();
                }
            }
            "awaiting_input" => {
                let detailed = record
                    .payload
                    .get("detailed_state")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                event["detailed_state"] = json!(detailed);
                if let Some(pane_id) = pane_id {
                    if detailed == "awaiting_input_elicitation" {
                        if let Some(el) = self
                            .last_elicitation
                            .get(pane_id)
                            .filter(|el| el.at.elapsed() < CONTEXT_TTL)
                            && let Some(message) = el.message.as_deref()
                        {
                            event["message"] = json!(message);
                        }
                    } else if let Some(tool) = self
                        .last_tool
                        .get(pane_id)
                        .filter(|tool| tool.at.elapsed() < CONTEXT_TTL)
                    {
                        event["tool_name"] = json!(tool.name);
                        event["tool_input"] = tool.input.clone();
                    }
                }
            }
            "closed" => {
                if let Some(cause) = record.payload.get("cause") {
                    event["cause"] = cause.clone();
                }
            }
            _ => {}
        }
        event
    }
}

/// Permanent, server-wide live event feed exposed as the subscribable MCP
/// resource `slopd://events/agents`. Reconnects automatically if slopd restarts.
#[derive(Clone)]
pub(crate) struct AgentEventFeed {
    inner: Arc<AgentEventFeedInner>,
}

struct AgentEventFeedInner {
    pub(crate) state: watch::Sender<Value>,
    started: AtomicBool,
    panes: Mutex<HashMap<String, libslop::PaneInfo>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for AgentEventFeedInner {
    fn drop(&mut self) {
        if let Some(task) = self
            .task
            .get_mut()
            .unwrap_or_else(|lock| lock.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

impl Default for AgentEventFeed {
    fn default() -> Self {
        Self {
            inner: Arc::new(AgentEventFeedInner {
                state: watch::channel(json!({
                    "resource_uri": AGENT_EVENTS_URI,
                    "active": true,
                    "sequence": 0,
                    "events": []
                }))
                .0,
                started: AtomicBool::new(false),
                panes: Mutex::default(),
                task: Mutex::new(None),
            }),
        }
    }
}

impl AgentEventFeed {
    pub(crate) fn resource() -> Resource {
        Resource::new(AGENT_EVENTS_URI, "Live agent events")
            .with_title("Live agent events")
            .with_description(
                "Live lifecycle events for slopd-managed agents (filtered to your active session scope): completed turns, terminal failures, awaiting_input prompts, and closed panes. Subscribe for notifications/resources/updated, then read and deduplicate by sequence.",
            )
            .with_mime_type("application/json")
    }

    pub(crate) fn scoped_resource(scope_name: &str) -> Resource {
        Resource::new(
            crate::scopes::scope_events_uri(scope_name),
            format!("Live agent events ({scope_name})"),
        )
        .with_title(format!("Live agent events for scope {scope_name}"))
        .with_description(format!(
            "Live lifecycle events filtered to agents in scope {scope_name:?}. Subscribe for notifications/resources/updated, then read and deduplicate by sequence."
        ))
        .with_mime_type("application/json")
    }

    pub(crate) fn cached_pane(&self, pane_id: &str) -> Option<libslop::PaneInfo> {
        self.inner
            .panes
            .lock()
            .unwrap_or_else(|lock| lock.into_inner())
            .get(pane_id)
            .cloned()
    }

    pub(crate) fn remember_panes(&self, panes: &[libslop::PaneInfo]) {
        let mut cache = self
            .inner
            .panes
            .lock()
            .unwrap_or_else(|lock| lock.into_inner());
        for pane in panes {
            cache.insert(pane.pane_id.clone(), pane.clone());
        }
        if cache.len() > 1000 {
            let live: std::collections::HashSet<_> =
                panes.iter().map(|pane| &pane.pane_id).collect();
            cache.retain(|id, _| live.contains(id));
        }
    }

    pub(crate) fn snapshot(&self) -> Value {
        self.inner.state.borrow().clone()
    }

    pub(crate) fn subscribe(&self) -> watch::Receiver<Value> {
        self.inner.state.subscribe()
    }

    pub(crate) fn ensure_started(&self, socket: PathBuf) {
        if self.inner.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let handle = tokio::spawn(async move {
            run_agent_event_feed(socket, weak).await;
        });
        *self
            .inner
            .task
            .lock()
            .unwrap_or_else(|lock| lock.into_inner()) = Some(handle);
    }
}

pub(crate) fn agent_event_filters(pane_id: Option<String>) -> Vec<libslop::EventFilter> {
    [
        ("hook", "Stop"),
        ("hook", "StopFailure"),
        ("hook", "PreToolUse"),
        ("hook", "PermissionRequest"),
        ("hook", "Elicitation"),
        ("slopd", "DetailedStateChange"),
        ("slopd", "PaneDestroyed"),
    ]
    .into_iter()
    .map(|(source, event_type)| libslop::EventFilter {
        source: Some(source.into()),
        event_type: Some(event_type.into()),
        pane_id: pane_id.clone(),
        ..Default::default()
    })
    .collect()
}

async fn connect_raw(
    socket: &Path,
) -> std::io::Result<
    libslopctl::Client<tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf>,
> {
    let stream = UnixStream::connect(socket).await?;
    let (reader, writer) = stream.into_split();
    Ok(libslopctl::Client::new(reader, writer))
}

async fn run_agent_event_feed(socket: PathBuf, weak: std::sync::Weak<AgentEventFeedInner>) {
    let mut backoff = RECONNECT_INITIAL;
    let mut cache = EventContextCache::default();
    loop {
        if weak.upgrade().is_none() {
            return;
        }
        match connect_raw(&socket).await {
            Ok(mut client) => {
                if let Ok(Ok(panes)) = tokio::time::timeout(METADATA_TIMEOUT, client.ps()).await {
                    if let Some(inner) = weak.upgrade() {
                        AgentEventFeed { inner }.remember_panes(&panes);
                    }
                    cache.update_panes(panes);
                }
                match client.subscribe(agent_event_filters(None)).await {
                    Ok(mut subscription) => {
                        backoff = RECONNECT_INITIAL;
                        loop {
                            let item = subscription.next().await;
                            let Some(feed) = weak.upgrade() else {
                                return;
                            };
                            match item {
                                Ok(Some(libslopctl::SubscriptionItem::Record(record))) => {
                                    cache.observe(&record);
                                    let Some(kind) = event_kind(&record) else {
                                        continue;
                                    };
                                    let feed = AgentEventFeed { inner: feed };
                                    let event =
                                        enrich_record(&socket, &mut cache, &feed, kind, &record)
                                            .await;
                                    push_event(&feed.inner.state, event);
                                }
                                Ok(Some(libslopctl::SubscriptionItem::Subscribed)) => {}
                                _ => break,
                            }
                        }
                    }
                    Err(error) => {
                        tracing::debug!(%error, "agent event feed subscribe failed");
                    }
                }
            }
            Err(error) => {
                tracing::debug!(%error, "agent event feed connect failed");
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RECONNECT_MAX);
    }
}

pub(crate) async fn enrich_record(
    socket: &Path,
    cache: &mut EventContextCache,
    feed: &AgentEventFeed,
    kind: &str,
    record: &libslop::Record,
) -> Value {
    let mut live_pane = None;
    let reply = record
        .payload
        .get("last_assistant_message")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|text| !text.trim().is_empty());
    if let Some(pane_id) = record.pane_id.as_deref()
        && kind != "closed"
        && let Ok(Ok(mut meta_client)) =
            tokio::time::timeout(METADATA_TIMEOUT, connect_raw(socket)).await
        && let Ok(Ok(panes)) = tokio::time::timeout(METADATA_TIMEOUT, meta_client.ps()).await
    {
        live_pane = panes.iter().find(|p| p.pane_id == pane_id).cloned();
        feed.remember_panes(&panes);
        cache.update_panes(panes);
    }
    if live_pane.is_none() {
        live_pane = record
            .pane_id
            .as_deref()
            .and_then(|id| feed.cached_pane(id));
    }
    let event = cache.enrich(kind, record, live_pane.as_ref(), reply);
    if kind == "closed"
        && let Some(pane_id) = record.pane_id.as_deref()
    {
        cache.panes.remove(pane_id);
        cache.last_tool.remove(pane_id);
        cache.last_elicitation.remove(pane_id);
    }
    event
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn events_preserve_live_and_cached_provider_attributes() {
        let record = libslop::Record {
            cursor: None,
            source: "hook".into(),
            event_type: "Stop".into(),
            pane_id: Some("example:worker-1".into()),
            payload: json!({}),
        };
        for attributes in [Some(json!(["custom", null])), Some(Value::Null), None] {
            let mut session: libslop::provider::ProviderSession =
                serde_json::from_value(json!({"id": "worker-1"})).unwrap();
            session.provider_attributes = attributes.clone();
            let pane = session.into_pane_info("example", &[], &[]).unwrap();
            let mut cache = EventContextCache::default();
            let live = cache.enrich("completed", &record, Some(&pane), None);
            assert_eq!(live.get("provider_attributes"), attributes.as_ref());
            cache.update_panes(vec![pane]);
            let cached = cache.enrich("closed", &record, None, None);
            assert_eq!(cached.get("provider_attributes"), attributes.as_ref());
        }
    }

    #[test]
    fn scheduled_and_unclassified_failures_are_not_terminal() {
        let mut record = libslop::Record {
            cursor: None,
            source: "hook".into(),
            event_type: "StopFailure".into(),
            pane_id: Some("%1".into()),
            payload: json!({}),
        };
        assert_eq!(event_kind(&record), None);
        record.payload = json!({"retry_scheduled":true});
        assert_eq!(event_kind(&record), None);
        record.payload = json!({"retry_scheduled":false});
        assert_eq!(event_kind(&record), Some("failed"));
        record.source = "slopd".into();
        record.event_type = "StateChange".into();
        record.payload = json!({"state":"ready"});
        assert_eq!(event_kind(&record), None);
    }

    #[test]
    fn detailed_state_change_detects_awaiting_input_transitions_only() {
        let mut record = libslop::Record {
            cursor: None,
            source: "slopd".into(),
            event_type: "DetailedStateChange".into(),
            pane_id: Some("vm:alpha".into()),
            payload: json!({
                "state": "awaiting_input",
                "detailed_state": "awaiting_input_elicitation",
                "previous_detailed_state": "busy_processing"
            }),
        };
        assert_eq!(event_kind(&record), Some("awaiting_input"));
        // Same detailed_state -> no duplicate transition.
        record.payload["previous_detailed_state"] = json!("awaiting_input_elicitation");
        assert_eq!(event_kind(&record), None);
        // Permission prompt without previous_detailed_state still triggers.
        record.payload = json!({
            "state": "awaiting_input",
            "detailed_state": "awaiting_input_permission"
        });
        assert_eq!(event_kind(&record), Some("awaiting_input"));
        // Ready is not awaiting_input.
        record.payload = json!({
            "state": "ready",
            "detailed_state": "ready",
            "previous_detailed_state": "busy_processing"
        });
        assert_eq!(event_kind(&record), None);
    }

    #[test]
    fn context_cache_enriches_permission_and_elicitation_events() {
        let mut cache = EventContextCache::default();
        cache.observe(&libslop::Record {
            cursor: None,
            source: "hook".into(),
            event_type: "PermissionRequest".into(),
            pane_id: Some("%7".into()),
            payload: json!({ "tool_name": "Bash", "tool_input": { "command": "rm -rf build" } }),
        });
        let waiting = libslop::Record {
            cursor: None,
            source: "slopd".into(),
            event_type: "DetailedStateChange".into(),
            pane_id: Some("%7".into()),
            payload: json!({
                "detailed_state": "awaiting_input_permission",
                "previous_detailed_state": "busy_tool_use"
            }),
        };
        let enriched = cache.enrich("awaiting_input", &waiting, None, None);
        assert_eq!(enriched["tool_name"], "Bash");
        assert_eq!(enriched["tool_input"]["command"], "rm -rf build");

        cache.observe(&libslop::Record {
            cursor: None,
            source: "hook".into(),
            event_type: "Elicitation".into(),
            pane_id: Some("vm:box-1".into()),
            payload: json!({ "message": "Which database should I query?" }),
        });
        let ask = libslop::Record {
            cursor: None,
            source: "slopd".into(),
            event_type: "DetailedStateChange".into(),
            pane_id: Some("vm:box-1".into()),
            payload: json!({
                "detailed_state": "awaiting_input_elicitation",
                "previous_detailed_state": "busy_processing"
            }),
        };
        let enriched_ask = cache.enrich("awaiting_input", &ask, None, None);
        assert_eq!(enriched_ask["message"], "Which database should I query?");
    }

    #[test]
    fn retention_is_bounded_without_reusing_event_sequences() {
        let watches = Notifications::default();
        let watch = watches.create(json!({}), 3600).unwrap();
        for n in 0..150 {
            watch.push(json!({"kind":"completed","n":n}));
        }
        let state = watch.state.borrow();
        assert_eq!(state["events"].as_array().unwrap().len(), 100);
        assert_eq!(state["events"][0]["sequence"], 51);
        assert_eq!(state["sequence"], 150);
        drop(state);
        for _ in 1..LIMIT {
            watches.create(json!({}), 3600).unwrap();
        }
        assert!(watches.create(json!({}), 3600).is_err());
        watch.stop();
        assert!(watches.create(json!({}), 3600).is_ok());
        assert!(watches.get(&watch.id).is_none());
    }
}
