use std::collections::{BTreeMap, HashMap, HashSet, btree_map::Entry};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use libslop::provider::{
    CloseParams, DaemonInfo, ForkParams, ForkResult, InitializeParams, InitializeResult,
    InterruptParams, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, ListClosedParams,
    ListClosedResult, ListSessionsResult, PROVIDER_PROTOCOL_VERSION, ProviderCapabilities,
    ProviderConfig, ProviderEventNotification, ProviderTool, ProviderToolParams, RecoverParams,
    RecoverResult, SendParams, StartParams, StartResult, TagParams, TranscriptParams,
    TranscriptResult,
};
use libslop::{
    GraveEntry, GraveyardFilter, PaneInfo, Record, SlopdConfig, expand_path,
    format_provider_pane_id, is_valid_provider_session_id, load_env_file, tag_option_name,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{RwLock, broadcast, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const LIST_TIMEOUT: Duration = Duration::from_secs(5);
const TRANSCRIPT_TIMEOUT: Duration = Duration::from_secs(15);
const MUTATE_TIMEOUT: Duration = Duration::from_secs(30);
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(120);
const CONNECT_WAIT_BUDGET: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

struct ActiveConnection {
    tx: mpsc::Sender<String>,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>,
    next_id: AtomicU64,
    capabilities: ProviderCapabilities,
    tools: Vec<ProviderTool>,
}

impl ActiveConnection {
    fn new(tx: mpsc::Sender<String>, init: InitializeResult) -> Self {
        Self {
            tx,
            pending: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(2),
            capabilities: init.capabilities,
            tools: init.tools,
        }
    }

    fn fail_all(&self, reason: &str) {
        let mut pending = self.pending.lock().unwrap();
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(reason.to_string()));
        }
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = JsonRpcRequest::new(id, method, params);
        let line = serde_json::to_string(&req).map_err(|e| format!("encode rpc: {e}"))?;
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        if self.tx.send(line).await.is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err(format!("provider stream closed before sending {method}"));
        }
        let raw = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => val,
            Ok(Ok(Err(msg))) => return Err(msg),
            Ok(Err(_)) => return Err(format!("provider disconnected during {method}")),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                return Err(format!(
                    "provider timed out after {}s on {method}",
                    timeout.as_secs()
                ));
            }
        };
        serde_json::from_value(raw).map_err(|e| format!("invalid {method} response: {e}"))
    }
}

struct ProviderHandle {
    name: String,
    config: ProviderConfig,
    cancel: CancellationToken,
    connection: RwLock<Option<Arc<ActiveConnection>>>,
}

impl ProviderHandle {
    fn new(name: String, config: ProviderConfig) -> Self {
        Self {
            name,
            config,
            cancel: CancellationToken::new(),
            connection: RwLock::new(None),
        }
    }

    async fn active_connection(&self) -> Result<Arc<ActiveConnection>, String> {
        let deadline = tokio::time::Instant::now() + CONNECT_WAIT_BUDGET;
        loop {
            if let Some(conn) = self.connection.read().await.clone() {
                return Ok(conn);
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("provider {:?} is not connected", self.name));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Manages all configured pluggable session providers (`[providers.<name>]`).
pub struct ProviderManager {
    providers: RwLock<BTreeMap<String, Arc<ProviderHandle>>>,
    event_tx: broadcast::Sender<Record>,
    /// Runtime tag overlays keyed by full namespaced pane ID (`<provider>:<id>`).
    added_tags: RwLock<HashMap<String, Vec<String>>>,
    removed_tags: RwLock<HashMap<String, HashSet<String>>>,
}

impl ProviderManager {
    pub fn new(event_tx: broadcast::Sender<Record>) -> Arc<Self> {
        Arc::new(Self {
            providers: RwLock::new(BTreeMap::new()),
            event_tx,
            added_tags: RwLock::new(HashMap::new()),
            removed_tags: RwLock::new(HashMap::new()),
        })
    }

    /// Reconcile running providers against `config.providers`. Called at startup
    /// and on `SIGHUP` config reload; unchanged providers stay connected.
    pub async fn reconcile_config(&self, config: &SlopdConfig) {
        let mut desired: BTreeMap<String, ProviderConfig> = BTreeMap::new();
        for (name, cfg) in &config.providers {
            if !cfg.enabled {
                continue;
            }
            if let Err(err) = cfg.validate(name) {
                warn!("skipping invalid provider {:?}: {}", name, err);
                continue;
            }
            desired.insert(name.clone(), cfg.clone());
        }

        let mut to_stop = Vec::new();
        let mut to_start = Vec::new();
        {
            let mut active = self.providers.write().await;
            let existing_names: Vec<String> = active.keys().cloned().collect();
            for name in existing_names {
                let keep = desired
                    .get(&name)
                    .is_some_and(|cfg| active.get(&name).is_some_and(|h| &h.config == cfg));
                if !keep && let Some(old) = active.remove(&name) {
                    to_stop.push(old);
                }
            }
            for (name, cfg) in desired {
                if let Entry::Vacant(entry) = active.entry(name) {
                    let handle = Arc::new(ProviderHandle::new(entry.key().clone(), cfg));
                    entry.insert(Arc::clone(&handle));
                    to_start.push(handle);
                }
            }
        }

        for old in to_stop {
            info!("stopping session provider {:?}", old.name);
            old.cancel.cancel();
            if let Some(conn) = old.connection.write().await.take() {
                conn.fail_all("provider stopped");
            }
        }

        for handle in to_start {
            info!("starting session provider {:?}", handle.name);
            let tx = self.event_tx.clone();
            tokio::spawn(supervise_provider(handle, tx));
        }
    }

    /// Stop all running providers cleanly (called on daemon shutdown).
    pub async fn shutdown(&self) {
        let handles: Vec<Arc<ProviderHandle>> = {
            let mut active = self.providers.write().await;
            std::mem::take(&mut *active).into_values().collect()
        };
        for handle in handles {
            handle.cancel.cancel();
            if let Some(conn) = handle.connection.write().await.take() {
                conn.fail_all("slopd shutting down");
            }
        }
    }

    async fn get_handle(&self, provider: &str) -> Result<Arc<ProviderHandle>, String> {
        self.providers
            .read()
            .await
            .get(provider)
            .cloned()
            .ok_or_else(|| format!("unknown session provider {:?}", provider))
    }

    /// Discovery reads the live handshake snapshots without making provider RPCs.
    pub async fn tools(&self) -> libslop::provider::ProviderTools {
        let handles: Vec<_> = self.providers.read().await.values().cloned().collect();
        let mut tools = BTreeMap::new();
        for handle in handles {
            if let Some(conn) = handle.connection.read().await.as_ref()
                && !conn.tools.is_empty()
            {
                tools.insert(handle.name.clone(), conn.tools.clone());
            }
        }
        tools
    }

    pub async fn call_tool(
        &self,
        pane_id: &str,
        name: String,
        arguments: Option<Value>,
    ) -> Result<Value, String> {
        let (provider, id) = libslop::parse_provider_pane_id(pane_id)
            .ok_or_else(|| "provider tools require a <provider>:<session> pane ID".to_string())?;
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        // Check and invoke on the same connection, even across provider restarts.
        if !conn.tools.iter().any(|tool| tool.name == name) {
            return Err(format!(
                "provider {provider:?} does not advertise tool {name:?}"
            ));
        }
        let params = serde_json::to_value(ProviderToolParams {
            id: id.to_owned(),
            name,
            arguments,
        })
        .map_err(|e| e.to_string())?;
        conn.call(
            "tools/call",
            params,
            libslop::provider::PROVIDER_TOOL_TIMEOUT,
        )
        .await
    }

    async fn overlay_tags_for(&self, full_pane_id: &str) -> (Vec<String>, HashSet<String>) {
        let added = self
            .added_tags
            .read()
            .await
            .get(full_pane_id)
            .cloned()
            .unwrap_or_default();
        let removed = self
            .removed_tags
            .read()
            .await
            .get(full_pane_id)
            .cloned()
            .unwrap_or_default();
        (added, removed)
    }

    /// List live sessions across all healthy providers concurrently. Failing or
    /// disconnected providers are logged and skipped so local panes still work.
    pub async fn list_all_panes(&self) -> Vec<PaneInfo> {
        let handles: Vec<Arc<ProviderHandle>> =
            self.providers.read().await.values().cloned().collect();
        if handles.is_empty() {
            return Vec::new();
        }
        let mut set = tokio::task::JoinSet::new();
        for handle in handles {
            set.spawn(async move {
                let conn = match handle.connection.read().await.clone() {
                    Some(conn) => conn,
                    None => {
                        debug!("provider {:?} not connected during ps", handle.name);
                        return (
                            handle.name.clone(),
                            handle.config.default_tags.clone(),
                            Vec::new(),
                        );
                    }
                };
                if !conn.capabilities.list {
                    return (
                        handle.name.clone(),
                        handle.config.default_tags.clone(),
                        Vec::new(),
                    );
                }
                match conn
                    .call::<ListSessionsResult>("sessions/list", json!({}), LIST_TIMEOUT)
                    .await
                {
                    Ok(res) => (
                        handle.name.clone(),
                        handle.config.default_tags.clone(),
                        res.sessions,
                    ),
                    Err(err) => {
                        warn!("provider {:?} sessions/list failed: {}", handle.name, err);
                        (
                            handle.name.clone(),
                            handle.config.default_tags.clone(),
                            Vec::new(),
                        )
                    }
                }
            });
        }

        let mut panes = Vec::new();
        while let Some(joined) = set.join_next().await {
            let Ok((provider_name, default_tags, sessions)) = joined else {
                continue;
            };
            for session in sessions {
                let full_id = format_provider_pane_id(&provider_name, &session.id);
                let (added, removed) = self.overlay_tags_for(&full_id).await;
                if let Some(mut pane) =
                    session.into_pane_info(&provider_name, &default_tags, &added)
                {
                    if !removed.is_empty() {
                        pane.tags.retain(|t| !removed.contains(t));
                    }
                    panes.push(pane);
                }
            }
        }
        panes.sort_by(|a, b| a.pane_id.cmp(&b.pane_id));
        panes
    }

    pub async fn read_transcript(
        &self,
        provider: &str,
        id: &str,
        before_cursor: Option<u64>,
        limit: u64,
    ) -> Result<Vec<Record>, String> {
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        if !conn.capabilities.transcript {
            return Ok(Vec::new());
        }
        let params = serde_json::to_value(TranscriptParams {
            id: id.to_string(),
            before_cursor,
            limit,
        })
        .map_err(|e| e.to_string())?;
        let res: TranscriptResult = conn
            .call("sessions/transcript", params, TRANSCRIPT_TIMEOUT)
            .await?;
        let full_id = format_provider_pane_id(provider, id);
        Ok(res
            .records
            .into_iter()
            .map(|r| Record {
                cursor: r.cursor,
                source: "transcript".to_string(),
                event_type: r.event_type,
                pane_id: Some(full_id.clone()),
                payload: r.payload,
            })
            .collect())
    }

    pub async fn send(
        &self,
        provider: &str,
        id: &str,
        prompt: String,
        timeout_secs: u64,
        interrupt: bool,
        options: Option<Value>,
    ) -> Result<(), String> {
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        if !conn.capabilities.send {
            return Err(format!(
                "provider {:?} does not support send (read-only mode)",
                provider
            ));
        }
        let params = serde_json::to_value(SendParams {
            options,
            id: id.to_string(),
            prompt,
            timeout_secs,
            interrupt,
        })
        .map_err(|e| e.to_string())?;
        let _: Value = conn
            .call(
                "sessions/send",
                params,
                Duration::from_secs(timeout_secs.max(30)),
            )
            .await?;
        Ok(())
    }

    pub async fn interrupt(
        &self,
        provider: &str,
        id: &str,
        options: Option<Value>,
    ) -> Result<(), String> {
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        if !conn.capabilities.interrupt {
            return Err(format!(
                "provider {:?} does not support interrupt",
                provider
            ));
        }
        let params = serde_json::to_value(InterruptParams {
            options,
            id: id.to_string(),
        })
        .map_err(|e| e.to_string())?;
        let _: Value = conn
            .call("sessions/interrupt", params, MUTATE_TIMEOUT)
            .await?;
        Ok(())
    }

    pub async fn close(
        &self,
        provider: &str,
        id: &str,
        options: Option<Value>,
    ) -> Result<(), String> {
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        if !conn.capabilities.close {
            return Err(format!("provider {:?} does not support close", provider));
        }
        let params = serde_json::to_value(CloseParams {
            options,
            id: id.to_string(),
        })
        .map_err(|e| e.to_string())?;
        let _: Value = conn.call("sessions/close", params, MUTATE_TIMEOUT).await?;
        let full_id = format_provider_pane_id(provider, id);
        self.added_tags.write().await.remove(&full_id);
        self.removed_tags.write().await.remove(&full_id);
        Ok(())
    }

    pub async fn start(&self, provider: &str, params: StartParams) -> Result<String, String> {
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        if !conn.capabilities.start {
            return Err(format!("provider {:?} does not support start", provider));
        }
        let val = serde_json::to_value(params).map_err(|e| e.to_string())?;
        let res: StartResult = conn.call("sessions/start", val, LIFECYCLE_TIMEOUT).await?;
        if !is_valid_provider_session_id(&res.id) {
            return Err(format!(
                "provider {:?} returned invalid session id {:?}",
                provider, res.id
            ));
        }
        Ok(format_provider_pane_id(provider, &res.id))
    }

    #[allow(clippy::too_many_arguments)] // mirrors the provider fork parameters
    pub async fn fork(
        &self,
        provider: &str,
        id: &str,
        account: Option<String>,
        working_dir: Option<String>,
        extra_args: Vec<String>,
        env: Vec<(String, String)>,
        options: Option<Value>,
    ) -> Result<(String, String), String> {
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        if !conn.capabilities.fork {
            return Err(format!("provider {:?} does not support fork", provider));
        }
        let params = serde_json::to_value(ForkParams {
            options,
            id: id.to_string(),
            account,
            working_dir,
            extra_args,
            env,
        })
        .map_err(|e| e.to_string())?;
        let res: ForkResult = conn
            .call("sessions/fork", params, LIFECYCLE_TIMEOUT)
            .await?;
        if !is_valid_provider_session_id(&res.id) {
            return Err(format!(
                "provider {:?} returned invalid forked session id {:?}",
                provider, res.id
            ));
        }
        let session_id = res.session_id.unwrap_or_else(|| res.id.clone());
        Ok((format_provider_pane_id(provider, &res.id), session_id))
    }

    pub async fn list_closed_all(&self, limit: usize, filter: &GraveyardFilter) -> Vec<GraveEntry> {
        let handles: Vec<Arc<ProviderHandle>> =
            self.providers.read().await.values().cloned().collect();
        if handles.is_empty() {
            return Vec::new();
        }
        let mut set = tokio::task::JoinSet::new();
        for handle in handles {
            set.spawn(async move {
                let conn = match handle.connection.read().await.clone() {
                    Some(conn) => conn,
                    None => return Vec::new(),
                };
                if !conn.capabilities.closed {
                    return Vec::new();
                }
                let params = match serde_json::to_value(ListClosedParams { limit }) {
                    Ok(v) => v,
                    Err(_) => return Vec::new(),
                };
                match conn
                    .call::<ListClosedResult>("sessions/list_closed", params, LIST_TIMEOUT)
                    .await
                {
                    Ok(res) => res
                        .entries
                        .into_iter()
                        .filter_map(|entry| {
                            entry.into_grave_entry(&handle.name, &handle.config.default_tags)
                        })
                        .collect(),
                    Err(err) => {
                        warn!(
                            "provider {:?} sessions/list_closed failed: {}",
                            handle.name, err
                        );
                        Vec::new()
                    }
                }
            });
        }

        let mut entries = Vec::new();
        while let Some(joined) = set.join_next().await {
            if let Ok(list) = joined {
                entries.extend(list.into_iter().filter(|entry| {
                    if let Some(ref acct) = filter.account
                        && &entry.pane.account != acct
                    {
                        return false;
                    }
                    if let Some(backend) = filter.backend
                        && entry.pane.backend != backend
                    {
                        return false;
                    }
                    if !filter.tags_all.is_empty()
                        && !filter.tags_all.iter().all(|t| entry.pane.tags.contains(t))
                    {
                        return false;
                    }
                    if let Some(after) = filter.destroyed_after
                        && entry.destroyed_at <= after
                    {
                        return false;
                    }
                    if filter.unrevived_only && entry.revived_at.is_some() {
                        return false;
                    }
                    true
                }));
            }
        }
        entries.sort_by_key(|entry| std::cmp::Reverse(entry.destroyed_at));
        entries
    }

    pub async fn recover(
        &self,
        provider: &str,
        target: &str,
        env: Vec<(String, String)>,
        options: Option<Value>,
    ) -> Result<(String, String), String> {
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        if !conn.capabilities.recover {
            return Err(format!("provider {:?} does not support recover", provider));
        }
        let params = serde_json::to_value(RecoverParams {
            options,
            target: target.to_string(),
            env,
        })
        .map_err(|e| e.to_string())?;
        let res: RecoverResult = conn
            .call("sessions/recover", params, LIFECYCLE_TIMEOUT)
            .await?;
        if !is_valid_provider_session_id(&res.id) {
            return Err(format!(
                "provider {:?} returned invalid recovered session id {:?}",
                provider, res.id
            ));
        }
        let grave_id = if res.grave_id.contains(':') {
            res.grave_id
        } else {
            format_provider_pane_id(provider, &res.grave_id)
        };
        Ok((format_provider_pane_id(provider, &res.id), grave_id))
    }

    pub async fn tag(
        &self,
        provider: &str,
        id: &str,
        tag: &str,
        remove: bool,
    ) -> Result<(), String> {
        tag_option_name(tag)?;
        let handle = self.get_handle(provider).await?;
        let conn = handle.active_connection().await?;
        if conn.capabilities.tags {
            let params = serde_json::to_value(TagParams {
                id: id.to_string(),
                tag: tag.to_string(),
                remove,
            })
            .map_err(|e| e.to_string())?;
            let _: Value = conn.call("sessions/tag", params, MUTATE_TIMEOUT).await?;
        }
        let full_id = format_provider_pane_id(provider, id);
        if remove {
            if let Some(list) = self.added_tags.write().await.get_mut(&full_id) {
                list.retain(|t| t != tag);
            }
            self.removed_tags
                .write()
                .await
                .entry(full_id)
                .or_default()
                .insert(tag.to_string());
        } else {
            if let Some(set) = self.removed_tags.write().await.get_mut(&full_id) {
                set.remove(tag);
            }
            let mut added = self.added_tags.write().await;
            let list = added.entry(full_id).or_default();
            if !list.iter().any(|t| t == tag) {
                list.push(tag.to_string());
            }
        }
        Ok(())
    }

    pub async fn tags(&self, provider: &str, id: &str) -> Result<Vec<String>, String> {
        let full_id = format_provider_pane_id(provider, id);
        let panes = self.list_all_panes().await;
        if let Some(pane) = panes.into_iter().find(|p| p.pane_id == full_id) {
            return Ok(pane.tags);
        }
        Err(format!("pane {} is not managed by slopd", full_id))
    }
}

async fn supervise_provider(handle: Arc<ProviderHandle>, event_tx: broadcast::Sender<Record>) {
    let mut backoff = Duration::from_secs(1);
    while !handle.cancel.is_cancelled() {
        let started = tokio::time::Instant::now();
        let outcome = if handle.config.command.is_some() {
            run_stdio_session(&handle, &event_tx).await
        } else {
            run_socket_session(&handle, &event_tx).await
        };

        if let Some(conn) = handle.connection.write().await.take() {
            conn.fail_all(&format!("provider {:?} disconnected", handle.name));
        }

        if handle.cancel.is_cancelled() {
            break;
        }

        if started.elapsed() >= Duration::from_secs(10) {
            backoff = Duration::from_secs(1);
        }
        match outcome {
            Ok(()) => info!(
                "provider {:?} exited; restarting in {}s",
                handle.name,
                backoff.as_secs()
            ),
            Err(err) => warn!(
                "provider {:?} error ({}); retrying in {}s",
                handle.name,
                err,
                backoff.as_secs()
            ),
        }

        tokio::select! {
            _ = handle.cancel.cancelled() => break,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn run_stdio_session(
    handle: &Arc<ProviderHandle>,
    event_tx: &broadcast::Sender<Record>,
) -> Result<(), String> {
    let exec = handle
        .config
        .command
        .as_ref()
        .ok_or_else(|| "missing command".to_string())?;
    let mut cmd = Command::new(exec.program());
    cmd.args(exec.args())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(dir) = handle.config.expanded_working_dir() {
        cmd.current_dir(dir);
    }
    for env_file in &handle.config.env_files {
        let path = expand_path(env_file);
        match load_env_file(&path) {
            Ok(pairs) => {
                for (k, v) in pairs {
                    cmd.env(k, v);
                }
            }
            Err(err) => warn!(
                "provider {:?}: failed to load env_file {}: {}",
                handle.name,
                path.display(),
                err
            ),
        }
    }
    for (k, v) in &handle.config.env {
        cmd.env(k, v);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn {}: {}", exec.program(), e))?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| "missing child stdin".to_string())?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "missing child stdout".to_string())?;
    if let Some(stderr) = child.stderr.take() {
        let pname = handle.name.clone();
        tokio::spawn(async move {
            let mut reader = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = reader.next_line().await {
                warn!("[provider:{}] {}", pname, line);
            }
        });
    }

    let result = drive_stream(handle, event_tx, BufReader::new(stdout), stdin).await;
    let _ = child.kill().await;
    let _ = child.wait().await;
    result
}

async fn run_socket_session(
    handle: &Arc<ProviderHandle>,
    event_tx: &broadcast::Sender<Record>,
) -> Result<(), String> {
    let sock_path = handle
        .config
        .expanded_socket()
        .ok_or_else(|| "missing socket path".to_string())?;
    let stream = UnixStream::connect(&sock_path)
        .await
        .map_err(|e| format!("connect {}: {}", sock_path.display(), e))?;
    let (read_half, write_half) = stream.into_split();
    drive_stream(handle, event_tx, BufReader::new(read_half), write_half).await
}

async fn drive_stream<R, W>(
    handle: &Arc<ProviderHandle>,
    event_tx: &broadcast::Sender<Record>,
    mut reader: R,
    mut writer: W,
) -> Result<(), String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let init_params = serde_json::to_value(InitializeParams {
        protocol_version: PROVIDER_PROTOCOL_VERSION.to_string(),
        daemon: DaemonInfo {
            name: "slopd".to_string(),
            version: env!("CARGO_PKG_VERSION").to_string(),
        },
        provider_name: handle.name.clone(),
    })
    .map_err(|e| e.to_string())?;
    let init_req = JsonRpcRequest::new(1, "initialize", init_params);
    let init_line = serde_json::to_string(&init_req).map_err(|e| e.to_string())?;
    writer
        .write_all(init_line.as_bytes())
        .await
        .map_err(|e| format!("write initialize: {e}"))?;
    writer
        .write_all(b"\n")
        .await
        .map_err(|e| format!("write initialize newline: {e}"))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("flush initialize: {e}"))?;

    let init_result: InitializeResult = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|e| format!("read initialize response: {e}"))?;
            if n == 0 {
                return Err("EOF during initialize".to_string());
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let val: Value = serde_json::from_str(trimmed)
                .map_err(|e| format!("invalid JSON during initialize: {e}"))?;
            if val.get("id").and_then(Value::as_u64) == Some(1) {
                let resp: JsonRpcResponse = serde_json::from_value(val)
                    .map_err(|e| format!("malformed initialize response: {e}"))?;
                if let Some(err) = resp.error {
                    return Err(format!("initialize rejected: {}", err.message));
                }
                let result = resp
                    .result
                    .ok_or_else(|| "initialize response missing result".to_string())?;
                return serde_json::from_value(result)
                    .map_err(|e| format!("invalid initialize result: {e}"));
            }
        }
    })
    .await
    .map_err(|_| "timed out waiting for initialize response".to_string())??;

    if init_result.protocol_version != PROVIDER_PROTOCOL_VERSION {
        return Err(format!(
            "unsupported provider protocolVersion {:?} (expected {:?})",
            init_result.protocol_version, PROVIDER_PROTOCOL_VERSION
        ));
    }

    let initialized_notif = JsonRpcNotification::new("notifications/initialized", json!({}));
    let notif_line = serde_json::to_string(&initialized_notif).map_err(|e| e.to_string())?;
    writer
        .write_all(notif_line.as_bytes())
        .await
        .map_err(|e| format!("write initialized: {e}"))?;
    writer
        .write_all(b"\n")
        .await
        .map_err(|e| format!("write initialized newline: {e}"))?;
    writer
        .flush()
        .await
        .map_err(|e| format!("flush initialized: {e}"))?;

    info!(
        "provider {:?} connected ({} {}, protocol v{})",
        handle.name, init_result.name, init_result.version, init_result.protocol_version
    );

    let (tx, mut rx) = mpsc::channel::<String>(128);
    let conn = Arc::new(ActiveConnection::new(tx, init_result));
    *handle.connection.write().await = Some(Arc::clone(&conn));

    let writer_task = tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if writer.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if writer.write_all(b"\n").await.is_err() {
                break;
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
    });

    let mut line = String::new();
    let outcome = loop {
        line.clear();
        let read_res = tokio::select! {
            _ = handle.cancel.cancelled() => break Ok(()),
            res = reader.read_line(&mut line) => res,
        };
        let n = match read_res {
            Ok(n) => n,
            Err(err) => break Err(format!("read error: {err}")),
        };
        if n == 0 {
            break Ok(());
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                warn!("provider {:?} emitted invalid JSON: {}", handle.name, err);
                continue;
            }
        };
        if let Some(id) = val.get("id").and_then(Value::as_u64) {
            let sender = conn.pending.lock().unwrap().remove(&id);
            if let Some(sender) = sender {
                match serde_json::from_value::<JsonRpcResponse>(val) {
                    Ok(resp) => {
                        let res = match (resp.result, resp.error) {
                            (_, Some(err)) => Err(err.message),
                            (Some(val), None) => Ok(val),
                            (None, None) => Ok(Value::Null),
                        };
                        let _ = sender.send(res);
                    }
                    Err(err) => {
                        let _ = sender.send(Err(format!("malformed response: {err}")));
                    }
                }
            }
            continue;
        }
        if let Some(method) = val.get("method").and_then(Value::as_str) {
            if method == "notifications/event" {
                let params = val.get("params").cloned().unwrap_or(Value::Null);
                match serde_json::from_value::<ProviderEventNotification>(params) {
                    Ok(notif) => {
                        if let Some(record) = notif.into_record(&handle.name) {
                            let _ = event_tx.send(record);
                        } else {
                            warn!(
                                "provider {:?} sent invalid notifications/event payload",
                                handle.name
                            );
                        }
                    }
                    Err(err) => {
                        warn!(
                            "provider {:?} sent malformed notifications/event: {}",
                            handle.name, err
                        );
                    }
                }
            } else {
                debug!(
                    "provider {:?} sent unhandled notification {:?}",
                    handle.name, method
                );
            }
        }
    };

    writer_task.abort();
    conn.fail_all(&format!("provider {:?} closed", handle.name));
    outcome
}
