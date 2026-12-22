use std::net::SocketAddr;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use libsloptest::{TestEnv, build_bin, kill_slopd};
use serde_json::{Value, json};
use slopd_mcp::{ServeConfig, default_allowed_hosts, serve};
use tokio::net::TcpListener;

const MOCK_PROVIDER: &str = r#"#!/usr/bin/env python3
import json, os, sys

sessions = {
    "aab-1428": {
        "id": "aab-1428",
        "created_at": 1700000000,
        "last_active": 1700000100,
        "session_id": "sess-aab-1428",
        "tags": ["slopd-mcp", "vm", "scope-work"],
        "state": "awaiting_input",
        "detailed_state": "awaiting_input_elicitation",
        "working_dir": "/home/claude/archive",
        "account": "vm",
        "backend": "claude",
        "title": "vm: AAB-1428 missing cover",
        "provider_attributes": {"remote_url": "custom:session-123", "state": "provider-defined", "nested": [None, True, 42]},
    }
}
closed = {}
transcripts = {
    "aab-1428": [
        {"cursor": 1, "event_type": "user", "payload": {"message": {"role": "user", "content": [{"type": "text", "text": "Fix AAB-1428 missing covers"}]}}},
        {"cursor": 2, "event_type": "assistant", "payload": {"message": {"role": "assistant", "content": [{"type": "text", "text": "Blocked: missing Deep Research Supabase credentials."}]}}},
    ]
}
next_n = 2

def emit(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    if mid is None:
        continue
    method = msg.get("method")
    params = msg.get("params") or {}
    log_path = os.environ.get("MOCK_LOG")
    if log_path:
        with open(log_path, "a") as log:
            log.write(json.dumps(msg) + "\n")
    if params.get("options") == {"reject": True}:
        emit({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "provider rejected options"}})
        continue
    if method == "initialize":
        provider = params["providerName"]
        emit({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "1",
            "name": "mock-vm-provider",
            "version": "0.1.0",
            "tools": [
                {"name": "get_work_overview", "description": "Provider overview",
                 "inputSchema": {"type": "object", "properties": {"id": {"type": "string"}}},
                 "outputSchema": {"type": "array"}, "annotations": {"readOnlyHint": True}},
                {"name": "wake", "description": "Wake this VM"},
            ],
            "capabilities": {
                "list": True, "transcript": True, "send": True, "interrupt": True,
                "close": True, "start": True, "fork": True, "closed": True,
                "recover": True, "tags": True, "events": True,
            },
        }})
    elif method == "tools/call":
        result = None if params["name"] == "wake" else [provider, params]
        emit({"jsonrpc": "2.0", "id": mid, "result": result})
    elif method == "sessions/list":
        emit({"jsonrpc": "2.0", "id": mid, "result": {"sessions": list(sessions.values())}})
    elif method == "sessions/transcript":
        sid = params["id"]
        recs = list(transcripts.get(sid, []))
        before = params.get("before_cursor")
        if before is not None:
            recs = [r for r in recs if r["cursor"] < before]
        limit = params.get("limit", 500)
        emit({"jsonrpc": "2.0", "id": mid, "result": {"records": recs[-limit:]}})
    elif method == "sessions/send":
        sid = params["id"]
        prompt = params["prompt"]
        recs = transcripts.setdefault(sid, [])
        c1 = (recs[-1]["cursor"] if recs else 0) + 1
        c2 = c1 + 1
        recs.append({"cursor": c1, "event_type": "user", "payload": {"message": {"role": "user", "content": [{"type": "text", "text": prompt}]}}})
        reply = f"Handled: {prompt}"
        recs.append({"cursor": c2, "event_type": "assistant", "payload": {"message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}}})
        sessions[sid]["state"] = "ready"
        sessions[sid]["detailed_state"] = "ready"
        emit({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
        emit({"jsonrpc": "2.0", "method": "notifications/event", "params": {
            "id": sid, "source": "transcript", "event_type": "assistant", "cursor": c2, "payload": recs[-1]["payload"],
        }})
        emit({"jsonrpc": "2.0", "method": "notifications/event", "params": {
            "id": sid, "source": "slopd", "event_type": "DetailedStateChange",
            "payload": {"detailed_state": "ready", "state": "ready"},
        }})
        emit({"jsonrpc": "2.0", "method": "notifications/event", "params": {
            "id": sid, "source": "hook", "event_type": "Stop",
            "payload": {"last_assistant_message": reply},
        }})
    elif method == "sessions/interrupt":
        emit({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif method == "sessions/tag":
        sid = params["id"]
        tag = params["tag"]
        if sid in sessions and tag not in sessions[sid]["tags"]:
            sessions[sid]["tags"].append(tag)
        emit({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif method == "sessions/start":
        sid = f"started-{next_n}"
        next_n += 1
        sessions[sid] = {
            "id": sid, "created_at": 1700000200, "last_active": 1700000200,
            "session_id": f"sess-{sid}", "tags": [], "state": "ready",
            "detailed_state": "ready", "working_dir": "/home/claude/archive",
            "account": "vm", "backend": "claude", "title": f"vm: {sid}",
        }
        transcripts[sid] = []
        emit({"jsonrpc": "2.0", "id": mid, "result": {"id": sid}})
        emit({"jsonrpc": "2.0", "method": "notifications/event", "params": {
            "id": sid, "source": "slopd", "event_type": "DetailedStateChange",
            "payload": {"detailed_state": "ready", "state": "ready"},
        }})
    elif method == "sessions/fork":
        src = params["id"]
        sid = f"{src}-fork-{next_n}"
        next_n += 1
        source = sessions.get(src) or closed[src]["session"]
        sessions[sid] = dict(source, id=sid, session_id=f"sess-{sid}", tags=[], state="ready", detailed_state="ready", title=f"vm: fork {src}")
        transcripts[sid] = list(transcripts.get(src, []))
        emit({"jsonrpc": "2.0", "id": mid, "result": {"id": sid, "session_id": f"sess-{sid}"}})
        emit({"jsonrpc": "2.0", "method": "notifications/event", "params": {
            "id": sid, "source": "slopd", "event_type": "DetailedStateChange",
            "payload": {"detailed_state": "ready", "state": "ready"},
        }})
    elif method == "sessions/close":
        sid = params["id"]
        sess = sessions.pop(sid)
        # The provider only keeps its own tags when it puts a session to sleep.
        sess["tags"] = [tag for tag in sess["tags"] if not tag.startswith("scope-")]
        closed[sid] = {"grave_id": sid, "destroyed_at": 1700000500, "cause": "asleep", "session": sess}
        emit({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif method == "sessions/list_closed":
        emit({"jsonrpc": "2.0", "id": mid, "result": {"entries": list(closed.values())}})
    elif method == "sessions/recover":
        target = params["target"]
        entry = closed.pop(target)
        sessions[target] = dict(entry["session"], state="ready", detailed_state="ready")
        emit({"jsonrpc": "2.0", "id": mid, "result": {"id": target, "grave_id": target}})
        emit({"jsonrpc": "2.0", "method": "notifications/event", "params": {
            "id": target, "source": "slopd", "event_type": "DetailedStateChange",
            "payload": {"detailed_state": "ready", "state": "ready"},
        }})
    else:
        emit({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": f"unknown {method}"}})
"#;

async fn start_mcp(socket: std::path::PathBuf) -> SocketAddr {
    slopd_mcp::set_test_run_settle_ms(50);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let config = ServeConfig {
        tag_limits: slopd_mcp::TagLimits::default(),
        memory_state: socket.with_extension(format!("mcp-memory-{}.jsonl", addr.port())),
        request_state: socket.with_extension(format!("mcp-requests-{}.json", addr.port())),
        oauth_state: socket.with_extension(format!("mcp-oauth-{}.jsonl", addr.port())),
        socket,
        token: None,
        allowed_hosts: default_allowed_hosts(addr),
        path: "/mcp".into(),
        public_url: None,
    };
    tokio::spawn(async move {
        serve(listener, config).await.unwrap();
    });
    addr
}

async fn post_mcp(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: Option<&str>,
    body: Value,
) -> (Option<String>, Value) {
    post_mcp_at(client, addr, session, body, "/mcp").await
}

async fn post_mcp_at(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: Option<&str>,
    body: Value,
    path: &str,
) -> (Option<String>, Value) {
    let mut req = client
        .post(format!("http://{addr}{path}"))
        .header("Content-Type", "application/json")
        .header("Accept", "application/json, text/event-stream")
        .json(&body);
    if let Some(s) = session {
        req = req.header("Mcp-Session-Id", s);
    }
    let resp = req.send().await.unwrap();
    let sid = resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let status = resp.status();
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        buf.extend_from_slice(&chunk.unwrap());
        let text = String::from_utf8_lossy(&buf);
        if text.trim_start().starts_with('{')
            && let Ok(val) = serde_json::from_str::<Value>(text.trim())
            && (val.get("result").is_some() || val.get("error").is_some())
        {
            assert!(status.is_success(), "HTTP {status}: {val}");
            return (sid, val);
        }
        for line in text.lines() {
            if let Some(data) = line.strip_prefix("data:")
                && let Ok(val) = serde_json::from_str::<Value>(data.trim())
                && (val.get("result").is_some() || val.get("error").is_some())
            {
                assert!(status.is_success(), "HTTP {status}: {val}");
                return (sid, val);
            }
        }
    }
    panic!(
        "no JSON-RPC message in MCP response: {}",
        String::from_utf8_lossy(&buf)
    );
}

async fn call_tool(
    client: &reqwest::Client,
    addr: SocketAddr,
    session: &str,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value {
    let (_, resp) = post_mcp(
        client,
        addr,
        Some(session),
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }),
    )
    .await;
    assert!(resp.get("error").is_none(), "tool {name} rpc error: {resp}");
    assert_ne!(
        resp["result"]["isError"],
        json!(true),
        "tool {name} failed: {resp}"
    );
    resp["result"]["structuredContent"].clone()
}

async fn wait_for_request(
    http: &reqwest::Client,
    addr: SocketAddr,
    session: &str,
    request_id: &str,
) -> Value {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut id = 500u64;
    loop {
        let res = call_tool(
            http,
            addr,
            session,
            id,
            "get_delivery_status",
            json!({ "request_id": request_id }),
        )
        .await;
        id += 1;
        if res["finished"] == true {
            return res;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {request_id}: {res}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn provider_tools_are_dynamic_only_and_bound_to_the_pane() {
    build_bin("slopd");
    let env = TestEnv::new(None).expect("tmux required");
    let dir = env.config_dir.path();
    let script = dir.join("tools.py");
    let log = dir.join("tools.jsonl");
    std::fs::write(&script, MOCK_PROVIDER).unwrap();
    std::fs::write(
        dir.join("slopd/config.toml"),
        format!(
            r#"[tmux]
socket = {:?}
[providers.vm]
command = ["python3", {script:?}]
default_tags = ["scope-alpha"]
env = {{ MOCK_LOG = {log:?} }}
[providers.vm_2]
command = ["python3", {script:?}]
default_tags = ["scope-personal"]
env = {{ MOCK_LOG = {log:?} }}
"#,
            env.tmux.socket
        ),
    )
    .unwrap();
    struct Daemon(Option<std::process::Child>);
    impl Drop for Daemon {
        fn drop(&mut self) {
            kill_slopd(self.0.take().unwrap());
        }
    }
    let _daemon = Daemon(Some(env.spawn_slopd()));
    let addr = start_mcp(env.socket_path()).await;
    let http = reqwest::Client::new();
    for path in ["/mcp", "/mcp/slopctl"] {
        let (session, _) = post_mcp_at(
            &http,
            addr,
            None,
            json!({
                "jsonrpc":"2.0", "id":1, "method":"initialize",
                "params":{"protocolVersion":"2025-11-25", "capabilities":{},
                    "clientInfo":{"name":"test","version":"1"}}
            }),
            path,
        )
        .await;
        let session = session.unwrap();
        http.post(format!("http://{addr}{path}"))
            .header("Mcp-Session-Id", &session)
            .header("Accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let call = |id, name: &'static str, arguments: Value| {
            post_mcp_at(
                &http,
                addr,
                Some(&session),
                json!({
                    "jsonrpc":"2.0", "id":id, "method":"tools/call", "params":{"name":name,"arguments":arguments}
                }),
                path,
            )
        };
        let (_, list) = post_mcp_at(
            &http,
            addr,
            Some(&session),
            json!({
                "jsonrpc":"2.0","id":2,"method":"tools/list","params":{}
            }),
            path,
        )
        .await;
        let builtins = list["result"]["tools"].as_array().unwrap();
        assert!(
            !builtins
                .iter()
                .any(|t| t["name"].as_str().unwrap().starts_with("provider."))
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let discovered = loop {
            let (_, reply) = call(3, "discover_tools", json!({})).await;
            let tools = reply["result"]["structuredContent"]["tools"]
                .as_array()
                .unwrap();
            if tools.len() == builtins.len() + 4 {
                break tools.clone();
            }
            assert!(
                Instant::now() < deadline,
                "missing provider tools on {path}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(&discovered[..builtins.len()], builtins);
        let dynamic = &discovered[builtins.len()..];
        assert_eq!(dynamic[0]["name"], "provider.vm.get_work_overview");
        assert_eq!(dynamic[2]["name"], "provider.vm_2.get_work_overview");
        assert_eq!(
            dynamic[0]["inputSchema"]["properties"]["input"]["properties"]["id"]["type"],
            "string"
        );
        assert_eq!(
            dynamic[0]["outputSchema"]["properties"]["result"]["type"],
            "array"
        );
        assert_eq!(dynamic[0]["annotations"]["readOnlyHint"], true);

        let pane = "vm:aab-1428";
        let (_, direct) = call(4, "provider.vm.wake", json!({"pane_id":pane})).await;
        assert!(direct.get("error").is_some(), "{direct}");
        let (_, builtin) = call(
            5,
            "dispatch_tool",
            json!({"name":"get_work_overview","arguments":{}}),
        )
        .await;
        assert_eq!(
            builtin["result"]["structuredContent"]["panes"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let (_, selected) = call(6, "set_scope", json!({"scope":"alpha"})).await;
        assert_eq!(
            selected["result"]["structuredContent"]["persisted_in_session"], true,
            "{selected}"
        );
        assert_eq!(
            selected["result"]["structuredContent"]["live_count"], 1,
            "{selected}"
        );

        let dispatch = |id, name: &'static str, args: Value| {
            call(id, "dispatch_tool", json!({"name":name, "arguments":args}))
        };
        let input =
            json!({"id":"unrelated", "scope":"personal", "pane_id":"other", "data":[null,false,1]});
        let (_, echo) = dispatch(
            7,
            "provider.vm.get_work_overview",
            json!({"pane_id":pane,"input":input}),
        )
        .await;
        assert_eq!(
            echo["result"]["structuredContent"],
            json!({"result":["vm",{
                "name":"get_work_overview","id":"aab-1428","arguments":input
            }]}),
            "{echo}"
        );
        let other = "vm_2:aab-1428";
        let (_, denied) = dispatch(
            8,
            "provider.vm_2.wake",
            json!({"pane_id":other,"input":{"scope":"*"}}),
        )
        .await;
        assert_eq!(denied["error"]["data"]["code"], "out_of_scope", "{denied}");
        let (_, woke) = dispatch(
            9,
            "provider.vm_2.wake",
            json!({"pane_id":other,"scope":"*"}),
        )
        .await;
        assert_eq!(
            woke["result"]["structuredContent"],
            json!({"result":null}),
            "{woke}"
        );
        for (name, args) in [
            ("provider.vm.wake", json!({"pane_id":other,"scope":"*"})),
            ("provider.vm.wake", json!({"pane_id":"%1"})),
            (
                "provider.vm.wake",
                json!({"pane_id":pane,"scope":"personal"}),
            ),
            ("provider.vm.wake", json!({"pane_id":pane,"id":"override"})),
            ("provider.vm.wake", json!({})),
            ("provider.vm.extra.wake", json!({"pane_id":pane})),
            ("provider.vm.unknown", json!({"pane_id":pane})),
            ("wake", json!({"pane_id":pane})),
        ] {
            let (_, rejected) = dispatch(10, name, args).await;
            assert!(rejected.get("error").is_some(), "{name}: {rejected}");
        }
    }
    let calls = std::fs::read_to_string(log).unwrap();
    let methods: Vec<_> = calls
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["method"].clone())
        .collect();
    assert_eq!(methods.iter().filter(|m| **m == "tools/call").count(), 4);
    assert!(
        !methods
            .iter()
            .any(|m| m == "sessions/send" || m == "sessions/recover")
    );
}

#[tokio::test]
async fn mcp_treats_provider_sessions_as_first_class_panes() {
    build_bin("slopd");
    build_bin("slopctl");
    let Some(env) = TestEnv::new(None) else {
        return;
    };

    let script = env.config_dir.path().join("mock-vm.py");
    std::fs::write(&script, MOCK_PROVIDER).unwrap();
    let scratch_claude = env.config_dir.path().join("scratch-claude");
    std::fs::create_dir_all(&scratch_claude).unwrap();

    let cfg = format!(
        r#"claude_config_dir = {claude:?}

[tmux]
socket = {tmux:?}

[providers.vm]
command = ["python3", {script:?}]
env = {{ MOCK_LOG = {log:?} }}

[accounts.vm]
backend = "claude"
provider = "vm"
"#,
        claude = scratch_claude.to_str().unwrap(),
        tmux = env.tmux.socket.to_str().unwrap(),
        script = script.to_str().unwrap(),
        log = env.config_dir.path().join("provider-calls.jsonl"),
    );
    std::fs::write(env.config_dir.path().join("slopd/config.toml"), cfg).unwrap();

    let slopd = env.spawn_slopd();
    let sock = env.runtime_dir.path().join("slopd/slopd.sock");
    let addr = start_mcp(sock).await;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();

    let (session, _) = post_mcp(
        &http,
        addr,
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" }
            }
        }),
    )
    .await;
    let session = session.expect("session header");

    // Wait for provider to connect and show up in get_work_overview.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut overview = Value::Null;
    while Instant::now() < deadline {
        overview = call_tool(&http, addr, &session, 2, "get_work_overview", json!({})).await;
        if overview["panes"]
            .as_array()
            .is_some_and(|p| p.iter().any(|x| x["pane_id"] == "vm:aab-1428"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let vm_pane = overview["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["pane_id"] == "vm:aab-1428")
        .expect("vm:aab-1428 missing from overview");
    assert_eq!(vm_pane["state"], "awaiting_input");
    let attributes = json!({"remote_url": "custom:session-123", "state": "provider-defined", "nested": [null, true, 42]});
    assert_eq!(vm_pane["provider_attributes"], attributes);
    let detailed = call_tool(
        &http,
        addr,
        &session,
        23,
        "get_work_overview",
        json!({"pane_id": "vm:aab-1428", "detail": true}),
    )
    .await;
    assert_eq!(detailed["panes"][0]["provider_attributes"], attributes);
    assert_eq!(detailed["panes"][0]["state"], "awaiting_input");
    assert!(
        vm_pane["summary"].as_str().unwrap().contains("Supabase"),
        "unexpected summary: {vm_pane}"
    );

    // Conversation history is available on the natural surface.
    let reply = call_tool(
        &http,
        addr,
        &session,
        3,
        "read_transcript",
        json!({ "pane_id": "vm:aab-1428","role":"assistant","limit":1 }),
    )
    .await;
    assert!(
        reply["records"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Supabase")
    );

    // Provider acceptance does not imply readiness. Preserve its observed
    // state and pass opaque options through without sending another prompt.
    let interrupted = call_tool(
        &http,
        addr,
        &session,
        30,
        "interrupt_agent",
        json!({"tag":"vm", "account":"vm", "backend":"claude",
            "provider_options":["interrupt", null, {"force":false}]}),
    )
    .await;
    assert_eq!(interrupted["pane_id"], "vm:aab-1428");
    assert_eq!(interrupted["state"], "awaiting_input");
    assert_eq!(interrupted["detailed_state"], "awaiting_input_elicitation");
    assert_eq!(interrupted["ready"], false);

    // message_existing_agent returns immediately and resolves reply from push notification.
    let msg_pending = call_tool(
        &http,
        addr,
        &session,
        4,
        "message_existing_agent",
        json!({ "pane_id": "vm:aab-1428", "prompt": "Use the fallback query", "provider_options": "send-options" }),
    )
    .await;
    assert_eq!(msg_pending["pane_id"], "vm:aab-1428");
    let msg_id = msg_pending["request_id"].as_str().unwrap();
    let msg_res = wait_for_request(&http, addr, &session, msg_id).await;
    assert_eq!(msg_res["pane_id"], "vm:aab-1428");
    assert_eq!(msg_res["status"], "delivered");
    assert!(msg_res.get("reply").is_none());
    let history = call_tool(
        &http,
        addr,
        &session,
        41,
        "read_transcript",
        json!({"pane_id":msg_res["pane_id"],"role":"assistant","limit":1}),
    )
    .await;
    assert_eq!(
        history["records"][0]["text"],
        "Handled: Use the fallback query"
    );

    // start_new_agent on account "vm" creates a new provider session and sends prompt.
    let start_pending = call_tool(
        &http,
        addr,
        &session,
        5,
        "start_new_agent",
        json!({ "account": "vm", "prompt": "Investigate DEE-99", "tag":"project-a", "tags":["worker"], "provider_options": {"custom": [1, null, true]} }),
    )
    .await;
    let start_id = start_pending["request_id"].as_str().unwrap();
    let start_res = wait_for_request(&http, addr, &session, start_id).await;
    assert_eq!(start_res["pane_id"], "vm:started-2");
    assert_eq!(start_res["status"], "delivered");
    let history = call_tool(
        &http,
        addr,
        &session,
        42,
        "read_transcript",
        json!({"pane_id":start_res["pane_id"],"role":"assistant","limit":1}),
    )
    .await;
    assert_eq!(history["records"][0]["text"], "Handled: Investigate DEE-99");
    let started_overview = call_tool(
        &http,
        addr,
        &session,
        24,
        "get_work_overview",
        json!({"pane_id": "vm:started-2"}),
    )
    .await;
    assert!(
        started_overview["panes"][0]
            .get("provider_attributes")
            .is_none()
    );

    assert!(
        started_overview["panes"][0]["tags"]
            .as_array()
            .unwrap()
            .contains(&json!("project-a"))
    );
    assert!(
        started_overview["panes"][0]["tags"]
            .as_array()
            .unwrap()
            .contains(&json!("worker"))
    );

    // fork_agent forks vm:aab-1428 and sends prompt.
    let fork_pending = call_tool(
        &http,
        addr,
        &session,
        6,
        "fork_agent",
        json!({ "pane_id": "vm:aab-1428", "prompt": "Try alt fix", "provider_options": ["fork", 2] }),
    )
    .await;
    let fork_id = fork_pending["request_id"].as_str().unwrap();
    let fork_res = wait_for_request(&http, addr, &session, fork_id).await;
    assert!(
        fork_res["pane_id"]
            .as_str()
            .unwrap()
            .starts_with("vm:aab-1428-fork-")
    );
    assert_eq!(fork_res["status"], "delivered");
    let scoped_fork = call_tool(
        &http,
        addr,
        &session,
        61,
        "get_work_overview",
        json!({"pane_id": fork_res["pane_id"], "scope": "work"}),
    )
    .await;
    assert_eq!(
        scoped_fork["panes"][0]["pane_id"], fork_res["pane_id"],
        "{scoped_fork}"
    );

    // close_agent -> list_closed_agents -> recover_agent.
    let close_res = call_tool(
        &http,
        addr,
        &session,
        7,
        "close_agent",
        json!({ "pane_id": "vm:aab-1428", "provider_options": false }),
    )
    .await;
    assert_eq!(close_res["closed"], true);

    let closed = call_tool(&http, addr, &session, 8, "list_closed_agents", json!({})).await;
    assert_eq!(closed["agents"][0]["provider_attributes"], attributes);
    assert!(
        closed["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["grave_id"] == "vm:aab-1428"),
        "closed VM missing: {closed}"
    );

    let recovered = call_tool(
        &http,
        addr,
        &session,
        9,
        "recover_agent",
        json!({ "pane_id": "vm:aab-1428", "provider_options": null }),
    )
    .await;
    assert_eq!(recovered["pane_id"], "vm:aab-1428");
    assert_eq!(recovered["already_open"], false);
    assert_eq!(recovered["provider_attributes"], attributes);

    let scoped = call_tool(
        &http,
        addr,
        &session,
        91,
        "get_work_overview",
        json!({"pane_id": "vm:aab-1428", "scope": "work"}),
    )
    .await;
    assert_eq!(scoped["panes"][0]["pane_id"], "vm:aab-1428");

    // Options affect deduplication even when the prompt is unchanged.
    let different = call_tool(&http, addr, &session, 10, "message_existing_agent",
        json!({"pane_id": "vm:aab-1428", "prompt": "Use the fallback query", "provider_options": 99})).await;
    assert_ne!(different["request_id"], msg_pending["request_id"]);
    let different_result = wait_for_request(
        &http,
        addr,
        &session,
        different["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(different_result["status"], "delivered");
    let repeated = call_tool(&http, addr, &session, 11, "message_existing_agent",
        json!({"pane_id": "vm:aab-1428", "prompt": "Use the fallback query", "provider_options": 99})).await;
    assert_eq!(repeated["request_id"], different["request_id"]);

    // Validation remains the provider's job and its error reaches the caller.
    let rejected = call_tool(&http, addr, &session, 12, "message_existing_agent",
        json!({"pane_id": "vm:aab-1428", "prompt": "reject options", "provider_options": {"reject": true}})).await;
    let failed = wait_for_request(
        &http,
        addr,
        &session,
        rejected["request_id"].as_str().unwrap(),
    )
    .await;
    assert_eq!(failed["status"], "failed");
    assert!(
        failed.to_string().contains("provider rejected options"),
        "{failed}"
    );

    let calls: Vec<Value> =
        std::fs::read_to_string(env.config_dir.path().join("provider-calls.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    let mutations: Vec<_> = calls
        .iter()
        .filter(|call| {
            matches!(
                call["method"].as_str(),
                Some(
                    "sessions/start"
                        | "sessions/fork"
                        | "sessions/send"
                        | "sessions/interrupt"
                        | "sessions/close"
                        | "sessions/recover"
                )
            )
        })
        .collect();
    let expected = [
        (
            "sessions/interrupt",
            Some(json!(["interrupt", null, {"force":false}])),
        ),
        ("sessions/send", Some(json!("send-options"))),
        ("sessions/start", Some(json!({"custom": [1, null, true]}))),
        ("sessions/send", None),
        ("sessions/fork", Some(json!(["fork", 2]))),
        ("sessions/send", None),
        ("sessions/close", Some(json!(false))),
        ("sessions/recover", Some(Value::Null)),
        ("sessions/send", Some(json!(99))),
        ("sessions/send", Some(json!({"reject": true}))),
    ];
    assert_eq!(mutations.len(), expected.len(), "{mutations:?}");
    for (call, (method, options)) in mutations.iter().zip(expected) {
        assert_eq!(call["method"], method);
        assert_eq!(call["params"].get("options"), options.as_ref());
    }
    assert!(
        !calls
            .iter()
            .any(|call| call["method"] == "options/validate")
    );

    // The full MCP surface carries the same payload through all six operations.
    let (full_session, _) = post_mcp_at(
        &http,
        addr,
        None,
        json!({
            "jsonrpc": "2.0", "id": 20, "method": "initialize",
            "params": {"protocolVersion": "2025-11-25", "capabilities": {},
                "clientInfo": {"name": "provider-options-full", "version": "1"}}
        }),
        "/mcp/slopctl",
    )
    .await;
    let full_session = full_session.unwrap();
    for raw in [false, true] {
        let (_, listed) = post_mcp_at(
            &http,
            addr,
            Some(&full_session),
            json!({
                "jsonrpc": "2.0", "id": 25, "method": "tools/call",
                "params": {"name": "list_panes", "arguments": {"raw": raw}}
            }),
            "/mcp/slopctl",
        )
        .await;
        let panes = listed["result"]["structuredContent"]["panes"]
            .as_array()
            .unwrap();
        let pane = panes
            .iter()
            .find(|p| p["pane_id"] == "vm:aab-1428")
            .unwrap();
        assert_eq!(pane["provider_attributes"], attributes);
        let started = panes
            .iter()
            .find(|p| p["pane_id"] == "vm:started-2")
            .unwrap();
        assert!(started.get("provider_attributes").is_none());
    }
    let full_operations = [
        (
            "create_pane",
            json!({"account": "vm"}),
            "sessions/start",
            json!({"nested": [null, true]}),
        ),
        (
            "send_prompt",
            json!({"pane_id": "vm:aab-1428", "prompt": "full send"}),
            "sessions/send",
            json!("full-send"),
        ),
        (
            "interrupt_pane",
            json!({"pane_id": "vm:aab-1428"}),
            "sessions/interrupt",
            Value::Null,
        ),
        (
            "kill_pane",
            json!({"pane_id": "vm:aab-1428"}),
            "sessions/close",
            json!(false),
        ),
        // A provider can fork a sleeping source even when it has no live tags to inherit.
        (
            "fork_pane",
            json!({"pane_id": "vm:aab-1428"}),
            "sessions/fork",
            json!(["full-fork"]),
        ),
        (
            "revive_pane",
            json!({"target": "vm:aab-1428", "scope":"work"}),
            "sessions/recover",
            json!(123),
        ),
    ];
    for (name, args, _, options) in &full_operations {
        let mut args = args.clone();
        args["provider_options"] = options.clone();
        let (_, result) = post_mcp_at(
            &http,
            addr,
            Some(&full_session),
            json!({
                "jsonrpc": "2.0", "id": 21, "method": "tools/call",
                "params": {"name": name, "arguments": args}
            }),
            "/mcp/slopctl",
        )
        .await;
        assert!(result.get("error").is_none(), "{result}");
        assert_ne!(result["result"]["isError"], true, "{result}");
    }

    // Automatic selection applies options to start on creation, then send on reuse.
    for (prompt, options) in [
        ("auto start", json!({"auto": true})),
        ("auto reuse", json!([false])),
    ] {
        let (_, result) = post_mcp_at(&http, addr, Some(&full_session), json!({
            "jsonrpc": "2.0", "id": 22, "method": "tools/call",
            "params": {"name": "ask_or_tell_agent", "arguments": {
                "account": "vm", "tag": "options-automatic", "prompt": prompt, "provider_options": options
            }}
        }), "/mcp/slopctl").await;
        let request_id = result["result"]["structuredContent"]["request_id"]
            .as_str()
            .unwrap();
        let completed = wait_for_request(&http, addr, &session, request_id).await;
        assert_eq!(completed["status"], "delivered", "{completed}");
    }
    let later_calls: Vec<Value> =
        std::fs::read_to_string(env.config_dir.path().join("provider-calls.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .skip(calls.len())
            .collect();
    let later_mutations: Vec<_> = later_calls
        .iter()
        .filter(|call| {
            matches!(
                call["method"].as_str(),
                Some(
                    "sessions/start"
                        | "sessions/fork"
                        | "sessions/send"
                        | "sessions/interrupt"
                        | "sessions/close"
                        | "sessions/recover"
                )
            )
        })
        .collect();
    assert_eq!(later_mutations.len(), full_operations.len() + 3);
    for (call, (_, _, method, options)) in later_mutations.iter().zip(&full_operations) {
        assert_eq!(call["method"], *method);
        assert_eq!(call["params"].get("options"), Some(options));
    }
    assert_eq!(later_mutations[6]["method"], "sessions/start");
    assert_eq!(
        later_mutations[6]["params"]["options"],
        json!({"auto": true})
    );
    assert_eq!(later_mutations[7]["method"], "sessions/send");
    assert!(later_mutations[7]["params"].get("options").is_none());
    assert_eq!(later_mutations[8]["method"], "sessions/send");
    assert_eq!(later_mutations[8]["params"]["options"], json!([false]));

    // Subscribe to slopd://events/agents and verify provider-emitted Stop and awaiting_input
    // events arrive as native MCP notifications/resources/updated.
    let mut sse = http
        .post(format!("http://{addr}/mcp"))
        .header("Accept", "application/json, text/event-stream")
        .header("Mcp-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "subscriptions/listen")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 900,
            "method": "subscriptions/listen",
            "params": {
                "notifications": { "resourceSubscriptions": ["slopd://events/agents"] },
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientInfo": { "name": "provider-notif-test", "version": "1" },
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        }))
        .send()
        .await
        .unwrap();
    assert!(
        sse.status().is_success(),
        "subscribe status: {}",
        sse.status()
    );
    // Consume the initial acknowledgment frame.
    let ack_chunk = tokio::time::timeout(Duration::from_secs(5), sse.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ack_text = String::from_utf8_lossy(&ack_chunk);
    assert!(
        ack_text.contains("notifications/subscriptions/acknowledged"),
        "expected ack, got: {ack_text}"
    );

    // Trigger a provider turn on vm:aab-1428 which emits hook/Stop.
    let _ = call_tool(
        &http,
        addr,
        &session,
        10,
        "message_existing_agent",
        json!({ "pane_id": "vm:aab-1428", "prompt": "Notify via MCP resource" }),
    )
    .await;

    // Wait for notifications/resources/updated for slopd://events/agents.
    let mut buf = String::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if buf.contains("notifications/resources/updated") && buf.contains("slopd://events/agents")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "did not receive provider notification: {buf}"
        );
        let chunk = tokio::time::timeout(Duration::from_secs(5), sse.chunk())
            .await
            .unwrap()
            .unwrap()
            .expect("sse closed");
        buf.push_str(&String::from_utf8_lossy(&chunk));
    }

    // Read slopd://events/agents and verify the provider completed event carries metadata & reply.
    let (_, read_resp) = post_mcp(
        &http,
        addr,
        Some(&session),
        json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "resources/read",
            "params": { "uri": "slopd://events/agents" }
        }),
    )
    .await;
    let feed: Value =
        serde_json::from_str(read_resp["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    let provider_ev = feed["events"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|e| {
            e["kind"] == "completed"
                && e["pane_id"] == "vm:aab-1428"
                && e["reply"] == "Handled: Notify via MCP resource"
        })
        .unwrap_or_else(|| panic!("provider completed event missing in {feed}"));
    assert!(
        provider_ev["tags"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t == "slopd-mcp"),
        "{provider_ev}"
    );

    kill_slopd(slopd);
}
