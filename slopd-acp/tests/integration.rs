use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use libsloptest::{TestEnv, build_bin, cargo_bin, kill_child, kill_slopd};
use serde_json::{Value, json};

#[path = "integration/pool_failover.rs"]
mod pool_failover;

struct Harness {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    receiver: mpsc::Receiver<Value>,
}

impl Harness {
    fn spawn(socket: &std::path::Path, adapter_args: &[&str]) -> Self {
        Self::spawn_with_env(socket, adapter_args, &[])
    }

    fn spawn_with_env(
        socket: &std::path::Path,
        adapter_args: &[&str],
        adapter_env: &[(&str, &str)],
    ) -> Self {
        let mut command = Command::new(cargo_bin("slopd-acp"));
        command
            .args(["--socket", socket.to_str().unwrap()])
            .args(adapter_args)
            .env("SLOPD_TEST_ACP_SETTLE_MS", "50")
            .envs(adapter_env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().expect("spawn slopd-acp");
        let stdin = child.stdin.take().expect("adapter stdin");
        let stdout = child.stdout.take().expect("adapter stdout");
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                let value = serde_json::from_str(&line)
                    .unwrap_or_else(|error| panic!("invalid ACP output {line:?}: {error}"));
                if sender.send(value).is_err() {
                    break;
                }
            }
        });
        Self {
            child: Some(child),
            stdin: Some(stdin),
            receiver,
        }
    }

    fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().expect("adapter stdin is closed");
        serde_json::to_writer(&mut *stdin, &message).unwrap();
        stdin.write_all(b"\n").unwrap();
        stdin.flush().unwrap();
    }

    fn receive(&self) -> Value {
        self.receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("timed out waiting for ACP output")
    }

    fn response(&self, id: u64, notifications: &mut Vec<Value>) -> Value {
        loop {
            let message = self.receive();
            if message.get("id").and_then(Value::as_u64) == Some(id) {
                return message;
            }
            notifications.push(message);
        }
    }

    fn close_stdin_and_wait(mut self) {
        drop(self.stdin.take());
        let mut child = self.child.take().expect("adapter child");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match child.try_wait().expect("wait for slopd-acp") {
                Some(status) => {
                    assert!(status.success(), "slopd-acp exited with {status}");
                    return;
                }
                None if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                None => {
                    kill_child(child);
                    panic!("slopd-acp did not exit after stdin closed");
                }
            }
        }
    }

    fn kill_hard(mut self) {
        drop(self.stdin.take());
        let mut child = self.child.take().expect("adapter child");
        child.kill().expect("SIGKILL slopd-acp");
        child.wait().expect("wait for killed slopd-acp");
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(child) = self.child.take() {
            kill_child(child);
        }
    }
}

struct Daemon(Option<Child>);

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Some(child) = self.0.take() {
            kill_slopd(child);
        }
    }
}

fn initialize(harness: &mut Harness) {
    let mut notifications = Vec::new();
    harness.send(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": 2,
            "clientCapabilities": {},
            "clientInfo": {
                "name": "acp-client",
                "version": "test"
            }
        },
    }));
    let initialized = harness.response(1, &mut notifications);
    assert_eq!(initialized["result"]["protocolVersion"], 2);
    assert_eq!(initialized["result"]["agentInfo"]["name"], "slopd-acp");
    assert_eq!(
        initialized["result"]["_meta"]["steering"]["supported"],
        true
    );
    assert_eq!(
        initialized["result"]["agentCapabilities"]["loadSession"],
        false
    );
    assert!(
        initialized["result"]["agentCapabilities"]["sessionCapabilities"]["resume"].is_object()
    );
    assert!(initialized["result"]["agentCapabilities"]["sessionCapabilities"]["list"].is_object());
    assert!(
        initialized["result"]["agentCapabilities"]["sessionCapabilities"]["delete"].is_object()
    );
    assert!(initialized["result"]["agentCapabilities"]["sessionCapabilities"]["close"].is_object());
}

fn new_session(harness: &mut Harness, cwd: &std::path::Path, system_prompt: &str) -> String {
    new_session_with_tags(harness, cwd, system_prompt, &[])
}

fn new_session_with_tags(
    harness: &mut Harness,
    cwd: &std::path::Path,
    system_prompt: &str,
    tags: &[&str],
) -> String {
    let mut notifications = Vec::new();
    harness.send(json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "session/new",
        "params": {
            "cwd": cwd,
            "mcpServers": [],
            "systemPrompt": system_prompt,
            "_meta": {
                "sessionTitle": "slopd ACP integration test",
                "slopd": {"tags": tags}
            }
        },
    }));
    let created = harness.response(2, &mut notifications);
    let session_id = created["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("session/new did not return a session id: {created}"))
        .to_string();
    let opaque_id = session_id.strip_prefix("slopd:").expect("slopd session id");
    uuid::Uuid::parse_str(opaque_id).expect("new ACP sessions should use durable UUID IDs");
    session_id
}

fn prompt(
    harness: &mut Harness,
    request_id: u64,
    session_id: &str,
    text: &str,
) -> (Value, Vec<Value>) {
    let mut notifications = Vec::new();
    harness.send(json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": text }],
        },
    }));
    let response = harness.response(request_id, &mut notifications);
    (response, notifications)
}

fn resume_session(
    harness: &mut Harness,
    request_id: u64,
    session_id: &str,
    cwd: &std::path::Path,
) -> Value {
    let mut notifications = Vec::new();
    harness.send(json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/resume",
        "params": {
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": [],
        },
    }));
    harness.response(request_id, &mut notifications)
}

fn list_sessions(harness: &mut Harness, request_id: u64) -> Vec<Value> {
    let mut notifications = Vec::new();
    harness.send(json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/list",
        "params": {},
    }));
    harness
        .response(request_id, &mut notifications)
        .pointer("/result/sessions")
        .and_then(Value::as_array)
        .expect("session/list result")
        .clone()
}

fn close_session(harness: &mut Harness, request_id: u64, session_id: &str) -> Value {
    let mut notifications = Vec::new();
    harness.send(json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/close",
        "params": { "sessionId": session_id },
    }));
    harness.response(request_id, &mut notifications)
}

fn delete_session(harness: &mut Harness, request_id: u64, session_id: &str) -> Value {
    let mut notifications = Vec::new();
    harness.send(json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "method": "session/delete",
        "params": { "sessionId": session_id },
    }));
    harness.response(request_id, &mut notifications)
}

fn streamed_text(notifications: &[Value]) -> String {
    notifications
        .iter()
        .filter(|message| {
            message
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("agent_message_chunk")
        })
        .filter_map(|message| {
            message
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect()
}

fn session_pane_id(env: &TestEnv, session_id: &str) -> String {
    let encoded = session_id
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let tag = format!("acp-session-{encoded}");
    panes(env)
        .into_iter()
        .find(|pane| pane.tags.iter().any(|candidate| candidate == &tag))
        .map(|pane| pane.pane_id)
        .unwrap_or_else(|| panic!("no live pane carries the durable session tag {tag}"))
}

fn panes(env: &TestEnv) -> Vec<libslop::PaneInfo> {
    serde_json::from_slice(&env.slopctl(&["ps", "--json"]).stdout).unwrap()
}

fn wait_for_pane_count(env: &TestEnv, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let count = panes(env).len();
        if count == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected} pane(s); found {count}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn local_acp_session_streams_a_turn_and_cancels_the_next_one() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_claude");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_claude");
    let slopctl = cargo_bin("slopctl");
    let claude_config = libsloptest::tempfile::tempdir().unwrap();
    let claude_config_path = claude_config.path().to_path_buf();
    let Some(env) = TestEnv::new_full(
        Some(&[mock.to_str().unwrap()]),
        Some(slopctl.to_str().unwrap()),
        Some(&claude_config_path),
    ) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(&env.socket_path(), &[]);
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "SYSTEM_CANARY");

    let (completed, mut notifications) = prompt(&mut harness, 3, &session_id, "USER_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let streamed = streamed_text(&notifications);
    assert!(streamed.contains("SYSTEM_CANARY"), "streamed: {streamed}");
    assert!(streamed.contains("USER_CANARY"), "streamed: {streamed}");
    assert!(notifications.iter().any(|message| {
        message
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("agent_message_chunk")
            && message
                .pointer("/params/update/messageId")
                .and_then(Value::as_str)
                .is_some()
    }));

    notifications.clear();
    harness.send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "::mock busy 10s" }],
        },
    }));
    // mock_claude writes its assistant record before entering the simulated
    // long-running tool, proving the prompt was accepted before cancellation.
    let first_update = harness.receive();
    assert_eq!(first_update["method"], "session/update");
    harness.send(json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id },
    }));
    let cancelled = harness.response(4, &mut notifications);
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");

    drop(harness);
}

#[test]
fn codex_acp_session_streams_a_complete_turn() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(&env.socket_path(), &["--account", "acp-codex"]);
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "CODEX_SYSTEM_CANARY");
    let (completed, notifications) = prompt(&mut harness, 3, &session_id, "CODEX_USER_CANARY");

    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let streamed = streamed_text(&notifications);
    assert!(
        streamed.contains("mock response:"),
        "Codex assistant response was not streamed: {streamed}"
    );
    assert!(
        streamed.contains("CODEX_SYSTEM_CANARY"),
        "Codex system prompt was not delivered: {streamed}"
    );
    assert!(
        streamed.contains("CODEX_USER_CANARY"),
        "Codex user prompt was not delivered: {streamed}"
    );

    let pane_id = session_pane_id(&env, &session_id);
    let native_session_id = panes(&env)
        .into_iter()
        .find(|pane| pane.pane_id == pane_id)
        .and_then(|pane| pane.session_id)
        .expect("Codex pane should be bound before the helper test");
    let (completed, notifications) = prompt(&mut harness, 4, &session_id, "FOREIGN_HELPER_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    assert!(notifications.iter().any(|message| {
        message
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("agent_thought_chunk")
            && message
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some("I am still working after the helper runs.")
    }));
    assert!(
        streamed_text(&notifications).contains("main session finished"),
        "the foreign helper ended the ACP turn before the main answer: {notifications:?}"
    );
    let pane = panes(&env)
        .into_iter()
        .find(|pane| pane.pane_id == pane_id)
        .expect("main Codex pane should survive the helper lifecycle");
    assert_eq!(pane.session_id.as_deref(), Some(native_session_id.as_str()));
}

#[test]
fn codex_acp_waits_for_transient_retry_and_reports_terminal_failure() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex-failures]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(&env.socket_path(), &["--account", "acp-codex-failures"]);
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "");

    let (completed, notifications) = prompt(&mut harness, 3, &session_id, "FAIL_CAPACITY_ONCE");
    assert_eq!(completed["result"]["stopReason"], "end_turn", "{completed}");
    assert_eq!(streamed_text(&notifications), "mock response: continue");

    let (recovered, notifications) = prompt(&mut harness, 4, &session_id, "FAIL_USAGE_LIMIT_ONCE");
    assert_eq!(recovered["result"]["stopReason"], "end_turn", "{recovered}");
    assert_eq!(streamed_text(&notifications), "mock response: continue");

    let (failed, notifications) = prompt(&mut harness, 5, &session_id, "FAIL_AUTHENTICATION");
    assert!(notifications.is_empty(), "{notifications:?}");
    assert!(
        failed["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("authentication_error")
                && message.contains("Authentication failed")),
        "{failed}"
    );
}

#[test]
fn grok_acp_session_preserves_native_updates_for_a_complete_turn() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_grok");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_grok");
    let slopctl = cargo_bin("slopctl");
    let grok_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-grok]\nbackend = \"grok\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        grok_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-grok", "--backend", "grok"],
    );
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "GROK_SYSTEM_CANARY");
    let (completed, notifications) = prompt(&mut harness, 3, &session_id, "GROK_USER_CANARY");

    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let streamed = streamed_text(&notifications);
    assert!(
        streamed.contains("mock response:"),
        "notifications: {notifications:?}"
    );
    assert!(
        streamed.contains("GROK_SYSTEM_CANARY"),
        "streamed: {streamed}"
    );
    assert!(
        streamed.contains("GROK_USER_CANARY"),
        "streamed: {streamed}"
    );
    assert!(notifications.iter().any(|message| {
        message
            .pointer("/params/update/_meta/eventId")
            .and_then(Value::as_str)
            .is_some()
    }));

    let (completed, notifications) = prompt(&mut harness, 4, &session_id, "::mock tool");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    assert!(
        notifications.iter().any(|message| {
            message
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("tool_call")
                && message
                    .pointer("/params/update/rawInput/command")
                    .and_then(Value::as_str)
                    == Some("cargo test --workspace")
        }),
        "native Grok tool update was projected or lost: {notifications:?}"
    );

    let (completed, notifications) = prompt(&mut harness, 5, &session_id, "::mock subagent normal");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    assert!(
        notifications.iter().any(|message| {
            message.get("method").and_then(Value::as_str) == Some("_x.ai/session/update")
                && message
                    .pointer("/params/update/sessionUpdate")
                    .and_then(Value::as_str)
                    == Some("subagent_spawned")
                && message.pointer("/params/sessionId").and_then(Value::as_str)
                    == Some(session_id.as_str())
        }),
        "native xAI method or logical session identity was lost: {notifications:?}"
    );

    harness.send(json!({
        "jsonrpc": "2.0",
        "id": 6,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "::mock active-no-cancel-hook" }],
        },
    }));
    let first_update = harness.receive();
    assert_eq!(first_update["method"], "session/update");
    harness.send(json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id },
    }));
    let mut cancellation_updates = Vec::new();
    let cancelled = harness.response(6, &mut cancellation_updates);
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");
}

#[test]
fn generic_steering_reuses_the_existing_codex_pane() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(&env.socket_path(), &["--account", "acp-codex"]);
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "");
    let pane_id = session_pane_id(&env, &session_id);

    harness.send(json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "::mock active" }],
        },
    }));

    let deadline = Instant::now() + Duration::from_secs(5);
    while env.pane_state(&pane_id).1 != libslop::PaneDetailedState::BusyProcessing {
        assert!(Instant::now() < deadline, "mock turn never became active");
        std::thread::sleep(Duration::from_millis(25));
    }

    harness.send(json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "_session/steering",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": "STEER_CANARY" }],
        },
    }));

    let mut messages = Vec::new();
    let steer_response = harness.response(4, &mut messages);
    assert!(
        steer_response.get("error").is_none(),
        "an ACP client may fall back to cancel-and-reprompt after this response: {steer_response}"
    );
    assert_eq!(steer_response["result"]["outcome"], "injected");
    assert!(
        messages
            .iter()
            .all(|message| message.get("id").and_then(Value::as_u64) != Some(3)),
        "the prompt response must not overtake its steer acknowledgement: {messages:?}"
    );
    let prompt_response = harness.response(3, &mut messages);
    assert_eq!(prompt_response["result"]["stopReason"], "end_turn");
    let streamed = streamed_text(&messages);
    assert!(
        streamed.contains("steered: STEER_CANARY"),
        "steered Codex response was not streamed through the original ACP turn: {streamed}"
    );

    let panes: Vec<libslop::PaneInfo> =
        serde_json::from_slice(&env.slopctl(&["ps", "--json"]).stdout).unwrap();
    assert_eq!(panes.len(), 1, "steering must not create another pane");
    assert_eq!(panes[0].pane_id, pane_id);
}

#[test]
fn independent_new_sessions_can_start_before_the_first_is_ready() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_claude");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_claude");
    let slopctl = cargo_bin("slopctl");
    let home = libsloptest::tempfile::tempdir().unwrap();
    let slow = libsloptest::tempfile::tempdir().unwrap();
    let pause = slow.path().join("hold-start");
    std::fs::write(&pause, "").unwrap();
    let Some(env) = TestEnv::new_full(
        Some(&[
            "/bin/sh",
            "-c",
            r#"while test -f hold-start; do sleep 0.02; done; exec "$0" "$@""#,
            mock.to_str().unwrap(),
        ]),
        Some(slopctl.to_str().unwrap()),
        Some(&home.path().to_path_buf()),
    ) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &["--max-sessions", "2", "--reconcile-interval", "1"],
    );
    initialize(&mut harness);

    let request = |id: u64, cwd: &std::path::Path| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "session/new",
            "params": {"cwd": cwd, "mcpServers": []},
        })
    };
    harness.send(request(2, slow.path()));
    wait_for_pane_count(&env, 1, Duration::from_secs(5));
    // Let a maintenance tick run while the first pane is still untagged.
    std::thread::sleep(Duration::from_millis(1100));

    harness.send(request(3, env.config_dir.path()));
    let fast = harness
        .receiver
        .recv_timeout(Duration::from_secs(8))
        .expect("second session waited for an unrelated startup");
    assert_eq!(fast["id"], 3, "{fast}");
    let fast_id = fast["result"]["sessionId"].as_str().unwrap();
    let (reply, _) = prompt(&mut harness, 4, fast_id, "independent prompt");
    assert_eq!(reply["result"]["stopReason"], "end_turn", "{reply}");

    // The pending launch still occupies a slot. Replace the idle pane without
    // waiting for that first launch or exceeding the two-pane limit.
    let fast_pane = session_pane_id(&env, fast_id);
    harness.send(request(5, env.config_dir.path()));
    let third = harness
        .receiver
        .recv_timeout(Duration::from_secs(8))
        .expect("eviction waited for an unrelated startup");
    assert_eq!(third["id"], 5, "{third}");
    assert!(third["result"]["sessionId"].is_string(), "{third}");
    let live = panes(&env);
    assert_eq!(live.len(), 2);
    assert!(live.iter().all(|pane| pane.pane_id != fast_pane));
    assert!(
        live.iter()
            .any(|pane| pane.state == libslop::PaneState::BootingUp)
    );
    std::fs::remove_file(&pause).unwrap();
    let first = harness.response(2, &mut Vec::new());
    assert!(first["result"]["sessionId"].is_string(), "{first}");
    assert_ne!(first["result"]["sessionId"], fast["result"]["sessionId"]);
    assert_eq!(panes(&env).len(), 2);
}

#[test]
fn session_limit_evicts_and_lazily_restores_lru_inactive_panes() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = [{:?}, \"--mock-session-start=lazy\"]\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-codex", "--max-sessions", "2"],
    );
    initialize(&mut harness);
    let first = new_session(&mut harness, env.config_dir.path(), "");
    let second = new_session(
        &mut harness,
        env.config_dir.path(),
        "RESUMED_SYSTEM_PROMPT_CANARY",
    );
    let first_pane = session_pane_id(&env, &first);
    let second_pane = session_pane_id(&env, &second);

    // Give the second pane conversation state worth resuming, including a
    // system prompt that must not be injected again after native resume.
    let (second_turn, _) = prompt(&mut harness, 9, &second, "SECOND_CONTEXT_CANARY");
    assert_eq!(second_turn["result"]["stopReason"], "end_turn");
    let second_native_session = panes(&env)
        .into_iter()
        .find(|pane| pane.pane_id == second_pane)
        .and_then(|pane| pane.session_id)
        .expect("second pane should expose its backend-native session id");

    // Make the first session newer than the second, so the second is the LRU
    // eviction victim when a third resident pane is requested.
    let (first_turn, _) = prompt(&mut harness, 10, &first, "KEEP_FIRST_RECENT");
    assert_eq!(first_turn["result"]["stopReason"], "end_turn");

    let third = new_session(&mut harness, env.config_dir.path(), "");
    let third_pane = session_pane_id(&env, &third);
    let resident = panes(&env);
    assert_eq!(resident.len(), 2);
    assert!(resident.iter().any(|pane| pane.pane_id == first_pane));
    assert!(resident.iter().any(|pane| pane.pane_id == third_pane));
    assert!(
        resident.iter().all(|pane| pane.pane_id != second_pane),
        "the least-recently-used pane was not evicted: {resident:?}"
    );

    // The client still holds the second logical ACP session ID. Reusing it must
    // restore a pane transparently instead of returning "unknown session".
    let (restored, notifications) = prompt(&mut harness, 11, &second, "RESTORED_SESSION_CANARY");
    assert_eq!(restored["result"]["stopReason"], "end_turn");
    assert!(
        streamed_text(&notifications).contains("RESTORED_SESSION_CANARY"),
        "restored session did not run its prompt: {notifications:?}"
    );
    assert!(
        !streamed_text(&notifications).contains("SECOND_CONTEXT_CANARY"),
        "resumed session replayed old assistant messages: {notifications:?}"
    );
    assert!(
        !streamed_text(&notifications).contains("RESUMED_SYSTEM_PROMPT_CANARY"),
        "native resume re-injected a system prompt already present in context: {notifications:?}"
    );

    let resident = panes(&env);
    assert_eq!(resident.len(), 2, "live pane limit must remain enforced");
    assert!(resident.iter().any(|pane| pane.pane_id == third_pane));
    assert!(resident.iter().all(|pane| pane.pane_id != first_pane));
    assert!(resident.iter().all(|pane| pane.pane_id != second_pane));
    let restored_pane = resident
        .iter()
        .find(|pane| pane.session_id.as_deref() == Some(second_native_session.as_str()))
        .expect("restored pane should resume the original backend-native session");
    assert_ne!(restored_pane.pane_id, second_pane);
}

#[test]
fn evicted_session_without_native_context_restarts_fresh() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &[
            "--account",
            "acp-codex",
            "--max-sessions",
            "1",
            "--agent-arg",
            "--mock-session-start=lazy",
            "--agent-arg",
            "--mock-require-bracketed-paste",
        ],
    );
    initialize(&mut harness);
    let empty = new_session(
        &mut harness,
        env.config_dir.path(),
        "FRESH_SYSTEM_PROMPT_CANARY",
    );
    let empty_pane = session_pane_id(&env, &empty);
    assert_eq!(
        panes(&env)
            .into_iter()
            .find(|pane| pane.pane_id == empty_pane)
            .and_then(|pane| pane.session_id),
        None,
        "the test pane unexpectedly created native context before its first prompt"
    );

    let replacement = new_session(&mut harness, env.config_dir.path(), "");
    let replacement_pane = session_pane_id(&env, &replacement);
    assert_eq!(panes(&env).len(), 1);
    assert!(panes(&env).iter().all(|pane| pane.pane_id != empty_pane));

    let (restored, notifications) = prompt(&mut harness, 10, &empty, "FRESH_RESTORE_CANARY");
    assert_eq!(restored["result"]["stopReason"], "end_turn");
    let streamed = streamed_text(&notifications);
    assert!(streamed.contains("FRESH_SYSTEM_PROMPT_CANARY"));
    assert!(
        streamed.contains("FRESH_RESTORE_CANARY"),
        "freshly restored session lost its prompt: {notifications:?}"
    );

    let resident = panes(&env);
    assert_eq!(resident.len(), 1);
    assert!(resident.iter().all(|pane| pane.pane_id != replacement_pane));
    assert!(
        resident[0].session_id.is_some(),
        "freshly restored pane did not create native context on its first prompt"
    );
}

#[test]
fn session_limit_never_evicts_an_active_pane() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-codex", "--max-sessions", "1"],
    );
    initialize(&mut harness);
    let active = new_session(&mut harness, env.config_dir.path(), "");
    let active_pane = session_pane_id(&env, &active);

    harness.send(json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "session/prompt",
        "params": {
            "sessionId": active,
            "prompt": [{ "type": "text", "text": "::mock active" }],
        },
    }));
    let deadline = Instant::now() + Duration::from_secs(5);
    while env.pane_state(&active_pane).1 != libslop::PaneDetailedState::BusyProcessing {
        assert!(Instant::now() < deadline, "mock turn never became active");
        std::thread::sleep(Duration::from_millis(25));
    }

    harness.send(json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "session/new",
        "params": {
            "cwd": env.config_dir.path(),
            "mcpServers": [],
        },
    }));
    let mut notifications = Vec::new();
    let rejected = harness.response(11, &mut notifications);
    assert!(
        rejected["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("every pane has an active turn")),
        "active pane should block eviction: {rejected}"
    );

    let resident = panes(&env);
    assert_eq!(resident.len(), 1);
    assert_eq!(resident[0].pane_id, active_pane);
}

#[test]
fn dead_panes_are_pruned_before_limit_eviction() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-codex", "--max-sessions", "1"],
    );
    initialize(&mut harness);
    let dead = new_session(&mut harness, env.config_dir.path(), "");
    let dead_pane = session_pane_id(&env, &dead);
    let killed = env.slopctl(&["kill", &dead_pane]);
    assert!(
        killed.status.success(),
        "failed to kill test pane: {killed:?}"
    );

    let replacement = new_session(&mut harness, env.config_dir.path(), "");
    let resident = panes(&env);
    assert_eq!(resident.len(), 1);
    assert_eq!(resident[0].pane_id, session_pane_id(&env, &replacement));
}

#[test]
fn prompt_restores_a_dead_resident_pane_without_client_retry() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(&env.socket_path(), &["--account", "acp-codex"]);
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "");
    let (first, _) = prompt(&mut harness, 3, &session_id, "FIRST_TURN");
    assert_eq!(first["result"]["stopReason"], "end_turn");
    let dead_pane = session_pane_id(&env, &session_id);
    let killed = env.slopctl(&["kill", &dead_pane]);
    assert!(
        killed.status.success(),
        "failed to kill test pane: {killed:?}"
    );

    let started = Instant::now();
    let (restored, notifications) = prompt(&mut harness, 4, &session_id, "RESTORED_TURN");

    assert_eq!(restored["result"]["stopReason"], "end_turn");
    assert!(
        streamed_text(&notifications).contains("RESTORED_TURN"),
        "restored turn was not streamed: {notifications:?}"
    );
    assert_ne!(session_pane_id(&env, &session_id), dead_pane);
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "stale-pane recovery took too long: {:?}",
        started.elapsed()
    );
}

#[test]
fn graceful_adapter_eof_detaches_panes_for_a_replacement_to_resume() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(&env.socket_path(), &["--account", "acp-codex"]);
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "");
    let (completed, _) = prompt(&mut harness, 3, &session_id, "PERSIST_EOF_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let pane_id = session_pane_id(&env, &session_id);
    assert_eq!(panes(&env).len(), 1);

    harness.close_stdin_and_wait();
    assert_eq!(
        panes(&env).len(),
        1,
        "graceful adapter shutdown should detach its resumable pane"
    );

    let mut replacement = Harness::spawn(&env.socket_path(), &["--account", "acp-codex"]);
    initialize(&mut replacement);
    assert!(
        list_sessions(&mut replacement, 4)
            .iter()
            .any(|session| { session["sessionId"].as_str() == Some(session_id.as_str()) })
    );
    let resumed = resume_session(&mut replacement, 5, &session_id, env.config_dir.path());
    assert!(resumed.get("error").is_none(), "resume failed: {resumed}");
    let resident = panes(&env);
    assert_eq!(resident.len(), 1);
    assert_eq!(
        resident[0].pane_id, pane_id,
        "resume should adopt the live pane"
    );
}

#[test]
fn replacement_recovers_a_session_after_abrupt_adapter_exit() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut original = Harness::spawn(&env.socket_path(), &["--account", "acp-codex"]);
    initialize(&mut original);
    let session_id = new_session(&mut original, env.config_dir.path(), "");
    let (completed, _) = prompt(&mut original, 3, &session_id, "CRASH_RECOVERY_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let pane_id = session_pane_id(&env, &session_id);

    // Bypass the adapter's signal cleanup so the pane is protected only by its
    // durable lease metadata, reproducing a crash or SIGKILL.
    original.kill_hard();
    assert_eq!(panes(&env).len(), 1);

    let mut replacement = Harness::spawn(&env.socket_path(), &["--account", "acp-codex"]);
    initialize(&mut replacement);
    let listed = list_sessions(&mut replacement, 4);
    assert!(
        listed
            .iter()
            .any(|session| { session["sessionId"].as_str() == Some(session_id.as_str()) })
    );
    let resumed = resume_session(&mut replacement, 5, &session_id, env.config_dir.path());
    assert!(resumed.get("error").is_none(), "resume failed: {resumed}");
    assert_eq!(panes(&env)[0].pane_id, pane_id);

    let (continued, notifications) = prompt(
        &mut replacement,
        6,
        &session_id,
        "AFTER_ADAPTER_RESTART_CANARY",
    );
    assert_eq!(continued["result"]["stopReason"], "end_turn");
    assert!(streamed_text(&notifications).contains("AFTER_ADAPTER_RESTART_CANARY"));
}

#[test]
fn expired_adapter_lease_reclaims_an_unclaimed_ready_pane() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &[
            "--account",
            "acp-codex",
            // Keep the one-second heartbeat below the TTL even under parallel load.
            "--lease-ttl",
            "3",
            "--handoff-grace",
            "1",
        ],
    );
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "");
    let (completed, _) = prompt(&mut harness, 3, &session_id, "LEASE_EXPIRY_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    assert_eq!(panes(&env).len(), 1);

    harness.kill_hard();
    wait_for_pane_count(&env, 0, Duration::from_secs(8));
}

#[test]
fn idle_timeout_evicts_the_pane_but_keeps_the_logical_session() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &[
            "--account",
            "acp-codex",
            "--idle-timeout",
            "1",
            "--reconcile-interval",
            "1",
        ],
    );
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "");
    let (completed, _) = prompt(&mut harness, 3, &session_id, "IDLE_TIMEOUT_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");

    wait_for_pane_count(&env, 0, Duration::from_secs(6));
    assert!(
        list_sessions(&mut harness, 4)
            .iter()
            .any(|session| session["sessionId"].as_str() == Some(session_id.as_str())),
        "idle eviction must preserve the resumable logical session"
    );
}

#[test]
fn explicit_scope_survives_account_changes() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.old]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n\
         \n[accounts.new]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut original = Harness::spawn(
        &env.socket_path(),
        &["--account", "old", "--session-scope", "stable-bridge"],
    );
    initialize(&mut original);
    let session_id = new_session(&mut original, env.config_dir.path(), "");
    let (completed, _) = prompt(&mut original, 3, &session_id, "STABLE_SCOPE_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let pane_id = session_pane_id(&env, &session_id);
    drop(original);

    let mut replacement = Harness::spawn(
        &env.socket_path(),
        &["--account", "new", "--session-scope", "stable-bridge"],
    );
    initialize(&mut replacement);
    assert!(
        list_sessions(&mut replacement, 4)
            .iter()
            .any(|session| session["sessionId"].as_str() == Some(session_id.as_str()))
    );
    let resumed = resume_session(&mut replacement, 5, &session_id, env.config_dir.path());
    assert!(resumed.get("error").is_none(), "resume failed: {resumed}");
    assert_eq!(session_pane_id(&env, &session_id), pane_id);
}

#[test]
fn closed_session_is_listed_and_revived_from_the_graveyard() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-codex", "--tag", "adapter-tag"],
    );
    initialize(&mut harness);
    let session_id = new_session_with_tags(&mut harness, env.config_dir.path(), "", &["project-a"]);
    assert!(panes(&env)[0].tags.contains(&"project-a".into()));
    assert!(panes(&env)[0].tags.contains(&"adapter-tag".into()));
    let original_pane = session_pane_id(&env, &session_id);
    let (completed, _) = prompt(&mut harness, 3, &session_id, "GRAVEYARD_CONTEXT_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let native_session = panes(&env)[0]
        .session_id
        .clone()
        .expect("native session id");

    let closed = close_session(&mut harness, 4, &session_id);
    assert!(closed.get("error").is_none(), "close failed: {closed}");
    assert!(
        panes(&env).is_empty(),
        "session/close must free its live pane"
    );
    assert!(
        list_sessions(&mut harness, 5)
            .iter()
            .any(|session| { session["sessionId"].as_str() == Some(session_id.as_str()) })
    );
    drop(harness);

    let mut replacement = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-codex", "--tag", "adapter-tag"],
    );
    initialize(&mut replacement);
    assert!(
        list_sessions(&mut replacement, 6)
            .iter()
            .any(|session| { session["sessionId"].as_str() == Some(session_id.as_str()) }),
        "a replacement adapter did not reconstruct the closed logical session"
    );

    let resumed = resume_session(&mut replacement, 7, &session_id, env.config_dir.path());
    assert!(resumed.get("error").is_none(), "resume failed: {resumed}");
    let revived = panes(&env);
    assert_eq!(revived.len(), 1);
    assert!(revived[0].tags.contains(&"project-a".into()));
    assert!(revived[0].tags.contains(&"adapter-tag".into()));
    assert_ne!(revived[0].pane_id, original_pane);
    assert_eq!(
        revived[0].session_id.as_deref(),
        Some(native_session.as_str())
    );

    replacement.send(json!({
        "jsonrpc":"2.0", "id":70, "method":"session/resume",
        "params":{"sessionId":session_id, "cwd":env.config_dir.path(), "mcpServers":[], "_meta":{"slopd":{"tags":["resumed-tag"]}}}
    }));
    let tagged = replacement.response(70, &mut Vec::new());
    assert!(tagged.get("error").is_none(), "{tagged}");
    assert!(panes(&env)[0].tags.contains(&"resumed-tag".into()));
    replacement.send(json!({
        "jsonrpc":"2.0", "id":71, "method":"session/new",
        "params":{"cwd":env.config_dir.path(), "mcpServers":[], "_meta":{"slopd":{"tags":["invalid tag"]}}}
    }));
    let rejected = replacement.response(71, &mut Vec::new());
    assert!(rejected.get("error").is_some(), "{rejected}");
    assert_eq!(panes(&env).len(), 1);

    let (continued, notifications) = prompt(
        &mut replacement,
        8,
        &session_id,
        "AFTER_GRAVEYARD_REVIVE_CANARY",
    );
    assert_eq!(continued["result"]["stopReason"], "end_turn");
    assert!(streamed_text(&notifications).contains("AFTER_GRAVEYARD_REVIVE_CANARY"));

    let deleted = delete_session(&mut replacement, 9, &session_id);
    assert!(deleted.get("error").is_none(), "delete failed: {deleted}");
    assert!(panes(&env).is_empty());
    assert!(
        list_sessions(&mut replacement, 10)
            .iter()
            .all(|session| { session["sessionId"].as_str() != Some(session_id.as_str()) })
    );
    drop(replacement);

    let mut restarted = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-codex", "--tag", "adapter-tag"],
    );
    initialize(&mut restarted);
    assert!(
        list_sessions(&mut restarted, 11)
            .iter()
            .all(|session| { session["sessionId"].as_str() != Some(session_id.as_str()) })
    );
    let deleted_again = delete_session(&mut restarted, 12, &session_id);
    assert!(
        deleted_again.get("error").is_none(),
        "idempotent delete failed: {deleted_again}"
    );
}

#[test]
fn closed_session_with_environment_is_revived() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(&env.socket_path(), &["--account", "acp-codex"]);
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "");
    let (completed, _) = prompt(&mut harness, 3, &session_id, "ENVIRONMENT_CONTEXT_CANARY");
    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let native_session = panes(&env)[0]
        .session_id
        .clone()
        .expect("native session id");
    let closed = close_session(&mut harness, 4, &session_id);
    assert!(closed.get("error").is_none(), "close failed: {closed}");
    drop(harness);

    let mut replacement = Harness::spawn(
        &env.socket_path(),
        &[
            "--account",
            "acp-codex",
            "--env",
            "AGENT_CONTEXT_TOKEN=restored-credential",
        ],
    );
    initialize(&mut replacement);
    let resumed = resume_session(&mut replacement, 5, &session_id, env.config_dir.path());
    assert!(resumed.get("error").is_none(), "resume failed: {resumed}");
    assert_eq!(
        panes(&env)[0].session_id.as_deref(),
        Some(native_session.as_str())
    );
    let listed = env.slopctl(&["graveyard", "--json"]);
    assert!(listed.status.success(), "graveyard failed: {listed:?}");
    let graves: Vec<libslop::GraveEntry> =
        serde_json::from_slice(&listed.stdout).expect("graveyard JSON");
    let grave = graves
        .iter()
        .find(|grave| grave.pane.session_id.as_deref() == Some(native_session.as_str()))
        .expect("closed session grave");
    assert!(grave.revived_at.is_some());
    assert_eq!(
        grave.revived_as.as_deref(),
        Some(panes(&env)[0].pane_id.as_str())
    );

    let (continued, notifications) = prompt(
        &mut replacement,
        6,
        &session_id,
        "::mock env AGENT_CONTEXT_TOKEN",
    );
    assert_eq!(continued["result"]["stopReason"], "end_turn");
    assert!(
        streamed_text(&notifications)
            .contains("::mock env AGENT_CONTEXT_TOKEN=restored-credential")
    );
}

#[test]
fn named_environment_is_inherited_by_managed_panes() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn_with_env(
        &env.socket_path(),
        &[
            "--account",
            "acp-codex",
            "--inherit-env",
            "AGENT_CONTEXT_TOKEN",
        ],
        &[
            ("AGENT_CONTEXT_TOKEN", "inherited-credential"),
            ("UNREQUESTED_SECRET", "must-not-leak"),
        ],
    );
    initialize(&mut harness);
    let session_id = new_session(&mut harness, env.config_dir.path(), "");

    let (inherited, notifications) = prompt(
        &mut harness,
        3,
        &session_id,
        "::mock env AGENT_CONTEXT_TOKEN",
    );
    assert_eq!(inherited["result"]["stopReason"], "end_turn");
    assert!(
        streamed_text(&notifications)
            .contains("::mock env AGENT_CONTEXT_TOKEN=inherited-credential")
    );

    let (unrequested, notifications) = prompt(
        &mut harness,
        4,
        &session_id,
        "::mock env UNREQUESTED_SECRET",
    );
    assert_eq!(unrequested["result"]["stopReason"], "end_turn");
    assert!(streamed_text(&notifications).contains("::mock env UNREQUESTED_SECRET=UNSET"));
}

#[test]
fn replacement_trims_recovered_live_panes_but_keeps_their_sessions() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_codex");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_codex");
    let slopctl = cargo_bin("slopctl");
    let codex_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-codex]\nbackend = \"codex\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        codex_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut original = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-codex", "--max-sessions", "3"],
    );
    initialize(&mut original);
    let mut session_ids = Vec::new();
    for request_id in 10..13 {
        let session_id = new_session(&mut original, env.config_dir.path(), "");
        let (completed, _) = prompt(
            &mut original,
            request_id,
            &session_id,
            &format!("RECOVERED_LIMIT_CANARY_{request_id}"),
        );
        assert_eq!(completed["result"]["stopReason"], "end_turn");
        session_ids.push(session_id);
    }
    assert_eq!(panes(&env).len(), 3);
    drop(original);

    let mut replacement = Harness::spawn(
        &env.socket_path(),
        &["--account", "acp-codex", "--max-sessions", "2"],
    );
    initialize(&mut replacement);
    assert_eq!(
        panes(&env).len(),
        2,
        "startup recovery must enforce the live pane limit"
    );
    let listed = list_sessions(&mut replacement, 20);
    assert_eq!(
        listed.len(),
        3,
        "eviction must preserve logical ACP sessions"
    );
    for session_id in session_ids {
        assert!(
            listed
                .iter()
                .any(|session| { session["sessionId"].as_str() == Some(session_id.as_str()) })
        );
    }
}

#[test]
fn opencode_acp_session_streams_only_the_assistant_turn() {
    build_bin("slopd");
    build_bin("slopctl");
    build_bin("mock_opencode");
    build_bin("slopd-acp");

    let mock = cargo_bin("mock_opencode");
    let slopctl = cargo_bin("slopctl");
    let opencode_home = libsloptest::tempfile::tempdir().unwrap();
    let Some(env) = TestEnv::new_full(None, Some(slopctl.to_str().unwrap()), None) else {
        eprintln!("skipping: tmux is unavailable");
        return;
    };
    env.append_config(&format!(
        "\n[accounts.acp-opencode]\nbackend = \"opencode\"\nexecutable = {:?}\nconfig_dir = {:?}\n",
        mock.to_str().unwrap(),
        opencode_home.path().to_str().unwrap(),
    ));

    let _daemon = Daemon(Some(env.spawn_slopd()));
    let mut harness = Harness::spawn(&env.socket_path(), &["--account", "acp-opencode"]);
    initialize(&mut harness);
    let session_id = new_session(
        &mut harness,
        env.config_dir.path(),
        "OPENCODE_SYSTEM_CANARY",
    );
    let (completed, notifications) = prompt(&mut harness, 3, &session_id, "OPENCODE_USER_CANARY");

    assert_eq!(completed["result"]["stopReason"], "end_turn");
    let streamed = streamed_text(&notifications);
    assert!(
        streamed.starts_with("echo:"),
        "OpenCode user content leaked into the agent stream: {streamed}"
    );
    assert!(
        streamed.contains("OPENCODE_SYSTEM_CANARY"),
        "OpenCode system prompt was not delivered: {streamed}"
    );
    assert!(
        streamed.contains("OPENCODE_USER_CANARY"),
        "OpenCode user prompt was not delivered: {streamed}"
    );
}
