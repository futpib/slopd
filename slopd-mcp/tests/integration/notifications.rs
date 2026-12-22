use super::*;

fn tool_payload(response: &Value) -> Value {
    let value = response["result"]["structuredContent"].clone();
    assert!(value.is_object(), "{response}");
    value
}

struct Events {
    response: reqwest::Response,
    buffer: Vec<u8>,
}

impl Events {
    fn new(response: reqwest::Response) -> Self {
        assert!(response.status().is_success(), "{}", response.status());
        Self {
            response,
            buffer: Vec::new(),
        }
    }

    async fn next(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                while let Some(end) = self.buffer.windows(2).position(|b| b == b"\n\n") {
                    let block: Vec<_> = self.buffer.drain(..end + 2).collect();
                    let block = String::from_utf8(block).unwrap();
                    let data = block
                        .lines()
                        .filter_map(|line| line.strip_prefix("data:"))
                        .map(str::trim)
                        .collect::<Vec<_>>()
                        .join("\n");
                    if !data.is_empty() {
                        return serde_json::from_str(&data).unwrap();
                    }
                }
                self.buffer.extend_from_slice(
                    &self
                        .response
                        .chunk()
                        .await
                        .unwrap()
                        .expect("event stream closed"),
                );
            }
        })
        .await
        .expect("notification timed out")
    }

    async fn updated(&mut self, uri: &str) {
        let event = self.next().await;
        assert_eq!(
            event["method"], "notifications/resources/updated",
            "{event}"
        );
        assert_eq!(event["params"]["uri"], uri, "{event}");
    }

    async fn quiet(&mut self) {
        assert!(
            tokio::time::timeout(Duration::from_millis(200), self.next())
                .await
                .is_err()
        );
    }
}

pub(super) async fn modern(
    client: &reqwest::Client,
    addr: SocketAddr,
    id: u64,
    method: &str,
    mut params: Value,
) -> reqwest::Response {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "notification-test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {}
    });
    let mut request = client.post(format!("http://{addr}/mcp"));
    if let Some(name) = params
        .get("uri")
        .or_else(|| params.get("name"))
        .or_else(|| params.get("taskId"))
        .and_then(Value::as_str)
    {
        request = request.header("Mcp-Name", name);
    }
    request
        .header("Accept", "application/json, text/event-stream")
        .header("Mcp-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", method)
        .json(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
        .send()
        .await
        .unwrap()
}

async fn subscribe_modern(client: &reqwest::Client, addr: SocketAddr, uri: &str) -> Events {
    let mut events = Events::new(modern(client, addr, 300, "subscriptions/listen", json!({"notifications":{"resourceSubscriptions":[uri, "slopd://notifications/unknown"]}})).await);
    let ack = events.next().await;
    assert_eq!(
        ack["method"], "notifications/subscriptions/acknowledged",
        "{ack}"
    );
    assert_eq!(
        ack["params"]["notifications"]["resourceSubscriptions"],
        json!([uri]),
        "{ack}"
    );
    events
}

async fn read(client: &reqwest::Client, addr: SocketAddr, uri: &str) -> Value {
    let response =
        read_rpc_message(modern(client, addr, 301, "resources/read", json!({"uri":uri})).await)
            .await;
    serde_json::from_str(
        response["result"]["contents"][0]["text"]
            .as_str()
            .expect("resource text"),
    )
    .unwrap()
}

#[tokio::test]
async fn configured_pane_notifications_cross_retries_and_reach_both_protocols() {
    let (env, _daemon, _codex_home) =
        spawn_codex_env().expect("tmux is required for notification E2E");
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (info, session) = initialize(&client, addr, None).await;
    assert_eq!(
        info["result"]["capabilities"]["resources"]["subscribe"],
        true
    );
    let created = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        310,
        "create_pane",
        json!({"account":"codex","backend":"codex"}),
    )
    .await;
    let pane = tool_payload(&created)["pane_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let configured = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        311,
        "configure_notifications",
        json!({"pane_ids":[pane], "events":["completed","failed","closed"]}),
    )
    .await;
    let watch = tool_payload(&configured);
    let uri = watch["resource_uri"].as_str().unwrap();
    assert!(
        configured["result"]["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|block| block["type"] == "resource_link"),
        "{configured}"
    );
    let mut modern_events = subscribe_modern(&client, addr, uri).await;
    modern_events.updated(uri).await;
    let mut legacy_events = Events::new(
        client
            .get(format!("http://{addr}/mcp/slopctl"))
            .header("Accept", "text/event-stream")
            .header("Mcp-Session-Id", session.as_deref().unwrap())
            .send()
            .await
            .unwrap(),
    );
    let subscribed = rpc_json(
        &client,
        addr,
        None,
        session.as_deref(),
        json!({"jsonrpc":"2.0","id":312,"method":"resources/subscribe","params":{"uri":uri}}),
    )
    .await;
    assert!(subscribed.get("result").is_some(), "{subscribed}");
    legacy_events.updated(uri).await;

    let other = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        313,
        "start_new_agent",
        json!({"backend":"codex","account":"codex","prompt":"OTHER_PANE"}),
    )
    .await;
    let other_id = tool_payload(&other)["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let other_done = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp/slopctl",
        &other_id,
    )
    .await;
    assert_eq!(other_done["status"], "delivered");
    modern_events.quiet().await;
    legacy_events.quiet().await;

    for (prompt, kind, count) in [
        ("FAIL_CAPACITY_ONCE", "completed", 1),
        ("FAIL_AUTHENTICATION", "failed", 2),
    ] {
        let sent = call_tool(
            &client,
            addr,
            None,
            session.as_deref(),
            314,
            "send_prompt",
            json!({"pane_id":pane,"prompt":prompt}),
        )
        .await;
        assert_eq!(tool_payload(&sent)["pane_ids"], json!([pane]));
        modern_events.updated(uri).await;
        legacy_events.updated(uri).await;
        let state = read(&client, addr, uri).await;
        assert_eq!(state["sequence"], count, "{state}");
        assert_eq!(state["events"][count as usize - 1]["kind"], kind, "{state}");
        assert_eq!(state["events"][count as usize - 1]["pane_id"], pane);
    }
    let unsubscribed = rpc_json(
        &client,
        addr,
        None,
        session.as_deref(),
        json!({"jsonrpc":"2.0","id":315,"method":"resources/unsubscribe","params":{"uri":uri}}),
    )
    .await;
    assert!(unsubscribed.get("result").is_some());
    call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        316,
        "kill_pane",
        json!({"pane_id":pane}),
    )
    .await;
    modern_events.updated(uri).await;
    legacy_events.quiet().await;
    let state = read(&client, addr, uri).await;
    assert_eq!(state["events"][2]["kind"], "closed", "{state}");
    let disabled = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        317,
        "configure_notifications",
        json!({"watch_id":watch["watch_id"],"enabled":false}),
    )
    .await;
    assert_eq!(tool_payload(&disabled)["active"], false);
    modern_events.updated(uri).await;
    assert_eq!(read(&client, addr, uri).await["closed_reason"], "disabled");
}

#[tokio::test]
async fn request_resources_and_filtered_watches_handle_completion_before_subscribe() {
    let (env, _daemon, _codex_home) =
        spawn_codex_env().expect("tmux is required for notification E2E");
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, None).await;
    let result = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        320,
        "start_new_agent",
        json!({"backend":"codex","account":"codex","prompt":"NOTIFICATION_RESULT"}),
    )
    .await;
    let pending = tool_payload(&result);
    assert_eq!(pending["status"], "pending");
    let request_id = pending["request_id"].as_str().unwrap().to_owned();
    let result = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp/slopctl",
        &request_id,
    )
    .await;
    assert_eq!(result["status"], "delivered");
    let uri = &format!(
        "slopd://requests/{}",
        result["request_id"].as_str().unwrap()
    );
    let mut events = subscribe_modern(&client, addr, uri).await;
    events.updated(uri).await;
    assert_eq!(read(&client, addr, uri).await, result);
    events.quiet().await;
    for (kinds, count) in [(json!(["failed"]), 0), (json!(["delivered"]), 1)] {
        let configured = call_tool(
            &client,
            addr,
            None,
            session.as_deref(),
            321,
            "configure_notifications",
            json!({"request_id":result["request_id"],"events":kinds}),
        )
        .await;
        let watch = tool_payload(&configured);
        let uri = watch["resource_uri"].as_str().unwrap();
        let mut events = subscribe_modern(&client, addr, uri).await;
        events.updated(uri).await;
        let state = read(&client, addr, uri).await;
        assert_eq!(state["events"].as_array().unwrap().len(), count, "{state}");
        assert_eq!(state["closed_reason"], "request_finished");
    }
    let listed =
        read_rpc_message(modern(&client, addr, 322, "resources/list", json!({})).await).await;
    let listed_uris: Vec<&str> = listed["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["uri"].as_str())
        .collect();
    assert!(listed_uris.contains(&"slopd://events/agents"), "{listed}");
    assert_eq!(listed_uris.len(), 4, "{listed}");
    let invalid = modern(
        &client,
        addr,
        323,
        "resources/read",
        json!({"uri":"slopd://requests/missing"}),
    )
    .await
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(invalid["error"]["code"], -32602);
}

#[tokio::test]
async fn request_notifies_on_delivery_while_agent_is_still_busy() {
    let (env, _daemon, _codex_home) =
        spawn_codex_env().expect("tmux is required for notification E2E");
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, None).await;
    let result = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        340,
        "start_new_agent",
        json!({"backend":"codex","account":"codex","prompt":"::mock active"}),
    )
    .await;
    let result = tool_payload(&result);
    assert_eq!(result["status"], "pending");
    let request_id = result["request_id"].as_str().unwrap().to_owned();
    let uri = format!("slopd://requests/{request_id}");
    assert_eq!(result["resource_uri"], uri);
    let mut events = subscribe_modern(&client, addr, &uri).await;
    events.updated(&uri).await;
    let receipt = read(&client, addr, &uri).await;
    assert_eq!(receipt["status"], "delivered");
    assert!(receipt.get("reply").is_none());
    // Wait until the new pane is allocated and busy running `::mock active`.
    let pane_id = wait_for_request_pane(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp/slopctl",
        &request_id,
    )
    .await;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let listed = call_tool(
            &client,
            addr,
            None,
            session.as_deref(),
            349,
            "list_panes",
            json!({}),
        )
        .await;
        let busy = tool_payload(&listed)["panes"]
            .as_array()
            .is_some_and(|panes| {
                panes
                    .iter()
                    .any(|p| p["pane_id"] == pane_id && p["state"] == "busy")
            });
        if busy {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "pane {pane_id} never became busy: {listed}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        341,
        "send_prompt",
        json!({"pane_id":pane_id,"prompt":"NOTIFICATION_ASYNC_FINISH"}),
    )
    .await;
    wait_for_assistant_text(
        &client,
        addr,
        session.as_deref(),
        "/mcp/slopctl",
        &pane_id,
        "steered: NOTIFICATION_ASYNC_FINISH",
    )
    .await;
    assert_eq!(read(&client, addr, &uri).await, receipt);
    events.quiet().await;
}

#[tokio::test]
async fn notification_selection_is_explicit_and_watches_expire() {
    let (env, _daemon, _config) = spawn_env().expect("tmux is required for notification E2E");
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, None).await;
    for args in [
        json!({}),
        json!({"all_agents":true,"pane_ids":["%1"]}),
        json!({"all_agents":true,"events":[]}),
        json!({"all_agents":true,"duration_seconds":0}),
        json!({"pane_ids":["bad"]}),
    ] {
        let invalid = call_tool(
            &client,
            addr,
            None,
            session.as_deref(),
            330,
            "configure_notifications",
            args,
        )
        .await;
        assert_eq!(invalid["error"]["code"], -32602, "{invalid}");
    }
    let configured = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        331,
        "configure_notifications",
        json!({"all_agents":true,"duration_seconds":1}),
    )
    .await;
    let watch = tool_payload(&configured);
    let uri = watch["resource_uri"].as_str().unwrap();
    let mut events = subscribe_modern(&client, addr, uri).await;
    events.updated(uri).await;
    events.updated(uri).await;
    assert_eq!(read(&client, addr, uri).await["closed_reason"], "expired");
}

async fn modern_with_caps(
    client: &reqwest::Client,
    addr: SocketAddr,
    id: u64,
    method: &str,
    mut params: Value,
    client_capabilities: Value,
) -> reqwest::Response {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "tasks-test", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": client_capabilities
    });
    let mut request = client.post(format!("http://{addr}/mcp"));
    if let Some(name) = params
        .get("uri")
        .or_else(|| params.get("name"))
        .or_else(|| params.get("taskId"))
        .and_then(Value::as_str)
    {
        request = request.header("Mcp-Name", name);
    }
    request
        .header("Accept", "application/json, text/event-stream")
        .header("Mcp-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", method)
        .json(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn mcp_tasks_extension_and_resource_templates_work_end_to_end() {
    let (env, _daemon, _codex_home) = spawn_codex_env().expect("tmux is required for tasks E2E");
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();

    // server/discover advertises io.modelcontextprotocol/tasks.
    let discover =
        read_rpc_message(modern(&client, addr, 400, "server/discover", json!({})).await).await;
    assert!(
        discover["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/tasks"]
            .is_object(),
        "{discover}"
    );

    // resources/templates/list advertises request and notification templates.
    let templates =
        read_rpc_message(modern(&client, addr, 401, "resources/templates/list", json!({})).await)
            .await;
    let uris: Vec<&str> = templates["result"]["resourceTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["uriTemplate"].as_str())
        .collect();
    assert!(
        uris.contains(&"slopd://requests/{request_id}"),
        "{templates}"
    );
    assert!(
        uris.contains(&"slopd://notifications/{watch_id}"),
        "{templates}"
    );

    let task_caps = json!({
        "extensions": { "io.modelcontextprotocol/tasks": {} }
    });

    // Task-capable client receives CreateTaskResult immediately.
    let created = read_rpc_message(
        modern_with_caps(
            &client,
            addr,
            402,
            "tools/call",
            json!({
                "name": "start_new_agent",
                "arguments": { "backend": "codex", "account": "codex", "prompt": "TASK_EXT_CANARY" }
            }),
            task_caps.clone(),
        )
        .await,
    )
    .await;
    assert_eq!(created["result"]["resultType"], "task", "{created}");
    assert_eq!(created["result"]["status"], "working", "{created}");
    let task_id = created["result"]["taskId"].as_str().unwrap().to_owned();
    assert!(
        created["result"]["createdAt"]
            .as_str()
            .unwrap()
            .ends_with('Z')
    );

    // Client without tasks capability gets -32021 on tasks/get.
    let forbidden = modern(
        &client,
        addr,
        403,
        "tasks/get",
        json!({ "taskId": task_id }),
    )
    .await
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(forbidden["error"]["code"], -32021, "{forbidden}");

    // Poll tasks/get until completed.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let completed = loop {
        let state = read_rpc_message(
            modern_with_caps(
                &client,
                addr,
                404,
                "tasks/get",
                json!({ "taskId": task_id }),
                task_caps.clone(),
            )
            .await,
        )
        .await;
        if state["result"]["status"] == "completed" {
            break state;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "task did not complete: {state}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let receipt = &completed["result"]["result"]["structuredContent"];
    assert_eq!(receipt["status"], "delivered", "{completed}");
    assert!(receipt.get("reply").is_none());

    // Start a long-running task and cancel it via tasks/cancel.
    let slow = read_rpc_message(
        modern_with_caps(
            &client,
            addr,
            405,
            "tools/call",
            json!({
                "name": "start_new_agent",
                "arguments": { "backend": "codex", "account": "codex", "prompt": "::mock active", "parallel": true }
            }),
            task_caps.clone(),
        )
        .await,
    )
    .await;
    let slow_id = slow["result"]["taskId"].as_str().unwrap().to_owned();
    let cancel = read_rpc_message(
        modern_with_caps(
            &client,
            addr,
            406,
            "tasks/cancel",
            json!({ "taskId": slow_id }),
            task_caps.clone(),
        )
        .await,
    )
    .await;
    assert_eq!(cancel["result"]["resultType"], "complete", "{cancel}");
    let cancelled = read_rpc_message(
        modern_with_caps(
            &client,
            addr,
            407,
            "tasks/get",
            json!({ "taskId": slow_id }),
            task_caps,
        )
        .await,
    )
    .await;
    assert_eq!(cancelled["result"]["status"], "cancelled", "{cancelled}");
}

#[tokio::test]
async fn permanent_agent_events_resource_streams_enriched_updates() {
    let (env, _daemon, _codex_home) =
        spawn_codex_env().expect("tmux is required for agent events E2E");
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize(&client, addr, None).await;

    let uri = "slopd://events/agents";
    let initial = read(&client, addr, uri).await;
    assert_eq!(initial["resource_uri"], uri);
    assert_eq!(initial["active"], true);

    let mut events = subscribe_modern(&client, addr, uri).await;
    events.quiet().await;

    let started = call_tool(
        &client,
        addr,
        None,
        session.as_deref(),
        500,
        "start_new_agent",
        json!({"backend": "codex", "account": "codex", "prompt": "LIVE_FEED_CANARY"}),
    )
    .await;
    let request_id = tool_payload(&started)["request_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let done = wait_for_delivery(
        &client,
        addr,
        None,
        session.as_deref(),
        "/mcp/slopctl",
        &request_id,
    )
    .await;
    let pane_id = done["pane_id"].as_str().unwrap().to_owned();

    events.updated(uri).await;
    let feed = read(&client, addr, uri).await;
    let matched = feed["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|ev| ev["kind"] == "completed" && ev["pane_id"] == pane_id)
        .unwrap_or_else(|| panic!("expected completed event for {pane_id} in {feed}"));
    assert!(
        matched["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "slopd-mcp"),
        "{matched}"
    );
    // The mock Stop hook has no message. Do not attach a transcript guess.
    assert!(matched.get("reply").is_none(), "{matched}");
}
