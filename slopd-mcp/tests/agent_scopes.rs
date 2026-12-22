use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Child;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use libsloptest::{TestEnv, build_bin, cargo_bin, kill_slopd};
use serde_json::{Value, json};
use slopd_mcp::{ServeConfig, default_allowed_hosts};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

struct Daemon(Option<Child>);

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            kill_slopd(child);
        }
    }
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

async fn start_mcp(socket: PathBuf) -> (SocketAddr, JoinHandle<()>) {
    slopd_mcp::set_test_run_settle_ms(50);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mcp");
    let addr = listener.local_addr().expect("local addr");
    let config = ServeConfig {
        memory_state: socket.with_extension(format!("mcp-memory-{}.jsonl", addr.port())),
        request_state: socket.with_extension(format!("mcp-requests-{}.json", addr.port())),
        oauth_state: socket.with_extension(format!("mcp-oauth-{}.jsonl", addr.port())),
        socket,
        token: None,
        allowed_hosts: default_allowed_hosts(addr),
        path: "/mcp".into(),
        public_url: None,
        tag_limits: Default::default(),
    };
    let router = slopd_mcp::router(config).expect("build mcp router");
    let handle = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (addr, handle)
}

async fn close_session(client: &reqwest::Client, addr: SocketAddr, session: &str) {
    let _ = client
        .delete(format!("http://{addr}/mcp"))
        .header("Mcp-Session-Id", session)
        .send()
        .await;
}

async fn rpc_raw(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: Option<&str>,
    protocol: Option<&str>,
    body: Value,
    path: &str,
) -> reqwest::Response {
    let mut request = client
        .post(format!("http://{addr}{path}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&body);
    if let Some(session) = session {
        request = request.header("Mcp-Session-Id", session);
    }
    if let Some(proto) = protocol {
        request = request.header("MCP-Protocol-Version", proto);
        if let Some(method) = body.get("method").and_then(Value::as_str) {
            request = request.header("MCP-Method", method);
        }
        if let Some(name) = body
            .pointer("/params/name")
            .or_else(|| body.pointer("/params/uri"))
            .and_then(Value::as_str)
        {
            request = request.header("MCP-Name", name);
        }
    }
    request.send().await.expect("mcp request")
}

fn extract_rpc_message(buf: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(buf).ok()?;
    if text.trim_start().starts_with('{') {
        return serde_json::from_str(text.trim())
            .ok()
            .filter(|v: &Value| v.get("result").is_some() || v.get("error").is_some());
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
    panic!("mcp stream ended without JSON-RPC result");
}

async fn initialize(client: &reqwest::Client, addr: SocketAddr) -> String {
    let response = rpc_raw(
        client,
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
                "clientInfo": { "name": "test-scope-client", "version": "0" }
            }
        }),
        "/mcp",
    )
    .await;
    let session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .expect("stateful session id")
        .to_string();
    let _ = read_rpc_message(response).await;
    let _ = rpc_raw(
        client,
        addr,
        Some(&session),
        None,
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        "/mcp",
    )
    .await;
    session
}

async fn call_tool(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: Option<&str>,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value {
    call_tool_at(client, addr, session, id, name, arguments, "/mcp").await
}

async fn call_tool_at(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: Option<&str>,
    id: u64,
    name: &str,
    arguments: Value,
    path: &str,
) -> Value {
    let proto = session.is_none().then_some("2026-07-28");
    let mut params = json!({ "name": name, "arguments": arguments });
    if session.is_none() {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        });
    }
    read_rpc_message(
        rpc_raw(
            client,
            addr,
            session,
            proto,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": params
            }),
            path,
        )
        .await,
    )
    .await
}

async fn read_resource(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: Option<&str>,
    id: u64,
    uri: &str,
) -> Value {
    let proto = session.is_none().then_some("2026-07-28");
    let mut params = json!({ "uri": uri });
    if session.is_none() {
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {}
        });
    }
    let resp = read_rpc_message(
        rpc_raw(
            client,
            addr,
            session,
            proto,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "resources/read",
                "params": params
            }),
            "/mcp",
        )
        .await,
    )
    .await;
    let text = resp["result"]["contents"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("missing resource text for {uri}: {resp}"));
    serde_json::from_str(text).expect("resource json")
}

fn payload(response: &Value) -> Value {
    let structured = response["result"]["structuredContent"].clone();
    assert!(
        !structured.is_null(),
        "missing structuredContent: {response}"
    );
    structured
}

async fn wait_for_request(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: Option<&str>,
    request_id: &str,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(25);
    let mut id = 5000u64;
    loop {
        let res = call_tool(
            client,
            addr,
            session,
            id,
            "get_delivery_status",
            json!({ "request_id": request_id }),
        )
        .await;
        id += 1;
        let body = payload(&res);
        if body["finished"] == true {
            return body;
        }
        assert!(Instant::now() < deadline, "request did not finish: {body}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn pane_ids_in_overview(ov: &Value) -> Vec<String> {
    ov["panes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["pane_id"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn scopes_isolate_callers_filter_tools_and_resources_and_survive_restart() {
    let Some((env, _daemon, _cfg)) = spawn_env() else {
        return;
    };
    let (addr, server_handle) = start_mcp(env.socket_path()).await;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(90))
        .build()
        .unwrap();

    // Two independent stateful sessions + one unscoped session.
    let session_work = initialize(&client, addr).await;
    let session_pets = initialize(&client, addr).await;
    let session_all = initialize(&client, addr).await;

    // 1. Scope session_work -> "work" and session_pets -> "pets" (even before any panes exist!).
    let sw = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            12,
            "set_scope",
            json!({ "scope": "work" }),
        )
        .await,
    );
    assert_eq!(sw["scope"], "work");
    assert_eq!(sw["live_count"], 0);
    assert_eq!(sw["persisted_in_session"], true);
    assert_eq!(sw["stateless_client"], false);

    let sp = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            13,
            "set_scope",
            json!({ "scope": "pets" }),
        )
        .await,
    );
    assert_eq!(sp["scope"], "pets");
    assert_eq!(sp["persisted_in_session"], true);

    // 3. Stateless caller (MCP 2026-07-28, no Mcp-Session-Id) calls set_scope -> gets explicit_arg mode.
    let stateless_set = payload(
        &call_tool(
            &client,
            addr,
            None,
            14,
            "set_scope",
            json!({ "scope": "work" }),
        )
        .await,
    );
    assert_eq!(stateless_set["scope"], "work");
    assert_eq!(stateless_set["persisted_in_session"], false);
    assert_eq!(stateless_set["stateless_client"], true);
    assert_eq!(stateless_set["mode"], "explicit_arg");
    assert_eq!(
        stateless_set["events_resource_uri"],
        "slopd://scopes/work/events"
    );

    // 4. Start agents:
    //    - pane_work tagged directly with "scope-work" from unscoped session
    //    - pane_pets via start_new_agent inside session_pets (auto-tagged "scope-pets"!)
    //    - pane_shared via unscoped session (no scope tags initially)
    let req_work = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_all),
            20,
            "start_new_agent",
            json!({ "tags": ["scope-work"], "prompt": "work task", "parallel": true }),
        )
        .await,
    );
    let done_work = wait_for_request(
        &client,
        addr,
        Some(&session_all),
        req_work["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(done_work["status"], "delivered", "{done_work}");
    let pane_work = done_work["pane_id"].as_str().unwrap().to_string();

    let req_pets = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            21,
            "start_new_agent",
            json!({ "prompt": "pet task", "parallel": true }),
        )
        .await,
    );
    let req_pets_id = req_pets["request_id"].as_str().unwrap().to_string();
    let done_pets = wait_for_request(&client, addr, Some(&session_pets), &req_pets_id).await;
    assert_eq!(done_pets["status"], "delivered", "{done_pets}");
    let pane_pets = done_pets["pane_id"].as_str().unwrap().to_string();

    let req_shared = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_all),
            22,
            "start_new_agent",
            json!({ "prompt": "shared task", "parallel": true }),
        )
        .await,
    );
    let done_shared = wait_for_request(
        &client,
        addr,
        Some(&session_all),
        req_shared["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(done_shared["status"], "delivered", "{done_shared}");
    let pane_shared = done_shared["pane_id"].as_str().unwrap().to_string();

    // 5. Verify list_scopes counts and unscoped_agents.
    let listed = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            23,
            "list_scopes",
            json!({}),
        )
        .await,
    );
    assert_eq!(listed["current_scope"], "work");
    assert_eq!(listed["count"], 2);
    assert_eq!(listed["unscoped_count"], 1);
    assert_eq!(listed["unscoped_agents"][0]["pane_id"], pane_shared);

    // 6. Multi-scope membership: add pane_shared to BOTH "work" and "pets", then remove from "pets".
    call_tool(
        &client,
        addr,
        Some(&session_all),
        24,
        "add_to_scope",
        json!({ "scope": "work", "pane_id": pane_shared }),
    )
    .await;
    call_tool(
        &client,
        addr,
        Some(&session_all),
        25,
        "add_to_scope",
        json!({ "scope": "pets", "pane_id": pane_shared }),
    )
    .await;
    let ov_work = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            26,
            "get_work_overview",
            json!({}),
        )
        .await,
    );
    let ov_pets = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            27,
            "get_work_overview",
            json!({}),
        )
        .await,
    );
    assert_eq!(ov_work["scope"], "work");
    assert_eq!(ov_pets["scope"], "pets");
    let work_ids = pane_ids_in_overview(&ov_work);
    let pets_ids = pane_ids_in_overview(&ov_pets);
    assert!(
        work_ids.contains(&pane_work) && work_ids.contains(&pane_shared),
        "{work_ids:?}"
    );
    assert!(!work_ids.contains(&pane_pets), "{work_ids:?}");
    assert!(
        pets_ids.contains(&pane_pets) && pets_ids.contains(&pane_shared),
        "{pets_ids:?}"
    );
    assert!(!pets_ids.contains(&pane_work), "{pets_ids:?}");

    // Remove pane_shared from "pets"; stays in "work".
    call_tool(
        &client,
        addr,
        Some(&session_all),
        28,
        "remove_from_scope",
        json!({ "scope": "pets", "pane_id": pane_shared }),
    )
    .await;
    let ov_pets_after = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            29,
            "get_work_overview",
            json!({}),
        )
        .await,
    );
    assert_eq!(
        pane_ids_in_overview(&ov_pets_after),
        vec![pane_pets.clone()]
    );

    // Stateless callers using explicit `scope` arg get isolated views on the same server.
    let stateless_work_ov = payload(
        &call_tool(
            &client,
            addr,
            None,
            30,
            "get_work_overview",
            json!({ "scope": "work" }),
        )
        .await,
    );
    let stateless_pets_ov = payload(
        &call_tool(
            &client,
            addr,
            None,
            31,
            "get_work_overview",
            json!({ "scope": "pets" }),
        )
        .await,
    );
    let stateless_all_ov =
        payload(&call_tool(&client, addr, None, 32, "get_work_overview", json!({})).await);
    assert_eq!(
        pane_ids_in_overview(&stateless_pets_ov),
        vec![pane_pets.clone()]
    );
    assert!(!pane_ids_in_overview(&stateless_work_ov).contains(&pane_pets));
    assert_eq!(pane_ids_in_overview(&stateless_all_ov).len(), 3);

    // The latest result defaults to the caller's scope.
    let latest_pets = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            33,
            "get_delivery_status",
            json!({}),
        )
        .await,
    );
    assert_eq!(latest_pets["pane_id"], pane_pets);

    // 8. Default target of message_existing_agent respects scope.
    let msg_pets_default = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            34,
            "message_existing_agent",
            json!({ "prompt": "default pets follow-up" }),
        )
        .await,
    );
    let done_pets_msg = wait_for_request(
        &client,
        addr,
        Some(&session_pets),
        msg_pets_default["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(done_pets_msg["pane_id"], pane_pets);

    // 9. Scoped tools reject panes outside the selected scope.
    for (id, tool_name, args) in [
        (
            40,
            "message_existing_agent",
            json!({ "pane_id": pane_pets, "prompt": "should be blocked" }),
        ),
        (43, "read_transcript", json!({"pane_id": pane_pets})),
        (41, "interrupt_agent", json!({ "pane_id": pane_pets })),
        (42, "close_agent", json!({ "pane_id": pane_pets })),
        (
            44,
            "fork_agent",
            json!({ "pane_id": pane_pets, "prompt": "blocked fork" }),
        ),
        (
            45,
            "configure_notifications",
            json!({ "pane_ids": [pane_pets] }),
        ),
    ] {
        let err_resp = call_tool(&client, addr, Some(&session_work), id, tool_name, args).await;
        let err_str = err_resp.to_string();
        assert!(
            err_resp.get("error").is_some() && err_str.contains("out_of_scope"),
            "expected out_of_scope error for {tool_name}: {err_resp}"
        );
    }

    // Explicit unscoped call (scope="*") from a scoped session still works!
    let unscoped_msg = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            46,
            "message_existing_agent",
            json!({ "pane_id": pane_pets, "prompt": "explicit unscoped ping", "scope": "*" }),
        )
        .await,
    );
    let done_unscoped = wait_for_request(
        &client,
        addr,
        Some(&session_work),
        unscoped_msg["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(done_unscoped["status"], "delivered", "{done_unscoped}");
    assert_eq!(done_unscoped["pane_id"], pane_pets);

    // 10. Scoped notification watch and event resources filter by scope.
    let watch_work = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            50,
            "configure_notifications",
            json!({ "all_agents": true, "events": ["completed"] }),
        )
        .await,
    );
    assert_eq!(watch_work["configuration"]["scope"], "work");
    let watch_uri = watch_work["resource_uri"].as_str().unwrap().to_string();

    // Trigger one completion in pets and one in work.
    let p_trig = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            51,
            "message_existing_agent",
            json!({ "pane_id": pane_pets, "prompt": "pet event" }),
        )
        .await,
    );
    wait_for_request(
        &client,
        addr,
        Some(&session_pets),
        p_trig["request_id"].as_str().unwrap(),
    )
    .await;
    let w_trig = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            52,
            "message_existing_agent",
            json!({ "pane_id": pane_work, "prompt": "work event" }),
        )
        .await,
    );
    wait_for_request(
        &client,
        addr,
        Some(&session_work),
        w_trig["request_id"].as_str().unwrap(),
    )
    .await;

    // Wait briefly for Stop hook enrichment.
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snap = read_resource(&client, addr, Some(&session_work), 53, &watch_uri).await;
        if !snap["events"].as_array().unwrap().is_empty() || Instant::now() >= deadline {
            let events = snap["events"].as_array().unwrap();
            assert!(!events.is_empty(), "expected work event in watch: {snap}");
            assert!(
                events.iter().all(|e| e["pane_id"] != pane_pets),
                "work watch must not include pets pane: {snap}"
            );
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Scoped event resources slopd://scopes/pets/events and session-scoped slopd://events/agents.
    let pets_feed = read_resource(&client, addr, None, 54, "slopd://scopes/pets/events").await;
    assert_eq!(pets_feed["scope"], "pets");
    assert!(
        pets_feed["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["pane_id"] == pane_pets),
        "pets feed leaked non-pet event: {pets_feed}"
    );
    let session_work_feed = read_resource(
        &client,
        addr,
        Some(&session_work),
        55,
        "slopd://events/agents",
    )
    .await;
    assert_eq!(session_work_feed["scope"], "work");
    assert!(
        session_work_feed["events"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["pane_id"] != pane_pets),
        "session_work slopd://events/agents leaked pet event: {session_work_feed}"
    );

    // 11. fork_agent while scoped to "pets" auto-joins "pets" (with its own session_id),
    //     and closing that fork makes it visible in list_closed_agents(pets) and hidden in work.
    let fork_req = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            58,
            "fork_agent",
            json!({ "pane_id": pane_pets, "prompt": "forked pet task" }),
        )
        .await,
    );
    let done_fork = wait_for_request(
        &client,
        addr,
        Some(&session_pets),
        fork_req["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(done_fork["status"], "delivered", "{done_fork}");
    let pane_pets_fork = done_fork["pane_id"].as_str().unwrap().to_string();
    assert_ne!(pane_pets_fork, pane_pets);

    let ov_pets_with_fork = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            59,
            "get_work_overview",
            json!({}),
        )
        .await,
    );
    assert!(
        pane_ids_in_overview(&ov_pets_with_fork).contains(&pane_pets_fork),
        "forked pane must auto-join pets: {ov_pets_with_fork}"
    );

    let closed = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_pets),
            60,
            "close_agent",
            json!({ "pane_id": pane_pets_fork }),
        )
        .await,
    );
    assert_eq!(closed["closed"], true);

    let closed_deadline = Instant::now() + Duration::from_secs(5);
    let mut poll_id = 610u64;
    let closed_pets = loop {
        let res = payload(
            &call_tool(
                &client,
                addr,
                Some(&session_pets),
                poll_id,
                "list_closed_agents",
                json!({}),
            )
            .await,
        );
        poll_id += 1;
        if res["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["pane_id"] == pane_pets_fork)
        {
            break res;
        }
        assert!(Instant::now() < closed_deadline, "{res}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let closed_work = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            62,
            "list_closed_agents",
            json!({}),
        )
        .await,
    );
    assert!(
        closed_pets["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["pane_id"] == pane_pets_fork),
        "{closed_pets}"
    );
    assert!(
        !closed_work["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["pane_id"] == pane_pets_fork),
        "{closed_work}"
    );

    // The daemon must receive the scope filter for select=all, not just the preflight list.
    let sent = payload(
        &call_tool_at(
            &client,
            addr,
            None,
            63,
            "send_prompt",
            json!({"scope":"work", "select":"all", "prompt":"work broadcast"}),
            "/mcp/slopctl",
        )
        .await,
    );
    let targets = sent["pane_ids"].as_array().unwrap();
    assert_eq!(targets.len(), 2, "{sent}");
    assert!(targets.contains(&json!(pane_work)));
    assert!(targets.contains(&json!(pane_shared)));
    assert!(!targets.contains(&json!(pane_pets)));

    // 12. rename_scope migrates scope tags and updates active stateful sessions!
    let renamed = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_all),
            70,
            "rename_scope",
            json!({ "name": "work", "new_name": "archive-work" }),
        )
        .await,
    );
    assert_eq!(renamed["scope"]["name"], "archive-work");
    let listed_after_rename = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            71,
            "list_scopes",
            json!({}),
        )
        .await,
    );
    assert_eq!(listed_after_rename["current_scope"], "archive-work");

    // 13. Unscope session_work -> sees everything again.
    let unscoped = payload(
        &call_tool(
            &client,
            addr,
            Some(&session_work),
            72,
            "set_scope",
            json!({ "scope": null }),
        )
        .await,
    );
    assert_eq!(unscoped["scoped"], false);

    // 14. Restart slopd-mcp -> scopes & memberships survive purely from tmux tags (no scope file)!
    close_session(&client, addr, &session_work).await;
    close_session(&client, addr, &session_pets).await;
    close_session(&client, addr, &session_all).await;
    server_handle.abort();
    let _ = tokio::time::timeout(Duration::from_secs(5), server_handle).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (addr2, server_handle2) = start_mcp(env.socket_path()).await;
    let restarted_scopes =
        payload(&call_tool(&client, addr2, None, 80, "list_scopes", json!({})).await);
    assert_eq!(restarted_scopes["count"], 2, "{restarted_scopes}");
    let arch_scope = restarted_scopes["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["name"] == "archive-work")
        .expect("archive-work survived restart");
    assert_eq!(arch_scope["live_count"], 2, "{arch_scope}");

    // 15. delete_scope removes the scope definition without killing live panes.
    let deleted = payload(
        &call_tool(
            &client,
            addr2,
            None,
            81,
            "delete_scope",
            json!({ "name": "archive-work" }),
        )
        .await,
    );
    assert_eq!(deleted["deleted"], true);
    let ov_after_del =
        payload(&call_tool(&client, addr2, None, 82, "get_work_overview", json!({})).await);
    assert_eq!(ov_after_del["count"], 3, "{ov_after_del}");

    server_handle2.abort();
}
