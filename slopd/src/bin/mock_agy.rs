//! Deterministic Antigravity CLI (`agy`) double used by integration tests.
//!
//! It reads the named hooks in `$HOME/.gemini/config/hooks.json`, sends
//! camelCase payloads, and runs as a TUI that takes bracketed pastes plus
//! Enter. As in agy 1.5.20, a lone Esc cancels a turn without a Stop hook,
//! and it asks whether to trust its folder unless `--settings` trust it;
//! answering writes `$HOME/mock-agy-trusted`.
//! Each conversation's steps go to agy's `transcript_full.jsonl` under
//! `$HOME/.gemini/antigravity-cli/brain`. It records each launch in
//! `$HOME/mock-agy-launches.jsonl`, and any
//! hook whose stdout is not a JSON object in `$HOME/mock-agy-hook-errors`.
//! It refuses to run with HOME set to the user's real home directory.

use serde_json::{Value, json};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

mod mock_support;

use mock_support::{
    AGY_HELP as MOCK_HELP, MockCommand, parse as parse_mock_command, reject_unknown_mock_option,
};

struct Agy {
    home: PathBuf,
    hooks: Value,
    conversation: String,
    cwd: PathBuf,
}

fn transcript_path(home: &Path, conversation: &str) -> PathBuf {
    home.join(".gemini/antigravity-cli/brain")
        .join(conversation)
        .join(".system_generated/logs/transcript_full.jsonl")
}

impl Agy {
    /// Where agy 1.5.20 keeps a conversation's transcript.
    fn transcript(&self) -> PathBuf {
        transcript_path(&self.home, &self.conversation)
    }

    /// Append one step to the transcript, in agy's shape.
    fn step(&self, source: &str, kind: &str, content: &str) {
        let path = self.transcript();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let steps = std::fs::read_to_string(&path)
            .map(|text| text.lines().count())
            .unwrap_or(0);
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .expect("open mock agy transcript");
        let step = json!({
            "step_index": steps, "source": source, "type": kind,
            "status": "DONE", "content": content,
        });
        writeln!(file, "{step}").expect("write mock agy transcript");
    }

    /// Run every enabled named hook's handlers for `event`, as agy does.
    fn fire(&self, event: &str, extra: Value) {
        let mut payload = json!({
            "conversationId": self.conversation,
            "rootConversationId": self.conversation,
            "workspacePaths": [self.cwd],
            "transcriptPath": self.transcript(),
            "modelName": "mock-agy",
            "hookEventName": event,
            "cwd": self.cwd,
        });
        if let (Some(payload), Some(extra)) = (payload.as_object_mut(), extra.as_object()) {
            payload.extend(extra.clone());
        }
        let Some(named_hooks) = self.hooks.as_object() else {
            return;
        };
        for (name, spec) in named_hooks {
            if spec.get("enabled") == Some(&Value::Bool(false)) {
                continue;
            }
            let Some(entries) = spec.get(event).and_then(Value::as_array) else {
                continue;
            };
            for entry in entries {
                // Tool events wrap handlers in a matcher group; the rest are flat.
                let handlers = match entry.get("hooks").and_then(Value::as_array) {
                    Some(handlers) => handlers.clone(),
                    None => vec![entry.clone()],
                };
                for handler in handlers {
                    if let Some(command) = handler.get("command").and_then(Value::as_str) {
                        self.run_handler(name, event, command, &payload);
                    }
                }
            }
        }
    }

    fn run_handler(&self, name: &str, event: &str, command: &str, payload: &Value) {
        let Ok(mut child) = Command::new("sh")
            .args(["-c", command])
            .env("ANTIGRAVITY_CONVERSATION_ID", &self.conversation)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            self.hook_error(name, event, "failed to start");
            return;
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(payload.to_string().as_bytes());
        }
        let Ok(output) = child.wait_with_output() else {
            self.hook_error(name, event, "failed to wait");
            return;
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        if event == "AgyStatus" {
            assert!(output.status.success() && stdout.is_empty(), "{output:?}");
            return;
        }
        let parsed = serde_json::from_str::<Value>(&stdout);
        let Ok(value) = parsed else {
            self.hook_error(
                name,
                event,
                &format!("stdout is not a JSON object: {stdout:?}"),
            );
            return;
        };
        if !value.is_object() {
            self.hook_error(
                name,
                event,
                &format!("stdout is not a JSON object: {stdout:?}"),
            );
            return;
        }
        if event == "PreToolUse" && value.get("decision").and_then(Value::as_str) != Some("allow") {
            self.hook_error(
                name,
                event,
                &format!("PreToolUse stdout missing decision=allow: {stdout:?}"),
            );
        }
    }

    fn hook_error(&self, name: &str, event: &str, message: &str) {
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.home.join("mock-agy-hook-errors"))
            .expect("open mock agy hook error log");
        let _ = writeln!(file, "{name} {event}: {message}");
    }

    fn stop(&self, reason: &str, error: &str) {
        self.fire(
            "Stop",
            json!({
                "executionNum": 0, "terminationReason": reason, "error": error,
                "fullyIdle": true, "continuationActive": false,
            }),
        );
    }
}

fn real_home() -> Option<PathBuf> {
    // SAFETY: getpwuid returns a pointer into static storage or null.
    unsafe {
        let entry = libc::getpwuid(libc::getuid());
        if entry.is_null() || (*entry).pw_dir.is_null() {
            return None;
        }
        let dir = std::ffi::CStr::from_ptr((*entry).pw_dir);
        Some(PathBuf::from(dir.to_string_lossy().into_owned()))
    }
}

/// The launch arguments, resumed conversation and session settings.
fn launch_args() -> (Vec<String>, Option<String>, Value) {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut resume = None;
    let mut settings = Value::Null;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "-r" | "--resume" | "--conversation" => {
                resume = args.get(index + 1).cloned();
                index += 1;
            }
            "--model" | "--effort" => index += 1,
            "--settings" => {
                index += 1;
                let value = &args[index];
                settings = serde_json::from_str(value).unwrap_or_else(|_| {
                    serde_json::from_slice(&std::fs::read(value).unwrap()).unwrap()
                });
            }
            "--mock-run-child-probe" | "--mock-hijack-first-prompt" | "--mock-no-transcript" => {}
            "--mock-slow-remote-control-ms" => index += 1,
            option if option.starts_with("--mock-acp=") => {}
            option if option.starts_with("--mock-") => {
                reject_unknown_mock_option("mock_agy", option)
            }
            _ => {}
        }
        index += 1;
    }
    (args, resume, settings)
}

// Use unbuffered reads throughout the TUI: poll(2) cannot see bytes already
// buffered by std::io::Stdin, including the rest of a paste escape sequence.
fn read_stdin_byte() -> Option<u8> {
    let mut byte = 0_u8;
    loop {
        // SAFETY: byte is writable for the one byte requested from stdin.
        match unsafe { libc::read(0, std::ptr::addr_of_mut!(byte).cast(), 1) } {
            1 => return Some(byte),
            -1 if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => return None,
        }
    }
}

/// Wait up to `millis` for another byte on stdin, so a lone Escape can be told
/// apart from the start of a bracketed-paste marker.
fn byte_within(millis: i32) -> Option<u8> {
    let mut poll = libc::pollfd {
        fd: 0,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd for stdin.
    if unsafe { libc::poll(&mut poll, 1, millis) } <= 0 {
        return None;
    }
    read_stdin_byte()
}

fn run_acp(args: &[String], home: &Path) {
    let mode = args.iter().find_map(|arg| arg.strip_prefix("--mock-acp="));
    let mut initialized = false;
    let mut active: Option<PathBuf> = None;
    for line in std::io::stdin().lock().lines() {
        let line = line.expect("read mock agy acp stdin");
        if line.trim().is_empty() {
            continue;
        }
        let request: Value = serde_json::from_str(&line).expect("parse mock agy acp request");
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(home.join("mock-agy-acp-requests.jsonl"))
            .expect("open mock agy acp request log");
        writeln!(
            log,
            "{}",
            json!({
                "request": request,
                "cwd": std::env::current_dir().unwrap(),
                "args": args,
                "tmux_pane": std::env::var("TMUX_PANE").ok(),
                "antigravity_conversation_id": std::env::var("ANTIGRAVITY_CONVERSATION_ID").ok(),
                "test_env": std::env::var("SLOPD_FORK_TEST_ENV").ok(),
            })
        )
        .unwrap();
        let method = request["method"].as_str().unwrap();
        let id = &request["id"];
        let result = match method {
            "initialize" => {
                assert!(!initialized);
                initialized = true;
                if mode == Some("unsupported") {
                    json!({
                        "protocolVersion": 1,
                        "agentCapabilities": {
                            "sessionCapabilities": { "resume": {}, "close": {} }
                        },
                        "agentInfo": {"name": "mock_agy", "version": "1.5.20"}
                    })
                } else {
                    json!({
                        "protocolVersion": 1,
                        "agentCapabilities": {
                            "sessionCapabilities": { "resume": {}, "close": {}, "fork": {} }
                        },
                        "agentInfo": {"name": "mock_agy", "version": "1.5.27"}
                    })
                }
            }
            "session/fork" => {
                assert!(initialized);
                let Some(source) = request["params"]["sessionId"].as_str() else {
                    println!(
                        "{}",
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32602, "message": "Missing sessionId"}})
                    );
                    std::io::stdout().flush().unwrap();
                    continue;
                };
                let source_path = transcript_path(home, source);
                let Ok(history) = std::fs::read_to_string(&source_path) else {
                    println!(
                        "{}",
                        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32002, "message": format!("Session not found: {source}")}})
                    );
                    std::io::stdout().flush().unwrap();
                    continue;
                };
                match mode {
                    Some("error") => {
                        println!(
                            "{}",
                            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32600, "message": "mock agy fork rejected"}})
                        );
                        std::io::stdout().flush().unwrap();
                        continue;
                    }
                    Some("invalid") => {
                        println!(
                            "{}",
                            json!({"jsonrpc": "2.0", "id": id, "result": {"sessionId": source}})
                        );
                        std::io::stdout().flush().unwrap();
                        continue;
                    }
                    _ => {}
                }
                let fork = format!("mock-agy-{}", uuid::Uuid::new_v4());
                let fork_path = transcript_path(home, &fork);
                std::fs::create_dir_all(fork_path.parent().unwrap()).unwrap();
                std::fs::write(&fork_path, history).unwrap();
                let marker = home.join(format!("mock-agy-acp-active-{fork}"));
                std::fs::write(&marker, "ACP owns fork until close/EOF").unwrap();
                active = Some(marker);
                // Real ACP servers can interleave notifications before replies.
                println!(
                    "{}",
                    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": fork}})
                );
                json!({"sessionId": fork})
            }
            "session/close" => {
                if let Some(path) = active.take() {
                    let _ = std::fs::remove_file(path);
                }
                json!({})
            }
            other => {
                println!(
                    "{}",
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {other}")}})
                );
                std::io::stdout().flush().unwrap();
                continue;
            }
        };
        println!("{}", json!({"jsonrpc": "2.0", "id": id, "result": result}));
        std::io::stdout().flush().unwrap();
    }
    if let Some(path) = active {
        let _ = std::fs::remove_file(path);
    }
    if mode == Some("exit-failure") {
        eprintln!("mock agy acp shutdown failed");
        std::process::exit(1);
    }
}

fn main() {
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME must be set"));
    if real_home().is_some_and(|real| real == home) {
        eprintln!("mock_agy: refusing to run with the real home directory as HOME");
        std::process::exit(2);
    }
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    if raw_args.iter().any(|arg| arg == "acp") {
        run_acp(&raw_args, &home);
        return;
    }
    let (args, resume, settings) = launch_args();
    // Like agy, start a conversation (and fire SessionStart) only at the first
    // prompt; a resumed conversation fires none.
    let mut session_started = resume.is_some();
    let cwd = std::env::current_dir().unwrap();
    // Like agy, ask whether to trust a folder the settings do not trust.
    let mut untrusted = !settings["trustedWorkspaces"]
        .as_array()
        .is_some_and(|folders| folders.contains(&json!(cwd)));
    let conversation = resume.unwrap_or_else(|| format!("mock-agy-{}", uuid::Uuid::new_v4()));
    assert!(
        !home
            .join(format!("mock-agy-acp-active-{conversation}"))
            .exists(),
        "slopd must close agy acp before resuming fork {conversation}"
    );
    let hooks_path = home.join(".gemini/config/hooks.json");
    let hooks = std::fs::read_to_string(&hooks_path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| json!({}));
    let mut launches = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("mock-agy-launches.jsonl"))
        .expect("open mock agy launch log");
    writeln!(
        launches,
        "{}",
        json!({"conversationId": conversation, "args": args, "cwd": cwd})
    )
    .unwrap();
    let agy = Agy {
        home,
        hooks,
        conversation,
        cwd,
    };
    if raw_args.iter().any(|arg| arg == "--mock-run-child-probe") {
        // A separate agy process starts its own root conversation, without
        // registering as a subagent of the process that launched it.
        agy.fire("SessionStart", json!({"lastUserInput": "child prompt"}));
        agy.step("USER_EXPLICIT", "USER_INPUT", "child prompt");
        agy.fire(
            "PreInvocation",
            json!({"invocationNum": 0, "lastUserInput": "child prompt"}),
        );
        agy.step("MODEL", "PLANNER_RESPONSE", "child reply");
        agy.fire("PostInvocation", json!({"invocationNum": 0}));
        agy.stop("NO_TOOL_CALL", "");
        return;
    }

    let original = unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        libc::tcgetattr(0, &mut termios);
        let original = termios;
        libc::cfmakeraw(&mut termios);
        libc::tcsetattr(0, libc::TCSANOW, &termios);
        original
    };
    let mut stdout = std::io::stdout();
    stdout.write_all(b"\x1b[?2004h").unwrap();
    if untrusted {
        print!(
            "Accessing workspace:\r\nDo you trust the contents of this project?\r\n> Yes, I trust this folder\r\n  No, exit\r\n"
        );
    }
    println!("mock agy conversation: {}\r", agy.conversation);
    stdout.flush().unwrap();

    let report = |state: &str, id: &str| {
        for key in ["statusLine", "title"] {
            if let Some(command) = settings[key]["command"].as_str()
                && command.contains("AgyStatus")
            {
                agy.run_handler(
                    key,
                    "AgyStatus",
                    command,
                    &json!({
                        "agent_state": state, "conversation_id": id,
                    }),
                );
            }
        }
    };
    if let Some(delay) = args
        .windows(2)
        .find(|pair| pair[0] == "--mock-slow-remote-control-ms")
    {
        report("initializing", "");
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_millis(delay[1].parse().unwrap());
        while std::time::Instant::now() < deadline {
            // Remote-control setup discards input pasted before it finishes.
            let _ = byte_within(10);
        }
    }
    report(
        "idle",
        if session_started {
            &agy.conversation
        } else {
            ""
        },
    );
    let mut hijack = args.iter().any(|arg| arg == "--mock-hijack-first-prompt");
    let no_transcript = args.iter().any(|arg| arg == "--mock-no-transcript");
    let mut line = Vec::new();
    let mut active = false;
    let mut pasting = false;
    while let Some(byte) = read_stdin_byte() {
        match byte {
            0x03 | 0x04 => break,
            0x15 => line.clear(),
            0x1b => {
                // `ESC [ 200 ~` starts a paste and `ESC [ 201 ~` ends it; a
                // lone Escape cancels the running turn.
                let mut marker = Vec::new();
                while marker.len() < 5 {
                    match byte_within(50) {
                        Some(next) => marker.push(next),
                        None => break,
                    }
                }
                match marker.as_slice() {
                    b"[200~" => pasting = true,
                    b"[201~" => pasting = false,
                    // agy cancels the turn without firing Stop.
                    _ if active => active = false,
                    _ => {}
                }
            }
            b'\r' | b'\n' if pasting => line.push(b'\n'),
            b'\r' | b'\n' if untrusted => {
                // Enter answers "Yes, I trust this folder"; typed text is lost.
                untrusted = false;
                line.clear();
                std::fs::write(
                    agy.home.join("mock-agy-trusted"),
                    agy.cwd.to_string_lossy().as_bytes(),
                )
                .unwrap();
            }
            b'\r' | b'\n' => {
                let prompt = String::from_utf8_lossy(&line).trim().to_string();
                line.clear();
                if prompt.is_empty() {
                    continue;
                }
                let command = match parse_mock_command(&prompt) {
                    Ok(command) => command,
                    Err(error) => {
                        eprintln!("mock_agy: {error}");
                        break;
                    }
                };
                if !session_started {
                    session_started = true;
                    agy.fire("SessionStart", json!({"lastUserInput": prompt}));
                }
                if !no_transcript {
                    agy.step(
                        "USER_EXPLICIT",
                        "USER_INPUT",
                        &format!("<USER_REQUEST>\n{prompt}\n</USER_REQUEST>"),
                    );
                }
                if hijack {
                    report("working", &agy.conversation);
                }
                agy.fire(
                    "PreInvocation",
                    json!({"invocationNum": 0, "initialNumSteps": 0, "lastUserInput": prompt}),
                );
                if hijack {
                    // The orphan still fired a matching hook and recorded the
                    // prompt. Only the interactive client observed the switch.
                    hijack = false;
                    report("idle", "other-conversation");
                } else {
                    report("working", &agy.conversation);
                }
                match command {
                    Some(MockCommand::Active) => active = true,
                    Some(MockCommand::Tool) => {
                        active = true;
                        agy.fire(
                            "PreToolUse",
                            json!({"toolCall": {"id": "tool-1", "name": "run_command", "args": {}}, "stepIdx": 1}),
                        );
                    }
                    Some(MockCommand::FailOnce) => {
                        agy.fire("PostInvocation", json!({"invocationNum": 0}));
                        agy.stop("ERROR", "mock agy failure");
                    }
                    Some(MockCommand::Help) | None => {
                        if prompt == "spawn-child-agy-probe" {
                            agy.fire(
                                "PreToolUse",
                                json!({"toolCall": {"id": "tool-child", "name": "run_command", "args": {}}, "stepIdx": 1}),
                            );
                            let status = Command::new(std::env::current_exe().unwrap())
                                .arg("--mock-run-child-probe")
                                .env("ANTIGRAVITY_ROOT_CONVERSATION_ID", &agy.conversation)
                                .status()
                                .expect("spawn child mock_agy");
                            assert!(status.success(), "child mock_agy failed: {status}");
                        }
                        let reply = if command.is_some() {
                            MOCK_HELP.replace('\n', "\r\n")
                        } else {
                            format!("mock response: {prompt}")
                        };
                        print!("{reply}\r\n");
                        let _ = std::io::stdout().flush();
                        if !no_transcript {
                            agy.step("MODEL", "PLANNER_RESPONSE", &reply);
                        }
                        agy.fire("PostInvocation", json!({"invocationNum": 0}));
                        agy.stop("NO_TOOL_CALL", "");
                    }
                    Some(other) => {
                        eprintln!("mock_agy: unsupported command {other:?}");
                        break;
                    }
                }
            }
            value => line.push(value),
        }
    }
    unsafe {
        libc::tcsetattr(0, libc::TCSANOW, &original);
    }
}
