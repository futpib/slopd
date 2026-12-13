//! Deterministic standalone Codex CLI double used by integration tests.
//!
//! It reads `$CODEX_HOME/hooks.json`, emits Codex-shaped rollout JSONL, and
//! runs in a tmux pane or serves the short-lived stdio fork API.

use serde_json::{Value, json};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

mod mock_support;

use mock_support::{
    CODEX_HELP as MOCK_HELP, MockCommand, parse as parse_mock_command, reject_unknown_mock_option,
};

fn fire_hooks(settings: &Value, event: &str, payload: &Value) {
    let Some(entries) = settings
        .pointer(&format!("/hooks/{event}"))
        .and_then(Value::as_array)
    else {
        return;
    };
    for entry in entries {
        let Some(hooks) = entry.get("hooks").and_then(Value::as_array) else {
            continue;
        };
        for hook in hooks {
            let Some(command) = hook.get("command").and_then(Value::as_str) else {
                continue;
            };
            let Ok(mut child) = Command::new("sh")
                .args(["-c", command])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                continue;
            };
            if let Some(stdin) = child.stdin.as_mut() {
                let _ = stdin.write_all(payload.to_string().as_bytes());
            }
            let _ = child.wait();
        }
    }
}

fn hook_payload(event: &str, session_id: &str, cwd: &Path, transcript: &Path) -> Value {
    json!({
        "session_id": session_id,
        "transcript_path": transcript,
        "cwd": cwd,
        "hook_event_name": event,
        "model": "mock-codex",
        "turn_id": format!("turn-{}", counter()),
    })
}

fn write_record(path: &Path, record: Value) {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open mock Codex rollout");
    writeln!(file, "{}", record).expect("write mock Codex rollout");
}

fn response_message(path: &Path, role: &str, text: &str) {
    let phase = (role == "assistant").then_some("final_answer");
    response_message_with_phase(path, role, text, phase);
}

fn response_message_with_phase(path: &Path, role: &str, text: &str, phase: Option<&str>) {
    let text_kind = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    write_record(
        path,
        json!({
            "type":"response_item",
            "payload":{
                "type":"message",
                "role":role,
                "id":format!("mock-message-{}", counter()),
                "phase":phase,
                "content":[{"type":text_kind,"text":text}]
            }
        }),
    );
}

fn counter() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn session_id(args: &[String]) -> String {
    for command in ["resume", "fork"] {
        if let Some(index) = args.iter().position(|arg| arg == command) {
            if command == "resume" {
                if let Some(id) = args.get(index + 1) {
                    return id.clone();
                }
            } else {
                return format!("mock-codex-{}", uuid::Uuid::new_v4());
            }
        }
    }
    format!("mock-codex-{}", uuid::Uuid::new_v4())
}

fn config_override<'a>(args: &'a [String], key: &str) -> Option<&'a str> {
    let mut value = None;
    let mut index = 0;
    while index < args.len() {
        let expression = match args[index].as_str() {
            "-c" | "--config" => {
                index += 1;
                args.get(index).map(String::as_str)
            }
            argument => argument.strip_prefix("--config="),
        };
        if let Some((candidate, candidate_value)) = expression.and_then(|item| item.split_once('='))
            && candidate.trim() == key
        {
            value = Some(candidate_value);
        }
        index += 1;
    }
    value
}

fn finish_turn(settings: &Value, session_id: &str, cwd: &Path, transcript: &Path, response: &str) {
    response_message(transcript, "assistant", response);
    write_record(
        transcript,
        json!({"type":"event_msg","payload":{"type":"task_complete"}}),
    );
    fire_hooks(
        settings,
        "Stop",
        &hook_payload("Stop", session_id, cwd, transcript),
    );
}

fn app_server(args: &[String], home: &Path) {
    std::fs::write(home.join("app-server-pid"), std::process::id().to_string()).unwrap();
    let mode = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--mock-app-server="));
    let mut initialized = false;
    let mut acknowledged = false;
    let mut active = None;
    for line in std::io::stdin().lock().lines() {
        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
        write_record(
            &home.join("app-server-requests.jsonl"),
            json!({
                "request": request, "cwd": std::env::current_dir().unwrap(),
                "tmux_pane": std::env::var("TMUX_PANE").ok(), "args": args,
                "test_env": std::env::var("SLOPD_FORK_TEST_ENV").ok()
            }),
        );
        let method = request["method"].as_str().unwrap();
        let id = &request["id"];
        if method == "initialized" {
            assert!(initialized);
            acknowledged = true;
            continue;
        }
        let result = match method {
            "initialize" => {
                assert!(!initialized);
                initialized = true;
                json!({"userAgent":"mock_codex"})
            }
            "thread/read" | "thread/fork" => {
                assert!(acknowledged);
                let source = request["params"]["threadId"].as_str().unwrap();
                let path = request["params"]["path"]
                    .as_str()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home.join(format!("sessions/rollout-{source}.jsonl")));
                let Ok(history) = std::fs::read_to_string(path) else {
                    println!(
                        "{}",
                        json!({"id":id,"error":{"code":-32600,"message":"no rollout found"}})
                    );
                    std::io::stdout().flush().unwrap();
                    continue;
                };
                let meta: Value = serde_json::from_str(history.lines().next().unwrap()).unwrap();
                if method == "thread/read" {
                    json!({"thread":{"id":source,"source":meta["payload"]["source"],"parentThreadId":meta["payload"]["parent_thread_id"]}})
                } else {
                    while home.join("mock-fork-pause").exists() {
                        std::fs::write(home.join("mock-fork-waiting"), "waiting").unwrap();
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    assert_eq!(request["params"]["excludeTurns"], true);
                    assert_eq!(request["params"]["deferGoalContinuation"], true);
                    assert_eq!(request["params"]["ephemeral"], false);
                    match mode {
                        Some("error") => {
                            println!(
                                "{}",
                                json!({"id":id,"error":{"code":-32600,"message":"mock fork rejected"}})
                            );
                            std::io::stdout().flush().unwrap();
                            continue;
                        }
                        Some("invalid") => {
                            println!("{}", json!({"id":id,"result":{"thread":{"id":source}}}));
                            std::io::stdout().flush().unwrap();
                            continue;
                        }
                        Some("hang") => {
                            std::thread::sleep(std::time::Duration::from_secs(60));
                            unreachable!();
                        }
                        _ => {}
                    }
                    let fork = format!("mock-codex-{}", uuid::Uuid::new_v4());
                    std::fs::create_dir_all(home.join("sessions")).unwrap();
                    let path = home.join(format!("sessions/rollout-{fork}.jsonl"));
                    write_record(
                        &path,
                        json!({"type":"session_meta","payload":{
                            "id":fork,"source":"cli","forked_from_id":source,"cwd":request["params"]["cwd"]
                        }}),
                    );
                    for line in history.lines().skip(1) {
                        write_record(&path, serde_json::from_str(line).unwrap());
                    }
                    let marker = home.join(format!("api-active-{fork}"));
                    std::fs::write(&marker, "API owns fork until EOF").unwrap();
                    active = Some(marker);
                    // Real Codex can interleave notifications before replies.
                    println!(
                        "{}",
                        json!({"method":"thread/started","params":{"thread":{"id":fork}}})
                    );
                    json!({"thread":{"id":fork,"forkedFromId":source}})
                }
            }
            other => panic!("unexpected mock app-server method: {other}"),
        };
        println!("{}", json!({"id":id,"result":result}));
        std::io::stdout().flush().unwrap();
    }
    if let Some(path) = active {
        std::fs::remove_file(path).unwrap();
    }
    if mode == Some("exit-failure") {
        eprintln!("mock app-server shutdown failed");
        std::process::exit(1);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.windows(2).any(|pair| pair == ["mcp", "list"]) {
        let disabled = config_override(&args, "mcp_servers")
            .is_some_and(|value| value.contains("enabled = false"));
        println!(
            "{}",
            json!([{
                "name": "fixture",
                "enabled": !disabled,
                "transport": {"type": "stdio", "command": "/bin/false"}
            }])
        );
        return;
    }
    for arg in args.iter().filter(|arg| arg.starts_with("--mock-")) {
        if matches!(
            arg.as_str(),
            "--mock-session-start=lazy"
                | "--mock-app-server=error"
                | "--mock-app-server=invalid"
                | "--mock-app-server=exit-failure"
                | "--mock-app-server=hang"
                | "--mock-require-bracketed-paste"
                | "--mock-update-available"
        ) || arg
            .strip_prefix("--mock-submit-after=")
            .is_some_and(|value| value.parse::<u8>().is_ok_and(|count| count > 0))
        {
            continue;
        }
        reject_unknown_mock_option("mock_codex", arg);
    }
    if args.iter().any(|arg| arg == "--mock-update-available")
        && config_override(&args, "check_for_update_on_startup") != Some("false")
    {
        println!("Update available!\n1. Update now\n2. Skip\n3. Skip until next version");
        std::io::stdout().flush().expect("flush update prompt");
        let mut input = std::io::stdin();
        let mut byte = [0_u8; 1];
        while input.read(&mut byte).is_ok_and(|read| read != 0) {}
        return;
    }
    let submit_after = args
        .iter()
        .find_map(|arg| arg.strip_prefix("--mock-submit-after="))
        .and_then(|value| value.parse::<u8>().ok())
        .unwrap_or(1);
    let require_bracketed_paste = args
        .iter()
        .any(|arg| arg == "--mock-require-bracketed-paste");
    let codex_home = PathBuf::from(
        std::env::var_os("CODEX_HOME")
            .unwrap_or_else(|| std::env::var_os("HOME").unwrap_or_else(|| ".".into())),
    );
    if args.iter().any(|arg| arg == "app-server") {
        app_server(&args, &codex_home);
        return;
    }
    let settings: Value = std::fs::read_to_string(codex_home.join("hooks.json"))
        .ok()
        .and_then(|contents| serde_json::from_str(&contents).ok())
        .unwrap_or_else(|| json!({}));
    let session_id = session_id(&args);
    let cwd = std::env::current_dir().unwrap_or_default();
    let sessions = codex_home.join("sessions");
    std::fs::create_dir_all(&sessions).expect("create mock Codex sessions");
    let transcript = sessions.join(format!("rollout-{session_id}.jsonl"));
    assert!(
        !args.iter().any(|arg| arg == "fork"),
        "slopd must fork via API and resume its returned ID"
    );
    assert!(
        !codex_home.join(format!("api-active-{session_id}")).exists(),
        "TUI started before API shutdown"
    );
    if !transcript.exists() {
        write_record(
            &transcript,
            json!({"type":"session_meta","payload":{"id":session_id,"cwd":cwd,"source":"cli"}}),
        );
    }

    // Interactive Codex may persist a rollout before submitting a prompt while
    // delaying SessionStart. Older eager-path tests retain their startup hook.
    let mut session_started = !args.iter().any(|arg| arg == "--mock-session-start=lazy");
    if session_started {
        fire_hooks(
            &settings,
            "SessionStart",
            &hook_payload("SessionStart", &session_id, &cwd, &transcript),
        );
    }

    let yolo = args
        .iter()
        .any(|arg| arg == "--dangerously-bypass-approvals-and-sandbox");
    let mut policy = if yolo {
        json!({"approvalPolicy":"never","sandbox":"danger-full-access"})
    } else {
        json!({"approvalPolicy":"on-request","sandbox":"workspace-write"})
    };

    let stdin_fd = 0;
    let original = unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        libc::tcgetattr(stdin_fd, &mut termios);
        let original = termios;
        libc::cfmakeraw(&mut termios);
        libc::tcsetattr(stdin_fd, libc::TCSANOW, &termios);
        original
    };
    if require_bracketed_paste {
        let mut stdout = std::io::stdout();
        stdout
            .write_all(b"\x1b[?2004h")
            .expect("enable bracketed paste");
        stdout.flush().expect("flush bracketed paste mode");
    }

    let mut stdin = std::io::stdin();
    let mut byte = [0_u8; 1];
    let mut line = Vec::new();
    let mut active = false;
    let mut awaiting_approval = false;
    let mut enters_until_submit = submit_after;
    let mut bracket_sequence = Vec::new();
    let mut in_bracketed_paste = false;
    let mut saw_bracketed_paste = false;
    let mut capacity_failed_once = false;
    let mut quota_failures_remaining = 0;
    let mut busy_after_quota = false;
    println!("mock Codex session: {session_id}");
    println!("\r› ");
    loop {
        match stdin.read(&mut byte) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if require_bracketed_paste && (!bracket_sequence.is_empty() || byte[0] == 0x1b) {
            const START: &[u8] = b"\x1b[200~";
            const END: &[u8] = b"\x1b[201~";
            bracket_sequence.push(byte[0]);
            if bracket_sequence == START {
                bracket_sequence.clear();
                in_bracketed_paste = true;
                saw_bracketed_paste = true;
            } else if bracket_sequence == END {
                bracket_sequence.clear();
                in_bracketed_paste = false;
            } else if !START.starts_with(&bracket_sequence) && !END.starts_with(&bracket_sequence) {
                // This option is a focused transport test double. Treat any
                // other escape sequence as Escape and discard its suffix.
                bracket_sequence.clear();
                if active || awaiting_approval {
                    active = false;
                    awaiting_approval = false;
                    write_record(
                        &transcript,
                        json!({"type":"event_msg","payload":{"type":"turn_aborted"}}),
                    );
                    fire_hooks(
                        &settings,
                        "Stop",
                        &hook_payload("Stop", &session_id, &cwd, &transcript),
                    );
                }
            }
            continue;
        }
        match byte[0] {
            0x03 | 0x04 => break,
            0x15 => line.clear(),
            0x1b => {
                if active || awaiting_approval {
                    active = false;
                    awaiting_approval = false;
                    write_record(
                        &transcript,
                        json!({"type":"event_msg","payload":{"type":"turn_aborted"}}),
                    );
                    fire_hooks(
                        &settings,
                        "Stop",
                        &hook_payload("Stop", &session_id, &cwd, &transcript),
                    );
                }
            }
            b'\r' | b'\n' => {
                if in_bracketed_paste {
                    line.push(b'\n');
                    continue;
                }
                if require_bracketed_paste && !saw_bracketed_paste {
                    continue;
                }
                if enters_until_submit > 1 {
                    enters_until_submit -= 1;
                    continue;
                }
                enters_until_submit = submit_after;
                saw_bracketed_paste = false;
                let prompt = String::from_utf8_lossy(&line).trim().to_string();
                line.clear();
                if prompt.is_empty() {
                    continue;
                }
                if awaiting_approval {
                    awaiting_approval = false;
                    finish_turn(
                        &settings,
                        &session_id,
                        &cwd,
                        &transcript,
                        "approval accepted",
                    );
                    continue;
                }

                let mock_command = match parse_mock_command(&prompt) {
                    Ok(command) => command,
                    Err(error) => {
                        eprintln!("mock_codex: {error}");
                        unsafe {
                            libc::tcsetattr(stdin_fd, libc::TCSANOW, &original);
                        }
                        std::process::exit(2);
                    }
                };
                if let Some(command) = mock_command
                    && !matches!(
                        command,
                        MockCommand::Help
                            | MockCommand::Active
                            | MockCommand::Env(_)
                            | MockCommand::Permission(None)
                            | MockCommand::PolicyShow
                            | MockCommand::PolicyRestrict
                    )
                {
                    eprintln!("mock_codex: unsupported command {command:?}");
                    unsafe {
                        libc::tcsetattr(stdin_fd, libc::TCSANOW, &original);
                    }
                    std::process::exit(2);
                }

                if !session_started {
                    fire_hooks(
                        &settings,
                        "SessionStart",
                        &hook_payload("SessionStart", &session_id, &cwd, &transcript),
                    );
                    session_started = true;
                }
                let mut submitted =
                    hook_payload("UserPromptSubmit", &session_id, &cwd, &transcript);
                submitted["prompt"] = json!(prompt);
                fire_hooks(&settings, "UserPromptSubmit", &submitted);
                write_record(
                    &transcript,
                    json!({"type":"event_msg","payload":{"type":"task_started"}}),
                );
                response_message(&transcript, "user", &prompt);

                if prompt == "FAIL_CAPACITY_ONCE" && !capacity_failed_once {
                    capacity_failed_once = true;
                    response_message_with_phase(
                        &transcript,
                        "assistant",
                        "working before capacity failure",
                        Some("commentary"),
                    );
                    write_record(
                        &transcript,
                        json!({
                            "type":"event_msg",
                            "payload":{
                                "type":"task_complete",
                                "turn_id":"mock-capacity-turn",
                                "last_agent_message":null,
                                "error":{
                                    "message":"Selected model is at capacity. Please try a different model.",
                                    "codex_error_info":"server_overloaded"
                                }
                            }
                        }),
                    );
                    continue;
                }

                if prompt != "continue" {
                    quota_failures_remaining = match prompt.as_str() {
                        "FAIL_USAGE_LIMIT" => u32::MAX,
                        "FAIL_USAGE_LIMIT_ONCE" | "FAIL_USAGE_LIMIT_THEN_BUSY" => 1,
                        _ => 0,
                    };
                    busy_after_quota = prompt == "FAIL_USAGE_LIMIT_THEN_BUSY";
                }
                if codex_home.join("mock-depleted").exists() {
                    quota_failures_remaining = 1;
                }
                if quota_failures_remaining > 0 {
                    quota_failures_remaining -= 1;
                    write_record(
                        &transcript,
                        json!({
                            "type":"event_msg",
                            "payload":{
                                "type":"task_complete",
                                "turn_id":"mock-usage-limit-turn",
                                "last_agent_message":null,
                                "error":{
                                    "message":"You've hit your usage limit.",
                                    "codex_error_info":"usage_limit_exceeded"
                                }
                            }
                        }),
                    );
                    continue;
                }

                if prompt == "continue" && busy_after_quota {
                    active = true;
                    busy_after_quota = false;
                    continue;
                }

                if prompt == "FAIL_AUTHENTICATION" {
                    write_record(
                        &transcript,
                        json!({"type":"event_msg","payload":{
                            "type":"task_complete", "turn_id":"mock-authentication-turn",
                            "error":{"message":"Authentication failed.","codex_error_info":"authentication_error"}
                        }}),
                    );
                    continue;
                }

                if prompt == "FOREIGN_HELPER_CANARY" {
                    response_message_with_phase(
                        &transcript,
                        "assistant",
                        "I am still working after the helper runs.",
                        Some("commentary"),
                    );
                    let helper_id = "mock-memory-helper";
                    let helper_cwd = cwd.join("codex/memories");
                    for event in ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd"] {
                        let mut payload = hook_payload(event, helper_id, &helper_cwd, &transcript);
                        payload["transcript_path"] = Value::Null;
                        fire_hooks(&settings, event, &payload);
                    }
                    finish_turn(
                        &settings,
                        &session_id,
                        &cwd,
                        &transcript,
                        "main session finished",
                    );
                    continue;
                }

                if prompt == "SUBAGENT_HOOK_CANARY" {
                    active = true;
                    let settings = settings.clone();
                    let session_id = session_id.clone();
                    let cwd = cwd.clone();
                    let home = codex_home.clone();
                    let sessions = sessions.clone();
                    std::thread::spawn(move || {
                        for phase in ["busy", "background"] {
                            while !home.join(format!("release-child-hooks-{phase}")).exists() {
                                std::thread::sleep(std::time::Duration::from_millis(10));
                            }
                            std::thread::scope(|scope| {
                                for index in 0..2 {
                                    let settings = &settings;
                                    let session_id = &session_id;
                                    let cwd = &cwd;
                                    let sessions = &sessions;
                                    scope.spawn(move || {
                                        let agent_id = format!("mock-child-{index}");
                                        let transcript = sessions.join(format!("rollout-{agent_id}.jsonl"));
                                        write_record(&transcript, json!({"type":"event_msg","payload":{
                                            "type":"task_complete", "turn_id":"child-failed-turn",
                                            "error":{"message":"child quota exhausted","codex_error_info":"usage_limit_exceeded"}
                                        }}));
                                        for event in ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "PermissionRequest", "StopFailure", "Stop", "SessionEnd", "PreToolUse"] {
                                            let mut payload = hook_payload(event, session_id, cwd, &transcript);
                                            payload["agent_id"] = json!(agent_id);
                                            payload["agent_type"] = json!("default");
                                            fire_hooks(settings, event, &payload);
                                        }
                                    });
                                }
                            });
                            std::fs::write(home.join(format!("child-hooks-{phase}-done")), "done")
                                .unwrap();
                        }
                    });
                    continue;
                }

                if matches!(mock_command, Some(MockCommand::Active)) {
                    active = true;
                    continue;
                }
                if matches!(mock_command, Some(MockCommand::Permission(None))) {
                    awaiting_approval = true;
                    fire_hooks(
                        &settings,
                        "PermissionRequest",
                        &hook_payload("PermissionRequest", &session_id, &cwd, &transcript),
                    );
                    continue;
                }
                if matches!(mock_command, Some(MockCommand::PolicyRestrict)) {
                    policy = json!({"approvalPolicy":"on-request","sandbox":"workspace-write"});
                    finish_turn(&settings, &session_id, &cwd, &transcript, "restricted");
                    continue;
                }
                let response = if let Some(MockCommand::Env(key)) = mock_command {
                    format!(
                        "::mock env {key}={}",
                        std::env::var(key).unwrap_or_else(|_| "UNSET".to_string())
                    )
                } else if matches!(mock_command, Some(MockCommand::PolicyShow)) {
                    policy.to_string()
                } else if matches!(mock_command, Some(MockCommand::Help)) {
                    MOCK_HELP.to_string()
                } else if active {
                    active = false;
                    format!("steered: {prompt}")
                } else {
                    format!("mock response: {prompt}")
                };
                finish_turn(&settings, &session_id, &cwd, &transcript, &response);
            }
            value => line.push(value),
        }
    }

    fire_hooks(
        &settings,
        "SessionEnd",
        &hook_payload("SessionEnd", &session_id, &cwd, &transcript),
    );
    unsafe {
        libc::tcsetattr(stdin_fd, libc::TCSANOW, &original);
    }
}
