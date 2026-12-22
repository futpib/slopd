use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use libslop::{Backend, PaneState};
use libsloptest::{TestEnv, build_bin, kill_slopd, sighup_pid, tempfile};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

fn mock_stdio_provider_script() -> &'static str {
    r#"#!/usr/bin/env python3
import json, os, sys

mode = os.environ.get("MOCK_MODE", "full")
sessions = {
    "worker-1": {
        "id": "worker-1",
        "created_at": 1700000000,
        "last_active": 1700000100,
        "session_id": "sess-worker-1",
        "tags": ["remote"],
        "state": "ready",
        "detailed_state": "ready",
        "working_dir": "/remote/work",
        "account": "fake",
        "backend": "claude",
        "title": "Remote worker 1",
        "provider_attributes": None,
    }
}
closed = {}
transcripts = {
    "worker-1": [
        {"cursor": 1, "event_type": "user", "payload": {"message": {"role": "user", "content": [{"type": "text", "text": "check status"}]}}},
        {"cursor": 2, "event_type": "assistant", "payload": {"message": {"role": "assistant", "content": [{"type": "text", "text": "all green"}]}}},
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
    method = msg.get("method")
    params = msg.get("params") or {}
    if mid is None:
        continue
    log_path = os.environ.get("MOCK_LOG")
    if log_path:
        with open(log_path, "a") as log:
            log.write(json.dumps(msg) + "\n")
    if params.get("options") == {"reject": True}:
        emit({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "provider rejected options"}})
        continue
    if method == "initialize":
        caps = {
            "list": True,
            "transcript": True,
            "send": mode == "full",
            "interrupt": mode == "full",
            "close": mode == "full",
            "start": mode == "full",
            "fork": mode == "full",
            "closed": True,
            "recover": mode == "full",
            "tags": True,
            "events": True,
        }
        emit({"jsonrpc": "2.0", "id": mid, "result": {
            "protocolVersion": "1",
            "name": "mock-stdio-provider",
            "version": "0.1.0",
            "capabilities": caps,
            **({"tools": [
                {"name": "echo", "description": "Echo arguments"},
                {"name": "wake", "description": "Wake a session"},
                {"name": "wake", "description": "Ambiguous duplicate"},
                {"name": "other.echo", "description": "Invalid namespace"},
            ]} if mode == "full" else {}),
        }})
    elif method == "tools/call":
        if params.get("arguments") == "reject":
            emit({"jsonrpc": "2.0", "id": mid, "error": {"code": -32000, "message": "tool refused input"}})
        else:
            emit({"jsonrpc": "2.0", "id": mid, "result": params.get("arguments", "omitted")})
    elif method == "sessions/list":
        emit({"jsonrpc": "2.0", "id": mid, "result": {"sessions": list(sessions.values())}})
    elif method == "sessions/transcript":
        sid = params["id"]
        recs = list(transcripts.get(sid, []))
        before = params.get("before_cursor")
        if before is not None:
            recs = [r for r in recs if r["cursor"] < before]
        limit = params.get("limit", 500)
        recs = recs[-limit:]
        emit({"jsonrpc": "2.0", "id": mid, "result": {"records": recs}})
    elif method == "sessions/send":
        sid = params["id"]
        prompt = params["prompt"]
        if sid not in sessions:
            emit({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": f"unknown session {sid}"}})
            continue
        recs = transcripts.setdefault(sid, [])
        c1 = (recs[-1]["cursor"] if recs else 0) + 1
        c2 = c1 + 1
        recs.append({"cursor": c1, "event_type": "user", "payload": {"message": {"role": "user", "content": [{"type": "text", "text": prompt}]}}})
        reply = f"echo: {prompt}"
        recs.append({"cursor": c2, "event_type": "assistant", "payload": {"message": {"role": "assistant", "content": [{"type": "text", "text": reply}]}}})
        emit({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
        emit({"jsonrpc": "2.0", "method": "notifications/event", "params": {
            "id": sid, "source": "transcript", "event_type": "assistant", "cursor": c2,
            "payload": recs[-1]["payload"],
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
        remove = params.get("remove", False)
        if sid in sessions:
            tags = sessions[sid].setdefault("tags", [])
            if remove:
                sessions[sid]["tags"] = [t for t in tags if t != tag]
            elif tag not in tags:
                tags.append(tag)
        emit({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif method == "sessions/start":
        sid = f"worker-{next_n}"
        next_n += 1
        sessions[sid] = {
            "id": sid,
            "created_at": 1700000200,
            "last_active": 1700000200,
            "session_id": f"sess-{sid}",
            "tags": [],
            "state": "ready",
            "detailed_state": "ready",
            "working_dir": params.get("working_dir") or "/remote/new",
            "account": params.get("account") or "fake",
            "backend": params.get("backend") or "claude",
            "title": f"Started {sid}",
        }
        transcripts[sid] = []
        emit({"jsonrpc": "2.0", "id": mid, "result": {"id": sid}})
    elif method == "sessions/fork":
        src = params["id"]
        sid = f"{src}-fork-{next_n}"
        next_n += 1
        sessions[sid] = dict(sessions[src], id=sid, session_id=f"sess-{sid}", title=f"Fork of {src}")
        transcripts[sid] = list(transcripts.get(src, []))
        emit({"jsonrpc": "2.0", "id": mid, "result": {"id": sid, "session_id": f"sess-{sid}"}})
    elif method == "sessions/close":
        sid = params["id"]
        sess = sessions.pop(sid, None)
        if sess is None:
            emit({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": f"unknown session {sid}"}})
            continue
        closed[sid] = {"grave_id": sid, "destroyed_at": 1700000500, "cause": "closed", "session": sess}
        emit({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
        emit({"jsonrpc": "2.0", "method": "notifications/event", "params": {
            "id": sid, "source": "slopd", "event_type": "PaneDestroyed", "payload": {"cause": "closed"},
        }})
    elif method == "sessions/list_closed":
        emit({"jsonrpc": "2.0", "id": mid, "result": {"entries": list(closed.values())}})
    elif method == "sessions/recover":
        target = params["target"]
        entry = closed.pop(target, None)
        if entry is None:
            emit({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": f"unknown grave {target}"}})
            continue
        sessions[target] = entry["session"]
        emit({"jsonrpc": "2.0", "id": mid, "result": {"id": target, "grave_id": target}})
    else:
        emit({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": f"unknown method {method}"}})
"#
}

async fn connect_client(
    env: &TestEnv,
) -> libslopctl::Client<tokio::net::unix::OwnedReadHalf, tokio::net::unix::OwnedWriteHalf> {
    let sock = env.runtime_dir.path().join("slopd/slopd.sock");
    let stream = tokio::net::UnixStream::connect(&sock).await.unwrap();
    let (r, w) = stream.into_split();
    libslopctl::Client::new(r, w)
}

async fn wait_for_pane(env: &TestEnv, pane_id: &str, timeout: Duration) -> libslop::PaneInfo {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut client = connect_client(env).await;
        if let Ok(panes) = client.ps().await
            && let Some(p) = panes.into_iter().find(|p| p.pane_id == pane_id)
        {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for pane {pane_id}");
}

#[tokio::test]
async fn stdio_provider_full_lifecycle_and_watch_only_gating() {
    build_bin("slopd");
    build_bin("slopctl");
    let Some(env) = TestEnv::new(None) else {
        return;
    };

    let script_path = env.config_dir.path().join("mock-provider.py");
    std::fs::write(&script_path, mock_stdio_provider_script()).unwrap();
    let fake_claude_dir = env.config_dir.path().join("scratch-claude");
    std::fs::create_dir_all(&fake_claude_dir).unwrap();

    let cfg = format!(
        r#"claude_config_dir = {claude:?}

[tmux]
socket = {tmux:?}

[providers.fake]
command = ["python3", {script:?}]
default_tags = ["slopd-mcp"]
env = {{ MOCK_MODE = "full", MOCK_LOG = {log:?} }}

[providers.readonly]
command = ["python3", {script:?}]
env = {{ MOCK_MODE = "watch" }}

[accounts.fake]
backend = "claude"
provider = "fake"
"#,
        claude = fake_claude_dir.to_str().unwrap(),
        tmux = env.tmux.socket.to_str().unwrap(),
        script = script_path.to_str().unwrap(),
        log = env.config_dir.path().join("provider-calls.jsonl"),
    );
    std::fs::write(env.config_dir.path().join("slopd/config.toml"), cfg).unwrap();

    let slopd = env.spawn_slopd();

    // 1. Ps surfaces sessions from both stdio providers with merged tags.
    let pane = wait_for_pane(&env, "fake:worker-1", Duration::from_secs(5)).await;
    assert_eq!(pane.account, "fake");
    assert_eq!(pane.backend, Backend::Claude);
    assert_eq!(pane.state, PaneState::Ready);
    assert_eq!(pane.pane_title.as_deref(), Some("Remote worker 1"));
    assert_eq!(pane.provider_attributes, Some(Value::Null));
    assert!(pane.tags.contains(&"remote".to_string()));
    assert!(pane.tags.contains(&"slopd-mcp".to_string()));

    let ro_pane = wait_for_pane(&env, "readonly:worker-1", Duration::from_secs(5)).await;
    assert_eq!(ro_pane.pane_id, "readonly:worker-1");

    let output = env.slopctl(&["ps", "--json"]);
    assert!(output.status.success(), "{:?}", output);
    let panes: Vec<Value> = serde_json::from_slice(&output.stdout).unwrap();
    let listed = panes
        .iter()
        .find(|pane| pane["pane_id"] == "fake:worker-1")
        .unwrap();
    assert_eq!(listed.get("provider_attributes"), Some(&Value::Null));

    let mut client = connect_client(&env).await;

    // Only unique names advertised on this provider connection are callable.
    let output = env.slopctl(&["provider", "list", "--json"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({
            "fake": [{"name": "echo", "description": "Echo arguments"}]
        })
    );
    let output = env.slopctl(&["provider", "list"]);
    assert_eq!(output.stdout, b"fake\techo\tEcho arguments\n");
    let output = env.slopctl(&["provider", "call", "fake:worker-1", "echo"]);
    assert_eq!(output.stdout, b"\"omitted\"\n");
    for input in [
        Value::Null,
        json!(-1),
        json!(false),
        json!([{"id":"other"}, null]),
        json!("{text}"),
    ] {
        let output = env.slopctl(&[
            "provider",
            "call",
            "fake:worker-1",
            "echo",
            &input.to_string(),
        ]);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            input
        );
    }
    for (pane, name) in [
        ("%1", "echo"),
        ("readonly:worker-1", "echo"),
        ("fake:worker-1", "wake"),
        ("fake:worker-1", "other.echo"),
        ("fake:worker-1", "sessions/close"),
    ] {
        let output = env.slopctl(&["provider", "call", pane, name]);
        assert!(!output.status.success(), "{pane} {name}: {output:?}");
    }
    let output = env.slopctl(&["provider", "call", "fake:worker-1", "echo", "\"reject\""]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("tool refused input"));

    // 2. Watch-only provider rejects mutating RPCs with a clear capability error.
    let ro_err = client
        .send_prompt("readonly:worker-1".into(), "hi".into(), 10, false)
        .await
        .unwrap_err();
    assert!(
        ro_err.to_string().contains("does not support send"),
        "unexpected error: {ro_err}"
    );

    // 3. ReadTranscript returns structured records.
    let records = client
        .read_transcript("fake:worker-1".into(), None, 20)
        .await
        .unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].pane_id.as_deref(), Some("fake:worker-1"));
    assert_eq!(records[1].event_type, "assistant");

    // 4. Subscribe receives push notifications from provider on send.
    let mut sub_client = connect_client(&env).await;
    let mut sub = sub_client
        .subscribe(vec![libslop::EventFilter {
            source: Some("hook".into()),
            event_type: Some("Stop".into()),
            pane_id: Some("fake:worker-1".into()),
            ..Default::default()
        }])
        .await
        .unwrap();

    client
        .send_prompt("fake:worker-1".into(), "hello vm".into(), 10, false)
        .await
        .unwrap();

    let item = tokio::time::timeout(Duration::from_secs(3), sub.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let libslopctl::SubscriptionItem::Record(ev) = item else {
        panic!("expected Record");
    };
    assert_eq!(ev.pane_id.as_deref(), Some("fake:worker-1"));
    assert_eq!(
        ev.payload
            .get("last_assistant_message")
            .and_then(Value::as_str),
        Some("echo: hello vm")
    );

    // 5. Tag, interrupt, start (via provider-backed account), and fork.
    client
        .tag("fake:worker-1".into(), "pinned".into())
        .await
        .unwrap();
    let tags = client.tags("fake:worker-1".into()).await.unwrap();
    assert!(tags.contains(&"pinned".to_string()));

    client.interrupt("fake:worker-1".into()).await.unwrap();

    let started = client
        .run_with_tags(
            None,
            vec![],
            Some(PathBuf::from("/remote/proj")),
            vec![],
            Some("fake".into()),
            None,
            vec!["start-tag".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(started, "fake:worker-2");
    let started_pane = wait_for_pane(&env, &started, Duration::from_secs(3)).await;
    assert!(started_pane.tags.contains(&"start-tag".into()));
    assert_eq!(started_pane.provider_attributes, None);
    assert!(
        serde_json::to_value(started_pane)
            .unwrap()
            .get("provider_attributes")
            .is_none()
    );

    let (forked_pane, forked_sess) = client
        .fork_with_tags(
            "fake:worker-1".into(),
            None,
            vec![],
            vec![],
            vec!["fork-tag".into()],
            None,
        )
        .await
        .unwrap();
    assert!(forked_pane.starts_with("fake:worker-1-fork-"));
    assert!(!forked_sess.is_empty());
    assert!(
        wait_for_pane(&env, &forked_pane, Duration::from_secs(3))
            .await
            .tags
            .contains(&"fork-tag".into())
    );

    // 6. Close -> appears in graveyard -> revive recovers it.
    client.kill("fake:worker-1".into()).await.unwrap();
    let (graves, _) = client
        .graveyard_page(None, 50, libslop::GraveyardFilter::default(), None)
        .await
        .unwrap();
    let grave = graves
        .iter()
        .find(|g| g.grave_id == "fake:worker-1")
        .expect("closed provider session missing from graveyard");
    assert_eq!(grave.pane.pane_id, "fake:worker-1");
    assert_eq!(grave.pane.provider_attributes, Some(Value::Null));

    let (revived_pane, revived_grave) = client
        .revive_with_tags(
            Some("fake:worker-1".into()),
            None,
            vec![],
            vec!["recover-tag".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(revived_pane, "fake:worker-1");
    assert_eq!(revived_grave, "fake:worker-1");

    let back = wait_for_pane(&env, "fake:worker-1", Duration::from_secs(3)).await;
    assert_eq!(back.pane_id, "fake:worker-1");
    assert!(back.tags.contains(&"recover-tag".into()));
    assert_eq!(back.provider_attributes, Some(Value::Null));

    // CLI accepts any JSON shape and forwards it to the corresponding RPC.
    let operations = [
        (
            vec!["run", "--account", "fake", "--no-wait"],
            "sessions/start",
            json!({"arbitrary": [1, null, {"nested": true}]}),
        ),
        (
            vec!["fork", "fake:worker-1", "--no-wait"],
            "sessions/fork",
            json!(["custom", 7]),
        ),
        (
            vec!["send", "fake:worker-1", "with options"],
            "sessions/send",
            json!("opaque"),
        ),
        (
            vec!["interrupt", "fake:worker-1"],
            "sessions/interrupt",
            Value::Null,
        ),
        (
            vec!["kill", "fake:worker-1"],
            "sessions/close",
            json!(false),
        ),
        (
            vec!["revive", "fake:worker-1"],
            "sessions/recover",
            json!(42),
        ),
    ];
    for (args, _, options) in &operations {
        let options = options.to_string();
        let mut args = args.clone();
        args.extend(["--provider-options", options.as_str()]);
        let output = env.slopctl_raw(&args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let invalid = env.slopctl_raw(&[
        "send",
        "fake:worker-1",
        "invalid",
        "--provider-options",
        "{invalid",
    ]);
    assert!(!invalid.status.success());

    // Fan-out works in both direct and subscription-multiplexed client modes.
    client
        .tag("fake:worker-1".into(), "options-test".into())
        .await
        .unwrap();
    let filters = vec![("tag".into(), "options-test".into())];
    let direct = client
        .send_filtered_with_options(
            &filters,
            "direct",
            &libslopctl::SelectMode::All,
            10,
            false,
            Some(Value::Null),
        )
        .await
        .unwrap();
    let multiplexed = sub_client
        .send_filtered_with_options(
            &filters,
            "multiplexed",
            &libslopctl::SelectMode::All,
            10,
            false,
            Some(json!(true)),
        )
        .await
        .unwrap();

    assert!(!direct.is_empty());
    assert_eq!(direct.len(), multiplexed.len());

    let rejected = client
        .send_prompt_with_options(
            "fake:worker-1".into(),
            "reject".into(),
            10,
            false,
            Some(json!({"reject": true})),
        )
        .await
        .unwrap_err();
    assert!(
        rejected.to_string().contains("provider rejected options"),
        "{rejected}"
    );

    let calls: Vec<Value> =
        std::fs::read_to_string(env.config_dir.path().join("provider-calls.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    let with_options: Vec<_> = calls
        .iter()
        .filter(|call| call["params"].get("options").is_some())
        .collect();
    let tools: Vec<_> = calls
        .iter()
        .filter(|c| c["method"] == "tools/call")
        .collect();
    assert_eq!(tools.len(), 7);
    assert_eq!(
        tools[0]["params"],
        json!({"name": "echo", "id": "worker-1"})
    );
    assert_eq!(tools[1]["params"].get("arguments"), Some(&Value::Null));
    assert_eq!(
        with_options.len(),
        operations.len() + direct.len() + multiplexed.len() + 1
    );
    for (call, (_, method, options)) in with_options.iter().zip(&operations) {
        assert_eq!(call["method"], *method);
        assert_eq!(call["params"]["options"], *options);
        // Calls made through the old API still omit the field entirely.
        assert!(
            calls
                .iter()
                .any(|old| old["method"] == *method && old["params"].get("options").is_none())
        );
    }
    for call in &with_options[6..6 + direct.len()] {
        assert_eq!(call["params"].get("options"), Some(&Value::Null));
    }
    for call in &with_options[6 + direct.len()..with_options.len() - 1] {
        assert_eq!(call["params"]["options"], true);
    }
    assert!(
        !calls
            .iter()
            .any(|call| call["method"] == "options/validate")
    );

    kill_slopd(slopd);
}

#[tokio::test]
async fn unix_socket_provider_and_sighup_hot_reload() {
    build_bin("slopd");
    build_bin("slopctl");
    let Some(env) = TestEnv::new(None) else {
        return;
    };

    let sock_dir = tempfile::tempdir().unwrap();
    let sock_path = sock_dir.path().join("provider.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    // Spawn an in-process Unix-socket provider speaking slopd-provider/1.
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (r, mut w) = stream.into_split();
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                // On notifications/initialized, push a live DetailedStateChange event.
                if msg.get("method").and_then(Value::as_str) == Some("notifications/initialized") {
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "notifications/event",
                        "params": {
                            "id": "sock-1",
                            "source": "slopd",
                            "event_type": "DetailedStateChange",
                            "payload": { "detailed_state": "awaiting_input_elicitation", "state": "awaiting_input" }
                        }
                    });
                    w.write_all(notif.to_string().as_bytes()).await.unwrap();
                    w.write_all(b"\n").await.unwrap();
                    w.flush().await.unwrap();
                }
                continue;
            };
            let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
            let resp = match method {
                "initialize" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": "1",
                        "name": "mock-sock-provider",
                        "version": "0.1.0",
                        "tools": [{"name": "wake", "description": "Wake a session"}],
                        "capabilities": { "list": true, "transcript": true, "events": true }
                    }
                }),
                "sessions/list" => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "sessions": [{
                            "id": "sock-1",
                            "created_at": 1700001000,
                            "last_active": 1700001000,
                            "state": "awaiting_input",
                            "detailed_state": "awaiting_input_elicitation",
                            "title": "Socket worker"
                        }]
                    }
                }),
                _ => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": "unsupported" }
                }),
            };
            w.write_all(resp.to_string().as_bytes()).await.unwrap();
            w.write_all(b"\n").await.unwrap();
            w.flush().await.unwrap();
        }
    });

    // Start slopd with NO providers first, then add [providers.sock] via SIGHUP!
    let fake_claude_dir = env.config_dir.path().join("scratch-claude");
    std::fs::create_dir_all(&fake_claude_dir).unwrap();
    let cfg_path = env.config_dir.path().join("slopd/config.toml");
    let base_cfg = format!(
        "claude_config_dir = {:?}\n\n[tmux]\nsocket = {:?}\n",
        fake_claude_dir.to_str().unwrap(),
        env.tmux.socket.to_str().unwrap(),
    );
    std::fs::write(&cfg_path, &base_cfg).unwrap();

    let slopd = env.spawn_slopd();

    // Subscribe before reload so we catch the socket provider's push event.
    let mut sub_client = connect_client(&env).await;
    assert!(sub_client.provider_tools().await.unwrap().is_empty());
    let mut sub = sub_client
        .subscribe(vec![libslop::EventFilter {
            source: Some("slopd".into()),
            event_type: Some("DetailedStateChange".into()),
            pane_id: Some("sock:sock-1".into()),
            ..Default::default()
        }])
        .await
        .unwrap();

    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .open(&cfg_path)
        .unwrap();
    writeln!(
        f,
        "\n[providers.sock]\nsocket = {:?}\ndefault_tags = [\"slopd-mcp\"]\n",
        sock_path.to_str().unwrap()
    )
    .unwrap();
    drop(f);

    sighup_pid(slopd.id());

    let item = tokio::time::timeout(Duration::from_secs(5), sub.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let libslopctl::SubscriptionItem::Record(ev) = item else {
        panic!("expected Record");
    };
    assert_eq!(ev.pane_id.as_deref(), Some("sock:sock-1"));

    let pane = wait_for_pane(&env, "sock:sock-1", Duration::from_secs(5)).await;
    assert_eq!(pane.state, PaneState::AwaitingInput);
    assert_eq!(pane.pane_title.as_deref(), Some("Socket worker"));
    assert!(pane.tags.contains(&"slopd-mcp".to_string()));
    assert_eq!(
        sub_client.provider_tools().await.unwrap()["sock"][0].name,
        "wake"
    );

    std::fs::write(&cfg_path, &base_cfg).unwrap();
    sighup_pid(slopd.id());
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sub_client.provider_tools().await.unwrap().is_empty() {
        assert!(
            Instant::now() < deadline,
            "removed provider still advertised"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        sub_client
            .call_provider_tool("sock:sock-1".into(), "wake".into(), None)
            .await
            .is_err()
    );

    kill_slopd(slopd);
    server.abort();
}
