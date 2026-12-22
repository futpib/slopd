use std::net::SocketAddr;
use std::process::Child;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use libsloptest::{TestEnv, build_bin, cargo_bin, kill_slopd};
use serde_json::{Value, json};
use slopd_mcp::{ServeConfig, default_allowed_hosts, serve};
use tokio::net::TcpListener;

#[path = "integration/creation_tags.rs"]
mod creation_tags;

#[path = "integration/interrupt.rs"]
mod interrupt;

#[path = "integration/notifications.rs"]
mod notifications;

#[path = "integration/tmux_focus.rs"]
mod tmux_focus;

#[test]
fn extract_parses_sse_tool_result() {
    let buf = concat!(
        "data: \n",
        "id: 0/0\n",
        "retry: 3000\n",
        "\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"content\":[]}}\n",
        "id: 1/0\n",
    );
    let value = extract_rpc_message(buf.as_bytes()).expect("parsed SSE");
    assert_eq!(value["id"], 2);
}

struct Daemon(Option<Child>);

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            kill_slopd(child);
        }
    }
}

async fn start_mcp(socket: std::path::PathBuf, token: Option<&str>) -> SocketAddr {
    start_mcp_with_public_url(socket, token, None).await
}

async fn start_mcp_with_public_url(
    socket: std::path::PathBuf,
    token: Option<&str>,
    public_url: Option<String>,
) -> SocketAddr {
    slopd_mcp::set_test_run_settle_ms(350);
    let oauth_state = socket.with_extension("mcp-oauth.jsonl");
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mcp");
    let addr = listener.local_addr().expect("local addr");
    let config = ServeConfig {
        tag_limits: slopd_mcp::TagLimits::default(),
        memory_state: socket.with_extension(format!("mcp-memory-{}.jsonl", addr.port())),
        request_state: socket.with_extension(format!("mcp-requests-{}.json", addr.port())),
        socket,
        oauth_state,
        token: token.map(Arc::from),
        allowed_hosts: default_allowed_hosts(addr),
        path: "/mcp".into(),
        public_url,
    };
    tokio::spawn(async move {
        serve(listener, config).await.expect("serve mcp");
    });
    addr
}

async fn start_mcp_with_request_state(
    socket: std::path::PathBuf,
    request_state: std::path::PathBuf,
) -> SocketAddr {
    slopd_mcp::set_test_run_settle_ms(350);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mcp");
    let addr = listener.local_addr().expect("local addr");
    let config = ServeConfig {
        tag_limits: slopd_mcp::TagLimits::default(),
        memory_state: socket.with_extension(format!("mcp-memory-{}.jsonl", addr.port())),
        oauth_state: socket.with_extension(format!("mcp-oauth-{}.jsonl", addr.port())),
        request_state,
        socket,
        token: None,
        allowed_hosts: default_allowed_hosts(addr),
        path: "/mcp".into(),
        public_url: None,
    };
    tokio::spawn(async move {
        serve(listener, config).await.expect("serve mcp");
    });
    addr
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .build()
        .unwrap()
}

async fn wait_for_delivery(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
    session: Option<&str>,
    path: &str,
    request_id: &str,
) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut id = 9000u64;
    loop {
        let response = call_tool_at(
            client,
            addr,
            token,
            session,
            path,
            id,
            "get_delivery_status",
            json!({ "request_id": request_id }),
        )
        .await;
        id += 1;
        let payload = tool_payload(&response);
        if payload["finished"] == true {
            return payload;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for request {request_id}: {payload}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_assistant_text(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: Option<&str>,
    path: &str,
    pane_id: &str,
    expected: &str,
) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let page = call_tool_at(
            client,
            addr,
            None,
            session,
            path,
            9300,
            "read_transcript",
            json!({"pane_id":pane_id,"role":"assistant","limit":1}),
        )
        .await;
        let page = tool_payload(&page);
        if page["records"][0]["text"].as_str().map(str::trim_end) == Some(expected) {
            assert_eq!(page["count"], 1);
            assert_eq!(page["records"][0]["role"], "assistant");
            return page;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected {expected}, got {page}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_request_pane(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
    session: Option<&str>,
    path: &str,
    request_id: &str,
) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let mut id = 9500u64;
    loop {
        let response = call_tool_at(
            client,
            addr,
            token,
            session,
            path,
            id,
            "get_delivery_status",
            json!({ "request_id": request_id }),
        )
        .await;
        id += 1;
        let payload = tool_payload(&response);
        if let Some(pane_id) = payload["pane_id"].as_str() {
            return pane_id.to_owned();
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for pane_id on {request_id}: {payload}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn rpc(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
    session: Option<&str>,
    body: Value,
) -> reqwest::Response {
    rpc_at(client, addr, token, session, "/mcp/slopctl", body).await
}

async fn rpc_at(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
    session: Option<&str>,
    path: &str,
    body: Value,
) -> reqwest::Response {
    let mut request = client
        .post(format!("http://{addr}{path}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&body);
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(session) = session {
        request = request.header("Mcp-Session-Id", session);
    }
    request.send().await.expect("mcp request")
}

fn extract_rpc_message(buf: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(buf).ok()?;
    if text.trim_start().starts_with('{') {
        return serde_json::from_str(text.trim())
            .ok()
            .filter(|value: &Value| value.get("result").is_some() || value.get("error").is_some());
    }
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if !data.starts_with('{') {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(data)
            && (value.get("result").is_some() || value.get("error").is_some())
        {
            return Some(value);
        }
    }
    None
}

async fn read_rpc_message(response: reqwest::Response) -> Value {
    let status = response.status();
    let mut stream = response.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.expect("mcp chunk"));
        if let Some(value) = extract_rpc_message(&buf) {
            assert!(status.is_success(), "mcp HTTP {status}: {value}");
            return value;
        }
    }
    panic!(
        "mcp stream ended without a JSON-RPC result: {}",
        String::from_utf8_lossy(&buf)
    )
}

async fn rpc_json(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
    session: Option<&str>,
    body: Value,
) -> Value {
    read_rpc_message(rpc(client, addr, token, session, body).await).await
}

async fn initialize(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
) -> (Value, Option<String>) {
    initialize_at(client, addr, token, "/mcp/slopctl").await
}

async fn initialize_at(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
    path: &str,
) -> (Value, Option<String>) {
    let response = rpc_at(
        client,
        addr,
        token,
        None,
        path,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        }),
    )
    .await;
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let body = read_rpc_message(response).await;
    let _ = rpc_at(
        client,
        addr,
        token,
        session.as_deref(),
        path,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        }),
    )
    .await;
    (body, session)
}

fn spawn_env() -> Option<(TestEnv, Daemon, libsloptest::tempfile::TempDir)> {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_claude");
    let mock = cargo_bin("mock_claude");
    let slopctl = cargo_bin("slopctl");
    let claude_config = libsloptest::tempfile::tempdir().unwrap();
    let claude_config_path = claude_config.path().to_path_buf();
    let env = TestEnv::new_full(
        Some(&[mock.to_str().unwrap()]),
        Some(slopctl.to_str().unwrap()),
        Some(&claude_config_path),
    )?;
    let daemon = Daemon(Some(env.spawn_slopd()));
    Some((env, daemon, claude_config))
}

fn spawn_codex_env() -> Option<(TestEnv, Daemon, libsloptest::tempfile::TempDir)> {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let env = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None)?;
    env.append_config(&format!(
        "\n[accounts.codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));
    let daemon = Daemon(Some(
        env.spawn_slopd_with_envs(&[("SLOPD_TEST_RECONCILE_INTERVAL_MS", "150")]),
    ));
    Some((env, daemon, codex_home))
}

fn spawn_failing_codex_env() -> Option<(TestEnv, Daemon, libsloptest::tempfile::TempDir)> {
    build_bin("slopd");
    build_bin("slopctl");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let env = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None)?;
    env.append_config(&format!(
        "\n[accounts.broken]\nbackend = \"codex\"\nexecutable = \"/usr/bin/false\"\nconfig_dir = {:?}\n",
        codex_home.path().to_str().unwrap(),
    ));
    let daemon = Daemon(Some(
        env.spawn_slopd_with_envs(&[("SLOPD_TEST_RECONCILE_INTERVAL_MS", "150")]),
    ));
    Some((env, daemon, codex_home))
}

fn tool_names(list: &Value) -> Vec<String> {
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_string())
        .collect()
}

async fn call_tool(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
    session: Option<&str>,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value {
    call_tool_at(
        client,
        addr,
        token,
        session,
        "/mcp/slopctl",
        id,
        name,
        arguments,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn call_tool_at(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: Option<&str>,
    session: Option<&str>,
    path: &str,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value {
    read_rpc_message(
        rpc_at(
            client,
            addr,
            token,
            session,
            path,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }),
        )
        .await,
    )
    .await
}

/// A tool's structured result, checked against the serialized copy in its
/// first text block that the spec asks servers to include for compatibility.
fn tool_payload(response: &Value) -> Value {
    let structured = response["result"]["structuredContent"].clone();
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text content: {response}"));
    assert_eq!(
        serde_json::from_str::<Value>(text).unwrap(),
        structured,
        "{response}"
    );
    structured
}

/// Protocol 2026-07-28 requires ttlMs and cacheScope on server/discover, every
/// list result, and resources/read. tools/list once omitted them, so clients
/// that parse that version strictly (Claude.ai's "refresh tool list") failed.
#[tokio::test]
async fn modern_protocol_results_carry_required_cache_fields() {
    let dir = libsloptest::tempfile::tempdir().unwrap();
    let addr = start_mcp(dir.path().join("absent.sock"), None).await;
    let client = http_client();
    for (id, method) in [
        (1, "server/discover"),
        (2, "tools/list"),
        (3, "resources/list"),
        (4, "resources/templates/list"),
    ] {
        let response = notifications::modern(&client, addr, id, method, json!({})).await;
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{method}");
        let body = read_rpc_message(response).await;
        let result = &body["result"];
        assert!(result["ttlMs"].is_u64(), "{method}: {body}");
        assert!(
            matches!(result["cacheScope"].as_str(), Some("private" | "public")),
            "{method}: {body}"
        );
        if method == "tools/list" {
            assert!(
                result["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|tool| tool["name"] == "read_transcript"),
                "{body}"
            );
        }
    }
}

#[tokio::test]
async fn lists_supervisor_tools_and_requires_bearer() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), Some("secret")).await;
    let client = http_client();

    let unauthorized = rpc(
        &client,
        addr,
        None,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }
        }),
    )
    .await;
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
    let www = unauthorized
        .headers()
        .get("www-authenticate")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(
        www.contains("resource_metadata="),
        "expected OAuth discovery challenge, got {www:?}"
    );

    let (initialized, session) = initialize(&client, addr, Some("secret")).await;
    assert_eq!(initialized["result"]["serverInfo"]["name"], "slopd-mcp");
    // Tool definitions are compiled in, so the list never changes in a session.
    assert_eq!(initialized["result"]["capabilities"]["tools"], json!({}));
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("Full slopctl-compatible"),
        "{initialized}"
    );
    assert!(instructions.contains("get_work_overview"), "{initialized}");
    assert!(instructions.contains("start_new_agent"), "{initialized}");
    assert!(
        instructions.contains("message_existing_agent"),
        "{initialized}"
    );
    assert!(
        instructions.contains("get_delivery_status"),
        "{initialized}"
    );
    assert!(instructions.contains("ask_or_tell_agent"), "{initialized}");

    let listed = rpc_json(
        &client,
        addr,
        Some("secret"),
        session.as_deref(),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }),
    )
    .await;
    let names = tool_names(&listed);
    assert_eq!(
        names,
        vec![
            "save_memory",
            "get_memory",
            "search_memories",
            "delete_memory",
            "configure_notifications",
            "switch_tmux_focus",
            "get_status",
            "get_work_overview",
            "start_new_agent",
            "fork_agent",
            "message_existing_agent",
            "interrupt_agent",
            "close_agent",
            "list_closed_agents",
            "recover_agent",
            "list_panes",
            "create_pane",
            "fork_pane",
            "kill_pane",
            "ask_or_tell_agent",
            "get_delivery_status",
            "send_prompt",
            "interrupt_pane",
            "read_transcript",
            "add_tag",
            "remove_tag",
            "list_tags",
            "create_backup",
            "restore_backup",
            "list_dead_panes",
            "revive_pane",
            "list_scopes",
            "set_scope",
            "rename_scope",
            "delete_scope",
            "add_to_scope",
            "remove_from_scope",
            "discover_tools",
            "dispatch_tool",
        ]
    );
    let send = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "send_prompt")
        .unwrap();
    assert_eq!(
        send["inputSchema"]["properties"]["pane_id"]["pattern"],
        "^(%[0-9]+|[a-z0-9][a-z0-9_-]*:[^\\s:]+)$"
    );
    assert!(
        send["description"]
            .as_str()
            .unwrap()
            .contains("ask_or_tell_agent")
    );
    assert_eq!(send["annotations"]["readOnlyHint"], false);
    assert_eq!(send["annotations"]["destructiveHint"], false);
    assert_eq!(send["annotations"]["idempotentHint"], false);
    assert_eq!(send["annotations"]["openWorldHint"], false);
    assert_eq!(send["outputSchema"]["type"], "object");
    let get_delivery_status = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "get_delivery_status")
        .unwrap();
    assert!(
        get_delivery_status["inputSchema"]["properties"]
            .get("wait_seconds")
            .is_none()
    );
    assert!(
        get_delivery_status["inputSchema"]["properties"]
            .get("limit")
            .is_none()
    );
    let result_properties = &get_delivery_status["outputSchema"]["properties"];
    assert!(result_properties.get("reply").is_none());
    assert_eq!(result_properties["finished"]["type"], "boolean");
    assert_eq!(result_properties["resource_uri"]["type"], "string");
    assert_eq!(
        result_properties["status"]["enum"],
        json!(["pending", "delivered", "failed", "cancelled", "not_found"])
    );
    for removed in [
        "answer",
        "follow_up_instruction",
        "agent_reply_received",
        "prompt",
    ] {
        assert!(result_properties.get(removed).is_none(), "{removed}");
    }
    let overview = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "get_work_overview")
        .unwrap();
    assert!(
        overview["description"]
            .as_str()
            .unwrap()
            .contains("context_before")
    );
    assert_eq!(
        overview["inputSchema"]["properties"]["context_before"]["maximum"],
        100
    );
    assert_eq!(
        overview["inputSchema"]["properties"]["context_after"]["maximum"],
        100
    );
    assert_eq!(
        overview["outputSchema"]["properties"]["panes"]["items"]["properties"]["current_activity_excerpt"]
            ["type"],
        json!(["string", "null"])
    );
    assert_eq!(
        overview["outputSchema"]["properties"]["panes"]["items"]["properties"]["context_after"]["type"],
        "array"
    );
    assert_eq!(
        overview["outputSchema"]["properties"]["panes"]["items"]["properties"]["latest_reply_excerpt"]
            ["type"],
        json!(["string", "null"])
    );
    assert!(
        overview["outputSchema"]["properties"]
            .get("answer")
            .is_none()
    );
    let list_panes = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "list_panes")
        .unwrap();
    assert!(
        list_panes["outputSchema"]["properties"]["panes"]["items"]["properties"]["state"]
            ["description"]
            .as_str()
            .unwrap()
            .contains("awaiting_input: blocked on the user")
    );
    assert_eq!(
        list_panes["outputSchema"]["properties"]["panes"]["items"]["properties"]["state"]["enum"],
        json!(["busy", "ready", "awaiting_input", "booting_up"])
    );
    for tool in listed["result"]["tools"].as_array().unwrap() {
        assert!(tool["title"].is_string(), "{tool}");
        assert!(tool["outputSchema"].is_object(), "{tool}");
        assert!(tool["annotations"].is_object(), "{tool}");
        assert_eq!(tool["annotations"]["openWorldHint"], false, "{tool}");
    }
    let expected_annotations = [
        ("switch_tmux_focus", false, false, true),
        ("get_status", true, false, true),
        ("get_work_overview", true, false, true),
        ("start_new_agent", false, false, false),
        ("fork_agent", false, false, false),
        ("message_existing_agent", false, false, false),
        ("interrupt_agent", false, true, false),
        ("list_closed_agents", true, false, true),
        ("recover_agent", false, false, true),
        ("list_panes", true, false, true),
        ("create_pane", false, false, false),
        ("fork_pane", false, false, false),
        ("kill_pane", false, true, true),
        ("ask_or_tell_agent", false, false, false),
        ("get_delivery_status", true, false, true),
        ("send_prompt", false, false, false),
        ("interrupt_pane", false, true, false),
        ("read_transcript", true, false, true),
        ("add_tag", false, false, true),
        ("remove_tag", false, true, true),
        ("list_tags", true, false, true),
        ("create_backup", false, false, false),
        ("restore_backup", false, false, true),
        ("list_dead_panes", true, false, true),
        ("revive_pane", false, false, false),
        ("discover_tools", true, false, true),
        ("dispatch_tool", false, true, false),
    ];
    for (name, read_only, destructive, idempotent) in expected_annotations {
        let tool = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert_eq!(tool["annotations"]["readOnlyHint"], read_only, "{name}");
        assert_eq!(
            tool["annotations"]["destructiveHint"], destructive,
            "{name}"
        );
        assert_eq!(tool["annotations"]["idempotentHint"], idempotent, "{name}");
    }

    let missing = call_tool(
        &client,
        addr,
        Some("secret"),
        session.as_deref(),
        3,
        "read_transcript",
        json!({ "pane_id": "%999999" }),
    )
    .await;
    assert_eq!(missing["error"]["code"], -32602, "{missing}");
    assert!(
        missing["error"]["message"]
            .as_str()
            .unwrap()
            .contains("pane %999999 is not managed by slopd"),
        "{missing}"
    );
    assert_eq!(missing["error"]["data"]["code"], "unknown_pane_id");
    assert_eq!(missing["error"]["data"]["retry_with"]["tool"], "list_panes");
    assert!(missing["error"]["data"]["valid_panes"].is_array());
}

#[tokio::test]
async fn natural_surface_separates_new_and_existing_agents() {
    let Some((env, _daemon, _codex_home)) = spawn_codex_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (initialized, session) = initialize_at(&client, addr, None, "/mcp").await;
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("start_new_agent"), "{initialized}");
    assert!(
        instructions.contains("message_existing_agent"),
        "{initialized}"
    );
    assert!(instructions.contains("close_agent"), "{initialized}");

    let listed = read_rpc_message(
        rpc_at(
            &client,
            addr,
            None,
            session.as_deref(),
            "/mcp",
            json!({ "jsonrpc": "2.0", "id": 10, "method": "tools/list" }),
        )
        .await,
    )
    .await;
    assert_eq!(
        tool_names(&listed),
        vec![
            "save_memory",
            "get_memory",
            "search_memories",
            "delete_memory",
            "configure_notifications",
            "switch_tmux_focus",
            "get_work_overview",
            "start_new_agent",
            "fork_agent",
            "message_existing_agent",
            "interrupt_agent",
            "close_agent",
            "list_closed_agents",
            "recover_agent",
            "get_delivery_status",
            "read_transcript",
            "list_scopes",
            "set_scope",
            "rename_scope",
            "delete_scope",
            "add_to_scope",
            "remove_from_scope",
            "discover_tools",
            "dispatch_tool",
        ]
    );
    for name in [
        "start_new_agent",
        "fork_agent",
        "message_existing_agent",
        "get_delivery_status",
    ] {
        let tool = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap();
        assert!(
            tool["inputSchema"]["properties"]
                .get("wait_seconds")
                .is_none(),
            "{tool}"
        );
    }
    let start = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "start_new_agent")
        .unwrap();
    assert!(
        start["inputSchema"]["properties"].get("parallel").is_none()
            && !start["description"].as_str().unwrap().contains("parallel="),
        "{start}"
    );
    let message = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "message_existing_agent")
        .unwrap();
    assert!(
        message["description"]
            .as_str()
            .unwrap()
            .contains("contacted most recently"),
        "{message}"
    );
    let result = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "get_delivery_status")
        .unwrap();
    assert!(
        result["description"].as_str().unwrap().contains("progress"),
        "{result}"
    );
    let close = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "close_agent")
        .unwrap();
    assert!(
        close["description"]
            .as_str()
            .is_some_and(|description| description.contains("one pane per call")),
        "{close}"
    );
    // Each rule is stated once, so no definition needs a long description.
    for tool in listed["result"]["tools"].as_array().unwrap() {
        let description = tool["description"].as_str().unwrap();
        assert!(description.len() <= 400, "{}: {description}", tool["name"]);
    }
    assert_eq!(close["inputSchema"]["required"], json!(["pane_id"]));
    assert_eq!(close["inputSchema"]["additionalProperties"], false);
    assert_eq!(
        close["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .len(),
        3
    );

    let hidden = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        11,
        "send_prompt",
        json!({ "pane_id": "%2", "prompt": "MUST_NOT_SEND" }),
    )
    .await;
    assert_eq!(hidden["error"]["code"], -32602, "{hidden}");

    let missing = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        12,
        "message_existing_agent",
        json!({
            "backend": "codex",
            "prompt": "MUST_NOT_CREATE"
        }),
    )
    .await;
    let missing = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&missing)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(missing["status"], "failed", "{missing}");
    assert!(missing["pane_id"].is_null(), "{missing}");
    assert!(
        missing["error"]
            .as_str()
            .is_some_and(|error| error.contains("no new agent was created")),
        "{missing}"
    );

    let started = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        13,
        "start_new_agent",
        json!({
            "account": "codex",
            "backend": "codex",
            "prompt": "NEW_INTENT_CANARY"
        }),
    )
    .await;
    let started = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&started)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(started["status"], "delivered", "{started}");
    wait_for_assistant_text(
        &client,
        addr,
        session.as_deref(),
        "/mcp",
        started["pane_id"].as_str().unwrap(),
        "mock response: NEW_INTENT_CANARY",
    )
    .await;
    let pane_id = started["pane_id"].as_str().unwrap().to_string();

    let messaged = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        14,
        "message_existing_agent",
        json!({
            "account": "codex",
            "prompt": "EXISTING_INTENT_CANARY"
        }),
    )
    .await;
    let messaged = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&messaged)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(messaged["status"], "delivered", "{messaged}");
    assert_eq!(messaged["pane_id"], pane_id, "{messaged}");
    wait_for_assistant_text(
        &client,
        addr,
        session.as_deref(),
        "/mcp",
        messaged["pane_id"].as_str().unwrap(),
        "mock response: EXISTING_INTENT_CANARY",
    )
    .await;

    let overview = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        15,
        "get_work_overview",
        json!({}),
    )
    .await;
    let overview = tool_payload(&overview);
    assert_eq!(overview["count"], 1, "{overview}");
    assert_eq!(overview["panes"][0]["pane_id"], pane_id, "{overview}");
}

fn pane_process_args(env: &TestEnv, pane: &str) -> Vec<String> {
    let pid = env
        .tmux
        .tmux()
        .args(["display-message", "-p", "-t", pane, "#{pane_pid}"])
        .output()
        .unwrap();
    assert!(pid.status.success());
    let pid = String::from_utf8(pid.stdout).unwrap();
    std::fs::read(format!("/proc/{}/cmdline", pid.trim()))
        .unwrap()
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8(part.to_vec()).unwrap())
        .collect()
}

#[tokio::test]
async fn new_agents_launch_with_the_requested_model_and_existing_ones_refuse_it() {
    let Some((env, _daemon, _codex_home)) = spawn_codex_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize_at(&client, addr, None, "/mcp").await;

    let listed = read_rpc_message(
        rpc_at(
            &client,
            addr,
            None,
            session.as_deref(),
            "/mcp",
            json!({ "jsonrpc": "2.0", "id": 200, "method": "tools/list" }),
        )
        .await,
    )
    .await;
    let schema = |name: &str| {
        listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap()["inputSchema"]
            .clone()
    };
    assert_eq!(
        schema("start_new_agent")["properties"]["model"]["type"],
        "string"
    );
    assert!(
        schema("message_existing_agent")["properties"]
            .get("model")
            .is_none()
    );

    for (id, model) in [
        (201, "--dangerously-skip-permissions"),
        (202, "haiku sonnet"),
    ] {
        let rejected = call_tool_at(
            &client,
            addr,
            None,
            session.as_deref(),
            "/mcp",
            id,
            "start_new_agent",
            json!({ "account": "codex", "prompt": "MUST_NOT_START", "model": model }),
        )
        .await;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    }
    for (id, arguments) in [
        (207, json!({ "account": "codex", "effort": "ultra" })),
        (208, json!({ "backend": "opencode", "effort": "high" })),
        (
            209,
            json!({ "account": "no-such-account", "effort": "high" }),
        ),
    ] {
        let mut arguments = arguments;
        arguments["prompt"] = json!("MUST_NOT_START");
        let rejected = call_tool_at(
            &client,
            addr,
            None,
            session.as_deref(),
            "/mcp",
            id,
            "start_new_agent",
            arguments,
        )
        .await;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    }

    let started = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        203,
        "start_new_agent",
        json!({
            "account": "codex",
            "prompt": "MODEL_CANARY",
            "model": "mock-model-1.5",
            "effort": "Max"
        }),
    )
    .await;
    let started = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&started)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(started["status"], "delivered", "{started}");
    wait_for_assistant_text(
        &client,
        addr,
        session.as_deref(),
        "/mcp",
        started["pane_id"].as_str().unwrap(),
        "mock response: MODEL_CANARY",
    )
    .await;
    let pane_id = started["pane_id"].as_str().unwrap().to_string();
    let args = pane_process_args(&env, &pane_id);
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--model", "mock-model-1.5"]),
        "{args:?}"
    );
    assert!(
        args.windows(2)
            .any(|pair| pair == ["-c", "model_reasoning_effort=max"]),
        "{args:?}"
    );

    let existing = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        204,
        "message_existing_agent",
        json!({ "pane_id": pane_id, "prompt": "MUST_NOT_SEND", "model": "other-model" }),
    )
    .await;
    assert_eq!(existing["error"]["code"], -32602, "{existing}");
    assert!(
        existing["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("keeps the model and effort it started with")),
        "{existing}"
    );

    let (_, full_session) = initialize(&client, addr, None).await;
    let automatic = call_tool(
        &client,
        addr,
        None,
        full_session.as_deref(),
        205,
        "ask_or_tell_agent",
        json!({ "account": "codex", "prompt": "MUST_NOT_SEND", "model": "other-model" }),
    )
    .await;
    assert_eq!(automatic["error"]["code"], -32602, "{automatic}");

    let transcript = call_tool(
        &client,
        addr,
        None,
        full_session.as_deref(),
        206,
        "read_transcript",
        json!({ "pane_id": pane_id }),
    )
    .await;
    let transcript = transcript.to_string();
    assert!(transcript.contains("MODEL_CANARY"), "{transcript}");
    assert!(!transcript.contains("MUST_NOT_SEND"), "{transcript}");
}

#[tokio::test]
async fn claude_agents_take_effort_and_existing_ones_refuse_it() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize_at(&client, addr, None, "/mcp").await;

    // The default account is Claude, which has no "minimal" level.
    let rejected = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        300,
        "start_new_agent",
        json!({ "prompt": "MUST_NOT_START", "effort": "minimal" }),
    )
    .await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert!(
        rejected["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("low, medium, high, xhigh, max")),
        "{rejected}"
    );

    let started = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        301,
        "start_new_agent",
        json!({ "prompt": "EFFORT_CANARY", "effort": "max" }),
    )
    .await;
    let started = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&started)["request_id"].as_str().unwrap(),
    )
    .await;
    let pane_id = started["pane_id"].as_str().unwrap().to_string();
    let args = pane_process_args(&env, &pane_id);
    assert!(
        args.windows(2).any(|pair| pair == ["--effort", "max"]),
        "{args:?}"
    );

    let existing = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        302,
        "message_existing_agent",
        json!({ "pane_id": pane_id, "prompt": "MUST_NOT_SEND", "effort": "low" }),
    )
    .await;
    assert_eq!(existing["error"]["code"], -32602, "{existing}");
}

#[tokio::test]
async fn independent_starts_and_forks_run_while_another_agent_is_booting() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_claude");
    let mock = cargo_bin("mock_claude");
    let slopctl = cargo_bin("slopctl");
    let home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(
        Some(&[mock.to_str().unwrap()]),
        Some(slopctl.to_str().unwrap()),
        Some(&home.path().to_path_buf()),
    ) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    // Keep the first pane booting until we close it. Accepting a second
    // request alone would miss a lock held across the readiness wait.
    env.append_config(&format!(
        "\n[accounts.slow]\nexecutable = [{mock:?}, \"--mock-session-start=skip\"]\n"
    ));
    let _daemon = Daemon(Some(env.spawn_slopd()));
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize_at(&client, addr, None, "/mcp").await;
    let session = session.as_deref();
    let call = |id, name, args| call_tool_at(&client, addr, None, session, "/mcp", id, name, args);

    let args = json!({"account": "slow", "prompt": "slow start"});
    let first = tool_payload(&call(160, "start_new_agent", args.clone()).await);
    let first_id = first["request_id"].as_str().unwrap();
    let slow = wait_for_request_pane(&client, addr, None, session, "/mcp", first_id).await;
    let retry = tool_payload(&call(161, "start_new_agent", args).await);
    assert_eq!(retry["request_reused"], true, "{retry}");
    assert_eq!(retry["request_id"], first_id);

    let second = tool_payload(&call(162, "start_new_agent", json!({"prompt": "fast start"})).await);
    assert_eq!(second["status"], "pending", "{second}");
    let started = wait_for_delivery(
        &client,
        addr,
        None,
        session,
        "/mcp",
        second["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(started["status"], "delivered", "{started}");
    let source = started["pane_id"].as_str().unwrap();
    assert_ne!(source, slow);

    let fork = tool_payload(
        &call(
            163,
            "fork_agent",
            json!({"pane_id": source, "prompt": "fork"}),
        )
        .await,
    );
    let forked = wait_for_delivery(
        &client,
        addr,
        None,
        session,
        "/mcp",
        fork["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(forked["status"], "delivered", "{forked}");
    assert_ne!(forked["pane_id"], source);
    let pending =
        tool_payload(&call(164, "get_delivery_status", json!({"request_id": first_id})).await);
    assert_eq!(pending["status"], "pending", "{pending}");
    let closed = call(165, "close_agent", json!({"pane_id": slow})).await;
    assert_eq!(tool_payload(&closed)["closed"], true, "{closed}");
}

#[tokio::test]
async fn natural_surface_closes_only_the_named_agent() {
    let Some((env, _daemon, _codex_home)) = spawn_codex_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, control_session) = initialize(&client, addr, None).await;
    let (_, session) = initialize_at(&client, addr, None, "/mcp").await;

    let mut pane_ids = Vec::new();
    for id in [170, 171] {
        let started = call_tool(
            &client,
            addr,
            None,
            control_session.as_deref(),
            id,
            "create_pane",
            json!({ "account": "codex", "backend": "codex", "ready_timeout": 20 }),
        )
        .await;
        let started = tool_payload(&started);
        pane_ids.push(started["pane_id"].as_str().unwrap().to_string());
    }

    let closed = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        172,
        "close_agent",
        json!({ "pane_id": pane_ids[0] }),
    )
    .await;
    let closed = tool_payload(&closed);
    assert_eq!(closed["pane_id"], pane_ids[0], "{closed}");
    assert_eq!(closed["closed"], true, "{closed}");

    let overview = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        173,
        "get_work_overview",
        json!({}),
    )
    .await;
    let overview = tool_payload(&overview);
    assert_eq!(overview["count"], 1, "{overview}");
    assert_eq!(overview["panes"][0]["pane_id"], pane_ids[1], "{overview}");

    let bulk = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        174,
        "close_agent",
        json!({ "pane_id": pane_ids }),
    )
    .await;
    assert_eq!(bulk["error"]["code"], -32602, "{bulk}");

    let closed = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        175,
        "close_agent",
        json!({ "pane_id": overview["panes"][0]["pane_id"] }),
    )
    .await;
    assert_eq!(tool_payload(&closed)["closed"], true, "{closed}");
}

/// A client whose tool list predates a deploy reaches new tools through
/// discover_tools and dispatch_tool, which go through the same checks and
/// handlers as direct calls on that endpoint.
#[tokio::test]
async fn natural_surface_discovers_and_dispatches_tools_by_name() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (initialized, session) = initialize_at(&client, addr, None, "/mcp").await;
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("discover_tools"), "{initialized}");
    assert!(instructions.contains("dispatch_tool"), "{initialized}");
    let call = |id: u64, name: &'static str, arguments: Value| {
        let client = client.clone();
        let session = session.clone();
        async move {
            call_tool_at(
                &client,
                addr,
                None,
                session.as_deref(),
                "/mcp",
                id,
                name,
                arguments,
            )
            .await
        }
    };

    let listed = read_rpc_message(
        rpc_at(
            &client,
            addr,
            None,
            session.as_deref(),
            "/mcp",
            json!({ "jsonrpc": "2.0", "id": 190, "method": "tools/list" }),
        )
        .await,
    )
    .await;
    let discovered = tool_payload(&call(191, "discover_tools", json!({})).await);
    assert_eq!(
        discovered["tools"], listed["result"]["tools"],
        "{discovered}"
    );
    assert_eq!(
        discovered["dispatch_excluded"],
        json!(["discover_tools", "dispatch_tool"])
    );
    let rejected = call(192, "discover_tools", json!({ "name": "fork_agent" })).await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");

    let mut direct = tool_payload(&call(193, "get_work_overview", json!({})).await);
    // The first overview of a client has nothing to compare with; the
    // dispatched one is that client's second.
    assert_eq!(
        direct.as_object_mut().unwrap().remove("first_overview"),
        Some(json!(true))
    );
    let dispatched = call(
        194,
        "dispatch_tool",
        json!({ "name": "get_work_overview", "arguments": {} }),
    )
    .await;
    assert_eq!(tool_payload(&dispatched), direct, "{dispatched}");

    let started = call(
        195,
        "dispatch_tool",
        json!({
            "name": "start_new_agent",
            "arguments": { "prompt": "DISPATCH_SOURCE_CANARY" }
        }),
    )
    .await;
    let started = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&started)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(started["status"], "delivered", "{started}");
    let source = started["pane_id"].as_str().unwrap().to_string();
    let forked = call(
        196,
        "dispatch_tool",
        json!({
            "name": "fork_agent",
            "arguments": { "pane_id": source, "prompt": "DISPATCH_FORK_CANARY" }
        }),
    )
    .await;
    let forked = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&forked)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(forked["status"], "delivered", "{forked}");
    assert_ne!(forked["pane_id"], source, "{forked}");

    let invalid = call(
        197,
        "dispatch_tool",
        json!({ "name": "fork_agent", "arguments": { "prompt": "DISPATCH_NO_SOURCE" } }),
    )
    .await;
    assert_eq!(invalid["error"]["code"], -32602, "{invalid}");

    for (id, arguments) in [
        (198, json!({ "name": "list_panes", "arguments": {} })),
        (199, json!({ "name": "no_such_tool", "arguments": {} })),
        (200, json!({ "name": "dispatch_tool", "arguments": {} })),
        (201, json!({ "name": "discover_tools", "arguments": {} })),
        (
            202,
            json!({ "name": "get_work_overview", "arguments": "{}" }),
        ),
        (203, json!({ "name": "get_work_overview" })),
        (
            204,
            json!({ "name": "get_work_overview", "arguments": {}, "extra": true }),
        ),
    ] {
        let rejected = call(id, "dispatch_tool", arguments.clone()).await;
        assert_eq!(rejected["error"]["code"], -32602, "{arguments} {rejected}");
    }
}

/// fork_agent starts a new agent on a copy of an existing agent's
/// conversation and gives only the fork the new task.
#[tokio::test]
async fn natural_surface_forks_an_agent_with_its_conversation() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (initialized, session) = initialize_at(&client, addr, None, "/mcp").await;
    assert!(
        initialized["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("fork_agent"),
        "{initialized}"
    );
    let call = |id: u64, name: &'static str, arguments: Value| {
        let client = client.clone();
        let session = session.clone();
        async move {
            call_tool_at(
                &client,
                addr,
                None,
                session.as_deref(),
                "/mcp",
                id,
                name,
                arguments,
            )
            .await
        }
    };

    let missing = call(180, "fork_agent", json!({ "prompt": "FORK_CHILD_CANARY" })).await;
    assert_eq!(missing["error"]["code"], -32602, "{missing}");

    let started = call(
        181,
        "start_new_agent",
        json!({ "prompt": "FORK_SOURCE_CANARY", "tag": "project-a", "tags": ["worker"] }),
    )
    .await;
    let started = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&started)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(started["status"], "delivered", "{started}");
    let source = started["pane_id"].as_str().unwrap().to_string();

    let forked = call(
        182,
        "fork_agent",
        json!({ "pane_id": source, "prompt": "FORK_CHILD_CANARY", "tags": ["review"] }),
    )
    .await;
    let forked = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&forked)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(forked["status"], "delivered", "{forked}");
    wait_for_assistant_text(
        &client,
        addr,
        session.as_deref(),
        "/mcp",
        forked["pane_id"].as_str().unwrap(),
        "mock response to: FORK_CHILD_CANARY",
    )
    .await;
    assert!(forked.get("request_reused").is_none(), "{forked}");
    let fork = forked["pane_id"].as_str().unwrap().to_string();
    assert_ne!(fork, source, "{forked}");

    let repeated = call(
        183,
        "fork_agent",
        json!({ "pane_id": source, "prompt": "FORK_CHILD_CANARY", "tags": ["review"] }),
    )
    .await;
    let repeated = tool_payload(&repeated);
    assert_eq!(repeated["request_reused"], true, "{repeated}");
    assert_eq!(repeated["request_id"], forked["request_id"], "{repeated}");

    let overview = call(
        184,
        "get_work_overview",
        json!({ "pane_id": fork, "context_before": 2 }),
    )
    .await;
    let overview = tool_payload(&overview);
    let pane = &overview["panes"][0];
    assert!(pane["tags"].as_array().unwrap().contains(&json!("review")));
    assert_eq!(pane["last_request_excerpt"], "FORK_CHILD_CANARY", "{pane}");
    assert_eq!(
        pane["context_before"],
        json!([
            { "role": "user", "kind": "request", "text": "FORK_SOURCE_CANARY" },
            { "role": "assistant", "kind": "reply", "text": "mock response to: FORK_SOURCE_CANARY" },
        ]),
        "{pane}"
    );

    let overview = call(185, "get_work_overview", json!({ "pane_id": source })).await;
    let overview = tool_payload(&overview);
    assert_eq!(
        overview["panes"][0]["last_request_excerpt"], "FORK_SOURCE_CANARY",
        "{overview}"
    );

    let followed = call(
        186,
        "message_existing_agent",
        json!({ "prompt": "FORK_FOLLOW_UP_CANARY" }),
    )
    .await;
    let followed = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&followed)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(followed["pane_id"], fork, "{followed}");

    let unknown = call(
        187,
        "fork_agent",
        json!({ "pane_id": "%999999", "prompt": "FORK_UNKNOWN_CANARY" }),
    )
    .await;
    let unknown = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&unknown)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(unknown["status"], "failed", "{unknown}");
    assert!(unknown["pane_id"].is_null(), "{unknown}");
    let overview = call(188, "get_work_overview", json!({})).await;
    assert_eq!(tool_payload(&overview)["count"], 2, "{overview}");
}

/// list_closed_agents shows a closed conversation once, and recover_agent
/// reopens it in a new pane with its conversation, on both endpoints. A
/// repeated recovery returns the open pane instead of a second agent.
#[tokio::test]
async fn natural_surface_lists_and_recovers_closed_agents() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (initialized, session) = initialize_at(&client, addr, None, "/mcp").await;
    let instructions = initialized["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("list_closed_agents"), "{initialized}");
    assert!(instructions.contains("recover_agent"), "{initialized}");
    let (full_initialized, full_session) = initialize(&client, addr, None).await;
    assert!(
        full_initialized["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("recover_agent"),
        "{full_initialized}"
    );
    let call = |id: u64, name: &'static str, arguments: Value| {
        let client = client.clone();
        let session = session.clone();
        async move {
            call_tool_at(
                &client,
                addr,
                None,
                session.as_deref(),
                "/mcp",
                id,
                name,
                arguments,
            )
            .await
        }
    };
    // The closed agent once it reaches the graveyard, polled because the
    // daemon records a death after the kill returns.
    let closed_entry = |id: u64, pane_id: String| async move {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let listed = tool_payload(&call(id, "list_closed_agents", json!({})).await);
            if let Some(entry) = listed["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|entry| entry["pane_id"] == pane_id)
            {
                break (listed.clone(), entry.clone());
            }
            assert!(std::time::Instant::now() < deadline, "{listed}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    let empty = tool_payload(&call(210, "list_closed_agents", json!({})).await);
    assert_eq!(empty["count"], 0, "{empty}");
    assert_eq!(empty["agents"], json!([]), "{empty}");

    let started = call(
        211,
        "start_new_agent",
        json!({ "prompt": "RECOVER_SOURCE_CANARY" }),
    )
    .await;
    let started = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&started)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(started["status"], "delivered", "{started}");
    let source = started["pane_id"].as_str().unwrap().to_string();
    let closed = call(212, "close_agent", json!({ "pane_id": source })).await;
    assert_eq!(tool_payload(&closed)["closed"], true, "{closed}");

    let (listed, entry) = closed_entry(213, source.clone()).await;
    assert_eq!(listed["count"], 1, "{listed}");
    assert_eq!(listed["more"], false, "{listed}");
    assert_eq!(entry["cause"], "deliberate_kill", "{entry}");
    assert_eq!(entry["backend"], "claude", "{entry}");
    assert_eq!(entry["closed_ago"], "just now", "{entry}");
    assert!(entry["closed_at_unix_ms"].as_u64().unwrap() > 0, "{entry}");
    assert_eq!(entry["pane_id"], source, "{entry}");
    let grave_id = entry["grave_id"].as_str().unwrap().to_string();

    let unmatched = call(
        214,
        "list_closed_agents",
        json!({ "query": "no-such-closed-agent" }),
    )
    .await;
    assert_eq!(tool_payload(&unmatched)["count"], 0, "{unmatched}");
    let dispatched = call(
        215,
        "dispatch_tool",
        json!({ "name": "list_closed_agents", "arguments": {} }),
    )
    .await;
    assert_eq!(
        tool_payload(&dispatched)["agents"],
        listed["agents"],
        "{dispatched}"
    );
    let full = call_tool(
        &client,
        addr,
        None,
        full_session.as_deref(),
        216,
        "list_closed_agents",
        json!({}),
    )
    .await;
    assert_eq!(tool_payload(&full)["agents"], listed["agents"], "{full}");

    let recovered = call(
        217,
        "recover_agent",
        json!({ "grave_id": grave_id, "tags": ["recovered"] }),
    )
    .await;
    let recovered = tool_payload(&recovered);
    let revived = recovered["pane_id"].as_str().unwrap().to_string();
    let tagged = tool_payload(&call(231, "get_work_overview", json!({"pane_id": revived})).await);
    assert!(
        tagged["panes"][0]["tags"]
            .as_array()
            .unwrap()
            .contains(&json!("recovered"))
    );
    assert_ne!(revived, source, "{recovered}");
    assert_eq!(recovered["recovered_from_pane_id"], source, "{recovered}");
    assert_eq!(recovered["grave_id"], grave_id, "{recovered}");
    assert_eq!(recovered["already_open"], false, "{recovered}");
    assert_eq!(recovered["ready"], true, "{recovered}");
    assert_eq!(recovered["state"], "ready", "{recovered}");

    let overview = call(218, "get_work_overview", json!({ "pane_id": revived })).await;
    let overview = tool_payload(&overview);
    let pane = &overview["panes"][0];
    assert_eq!(
        pane["last_request_excerpt"], "RECOVER_SOURCE_CANARY",
        "{pane}"
    );
    assert_eq!(
        pane["latest_reply_excerpt"], "mock response to: RECOVER_SOURCE_CANARY",
        "{pane}"
    );
    let listed = tool_payload(&call(219, "list_closed_agents", json!({})).await);
    assert_eq!(listed["count"], 0, "{listed}");

    for (id, arguments) in [
        (220, json!({ "grave_id": grave_id })),
        (221, json!({ "pane_id": source })),
    ] {
        let repeated = tool_payload(&call(id, "recover_agent", arguments.clone()).await);
        assert_eq!(repeated["pane_id"], revived, "{arguments} {repeated}");
        assert_eq!(repeated["already_open"], true, "{arguments} {repeated}");
    }
    let tags = call_tool(
        &client,
        addr,
        None,
        full_session.as_deref(),
        222,
        "list_tags",
        json!({ "pane_id": revived }),
    )
    .await;
    assert_eq!(
        tool_payload(&tags)["tags"],
        json!(["recovered", "slopd-mcp"]),
        "{tags}"
    );

    let followed = call(
        223,
        "message_existing_agent",
        json!({ "pane_id": revived, "prompt": "RECOVER_FOLLOW_UP_CANARY" }),
    )
    .await;
    let followed = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        tool_payload(&followed)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(followed["status"], "delivered", "{followed}");
    wait_for_assistant_text(
        &client,
        addr,
        session.as_deref(),
        "/mcp",
        followed["pane_id"].as_str().unwrap(),
        "mock response to: RECOVER_FOLLOW_UP_CANARY",
    )
    .await;

    // Closing the recovered pane leaves two graves of one conversation; the
    // list shows only the newest, and its old pane_id recovers it again
    // with everything said so far.
    let closed = call(224, "close_agent", json!({ "pane_id": revived })).await;
    assert_eq!(tool_payload(&closed)["closed"], true, "{closed}");
    let (listed, entry) = closed_entry(225, revived.clone()).await;
    assert_eq!(listed["count"], 1, "{listed}");
    assert_ne!(entry["grave_id"], grave_id, "{entry}");
    let again = tool_payload(&call(226, "recover_agent", json!({ "pane_id": revived })).await);
    assert_eq!(again["already_open"], false, "{again}");
    assert_eq!(again["recovered_from_pane_id"], revived, "{again}");
    let again_id = again["pane_id"].as_str().unwrap().to_string();
    let overview = call(
        227,
        "get_work_overview",
        json!({ "pane_id": again_id, "context_before": 2 }),
    )
    .await;
    let overview = tool_payload(&overview);
    let pane = &overview["panes"][0];
    assert_eq!(
        pane["last_request_excerpt"], "RECOVER_FOLLOW_UP_CANARY",
        "{pane}"
    );
    assert_eq!(
        pane["context_before"],
        json!([
            { "role": "user", "kind": "request", "text": "RECOVER_SOURCE_CANARY" },
            { "role": "assistant", "kind": "reply", "text": "mock response to: RECOVER_SOURCE_CANARY" },
        ]),
        "{pane}"
    );

    for (id, arguments, code) in [
        (228, json!({}), "missing_closed_agent"),
        (
            229,
            json!({ "grave_id": "ffffffff" }),
            "unknown_closed_agent",
        ),
        (230, json!({ "pane_id": "%999999" }), "unknown_closed_agent"),
        (231, json!({ "pane_id": "170" }), "invalid_pane_id"),
        (232, json!({ "grave_id": 7 }), "invalid_argument"),
        (
            233,
            json!({ "grave_id": grave_id, "prompt": "x" }),
            "invalid_argument",
        ),
    ] {
        let rejected = call(id, "recover_agent", arguments.clone()).await;
        assert_eq!(rejected["error"]["code"], -32602, "{arguments} {rejected}");
        assert_eq!(
            rejected["error"]["data"]["code"], code,
            "{arguments} {rejected}"
        );
    }
    for (id, arguments) in [
        (234, json!({ "limit": 0 })),
        (235, json!({ "limit": 51 })),
        (236, json!({ "query": ["quest"] })),
        (237, json!({ "pane_id": source })),
    ] {
        let rejected = call(id, "list_closed_agents", arguments.clone()).await;
        assert_eq!(rejected["error"]["code"], -32602, "{arguments} {rejected}");
    }
    let overview = tool_payload(&call(238, "get_work_overview", json!({})).await);
    assert_eq!(overview["count"], 1, "{overview}");
}

#[tokio::test]
async fn natural_surface_returns_immediately_without_blocking() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize_at(&client, addr, None, "/mcp").await;

    // Removed arguments are rejected even for clients with a cached schema.
    for (id, name, args) in [
        (
            15,
            "start_new_agent",
            json!({ "prompt": "hi", "wait_seconds": 5 }),
        ),
        (
            16,
            "message_existing_agent",
            json!({ "prompt": "hi", "wait_seconds": 5 }),
        ),
        (
            17,
            "fork_agent",
            json!({ "pane_id": "%1", "prompt": "hi", "wait_seconds": 5 }),
        ),
        (18, "get_delivery_status", json!({ "wait_seconds": 5 })),
        (
            20,
            "start_new_agent",
            json!({ "prompt": "hi", "parallel": true }),
        ),
    ] {
        let rejected = call_tool_at(
            &client,
            addr,
            None,
            session.as_deref(),
            "/mcp",
            id,
            name,
            args,
        )
        .await;
        assert_eq!(rejected["error"]["code"], -32602, "{name} {rejected}");
    }

    let before = std::time::Instant::now();
    let response = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        19,
        "start_new_agent",
        json!({ "prompt": "::mock sleep 10s" }),
    )
    .await;
    let elapsed = before.elapsed();
    assert!(
        elapsed < Duration::from_secs(2),
        "start_new_agent blocked for {elapsed:?}"
    );
    assert!(
        response["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|block| block["type"] == "resource_link"
                && block["uri"]
                    .as_str()
                    .is_some_and(|uri| uri.starts_with("slopd://requests/"))),
        "{response}"
    );
    let pending = tool_payload(&response);
    assert_eq!(pending["status"], "pending", "{pending}");
    assert_eq!(pending["finished"], false, "{pending}");
    let request_id = pending["request_id"].as_str().unwrap();
    assert_eq!(
        pending["resource_uri"],
        format!("slopd://requests/{request_id}"),
        "{pending}"
    );
    // A pending result is only facts: no reply, error, or routing text yet.
    let mut keys = pending
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect::<Vec<_>>();
    keys.retain(|k| k != "pane_id");
    assert_eq!(
        keys,
        ["finished", "request_id", "resource_uri", "status"],
        "{pending}"
    );
}

#[tokio::test]
async fn restart_recovers_delivery_only_and_drops_legacy_reply_text() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let run = env.slopctl_raw(&["run", "--ready-timeout", "20"]);
    assert!(run.status.success(), "slopctl run failed: {run:?}");
    let pane_id = String::from_utf8_lossy(&run.stdout).trim().to_string();
    let prompt = "summarise the pipeline";

    let state = env
        .socket_path()
        .with_extension("mcp-requests-restart.json");
    let request = |id: &str, delivered: bool| {
        json!({
            "request_id": id,
            "pane_id": pane_id,
            "prompt": prompt,
            "created_at_unix_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64,
            "delivered": delivered,
            "after_cursor": 42,
            "reply": "must never be returned",
            "status": "pending",
        })
    };
    std::fs::write(
        &state,
        serde_json::to_vec(&json!({
            "version": 1,
            "requests": [request("delivered", true), request("undelivered", false)],
        }))
        .unwrap(),
    )
    .unwrap();

    let addr = start_mcp_with_request_state(env.socket_path(), state.clone()).await;
    let client = http_client();
    let (_, session) = initialize_at(&client, addr, None, "/mcp").await;
    let result =
        wait_for_delivery(&client, addr, None, session.as_deref(), "/mcp", "delivered").await;
    assert_eq!(result["status"], "delivered", "{result}");
    assert!(result.get("reply").is_none());
    let invalid = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        4,
        "read_transcript",
        json!({"request_id":"delivered", "pane_id":pane_id}),
    )
    .await;
    assert_eq!(invalid["error"]["code"], -32602, "{invalid}");

    let result = call_tool_at(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp",
        3,
        "get_delivery_status",
        json!({ "request_id": "undelivered" }),
    )
    .await;
    let result = tool_payload(&result);
    assert_eq!(result["status"], "failed", "{result}");
    assert!(
        result["error"].as_str().unwrap().contains("restarted"),
        "{result}"
    );

    // The outcome is saved for the next restart.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let saved: Value = serde_json::from_slice(&std::fs::read(&state).unwrap()).unwrap();
        let statuses = saved["requests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|request| request["status"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        if statuses == ["delivered", "failed"] {
            assert_eq!(saved["version"], 2);
            assert!(saved["requests"][0].get("reply").is_none());
            assert!(saved["requests"][0].get("after_cursor").is_none());
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{saved}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn transcript_pages_preserve_whole_messages_and_exclusive_cursors() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let run = env.slopctl_raw(&["run", "--ready-timeout", "20"]);
    assert!(run.status.success(), "slopctl run failed: {run:?}");
    let pane_id = String::from_utf8_lossy(&run.stdout).trim().to_string();
    let prompt = (0..60)
        .map(|index| format!("part{index}"))
        .collect::<Vec<_>>()
        .join(" ");
    let sent = env.slopctl_raw(&["send", &pane_id, &prompt]);
    assert!(sent.status.success(), "slopctl send failed: {sent:?}");
    let expected = format!("mock response to: {prompt}");

    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize_at(&client, addr, None, "/mcp").await;
    let session = session.as_deref();

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let overview = loop {
        let overview = call_tool_at(
            &client,
            addr,
            None,
            session,
            "/mcp",
            2,
            "get_work_overview",
            json!({ "pane_id": pane_id }),
        )
        .await;
        let overview = tool_payload(&overview);
        if overview["panes"][0]["latest_reply_excerpt"].is_string() {
            break overview;
        }
        assert!(std::time::Instant::now() < deadline, "{overview}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert_eq!(
        overview["panes"][0]["latest_reply_truncated"], true,
        "{overview}"
    );

    let page = wait_for_assistant_text(&client, addr, session, "/mcp", &pane_id, &expected).await;
    let cursor = page["records"][0]["cursor"].as_u64().unwrap();
    assert_eq!(page["next_before"], cursor);
    let before = call_tool_at(
        &client,
        addr,
        None,
        session,
        "/mcp",
        3,
        "read_transcript",
        json!({"pane_id":pane_id, "before":cursor,"role":"user"}),
    )
    .await;
    let before = tool_payload(&before);
    assert_eq!(before["count"], 1);
    assert_eq!(
        before["records"][0]["text"].as_str().unwrap().trim_end(),
        prompt
    );
    assert!(before["records"][0]["cursor"].as_u64().unwrap() < cursor);
    assert!(before["next_before"].is_null());

    // Put two assistant messages more than a raw page apart in the test
    // pane's JSONL. A user steer after both must leave both messages visible.
    use std::io::Write;
    let panes: Vec<libslop::PaneInfo> =
        serde_json::from_slice(&env.slopctl(&["ps", "--json"]).stdout).unwrap();
    let path = panes
        .iter()
        .find(|p| p.pane_id == pane_id)
        .unwrap()
        .transcript_path
        .as_ref()
        .unwrap();
    let mut transcript = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    for _ in 0..45 {
        writeln!(
            transcript,
            "{}",
            json!({"type":"user", "isCompactSummary":true,"message":{"content":"summary"}})
        )
        .unwrap();
    }
    for record in [
        json!({"type":"assistant","message":{"content":[{"type":"text","text":"Extra note"}]}}),
        json!({"type":"attachment","attachment":{"type":"queued_command","commandMode":"prompt","prompt":"again"}}),
    ] {
        writeln!(transcript, "{record}").unwrap();
    }
    let filtered = call_tool_at(
        &client,
        addr,
        None,
        session,
        "/mcp",
        5,
        "read_transcript",
        json!({"pane_id":pane_id,"limit":2,"role":"assistant"}),
    )
    .await;
    let filtered = tool_payload(&filtered);
    assert_eq!(filtered["count"], 2, "{filtered}");
    assert_eq!(filtered["records"][0], page["records"][0]);
    assert_eq!(filtered["records"][1]["text"], "Extra note");
    assert_eq!(filtered["next_before"], cursor);
    let recent = call_tool_at(
        &client,
        addr,
        None,
        session,
        "/mcp",
        6,
        "read_transcript",
        json!({"pane_id":pane_id,"limit":2}),
    )
    .await;
    let recent = tool_payload(&recent);
    assert_eq!(recent["records"][0], filtered["records"][1]);
    assert_eq!(recent["records"][1]["text"], "again");
}

#[tokio::test]
async fn lifecycle_and_metadata_tools_round_trip() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, None).await;
    let session = session.as_deref();

    let run = call_tool(
        &client,
        addr,
        None,
        session,
        10,
        "create_pane",
        json!({ "ready_timeout": 20 }),
    )
    .await;
    let run = tool_payload(&run);
    let pane_id = run["pane_id"].as_str().unwrap().to_string();
    assert_eq!(run["ready"], true, "{run}");
    let tags = call_tool(
        &client,
        addr,
        None,
        session,
        100,
        "list_tags",
        json!({ "pane_id": pane_id }),
    )
    .await;
    assert_eq!(tool_payload(&tags)["tags"], json!(["slopd-mcp"]));

    let tagged = call_tool(
        &client,
        addr,
        None,
        session,
        11,
        "add_tag",
        json!({ "pane_id": pane_id, "tag": "mcp-parity" }),
    )
    .await;
    assert_eq!(tool_payload(&tagged)["tag"], "mcp-parity");
    let tags = call_tool(
        &client,
        addr,
        None,
        session,
        12,
        "list_tags",
        json!({ "pane_id": pane_id }),
    )
    .await;
    let tags = tool_payload(&tags);
    let tags = tags["tags"].as_array().unwrap();
    assert!(tags.iter().any(|tag| tag == "slopd-mcp"), "{tags:?}");
    assert!(tags.iter().any(|tag| tag == "mcp-parity"), "{tags:?}");
    let untagged = call_tool(
        &client,
        addr,
        None,
        session,
        13,
        "remove_tag",
        json!({ "pane_id": pane_id, "tag": "mcp-parity" }),
    )
    .await;
    assert_eq!(tool_payload(&untagged)["tag"], "mcp-parity");
    let untagged = call_tool(
        &client,
        addr,
        None,
        session,
        101,
        "remove_tag",
        json!({ "pane_id": pane_id, "tag": "slopd-mcp" }),
    )
    .await;
    assert_eq!(tool_payload(&untagged)["tag"], "slopd-mcp");

    let waited = call_tool(
        &client,
        addr,
        None,
        session,
        14,
        "wait_for_event",
        json!({
            "advanced": true,
            "pane_id": pane_id,
            "until": ["seeded_current=true"],
            "timeout": 5
        }),
    )
    .await;
    let waited = tool_payload(&waited);
    assert_eq!(waited["snapshot"], true, "{waited}");

    let backup = call_tool(&client, addr, None, session, 17, "create_backup", json!({})).await;
    assert!(tool_payload(&backup)["count"].as_u64().unwrap() >= 1);

    let forked = call_tool(
        &client,
        addr,
        None,
        session,
        18,
        "fork_pane",
        json!({ "pane_id": pane_id, "no_wait": true }),
    )
    .await;
    let forked = tool_payload(&forked);
    let fork_id = forked["pane_id"].as_str().unwrap().to_string();
    assert_eq!(forked["ready"], false, "{forked}");
    let tags = call_tool(
        &client,
        addr,
        None,
        session,
        102,
        "list_tags",
        json!({ "pane_id": fork_id }),
    )
    .await;
    assert_eq!(tool_payload(&tags)["tags"], json!(["slopd-mcp"]));
    let untagged = call_tool(
        &client,
        addr,
        None,
        session,
        103,
        "remove_tag",
        json!({ "pane_id": fork_id, "tag": "slopd-mcp" }),
    )
    .await;
    assert_eq!(tool_payload(&untagged)["tag"], "slopd-mcp");

    let killed = call_tool(
        &client,
        addr,
        None,
        session,
        19,
        "kill_pane",
        json!({ "pane_id": fork_id }),
    )
    .await;
    assert_eq!(tool_payload(&killed)["pane_id"], fork_id);

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let grave_id = loop {
        let graveyard = call_tool(
            &client,
            addr,
            None,
            session,
            20,
            "list_dead_panes",
            json!({ "limit": 20 }),
        )
        .await;
        let graveyard = tool_payload(&graveyard);
        if let Some(entry) = graveyard["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["pane_id"] == fork_id)
        {
            assert!(entry.get("tmux_boot_id").is_none(), "{entry}");
            assert!(entry.get("tmux_session_id").is_none(), "{entry}");
            break entry["grave_id"].as_str().unwrap().to_string();
        }
        assert!(std::time::Instant::now() < deadline, "{graveyard}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let raw_graveyard = call_tool(
        &client,
        addr,
        None,
        session,
        23,
        "list_dead_panes",
        json!({ "limit": 20, "raw": true }),
    )
    .await;
    let raw_graveyard = tool_payload(&raw_graveyard);
    let raw_entry = raw_graveyard["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["grave_id"] == grave_id)
        .unwrap();
    assert!(raw_entry.get("tmux_boot_id").is_some(), "{raw_entry}");
    assert!(raw_entry.get("pane").is_some(), "{raw_entry}");

    let revived = call_tool(
        &client,
        addr,
        None,
        session,
        21,
        "revive_pane",
        json!({ "target": grave_id }),
    )
    .await;
    let revived = tool_payload(&revived);
    assert_eq!(revived["grave_id"], grave_id);
    let revived_id = revived["pane_id"].as_str().unwrap();
    let tags = call_tool(
        &client,
        addr,
        None,
        session,
        104,
        "list_tags",
        json!({ "pane_id": revived_id }),
    )
    .await;
    assert_eq!(tool_payload(&tags)["tags"], json!(["slopd-mcp"]));

    let restored = call_tool(
        &client,
        addr,
        None,
        session,
        22,
        "restore_backup",
        json!({}),
    )
    .await;
    assert!(tool_payload(&restored)["restored"].is_u64(), "{restored}");
}

#[tokio::test]
async fn ps_send_and_transcript_drive_a_mock_pane() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let run = env.slopctl_raw(&["run", "--ready-timeout", "20"]);
    assert!(run.status.success(), "slopctl run failed: {run:?}");
    let pane_id = String::from_utf8_lossy(&run.stdout).trim().to_string();

    let addr = start_mcp(env.socket_path(), Some("secret")).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, Some("secret")).await;
    let session = session.as_deref();

    let listed = rpc_json(
        &client,
        addr,
        Some("secret"),
        session,
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "list_panes", "arguments": {} }
        }),
    )
    .await;
    let payload = tool_payload(&listed);
    assert_eq!(payload["count"], 1, "{payload}");
    assert_eq!(
        payload["state_counts"],
        json!({ "busy": 0, "ready": 1, "awaiting_input": 0, "booting_up": 0 }),
        "{payload}"
    );
    let compact_pane = payload["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"] == pane_id)
        .unwrap();
    assert!(compact_pane.get("session_id").is_none(), "{compact_pane}");
    assert!(
        compact_pane.get("transcript_path").is_none(),
        "{compact_pane}"
    );
    assert!(
        payload["panes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pane| pane["pane_id"] == pane_id),
        "{payload}"
    );
    let raw_panes = call_tool(
        &client,
        addr,
        Some("secret"),
        session,
        20,
        "list_panes",
        json!({ "raw": true }),
    )
    .await;
    let raw_panes = tool_payload(&raw_panes);
    let raw_pane = raw_panes["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"] == pane_id)
        .unwrap();
    assert!(raw_pane.get("session_id").is_some(), "{raw_pane}");
    assert!(raw_pane.get("transcript_path").is_some(), "{raw_pane}");

    let sent = rpc_json(
        &client,
        addr,
        Some("secret"),
        session,
        json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "send_prompt",
                "arguments": {
                    "pane_id": pane_id,
                    "prompt": "MCP_CANARY"
                }
            }
        }),
    )
    .await;
    assert_eq!(tool_payload(&sent)["pane_ids"], json!([pane_id.clone()]));

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut transcript_payload = Value::Null;
    while std::time::Instant::now() < deadline {
        let transcript = rpc_json(
            &client,
            addr,
            Some("secret"),
            session,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "read_transcript",
                    "arguments": { "pane_id": pane_id, "limit": 50 }
                }
            }),
        )
        .await;
        transcript_payload = tool_payload(&transcript);
        if transcript_payload["records"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|record| record["text"].as_str())
            .any(|text| text.contains("MCP_CANARY"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        transcript_payload["records"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|record| record["text"].as_str())
            .any(|text| text.contains("MCP_CANARY")),
        "transcript missing canary: {transcript_payload}"
    );
    let raw_transcript = call_tool(
        &client,
        addr,
        Some("secret"),
        session,
        21,
        "read_transcript",
        json!({ "pane_id": pane_id, "limit": 50, "advanced": true, "raw": true }),
    )
    .await;
    let raw_transcript = tool_payload(&raw_transcript);
    assert!(
        raw_transcript["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record.get("payload").is_some()),
        "{raw_transcript}"
    );

    let replayed = call_tool(
        &client,
        addr,
        Some("secret"),
        session,
        5,
        "collect_events",
        json!({
            "advanced": true,
            "pane_id": pane_id,
            "replay": 1,
            "limit": 1,
            "timeout": 5
        }),
    )
    .await;
    let replayed = tool_payload(&replayed);
    assert_eq!(
        replayed["records"].as_array().unwrap().len(),
        1,
        "{replayed}"
    );
    assert_eq!(replayed["timed_out"], false, "{replayed}");

    let interrupted = rpc_json(
        &client,
        addr,
        Some("secret"),
        session,
        json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "interrupt_pane",
                "arguments": { "pane_id": pane_id }
            }
        }),
    )
    .await;
    assert_eq!(tool_payload(&interrupted)["pane_id"], pane_id);
}

#[tokio::test]
async fn create_pane_creates_idle_panes_and_rejects_prompts() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, None).await;
    let session = session.as_deref();

    let rejected = call_tool(
        &client,
        addr,
        None,
        session,
        70,
        "create_pane",
        json!({
            "backend": "claude",
            "prompt": "CACHED_RUN_CANARY",
            "ready_timeout": 20
        }),
    )
    .await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert!(
        rejected["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("use one ask_or_tell_agent call")),
        "{rejected}"
    );

    let created = call_tool(
        &client,
        addr,
        None,
        session,
        71,
        "create_pane",
        json!({ "backend": "claude", "ready_timeout": 20 }),
    )
    .await;
    let created = tool_payload(&created);
    let pane_id = created["pane_id"].as_str().unwrap().to_string();
    assert_eq!(created["ready"], true, "{created}");
    assert!(created.get("prompt_sent").is_none(), "{created}");

    let killed = call_tool(
        &client,
        addr,
        None,
        session,
        72,
        "kill_pane",
        json!({ "pane_id": pane_id }),
    )
    .await;
    assert_eq!(tool_payload(&killed)["pane_id"], pane_id);

    // Former short names are not hidden aliases: only listed tools are callable.
    let alias = call_tool(
        &client,
        addr,
        None,
        session,
        73,
        "run",
        json!({ "backend": "claude", "ready_timeout": 20 }),
    )
    .await;
    assert_eq!(alias["error"]["code"], -32602, "{alias}");
}

#[tokio::test]
async fn wait_assistant_alias_catches_a_codex_reply() {
    let Some((env, _daemon, _codex_home)) = spawn_codex_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, control_session) = initialize(&client, addr, None).await;
    let run = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        30,
        "create_pane",
        json!({ "account": "codex", "backend": "codex", "ready_timeout": 20 }),
    )
    .await;
    let pane_id = tool_payload(&run)["pane_id"].as_str().unwrap().to_string();

    let malformed = format!("percent{}", pane_id.trim_start_matches('%'));
    let invalid_calls = [
        (
            "fork_pane",
            json!({ "pane_id": malformed, "no_wait": true }),
        ),
        ("kill_pane", json!({ "pane_id": malformed })),
        ("close_agent", json!({ "pane_id": malformed })),
        (
            "ask_or_tell_agent",
            json!({ "pane_id": malformed, "prompt": "must not be sent" }),
        ),
        ("get_work_overview", json!({ "pane_id": malformed })),
        ("get_delivery_status", json!({ "pane_id": malformed })),
        (
            "send_prompt",
            json!({ "pane_id": malformed, "prompt": "must not be sent" }),
        ),
        ("interrupt_pane", json!({ "pane_id": malformed })),
        ("interrupt_agent", json!({ "pane_id": malformed })),
        (
            "collect_events",
            json!({ "advanced": true, "pane_id": malformed, "timeout": 1 }),
        ),
        (
            "wait_for_event",
            json!({ "advanced": true, "pane_id": malformed, "timeout": 1 }),
        ),
        ("read_transcript", json!({ "pane_id": malformed })),
        (
            "add_tag",
            json!({ "pane_id": malformed, "tag": "must-not-exist" }),
        ),
        (
            "remove_tag",
            json!({ "pane_id": malformed, "tag": "must-not-exist" }),
        ),
        ("list_tags", json!({ "pane_id": malformed })),
        (
            "create_pane",
            json!({ "parent_pane_id": malformed, "no_wait": true }),
        ),
    ];
    for (offset, (tool, arguments)) in invalid_calls.into_iter().enumerate() {
        let invalid = call_tool(
            &client,
            addr,
            None,
            control_session.as_deref(),
            100 + offset as u64,
            tool,
            arguments,
        )
        .await;
        assert_eq!(invalid["error"]["code"], -32602, "{tool}: {invalid}");
        assert_eq!(
            invalid["error"]["data"]["code"], "invalid_pane_id",
            "{tool}: {invalid}"
        );
        assert!(
            invalid["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains("followed by digits")),
            "{tool}: {invalid}"
        );
        assert_eq!(
            invalid["error"]["data"]["retry_with"]["tool"], "list_panes",
            "{tool}: {invalid}"
        );
        assert!(
            invalid["error"]["data"]["valid_panes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|valid| valid == &json!(pane_id)),
            "{tool}: {invalid}"
        );
    }

    let (_, wait_session) = initialize(&client, addr, None).await;
    let (_, send_session) = initialize(&client, addr, None).await;
    let wait = call_tool(
        &client,
        addr,
        None,
        wait_session.as_deref(),
        32,
        "wait_for_event",
        json!({
            "advanced": true,
            "pane_id": pane_id.clone(),
            "transcripts": ["assistant"],
            "timeout": 10
        }),
    );
    let send = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        call_tool(
            &client,
            addr,
            None,
            send_session.as_deref(),
            33,
            "send_prompt",
            json!({ "pane_id": pane_id.clone(), "prompt": "MCP_WAIT_CANARY" }),
        )
        .await
    };
    let (waited, sent) = tokio::join!(wait, send);
    assert_eq!(tool_payload(&sent)["pane_ids"], json!([pane_id.clone()]));
    let waited = tool_payload(&waited);
    assert_eq!(waited["record"]["event_type"], "agentMessage", "{waited}");
    assert!(
        waited["record"]["payload"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("MCP_WAIT_CANARY")),
        "{waited}"
    );
}

#[tokio::test]
async fn codex_delivery_is_independent_of_retries_and_terminal_failures() {
    let Some((env, _daemon, _codex_home)) = spawn_codex_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, control_session) = initialize(&client, addr, None).await;
    let recovered = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        176,
        "ask_or_tell_agent",
        json!({
            "account": "codex",
            "backend": "codex",
            "prompt": "FAIL_USAGE_LIMIT_ONCE",
            "new_agent": true
        }),
    )
    .await;
    let recovered = wait_for_delivery(
        &client,
        addr,
        None,
        control_session.as_deref(),
        "/mcp/slopctl",
        tool_payload(&recovered)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(recovered["status"], "delivered", "{recovered}");
    wait_for_assistant_text(
        &client,
        addr,
        control_session.as_deref(),
        "/mcp/slopctl",
        recovered["pane_id"].as_str().unwrap(),
        "mock response: continue",
    )
    .await;

    let terminal = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        177,
        "ask_or_tell_agent",
        json!({
            "account": "codex",
            "backend": "codex",
            "prompt": "FAIL_AUTHENTICATION",
            "new_agent": true
        }),
    )
    .await;
    let terminal = wait_for_delivery(
        &client,
        addr,
        None,
        control_session.as_deref(),
        "/mcp/slopctl",
        tool_payload(&terminal)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(terminal["status"], "delivered", "{terminal}");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let page = call_tool(
            &client,
            addr,
            None,
            control_session.as_deref(),
            178,
            "get_work_overview",
            json!({"pane_id":terminal["pane_id"]}),
        )
        .await;
        if tool_payload(&page)["panes"][0]["turn_failure"]["error_code"] == "authentication_error" {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{page}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        wait_for_delivery(
            &client,
            addr,
            None,
            control_session.as_deref(),
            "/mcp/slopctl",
            terminal["request_id"].as_str().unwrap()
        )
        .await,
        terminal
    );
}

#[tokio::test]
async fn implicit_mutations_create_owned_panes_instead_of_using_untagged_matches() {
    let Some((env, _daemon, _codex_home)) = spawn_codex_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, None).await;

    let created = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        73,
        "create_pane",
        json!({ "account": "codex", "backend": "codex", "ready_timeout": 20 }),
    )
    .await;
    let unowned = tool_payload(&created)["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let removed = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        74,
        "remove_tag",
        json!({ "pane_id": unowned, "tag": "slopd-mcp" }),
    )
    .await;
    assert_eq!(tool_payload(&removed)["pane_id"], unowned);

    let (_, simple_session) = initialize_at(&client, addr, None, "/mcp").await;
    let explicitly_messaged = call_tool_at(
        &client,
        addr,
        None,
        simple_session.as_deref(),
        "/mcp",
        74,
        "message_existing_agent",
        json!({
            "pane_id": unowned,
            "prompt": "EXPLICIT_UNOWNED_CANARY"
        }),
    )
    .await;
    let explicitly_messaged = wait_for_delivery(
        &client,
        addr,
        None,
        simple_session.as_deref(),
        "/mcp",
        tool_payload(&explicitly_messaged)["request_id"]
            .as_str()
            .unwrap(),
    )
    .await;
    assert_eq!(explicitly_messaged["pane_id"], unowned);
    assert_eq!(explicitly_messaged["status"], "delivered");
    wait_for_assistant_text(
        &client,
        addr,
        simple_session.as_deref(),
        "/mcp",
        explicitly_messaged["pane_id"].as_str().unwrap(),
        "mock response: EXPLICIT_UNOWNED_CANARY",
    )
    .await;

    let asked = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        75,
        "ask_or_tell_agent",
        json!({
            "account": "codex",
            "backend": "codex",
            "prompt": "IMPLICIT_OWNERSHIP_CANARY"
        }),
    )
    .await;
    let asked = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp/slopctl",
        tool_payload(&asked)["request_id"].as_str().unwrap(),
    )
    .await;
    let owned = asked["pane_id"].as_str().unwrap().to_string();
    assert_ne!(owned, unowned);
    assert_eq!(asked["status"], "delivered");
    wait_for_assistant_text(
        &client,
        addr,
        session.as_deref(),
        "/mcp/slopctl",
        asked["pane_id"].as_str().unwrap(),
        "mock response: IMPLICIT_OWNERSHIP_CANARY",
    )
    .await;

    let tags = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        76,
        "list_tags",
        json!({ "pane_id": owned }),
    )
    .await;
    assert_eq!(tool_payload(&tags)["tags"], json!(["slopd-mcp"]));

    let sent = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        77,
        "send_prompt",
        json!({
            "account": "codex",
            "backend": "codex",
            "prompt": "FILTERED_OWNERSHIP_CANARY"
        }),
    )
    .await;
    assert_eq!(tool_payload(&sent)["pane_ids"], json!([owned]));

    for (id, pane_id) in [(78, owned), (79, unowned)] {
        let killed = call_tool(
            &client,
            addr,
            None,
            session.as_deref(),
            id,
            "kill_pane",
            json!({ "pane_id": pane_id }),
        )
        .await;
        assert_eq!(tool_payload(&killed)["pane_id"], pane_id);
    }
}

#[tokio::test]
async fn failed_agent_start_is_current_deduplicated_and_not_silently_replaced() {
    let Some((env, _daemon, _codex_home)) = spawn_failing_codex_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, None).await;
    let first_arguments = json!({
        "account": "broken",
        "backend": "codex",
        "prompt": "START_FAILURE_CANARY",
        "new_agent": true
    });

    let first = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        200,
        "ask_or_tell_agent",
        first_arguments.clone(),
    )
    .await;
    let first = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp/slopctl",
        tool_payload(&first)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(first["status"], "failed", "{first}");
    assert_eq!(first["finished"], true, "{first}");
    assert!(first.get("request_reused").is_none(), "{first}");
    assert!(
        first["error"]
            .as_str()
            .is_some_and(|error| error.contains("died before ready")),
        "{first}"
    );
    let first_request = first["request_id"].as_str().unwrap().to_string();
    let first_pane = first["pane_id"].as_str().unwrap().to_string();

    let duplicate = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        201,
        "ask_or_tell_agent",
        first_arguments,
    )
    .await;
    let duplicate = tool_payload(&duplicate);
    assert_eq!(duplicate["request_id"], first_request, "{duplicate}");
    assert_eq!(duplicate["pane_id"], first_pane, "{duplicate}");
    assert_eq!(duplicate["request_reused"], true, "{duplicate}");

    let follow_up = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        202,
        "ask_or_tell_agent",
        json!({
            "account": "broken",
            "backend": "codex",
            "prompt": "FOLLOW_UP_CANARY"
        }),
    )
    .await;
    let follow_up = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp/slopctl",
        tool_payload(&follow_up)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(follow_up["status"], "failed", "{follow_up}");
    assert_eq!(follow_up["pane_id"], first_pane, "{follow_up}");
    assert_ne!(follow_up["request_id"], first_request, "{follow_up}");
    assert!(
        follow_up["error"]
            .as_str()
            .is_some_and(|error| error.contains("no new pane was created")),
        "{follow_up}"
    );

    let latest = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        203,
        "get_delivery_status",
        json!({}),
    )
    .await;
    let latest = tool_payload(&latest);
    assert_eq!(latest["request_id"], follow_up["request_id"], "{latest}");
    assert_eq!(latest["pane_id"], first_pane, "{latest}");

    let dead = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        204,
        "list_dead_panes",
        json!({}),
    )
    .await;
    let dead = tool_payload(&dead);
    assert_eq!(dead["count"], 1, "{dead}");
    assert_eq!(dead["entries"][0]["pane_id"], first_pane, "{dead}");
}

#[tokio::test]
async fn transcript_history_is_independent_of_delivery_and_steering() {
    let Some((env, _daemon, _codex_home)) = spawn_codex_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (initialized, control_session) = initialize(&client, addr, None).await;
    assert!(
        initialized["result"]["instructions"]
            .as_str()
            .is_some_and(|text| text.contains("get_delivery_status")),
        "{initialized}"
    );
    let listed = rpc_json(
        &client,
        addr,
        None,
        control_session.as_deref(),
        json!({ "jsonrpc": "2.0", "id": 80, "method": "tools/list" }),
    )
    .await;
    let names = tool_names(&listed);
    assert!(names.iter().any(|name| name == "ask_or_tell_agent"));
    assert!(names.iter().any(|name| name == "get_delivery_status"));
    for removed in ["get_agent_result", "read_agent_reply", "wait_for_reply"] {
        assert!(!names.iter().any(|name| name == removed));
    }
    assert!(!names.iter().any(|name| name == "collect_events"));
    assert!(!names.iter().any(|name| name == "wait_for_event"));
    let transcript_tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "read_transcript")
        .unwrap();
    assert_eq!(
        transcript_tool["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        [
            "advanced", "before", "limit", "pane_id", "raw", "role", "scope"
        ]
    );
    let ask_tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "ask_or_tell_agent")
        .unwrap();
    assert_eq!(ask_tool["inputSchema"]["required"], json!(["prompt"]));
    assert!(
        ask_tool["inputSchema"]["properties"]
            .get("backend")
            .is_some()
    );
    assert_eq!(
        ask_tool["inputSchema"]["properties"]["new_agent"]["default"],
        false
    );
    let create_tool = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "create_pane")
        .unwrap();
    assert!(
        create_tool["inputSchema"]["properties"]
            .get("prompt")
            .is_none()
    );

    let hidden = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        81,
        "collect_events",
        json!({ "timeout": 1 }),
    )
    .await;
    assert_eq!(hidden["error"]["code"], -32602, "{hidden}");
    assert!(
        hidden["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("advanced=true")),
        "{hidden}"
    );

    let run = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        82,
        "create_pane",
        json!({ "account": "codex", "backend": "codex", "ready_timeout": 20 }),
    )
    .await;
    let pane_id = tool_payload(&run)["pane_id"].as_str().unwrap().to_string();
    let sent = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        84,
        "send_prompt",
        json!({"pane_id":pane_id, "prompt":"FOREIGN_HELPER_CANARY"}),
    )
    .await;
    assert_eq!(tool_payload(&sent)["pane_ids"], json!([pane_id]));
    wait_for_assistant_text(
        &client,
        addr,
        control_session.as_deref(),
        "/mcp/slopctl",
        &pane_id,
        "main session finished",
    )
    .await;

    let asked = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        89,
        "ask_or_tell_agent",
        json!({
            "backend": "codex",
            "prompt": "MAILBOX_SYNC_CANARY"
        }),
    )
    .await;
    let asked = wait_for_delivery(
        &client,
        addr,
        None,
        control_session.as_deref(),
        "/mcp/slopctl",
        tool_payload(&asked)["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(asked["pane_id"], pane_id);
    assert_eq!(asked["status"], "delivered");
    wait_for_assistant_text(
        &client,
        addr,
        control_session.as_deref(),
        "/mcp/slopctl",
        asked["pane_id"].as_str().unwrap(),
        "mock response: MAILBOX_SYNC_CANARY",
    )
    .await;

    let transcript = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        85,
        "read_transcript",
        json!({ "pane_id": pane_id.clone(), "limit": 20 }),
    )
    .await;
    let transcript = tool_payload(&transcript);
    let records = transcript["records"].as_array().unwrap();
    assert!(records.iter().all(|record| {
        record.as_object().is_some_and(|record| {
            record.contains_key("cursor")
                && record.contains_key("role")
                && record.contains_key("text")
        })
    }));
    assert!(
        records
            .iter()
            .any(|record| record["text"] == "FOREIGN_HELPER_CANARY")
    );
    assert!(
        records
            .iter()
            .any(|record| record["text"] == "main session finished")
    );
    assert!(records.iter().any(|record| record["text"]
        == "I am still working after the helper runs."
        && record["progress"] == true));

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let overview = loop {
        let overview = call_tool(
            &client,
            addr,
            None,
            control_session.as_deref(),
            96,
            "get_work_overview",
            json!({ "pane_id": pane_id.clone() }),
        )
        .await;
        let overview = tool_payload(&overview);
        if overview["state_counts"]["ready"] == 1 {
            break overview;
        }
        assert!(std::time::Instant::now() < deadline, "{overview}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(overview["count"], 1, "{overview}");
    assert_eq!(overview["state_counts"]["ready"], 1, "{overview}");
    assert_eq!(overview["panes"][0]["backend"], "codex", "{overview}");
    assert_eq!(
        overview["panes"][0]["last_request_excerpt"], "MAILBOX_SYNC_CANARY",
        "{overview}"
    );
    assert_eq!(
        overview["panes"][0]["latest_reply_excerpt"], "mock response: MAILBOX_SYNC_CANARY",
        "{overview}"
    );
    assert_eq!(overview["panes"][0]["state"], "ready", "{overview}");

    let advanced = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        86,
        "read_transcript",
        json!({ "pane_id": pane_id.clone(), "advanced": true, "limit": 20 }),
    )
    .await;
    let advanced = tool_payload(&advanced);
    assert!(
        advanced["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record.get("payload").is_some()),
        "{advanced}"
    );

    let raw = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        87,
        "read_transcript",
        json!({ "pane_id": pane_id.clone(), "raw": true }),
    )
    .await;
    assert_eq!(raw["error"]["code"], -32602, "{raw}");
    assert!(
        raw["error"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("advanced=true")),
        "{raw}"
    );

    let pending = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        90,
        "ask_or_tell_agent",
        json!({
            "pane_id": pane_id.clone(),
            "prompt": "::mock active"
        }),
    )
    .await;
    let pending = tool_payload(&pending);
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["finished"], false);
    assert!(pending.get("reply").is_none(), "{pending}");
    let pending_id = pending["request_id"].as_str().unwrap().to_string();

    let (_, fresh_session) = initialize(&client, addr, None).await;
    let receipt = wait_for_delivery(
        &client,
        addr,
        None,
        fresh_session.as_deref(),
        "/mcp/slopctl",
        &pending_id,
    )
    .await;
    assert_eq!(receipt["status"], "delivered");
    let mailbox = call_tool(
        &client,
        addr,
        None,
        fresh_session.as_deref(),
        91,
        "get_delivery_status",
        json!({}),
    )
    .await;
    let mailbox = tool_payload(&mailbox);
    assert_eq!(mailbox["request_id"], pending_id);
    assert_eq!(mailbox, receipt);

    let steered = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        92,
        "send_prompt",
        json!({ "pane_id": pane_id.clone(), "prompt": "MAILBOX_ASYNC_FINISH" }),
    )
    .await;
    assert_eq!(tool_payload(&steered)["pane_ids"], json!([pane_id]));

    let completed = wait_for_delivery(
        &client,
        addr,
        None,
        fresh_session.as_deref(),
        "/mcp/slopctl",
        &pending_id,
    )
    .await;
    assert_eq!(completed["request_id"], pending_id);
    assert_eq!(completed["status"], "delivered");
    assert_eq!(completed["finished"], true);
    assert_eq!(completed, receipt);
    wait_for_assistant_text(
        &client,
        addr,
        fresh_session.as_deref(),
        "/mcp/slopctl",
        &pane_id,
        "steered: MAILBOX_ASYNC_FINISH",
    )
    .await;
    assert!(completed.get("error").is_none(), "{completed}");

    let killed = call_tool(
        &client,
        addr,
        None,
        control_session.as_deref(),
        88,
        "kill_pane",
        json!({ "pane_id": pane_id }),
    )
    .await;
    assert_eq!(tool_payload(&killed)["pane_id"], pane_id);
}

#[tokio::test]
async fn oauth_discovery_and_code_flow_issue_a_usable_bearer() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let public_url = "https://mcp.example";
    let addr =
        start_mcp_with_public_url(env.socket_path(), Some("secret"), Some(public_url.into())).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let metadata: Value = client
        .get(format!(
            "http://{addr}/.well-known/oauth-protected-resource"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(metadata["resource"], format!("{public_url}/mcp"));
    assert!(
        metadata["authorization_servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|server| server == &json!(public_url))
    );

    let as_meta: Value = client
        .get(format!(
            "http://{addr}/.well-known/oauth-authorization-server"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        as_meta["authorization_endpoint"],
        format!("{public_url}/oauth/authorize")
    );
    assert_eq!(
        as_meta["authorization_response_iss_parameter_supported"],
        true
    );

    let registered: Value = client
        .post(format!("http://{addr}/oauth/register"))
        .json(&json!({
            "redirect_uris": ["http://127.0.0.1:9/cb"],
            "token_endpoint_auth_method": "none"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let client_id = registered["client_id"].as_str().unwrap();

    let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
    let resource = format!("{public_url}/mcp");
    let authorize = client
        .post(format!("http://{addr}/oauth/authorize"))
        .form(&[
            ("password", "secret"),
            ("response_type", "code"),
            ("client_id", client_id),
            ("redirect_uri", "http://127.0.0.1:9/cb"),
            ("state", "xyz"),
            ("code_challenge", challenge),
            ("code_challenge_method", "S256"),
            ("resource", &resource),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(authorize.status(), reqwest::StatusCode::SEE_OTHER);
    let location = authorize
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(location.starts_with("http://127.0.0.1:9/cb?"), "{location}");
    assert!(
        location.contains("iss=https%3A%2F%2Fmcp.example"),
        "{location}"
    );
    let code = location
        .split(['?', '&'])
        .find_map(|part| part.strip_prefix("code="))
        .expect("code");

    let token: Value = client
        .post(format!("http://{addr}/oauth/token"))
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", "http://127.0.0.1:9/cb"),
            ("client_id", client_id),
            ("code_verifier", verifier),
            ("resource", &resource),
        ])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(token.get("expires_in").is_none(), "{token}");
    let access = token["access_token"].as_str().unwrap();

    let (initialized, session) = initialize(&http_client(), addr, Some(access)).await;
    assert_eq!(initialized["result"]["serverInfo"]["name"], "slopd-mcp");

    let saved = call_tool(
        &client,
        addr,
        Some(access),
        session.as_deref(),
        2,
        "save_memory",
        json!({"key":"oauth-owner", "content":"Shared owner memory"}),
    )
    .await;
    assert_eq!(tool_payload(&saved)["created"], true);
    let (_, static_session) = initialize(&client, addr, Some("secret")).await;
    let recalled = call_tool(
        &client,
        addr,
        Some("secret"),
        static_session.as_deref(),
        2,
        "get_memory",
        json!({"key":"oauth-owner"}),
    )
    .await;
    assert_eq!(
        tool_payload(&recalled)["memory"],
        tool_payload(&saved)["memory"]
    );

    let restarted =
        start_mcp_with_public_url(env.socket_path(), Some("secret"), Some(public_url.into())).await;
    let (initialized, _) = initialize(&http_client(), restarted, Some(access)).await;
    assert_eq!(initialized["result"]["serverInfo"]["name"], "slopd-mcp");
}
