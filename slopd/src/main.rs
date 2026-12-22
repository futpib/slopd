use clap::{Parser, Subcommand};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Mutex, Notify};
use tracing::{debug, error, info, trace, warn};

mod agy;
mod backend;
mod codex;
mod continuation;
mod grok;
mod journal;
mod mcp;
mod opencode;
mod opencode_v2;
mod pools;
mod provider;
mod tmux_focus;
use backend::*;
use provider::ProviderManager;

// Capture before a package upgrade replaces the running binary. On Linux,
// current_exe() would then append " (deleted)", which cannot launch a pane.
static DAEMON_EXECUTABLE: std::sync::LazyLock<std::io::Result<std::path::PathBuf>> =
    std::sync::LazyLock::new(std::env::current_exe);

#[derive(Parser)]
#[command(name = "slopd", about = "Agent session manager daemon", version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GIT_COMMIT"), ")"))]
struct Cli {
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
    /// Override the executable used to spawn Claude sessions (default: from config or "claude").
    /// Specify the program and optional arguments, e.g. --executable claude --foo --bar
    #[arg(long, num_args = 1.., allow_hyphen_values = true)]
    executable: Option<Vec<String>>,
    /// Read configuration from this file instead of the default
    /// `$XDG_CONFIG_HOME/slopd/config.toml`. Supports `~` and `$VAR` expansion.
    /// Lets a second slopd instance run from its own config (give it a distinct
    /// `[tmux] socket`/`session` and `[control] socket`).
    #[arg(long, value_name = "PATH")]
    config: Option<std::path::PathBuf>,
    /// Listen on this control socket, overriding `[control] socket` and the
    /// default `$XDG_RUNTIME_DIR/slopd/slopd.sock`. Supports `~` and `$VAR`
    /// expansion.
    /// `slopctl` must be given the same `--socket` to reach this instance;
    /// injected hook commands carry it automatically so spawned panes report
    /// back here. This is the clean way to isolate a second instance's control
    /// socket without juggling `$XDG_RUNTIME_DIR`.
    #[arg(long, value_name = "PATH")]
    socket: Option<std::path::PathBuf>,
    #[command(subcommand)]
    command: Option<CliCommand>,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Remove slopctl hook entries from Claude and Codex hook files.
    UninjectHooks,
    /// Own a private OpenCode 2 server for the lifetime of its terminal client.
    #[command(hide = true)]
    OpencodeRun {
        #[arg(long)]
        port: u16,
        #[arg(long)]
        session: String,
        #[arg(long)]
        create_session: bool,
        #[arg(long, allow_hyphen_values = true)]
        server_arg: Vec<String>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

fn tmux(config: &libslop::SlopdConfig) -> tokio::process::Command {
    tmux_command(config, false)
}

fn tmux_command(config: &libslop::SlopdConfig, scoped: bool) -> tokio::process::Command {
    let mut cmd = if scoped {
        let mut cmd = tokio::process::Command::new("systemd-run");
        cmd.args(["--user", "--scope", "--quiet", "--", "tmux"])
            .env_remove("SLOPD_TMUX_SCOPE");
        cmd
    } else {
        tokio::process::Command::new("tmux")
    };
    if let Some(socket) = &config.tmux.socket {
        let socket = libslop::expand_path(socket);
        cmd.args(["-S", socket.to_str().unwrap()]);
    }
    cmd
}

fn raw_terminal(path: &str) -> bool {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY | libc::O_NONBLOCK)
        .open(path)
    else {
        return false;
    };
    let mut term = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: the fd stays open; tcgetattr initializes term on success.
    unsafe {
        libc::tcgetattr(file.as_raw_fd(), term.as_mut_ptr()) == 0
            && term.assume_init().c_lflag & libc::ICANON == 0
    }
}

const TMUX_SERVER_BOOT_OPTION: &str = "@slopd_server_boot_id";

/// Resolve the current tmux session incarnation. The server UUID is installed
/// once as a global tmux option and therefore survives slopd restarts but not a
/// tmux-server restart. `#{session_id}` distinguishes a session that was killed
/// and recreated while the server itself stayed alive.
async fn tmux_generation(config: &libslop::SlopdConfig) -> Result<journal::GenerationKey, String> {
    let lock_name = "slopd-server-boot-id";
    let locked = tmux(config)
        .args(["wait-for", "-L", lock_name])
        .output()
        .await
        .map_err(|e| format!("failed to lock tmux boot id: {e}"))?;
    if !locked.status.success() {
        return Err(format!(
            "failed to lock tmux boot id: {}",
            String::from_utf8_lossy(&locked.stderr).trim()
        ));
    }

    let result = async {
        let shown = tmux(config)
            .args(["show-options", "-gqv", TMUX_SERVER_BOOT_OPTION])
            .output()
            .await
            .map_err(|e| format!("failed to read tmux boot id: {e}"))?;
        let mut boot_id = String::from_utf8_lossy(&shown.stdout).trim().to_string();
        if boot_id.is_empty() {
            boot_id = uuid::Uuid::new_v4().to_string();
            let set = tmux(config)
                .args(["set-option", "-gq", TMUX_SERVER_BOOT_OPTION, &boot_id])
                .output()
                .await
                .map_err(|e| format!("failed to set tmux boot id: {e}"))?;
            if !set.status.success() {
                return Err(format!(
                    "failed to set tmux boot id: {}",
                    String::from_utf8_lossy(&set.stderr).trim()
                ));
            }
        }

        let session = config.tmux.session();
        let shown = tmux(config)
            .args(["display-message", "-p", "-t", &session, "#{session_id}"])
            .output()
            .await
            .map_err(|e| format!("failed to read tmux session id: {e}"))?;
        if !shown.status.success() {
            return Err(format!(
                "failed to read tmux session id: {}",
                String::from_utf8_lossy(&shown.stderr).trim()
            ));
        }
        let session_id = String::from_utf8_lossy(&shown.stdout).trim().to_string();
        if session_id.is_empty() {
            return Err("tmux returned an empty session id".to_string());
        }
        Ok(journal::GenerationKey {
            tmux_boot_id: boot_id,
            tmux_session_id: session_id,
        })
    }
    .await;

    let _ = tmux(config)
        .args(["wait-for", "-U", lock_name])
        .output()
        .await;
    result
}

async fn tmux_set_pane_option(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    option: &str,
    value: &str,
) -> std::io::Result<std::process::ExitStatus> {
    tmux(config)
        .args(["set-option", "-t", pane_id, "-p", option, value])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
}

async fn tmux_unset_pane_option(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    option: &str,
) -> std::io::Result<std::process::ExitStatus> {
    tmux(config)
        .args(["set-option", "-t", pane_id, "-p", "-u", option])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
}

async fn tmux_send_keys(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    keys: &str,
) -> std::io::Result<std::process::ExitStatus> {
    let result = tmux(config)
        .args(["send-keys", "-t", pane_id, keys])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()
        .await;
    let (kind, detail, size_hint) = match result {
        Ok(output) if output.status.success() => return Ok(output.status),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            // tmux can report either error for an oversized command, depending
            // on whether it overflows before or after adding the protocol header.
            let size_hint = stderr == "command too long" || stderr == "failed to send command";
            let detail = if stderr.is_empty() {
                output.status.to_string()
            } else {
                stderr
            };
            (std::io::ErrorKind::Other, detail, size_hint)
        }
        Err(error) => (
            error.kind(),
            error.to_string(),
            error.raw_os_error() == Some(libc::E2BIG),
        ),
    };
    let mut message = format!(
        "tmux send-keys failed for pane {pane_id} (input: {} bytes): {detail}",
        keys.len()
    );
    if size_hint {
        message.push_str(
            "; tmux's command limit is approximately 16 KiB including overhead; \
             shorten the input or send a path to a file the agent can read",
        );
    }
    Err(std::io::Error::new(kind, message))
}

async fn tmux_paste_text(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    text: &str,
) -> std::io::Result<std::process::ExitStatus> {
    static NEXT_BUFFER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let buffer = format!(
        "slopd-paste-{}-{}",
        std::process::id(),
        NEXT_BUFFER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let mut child = tmux(config)
        .args([
            "load-buffer",
            "-b",
            &buffer,
            "-",
            ";",
            "paste-buffer",
            "-p",
            "-d",
            "-b",
            &buffer,
            "-t",
            pane_id,
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "tmux load-buffer stdin was not piped",
        )
    })?;
    stdin.write_all(text.as_bytes()).await?;
    drop(stdin);
    child.wait().await
}

/// Claude may treat Enter as a literal newline. Type the prompt only once
/// and retry just the submit key until UserPromptSubmit acknowledges it.
async fn submit_claude_input(
    config: &libslop::SlopdConfig,
    state: &PaneState,
    pane_id: &str,
    timeout_secs: u64,
    automatic: bool,
) -> Result<(), String> {
    use std::time::Duration;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let mut backoff = send_initial_backoff();
    let submitted = state.prompt_submitted.notified();
    tokio::pin!(submitted);
    loop {
        if automatic && *state.detailed_state.lock().unwrap() != libslop::PaneDetailedState::Ready {
            return Err("pane stopped accepting input".into());
        }
        tmux_send_keys(config, pane_id, "Enter")
            .await
            .map_err(|e| e.to_string())?;
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "timed out after {timeout_secs}s waiting for UserPromptSubmit on pane {pane_id}"
            ));
        }
        if tokio::time::timeout(backoff.min(remaining), &mut submitted)
            .await
            .is_ok()
        {
            return Ok(());
        }
        backoff = (backoff * 2).min(Duration::from_secs(2));
    }
}

/// Submit a retry or reboot continuation through the backend's normal transport.
async fn submit_auto_continue(
    config: &libslop::SlopdConfig,
    state: &PaneState,
    pane_id: &str,
    prompt: &str,
    typing: tokio::sync::MutexGuard<'_, ()>,
) -> bool {
    let notified = state.prompt_submitted.notified();
    if let Some(oc) = state.opencode() {
        return oc.client.send_message(&oc.session_id, prompt).await.is_ok()
            && tokio::time::timeout(std::time::Duration::from_secs(10), notified)
                .await
                .is_ok();
    }
    if let Some(client) = state.grok().and_then(|runtime| runtime.client())
        && client.prompt(prompt).await.is_ok()
    {
        return tokio::time::timeout(std::time::Duration::from_secs(10), notified)
            .await
            .is_ok();
    }

    if let PaneRuntime::Agy(agy) = state.runtime() {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        return submit_agy_input(config, &agy, pane_id, prompt.into(), deadline, typing)
            .await
            .is_ok();
    }
    let settle_before_enter = matches!(
        state.runtime().backend(),
        libslop::Backend::Codex | libslop::Backend::Grok
    );
    let typed = if settle_before_enter {
        matches!(tmux_send_keys(config, pane_id, "C-u").await, Ok(status) if status.success())
            && matches!(
                tmux_paste_text(config, pane_id, prompt).await,
                Ok(status) if status.success()
            )
    } else {
        matches!(
            tmux_send_keys(config, pane_id, prompt).await,
            Ok(status) if status.success()
        )
    };
    if !typed {
        return false;
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    if !settle_before_enter {
        return submit_claude_input(config, state, pane_id, 10, true)
            .await
            .is_ok();
    }
    if !matches!(
        tmux_send_keys(config, pane_id, "Enter").await,
        Ok(status) if status.success()
    ) {
        return false;
    }
    tokio::time::timeout(std::time::Duration::from_secs(10), notified)
        .await
        .is_ok()
}

/// Serialize the keystrokes but leave interrupts and session changes free
/// to proceed while waiting for the interactive client to confirm delivery.
async fn submit_agy_input(
    config: &libslop::SlopdConfig,
    agy: &AgyState,
    pane_id: &str,
    prompt: String,
    deadline: tokio::time::Instant,
    typing: tokio::sync::MutexGuard<'_, ()>,
) -> Result<(), String> {
    if tokio::time::Instant::now() >= deadline {
        return Err(format!("timed out waiting to type on pane {pane_id}"));
    }
    if agy.session.lock().unwrap().pending_prompt().is_some() {
        return Err(format!(
            "another prompt is waiting for confirmation on pane {pane_id}"
        ));
    }
    let check = |result: std::io::Result<std::process::ExitStatus>| match result {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(format!("tmux input for pane {pane_id} exited {status}")),
        Err(e) => Err(e.to_string()),
    };
    check(tmux_send_keys(config, pane_id, "C-u").await)?;
    check(tmux_paste_text(config, pane_id, &prompt).await)?;
    let prompt = Arc::new(prompt);
    let accepted = agy.session.lock().unwrap().begin(&prompt);
    check(tmux_send_keys(config, pane_id, "Enter").await)?;
    drop(typing);
    match tokio::time::timeout_at(deadline, accepted).await {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => {
            Err("the active Antigravity conversation changed during submission".into())
        }
        Ok(Err(_)) => Err(format!("prompt submission cancelled on pane {pane_id}")),
        Err(_) => Err(format!(
            "timed out confirming prompt delivery to the active Antigravity conversation on pane {pane_id}"
        )),
    }
}

/// Events that can cause a pane state transition.
enum PaneStateEvent<'a> {
    /// slopd startup recovery or new pane creation.
    Init,
    /// A hook fired by a hook-driven agent (received via the hook socket).
    Hook {
        event: &'a str,
        notification_type: Option<&'a str>,
        /// Whether the compaction a PostCompact closes began on a ready pane.
        compaction_began_ready: bool,
    },
    /// A transcript record was observed.
    TranscriptRecord {
        backend: libslop::Backend,
        record_type: &'a str,
        record: &'a serde_json::Value,
        active_prompt_id: Option<&'a str>,
        grok_unbound_prompt_active: bool,
    },
}

/// Pure reducer: given the current state and an event, returns the new state
/// (or None if the event doesn't cause a transition).
fn reduce_pane_state(
    current: &libslop::PaneDetailedState,
    event: &PaneStateEvent,
) -> Option<libslop::PaneDetailedState> {
    match event {
        PaneStateEvent::Init => Some(libslop::PaneDetailedState::BootingUp),

        PaneStateEvent::Hook {
            event,
            notification_type,
            compaction_began_ready,
        } => reduce_hook_event(current, event, *notification_type, *compaction_began_ready),

        PaneStateEvent::TranscriptRecord {
            backend: libslop::Backend::Codex,
            record,
            ..
        } => {
            let next = codex::transcript_state(record);
            if matches!(
                current,
                libslop::PaneDetailedState::AwaitingInputPermission
                    | libslop::PaneDetailedState::AwaitingInputElicitation
            ) && next.is_some()
            {
                // Hooks are authoritative while Codex is waiting on the user.
                // A lagging task_complete from the preceding turn must not
                // clear the dialog; doing so lets the current task_started
                // record strand the pane back in BusyProcessing.
                None
            } else {
                next
            }
        }

        // agy's state comes from its hooks; its transcript only carries text.
        PaneStateEvent::TranscriptRecord {
            backend: libslop::Backend::Agy,
            ..
        } => None,

        PaneStateEvent::TranscriptRecord {
            backend: libslop::Backend::Grok,
            record,
            active_prompt_id,
            grok_unbound_prompt_active,
            ..
        } => grok::transcript_state(record, *active_prompt_id, *grok_unbound_prompt_active),

        PaneStateEvent::TranscriptRecord {
            record_type,
            record,
            ..
        } => {
            match *record_type {
                // `progress` records with `data.type: "hook_progress"` carry the
                // hook event name in `data.hookEvent`. Replay them like hooks.
                "progress" => {
                    let hook_event = record.get("data").and_then(|d| {
                        if d.get("type").and_then(|t| t.as_str()) == Some("hook_progress") {
                            d.get("hookEvent").and_then(|e| e.as_str())
                        } else {
                            None
                        }
                    });
                    hook_event.and_then(|e| reduce_hook_event(current, e, None, false))
                }

                // `system` with `subtype: "turn_duration"` marks the end of a turn —
                // Claude is idle and ready for input.
                "system"
                    if record.get("subtype").and_then(|s| s.as_str()) == Some("turn_duration") =>
                {
                    Some(libslop::PaneDetailedState::Ready)
                }

                // When Claude is interrupted while awaiting permission or elicitation
                // input, it writes transcript `user` events (tool rejection + interrupt
                // message) but does NOT fire any hooks.
                "user"
                    if matches!(
                        current,
                        libslop::PaneDetailedState::AwaitingInputPermission
                            | libslop::PaneDetailedState::AwaitingInputElicitation
                    ) =>
                {
                    Some(libslop::PaneDetailedState::Ready)
                }

                _ => None,
            }
        }
    }
}

/// Map a hook event name to the resulting detailed state. `current` is the
/// pane's state before the hook; `compaction_began_ready` says whether the
/// compaction a PostCompact closes started on a ready pane.
fn reduce_hook_event(
    current: &libslop::PaneDetailedState,
    event: &str,
    notification_type: Option<&str>,
    compaction_began_ready: bool,
) -> Option<libslop::PaneDetailedState> {
    match event {
        "SessionStart" => Some(libslop::PaneDetailedState::Ready),
        "UserPromptSubmit" => Some(libslop::PaneDetailedState::BusyProcessing),
        // agy: a model call starts or its tool calls finished.
        "PreInvocation" | "PostInvocation" => Some(libslop::PaneDetailedState::BusyProcessing),
        "Stop" | "StopFailure" | "StopCancelled" => Some(libslop::PaneDetailedState::Ready),
        "PreToolUse" => Some(libslop::PaneDetailedState::BusyToolUse),
        "PostToolUse" | "PostToolUseFailure" => Some(libslop::PaneDetailedState::BusyProcessing),
        "PermissionRequest" => Some(libslop::PaneDetailedState::AwaitingInputPermission),
        "PermissionDenied" => Some(libslop::PaneDetailedState::BusyProcessing),
        "SubagentStart" => Some(libslop::PaneDetailedState::BusySubagent),
        // A SubagentStop on a ready pane has no turn to resume. Claude runs
        // helper agents of its own after a turn is over (the next-prompt
        // suggestion right after Stop, the recap a few minutes later); they
        // fire SubagentStop with no SubagentStart and an empty agent_type, and
        // nothing follows them, so resuming left idle panes busy until their
        // next prompt. Compaction's summarizer is one too, and its PostCompact
        // decides how the compaction ends.
        "SubagentStop" => (!matches!(
            current,
            libslop::PaneDetailedState::Ready | libslop::PaneDetailedState::BusyCompacting
        ))
        .then_some(libslop::PaneDetailedState::BusyProcessing),
        "ElicitationResult" => Some(libslop::PaneDetailedState::BusyProcessing),
        "PreCompact" => Some(libslop::PaneDetailedState::BusyCompacting),
        // Compaction returns the pane to what it interrupted. Claude compacts
        // idle sessions on its own before the prompt cache expires, and no Stop
        // follows that, so a compaction that began on a ready pane ends ready.
        "PostCompact" if compaction_began_ready => Some(libslop::PaneDetailedState::Ready),
        "PostCompact" => Some(libslop::PaneDetailedState::BusyProcessing),
        "Elicitation" => Some(libslop::PaneDetailedState::AwaitingInputElicitation),
        // Claude fires Notification with notification_type "idle_prompt"
        // ("Claude is waiting for your input") when it returns to the prompt.
        // This is the authoritative idle signal and the only recovery for
        // turns that end without a clean Stop (e.g. SubagentStop after a
        // /clear-over-busy race) — without it the pane stays stuck busy.
        // Other Notification types (permission, etc.) must not clear state.
        "Notification" if notification_type == Some("idle_prompt") => {
            Some(libslop::PaneDetailedState::Ready)
        }
        "Notification" if notification_type == Some("permission_prompt") => {
            Some(libslop::PaneDetailedState::AwaitingInputPermission)
        }
        _ => None,
    }
}

async fn set_pane_detailed_state(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    detailed: &libslop::PaneDetailedState,
    previous: Option<&libslop::PaneDetailedState>,
    event_tx: &EventTx,
    panes: &PaneMap,
) {
    set_pane_detailed_state_inner(
        config, pane_id, detailed, previous, true, None, event_tx, panes,
    )
    .await;
}

#[derive(Clone, Copy)]
enum GrokTerminalGuard<'a> {
    ActivePrompt(&'a str),
    NoActivePrompt,
}

async fn set_grok_terminal_detailed_state(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    detailed: &libslop::PaneDetailedState,
    previous: Option<&libslop::PaneDetailedState>,
    guard: GrokTerminalGuard<'_>,
    event_tx: &EventTx,
    panes: &PaneMap,
) {
    set_pane_detailed_state_inner(
        config,
        pane_id,
        detailed,
        previous,
        true,
        Some(guard),
        event_tx,
        panes,
    )
    .await;
}

async fn set_hook_detailed_state(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    detailed: &libslop::PaneDetailedState,
    previous: Option<&libslop::PaneDetailedState>,
    event_tx: &EventTx,
    panes: &PaneMap,
) {
    set_pane_detailed_state_inner(
        config, pane_id, detailed, previous, false, None, event_tx, panes,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn set_pane_detailed_state_inner(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    detailed: &libslop::PaneDetailedState,
    previous: Option<&libslop::PaneDetailedState>,
    reject_stale: bool,
    grok_terminal_guard: Option<GrokTerminalGuard<'_>>,
    event_tx: &EventTx,
    panes: &PaneMap,
) {
    let pane_state = panes.get_or_insert(pane_id);
    let _guard = pane_state.state_update_mutex.lock().await;

    if let Some(guard) = grok_terminal_guard {
        let mut active = pane_state.grok_active_prompt_id.lock().unwrap();
        let matches = match guard {
            GrokTerminalGuard::ActivePrompt(expected) => active.as_deref() == Some(expected),
            GrokTerminalGuard::NoActivePrompt => {
                active.is_none()
                    && pane_state
                        .grok_unbound_prompt_active
                        .load(std::sync::atomic::Ordering::Acquire)
            }
        };
        if !matches {
            return;
        }
        *active = None;
        pane_state
            .grok_unbound_prompt_active
            .store(false, std::sync::atomic::Ordering::Release);
    }

    // State sources run concurrently (hooks, transcript tailers, and backend
    // drivers). A transition can become stale while it is waiting to enter
    // this function; applying it would overwrite both the in-memory state and
    // tmux options established by a newer event. Treat `previous` as an
    // optimistic compare-and-set guard, while initialization (`None`) remains
    // unconditional.
    {
        let mut current = pane_state.detailed_state.lock().unwrap();
        if reject_stale && previous.is_some_and(|expected| &*current != expected) {
            return;
        }
        // Guard Init against TOCTOU: a fast-starting process can fire SessionStart
        // between Run's unlocked check and acquiring state_update_mutex. Never
        // overwrite an already-advanced state back to BootingUp.
        if *detailed == libslop::PaneDetailedState::BootingUp
            && previous.is_none()
            && *current != libslop::PaneDetailedState::BootingUp
        {
            return;
        }
        *current = detailed.clone();
    }
    if !reject_stale {
        // Only live hook transitions are unconditional. Historical transcript
        // replay must not arm or clear an interrupted turn.
        panes.track_turn(pane_id, &pane_state);
    }
    let simple = detailed.to_simple();
    for (opt, val) in [
        (libslop::TmuxOption::SlopdState, simple.as_str()),
        (libslop::TmuxOption::SlopdDetailedState, detailed.as_str()),
    ] {
        if let Err(e) = tmux_set_pane_option(config, pane_id, opt.as_str(), val).await {
            warn!("failed to set {} on pane {}: {}", opt.as_str(), pane_id, e);
        }
    }
    let previous_simple = previous.map(|p| p.to_simple());
    if previous_simple.as_ref() != Some(&simple) {
        let _ = event_tx.send(libslop::Record {
            source: "slopd".to_string(),
            event_type: "StateChange".to_string(),
            pane_id: Some(pane_id.to_string()),
            payload: serde_json::json!({
                "state": simple.as_str(),
                "previous_state": previous_simple.as_ref().map(|s| s.as_str()),
            }),
            cursor: None,
        });
    }

    let _ = event_tx.send(libslop::Record {
        source: "slopd".to_string(),
        event_type: "DetailedStateChange".to_string(),
        pane_id: Some(pane_id.to_string()),
        payload: serde_json::json!({
            "detailed_state": detailed.as_str(),
            "previous_detailed_state": previous.map(|p| p.as_str()),
        }),
        cursor: None,
    });
}

/// Exponential-backoff policy for auto-continue retries. A plain copy of the
/// three relevant `[run]` config knobs, so the retry decision logic stays pure
/// and unit-testable without constructing a whole `SlopdConfig`.
#[derive(Clone, Copy, Debug)]
struct BackoffPolicy {
    max_attempts: u32,
    initial_backoff_ms: u64,
    /// Optional ceiling on the per-retry delay. `None` lets the delay keep
    /// doubling uncapped; `Some(ms)` flattens the schedule into steady polling
    /// once the delay reaches `ms`.
    max_backoff_ms: Option<u64>,
}

impl BackoffPolicy {
    fn from_config(cfg: &libslop::SlopdRunConfig) -> Self {
        Self {
            max_attempts: cfg.max_retry_attempts,
            initial_backoff_ms: cfg.initial_backoff_ms,
            max_backoff_ms: cfg.max_backoff_ms,
        }
    }

    /// Delay before the `attempt`-th retry (1-based): `initial * 2^(attempt-1)`,
    /// optionally capped at `max_backoff_ms`. The exponent is clamped and the
    /// multiply saturates, so a long streak can't overflow — uncapped, the delay
    /// just grows until it saturates `u64`.
    fn delay_ms(&self, attempt: u32) -> u64 {
        let delay = self
            .initial_backoff_ms
            .saturating_mul(2_u64.pow(attempt.saturating_sub(1).min(63)));
        match self.max_backoff_ms {
            Some(cap) => delay.min(cap),
            None => delay,
        }
    }
}

/// Retry state for auto-continue on StopFailure.
#[derive(Clone, Debug)]
struct RetryState {
    attempt_count: u32,
    next_send_at: tokio::time::Instant,
}

#[derive(Clone, Copy, Debug)]
struct RetrySchedule {
    attempt: u32,
    delay_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct CodexFailureState {
    cursor: u64,
    retry_schedule: Option<RetrySchedule>,
}

impl RetryState {
    /// Given the previous retry state (if any) and the backoff policy, compute
    /// the next retry to schedule — or `None` once the attempt cap is exceeded.
    /// Pure aside from the injected `now`, so the whole backoff-and-give-up
    /// policy is unit-testable without a clock or any I/O.
    fn next(
        prev: Option<&RetryState>,
        policy: &BackoffPolicy,
        now: tokio::time::Instant,
    ) -> Option<RetryState> {
        let attempt = prev.map_or(1, |s| s.attempt_count + 1);
        if attempt > policy.max_attempts {
            return None;
        }
        Some(RetryState {
            attempt_count: attempt,
            next_send_at: now + tokio::time::Duration::from_millis(policy.delay_ms(attempt)),
        })
    }

    /// Whether this state still matches a retry that was scheduled for
    /// (`attempt`, `at`). A manual prompt or a clean Stop replaces/clears the
    /// per-pane retry state, so a delayed sender uses this to detect that its
    /// scheduled retry was superseded and bail out.
    fn matches(&self, attempt: u32, at: tokio::time::Instant) -> bool {
        self.attempt_count == attempt && self.next_send_at == at
    }
}

fn schedule_auto_continue(
    pane_id: &str,
    reason: &'static str,
    config: &Arc<libslop::SlopdConfig>,
    panes: &PaneMap,
) -> Option<RetrySchedule> {
    if !config.run.auto_continue_on_failure {
        return None;
    }
    let pane_state = panes.get_or_insert(pane_id);
    let backend = pane_state.runtime().backend();
    let session_id = pane_state.identity.lock().unwrap().session_id.clone();
    let prompt = match pane_state.opencode() {
        Some(oc) => oc.last_prompt.lock().unwrap().clone()?,
        None => "continue".to_string(),
    };
    let policy = BackoffPolicy::from_config(&config.run);
    let now = tokio::time::Instant::now();
    let next = {
        let mut retry_guard = pane_state.retry_state.lock().unwrap();
        match RetryState::next(retry_guard.as_ref(), &policy, now) {
            Some(next) => {
                *retry_guard = Some(next.clone());
                next
            }
            None => {
                *retry_guard = None;
                debug!(
                    "{}: pane {} exceeded max attempts ({}), giving up",
                    reason, pane_id, config.run.max_retry_attempts
                );
                return None;
            }
        }
    };
    let attempt = next.attempt_count;
    let next_send_instant = next.next_send_at;
    let delay = next_send_instant.saturating_duration_since(now);
    let schedule = RetrySchedule {
        attempt,
        delay_ms: delay.as_millis().min(u128::from(u64::MAX)) as u64,
    };
    let pane_id = pane_id.to_string();
    let config = config.clone();
    let panes = panes.clone();

    tokio::spawn(async move {
        let delay = next_send_instant.saturating_duration_since(tokio::time::Instant::now());
        if !delay.is_zero() {
            debug!(
                "{}: pane {} will auto-continue in {:?}",
                reason, pane_id, delay
            );
            tokio::time::sleep(delay).await;
        }

        // Revalidate after waiting for typing and transcript/hook updates.
        // A manual send, interrupt, session switch, or newer failure can have
        // superseded this attempt while it slept or waited for either lock.
        let typing = pane_state.type_mutex.lock().await;
        let binding = pane_state.session_binding_mutex.lock().await;
        let should_send = panes.get(&pane_id).is_some_and(|current| {
            Arc::ptr_eq(&current, &pane_state)
                && current.runtime().backend() == backend
                && current.identity.lock().unwrap().session_id == session_id
                && *current.detailed_state.lock().unwrap() == libslop::PaneDetailedState::Ready
                && current
                    .retry_state
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|retry| retry.matches(attempt, next_send_instant))
        });
        if !should_send {
            pane_state.cancel_retry_if_current(attempt, next_send_instant);
            debug!(
                "{}: pane {} retry state changed, cancelling auto-continue",
                reason, pane_id
            );
            return;
        }

        debug!("{}: sending auto-continue to pane {}", reason, pane_id);
        pane_state
            .expecting_auto_continue
            .store(true, std::sync::atomic::Ordering::SeqCst);
        drop(binding);
        if submit_auto_continue(&config, &pane_state, &pane_id, &prompt, typing).await {
            debug!("{}: auto-continue submitted to pane {}", reason, pane_id);
        } else {
            pane_state.cancel_retry_if_current(attempt, next_send_instant);
            warn!(
                "{}: auto-continue was not accepted by pane {}",
                reason, pane_id
            );
        }
    });

    Some(schedule)
}

fn annotate_retry(payload: &mut serde_json::Value, schedule: Option<RetrySchedule>) {
    let Some(payload) = payload.as_object_mut() else {
        return;
    };
    payload.insert("retry_scheduled".to_string(), schedule.is_some().into());
    if let Some(schedule) = schedule {
        payload.insert("retry_attempt".to_string(), schedule.attempt.into());
        payload.insert("retry_in_ms".to_string(), schedule.delay_ms.into());
    }
}

/// Publish depletion and suppress same-account retry only for opted-in ACP panes.
async fn annotate_depletion(
    pane: &str,
    backend: libslop::Backend,
    payload: &mut serde_json::Value,
    config: &libslop::SlopdConfig,
    panes: &PaneMap,
) -> bool {
    let state = panes.get_or_insert(pane);
    let transcript = state.transcript_path.lock().unwrap().clone();
    let Some(reset) = pools::depletion(backend, payload, transcript.as_deref()).await else {
        return false;
    };
    let identity = state.identity.lock().unwrap().clone();
    let account = identity
        .account
        .as_deref()
        .unwrap_or(libslop::DEFAULT_ACCOUNT);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    match panes
        .account_health
        .lock()
        .unwrap()
        .note(config, account, reset, now)
    {
        Ok(until) => {
            payload["account_retry_at"] = until.into();
        }
        Err(error) => tracing::warn!("could not record account depletion: {error}"),
    }
    payload["account_depleted"] = true.into();
    let pooled = identity.tags.iter().any(|tag| tag == pools::POOL_TAG);
    if pooled {
        state.cancel_retry();
    }
    pooled
}

/// Why a managed pane was torn down. Recorded on every death so the systemd
/// journal (and the `PaneDestroyed` event) can answer "what happened to pane
/// %N?" without any surviving tmux state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DeathCause {
    /// Torn down by an explicit `slopctl kill` (the Kill RPC).
    DeliberateKill,
    /// The agent process exited on its own; slopd caught the remain-on-exit
    /// husk and recorded its exit status + final screen.
    SelfExit,
    /// The whole tmux server / slopd session was gone when reconcile looked —
    /// every managed pane died at once (server crash, `tmux kill-server`).
    ServerGone,
    /// The pane was removed from tmux by something outside slopd (an external
    /// `tmux kill-pane` / `kill-window`), leaving neither a husk nor a Kill RPC.
    Vanished,
}

impl DeathCause {
    fn as_str(self) -> &'static str {
        match self {
            DeathCause::DeliberateKill => "deliberate_kill",
            DeathCause::SelfExit => "self_exit",
            DeathCause::ServerGone => "server_gone",
            DeathCause::Vanished => "vanished",
        }
    }

    /// Whether this death is unexpected enough to warrant a WARN (always visible
    /// in the journal at slopd's default verbosity). A clean `slopctl kill` or a
    /// zero-exit process is routine (INFO); a vanished pane, a nonzero exit, or a
    /// lost server is exactly the mystery a post-mortem needs, so it is a warning.
    fn is_abnormal(self, exit_status: Option<i64>) -> bool {
        match self {
            DeathCause::DeliberateKill => false,
            DeathCause::SelfExit => exit_status != Some(0),
            DeathCause::ServerGone | DeathCause::Vanished => true,
        }
    }
}

/// Which slopd code path noticed the death — finer-grained than [`DeathCause`],
/// recorded alongside it to pin down how slopd learned of the teardown.
#[derive(Clone, Copy)]
enum DeathDetectedBy {
    /// The Kill RPC handler (`slopctl kill`).
    KillRpc,
    /// The generic external-owner lease expired after its handoff grace.
    LeaseExpiry,
    /// The reconcile loop's DEAD-pane (remain-on-exit husk) path.
    ReconcileDeadPane,
    /// The reconcile loop's vanished-pane path.
    ReconcileVanished,
}

impl DeathDetectedBy {
    fn as_str(self) -> &'static str {
        match self {
            DeathDetectedBy::KillRpc => "kill_rpc",
            DeathDetectedBy::LeaseExpiry => "lease_expiry",
            DeathDetectedBy::ReconcileDeadPane => "reconcile_dead_pane",
            DeathDetectedBy::ReconcileVanished => "reconcile_vanished",
        }
    }
}

#[derive(Clone)]
struct LeaseState {
    grant: libslop::LeaseGrant,
    released: bool,
}

type LeaseRegistry = Arc<std::sync::Mutex<std::collections::HashMap<String, LeaseState>>>;

const LEASE_SCOPE_TAG_PREFIX: &str = "slop-lease-scope-";
const LEASE_ID_TAG_PREFIX: &str = "slop-lease-id-";
const LEASE_GENERATION_TAG_PREFIX: &str = "slop-lease-generation-";
const LEASE_EXPIRES_TAG_PREFIX: &str = "slop-lease-expires-";
const LEASE_GRACE_TAG_PREFIX: &str = "slop-lease-grace-";
const LEASE_POLICY_TAG_PREFIX: &str = "slop-lease-policy-";

fn lease_tag_prefixes() -> [&'static str; 6] {
    [
        LEASE_SCOPE_TAG_PREFIX,
        LEASE_ID_TAG_PREFIX,
        LEASE_GENERATION_TAG_PREFIX,
        LEASE_EXPIRES_TAG_PREFIX,
        LEASE_GRACE_TAG_PREFIX,
        LEASE_POLICY_TAG_PREFIX,
    ]
}

fn lease_tags(grant: &libslop::LeaseGrant) -> Vec<String> {
    let policy = match grant.expiry_policy {
        libslop::LeaseExpiryPolicy::Preserve => "preserve",
        libslop::LeaseExpiryPolicy::Kill => "kill",
    };
    vec![
        format!(
            "{LEASE_SCOPE_TAG_PREFIX}{}",
            hex_bytes(grant.scope.as_bytes())
        ),
        format!("{LEASE_ID_TAG_PREFIX}{}", grant.lease_id),
        format!("{LEASE_GENERATION_TAG_PREFIX}{}", grant.generation),
        format!("{LEASE_EXPIRES_TAG_PREFIX}{}", grant.expires_at),
        format!("{LEASE_GRACE_TAG_PREFIX}{}", grant.grace_secs),
        format!("{LEASE_POLICY_TAG_PREFIX}{policy}"),
    ]
}

fn hex_bytes(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        encoded.push(DIGITS[(byte >> 4) as usize] as char);
        encoded.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    encoded
}

/// A durable snapshot of a pane's identity, kept in memory so a death can be
/// fully described after the pane's tmux options are already gone. Populated at
/// spawn (backend/account/parent/working_dir/created_at) and kept fresh as slopd
/// learns the session id, title, and tags.
#[derive(Clone, Default)]
struct PaneIdentity {
    backend: libslop::Backend,
    account: Option<String>,
    session_id: Option<String>,
    parent_pane_id: Option<String>,
    tags: Vec<String>,
    working_dir: Option<String>,
    title: Option<String>,
    created_at: Option<u64>,
}

/// Per-pane state shared across connection handlers.
struct PaneState {
    /// Serialises the type-then-enter sequence so two concurrent sends don't interleave.
    type_mutex: Mutex<()>,
    /// Serialises state changes and their mirrored tmux option writes.
    state_update_mutex: Mutex<()>,
    /// Serialises hook binding, transcript records, and caller-supplied Codex identity.
    session_binding_mutex: Mutex<()>,
    /// Notified whenever UserPromptSubmit fires for this pane.
    prompt_submitted: Notify,
    /// Notified whenever SessionStart binds or re-binds a session id.
    session_bound: Notify,
    /// Set by the first SessionStart hook. Grok's ACP subscriber waits for this
    /// so the visible TUI becomes the leader's session driver first.
    session_started: std::sync::atomic::AtomicBool,
    session_started_notify: Notify,
    /// While Codex is opening a saved thread, its startup watcher owns
    /// transient exits. Reconciliation must leave the tmux pane in place.
    codex_resuming: std::sync::atomic::AtomicBool,
    /// Cached detailed state, kept in sync by set_pane_detailed_state.
    detailed_state: std::sync::Mutex<libslop::PaneDetailedState>,
    activity: continuation::Activity,
    /// Cancels the transcript tail task when the pane is killed or the tailer is restarted.
    transcript_cancel: std::sync::Mutex<tokio_util::sync::CancellationToken>,
    /// The transcript path currently being tailed (if any).
    transcript_path: std::sync::Mutex<Option<String>>,
    /// Auto-continue retry state (when a turn fails with StopFailure).
    retry_state: std::sync::Mutex<Option<RetryState>>,
    /// Retry disposition for the latest Codex failure. This enriches the
    /// durable normalized transcript without modifying Codex's rollout file.
    codex_failure: std::sync::Mutex<Option<CodexFailureState>>,
    /// Grok prompt currently owning the pane's state. Native transcript updates
    /// can lag hooks, so terminal records must be correlated before they are
    /// allowed to mark a newer turn ready.
    grok_active_prompt_id: std::sync::Mutex<Option<String>>,
    /// Grok client-local commands such as `/compact` have a turn but omit the
    /// normal UserPromptSubmit hook and its prompt id.
    grok_unbound_prompt_active: std::sync::atomic::AtomicBool,
    /// Set by a Claude PreCompact that found the pane ready (an idle or
    /// between-turn compaction), consumed by the matching PostCompact.
    compaction_began_ready: std::sync::atomic::AtomicBool,
    /// One ACP prompt waiting for Grok's native queue or submit acknowledgement.
    grok_pending_prompt: std::sync::Mutex<Option<String>>,
    /// Set just before slopd injects its own "continue" prompt, so the
    /// UserPromptSubmit that prompt triggers is not mistaken for the user
    /// manually taking over (which would reset the retry counter and let a
    /// persistently-failing turn retry forever, defeating max_retry_attempts).
    expecting_auto_continue: std::sync::atomic::AtomicBool,
    /// Exactly one backend runtime owns this pane. Backend-specific mutable
    /// state and cancellation live inside the corresponding variant.
    runtime: std::sync::Mutex<PaneRuntime>,
    /// For a Claude pane created by `fork`: the fork's session id (which slopd
    /// minted and passed via `--session-id`). Real Claude fires its `SessionStart`
    /// hook with the *resumed* source session id — not the forked id — so without
    /// this pin the pane would be mis-bound to the source session. When set, the
    /// SessionStart handler uses this id instead of the hook payload's.
    pinned_session_id: std::sync::Mutex<Option<String>>,
    /// Durable identity snapshot (backend, account, session, tags, parent, cwd,
    /// title, spawn time), populated at spawn and kept fresh as slopd learns
    /// more. Read after the pane's tmux options are gone at teardown.
    identity: std::sync::Mutex<PaneIdentity>,
}

impl PaneState {
    fn new() -> Self {
        Self {
            type_mutex: Mutex::new(()),
            state_update_mutex: Mutex::new(()),
            session_binding_mutex: Mutex::new(()),
            prompt_submitted: Notify::new(),
            session_bound: Notify::new(),
            session_started: std::sync::atomic::AtomicBool::new(false),
            session_started_notify: Notify::new(),
            codex_resuming: std::sync::atomic::AtomicBool::new(false),
            detailed_state: std::sync::Mutex::new(libslop::PaneDetailedState::BootingUp),
            activity: continuation::Activity::default(),
            transcript_cancel: std::sync::Mutex::new(tokio_util::sync::CancellationToken::new()),
            transcript_path: std::sync::Mutex::new(None),
            retry_state: std::sync::Mutex::new(None),
            codex_failure: std::sync::Mutex::new(None),
            grok_active_prompt_id: std::sync::Mutex::new(None),
            grok_unbound_prompt_active: std::sync::atomic::AtomicBool::new(false),
            compaction_began_ready: std::sync::atomic::AtomicBool::new(false),
            grok_pending_prompt: std::sync::Mutex::new(None),
            expecting_auto_continue: std::sync::atomic::AtomicBool::new(false),
            runtime: std::sync::Mutex::new(PaneRuntime::default()),
            pinned_session_id: std::sync::Mutex::new(None),
            identity: std::sync::Mutex::new(PaneIdentity::default()),
        }
    }

    fn cancel_retry(&self) {
        self.activity.touch();
        *self.retry_state.lock().unwrap() = None;
        if let Some(failure) = self.codex_failure.lock().unwrap().as_mut() {
            failure.retry_schedule = None;
        }
        self.expecting_auto_continue
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn cancel_retry_if_current(&self, attempt: u32, at: tokio::time::Instant) {
        let mut retry = self.retry_state.lock().unwrap();
        if retry
            .as_ref()
            .is_some_and(|retry| retry.matches(attempt, at))
        {
            *retry = None;
            if let Some(failure) = self.codex_failure.lock().unwrap().as_mut() {
                failure.retry_schedule = None;
            }
            self.expecting_auto_continue
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
    }

    /// Merge a freshly-learned session id into the identity snapshot. Called
    /// wherever slopd binds/rebinds a session (SessionStart, opencode bind,
    /// fork pin) so a later death record names the right session.
    fn note_session_id(&self, session_id: &str) {
        self.identity.lock().unwrap().session_id = Some(session_id.to_string());
        self.session_bound.notify_waiters();
    }

    fn runtime(&self) -> PaneRuntime {
        self.runtime.lock().unwrap().clone()
    }

    fn set_runtime(&self, runtime: PaneRuntime) {
        self.runtime().cancel();
        self.identity.lock().unwrap().backend = runtime.backend();
        *self.runtime.lock().unwrap() = runtime;
    }

    fn mark_unbound_backend(&self, backend: libslop::Backend) {
        let mut runtime = self.runtime.lock().unwrap();
        if matches!(*runtime, PaneRuntime::Unbound(_)) {
            *runtime = PaneRuntime::Unbound(UnboundState { backend });
        }
        self.identity.lock().unwrap().backend = backend;
    }

    fn opencode(&self) -> Option<OpencodeState> {
        match self.runtime() {
            PaneRuntime::Opencode(runtime) => Some(runtime),
            _ => None,
        }
    }

    fn grok(&self) -> Option<GrokState> {
        match self.runtime() {
            PaneRuntime::Grok(runtime) => Some(runtime),
            _ => None,
        }
    }

    /// Stop every background task attached to this pane. Called from every
    /// teardown path (explicit kill + both reconcile-driven reaps) so a pane that
    /// exits keeps nothing running behind it. For opencode panes this is what
    /// stops the SSE reader + backstop poll from reconnecting to a now-dead server
    /// forever; Claude panes only have the transcript tailer.
    fn cancel_drivers(&self) {
        self.cancel_retry();
        self.transcript_cancel.lock().unwrap().cancel();
        self.runtime().cancel();
    }
}

/// Live subagents (opencode child sessions) of the pane's current session, mapped
/// to when slopd first saw each. Shared between the SSE reader (which adds on
/// `session.created` and removes on the child's terminal event) and the backstop
/// (which prunes any child no longer *working* per `/session/status`, so a missed
/// terminal event can't pin the pane to `busy_subagent` forever). Non-empty ⇒ the
/// pane's detailed state is `busy_subagent`.
type SubagentSet = Arc<std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>>;

fn send_initial_backoff() -> std::time::Duration {
    #[cfg(feature = "testing")]
    if let Some(ms) = std::env::var("SLOPD_TEST_SEND_BACKOFF_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
    {
        return std::time::Duration::from_millis(ms);
    }
    std::time::Duration::from_millis(100)
}

/// Grace before the backstop prunes a tracked subagent that is not currently
/// working: a child that was just spawned may not have reported `busy` in
/// `/session/status` yet, so give it one poll cycle's worth of slack before
/// treating "not working" as "finished".
const SUBAGENT_PRUNE_GRACE: std::time::Duration = std::time::Duration::from_secs(3);

fn subagent_prune_grace() -> std::time::Duration {
    #[cfg(feature = "testing")]
    if let Some(ms) = std::env::var("SLOPD_TEST_SUBAGENT_PRUNE_GRACE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return std::time::Duration::from_millis(ms);
    }
    SUBAGENT_PRUNE_GRACE
}

fn opencode_poll_interval() -> std::time::Duration {
    #[cfg(feature = "testing")]
    if let Some(ms) = std::env::var("SLOPD_TEST_OPENCODE_POLL_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
    {
        return std::time::Duration::from_millis(ms);
    }
    std::time::Duration::from_secs(3)
}

fn opencode_sse_initial_backoff() -> std::time::Duration {
    #[cfg(feature = "testing")]
    if let Some(ms) = std::env::var("SLOPD_TEST_OPENCODE_SSE_BACKOFF_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms > 0)
    {
        return std::time::Duration::from_millis(ms);
    }
    std::time::Duration::from_secs(1)
}

/// Keep command routing, durable identity, and the SSE filter on the same
/// session. The expected id fences an API result that raced another selection.
async fn follow_opencode_session(
    expected: &str,
    selected: &str,
    pane_id: &str,
    config: &Arc<libslop::SlopdConfig>,
    panes: &PaneMap,
    subagents: &SubagentSet,
) -> bool {
    let Some(state) = panes.get(pane_id) else {
        return false;
    };
    let _typing = state.type_mutex.lock().await;
    {
        let mut runtime = state.runtime.lock().unwrap();
        let PaneRuntime::Opencode(oc) = &mut *runtime else {
            return false;
        };
        if oc.session_id != expected || selected == expected {
            return false;
        }
        oc.session_id = selected.to_string();
        *oc.last_prompt.lock().unwrap() = None;
        state.cancel_retry();
        panes.forget_turn(pane_id, &state);
        state.note_session_id(selected);
        subagents.lock().unwrap().clear();
    }
    let _ = tmux_set_pane_option(
        config,
        pane_id,
        libslop::TmuxOption::SlopdSessionId.as_str(),
        selected,
    )
    .await;
    true
}

async fn reconcile_opencode_session(
    client: &opencode::OpencodeClient,
    activity: Option<&str>,
    pane_id: &str,
    config: &Arc<libslop::SlopdConfig>,
    panes: &PaneMap,
    subagents: &SubagentSet,
) {
    let Some(oc) = panes.get(pane_id).and_then(|state| state.opencode()) else {
        return;
    };
    match client.active_session(&oc.session_id, activity).await {
        Ok(selected) => {
            *oc.binding_warning.lock().unwrap() = None;
            if let Some(selected) = selected
                && follow_opencode_session(
                    &oc.session_id,
                    &selected,
                    pane_id,
                    config,
                    panes,
                    subagents,
                )
                .await
            {
                warn!(
                    "opencode pane {}: recovered stale session binding {} -> {} from embedded-server activity",
                    pane_id, oc.session_id, selected
                );
            }
        }
        Err(error) => {
            let mut previous = oc.binding_warning.lock().unwrap();
            if previous.as_ref() != Some(&error) {
                warn!(
                    "opencode pane {}: cannot verify session binding: {}",
                    pane_id, error
                );
                *previous = Some(error);
            }
        }
    }
}

/// OpenCode pane driver. Real-time state + transcript come from the server's SSE
/// stream (`GET /event`); a slow `/session` + `/session/status` poll is a backstop
/// and also drives initial readiness — a freshly-spawned opencode session is idle
/// and therefore absent from `/session/status`, so readiness is "session exists in
/// `/session` and is not busy". opencode events normalize onto slopd's existing
/// state machine via the shared [`set_pane_detailed_state`] path (the same one
/// Claude's hook handler uses).
async fn run_opencode_driver(
    client: opencode::OpencodeClient,
    session_id: String,
    pane_id: String,
    config: Arc<libslop::SlopdConfig>,
    panes: PaneMap,
    event_tx: EventTx,
    cancel: tokio_util::sync::CancellationToken,
) {
    // Initial reconcile so the pane reaches Ready quickly after spawn.
    reconcile_opencode_status(&client, &session_id, &pane_id, &config, &panes, &event_tx).await;

    // Set of live subagents (child sessions), shared by the SSE reader and the
    // backstop below so the backstop can prune a child whose terminal event the
    // SSE reader never saw.
    let subagents: SubagentSet = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

    // SSE reader (reconnects with backoff). Shares the cancel token so it stops
    // when the pane is killed.
    {
        let client = client.clone();
        let session_id = session_id.clone();
        let pane_id = pane_id.clone();
        let config = config.clone();
        let panes = panes.clone();
        let event_tx = event_tx.clone();
        let cancel = cancel.clone();
        let subagents = subagents.clone();
        tokio::spawn(async move {
            run_opencode_sse(
                client, session_id, pane_id, config, panes, event_tx, cancel, subagents,
            )
            .await
        });
    }

    // Backstop poll every 3s: re-reconciles state if SSE drops or an event is
    // missed, and is the authority on initial readiness.
    let mut interval = tokio::time::interval(opencode_poll_interval());
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    interval.tick().await; // first tick is immediate; we already reconciled, so absorb it
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = interval.tick() => {
                reconcile_opencode_session(&client, None, &pane_id, &config, &panes, &subagents).await;
                // Read the live session id: the SSE reader re-points it when the
                // human navigates the TUI, and this backstop must poll whatever
                // session is currently being followed, not the spawn-time one.
                let sid = panes.get(&pane_id)
                    .and_then(|s| s.opencode().map(|oc| oc.session_id))
                    .unwrap_or_else(|| session_id.clone());
                // Authoritatively reconcile live subagents first: drop any child
                // that is no longer working per /session/status (finished, or
                // wedged in `retry`) even if its terminal SSE event was missed.
                let live_subagents =
                    reconcile_opencode_subagents(&client, &sid, &pane_id, &subagents, &event_tx).await;
                if live_subagents > 0 {
                    // A subagent is genuinely running → busy_subagent wins over the
                    // main session's own status (mirrors the SSE reader's override).
                    let current = panes.get_or_insert(&pane_id).detailed_state.lock().unwrap().clone();
                    if current != libslop::PaneDetailedState::BusySubagent {
                        set_pane_detailed_state(&config, &pane_id, &libslop::PaneDetailedState::BusySubagent, Some(&current), &event_tx, &panes).await;
                    }
                } else {
                    // No live subagent → the pane reflects its own session's status.
                    reconcile_opencode_status(&client, &sid, &pane_id, &config, &panes, &event_tx).await;
                }
            }
        }
    }
}

/// Reconcile an opencode pane's state from the HTTP API: busy via
/// `/session/status`; ready via "session exists in `/session` and is not busy".
/// Leaves state unchanged when the session isn't listed yet (still booting).
async fn reconcile_opencode_status(
    client: &opencode::OpencodeClient,
    session_id: &str,
    pane_id: &str,
    config: &Arc<libslop::SlopdConfig>,
    panes: &PaneMap,
    event_tx: &EventTx,
) {
    let target = match client.session_status(session_id).await {
        Ok(Some(status)) => opencode::status_to_detailed(&status),
        Ok(None) => match client.session_exists(session_id).await {
            // Idle sessions are absent from /session/status; confirm existence → Ready.
            Ok(true) => Some(libslop::PaneDetailedState::Ready),
            _ => None,
        },
        Err(_) => None,
    };
    if let Some(new) = target {
        // A selection may have completed while the HTTP request was in flight.
        if panes
            .get(pane_id)
            .and_then(|s| s.opencode())
            .is_some_and(|oc| oc.session_id != session_id)
        {
            return;
        }
        let current = panes
            .get_or_insert(pane_id)
            .detailed_state
            .lock()
            .unwrap()
            .clone();
        if new != current {
            set_pane_detailed_state(config, pane_id, &new, Some(&current), event_tx, panes).await;
            if let Some(state) = panes.get(pane_id) {
                panes.track_turn(pane_id, &state);
            }
        }
    }
}

/// Reconcile the live-subagent set against the authoritative `/session/status`.
///
/// The SSE reader adds a child on `session.created` and removes it on the child's
/// `session.idle`/`deleted`/`error`. But that terminal event can be missed — an
/// SSE reconnect between spawn and finish, or a child that never emits it because
/// it is wedged in `retry` (rate-limit backoff). Left unchecked, the stale entry
/// pins the pane to `busy_subagent` indefinitely and poisons every main-session
/// event. This backstop drops any tracked child that is not currently *working*
/// per `/session/status` (finished ⇒ absent; wedged ⇒ `retry`), after a short
/// grace so a just-spawned child isn't pruned before it reports busy. Returns the
/// number of subagents still live and emits a synthetic `SubagentStop` for each
/// pruned child so `wait`/`listen` stay correct without the SSE event.
async fn reconcile_opencode_subagents(
    client: &opencode::OpencodeClient,
    session_id: &str,
    pane_id: &str,
    subagents: &SubagentSet,
    event_tx: &EventTx,
) -> usize {
    // On an API error, leave the set unchanged rather than churn state.
    let map = match client.status_map().await {
        Ok(m) => m,
        Err(_) => return subagents.lock().unwrap().len(),
    };
    let now = std::time::Instant::now();
    let mut stopped: Vec<String> = Vec::new();
    let remaining = {
        let mut set = subagents.lock().unwrap();
        set.retain(|sid, added| {
            let working = map
                .get(sid)
                .map(opencode::status_is_working)
                .unwrap_or(false);
            if working || now.duration_since(*added) < subagent_prune_grace() {
                return true;
            }
            stopped.push(sid.clone());
            false
        });
        set.len()
    };
    for sid in stopped {
        debug!(
            "opencode pane {}: pruning stale subagent {} (not working in /session/status)",
            pane_id, sid
        );
        let _ = event_tx.send(libslop::Record {
            source: "hook".to_string(),
            event_type: "SubagentStop".to_string(),
            pane_id: Some(pane_id.to_string()),
            payload: serde_json::json!({
                "session_id": session_id,
                "hook_event_name": "SubagentStop",
                "opencode_child_session": sid,
            }),
            cursor: None,
        });
    }
    remaining
}

/// SSE reader: connect `GET /event`, parse `data:` payloads, apply state +
/// transcript updates for this pane's session. Reconnects with backoff on error.
#[allow(clippy::too_many_arguments)] // wiring fn threading shared daemon state
async fn run_opencode_sse(
    client: opencode::OpencodeClient,
    session_id: String,
    pane_id: String,
    config: Arc<libslop::SlopdConfig>,
    panes: PaneMap,
    event_tx: EventTx,
    cancel: tokio_util::sync::CancellationToken,
    subagents: SubagentSet,
) {
    let initial_backoff = opencode_sse_initial_backoff();
    let mut backoff = initial_backoff;
    loop {
        if cancel.is_cancelled() {
            return;
        }
        let response = tokio::select! {
            _ = cancel.cancelled() => return,
            response = tokio::time::timeout(std::time::Duration::from_secs(5), client.events().send()) => response,
        };
        match response {
            Ok(Ok(resp)) if resp.status().is_success() => {
                backoff = initial_backoff;
                if let Err(e) = read_opencode_sse(
                    &client,
                    resp,
                    &session_id,
                    &pane_id,
                    &config,
                    &panes,
                    &event_tx,
                    &cancel,
                    &subagents,
                )
                .await
                {
                    warn!(
                        "opencode SSE stream for {} ended: {}; reconnecting",
                        pane_id, e
                    );
                }
            }
            Ok(Ok(resp)) => warn!(
                "opencode SSE connect failed for {}: HTTP {}",
                pane_id,
                resp.status()
            ),
            Ok(Err(e)) => warn!("opencode SSE connect failed for {}: {}", pane_id, e),
            Err(_) => warn!("opencode SSE connect timed out for {}", pane_id),
        }
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(backoff) => {}
        }
        backoff = (backoff * 2).min(std::time::Duration::from_secs(15));
    }
}

/// Read one SSE connection to completion, dispatching each session-scoped event.
#[allow(clippy::too_many_arguments)] // wiring fn threading shared daemon state
async fn read_opencode_sse(
    client: &opencode::OpencodeClient,
    mut resp: reqwest::Response,
    session_id: &str,
    pane_id: &str,
    config: &Arc<libslop::SlopdConfig>,
    panes: &PaneMap,
    event_tx: &EventTx,
    cancel: &tokio_util::sync::CancellationToken,
    subagents: &SubagentSet,
) -> Result<(), String> {
    let mut buf = String::new();
    // Child sessions spawned by this pane's main session (opencode subagents) live
    // in the shared `subagents` set: added here on `session.created`, removed on
    // the child's terminal event, and pruned by the backstop if that event is
    // missed. Persists across SSE reconnects (the set is owned by the driver), so a
    // subagent that spans a reconnect stays tracked.
    loop {
        let chunk = tokio::select! {
            c = tokio::time::timeout(std::time::Duration::from_secs(90), resp.chunk()) => {
                c.map_err(|_| "no SSE data or heartbeat for 90s".to_string())?
                    .map_err(|e| e.to_string())?
            },
            _ = cancel.cancelled() => return Ok(()),
        };
        let Some(chunk) = chunk else {
            return Ok(());
        };
        buf.push_str(&String::from_utf8_lossy(&chunk));
        // SSE events are separated by a blank line.
        while let Some(idx) = buf.find("\n\n") {
            let block: String = buf.drain(..idx + 2).collect();
            let Some(payload) = extract_sse_data(&block) else {
                continue;
            };
            let Some(event) = client.parse_event(&payload).await else {
                continue;
            };

            // Poll recovery and a previous SSE connection may have rebound the
            // runtime. Never reset this filter to the original spawn-time id.
            let mut current_session = panes
                .get(pane_id)
                .and_then(|state| state.opencode().map(|oc| oc.session_id))
                .unwrap_or_else(|| session_id.to_string());

            // Native /new and session-list navigation do not emit a selection
            // event. Resolve an unfamiliar session's activity before filtering
            // its records, so even the first prompt/turn is observed.
            if opencode::event_session_id(&event).is_some_and(|sid| sid != current_session)
                && ((opencode::event_type(&event) == Some("session.status")
                    && opencode::event_to_detailed(&event)
                        .is_some_and(|state| state != libslop::PaneDetailedState::Ready))
                    || (opencode::event_type(&event) == Some("message.updated")
                        && event["properties"]["info"]["role"] == "user"))
                && let Some(oc) = panes.get(pane_id).and_then(|state| state.opencode())
            {
                reconcile_opencode_session(
                    &oc.client,
                    opencode::event_session_id(&event),
                    pane_id,
                    config,
                    panes,
                    subagents,
                )
                .await;
                current_session = panes
                    .get(pane_id)
                    .and_then(|state| state.opencode().map(|oc| oc.session_id))
                    .unwrap_or(current_session);
            }

            // An API command selected another TUI session — follow it: re-point
            // the shared OpencodeState (so send/interrupt/transcript target it),
            // persist the new id on the pane, and forget the old session's
            // subagents. Skip no-op re-selects of the session we already track.
            if let Some(selected) = opencode::tui_selected_session(&event) {
                if selected != current_session {
                    debug!(
                        "opencode pane {}: TUI selected session {} (was {})",
                        pane_id, selected, current_session
                    );
                    follow_opencode_session(
                        &current_session,
                        selected,
                        pane_id,
                        config,
                        panes,
                        subagents,
                    )
                    .await;
                    // Re-reconcile so state reflects the newly-followed session (it
                    // may be idle, so no further events would arrive on their own).
                    if let Some(oc) = panes.get(pane_id).and_then(|state| state.opencode()) {
                        reconcile_opencode_status(
                            &oc.client,
                            &oc.session_id,
                            pane_id,
                            config,
                            panes,
                            event_tx,
                        )
                        .await;
                    }
                }
                continue;
            }

            let ev_sid = opencode::event_session_id(&event).map(str::to_string);

            // Register a child session spawned by this pane (opencode subagent).
            if opencode::event_type(&event) == Some("session.created")
                && opencode::session_created_parent(&event) == Some(current_session.as_str())
                && let Some(ref sid) = ev_sid
            {
                subagents
                    .lock()
                    .unwrap()
                    .insert(sid.clone(), std::time::Instant::now());
                // Synthesize a SubagentStart hook (opencode subagent = child session).
                let _ = event_tx.send(libslop::Record {
                    source: "hook".to_string(),
                    event_type: "SubagentStart".to_string(),
                    pane_id: Some(pane_id.to_string()),
                    payload: serde_json::json!({
                        "session_id": current_session,
                        "hook_event_name": "SubagentStart",
                        "opencode_child_session": sid,
                        "properties": event.get("properties").cloned().unwrap_or(serde_json::Value::Null),
                    }),
                    cursor: None,
                });
            }
            let is_main = ev_sid.as_deref() == Some(current_session.as_str());
            let is_child = ev_sid
                .as_deref()
                .is_some_and(|s| subagents.lock().unwrap().contains_key(s));
            if !is_main && !is_child {
                continue;
            }
            // A child session ending → drop it so the main session's state resurfaces.
            if is_child
                && matches!(
                    opencode::event_type(&event),
                    Some("session.idle") | Some("session.deleted") | Some("session.error")
                )
                && let Some(ref sid) = ev_sid
            {
                subagents.lock().unwrap().remove(sid);
                let _ = event_tx.send(libslop::Record {
                    source: "hook".to_string(),
                    event_type: "SubagentStop".to_string(),
                    pane_id: Some(pane_id.to_string()),
                    payload: serde_json::json!({
                        "session_id": current_session,
                        "hook_event_name": "SubagentStop",
                        "opencode_child_session": sid,
                    }),
                    cursor: None,
                });
            }

            // Keep the failure outcome and ready edge together before a retry
            // validates the pane, including when its configured delay is zero.
            let event_state = panes.get_or_insert(pane_id);
            let _binding = event_state.session_binding_mutex.lock().await;

            // Side effects apply to the main session only (a subagent's internal
            // traffic isn't this pane's transcript/hooks). Emit terminal hooks
            // before their ready state edge so completion consumers see the
            // outcome first.
            if is_main {
                // A clean turn end (session.idle) resets the auto-continue retry budget.
                if opencode::event_type(&event) == Some("session.idle") {
                    let state = panes.get_or_insert(pane_id);
                    state.cancel_retry();
                    if let Some(oc) = state.opencode() {
                        // A TUI-local command can finish without ever creating a
                        // user message. Do not let its composer text leak into a
                        // later prompt's retry bookkeeping.
                        *oc.pending_prompt.lock().unwrap() = None;
                    }
                }
                // Transcript record (live `listen --transcript`).
                if let Some((rtype, payload)) = opencode::event_to_transcript(&event) {
                    let _ = event_tx.send(libslop::Record {
                        source: "transcript".to_string(),
                        event_type: rtype,
                        pane_id: Some(pane_id.to_string()),
                        payload,
                        cursor: None,
                    });
                }
                let retry_schedule = if opencode::event_is_failure(&event) {
                    if let Some(oc) = panes.get_or_insert(pane_id).opencode() {
                        *oc.pending_prompt.lock().unwrap() = None;
                    }
                    schedule_auto_continue(pane_id, "opencode session.error", config, panes)
                } else {
                    None
                };

                // Synthesized hook event (unifies `listen --hook`/`wait --hook` across
                // backends — opencode has no native hooks, so we emit hook-NAMED events
                // derived from its bus).
                if let Some((hook_name, mut payload)) = opencode::event_to_hook(&event) {
                    if hook_name == "UserPromptSubmit" {
                        let state = panes.get_or_insert(pane_id);
                        state.activity.submitted();
                        let automatic = state
                            .expecting_auto_continue
                            .swap(false, std::sync::atomic::Ordering::SeqCst);
                        if let Some(oc) = state.opencode() {
                            let pending = oc.pending_prompt.lock().unwrap().take();
                            if !automatic {
                                state.cancel_retry();
                                *oc.last_prompt.lock().unwrap() = pending;
                            }
                        }
                        state.prompt_submitted.notify_waiters();
                    }
                    if hook_name == "StopFailure" {
                        annotate_retry(&mut payload, retry_schedule);
                    }
                    let _ = event_tx.send(libslop::Record {
                        source: "hook".to_string(),
                        event_type: hook_name.to_string(),
                        pane_id: Some(pane_id.to_string()),
                        payload,
                        cursor: None,
                    });
                }
            }

            // STATE: an active child session (subagent) overrides → busy_subagent.
            let target = if !subagents.lock().unwrap().is_empty() {
                Some(libslop::PaneDetailedState::BusySubagent)
            } else if is_main {
                opencode::event_to_detailed(&event)
            } else {
                None
            };
            if let Some(new) = target {
                let current = panes
                    .get_or_insert(pane_id)
                    .detailed_state
                    .lock()
                    .unwrap()
                    .clone();
                if new != current {
                    set_pane_detailed_state(config, pane_id, &new, Some(&current), event_tx, panes)
                        .await;
                }
                panes.track_turn(pane_id, &event_state);
            }
        }
    }
}

/// Concatenate the `data:` lines of one SSE event block into its payload.
fn extract_sse_data(block: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("data:") {
            parts.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

struct TranscriptTail {
    path: std::path::PathBuf,
    offset: u64,
    cancel: tokio_util::sync::CancellationToken,
}

fn start_transcript_tail(
    config: &Arc<libslop::SlopdConfig>,
    panes: &PaneMap,
    event_tx: &EventTx,
    pane_id: &str,
    state: &Arc<PaneState>,
    path: &str,
    offset: u64,
) {
    let cancel = tokio_util::sync::CancellationToken::new();
    {
        let mut previous = state.transcript_cancel.lock().unwrap();
        previous.cancel();
        *previous = cancel.clone();
    }
    *state.transcript_path.lock().unwrap() = Some(path.to_string());
    tokio::spawn(tail_transcript(
        TranscriptTail {
            path: path.into(),
            offset,
            cancel,
        },
        pane_id.to_string(),
        state.clone(),
        config.clone(),
        panes.clone(),
        event_tx.clone(),
    ));
}

/// Tail a transcript .jsonl file, broadcasting each new record as an event.
async fn tail_transcript(
    tail: TranscriptTail,
    pane_id: String,
    pane_state: Arc<PaneState>,
    config: Arc<libslop::SlopdConfig>,
    panes: PaneMap,
    event_tx: EventTx,
) {
    use tokio::io::{AsyncBufReadExt, AsyncSeekExt};
    let TranscriptTail {
        path,
        offset,
        cancel,
    } = tail;

    let poll_interval = {
        #[cfg(feature = "testing")]
        {
            std::env::var("SLOPD_TEST_TRANSCRIPT_POLL_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&ms| ms > 0)
                .map(std::time::Duration::from_millis)
                .unwrap_or(std::time::Duration::from_millis(100))
        }
        #[cfg(not(feature = "testing"))]
        {
            std::time::Duration::from_millis(100)
        }
    };

    // Open the file; if it doesn't exist yet, wait until it appears.
    let file = loop {
        match tokio::fs::File::open(&path).await {
            Ok(f) => break f,
            Err(_) => {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(poll_interval) => {}
                }
            }
        }
    };

    // State recovery deliberately replays the existing file, but lifecycle
    // side effects (notably retries) must apply only to records appended after
    // this tailer attached. Otherwise a daemon restart would resubmit every
    // historical failed turn it encountered while catching up.
    let live_boundary = file
        .metadata()
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0);
    let mut reader = tokio::io::BufReader::new(file);
    let mut byte_pos = offset.min(live_boundary);
    if byte_pos != 0
        && let Err(error) = reader.seek(std::io::SeekFrom::Start(byte_pos)).await
    {
        warn!("failed to seek transcript {}: {error}", path.display());
        return;
    }
    let mut line = String::new();
    let mut grok_event_ids = std::collections::HashSet::new();
    let mut grok_event_order = std::collections::VecDeque::new();

    loop {
        line.clear();
        let read = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            read = reader.read_line(&mut line) => read,
        };
        match read {
            Ok(0) => {
                // EOF — detect truncation/replacement before waiting. Grok's
                // updates.jsonl is normally append-only, but recovery tools and
                // interrupted rewrites can replace it; retaining the old file
                // descriptor would strand the live transcript forever.
                if pane_state.runtime().backend() == libslop::Backend::Grok
                    && transcript_needs_reopen(reader.get_ref(), &path, byte_pos).await
                    && let Ok(file) = tokio::fs::File::open(&path).await
                {
                    reader = tokio::io::BufReader::new(file);
                    byte_pos = 0;
                    continue;
                }
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = tokio::time::sleep(poll_interval) => {}
                }
            }
            Ok(n) => {
                // A replacement holds this same lock while cancelling the old
                // reader. Finish at most the current record before rebinding;
                // never let buffered history mutate the new session afterward.
                let _binding = pane_state.session_binding_mutex.lock().await;
                if cancel.is_cancelled() {
                    return;
                }
                let line_start = byte_pos;
                byte_pos += n as u64;

                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<serde_json::Value>(trimmed) {
                    Ok(record) => {
                        let backend = pane_state.runtime().backend();
                        if backend == libslop::Backend::Grok
                            && let Some(event_id) = grok::event_id(&record)
                        {
                            if !grok_event_ids.insert(event_id.clone()) {
                                continue;
                            }
                            grok_event_order.push_back(event_id);
                            if grok_event_order.len() > 8192
                                && let Some(expired) = grok_event_order.pop_front()
                            {
                                grok_event_ids.remove(&expired);
                            }
                        }
                        let record_type = record
                            .get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("unknown")
                            .to_string();

                        // A queue-operation enqueue means a prompt was accepted
                        // while Claude was busy. Notify pending senders so
                        // slopctl send unblocks immediately.
                        if backend == libslop::Backend::Claude
                            && record_type == "queue-operation"
                            && record.get("operation").and_then(|v| v.as_str()) == Some("enqueue")
                        {
                            debug!(
                                "transcript enqueue: notifying pending senders for pane {}",
                                pane_id
                            );
                            pane_state.prompt_submitted.notify_waiters();
                        }

                        // Client-local slash commands (/model, /effort, /compact,
                        // /clear, /rename, ...) fire NO UserPromptSubmit hook.
                        // Their command record appears in one of two shapes:
                        //   - type=user with message.content starting with
                        //     `<command-name>/` (e.g. /clear)
                        //   - type=system, subtype=local_command, with top-level
                        //     content starting with `<command-name>/` (e.g. /rename)
                        // Either is a prompt-accepted signal — notify pending
                        // senders so `slopctl send` confirms without timing out.
                        let is_slash_command_record = backend == libslop::Backend::Claude
                            && match record_type.as_str() {
                                "user" => record
                                    .get("message")
                                    .and_then(|m| m.get("content"))
                                    .and_then(|c| c.as_str())
                                    .is_some_and(|content| content.starts_with("<command-name>/")),
                                "system" => {
                                    record.get("subtype").and_then(|v| v.as_str())
                                        == Some("local_command")
                                        && record
                                            .get("content")
                                            .and_then(|c| c.as_str())
                                            .is_some_and(|content| {
                                                content.starts_with("<command-name>/")
                                            })
                                }
                                _ => false,
                            };
                        let live_record = line_start >= live_boundary;
                        if (backend == libslop::Backend::Codex && codex::prompt_submitted(&record))
                            || (backend == libslop::Backend::Grok
                                && grok::prompt_submitted(&record))
                        {
                            if live_record {
                                pane_state.activity.submitted();
                            }
                            pane_state.prompt_submitted.notify_waiters();
                        }
                        if is_slash_command_record {
                            debug!(
                                "transcript slash-command: notifying pending senders for pane {}",
                                pane_id
                            );
                            pane_state.prompt_submitted.notify_waiters();
                        }

                        if backend == libslop::Backend::Codex {
                            let recovering =
                                !live_record && pane_state.retry_state.lock().unwrap().is_none();
                            if let Some(failure) = codex::task_failure(&record) {
                                #[cfg(feature = "testing")]
                                if live_record
                                    && let Some(gate) =
                                        std::env::var_os("SLOPD_TEST_CODEX_FAILURE_GATE")
                                {
                                    while !tokio::fs::try_exists(&gate).await.unwrap_or(false) {
                                        tokio::select! {
                                            _ = cancel.cancelled() => return,
                                            _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                                        }
                                    }
                                }
                                let mut payload = serde_json::json!({
                                    "hook_event_name": "StopFailure",
                                    "backend": "codex",
                                    "session_id": pane_state.identity.lock().unwrap().session_id.clone(),
                                    "turn_id": record.pointer("/payload/turn_id").cloned().unwrap_or(serde_json::Value::Null),
                                    "error": failure.error,
                                    "error_code": failure.code,
                                    "retryable": failure.retryable,
                                });
                                let failover = live_record
                                    && annotate_depletion(
                                        &pane_id,
                                        backend,
                                        &mut payload,
                                        &config,
                                        &panes,
                                    )
                                    .await;
                                let schedule = if live_record && failure.retryable && !failover {
                                    schedule_auto_continue(
                                        &pane_id,
                                        "Codex task failure",
                                        &config,
                                        &panes,
                                    )
                                } else {
                                    None
                                };
                                if live_record || recovering {
                                    *pane_state.codex_failure.lock().unwrap() =
                                        Some(CodexFailureState {
                                            cursor: line_start,
                                            retry_schedule: schedule,
                                        });
                                }
                                if live_record && !failure.retryable {
                                    pane_state.cancel_retry();
                                }
                                if live_record {
                                    annotate_retry(&mut payload, schedule);
                                    let _ = event_tx.send(libslop::Record {
                                        source: "hook".to_string(),
                                        event_type: "StopFailure".to_string(),
                                        pane_id: Some(pane_id.clone()),
                                        payload,
                                        cursor: None,
                                    });
                                }
                            } else if codex::task_completed_successfully(&record) {
                                if live_record || recovering {
                                    *pane_state.codex_failure.lock().unwrap() = None;
                                }
                                if live_record {
                                    pane_state.cancel_retry();
                                }
                            }
                        }

                        // Check if this transcript record triggers a state transition.
                        {
                            let current = pane_state.detailed_state.lock().unwrap().clone();
                            let active_prompt_id = if backend == libslop::Backend::Grok {
                                pane_state.grok_active_prompt_id.lock().unwrap().clone()
                            } else {
                                None
                            };
                            let grok_unbound_prompt_active = backend == libslop::Backend::Grok
                                && pane_state
                                    .grok_unbound_prompt_active
                                    .load(std::sync::atomic::Ordering::Acquire);
                            let event = PaneStateEvent::TranscriptRecord {
                                backend,
                                record_type: &record_type,
                                record: &record,
                                active_prompt_id: active_prompt_id.as_deref(),
                                grok_unbound_prompt_active,
                            };
                            if let Some(new_state) = reduce_pane_state(&current, &event) {
                                debug!(
                                    "transcript {} event while pane {} in {:?} — transitioning to {:?}",
                                    record_type, pane_id, current, new_state
                                );
                                if backend == libslop::Backend::Grok
                                    && let Some(prompt_id) = grok::terminal_prompt_id(&record)
                                {
                                    let guard = if active_prompt_id.is_some() {
                                        GrokTerminalGuard::ActivePrompt(prompt_id)
                                    } else {
                                        GrokTerminalGuard::NoActivePrompt
                                    };
                                    set_grok_terminal_detailed_state(
                                        &config,
                                        &pane_id,
                                        &new_state,
                                        Some(&current),
                                        guard,
                                        &event_tx,
                                        &panes,
                                    )
                                    .await;
                                } else {
                                    set_pane_detailed_state(
                                        &config,
                                        &pane_id,
                                        &new_state,
                                        Some(&current),
                                        &event_tx,
                                        &panes,
                                    )
                                    .await;
                                }
                                if live_record {
                                    panes.track_turn(&pane_id, &pane_state);
                                }
                            }
                        }

                        let grok_acp_is_live = backend == libslop::Backend::Grok
                            && pane_state
                                .grok()
                                .is_some_and(|runtime| runtime.acp_connected());
                        if !grok_acp_is_live
                            && let Some((event_type, mut payload)) =
                                decode_transcript_record(backend, &record)
                        {
                            if event_type == "turn_failed"
                                && let Some(failure) = *pane_state.codex_failure.lock().unwrap()
                                && failure.cursor == line_start
                            {
                                annotate_retry(&mut payload, failure.retry_schedule);
                            }
                            let _ = event_tx.send(libslop::Record {
                                source: "transcript".to_string(),
                                event_type,
                                pane_id: Some(pane_id.clone()),
                                payload,
                                cursor: Some(line_start),
                            });
                        }
                    }
                    Err(e) => {
                        debug!("failed to parse transcript line: {}", e);
                    }
                }
            }
            Err(e) => {
                warn!("error reading transcript {}: {}", path.display(), e);
                return;
            }
        }
    }
}

async fn transcript_needs_reopen(
    open_file: &tokio::fs::File,
    path: &std::path::Path,
    byte_pos: u64,
) -> bool {
    let Ok(open_metadata) = open_file.metadata().await else {
        return true;
    };
    let Ok(path_metadata) = tokio::fs::metadata(path).await else {
        return false;
    };
    if path_metadata.len() < byte_pos {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        open_metadata.dev() != path_metadata.dev() || open_metadata.ino() != path_metadata.ino()
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Read recent records without parsing a whole rollout on daemon startup
/// or on the first transcript request after restore. Cursors are byte offsets
/// of line starts. Read forward within each range so a line spanning several
/// ranges is decoded exactly once, in the range where it starts.
async fn read_transcript_window<T>(
    path: &std::path::Path,
    before: Option<u64>,
    limit: u64,
    decode: impl Fn(u64, serde_json::Value) -> Option<T>,
) -> std::io::Result<(Vec<T>, u64)> {
    use tokio::io::{AsyncBufReadExt, AsyncSeekExt};

    let file = tokio::fs::File::open(path).await?;
    let file_len = file.metadata().await?.len();
    let mut reader = tokio::io::BufReader::with_capacity(64 * 1024, file);
    let mut end = before.unwrap_or(file_len).min(file_len);
    let mut span = 64 * 1024;
    let mut result = Vec::new();
    let mut line = Vec::new();
    while end > 0 && (result.len() as u64) < limit {
        let start = end.saturating_sub(span);
        // Include the preceding byte to keep a record starting exactly on
        // the boundary. Otherwise discard the fragment of the previous line.
        let mut pos = reader
            .seek(std::io::SeekFrom::Start(start.saturating_sub(1)))
            .await?;
        if start > 0 {
            line.clear();
            pos += reader.read_until(b'\n', &mut line).await? as u64;
        }
        let remaining = limit - result.len() as u64;
        let mut recent = std::collections::VecDeque::new();
        while pos < end {
            line.clear();
            let n = reader.read_until(b'\n', &mut line).await?;
            if n == 0 {
                break;
            }
            if let Ok(record) = serde_json::from_slice(&line)
                && let Some(item) = decode(pos, record)
            {
                if recent.len() as u64 == remaining {
                    recent.pop_front();
                }
                recent.push_back(item);
            }
            pos += n as u64;
        }
        result.extend(recent.into_iter().rev());
        end = start;
        span = span.saturating_mul(2);
    }
    result.reverse();
    Ok((result, file_len))
}

fn decode_transcript_record(
    backend: libslop::Backend,
    record: &serde_json::Value,
) -> Option<(String, serde_json::Value)> {
    match backend {
        libslop::Backend::Codex => codex::transcript_record(record),
        libslop::Backend::Claude => Some((
            record
                .get("type")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown")
                .to_string(),
            record.clone(),
        )),
        libslop::Backend::Opencode => None,
        libslop::Backend::Grok => grok::decode_record(record),
        libslop::Backend::Agy => agy::transcript_record(record),
    }
}

async fn read_transcript_tail(
    path: &std::path::Path,
    n: u64,
    backend: libslop::Backend,
) -> std::io::Result<(Vec<(u64, String, serde_json::Value)>, u64)> {
    if backend == libslop::Backend::Grok {
        use tokio::io::AsyncBufReadExt;
        let file = tokio::fs::File::open(path).await?;
        let file_len = file.metadata().await?.len();
        let mut reader = tokio::io::BufReader::new(file);
        let mut line = String::new();
        let mut byte_pos = 0_u64;
        let mut records = Vec::new();
        while reader.read_line(&mut line).await? != 0 {
            let offset = byte_pos;
            byte_pos += line.len() as u64;
            if let Ok(raw) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                records.push((offset, raw));
            }
            line.clear();
        }
        let live = grok::filter_rewind_records(records);
        let start = live.len().saturating_sub(n as usize);
        let decoded = live
            .into_iter()
            .skip(start)
            .filter_map(|(offset, raw)| {
                decode_transcript_record(backend, &raw)
                    .map(|(event_type, payload)| (offset, event_type, payload))
            })
            .collect();
        return Ok((decoded, file_len));
    }
    read_transcript_window(path, None, n, |offset, raw| {
        decode_transcript_record(backend, &raw).map(|(kind, data)| (offset, kind, data))
    })
    .await
}

/// Read up to `limit` public transcript records that start
/// strictly before `before_offset` bytes. Returns `(records, at_beginning)`
/// where records are ordered oldest-first.
async fn read_transcript_before(
    path: &std::path::Path,
    before_offset: u64,
    limit: u64,
    backend: libslop::Backend,
) -> std::io::Result<(Vec<(u64, String, serde_json::Value)>, bool)> {
    if backend == libslop::Backend::Grok {
        use tokio::io::AsyncBufReadExt;
        let file = tokio::fs::File::open(path).await?;
        let mut reader = tokio::io::BufReader::new(file);
        let mut line = String::new();
        let mut byte_pos = 0_u64;
        let mut records = Vec::new();
        while reader.read_line(&mut line).await? != 0 {
            let offset = byte_pos;
            byte_pos += line.len() as u64;
            if offset >= before_offset {
                break;
            }
            if let Ok(raw) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                records.push((offset, raw));
            }
            line.clear();
        }
        let live = grok::filter_rewind_records(records);
        let at_beginning = live.len() <= limit as usize;
        let start = live.len().saturating_sub(limit as usize);
        let decoded = live
            .into_iter()
            .skip(start)
            .filter_map(|(offset, raw)| {
                decode_transcript_record(backend, &raw)
                    .map(|(event_type, payload)| (offset, event_type, payload))
            })
            .collect();
        return Ok((decoded, at_beginning));
    }
    let (window, _) = read_transcript_window(path, Some(before_offset), limit, |offset, raw| {
        decode_transcript_record(backend, &raw).map(|(kind, data)| (offset, kind, data))
    })
    .await?;
    let at_beginning = if limit == 0 {
        before_offset == 0
    } else {
        window.first().is_none_or(|(offset, _, _)| *offset == 0)
    };
    Ok((window, at_beginning))
}

/// Map of tmux pane ID → per-pane shared state.
///
/// ## Why this is a newtype, not a plain `DashMap`
///
/// An earlier version exposed `dashmap::DashMap` directly and deadlocked in
/// production (commit 2bac67b / r163): a `for entry in panes.iter()` loop held
/// a shard read guard across a `tmux(...).output().await`, and a concurrent
/// `panes.remove(...)` parked on the same shard's writer-preferring
/// `parking_lot::RwLock`.
///
/// The newtype fixes this by construction.  Only owned-return APIs are exposed
/// (`Arc<PaneState>`, `Option<Arc<PaneState>>`, `Vec<String>`) — none of which
/// borrow from the underlying map.  There is no way for a caller to obtain a
/// shard guard, so there is no way to hold one across an `.await`.
///
/// **Review rule:** do not add methods that return `dashmap::mapref::one::Ref`,
/// `RefMut`, `Entry`, or `Iter` (or anything that borrows from the map).  Every
/// public method must return an owned value.
#[derive(Clone)]
struct PaneMap {
    inner: Arc<dashmap::DashMap<String, Arc<PaneState>>>,
    account_health: Arc<std::sync::Mutex<pools::AccountHealth>>,
    active_turns: Option<Arc<continuation::ActiveTurns>>,
}

impl PaneMap {
    fn new() -> Self {
        Self {
            inner: Arc::new(dashmap::DashMap::new()),
            account_health: Arc::new(std::sync::Mutex::new(pools::AccountHealth::default())),
            active_turns: None,
        }
    }

    /// Return the `Arc<PaneState>` for `pane_id`, creating a fresh one if
    /// absent.  The shard guard is released before this returns.
    fn get_or_insert(&self, pane_id: &str) -> Arc<PaneState> {
        self.inner
            .entry(pane_id.to_string())
            .or_insert_with(|| Arc::new(PaneState::new()))
            .clone()
    }

    /// Return the existing `Arc<PaneState>` for `pane_id` if any.  The shard
    /// guard is released before this returns.
    fn get(&self, pane_id: &str) -> Option<Arc<PaneState>> {
        self.inner.get(pane_id).map(|r| r.clone())
    }

    fn resuming_codex(&self, pane_id: &str) -> bool {
        self.get(pane_id).is_some_and(|state| {
            state
                .codex_resuming
                .load(std::sync::atomic::Ordering::Acquire)
        })
    }

    /// Remove and return the `Arc<PaneState>` for `pane_id` if any.  The
    /// shard guard is released before this returns.
    fn remove(&self, pane_id: &str) -> Option<Arc<PaneState>> {
        let (_, state) = self.inner.remove(pane_id)?;
        self.forget_turn(pane_id, &state);
        Some(state)
    }

    /// Snapshot the currently tracked pane IDs without retaining shard guards.
    fn snapshot(&self) -> Vec<String> {
        self.inner.iter().map(|entry| entry.key().clone()).collect()
    }
}

/// Set of pane IDs in the `slopd` tmux session.
/// Populated from tmux on startup (so it survives slopd restarts) and kept
/// in sync as panes are created/killed.
///
/// See `PaneMap` doc-comment for the reason this is a newtype — same deadlock
/// hazard applies to `DashSet::iter()`.  Only owned-return APIs are exposed.
#[derive(Clone)]
struct ManagedPanes {
    inner: Arc<dashmap::DashSet<String>>,
}

impl ManagedPanes {
    fn new() -> Self {
        Self {
            inner: Arc::new(dashmap::DashSet::new()),
        }
    }

    fn insert(&self, pane_id: String) -> bool {
        self.inner.insert(pane_id)
    }

    fn remove(&self, pane_id: &str) -> bool {
        self.inner.remove(pane_id).is_some()
    }

    fn contains(&self, pane_id: &str) -> bool {
        self.inner.contains(pane_id)
    }

    /// Return a snapshot of the current pane IDs as an owned `Vec<String>`.
    ///
    /// This is the only way to iterate.  The shard guards used internally are
    /// released before the `Vec` is returned, so the caller is free to
    /// `.await` while walking the snapshot.  Writers that arrive after the
    /// snapshot is taken are not reflected — this is intentional; any change
    /// concurrent with a reconcile/reparent pass will be picked up on the
    /// next pass.
    fn snapshot(&self) -> Vec<String> {
        self.inner.iter().map(|r| r.key().clone()).collect()
    }
}

/// Populate the managed-pane set from the `slopd` tmux session.
/// Read the account a pane was launched under from its `@slopd_account` option.
/// Returns `None` when the option is unset/empty or the pane can't be queried
/// (e.g. the parent isn't a slopd-managed pane) — the caller then falls back to
/// `default_account` / the default account.
async fn read_pane_account(config: &libslop::SlopdConfig, pane_id: &str) -> Option<String> {
    let out = tmux(config)
        .args([
            "show-options",
            "-t",
            pane_id,
            "-p",
            "-v",
            libslop::TmuxOption::SlopdAccount.as_str(),
        ])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let val = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if val.is_empty() { None } else { Some(val) }
}

/// Read a pane's recorded opencode HTTP port (`@slopd_opencode_port`). `None`
/// if the option is unset (not an opencode pane) or unparseable.
async fn read_pane_opencode_port(config: &libslop::SlopdConfig, pane_id: &str) -> Option<u16> {
    let out = tmux(config)
        .args([
            "show-options",
            "-t",
            pane_id,
            "-p",
            "-v",
            libslop::TmuxOption::SlopdOpencodePort.as_str(),
        ])
        .output()
        .await
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

async fn read_pane_option(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    option: libslop::TmuxOption,
) -> Option<String> {
    let out = tmux(config)
        .args(["show-options", "-pqv", "-t", pane_id, option.as_str()])
        .output()
        .await
        .ok()?;
    let value = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !value.is_empty()).then_some(value)
}

async fn pane_opencode_client(
    config: &libslop::SlopdConfig,
    pane_id: &str,
    port: u16,
) -> opencode::OpencodeClient {
    let token = read_pane_option(config, pane_id, libslop::TmuxOption::SlopdOpencodeToken).await;
    let mut client = opencode::OpencodeClient::new(port, token);
    client.v2 = read_pane_option(config, pane_id, libslop::TmuxOption::SlopdOpencodeVersion)
        .await
        .as_deref()
        == Some("2");
    client
}

/// Scan the slopd session for managed panes and return the distinct
/// backend hook files whose hooks must be re-injected — one per account/backend
/// a recovered pane belongs to (the unnamed default included).
///
/// Only panes that have the `@slopd_managed` pane option set are considered managed
/// (i.e. were registered via `slopctl run`). For each recovered pane, replays the
/// last N transcript records through the state reducer to recover the real state
/// instead of leaving it stuck at BootingUp.
async fn load_managed_panes(
    config: &Arc<libslop::SlopdConfig>,
    managed: &ManagedPanes,
    event_tx: &EventTx,
    panes: &PaneMap,
) -> std::collections::HashSet<(std::path::PathBuf, libslop::Backend)> {
    let mut hook_paths = std::collections::HashSet::new();
    let session = config.tmux.session();
    // Enumerate the session's pane ids, then read each pane's options with
    // `show-options -p` (pane scope, *no* inheritance).
    //
    // We must NOT detect managed panes via a `#{@slopd_managed}` format on
    // `list-panes`: a format resolves user options hierarchically, so the
    // session's idle shell — which has no pane-level value — would inherit the
    // session-level @slopd_managed marker (set in main) and be wrongly adopted.
    // The per-pane `-p` read returns only options actually set on the pane, so
    // it sees @slopd_managed only on real managed panes (cf. pane_is_still_alive).
    let output = tmux(config)
        .args(["list-panes", "-s", "-t", &session, "-F", "#{pane_id}"])
        .output()
        .await;
    let Ok(out) = output else { return hook_paths };
    if !out.status.success() {
        return hook_paths;
    }
    for pane_id in String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let opts = match tmux(config)
            .args(["show-options", "-t", pane_id, "-p"])
            .output()
            .await
        {
            Ok(o) if o.status.success() => parse_pane_options(&String::from_utf8_lossy(&o.stdout)),
            _ => continue,
        };
        if !opts.slopd_managed {
            continue;
        }
        let pane_working_dir = tmux(config)
            .args([
                "display-message",
                "-p",
                "-t",
                pane_id,
                "#{pane_current_path}",
            ])
            .output()
            .await
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
                (!path.is_empty()).then(|| std::path::PathBuf::from(path))
            })
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        managed.insert(pane_id.to_string());

        // Record where this pane's hooks live so we can re-inject them.
        // An unresolvable account (removed from config, or a misconfigured
        // default_account) falls back to the reserved default account, which
        // always resolves — recovery must never crash startup.
        let mut resolved = config
            .resolve_account(opts.account.as_deref())
            .or_else(|_| config.resolve_account(Some(libslop::DEFAULT_ACCOUNT)))
            .expect("the reserved default account always resolves");
        let recovered_backend = opts.backend.unwrap_or(libslop::Backend::Claude);
        resolved.backend = recovered_backend;
        panes
            .get_or_insert(pane_id)
            .mark_unbound_backend(recovered_backend);
        if recovered_backend.uses_injected_hooks() {
            hook_paths.insert((config.resolved_hook_path(&resolved), recovered_backend));
        }

        // A daemon restart can interrupt an ongoing Codex resume. In that
        // case the previous turn's terminal record says nothing about the
        // new process. Neither recovery nor its tailer may replay it.
        let resuming = opts.resuming_codex();
        let transcript_path = opts.transcript_path.clone();
        let recovered_state = match transcript_path.as_deref() {
            Some(path) if resuming.is_none() => {
                recover_state_from_transcript(path, recovered_backend).await
            }
            _ => None,
        };
        let initial_state = recovered_state
            .or_else(|| opts.detailed_state.clone())
            .unwrap_or(libslop::PaneDetailedState::BootingUp);
        set_pane_detailed_state(config, pane_id, &initial_state, None, event_tx, panes).await;

        // Rebuild the identity snapshot from the pane's tmux options so a pane
        // recovered across a daemon restart is just as describable at death as a
        // freshly-spawned one (the death record's only other source, the pane's
        // options, is gone by the time it dies). The live pane path also gives
        // reconnecting companion transports such as Grok ACP the same cwd.
        let recovered_session_id = if recovered_backend == libslop::Backend::Agy {
            agy::recover_session_id(opts.session_id.as_deref(), transcript_path.as_deref())
        } else {
            opts.session_id
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        if let Some(sid) = recovered_session_id.as_deref()
            && opts.session_id.as_deref() != Some(sid)
        {
            info!(
                "recovering agy pane {} @slopd_session_id {:?} -> {:?}",
                pane_id, opts.session_id, sid
            );
            if let Err(e) = tmux_set_pane_option(
                config,
                pane_id,
                libslop::TmuxOption::SlopdSessionId.as_str(),
                sid,
            )
            .await
            {
                warn!(
                    "failed to update recovered @slopd_session_id on pane {}: {}",
                    pane_id, e
                );
            }
        }
        {
            let state = panes.get_or_insert(pane_id);
            let mut id = state.identity.lock().unwrap();
            id.backend = opts.backend.unwrap_or(libslop::Backend::Claude);
            id.account = Some(resolved.name.clone());
            id.tags = opts.tags.clone();
            // Immediate parent is the first ancestor; read the field directly since
            // `opts` is already partially moved (transcript_path) above, which would
            // block the `parent_pane_id()` method's whole-`self` borrow.
            id.parent_pane_id = opts.ancestor_panes.first().cloned();
            id.created_at = opts.created_at;
            id.working_dir = Some(pane_working_dir.to_string_lossy().into_owned());
            if let Some(sid) = recovered_session_id {
                id.session_id = Some(sid);
            }
        }
        panes.recover_turn(pane_id, opts.detailed_state.as_ref());

        if let Some(path) = transcript_path {
            let offset = match resuming {
                Some(session) => codex::resume_offset(&path, session),
                None => Some(0),
            };
            if let Some(offset) = offset {
                let state = panes.get_or_insert(pane_id);
                start_transcript_tail(config, panes, event_tx, pane_id, &state, &path, offset);
            }
        }

        if let Err(error) = backend_lifecycle(recovered_backend)
            .recover(RecoverContext {
                pane_id,
                options: &opts,
                working_dir: &pane_working_dir,
                config,
                panes,
                event_tx,
            })
            .await
        {
            warn!(
                "failed to recover {} pane {}: {}",
                recovered_backend.canonical_executable(),
                pane_id,
                error
            );
        }
    }
    hook_paths
}

/// Replay the last N records from a transcript file through the state reducer
/// to recover the pane's actual state after a slopd restart.
async fn recover_state_from_transcript(
    transcript_path: &str,
    backend: libslop::Backend,
) -> Option<libslop::PaneDetailedState> {
    // Grok's ACP transcript does not contain a terminal idle record. Its hook
    // state mirrored into tmux is the durable authority across daemon restarts;
    // replaying only updates would turn every idle session back into busy.
    if backend == libslop::Backend::Grok {
        return None;
    }
    let path = std::path::Path::new(transcript_path);
    let (records, _) = read_transcript_window(path, None, 100, |_, raw| Some(raw))
        .await
        .ok()?;
    if records.is_empty() {
        return None;
    }

    // Replay records through the reducer starting from BootingUp.
    let mut state = libslop::PaneDetailedState::BootingUp;
    let mut recovered = false;
    for record in &records {
        let record_type = record
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        let event = PaneStateEvent::TranscriptRecord {
            backend,
            record_type,
            record,
            active_prompt_id: None,
            grok_unbound_prompt_active: false,
        };
        if let Some(new_state) = reduce_pane_state(&state, &event) {
            state = new_state;
            recovered = true;
        }
    }
    // A metadata-only rollout supplies no state evidence. Preserve the saved
    // tmux state, including a Codex composer ready before its first prompt.
    recovered.then_some(state)
}

type EventTx = Arc<tokio::sync::broadcast::Sender<libslop::Record>>;
type LifecycleJournal = Arc<journal::LifecycleJournal>;
type PaneRegistered = Arc<tokio::sync::Notify>;
/// The most recent time each relevant tmux lifecycle hook fired, shared between
/// the TmuxHook handler and the reconcile loop. When a pane is found to have
/// vanished, a hook that landed just before it disambiguates the cause. tmux
/// fires these with no pane id (the pane is already gone), so temporal
/// correlation is the only signal available — and both may fire for one kill
/// (killing a window's last pane fires `after-kill-pane` *and* `window-unlinked`),
/// so they are tracked separately and `after-kill-pane`, the deliberate-kill
/// signal, is preferred over `window-unlinked`, which also fires for plain
/// window closes.
#[derive(Default)]
struct RecentHooks {
    after_kill_pane: Option<std::time::Instant>,
    window_unlinked: Option<std::time::Instant>,
}
type HookLog = Arc<std::sync::Mutex<RecentHooks>>;
/// How recently a tmux hook must have fired to be attributed to a vanished pane.
const HOOK_CORRELATION_WINDOW: std::time::Duration = std::time::Duration::from_secs(3);
/// Sessions from a checkpoint that still need to be resumed.
#[derive(Clone)]
struct PendingRestoreState {
    source: journal::GenerationKey,
    panes: Vec<libslop::PaneInfo>,
    parents: SessionParents,
}
#[derive(Default)]
struct Recovery {
    // A backup must not race a partial restore. Hooks and status queries must
    // still work while the backends are starting.
    operation: Arc<Mutex<()>>,
    pending: std::sync::Mutex<Option<PendingRestoreState>>,
}

/// How long to wait for a pane to be registered before concluding that a hook
/// came from a genuinely unmanaged (external) pane.  The race window is
/// typically sub-millisecond; 2 s is generous headroom for a loaded system.
const PANE_REGISTRATION_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

fn filters_match(filters: &[libslop::EventFilter], ev: &libslop::Record) -> bool {
    if filters.is_empty() {
        return true;
    }
    filters.iter().any(|f| {
        if let Some(ref src) = f.source
            && src != &ev.source
        {
            return false;
        }
        if let Some(ref et) = f.event_type
            && et != &ev.event_type
        {
            return false;
        }
        if let Some(ref pane_id) = f.pane_id
            && ev.pane_id.as_deref() != Some(pane_id.as_str())
        {
            return false;
        }
        if let Some(ref session_id) = f.session_id
            && ev.payload.get("session_id").and_then(|v| v.as_str()) != Some(session_id.as_str())
        {
            return false;
        }
        for (k, v) in &f.payload_match {
            if ev.payload.get(k) != Some(v) {
                return false;
            }
        }
        if !libslop::predicates_match(&ev.payload, &f.payload_path_match) {
            return false;
        }
        true
    })
}

/// Tmux session-scope hooks that slopd subscribes to on the slopd session.
/// Each entry is (hook_name, include_pane_id).
/// Note: pane-exited and pane-died are pane/window-scoped in tmux and cannot
/// be set at session level, so we rely on a background polling reconciler for
/// detecting process exit.
const TMUX_HOOKS: &[(&str, bool)] = &[
    ("after-kill-pane", false),
    ("window-linked", false),
    ("window-unlinked", false),
];

/// Build the `run-shell` command string for a tmux hook.
/// Includes XDG_RUNTIME_DIR so slopctl can find the slopd socket even when
/// the hook fires in the tmux server's environment (not a pane).
fn tmux_hook_command(slopctl: &str, hook_name: &str, include_pane_id: bool) -> String {
    let runtime_dir = libslop::runtime_dir();
    let runtime_str = runtime_dir.to_str().unwrap();
    if include_pane_id {
        format!(
            "run-shell \"XDG_RUNTIME_DIR={} {} tmux-hook {} #{{hook_pane}} || true\"",
            runtime_str, slopctl, hook_name
        )
    } else {
        format!(
            "run-shell \"XDG_RUNTIME_DIR={} {} tmux-hook {} || true\"",
            runtime_str, slopctl, hook_name
        )
    }
}

/// Idempotently register slopd's tmux hooks on the slopd session.
/// Appends our hook commands if not already present; removes stale entries
/// from a previous slopctl path.
async fn register_tmux_hooks(config: &libslop::SlopdConfig) {
    let slopctl = config.hook_slopctl();
    let session = config.tmux.session();

    // Read existing hooks.
    let existing = match tmux(config)
        .args(["show-hooks", "-t", &session])
        .output()
        .await
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).to_string(),
        _ => String::new(),
    };

    for &(hook_name, include_pane_id) in TMUX_HOOKS {
        let our_command = tmux_hook_command(&slopctl, hook_name, include_pane_id);

        // Check if our exact command is already present.
        let already_present = existing.lines().any(|line| {
            line.starts_with(&format!("{}[", hook_name)) && line.contains(&our_command)
        });
        if already_present {
            continue;
        }

        // Remove stale entries: lines whose command contains "slopctl tmux-hook <hook>"
        // (or an absolute path ending in /slopctl) but is not our current command.
        let stale_marker = format!("slopctl tmux-hook {}", hook_name);
        let mut stale_indices: Vec<i32> = Vec::new();
        for line in existing.lines() {
            let prefix_bracket = format!("{}[", hook_name);
            if !line.starts_with(&prefix_bracket) {
                continue;
            }
            // Check if this is a slopctl tmux-hook command (but not ours).
            let is_slopctl_hook = line.contains(&stale_marker) && !line.contains(&our_command);
            if !is_slopctl_hook {
                continue;
            }
            // Extract the array index from "hook-name[N] ...".
            if let Some(idx_str) = line
                .strip_prefix(&prefix_bracket)
                .and_then(|s| s.split(']').next())
                && let Ok(idx) = idx_str.parse::<i32>()
            {
                stale_indices.push(idx);
            }
        }

        // Remove stale entries in reverse order so indices stay valid.
        stale_indices.sort_unstable();
        for &idx in stale_indices.iter().rev() {
            let indexed_name = format!("{}[{}]", hook_name, idx);
            let _ = tmux(config)
                .args(["set-hook", "-u", "-t", &session, &indexed_name])
                .output()
                .await;
        }

        // Append our hook.
        if let Err(e) = tmux(config)
            .args(["set-hook", "-a", "-t", &session, hook_name, &our_command])
            .status()
            .await
        {
            warn!("failed to set tmux hook {}: {}", hook_name, e);
        }
    }
}

type SessionLock = Arc<Mutex<()>>;

/// Return true for an existing session so startup does not restore it twice.
async fn ensure_tmux_session(config: &libslop::SlopdConfig) -> Result<bool, String> {
    let session = config.tmux.session();
    let has_session = || {
        let mut cmd = tmux(config);
        cmd.args(["has-session", "-t", &session])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd
    };
    if has_session()
        .status()
        .await
        .map_err(|e| format!("tmux has-session: {e}"))?
        .success()
    {
        return Ok(true);
    }

    // new-session can start the server. tmux marks its pane scopes PartOf
    // the server's unit, so that unit must survive a stop of slopd.service.
    let start_server = config.tmux.should_start_server();
    let scoped = start_server && std::env::var("SLOPD_TMUX_SCOPE").as_deref() == Ok("1");
    let mut cmd = tmux_command(config, scoped);
    if !start_server {
        cmd.arg("-N");
    }
    let result = cmd
        .args(["new-session", "-d", "-s", &session])
        .output()
        .await
        .map_err(|e| format!("failed to run {:?}: {e}", cmd.as_std().get_program()))?;
    if result.status.success() {
        return Ok(false);
    }
    // Another client or the server's startup configuration may have won the race.
    if has_session().status().await.is_ok_and(|s| s.success()) {
        return Ok(true);
    }
    Err(format!(
        "tmux new-session failed ({}): {}",
        result.status,
        String::from_utf8_lossy(&result.stderr).trim()
    ))
}

async fn configure_tmux_session(config: &libslop::SlopdConfig) -> Result<(), String> {
    let output = tmux(config)
        .args([
            "set-option",
            "-t",
            &config.tmux.session(),
            libslop::TmuxOption::SlopdManaged.as_str(),
            "true",
        ])
        .output()
        .await
        .map_err(|e| format!("tmux set-option: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "failed to mark tmux session: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    register_tmux_hooks(config).await;
    Ok(())
}

/// Recreate the slopd tmux session (server + session + hooks) under the lock.
async fn recreate_slopd_session(config: &libslop::SlopdConfig, session_lock: &SessionLock) {
    let _guard = session_lock.lock().await;
    match ensure_tmux_session(config).await {
        Ok(true) => return,
        Ok(false) => info!("recreated slopd tmux session"),
        Err(e) => {
            error!("failed to recreate slopd tmux session: {e}");
            return;
        }
    }
    if let Err(e) = configure_tmux_session(config).await {
        error!("failed to configure recreated tmux session: {e}");
    }
}

/// Check whether a failed tmux output indicates the server or session is gone.
fn is_tmux_session_gone(output: &std::process::Output) -> bool {
    if output.status.success() {
        return false;
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr.contains("no server running on")
        || stderr.contains("can't find session:")
        || stderr.contains("can't find window:")
}

/// Run a tmux command that targets the slopd session.  If it fails because
/// the server or session is gone, recreate under the lock and retry once.
async fn tmux_session_output(
    config: &libslop::SlopdConfig,
    session_lock: &SessionLock,
    build_cmd: impl Fn(&libslop::SlopdConfig) -> tokio::process::Command,
) -> std::io::Result<std::process::Output> {
    let output = build_cmd(config).output().await?;
    if !is_tmux_session_gone(&output) {
        return Ok(output);
    }
    recreate_slopd_session(config, session_lock).await;
    build_cmd(config).output().await
}

/// The single chokepoint for recording a pane's death. Every teardown path
/// (explicit kill, process exit, external removal, lost server) routes through
/// here so the death is described exactly once, completely, and consistently:
///
///  1. a structured log line to stderr → the systemd journal (`journalctl --user
///     -u slopd`). Abnormal deaths (vanished / nonzero exit / server gone) log at
///     WARN so they are visible at slopd's default verbosity; routine ones (a
///     clean `slopctl kill` or zero exit) log at INFO.
///  2. the `PaneDestroyed` broadcast, enriched with the same fields so a live
///     `slopctl` listener sees them too (and `slopctl run` keeps reading the
///     `exit_status`/`output` it always has).
///
/// `state` is the [`PaneState`] the caller just removed from the map — its
/// identity snapshot is the only surviving description of the pane once tmux has
/// dropped it. This makes "what happened to pane %N?" answerable from the journal
/// alone, which is exactly what a lingering `pane=None` kill-hook could not do.
#[allow(clippy::too_many_arguments)]
fn record_pane_death(
    event_tx: &EventTx,
    lifecycle: &LifecycleJournal,
    pane_id: &str,
    cause: DeathCause,
    detected_by: DeathDetectedBy,
    state: Option<&Arc<PaneState>>,
    exit_status: Option<i64>,
    output_tail: Option<String>,
    preceding_hook: Option<String>,
) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let (identity, last_state) = match state {
        Some(s) => (
            s.identity.lock().unwrap().clone(),
            Some(s.detailed_state.lock().unwrap().clone()),
        ),
        None => (PaneIdentity::default(), None),
    };
    let lived_secs = identity.created_at.map(|c| ts.saturating_sub(c));
    let output_tail = output_tail.filter(|s| !s.is_empty());
    let last_state_str = last_state.as_ref().map(|s| s.as_str());

    // Persist the recovery identity before broadcasting the ephemeral event.
    // Prefer the latest checkpoint because it carries tags/account/transcript;
    // merge the in-memory identity over it because that is freshest at death.
    let detailed_state = last_state
        .clone()
        .unwrap_or(libslop::PaneDetailedState::BootingUp);
    let mut pane = lifecycle
        .checkpoint_pane(pane_id)
        .unwrap_or_else(|| libslop::PaneInfo {
            pane_id: pane_id.to_string(),
            created_at: identity.created_at.unwrap_or(ts),
            last_active: ts,
            session_id: identity.session_id.clone(),
            parent_pane_id: identity.parent_pane_id.clone(),
            tags: identity.tags.clone(),
            state: detailed_state.to_simple(),
            detailed_state: detailed_state.clone(),
            working_dir: identity.working_dir.clone(),
            transcript_path: state.and_then(|state| state.transcript_path.lock().unwrap().clone()),
            account: identity
                .account
                .clone()
                .unwrap_or_else(|| libslop::DEFAULT_ACCOUNT.to_string()),
            backend: identity.backend,
            pane_title: identity.title.clone(),
            provider_attributes: None,
        });
    pane.created_at = identity.created_at.unwrap_or(pane.created_at);
    pane.session_id = identity.session_id.clone().or(pane.session_id);
    pane.parent_pane_id = identity.parent_pane_id.clone().or(pane.parent_pane_id);
    pane.working_dir = identity.working_dir.clone().or(pane.working_dir);
    pane.pane_title = identity.title.clone().or(pane.pane_title);
    pane.backend = identity.backend;
    pane.state = detailed_state.to_simple();
    pane.detailed_state = detailed_state;
    let generation = lifecycle.current_generation();
    let grave = libslop::GraveEntry {
        grave_id: uuid::Uuid::now_v7().to_string(),
        tmux_boot_id: generation.tmux_boot_id,
        tmux_session_id: generation.tmux_session_id,
        destroyed_at: ts,
        cause: cause.as_str().to_string(),
        detected_by: detected_by.as_str().to_string(),
        pane,
        revived_at: None,
        revived_as: None,
    };
    if let Err(e) = lifecycle.record_destroyed(grave) {
        warn!("failed to persist pane {} death: {}", pane_id, e);
    }

    // 1. Structured journal line — one line, all forensic fields, greppable.
    let line = format!(
        "pane {} died: cause={} detected_by={} backend={} session={} parent={} state={} exit={} lived={} title={:?} cwd={} preceding_hook={}",
        pane_id,
        cause.as_str(),
        detected_by.as_str(),
        identity.backend.canonical_executable(),
        identity.session_id.as_deref().unwrap_or("?"),
        identity.parent_pane_id.as_deref().unwrap_or("-"),
        last_state_str.unwrap_or("?"),
        exit_status
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".into()),
        lived_secs
            .map(|s| format!("{s}s"))
            .unwrap_or_else(|| "?".into()),
        identity.title.as_deref().unwrap_or("-"),
        identity.working_dir.as_deref().unwrap_or("-"),
        preceding_hook.as_deref().unwrap_or("-"),
    );
    if cause.is_abnormal(exit_status) {
        warn!("{line}");
    } else {
        info!("{line}");
    }
    // For an abnormal SelfExit the pane printed its dying words; surface them too
    // (the ephemeral PaneDestroyed broadcast may have no listener at death time).
    if let Some(out) = output_tail
        .as_ref()
        .filter(|_| cause.is_abnormal(exit_status))
    {
        warn!("pane {} death output:\n{}", pane_id, out);
    }

    // 2. Enriched PaneDestroyed broadcast. Keeps the legacy `exit_status`/`output`
    // keys `slopctl run` reads, plus the full identity/cause for richer listeners.
    let mut payload = serde_json::json!({
        "pane_id": pane_id,
        "cause": cause.as_str(),
        "detected_by": detected_by.as_str(),
        "backend": identity.backend.canonical_executable(),
        "ts": ts,
    });
    if let Some(sid) = identity.session_id {
        payload["session_id"] = serde_json::json!(sid);
    }
    if let Some(parent) = identity.parent_pane_id {
        payload["parent_pane_id"] = serde_json::json!(parent);
    }
    if let Some(cwd) = identity.working_dir {
        payload["working_dir"] = serde_json::json!(cwd);
    }
    if let Some(title) = identity.title {
        payload["title"] = serde_json::json!(title);
    }
    if let Some(s) = last_state_str {
        payload["last_state"] = serde_json::json!(s);
    }
    if let Some(spawned) = identity.created_at {
        payload["spawned_at"] = serde_json::json!(spawned);
    }
    if let Some(l) = lived_secs {
        payload["lived_secs"] = serde_json::json!(l);
    }
    if let Some(code) = exit_status {
        payload["exit_status"] = serde_json::json!(code);
    }
    if let Some(out) = output_tail {
        payload["output"] = serde_json::json!(out);
    }
    if let Some(hook) = preceding_hook {
        payload["preceding_hook"] = serde_json::json!(hook);
    }
    let _ = event_tx.send(libslop::Record {
        source: "slopd".to_string(),
        event_type: "PaneDestroyed".to_string(),
        pane_id: Some(pane_id.to_string()),
        payload,
        cursor: None,
    });
}

/// Attribute a vanished pane's cause to a recent tmux hook, if one fired within
/// [`HOOK_CORRELATION_WINDOW`]. `after-kill-pane` (an explicit external
/// kill-pane/kill-window) is preferred over `window-unlinked` (which also fires
/// as a side effect of that same kill, and for plain window closes), so a
/// deliberate external kill is reported as such even when both hooks landed.
fn recent_hook(hook_log: &HookLog) -> Option<String> {
    let fresh =
        |at: Option<std::time::Instant>| at.is_some_and(|t| t.elapsed() <= HOOK_CORRELATION_WINDOW);
    let hooks = hook_log.lock().unwrap();
    if fresh(hooks.after_kill_pane) {
        Some("after-kill-pane".to_string())
    } else if fresh(hooks.window_unlinked) {
        Some("window-unlinked".to_string())
    } else {
        None
    }
}

/// Reconcile managed_panes against live tmux panes, emitting PaneDestroyed
/// for any managed pane that no longer exists.
async fn reconcile_panes(
    config: &libslop::SlopdConfig,
    panes: &PaneMap,
    managed_panes: &ManagedPanes,
    event_tx: &EventTx,
    hook_log: &HookLog,
    lifecycle: &LifecycleJournal,
) {
    let session = config.tmux.session();
    // Pull pane_dead/pane_dead_status alongside the id: a pane we set
    // remain-on-exit on does NOT vanish when its process exits — it lingers as a
    // DEAD pane (still listed here) with its final screen frozen. We must tell
    // that apart from a pane tmux no longer lists at all.
    let output = tmux(config)
        .args([
            "list-panes",
            "-s",
            "-t",
            &session,
            "-F",
            "#{pane_id} #{pane_dead} #{pane_dead_status}",
        ])
        .output()
        .await;
    // `server_gone` distinguishes a vanished-pane cause: when the whole tmux
    // server/session is gone every managed pane died together (ServerGone),
    // versus a single pane externally removed while the server lived (Vanished).
    let mut server_gone = false;
    let (present_ids, dead_panes): (
        std::collections::HashSet<String>,
        std::collections::HashMap<String, Option<i64>>,
    ) = match output {
        Ok(out) if out.status.success() => parse_list_panes(&String::from_utf8_lossy(&out.stdout)),
        Ok(out)
            if {
                let stderr = String::from_utf8_lossy(&out.stderr);
                stderr.contains("no server running on") || stderr.contains("can't find session:")
            } =>
        {
            // Server or session is gone — all managed panes are dead.
            server_gone = true;
            (
                std::collections::HashSet::new(),
                std::collections::HashMap::new(),
            )
        }
        _ => return,
    };

    // Test hook: simulate the production failure mode where `tmux list-panes`
    // transiently returned without our managed panes.  Used by the reconcile
    // false-positive regression test. Compiled only under the `testing` feature so
    // the env-var branch never exists in a production daemon.
    #[cfg(feature = "testing")]
    let (present_ids, dead_panes) = if std::env::var("SLOPD_TEST_RECONCILE_FORCE_EMPTY").is_ok() {
        (
            std::collections::HashSet::new(),
            std::collections::HashMap::new(),
        )
    } else {
        (present_ids, dead_panes)
    };

    let managed = managed_panes.snapshot();

    // Path 1: managed panes that exited and are lingering as DEAD panes (thanks
    // to the remain-on-exit we set at spawn). Capture their frozen final screen
    // and exit status to explain the death, emit an enriched PaneDestroyed, then
    // kill-pane to clear the husk.
    for pane_id in &managed {
        if let Some(exit_status) = dead_panes.get(pane_id).copied() {
            handle_dead_pane(
                config,
                panes,
                managed_panes,
                event_tx,
                lifecycle,
                pane_id,
                exit_status,
            )
            .await;
        }
    }

    // Path 2: managed panes tmux no longer lists at all. This is the original
    // vanished-pane path — a pane that disappeared without lingering (force-killed,
    // remain-on-exit somehow unset, or the whole server/session gone). Dead panes
    // are in `present_ids`, so they are excluded here and handled in Path 1 above.
    let candidates: Vec<String> = managed
        .into_iter()
        .filter(|id| !present_ids.contains(id))
        .collect();

    for pane_id in candidates {
        // The session-scoped list-panes call above can transiently fail to
        // include a still-alive pane: the slopd session may be briefly missing
        // (recreated between ticks), tmux may return "can't find session:"
        // during a concurrent operation, or the result may be otherwise
        // incomplete.  Once we wrongly call `managed_panes.remove(...)`, the
        // pane is permanently disowned for the rest of this slopd's lifetime
        // — Send/Interrupt/Tag all reject it, and hooks from it are dropped.
        // Verify per-pane via show-options before declaring death.  Pane IDs
        // are global to the tmux server, so this works regardless of which
        // session the pane currently lives in.
        if pane_is_still_alive(config, &pane_id).await {
            continue;
        }

        // `after-kill-pane` and `window-unlinked` can trigger concurrent
        // reconciles for the same disappearance. Atomically claim teardown via
        // the managed set so only one task removes the identity snapshot and
        // emits PaneDestroyed; a second task would otherwise emit a duplicate
        // record with an empty identity.
        if !managed_panes.remove(&pane_id) {
            continue;
        }
        reparent_children_of(config, managed_panes, &pane_id).await;
        let state = panes.remove(&pane_id);
        if let Some(ref state) = state {
            state.cancel_drivers();
        }
        // A gone server killed every pane at once (ServerGone); otherwise this
        // single pane was removed out from under slopd (Vanished). For a vanished
        // pane, correlate the most recent tmux lifecycle hook to say whether it
        // was an external kill-pane (`after-kill-pane`) or a closed window.
        let cause = if server_gone {
            DeathCause::ServerGone
        } else {
            DeathCause::Vanished
        };
        let preceding_hook = (cause == DeathCause::Vanished)
            .then(|| recent_hook(hook_log))
            .flatten();
        record_pane_death(
            event_tx,
            lifecycle,
            &pane_id,
            cause,
            DeathDetectedBy::ReconcileVanished,
            state.as_ref(),
            None,
            None,
            preceding_hook,
        );
    }
}

/// Parse `list-panes -F '#{pane_id} #{pane_dead} #{pane_dead_status}'` output
/// into (every listed pane id, map of dead pane id -> exit status). A pane id
/// never contains whitespace and the two flags are integers, so splitting on
/// whitespace is unambiguous. `pane_dead_status` is empty for a live pane and is
/// only read when `pane_dead` is 1.
fn parse_list_panes(
    stdout: &str,
) -> (
    std::collections::HashSet<String>,
    std::collections::HashMap<String, Option<i64>>,
) {
    let mut present = std::collections::HashSet::new();
    let mut dead = std::collections::HashMap::new();
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(id) = parts.next() else { continue };
        present.insert(id.to_string());
        if parts.next() == Some("1") {
            let status = parts.next().and_then(|s| s.parse::<i64>().ok());
            dead.insert(id.to_string(), status);
        }
    }
    (present, dead)
}

/// Extract a resume-target session id from `slopctl run`'s passthrough args.
/// Accepts the uniform `--resume <id>` (matching Claude's own flag) as well as
/// opencode's native `-s <id>` / `--session <id>`, plus the `--flag=<id>`
/// spellings. Returns the first id found. The run handler uses this to bind an
/// opencode pane to the resumed session instead of POSTing a fresh one (which
/// would strand the resumed conversation on a new empty session).
fn extract_resume_target(args: &[String]) -> Option<String> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--resume" | "-s" | "--session" => {
                if let Some(v) = it.next()
                    && !v.starts_with('-')
                {
                    return Some(v.clone());
                }
            }
            other => {
                for pfx in ["--resume=", "--session=", "-s="] {
                    if let Some(v) = other.strip_prefix(pfx) {
                        return Some(v.to_string());
                    }
                }
            }
        }
    }
    None
}

/// Remove every resume flag (and its separate value) from an arg list, in any
/// spelling [`extract_resume_target`] recognizes. The run handler uses this to
/// re-express an opencode resume as the canonical `-s <id>`: opencode rejects
/// `--resume`, prints its usage, and exits — killing the pane.
fn strip_resume_flags(args: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--resume" | "-s" | "--session" => {
                // Drop the flag and its value token.
                let _ = it.next();
            }
            other
                if other.starts_with("--resume=")
                    || other.starts_with("--session=")
                    || other.starts_with("-s=") => {}
            _ => out.push(a),
        }
    }
    out
}

/// Handle a managed pane that exited and is lingering as a DEAD pane because we
/// set remain-on-exit on it at spawn. Capture its frozen final screen and exit
/// status — the whole point of remain-on-exit — emit an enriched PaneDestroyed
/// carrying them so `slopctl run` can explain WHY the pane died, then kill-pane
/// to clear the husk. Mirrors the vanished-pane cleanup (reparent children,
/// cancel the transcript tail, drop from both maps) so internal state stays
/// consistent regardless of which death path fired.
async fn handle_dead_pane(
    config: &libslop::SlopdConfig,
    panes: &PaneMap,
    managed_panes: &ManagedPanes,
    event_tx: &EventTx,
    lifecycle: &LifecycleJournal,
    pane_id: &str,
    exit_status: Option<i64>,
) {
    if let Some(state) = panes.get(pane_id)
        && state.runtime().backend() == libslop::Backend::Codex
    {
        // A retry may have succeeded since the reconciler listed this pane.
        if state
            .codex_resuming
            .load(std::sync::atomic::Ordering::Acquire)
            || !tmux(config)
                .args(["display-message", "-p", "-t", pane_id, "#{pane_dead}"])
                .output()
                .await
                .is_ok_and(|out| out.stdout == b"1\n")
        {
            return;
        }
    }
    // Multiple lifecycle hooks can reconcile the same dead pane concurrently.
    // Claim it once before doing any async capture or cleanup.
    if !managed_panes.remove(pane_id) {
        return;
    }

    // Capture the final screen BEFORE killing the pane. remain-on-exit froze it
    // at the instant the process exited, so this is exactly what the user would
    // have seen — typically the startup error claude printed before bailing.
    //
    // Crucially we include scrollback (`-S -200`): when a pane dies, tmux renders
    // its own "Pane is dead" line on the visible screen and the process's actual
    // final output ends up just above it in history. Capturing only the visible
    // screen loses the very lines we want; the scrollback window recovers them.
    // `dead_pane_output_tail` then trims the padding/footer down to the tail.
    let captured = tmux(config)
        .args(["capture-pane", "-t", pane_id, "-p", "-S", "-200"])
        .output()
        .await;
    let output_tail = match captured {
        Ok(out) if out.status.success() => {
            dead_pane_output_tail(&String::from_utf8_lossy(&out.stdout))
        }
        _ => String::new(),
    };

    reparent_children_of(config, managed_panes, pane_id).await;
    let state = panes.remove(pane_id);
    if let Some(ref state) = state {
        state.cancel_drivers();
    }

    // Record the death once, completely: the process exited on its own, so this
    // is a SelfExit carrying its exit status and the dying-words screen tail.
    // record_pane_death logs it (WARN when the exit was nonzero, so it stays in
    // the journal at default verbosity) and broadcasts the enriched
    // PaneDestroyed that `slopctl run` reads.
    record_pane_death(
        event_tx,
        lifecycle,
        pane_id,
        DeathCause::SelfExit,
        DeathDetectedBy::ReconcileDeadPane,
        state.as_ref(),
        exit_status,
        Some(output_tail),
        None,
    );

    // Clear the husk now that we've captured everything we need from it.
    let _ = tmux(config)
        .args(["kill-pane", "-t", pane_id])
        .output()
        .await;
}

/// Reduce tmux's `capture-pane -p` dump of a dead pane to a small, meaningful
/// tail for the PaneDestroyed payload. capture-pane returns the whole visible
/// grid (mostly blank padding) plus tmux's own "Pane is dead (status N, <date>)"
/// footer; drop that footer (the exit status is reported separately) and the
/// blank padding, then bound the result to `MAX_LINES`/`MAX_BYTES` so the
/// broadcast Record stays small.
fn dead_pane_output_tail(captured: &str) -> String {
    const MAX_LINES: usize = 40;
    const MAX_BYTES: usize = 4096;
    let lines: Vec<&str> = captured
        .lines()
        .map(|l| l.trim_end())
        .filter(|l| !l.trim_start().starts_with("Pane is dead (status "))
        .collect();
    let (Some(first), Some(last)) = (
        lines.iter().position(|l| !l.is_empty()),
        lines.iter().rposition(|l| !l.is_empty()),
    ) else {
        return String::new();
    };
    let meaningful = &lines[first..=last];
    let tail = if meaningful.len() > MAX_LINES {
        &meaningful[meaningful.len() - MAX_LINES..]
    } else {
        meaningful
    };
    let mut out = tail.join("\n");
    if out.len() > MAX_BYTES {
        // Keep the most recent output (the tail end). Advance to a char boundary
        // so we never slice through a multi-byte sequence.
        let cut = out.len() - MAX_BYTES;
        let cut = (cut..=out.len())
            .find(|&i| out.is_char_boundary(i))
            .unwrap_or(out.len());
        out = out[cut..].to_string();
    }
    out
}

/// Confirm that `pane_id` is still alive in tmux and still flagged as
/// slopd-managed.  Returns `true` if show-options succeeds and reports
/// `@slopd_managed=true`.  Returns `false` when tmux confirms the pane is
/// gone (stderr signalling "no such pane:" / "can't find pane:") or when
/// `@slopd_managed` has been cleared.  On ambiguous errors (e.g. tmux
/// unavailable, unknown stderr) we return `true` to err on the side of
/// keeping the pane managed — the next reconcile tick will retry, which is
/// far cheaper than the alternative of permanently disowning a live pane.
async fn pane_is_still_alive(config: &libslop::SlopdConfig, pane_id: &str) -> bool {
    let out = tmux(config)
        .args(["show-options", "-t", pane_id, "-p"])
        .output()
        .await;
    match out {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_pane_options(&stdout).slopd_managed
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            // tmux phrasing varies by version: "no such pane:", "can't find pane:".
            // Anything else is treated as a transient/ambiguous error and the
            // pane is kept (caller will retry next tick).
            !(stderr.contains("no such pane:") || stderr.contains("can't find pane:"))
        }
        Err(_) => true,
    }
}

fn main() {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.enable_all();
    #[cfg(feature = "testing")]
    if let Some(threads) = std::env::var("SLOPD_TEST_WORKER_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        builder.worker_threads(threads);
    }
    builder
        .build()
        .expect("failed to build tokio runtime")
        .block_on(async_main());
}

async fn async_main() {
    std::sync::LazyLock::force(&DAEMON_EXECUTABLE);
    let cli = Cli::parse();
    if let Some(CliCommand::OpencodeRun {
        port,
        session,
        create_session,
        server_arg,
        command,
    }) = &cli.command
    {
        match opencode_v2::run(*port, session, *create_session, server_arg, command).await {
            Ok(code) => std::process::exit(code),
            Err(error) => {
                eprintln!("OpenCode 2: {error}");
                std::process::exit(1);
            }
        }
    }

    // Resolve the config file path once (CLI override or default) so the initial
    // load and every SIGHUP reload read the same file.
    let config_path = cli
        .config
        .as_deref()
        .map(libslop::expand_path)
        .unwrap_or_else(libslop::SlopdConfig::config_path);
    let mut config = libslop::SlopdConfig::load_from(&config_path);

    let verbosity = cli.verbose.max(config.verbose);
    let level = libslop::verbosity_to_level(verbosity);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level.as_str())),
        )
        .with_writer(std::io::stderr)
        .init();
    // Apply CLI overrides and the slopctl path resolution to the initial
    // config; capture as a closure so SIGHUP can re-apply the same massaging
    // to a freshly-loaded config.
    let executable_override = cli.executable.clone();
    let cli_socket_override = cli.socket.as_deref().map(libslop::expand_path);
    let configured_socket_at_startup = config.configured_control_socket();
    let startup_socket_override = cli_socket_override
        .clone()
        .or_else(|| configured_socket_at_startup.clone());
    let frozen_socket_override = startup_socket_override.clone();
    let apply_overrides = move |cfg: &mut libslop::SlopdConfig| {
        if let Some(executable) = executable_override.clone() {
            cfg.run.executable = Some(if executable.len() == 1 {
                libslop::Executable::String(executable.into_iter().next().unwrap())
            } else {
                libslop::Executable::Array(executable)
            });
        }
        cfg.run.slopctl = libslop::resolve_slopctl(&cfg.run.slopctl);
        // The listener is bound once for the lifetime of this process. Freeze
        // the startup-selected socket into every reloaded config so later hook
        // injection cannot point at a path the daemon is not listening on.
        cfg.control_socket = frozen_socket_override.clone();
    };
    apply_overrides(&mut config);

    if let Some(CliCommand::UninjectHooks) = cli.command {
        // Clean every dir slopd might have injected into: the default plus all
        // configured accounts.
        let mut failed = false;
        for (hook_path, backend) in config.all_hook_paths() {
            if let Err(e) = libslop::remove_backend_hooks_from_file(&hook_path, backend) {
                error!("failed to remove hooks from {}: {}", hook_path.display(), e);
                failed = true;
            } else {
                info!("removed slopctl hooks from {}", hook_path.display());
            }
        }
        if failed {
            std::process::exit(1);
        }
        return;
    }

    let initial_config = Arc::new(config);
    // Watch channel lets SIGHUP swap the live config atomically. Every code
    // path that needs the current config snapshots `config_rx.borrow().clone()`
    // at the moment it dispatches work; in-flight operations keep their
    // existing Arc snapshot for consistency.
    let (config_tx, config_rx) =
        tokio::sync::watch::channel::<Arc<libslop::SlopdConfig>>(initial_config.clone());
    // Counter bumped on every successful reload so callers can wait deterministically
    // for SIGHUP to take effect (exposed via Status.config_generation).
    let config_generation: Arc<std::sync::atomic::AtomicU64> =
        Arc::new(std::sync::atomic::AtomicU64::new(0));
    let config = initial_config;

    let session_existed = ensure_tmux_session(&config).await.unwrap_or_else(|e| {
        error!("failed to initialize slopd tmux session: {e}");
        std::process::exit(1);
    });
    configure_tmux_session(&config).await.unwrap_or_else(|e| {
        error!("failed to configure slopd tmux session: {e}");
        std::process::exit(1);
    });

    let socket_path = config.control_socket_path();
    let socket_dir = socket_path.parent().unwrap();

    tokio::fs::create_dir_all(&socket_dir).await.unwrap();

    let lock_path = socket_path.with_extension("lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        // Advisory lock file: flock'd, never written, so never truncated.
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .unwrap_or_else(|e| panic!("failed to open lock file {}: {}", lock_path.display(), e));
    let lock_result = unsafe {
        libc::flock(
            std::os::unix::io::AsRawFd::as_raw_fd(&lock_file),
            libc::LOCK_EX | libc::LOCK_NB,
        )
    };
    if lock_result != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EWOULDBLOCK) {
            error!(
                "slopd is already running (lock file held: {})",
                lock_path.display()
            );
            std::process::exit(1);
        }
        panic!("flock failed: {}", err);
    }

    let start_time = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let managed_panes = ManagedPanes::new();
    let leases: LeaseRegistry = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let pane_registered: PaneRegistered = Arc::new(tokio::sync::Notify::new());
    // Tracks the most recent tmux lifecycle hooks so a vanished pane can be
    // attributed to an external kill vs a closed window (see [`HookLog`]).
    let hook_log: HookLog = Arc::new(std::sync::Mutex::new(RecentHooks::default()));

    let (event_tx, _) = tokio::sync::broadcast::channel::<libslop::Record>(256);
    let event_tx: EventTx = Arc::new(event_tx);

    // Serializes tmux session-mutating operations (new-window, restore spawns).
    let session_lock: SessionLock = Arc::new(Mutex::new(()));

    // Backup/restore configuration, resolved once from the initial config. The
    // lifecycle journal is namespaced by the configured tmux socket + session,
    // then split by tmux server boot id + session id.
    let auto_backup = config.backup.auto_backup;
    let auto_restore = config.backup.auto_restore;
    let recovery = Arc::new(Recovery::default());
    let generation = tmux_generation(&config).await.unwrap_or_else(|e| {
        error!("failed to identify tmux session generation: {e}");
        std::process::exit(1);
    });
    let generation_started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let lifecycle: LifecycleJournal = Arc::new(
        journal::LifecycleJournal::open(&config, generation, generation_started_at).unwrap_or_else(
            |e| {
                error!("failed to open lifecycle journal: {e}");
                std::process::exit(1);
            },
        ),
    );
    info!("lifecycle journal: {}", lifecycle.root().display());
    let panes = PaneMap {
        active_turns: continuation::ActiveTurns::open(
            &lifecycle,
            config.backup.auto_continue_on_restore,
        ),
        ..PaneMap::new()
    };
    let grave_max_age_secs = config.lifecycle.grave_max_age_secs;
    let grave_max_entries =
        (config.lifecycle.grave_max_entries != 0).then_some(config.lifecycle.grave_max_entries);
    let lifecycle_retention_enabled = grave_max_age_secs.is_some() || grave_max_entries.is_some();
    if lifecycle_retention_enabled {
        match lifecycle.compact(grave_max_age_secs, grave_max_entries) {
            Ok(removed) if removed > 0 => {
                info!(removed, "compacted expired lifecycle grave records")
            }
            Ok(_) => {}
            Err(error) => warn!("lifecycle journal compaction failed: {error}"),
        }
    }

    // Recover managed pane IDs from the tmux session so panes that existed
    // before a slopd restart are still recognized. This must happen before
    // binding the socket so that clients cannot create panes in the slopd
    // session while the scan is in progress.
    let recovered_hook_paths = load_managed_panes(&config, &managed_panes, &event_tx, &panes).await;

    // Re-inject hooks if there are recovered panes — the previous slopd instance
    // removed them on exit, but the Claude sessions are still running in tmux.
    // Each recovered pane reports its account, so we re-inject only the dirs that
    // are actually in use rather than every configured account.
    for (hook_path, backend) in &recovered_hook_paths {
        if let Err(e) =
            libslop::inject_backend_hooks_into_file(hook_path, &config.hook_slopctl(), *backend)
        {
            warn!(
                "failed to re-inject hooks into {}: {}",
                hook_path.display(),
                e
            );
        }
    }

    // One-time migration from the old global manifest. Only the default tmux
    // target may adopt it, preventing a secondary instance from consuming the
    // main instance's old restore state.
    let default_target =
        config.tmux.socket.is_none() && config.tmux.session() == libslop::SLOPD_TMUX_SESSION;
    if !session_existed && default_target {
        let manifest_path = libslop::panes_manifest_path();
        let legacy = read_pane_manifest(&manifest_path).await;
        if !legacy.is_empty() {
            let legacy_started = std::fs::metadata(&manifest_path)
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_millis() as u64)
                .unwrap_or_else(|| start_time.saturating_sub(1).saturating_mul(1000));
            match lifecycle.import_legacy(legacy, legacy_started) {
                Ok(true) => info!(
                    "backup: imported legacy manifest {} into the lifecycle journal",
                    manifest_path.display()
                ),
                Ok(false) => {}
                Err(e) => warn!("backup: failed to import legacy manifest: {e}"),
            }
        }
    }

    // Queue early SessionStart hooks while we register the resumed panes.
    let _ = tokio::fs::remove_file(&socket_path).await;
    let listener = UnixListener::bind(&socket_path).unwrap();

    // A checkpoint in an older, unresolved generation is the restore point.
    // The journal carries its resolution, so pending state survives daemon
    // restarts without a shared `<manifest>.pending` marker.
    let restore_source = lifecycle.pending_restore().unwrap_or_else(|e| {
        error!("backup: failed to read lifecycle restore point: {e}");
        None
    });
    if let Some(active) = &panes.active_turns {
        active.retain_recoverable(&panes, restore_source.as_ref().map(|(source, _)| source));
    }
    if let Some((source, restore_panes_info)) = restore_source {
        let count = restore_panes_info.len();
        let missing_executables = missing_restore_executables(&config, &restore_panes_info);
        if count > 0 && (!auto_restore || !missing_executables.is_empty()) {
            if auto_restore && !missing_executables.is_empty() {
                error!(
                    "backup: cannot auto-restore {} pane(s) — required executable(s) {} not found on slopd's PATH. \
                     Recovery checkpoint preserved — fix PATH, then run `slopctl restore`.",
                    count,
                    missing_executables.join(", "),
                );
            }
            *recovery.pending.lock().unwrap() = Some(PendingRestoreState {
                source,
                parents: session_parents(&restore_panes_info),
                panes: restore_panes_info,
            });
            info!(
                "backup: {} pane(s) from a previous tmux generation can be restored — run `slopctl restore`",
                count
            );
        } else if count > 0 {
            info!(
                "backup: fresh tmux generation; restoring {} pane(s) from {}",
                count,
                source.display()
            );
            let guard = recovery.operation.clone().lock_owned().await;
            let batch = restore_panes(
                &config,
                &managed_panes,
                &panes,
                &event_tx,
                &pane_registered,
                &session_lock,
                &lifecycle,
                Some(&source),
                restore_panes_info,
                None,
                &[],
            )
            .await;
            // The listener must serve hooks before hook-driven panes can
            // confirm startup. Keep the old checkpoint until that happens.
            let recovery = recovery.clone();
            let config = config.clone();
            let managed = managed_panes.clone();
            let panes = panes.clone();
            let lifecycle = lifecycle.clone();
            tokio::spawn(async move {
                let _guard = guard;
                let result = batch.confirm(&config, &managed, &panes).await;
                panes.continue_restored(&config, &source, &result.targets);
                if let Err(message) = recovery
                    .finish(
                        &config,
                        &managed,
                        &lifecycle,
                        source,
                        result,
                        "auto_restore",
                    )
                    .await
                {
                    warn!("backup: {message}");
                }
            });
        }
    }
    info!("listening on {}", socket_path.display());

    let providers = ProviderManager::new((*event_tx).clone());
    providers.reconcile_config(&config).await;

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to install SIGTERM handler");
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
        .expect("failed to install SIGINT handler");
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .expect("failed to install SIGHUP handler");

    // Background task: periodically reconcile managed_panes against live tmux
    // panes to detect panes that exited without going through slopctl kill.
    // This catches cases that tmux session-scope hooks cannot (e.g. process
    // exit, which only fires pane-scope hooks).
    let reconcile_config_rx = config_rx.clone();
    let reconcile_panes_map = panes.clone();
    let reconcile_managed = managed_panes.clone();
    let reconcile_tx = event_tx.clone();
    let reconcile_hook_log = hook_log.clone();
    let reconcile_lifecycle = lifecycle.clone();
    // The background reconcile is a backstop for deaths the tmux hooks miss.
    // Tests that assert the hook-driven path (e.g. tmux-hook cause correlation)
    // lengthen this so only the hook path fires; production is always 2s.
    let reconcile_interval_ms: u64 = 2000;
    #[cfg(feature = "testing")]
    let reconcile_interval_ms = std::env::var("SLOPD_TEST_RECONCILE_INTERVAL_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(reconcile_interval_ms);
    tokio::spawn(async move {
        let mut interval =
            tokio::time::interval(std::time::Duration::from_millis(reconcile_interval_ms));
        loop {
            interval.tick().await;
            // Snapshot the current config for this reconcile pass.
            let config_snapshot = reconcile_config_rx.borrow().clone();
            reconcile_panes(
                &config_snapshot,
                &reconcile_panes_map,
                &reconcile_managed,
                &reconcile_tx,
                &reconcile_hook_log,
                &reconcile_lifecycle,
            )
            .await;
            expire_external_owner_leases(
                &config_snapshot,
                &reconcile_panes_map,
                &reconcile_managed,
                &reconcile_tx,
                &reconcile_lifecycle,
            )
            .await;
        }
    });

    // Periodic auto-backup. Driven from the main select loop (not a spawned task)
    // so it cannot race the shutdown checkpoint.
    let backup_period = {
        let default = std::time::Duration::from_secs(config.backup.interval_secs.max(1));
        #[cfg(feature = "testing")]
        {
            std::env::var("SLOPD_TEST_BACKUP_INTERVAL_MS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .filter(|&ms| ms > 0)
                .map(std::time::Duration::from_millis)
                .unwrap_or(default)
        }
        #[cfg(not(feature = "testing"))]
        {
            default
        }
    };
    let mut backup_interval = tokio::time::interval(backup_period);
    let mut lifecycle_compact_interval = tokio::time::interval(std::time::Duration::from_secs(
        config.lifecycle.compact_interval_secs.max(1),
    ));

    loop {
        tokio::select! {
            _ = backup_interval.tick(), if auto_backup => {
                // Skip while a restore is pending so automatic activity cannot
                // resolve or supersede the user's older recovery choice.
                if let Ok(_guard) = recovery.operation.try_lock()
                    && recovery.pending.lock().unwrap().is_none()
                {
                    let config_snapshot = config_rx.borrow().clone();
                    if let Err(e) = backup_panes(&config_snapshot, &managed_panes, &lifecycle, &[]).await {
                        warn!("backup: periodic checkpoint failed: {e}");
                    }
                }
            }
            _ = lifecycle_compact_interval.tick(), if lifecycle_retention_enabled => {
                match lifecycle.compact(grave_max_age_secs, grave_max_entries) {
                    Ok(removed) if removed > 0 => {
                        info!(removed, "compacted expired lifecycle grave records")
                    }
                    Ok(_) => {}
                    Err(error) => warn!("lifecycle journal compaction failed: {error}"),
                }
            }
            result = listener.accept() => {
                let (stream, _addr) = result.unwrap();
                debug!("accepted connection");
                let config_snapshot = config_rx.borrow().clone();
                tokio::spawn(handle_connection(stream, start_time, config_snapshot, panes.clone(), managed_panes.clone(), event_tx.clone(), pane_registered.clone(), session_lock.clone(), config_generation.clone(), recovery.clone(), hook_log.clone(), lifecycle.clone(), leases.clone(), providers.clone()));
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM, shutting down");
                break;
            }
            _ = sigint.recv() => {
                info!("received SIGINT, shutting down");
                break;
            }
            _ = sighup.recv() => {
                let path = config_path.clone();
                match libslop::SlopdConfig::try_load_from(&path) {
                    Ok(mut new_config) => {
                        if cli_socket_override.is_none()
                            && new_config.configured_control_socket()
                                != configured_socket_at_startup
                        {
                            warn!(
                                "SIGHUP: [control].socket changes require a restart; continuing to use {}",
                                startup_socket_override
                                    .as_ref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| libslop::socket_path().display().to_string())
                            );
                        }
                        apply_overrides(&mut new_config);
                        let new_config = Arc::new(new_config);
                        providers.reconcile_config(&new_config).await;
                        let _ = config_tx.send(new_config);
                        let new_gen = config_generation.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        info!("reloaded config from {} (generation {})", path.display(), new_gen);
                    }
                    Err(e) => {
                        warn!("SIGHUP: failed to reload config from {} (keeping previous config): {}", path.display(), e);
                    }
                }
            }
        }
    }

    drop(listener);
    let _ = tokio::fs::remove_file(&socket_path).await;

    providers.shutdown().await;

    // Final auto-backup on clean shutdown, so the checkpoint reflects the very
    // latest pane set rather than being up to interval_secs stale. Runs only
    // after the select loop has exited, so it never races the periodic backup.
    // Skipped while a restore is pending, so an unresolved restore point survives
    // another shutdown (e.g. a second reboot before the user restored).
    if auto_backup
        && let Ok(_guard) = recovery.operation.try_lock()
        && recovery.pending.lock().unwrap().is_none()
    {
        let config_snapshot = config_rx.borrow().clone();
        if let Err(e) = backup_panes(&config_snapshot, &managed_panes, &lifecycle, &[]).await {
            warn!("backup: shutdown checkpoint failed: {e}");
        }
    }

    // Use the latest config for the shutdown hook cleanup. If a config dir
    // changed at reload time hooks may linger in the previous path — that's a
    // documented limitation of mid-run config reloads.
    let shutdown_config = config_rx.borrow().clone();
    for (hook_path, backend) in shutdown_config.all_hook_paths() {
        if let Err(e) = libslop::remove_backend_hooks_from_file(&hook_path, backend) {
            warn!(
                "failed to remove hooks from {} on shutdown: {}",
                hook_path.display(),
                e
            );
        } else {
            info!("removed slopctl hooks from {}", hook_path.display());
        }
    }
}

async fn write_response(
    writer: &Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    id: u64,
    body: libslop::ResponseBody,
) -> std::io::Result<()> {
    let response = libslop::Response { id, body };
    let mut json = serde_json::to_string(&response).unwrap();
    trace!("sending: {}", json);
    json.push('\n');
    writer.lock().await.write_all(json.as_bytes()).await
}

/// Deduplication state for SubscribeTranscript: skip transcript records for the
/// given pane whose byte offset is below the file-end position at replay time.
struct Dedup {
    pane_id: String,
    file_end_offset: u64,
}

/// Stream broadcast records to a subscriber, applying filters and optional dedup.
async fn stream_events(
    rx: &mut tokio::sync::broadcast::Receiver<libslop::Record>,
    writer: &Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    id: u64,
    filters: &[libslop::EventFilter],
    dedup: Option<&Dedup>,
) -> std::io::Result<()> {
    loop {
        match rx.recv().await {
            Ok(record) => {
                // Skip transcript records that were already replayed from disk.
                if let Some(dedup) = dedup
                    && record.source == "transcript"
                    && record.pane_id.as_deref() == Some(&dedup.pane_id)
                    && record.cursor.is_some_and(|o| o < dedup.file_end_offset)
                {
                    continue;
                }
                if filters_match(filters, &record) {
                    write_response(writer, id, libslop::ResponseBody::Record(record)).await?;
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                warn!("subscriber lagged, dropped {} events", n);
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                return Ok(());
            }
        }
    }
}

/// Owned version of stream_events for spawning as a task.
/// Takes owned filters and dedup so it can be 'static.
/// Respects the cancellation token for clean shutdown.
async fn stream_events_owned(
    mut rx: tokio::sync::broadcast::Receiver<libslop::Record>,
    writer: Arc<Mutex<tokio::net::unix::OwnedWriteHalf>>,
    id: u64,
    filters: Vec<libslop::EventFilter>,
    dedup: Option<Dedup>,
    cancel: tokio_util::sync::CancellationToken,
) {
    tokio::select! {
        _ = cancel.cancelled() => {}
        result = stream_events(&mut rx, &writer, id, &filters, dedup.as_ref()) => {
            let _ = result;
        }
    }
}

#[allow(clippy::too_many_arguments)] // wiring fn threading shared daemon state
async fn handle_connection(
    stream: tokio::net::UnixStream,
    start_time: u64,
    config: Arc<libslop::SlopdConfig>,
    panes: PaneMap,
    managed_panes: ManagedPanes,
    event_tx: EventTx,
    pane_registered: PaneRegistered,
    session_lock: SessionLock,
    config_generation: Arc<std::sync::atomic::AtomicU64>,
    recovery: Arc<Recovery>,
    hook_log: HookLog,
    lifecycle: LifecycleJournal,
    leases: LeaseRegistry,
    providers: Arc<ProviderManager>,
) {
    let (reader, writer) = stream.into_split();
    let writer = Arc::new(Mutex::new(writer));
    let mut lines = BufReader::new(reader).lines();
    // Track active subscriptions so they can be cancelled via Unsubscribe
    // and so that they are reaped when the connection closes (otherwise the
    // background `stream_events_owned` task leaks until an event causes its
    // next write to fail).
    //
    // Held inside a cancel-on-drop guard so any subscriptions still alive when
    // `handle_connection` returns (clean EOF, broken pipe, parse error, slopctl
    // crash, etc.) get their background tasks cancelled.
    struct SubscriptionGuard {
        subscriptions: std::collections::HashMap<u64, tokio_util::sync::CancellationToken>,
    }
    impl Drop for SubscriptionGuard {
        fn drop(&mut self) {
            for (_, cancel) in self.subscriptions.drain() {
                cancel.cancel();
            }
        }
    }
    let mut guard = SubscriptionGuard {
        subscriptions: std::collections::HashMap::new(),
    };
    let subscriptions = &mut guard.subscriptions;
    let mut pending_sends: std::collections::HashMap<String, tokio::task::JoinHandle<()>> =
        std::collections::HashMap::new();

    while let Ok(Some(line)) = lines.next_line().await {
        trace!("received: {}", line);
        let req = match serde_json::from_str::<libslop::Request>(&line) {
            Ok(req) => req,
            Err(e) => {
                warn!("failed to parse request: {}", e);
                let _ = write_response(
                    &writer,
                    0,
                    libslop::ResponseBody::Error {
                        message: e.to_string(),
                    },
                )
                .await;
                continue;
            }
        };

        match req.body {
            libslop::RequestBody::Subscribe { filters } => {
                let rx = event_tx.subscribe();
                if write_response(&writer, req.id, libslop::ResponseBody::Subscribed)
                    .await
                    .is_err()
                {
                    return;
                }
                // Spawn event streaming as a background task so the read
                // loop can continue processing further requests.
                let cancel = tokio_util::sync::CancellationToken::new();
                subscriptions.insert(req.id, cancel.clone());
                tokio::spawn(stream_events_owned(
                    rx,
                    Arc::clone(&writer),
                    req.id,
                    filters,
                    None,
                    cancel,
                ));
            }

            libslop::RequestBody::SubscribeTranscript { pane_id, last_n } => {
                // Step 1: Subscribe to broadcast FIRST to avoid gaps.
                let rx = event_tx.subscribe();

                let (replay_records, file_end_offset) =
                    if let Some((provider, ext_id)) = libslop::parse_provider_pane_id(&pane_id) {
                        let records = match providers
                            .read_transcript(provider, ext_id, None, last_n)
                            .await
                        {
                            Ok(records) => records,
                            Err(err) => {
                                warn!("failed to read provider transcript for replay: {}", err);
                                Vec::new()
                            }
                        };
                        let max_cursor = records.iter().filter_map(|r| r.cursor).max().unwrap_or(0);
                        (records, max_cursor)
                    } else {
                        // Step 2: Read last N records from the transcript file on disk.
                        let pane_state = panes.get(&pane_id);
                        let transcript_path = pane_state
                            .as_ref()
                            .and_then(|state| state.transcript_path.lock().unwrap().clone());
                        let backend = pane_state
                            .map(|state| state.runtime().backend())
                            .unwrap_or(libslop::Backend::Claude);

                        let (raw_records, file_len) = match transcript_path {
                            Some(ref path) => {
                                let path = std::path::PathBuf::from(path);
                                match read_transcript_tail(&path, last_n, backend).await {
                                    Ok((records, file_len)) => (records, file_len),
                                    Err(e) => {
                                        warn!("failed to read transcript for replay: {}", e);
                                        (vec![], 0)
                                    }
                                }
                            }
                            None => (vec![], 0),
                        };
                        let records = raw_records
                            .into_iter()
                            .map(|(cursor, event_type, payload)| libslop::Record {
                                cursor: Some(cursor),
                                source: "transcript".to_string(),
                                event_type,
                                pane_id: Some(pane_id.clone()),
                                payload,
                            })
                            .collect();
                        (records, file_len)
                    };

                // Step 3: Send Subscribed confirmation.
                if write_response(&writer, req.id, libslop::ResponseBody::Subscribed)
                    .await
                    .is_err()
                {
                    return;
                }

                // Step 4: Send replayed records.
                for record in replay_records {
                    if write_response(&writer, req.id, libslop::ResponseBody::Record(record))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }

                // Step 5: Send ReplayEnd as a Record.
                let replay_end = libslop::Record {
                    cursor: None,
                    source: "slopd".to_string(),
                    event_type: "ReplayEnd".to_string(),
                    pane_id: Some(pane_id.clone()),
                    payload: serde_json::Value::Null,
                };
                if write_response(&writer, req.id, libslop::ResponseBody::Record(replay_end))
                    .await
                    .is_err()
                {
                    return;
                }

                // Step 6: Spawn live event streaming as a background task,
                // skipping transcript records already replayed.
                let transcript_filter = vec![libslop::EventFilter {
                    source: Some("transcript".to_string()),
                    pane_id: Some(pane_id.clone()),
                    ..Default::default()
                }];
                let dedup = Some(Dedup {
                    pane_id,
                    file_end_offset,
                });
                let cancel = tokio_util::sync::CancellationToken::new();
                subscriptions.insert(req.id, cancel.clone());
                tokio::spawn(stream_events_owned(
                    rx,
                    Arc::clone(&writer),
                    req.id,
                    transcript_filter,
                    dedup,
                    cancel,
                ));
            }

            libslop::RequestBody::Unsubscribe { subscription_id } => {
                if let Some(cancel) = subscriptions.remove(&subscription_id) {
                    cancel.cancel();
                    let _ = write_response(
                        &writer,
                        req.id,
                        libslop::ResponseBody::Unsubscribed { subscription_id },
                    )
                    .await;
                } else {
                    let _ = write_response(
                        &writer,
                        req.id,
                        libslop::ResponseBody::Error {
                            message: format!("no active subscription with id {}", subscription_id),
                        },
                    )
                    .await;
                }
            }

            body @ libslop::RequestBody::Send { .. } => {
                // Filtered broadcasts pipeline requests over one connection.
                // Let distinct panes submit concurrently, keeping same-pane order.
                let libslop::RequestBody::Send { ref pane_id, .. } = body else {
                    unreachable!();
                };
                let pane_id = pane_id.clone();
                if let Some(previous) = pending_sends.remove(&pane_id) {
                    let _ = previous.await;
                }
                pending_sends.retain(|_, task| !task.is_finished());
                let config = config.clone();
                let panes = panes.clone();
                let managed_panes = managed_panes.clone();
                let event_tx = event_tx.clone();
                let pane_registered = pane_registered.clone();
                let session_lock = session_lock.clone();
                let config_generation = config_generation.clone();
                let recovery = recovery.clone();
                let hook_log = hook_log.clone();
                let lifecycle = lifecycle.clone();
                let leases = leases.clone();
                let providers = providers.clone();
                let writer = writer.clone();
                pending_sends.insert(
                    pane_id,
                    tokio::spawn(async move {
                        let body = handle_request(
                            body,
                            start_time,
                            &config,
                            &panes,
                            &managed_panes,
                            &event_tx,
                            &pane_registered,
                            &session_lock,
                            &config_generation,
                            &recovery,
                            &hook_log,
                            &lifecycle,
                            &leases,
                            &providers,
                        )
                        .await;
                        let _ = write_response(&writer, req.id, body).await;
                    }),
                );
            }

            body => {
                let body = handle_request(
                    body,
                    start_time,
                    &config,
                    &panes,
                    &managed_panes,
                    &event_tx,
                    &pane_registered,
                    &session_lock,
                    &config_generation,
                    &recovery,
                    &hook_log,
                    &lifecycle,
                    &leases,
                    &providers,
                )
                .await;
                if write_response(&writer, req.id, body).await.is_err() {
                    break;
                }
            }
        }
    }
}

/// Parsed pane options from tmux `show-options -p` output.
struct ParsedPaneOptions {
    slopd_managed: bool,
    session_id: Option<String>,
    /// Full ancestor chain (immediate parent first). Stored as @slopd_ancestor_panes.
    ancestor_panes: Vec<String>,
    tags: Vec<String>,
    detailed_state: Option<libslop::PaneDetailedState>,
    created_at: Option<u64>,
    /// Account the pane was launched under (@slopd_account); None when unset.
    account: Option<String>,
    /// Path to the pane's Claude transcript (@slopd_transcript_path); None unset.
    transcript_path: Option<String>,
    /// Pane backend (@slopd_backend); None/unset = Claude (the default).
    backend: Option<libslop::Backend>,
    /// Missing or invalid metadata allows observation only.
    codex_resume_retries: u8,
    /// For opencode panes: the embedded server port (@slopd_opencode_port).
    opencode_port: Option<u16>,
    /// For opencode panes: the per-pane auth token (@slopd_opencode_token).
    opencode_token: Option<String>,
    /// For Grok panes: private leader socket used by the TUI and ACP sidecar.
    grok_leader_socket: Option<std::path::PathBuf>,
}

impl ParsedPaneOptions {
    fn resuming_codex(&self) -> Option<&str> {
        if self.backend == Some(libslop::Backend::Codex)
            && matches!(
                self.detailed_state,
                None | Some(libslop::PaneDetailedState::BootingUp)
            )
        {
            return self.session_id.as_deref().filter(|id| !id.is_empty());
        }
        None
    }

    /// Derive parent_pane_id from the first ancestor.
    fn parent_pane_id(&self) -> Option<String> {
        self.ancestor_panes.first().cloned()
    }
}

fn parse_pane_options(stdout: &str) -> ParsedPaneOptions {
    let mut slopd_managed = false;
    let mut session_id = None;
    let mut ancestor_panes = Vec::new();
    let mut tags = Vec::new();
    let mut detailed_state = None;
    let mut created_at = None;
    let mut account = None;
    let mut transcript_path = None;
    let mut backend = None;
    let mut codex_resume_retries = 0;
    let mut opencode_port = None;
    let mut opencode_token = None;
    let mut grok_leader_socket = None;
    for opt_line in stdout.lines() {
        let mut words = opt_line.splitn(2, ' ');
        let key = words.next().unwrap_or("").trim();
        let val = words.next().unwrap_or("").trim().trim_matches('"');
        if key == libslop::TmuxOption::SlopdManaged.as_str() {
            slopd_managed = val == "true";
        } else if key == libslop::TmuxOption::SlopdSessionId.as_str()
            || key == "@slopd_claude_session_id"
        {
            // The second clause is a migration fallback: panes created before the
            // rename still carry the old option name. Reading both lets daemon
            // recovery pick up existing panes after a deploy.
            session_id = Some(val.to_string());
        } else if key == libslop::TmuxOption::SlopdAncestorPanes.as_str() {
            ancestor_panes = val
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        } else if key == libslop::TmuxOption::SlopdDetailedState.as_str() {
            detailed_state = libslop::PaneDetailedState::from_str(val);
        } else if key == libslop::TmuxOption::SlopdCodexResumeRetries.as_str() {
            codex_resume_retries = val.parse().unwrap_or(0);
        } else if key == libslop::TmuxOption::SlopdCreatedAt.as_str() {
            created_at = val.parse::<u64>().ok();
        } else if key == libslop::TmuxOption::SlopdAccount.as_str() {
            account = if val.is_empty() {
                None
            } else {
                Some(val.to_string())
            };
        } else if key == libslop::TmuxOption::SlopdTranscriptPath.as_str() {
            transcript_path = if val.is_empty() {
                None
            } else {
                Some(val.to_string())
            };
        } else if key == libslop::TmuxOption::SlopdBackend.as_str() {
            backend = match val {
                "opencode" => Some(libslop::Backend::Opencode),
                "claude" => Some(libslop::Backend::Claude),
                "codex" => Some(libslop::Backend::Codex),
                "grok" => Some(libslop::Backend::Grok),
                "agy" => Some(libslop::Backend::Agy),
                _ => None,
            };
        } else if key == libslop::TmuxOption::SlopdOpencodePort.as_str() {
            opencode_port = val.parse::<u16>().ok();
        } else if key == libslop::TmuxOption::SlopdOpencodeToken.as_str() {
            opencode_token = if val.is_empty() {
                None
            } else {
                Some(val.to_string())
            };
        } else if key == libslop::TmuxOption::SlopdGrokLeaderSocket.as_str() {
            grok_leader_socket = if val.is_empty() {
                None
            } else {
                Some(std::path::PathBuf::from(val))
            };
        } else if let Some(tag) = key.strip_prefix(libslop::TAG_OPTION_PREFIX) {
            tags.push(tag.to_string());
        }
    }
    ParsedPaneOptions {
        slopd_managed,
        session_id,
        ancestor_panes,
        tags,
        detailed_state,
        created_at,
        account,
        transcript_path,
        backend,
        codex_resume_retries,
        opencode_port,
        opencode_token,
        grok_leader_socket,
    }
}

/// Encode an ancestor list as a comma-separated string for tmux storage.
fn encode_ancestors(ancestors: &[String]) -> String {
    ancestors.join(",")
}

/// Remove `dead_pane_id` from the ancestor chain of every managed pane that
/// references it.  Called from the Kill handler before the pane is destroyed,
/// and also usable for batch cleanup.
async fn reparent_children_of(
    config: &libslop::SlopdConfig,
    managed_panes: &ManagedPanes,
    dead_pane_id: &str,
) {
    for child_id in managed_panes.snapshot() {
        if child_id == dead_pane_id {
            continue;
        }
        // Read this pane's current ancestor chain.
        let Ok(out) = tmux(config)
            .args([
                "show-options",
                "-t",
                &child_id,
                "-p",
                "-v",
                libslop::TmuxOption::SlopdAncestorPanes.as_str(),
            ])
            .output()
            .await
        else {
            continue;
        };
        let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let ancestors: Vec<String> = raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !ancestors.contains(&dead_pane_id.to_string()) {
            continue;
        }
        // Remove the dead pane from the ancestor chain.
        let new_ancestors: Vec<String> = ancestors
            .into_iter()
            .filter(|a| a != dead_pane_id)
            .collect();
        if new_ancestors.is_empty() {
            let _ = tmux(config)
                .args([
                    "set-option",
                    "-t",
                    &child_id,
                    "-p",
                    "-u",
                    libslop::TmuxOption::SlopdAncestorPanes.as_str(),
                ])
                .output()
                .await;
        } else {
            let encoded = encode_ancestors(&new_ancestors);
            let _ = tmux_set_pane_option(
                config,
                &child_id,
                libslop::TmuxOption::SlopdAncestorPanes.as_str(),
                &encoded,
            )
            .await;
        }
    }
}

async fn list_panes(
    config: &libslop::SlopdConfig,
    managed_panes: &ManagedPanes,
    include_resuming: Option<&PaneMap>,
) -> Result<Vec<libslop::PaneInfo>, String> {
    // Iterate slopd's authoritative in-memory managed_panes set, not
    // `tmux list-panes`.  The two are not always equivalent:
    //   - A pane can have @slopd_managed=true set in tmux yet not be in
    //     managed_panes (stale option, manual `tmux new-window`, or a pane
    //     that was reconciled away while still alive in tmux).  Showing such
    //     a pane in `ps` confuses callers because Send/Interrupt/Tag all
    //     reject it.
    //   - managed_panes is what Send/Interrupt/Tag/Kill check, so iterating
    //     it makes `ps` consistent with the operations a caller can perform.
    // Per-pane metadata (activity, cwd, slopd options) still comes from tmux;
    // panes that have died in tmux but are still in managed_panes are skipped
    // here — the next reconcile tick will clean them up.

    struct RawPane {
        pane_id: String,
        last_active: u64,
        working_dir: Option<String>,
        title: Option<String>,
        opts: ParsedPaneOptions,
    }
    // Query every pane in one list command, then intersect it with the
    // authoritative managed set below. tmux 3.4 rewrites literal control
    // characters in command-line format arguments to underscores, so an
    // actual tab cannot be used as the separator. Use a printable sentinel
    // that keeps space-bearing paths and titles separable instead.
    const FIELD_SEPARATOR: &str = "__SLOPD_PANE_FIELD_6E0A5C__";
    // A resume watcher owns the session even between attempts. Snapshot
    // that ownership before querying tmux, so a daemon restarted over a dead
    // pane cannot launch a duplicate or detach its children mid-retry.
    let ids = managed_panes.snapshot();
    let resuming: std::collections::HashSet<_> = ids
        .iter()
        .filter(|id| include_resuming.is_some_and(|panes| panes.resuming_codex(id)))
        .cloned()
        .collect();
    let metadata_format = format!(
        "#{{pane_id}}{FIELD_SEPARATOR}#{{pane_dead}}{FIELD_SEPARATOR}#{{window_activity}}{FIELD_SEPARATOR}#{{pane_current_path}}{FIELD_SEPARATOR}#{{pane_title}}"
    );
    let metadata_out = tmux(config)
        .args(["list-panes", "-a", "-F", &metadata_format])
        .output()
        .await;
    let mut metadata = std::collections::HashMap::new();
    if let Ok(out) = metadata_out
        && out.status.success()
    {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let mut parts = line.splitn(5, FIELD_SEPARATOR);
            let Some(pane_id) = parts.next().filter(|pane_id| !pane_id.is_empty()) else {
                continue;
            };
            if parts.next() != Some("0") && !resuming.contains(pane_id) {
                continue;
            }
            let activity = parts.next().unwrap_or("0").trim().parse().unwrap_or(0);
            let working_dir = parts
                .next()
                .map(|path| path.trim().to_string())
                .filter(|path| !path.is_empty());
            let title = parts.next().and_then(libslop::normalize_pane_title);
            metadata.insert(pane_id.to_string(), (activity, working_dir, title));
        }
    }

    let mut raw_panes = Vec::new();
    for pane_id in ids {
        let Some((last_active, working_dir, title)) = metadata.remove(&pane_id) else {
            continue;
        };

        let opts_out = tmux(config)
            .args(["show-options", "-t", &pane_id, "-p"])
            .output()
            .await;
        let opts = match opts_out {
            Ok(out) if out.status.success() => {
                parse_pane_options(&String::from_utf8_lossy(&out.stdout))
            }
            _ => continue,
        };

        raw_panes.push(RawPane {
            pane_id,
            last_active,
            working_dir,
            title,
            opts,
        });
    }

    // Build set of live managed pane IDs.
    let live_ids: std::collections::HashSet<String> =
        raw_panes.iter().map(|p| p.pane_id.clone()).collect();

    // Second pass: reparent any pane whose parent is dead by walking the ancestor chain.
    let mut panes = Vec::new();
    for mut raw in raw_panes {
        let parent_pane_id = raw.opts.parent_pane_id();
        let needs_reparent = parent_pane_id
            .as_ref()
            .is_some_and(|p| !live_ids.contains(p.as_str()));

        if needs_reparent {
            // Walk ancestors to find the first one that is still alive.
            let new_ancestors: Vec<String> = raw
                .opts
                .ancestor_panes
                .iter()
                .skip_while(|a| !live_ids.contains(a.as_str()))
                .cloned()
                .collect();
            raw.opts.ancestor_panes = new_ancestors;
            // Persist the updated ancestor chain to tmux so it survives slopd restarts.
            let encoded = encode_ancestors(&raw.opts.ancestor_panes);
            if raw.opts.ancestor_panes.is_empty() {
                let _ = tmux(config)
                    .args([
                        "set-option",
                        "-t",
                        &raw.pane_id,
                        "-p",
                        "-u",
                        libslop::TmuxOption::SlopdAncestorPanes.as_str(),
                    ])
                    .output()
                    .await;
            } else {
                let _ = tmux_set_pane_option(
                    config,
                    &raw.pane_id,
                    libslop::TmuxOption::SlopdAncestorPanes.as_str(),
                    &encoded,
                )
                .await;
            }
        }

        let parent_pane_id = raw.opts.parent_pane_id();
        let detailed_state = raw
            .opts
            .detailed_state
            .unwrap_or(libslop::PaneDetailedState::BootingUp);
        let state = detailed_state.to_simple();
        let created_at = raw.opts.created_at.unwrap_or(raw.last_active);
        // A pane with no recorded account is on the default account (e.g. panes
        // from before this option existed, or the session's idle pane).
        let account = raw
            .opts
            .account
            .unwrap_or_else(|| libslop::DEFAULT_ACCOUNT.to_string());
        let backend = raw.opts.backend.unwrap_or(libslop::Backend::Claude);
        panes.push(libslop::PaneInfo {
            pane_id: raw.pane_id,
            created_at,
            // tmux may report window activity from just before we record the
            // pane's creation, so creation is the earliest known activity.
            last_active: raw.last_active.max(created_at),
            session_id: raw.opts.session_id,
            parent_pane_id,
            tags: raw.opts.tags,
            state,
            detailed_state,
            working_dir: raw.working_dir,
            transcript_path: raw.opts.transcript_path,
            account,
            backend,
            pane_title: raw.title,
            provider_attributes: None,
        });
    }
    // managed_panes is a DashSet, so its iteration order is hash-arbitrary and
    // varies between slopd instances. Sort by the pane's numeric tmux id (`%N`)
    // so `ps` (and `ps --json`) list panes in a stable, intuitive spawn order
    // instead of shuffling. Ids that don't parse sort last, by string, as a
    // deterministic fallback.
    panes.sort_by_key(|p| pane_id_sort_key(&p.pane_id));
    Ok(panes)
}

/// Sort key for a tmux pane id: `%N` → `(0, N, "")` so panes order by their
/// numeric id; anything unparseable → `(1, 0, id)` so it sorts last but stably.
fn pane_id_sort_key(pane_id: &str) -> (u8, u64, String) {
    match pane_id
        .strip_prefix('%')
        .and_then(|n| n.parse::<u64>().ok())
    {
        Some(n) => (0, n, String::new()),
        None => (1, 0, pane_id.to_string()),
    }
}

async fn refresh_lifecycle_generation(
    config: &libslop::SlopdConfig,
    lifecycle: &LifecycleJournal,
) -> Result<(), String> {
    let _refresh = lifecycle.lock_generation_refresh().await;
    let generation = tmux_generation(config).await?;
    let started_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    lifecycle.switch_generation(generation, started_at)
}

async fn refresh_or_recreate_lifecycle_generation(
    config: &libslop::SlopdConfig,
    session_lock: &SessionLock,
    lifecycle: &LifecycleJournal,
) -> Result<(), String> {
    if refresh_lifecycle_generation(config, lifecycle)
        .await
        .is_ok()
    {
        return Ok(());
    }
    recreate_slopd_session(config, session_lock).await;
    refresh_lifecycle_generation(config, lifecycle).await
}

/// Checkpoint the current restorable pane set in the lifecycle journal.
/// Pane bodies are appended only when they change, so an unchanged periodic
/// backup syncs the journal without growing it.
async fn backup_panes(
    config: &libslop::SlopdConfig,
    managed_panes: &ManagedPanes,
    lifecycle: &LifecycleJournal,
    required: &[RestoreTarget],
) -> Result<usize, String> {
    // Never checkpoint a dead process, even if a retry is in progress.
    let panes = list_panes(config, managed_panes, None)
        .await
        .map_err(|e| format!("failed to enumerate panes: {e}"))?;
    // Enumeration can race a pane exit or a failed tmux option read. Never
    // replace a recovery point with a snapshot missing a confirmed session.
    for target in required {
        if !panes
            .iter()
            .any(|p| p.pane_id == target.id && p.session_id == target.saved.session_id)
        {
            return Err(format!(
                "pane {} missing from the recovery checkpoint",
                target.id
            ));
        }
    }
    refresh_lifecycle_generation(config, lifecycle).await?;
    let count = lifecycle.checkpoint(panes)?;
    debug!(
        "backup: checkpointed {} pane(s) in {}",
        count,
        lifecycle.root().display()
    );
    Ok(count)
}

/// Read the backup manifest from disk, returning the panes recorded there.
/// A missing file yields an empty list (nothing to restore); a present-but-
/// unreadable or malformed file is logged and treated as empty.
async fn read_pane_manifest(manifest_path: &std::path::Path) -> Vec<libslop::PaneInfo> {
    let bytes = match tokio::fs::read(manifest_path).await {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => {
            warn!(
                "backup: failed to read manifest {}: {}",
                manifest_path.display(),
                e
            );
            return Vec::new();
        }
    };
    match serde_json::from_slice::<Vec<libslop::PaneInfo>>(&bytes) {
        Ok(panes) => panes,
        Err(e) => {
            warn!(
                "backup: manifest {} is malformed ({}); ignoring",
                manifest_path.display(),
                e
            );
            Vec::new()
        }
    }
}

/// Everything that differs between the two ways slopd launches a Claude pane
/// (`run` and restore). Everything they *share* — resolving the executable to
/// an absolute path and building the `tmux new-window` command — lives in
/// [`spawn_pane`], the single chokepoint both go through.
#[derive(Default)]
struct SpawnSpec {
    /// Disable MCP integrations for this account at every launch.
    disable_mcp: bool,
    /// `-c` working directory for the new pane (also the cwd a relative
    /// executable resolves against). `None` → tmux default.
    working_dir: Option<String>,
    /// Agent config dir for the resolved account, if any. Exported under the
    /// backend's env var (`CLAUDE_CONFIG_DIR` / `OPENCODE_CONFIG_DIR`).
    config_dir: Option<std::path::PathBuf>,
    /// Agent backend in effect (drives the config-dir env var; spawn dispatch
    /// by backend is added in a later phase — for now all panes spawn via the
    /// same tmux path, which is correct for Claude and a no-op stub for opencode
    /// until the OpencodeBackend lands).
    backend: libslop::Backend,
    /// Resolved executable to spawn (program + its own args), from
    /// `ResolvedAccount`. Trailing args below are appended after these.
    executable: libslop::Executable,
    /// Extra `-e KEY=VALUE` for the pane (run only; a PATH entry here also
    /// drives executable resolution). Empty for restore.
    extra_env: Vec<(String, String)>,
    /// Args appended after the executable's own args (run: the user's extra
    /// args; restore: `--resume <session_id>`).
    trailing_args: Vec<String>,
}

/// The single place slopd launches a Claude pane in its tmux session. Resolves
/// the configured executable to an ABSOLUTE path and spawns *that*, so the new
/// pane never depends on its own inherited PATH to find `claude`. That
/// dependency is exactly what made restore silently fail after a reboot
/// (systemd user services start with a minimal PATH that omits `~/.local/bin`,
/// so every restored pane's bare `claude` was not found and it died instantly).
/// Routing both `run` and restore through here means the resolution can't be
/// present on one spawn path and forgotten on the other.
///
/// Returns the new pane id, or an error string if the executable can't be
/// resolved (so the caller can surface it / preserve the checkpoint) or tmux
/// fails.
async fn spawn_pane(
    config: &Arc<libslop::SlopdConfig>,
    session_lock: &SessionLock,
    spec: &SpawnSpec,
) -> Result<String, String> {
    spawn_pane_with_env(config, session_lock, spec)
        .await
        .map(|(id, _)| id)
}

fn pane_environment(
    config: &libslop::SlopdConfig,
    backend: libslop::Backend,
    config_dir: Option<&std::path::Path>,
) -> Vec<String> {
    let mut env = vec![
        format!("XDG_RUNTIME_DIR={}", libslop::runtime_dir().display()),
        format!("SLOPCTL={}", config.run.slopctl),
    ];
    if let Some(dir) = config_dir {
        env.push(format!(
            "{}={}",
            backend.config_dir_env_var(),
            dir.display()
        ));
    }
    if backend == libslop::Backend::Agy {
        // A managed TUI starts its own root, even if tmux was launched by agy.
        env.push("ANTIGRAVITY_ROOT_CONVERSATION_ID=".to_string());
        env.push(format!(
            "SLOPD_AGY_SOCKET={}",
            config.control_socket_path().display()
        ));
    }
    // Forward the profile path to instrumented child binaries in tmux.
    if let Ok(profile_file) = std::env::var("LLVM_PROFILE_FILE") {
        env.push(format!("LLVM_PROFILE_FILE={profile_file}"));
    }
    env
}

/// tmux retains a dead pane's command and cwd, but drops its -e overrides.
async fn spawn_pane_with_env(
    config: &Arc<libslop::SlopdConfig>,
    session_lock: &SessionLock,
    spec: &SpawnSpec,
) -> Result<(String, Vec<String>), String> {
    let lookup_cwd = spec
        .working_dir
        .as_deref()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let resolved = resolve_spawn_program(&spec.executable, &spec.extra_env, &lookup_cwd)?;
    let mut launch_args = spec.executable.args().to_vec();
    launch_args.extend(spec.trailing_args.iter().cloned());
    let v2 = spec.backend == libslop::Backend::Opencode
        && opencode_v2::detect(
            &resolved,
            spec.executable.args(),
            &spec.extra_env,
            &lookup_cwd,
        )
        .await?;
    let mut policy_env = Vec::new();
    if spec.disable_mcp {
        let policy = mcp::disabled_launch(
            spec.backend,
            &resolved,
            &launch_args,
            &spec.extra_env,
            spec.config_dir.as_deref(),
            &lookup_cwd,
            v2,
        )
        .await?;
        launch_args = policy.args;
        policy_env = policy.env;
    }
    let v2_launch = if v2 {
        let args = spec
            .executable
            .args()
            .iter()
            .cloned()
            .chain(spec.trailing_args.iter().cloned())
            .collect::<Vec<_>>();
        Some((
            opencode_v2::launch_args(&args)?,
            DAEMON_EXECUTABLE
                .as_ref()
                .map_err(|e| e.to_string())?
                .clone(),
        ))
    } else {
        None
    };

    // Create a live shell first. `remain-on-exit` must be enabled before the
    // backend process starts: a backend that exits immediately can otherwise
    // disappear between `new-window` returning and `set-option`, losing both
    // its exit status and final screen.
    let output = tmux_session_output(config, session_lock, |c| {
        let mut cmd = tmux(c);
        let session = c.tmux.session();
        // `-d`: create the window in the background so spawning a pane doesn't
        // yank clients already watching the session to it.
        cmd.args([
            "new-window",
            "-d",
            "-t",
            &format!("{session}:"),
            "-P",
            "-F",
            "#{pane_id}",
        ]);
        if let Some(ref dir) = spec.working_dir {
            cmd.args(["-c", dir]);
        }
        cmd
    })
    .await;

    match output {
        Ok(out) if out.status.success() => {
            let pane_id = String::from_utf8_lossy(&out.stdout).trim().to_string();
            // Scope this to THIS pane only (`-p`) so it never leaks onto the
            // user's other windows on the shared default tmux server.
            match tmux_set_pane_option(config, &pane_id, "remain-on-exit", "on").await {
                Ok(status) if status.success() => {}
                Ok(status) => {
                    let _ = tmux(config)
                        .args(["kill-pane", "-t", &pane_id])
                        .status()
                        .await;
                    return Err(format!("tmux set-option remain-on-exit exited {}", status));
                }
                Err(e) => {
                    let _ = tmux(config)
                        .args(["kill-pane", "-t", &pane_id])
                        .status()
                        .await;
                    return Err(format!("tmux set-option remain-on-exit failed: {}", e));
                }
            }

            // Replace the placeholder only after crash retention is active.
            // Re-pass the cwd and environment because respawn-pane starts a new
            // process rather than inheriting the placeholder shell's process
            // environment.
            let mut cmd = tmux(config);
            cmd.args(["respawn-pane", "-k", "-t", &pane_id]);
            if let Some(ref dir) = spec.working_dir {
                cmd.args(["-c", dir]);
            }
            let mut env = pane_environment(config, spec.backend, spec.config_dir.as_deref());
            for (key, value) in spec.extra_env.iter().chain(&policy_env) {
                env.push(format!("{key}={value}"));
            }
            for value in &env {
                cmd.args(["-e", value]);
            }
            // Spawn the resolved absolute path, not the bare program name, so
            // the launch never depends on the pane's own PATH.
            if let Some(((port, session, args, create_session), launcher)) = &v2_launch {
                let token = uuid::Uuid::new_v4().to_string();
                for (key, value) in [
                    (libslop::TmuxOption::SlopdOpencodeVersion, "2".to_string()),
                    (
                        libslop::TmuxOption::SlopdOpencodeInput,
                        "pending".to_string(),
                    ),
                    (libslop::TmuxOption::SlopdOpencodeToken, token.clone()),
                    (libslop::TmuxOption::SlopdSessionId, session.clone()),
                ] {
                    let status = tmux_set_pane_option(config, &pane_id, key.as_str(), &value).await;
                    if !status.is_ok_and(|status| status.success()) {
                        let _ = tmux(config)
                            .args(["kill-pane", "-t", &pane_id])
                            .status()
                            .await;
                        return Err("failed to persist OpenCode 2 launch metadata".into());
                    }
                }
                cmd.args(["-e", &format!("SLOPD_OPENCODE_TOKEN={token}")])
                    .arg(launcher)
                    .args([
                        "opencode-run",
                        "--port",
                        &port.to_string(),
                        "--session",
                        session,
                    ]);
                for arg in spec.executable.args() {
                    cmd.arg(format!("--server-arg={arg}"));
                }
                if *create_session {
                    cmd.arg("--create-session");
                }
                cmd.arg("--").arg(&resolved).args(args);
            } else {
                cmd.arg(&resolved).args(&launch_args);
            }

            match cmd.output().await {
                Ok(out) if out.status.success() => Ok((pane_id, env)),
                Ok(out) => {
                    let _ = tmux(config)
                        .args(["kill-pane", "-t", &pane_id])
                        .status()
                        .await;
                    Err(format!(
                        "tmux respawn-pane exited {}: {}",
                        out.status,
                        String::from_utf8_lossy(&out.stderr).trim()
                    ))
                }
                Err(e) => {
                    let _ = tmux(config)
                        .args(["kill-pane", "-t", &pane_id])
                        .status()
                        .await;
                    Err(format!("tmux respawn-pane failed: {}", e))
                }
            }
        }
        Ok(out) => Err(format!(
            "tmux new-window exited {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(e) => Err(format!("tmux new-window failed: {}", e)),
    }
}

/// Resolve a backend executable against the exact PATH and cwd its pane (or a
/// companion process such as Grok's ACP sidecar) receives.
fn resolve_spawn_program(
    executable: &libslop::Executable,
    extra_env: &[(String, String)],
    cwd: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    let lookup_path = extra_env
        .iter()
        .rev()
        .find(|(key, _)| key == "PATH")
        .map(|(_, value)| std::ffi::OsString::from(value))
        .or_else(|| std::env::var_os("PATH"))
        .unwrap_or_default();
    let program = executable.program();
    libslop::resolve_executable(program, &lookup_path, cwd).ok_or_else(|| {
        format!(
            "configured executable {:?} not found — check `[run] executable` / account `executable` (or --executable) and slopd's PATH \
             (systemd user services start with a minimal PATH that omits ~/.local/bin)",
            program
        )
    })
}

fn resolve_restore_account(
    config: &libslop::SlopdConfig,
    account: &str,
    backend: libslop::Backend,
) -> libslop::ResolvedAccount {
    let mut resolved = config
        .resolve_account(Some(account))
        .or_else(|_| config.resolve_account(Some(libslop::DEFAULT_ACCOUNT)))
        .expect("the reserved default account always resolves");
    if resolved.backend != backend {
        resolved.backend = backend;
        resolved.executable =
            match libslop::Backend::infer_from_program(resolved.executable.program()) {
                Some(inferred) if inferred == backend => resolved.executable.clone(),
                Some(_) => libslop::Executable::String(backend.canonical_executable().to_string()),
                None => resolved.executable.clone(),
            };
        if backend == libslop::Backend::Agy {
            resolved.config_dir = None;
        }
    }
    resolved
}

/// Executables needed by a recovery checkpoint that cannot currently be
/// resolved. This pre-flight keeps the whole checkpoint pending instead of
/// spawning panes that are guaranteed to die. `spawn_pane` resolves again at
/// launch time; this only decides whether startup auto-restore is safe.
fn missing_restore_executables(
    config: &libslop::SlopdConfig,
    panes: &[libslop::PaneInfo],
) -> Vec<String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let default_cwd = std::env::current_dir().unwrap_or_default();
    let mut missing = std::collections::BTreeSet::new();
    for pane in panes {
        let resolved = resolve_restore_account(config, &pane.account, pane.backend);
        let cwd = pane
            .transcript_path
            .as_deref()
            .and_then(transcript_launch_cwd)
            .or_else(|| pane.working_dir.clone())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| default_cwd.clone());
        let program = resolved.executable.program();
        if !libslop::executable_exists(program, &path, &cwd) {
            missing.insert(program.to_string());
        }
    }
    missing.into_iter().collect()
}

/// The launch cwd recorded in an agent transcript. Claude stores it at top
/// level, Codex in the `session_meta` payload, and Grok in its native session
/// update envelope.
fn transcript_launch_cwd(transcript_path: &str) -> Option<String> {
    use std::io::BufRead;
    let file = std::fs::File::open(transcript_path).ok()?;
    // The cwd appears in the earliest records; scan a bounded prefix so a huge
    // transcript is never read end-to-end.
    for line in std::io::BufReader::new(file).lines().take(50) {
        let Ok(line) = line else { break };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        if let Some(cwd) = value
            .get("cwd")
            .or_else(|| value.pointer("/payload/cwd"))
            .or_else(|| value.pointer("/params/update/cwd"))
            .and_then(|c| c.as_str())
            && !cwd.is_empty()
        {
            return Some(cwd.to_string());
        }
    }
    None
}

/// Return the main-thread transcript advertised by a hook.
///
/// Codex's `SubagentStart.transcript_path` is the child agent's rollout (unlike
/// `SubagentStop`, which provides the child separately as
/// `agent_transcript_path` and keeps `transcript_path` on the main thread).
/// Switching the pane tailer to that child file corrupts main-thread state and
/// can make backup persist the wrong session path.
fn hook_transcript_path<'a>(
    backend: libslop::Backend,
    event: &str,
    payload: &'a serde_json::Value,
) -> Option<&'a str> {
    if backend == libslop::Backend::Codex && event == "SubagentStart" {
        return None;
    }
    payload
        .get("transcript_path")
        .and_then(|value| value.as_str())
}

/// Codex and Antigravity (`agy`) helpers/subagents inherit `TMUX_PANE`.
///
/// - Codex maintenance sessions use a different session id, while subagents use
///   the root session id and their own agent id. SubagentStart/Stop are parent
///   notifications whose agent id names the child; other child hooks must not
///   affect the parent's transcript or lifecycle.
/// - agy subagents create a child conversation (`parentConversationId` set,
///   `rootConversationId != conversationId`, and registered under the parent's
///   `.system_generated/subagents/`) and emit the same lifecycle hooks
///   (`SessionStart`, `PreInvocation`, `PreToolUse`, `PostInvocation`, `Stop`).
///   Child hooks must never bind the pane, overwrite `@slopd_session_id` /
///   `@slopd_transcript_path`, or drive parent turn state.
///
/// A top-level agy process can also repair its own binding after a child
/// took it over on an older daemon.
fn accepts_session_hook(
    backend: libslop::Backend,
    bound_session_id: Option<&str>,
    event: &str,
    payload: &serde_json::Value,
    state: &PaneState,
) -> bool {
    // OpenCode's API owns its session identity and lifecycle. CLI hooks from
    // inherited or colliding pane IDs must not overwrite its recovery state.
    if !backend.uses_injected_hooks() {
        return false;
    }
    if backend == libslop::Backend::Agy {
        let busy = state.detailed_state.lock().unwrap().to_simple() == libslop::PaneState::Busy;
        let pending = match state.runtime() {
            PaneRuntime::Agy(agy) => agy.session.lock().unwrap().pending_prompt(),
            _ => None,
        };
        return agy::accepts_hook(
            bound_session_id,
            event,
            payload,
            busy,
            pending.as_ref().map(|p| p.as_str()),
        );
    }
    if backend != libslop::Backend::Codex {
        return true;
    }
    let hook_session_id = payload.get("session_id").and_then(|value| value.as_str());
    if !matches!(event, "SubagentStart" | "SubagentStop")
        && let Some(agent_id) = payload.get("agent_id").and_then(|value| value.as_str())
        && hook_session_id
            .or(bound_session_id)
            .is_some_and(|root| agent_id != root)
    {
        return false;
    }
    let Some(bound_session_id) = bound_session_id else {
        return true;
    };
    let Some(hook_session_id) = hook_session_id else {
        return true;
    };
    hook_session_id == bound_session_id
        || (event == "SessionStart" && hook_transcript_path(backend, event, payload).is_some())
}

/// `$TMUX` is socket,server-pid,session-index. Split from the right because a
/// socket path can contain commas. The session index is not an ownership key:
/// panes can move between sessions on the same server.
fn hook_tmux_server(tmux: &str) -> Option<(&str, u32)> {
    let (server, session) = tmux.rsplit_once(',')?;
    session.parse::<u32>().ok()?;
    let (socket, pid) = server.rsplit_once(',')?;
    let pid = pid.parse::<u32>().ok()?;
    (!socket.is_empty() && pid != 0).then_some((socket, pid))
}

async fn hook_belongs_to_tmux_server(config: &libslop::SlopdConfig, origin: Option<&str>) -> bool {
    let Some((origin_socket, origin_pid)) = origin.and_then(hook_tmux_server) else {
        return false;
    };
    // Resolve the daemon's configured target, never the caller's socket. This
    // also works with the default socket, aliases, and a restarted tmux server.
    let Ok(output) = tmux(config)
        .args([
            "display-message",
            "-p",
            "-t",
            &config.tmux.session(),
            "#{socket_path},#{pid},0",
        ])
        .output()
        .await
    else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let identity = String::from_utf8_lossy(&output.stdout);
    let Some((socket, pid)) = hook_tmux_server(identity.trim()) else {
        return false;
    };
    origin_pid == pid
        && (origin_socket == socket
            || std::fs::canonicalize(origin_socket)
                .ok()
                .zip(std::fs::canonicalize(socket).ok())
                .is_some_and(|(origin, target)| origin == target))
}

struct RestoreTarget {
    id: String,
    saved: libslop::PaneInfo,
    spawned: bool,
}

// A retry contains only the failed panes and a grave can refer to a
// different tmux generation. Keep the complete tree in session ids.
type SessionParents = std::collections::HashMap<String, String>;

fn session_parents(manifest: &[libslop::PaneInfo]) -> SessionParents {
    let sessions: std::collections::HashMap<_, _> = manifest
        .iter()
        .filter_map(|p| Some((&p.pane_id, p.session_id.as_ref()?)))
        .collect();
    manifest
        .iter()
        .filter_map(|p| {
            let child = p.session_id.as_ref()?;
            let parent = *sessions.get(p.parent_pane_id.as_ref()?)?;
            (child != parent).then(|| (child.clone(), parent.clone()))
        })
        .collect()
}

#[derive(Default)]
struct RestoreBatch {
    targets: Vec<RestoreTarget>,
    failed: Vec<libslop::PaneInfo>,
    parents: SessionParents,
}

impl RestoreBatch {
    // Check the entire batch in parallel. Never type a readiness probe into
    // a restored conversation. OpenCode 2 opens its alternate screen only
    // after the private server has found the requested session.
    async fn confirm(
        mut self,
        config: &libslop::SlopdConfig,
        managed: &ManagedPanes,
        panes: &PaneMap,
    ) -> Self {
        let deadline = tokio::time::Instant::now() + libslop::RESTORE_READY_TIMEOUT;
        while !self.targets.is_empty() {
            // Take a fresh snapshot after Codex startup retries. A dead
            // process observed mid-retry can already have a live successor.
            if tokio::time::Instant::now() < deadline
                && self.targets.iter().any(|t| {
                    t.saved.backend == libslop::Backend::Codex && panes.resuming_codex(&t.id)
                })
            {
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                continue;
            }
            let listing = tmux(config)
                .args([
                    "list-panes",
                    "-a",
                    "-F",
                    "#{pane_id} #{pane_dead} #{alternate_on} #{@slopd_detailed_state} #{@slopd_session_id}",
                ])
                .output()
                .await;
            let listing = listing
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
            let live: std::collections::HashMap<_, _> = listing
                .lines()
                .filter_map(|line| line.split_once(' '))
                .collect();
            // Recheck even the fast starters until all survivors are ready
            // together. A pane may exit while its peers are still booting.
            let mut waiting = false;
            self.targets.retain(|target| {
                let id = &target.id;
                let pane = &target.saved;
                let mut fields = live
                    .get(id.as_str())
                    .copied()
                    .unwrap_or_default()
                    .splitn(4, ' ');
                let dead = fields.next() == Some("1");
                let alternate = fields.next() == Some("1");
                let started = fields
                    .next()
                    .and_then(libslop::PaneDetailedState::from_str)
                    .is_some_and(|state| state != libslop::PaneDetailedState::BootingUp);
                let session = fields.next();
                let ready = started
                    && session == pane.session_id.as_deref()
                    && (pane.backend != libslop::Backend::Opencode
                        || panes
                            .get(id)
                            .and_then(|state| state.opencode())
                            .is_some_and(|oc| {
                                Some(oc.session_id.as_str()) == session
                                    && (!oc.client.v2 || alternate)
                            }));
                if dead || !managed.contains(id) {
                    warn!("backup: pane {id} exited before resuming {}", pane.pane_id);
                } else if ready {
                    return true;
                } else if tokio::time::Instant::now() < deadline {
                    waiting = true;
                    return true;
                } else {
                    warn!(
                        "backup: timed out confirming pane {id} for {}",
                        pane.pane_id
                    );
                }
                self.failed.push(pane.clone());
                false
            });
            if !waiting {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        for target in self.targets.iter().filter(|target| target.spawned) {
            info!(
                "backup: restored pane {} -> {} (session {})",
                target.saved.pane_id,
                target.id,
                target.saved.session_id.as_deref().unwrap()
            );
        }
        self
    }
}

impl Recovery {
    async fn finish(
        &self,
        config: &libslop::SlopdConfig,
        managed: &ManagedPanes,
        lifecycle: &LifecycleJournal,
        source: journal::GenerationKey,
        result: RestoreBatch,
        action: &str,
    ) -> Result<usize, String> {
        let RestoreBatch {
            targets,
            failed,
            parents,
        } = result;
        let restored = targets.iter().filter(|target| target.spawned).count();
        if !failed.is_empty() {
            let count = failed.len();
            *self.pending.lock().unwrap() = Some(PendingRestoreState {
                source,
                panes: failed,
                parents,
            });
            return Err(format!(
                "restored {restored} pane(s), {count} still pending. Automatic backups paused. Run `slopctl restore` to retry or `slopctl backup` to keep only live panes"
            ));
        }
        // A second reboot can arrive before the first periodic backup. Sync
        // the new generation before consuming its predecessor.
        let resolved = async {
            if config.backup.auto_backup && lifecycle.current_generation() != source {
                backup_panes(config, managed, lifecycle, &targets).await?;
            }
            lifecycle.resolve_restore(&source, action)
        }
        .await;
        if let Err(error) = resolved {
            *self.pending.lock().unwrap() = Some(PendingRestoreState {
                source,
                panes: targets.into_iter().map(|target| target.saved).collect(),
                parents,
            });
            return Err(format!(
                "could not finish recovery: {error}. Run `slopctl restore` to retry"
            ));
        }
        *self.pending.lock().unwrap() = None;
        info!("backup: restored {restored} pane(s)");
        Ok(restored)
    }
}

/// Launch the panes recorded in a checkpoint in their original working
/// directories and accounts. The caller confirms startup before resolving it.
///
/// Panes are restored parents-first so that ancestry can be remapped from the
/// old (pre-reboot) tmux pane ids to the freshly-assigned ones. Panes with no
/// recorded session id are skipped (nothing to resume). Each spawn is
/// best-effort: a pane whose session can no longer be resumed (e.g. its
/// transcript was deleted) just dies and is cleaned up by the reconciler; it
/// does not abort the rest of the batch.
#[allow(clippy::too_many_arguments)] // shared daemon state plus the checkpoint batch
async fn restore_panes(
    config: &Arc<libslop::SlopdConfig>,
    managed_panes: &ManagedPanes,
    panes: &PaneMap,
    event_tx: &EventTx,
    pane_registered: &PaneRegistered,
    session_lock: &SessionLock,
    lifecycle: &LifecycleJournal,
    source: Option<&journal::GenerationKey>,
    manifest: Vec<libslop::PaneInfo>,
    parents: Option<SessionParents>,
    extra_env: &[(String, String)],
) -> RestoreBatch {
    let mut batch = RestoreBatch {
        parents: parents.unwrap_or_else(|| session_parents(&manifest)),
        ..RestoreBatch::default()
    };
    if let Err(e) = refresh_or_recreate_lifecycle_generation(config, session_lock, lifecycle).await
    {
        warn!("backup: failed to identify restore generation: {e}");
        batch.failed = manifest;
        return batch;
    }
    // Only panes with a backend session id can be resumed.
    let (resumable, skipped): (Vec<libslop::PaneInfo>, Vec<libslop::PaneInfo>) =
        manifest.into_iter().partition(|p| p.session_id.is_some());
    for p in &skipped {
        info!(
            "backup: skipping pane {} (no recorded session id, nothing to resume)",
            p.pane_id
        );
    }

    // Pre-compute each pane's depth in the ancestor tree so we can restore
    // parents before children (owned keys so the sort below doesn't conflict
    // with borrows into the vec).
    let id_set: std::collections::HashSet<String> =
        resumable.iter().map(|p| p.pane_id.clone()).collect();
    let parent_of: std::collections::HashMap<String, String> = resumable
        .iter()
        .filter_map(|p| p.parent_pane_id.clone().map(|par| (p.pane_id.clone(), par)))
        .collect();
    let depth_of: std::collections::HashMap<String, usize> = resumable
        .iter()
        .map(|p| {
            let mut depth = 0usize;
            let mut cur = p.pane_id.as_str();
            let mut seen = std::collections::HashSet::new();
            while let Some(par) = parent_of.get(cur) {
                // Stop at an ancestor that isn't itself being restored, or a cycle.
                if !id_set.contains(par) || !seen.insert(par.clone()) {
                    break;
                }
                depth += 1;
                cur = par.as_str();
            }
            (p.pane_id.clone(), depth)
        })
        .collect();
    let mut ordered = resumable;
    ordered.sort_by_key(|p| depth_of.get(&p.pane_id).copied().unwrap_or(0));

    // Never start a second process on an already open session.
    let live_panes = list_panes(config, managed_panes, Some(panes))
        .await
        .unwrap_or_default();
    let mut live_by_session: std::collections::HashMap<String, String> = live_panes
        .iter()
        .filter_map(|p| {
            p.session_id
                .clone()
                .map(|session| (session, p.pane_id.clone()))
        })
        .collect();
    let mut live_parent: std::collections::HashMap<String, String> = live_panes
        .iter()
        .filter_map(|p| {
            p.parent_pane_id
                .clone()
                .map(|parent| (p.pane_id.clone(), parent))
        })
        .collect();
    // Two manifest entries can also share a session id — e.g. an in-pane
    // `claude --resume` overwrites a pane's recorded id — so add each session as
    // we restore it and resume every session at most once.
    let mut seen_sessions = std::collections::HashSet::new();
    for p in ordered {
        let old_id = &p.pane_id;
        let account = &p.account;
        let created_at = p.created_at;
        let tags = &p.tags;
        let session_id = p
            .session_id
            .as_ref()
            .expect("resumable panes have a session id");
        let working_dir = &p.working_dir;
        let transcript_path = &p.transcript_path;

        if !seen_sessions.insert(session_id.clone()) {
            info!("backup: skipping duplicate session {session_id} in pane {old_id}");
            continue;
        }
        if let Some(id) = live_by_session.get(session_id) {
            // A previous daemon may have stopped while the pane was still
            // booting. Reuse it, but verify it before clearing recovery.
            batch.targets.push(RestoreTarget {
                id: id.clone(),
                saved: p,
                spawned: false,
            });
            continue;
        }

        // Resolve the account (falling back to default if it was removed from
        // config) for its executable + config dir. The BACKEND is taken from the
        // manifest entry (authoritative — a pane created via `--backend opencode`
        // on the default account must restore as opencode even though the default
        // account now resolves to claude).
        let manifest_backend = p.backend;
        let resolved = resolve_restore_account(config, account, manifest_backend);
        // Resume the recorded session. Claude: `claude --resume` from the launch
        // cwd. OpenCode: `opencode -s <id>` over a freshly-allocated HTTP port,
        // then reattach the status-poll driver.
        let new_id = match backend_lifecycle(resolved.backend)
            .restore(RestoreContext {
                old_pane_id: old_id,
                session_id,
                working_dir,
                transcript_path,
                resolved: &resolved,
                config,
                session_lock,
                panes,
                event_tx,
                extra_env,
            })
            .await
        {
            Ok(id) => id,
            Err(error) => {
                warn!("backup: {}", error);
                batch.failed.push(p);
                continue;
            }
        };

        if let (Some(active), Some(source)) = (&panes.active_turns, source) {
            active.bind_restore(source, &p, &new_id);
        }
        let _ = tmux_set_pane_option(
            config,
            &new_id,
            libslop::TmuxOption::SlopdManaged.as_str(),
            "true",
        )
        .await;
        // A backend may die before the first checkpoint. Preserve its
        // recovery identity for the graveyard even in that window.
        let state = panes.get_or_insert(&new_id);
        *state.identity.lock().unwrap() = PaneIdentity {
            backend: resolved.backend,
            account: Some(resolved.name.clone()),
            session_id: Some(session_id.clone()),
            parent_pane_id: batch
                .parents
                .get(session_id)
                .and_then(|s| live_by_session.get(s))
                .cloned(),
            tags: tags.clone(),
            working_dir: working_dir.clone(),
            created_at: Some(created_at),
            title: p.pane_title.clone(),
        };
        // Codex may defer SessionStart until the next prompt. Expose the
        // saved history immediately, without replaying pre-reboot events
        // into the fresh TUI. A later hook can still replace the binding.
        if resolved.backend == libslop::Backend::Codex
            && let Some(path) = transcript_path.as_deref()
            && let Some(offset) = codex::resume_offset(path, session_id)
        {
            if let Err(error) = tmux_set_pane_option(
                config,
                &new_id,
                libslop::TmuxOption::SlopdTranscriptPath.as_str(),
                path,
            )
            .await
            {
                warn!("failed to restore transcript path on {new_id}: {error}");
            }
            start_transcript_tail(config, panes, event_tx, &new_id, &state, path, offset);
        }
        managed_panes.insert(new_id.clone());
        // Wake any hook handler that arrived before the insert (the resumed pane
        // fires SessionStart as soon as the window opens).
        pane_registered.notify_waiters();
        // Preserve the original creation time so pane age/ordering survives reboot.
        let _ = tmux_set_pane_option(
            config,
            &new_id,
            libslop::TmuxOption::SlopdCreatedAt.as_str(),
            &created_at.to_string(),
        )
        .await;
        let _ = tmux_set_pane_option(
            config,
            &new_id,
            libslop::TmuxOption::SlopdAccount.as_str(),
            &resolved.name,
        )
        .await;
        // Set the session id directly so `ps` is correct immediately; the
        // SessionStart hook will re-set the same id once the session resumes
        // (plain --resume continues the session rather than forking it).
        let _ = tmux_set_pane_option(
            config,
            &new_id,
            libslop::TmuxOption::SlopdSessionId.as_str(),
            session_id,
        )
        .await;

        // Re-apply tags.
        for tag in tags {
            let opt = format!("{}{}", libslop::TAG_OPTION_PREFIX, tag);
            let _ = tmux_set_pane_option(config, &new_id, &opt, "1").await;
        }

        // agy's status callback and Codex's resume watcher signal readiness.
        if !resolved.backend.driver_owns_initial_state() {
            let current = panes
                .get_or_insert(&new_id)
                .detailed_state
                .lock()
                .unwrap()
                .clone();
            if current == libslop::PaneDetailedState::BootingUp {
                set_pane_detailed_state(
                    config,
                    &new_id,
                    &libslop::PaneDetailedState::BootingUp,
                    None,
                    event_tx,
                    panes,
                )
                .await;
            }
        }

        live_by_session.insert(session_id.clone(), new_id.clone());
        batch.targets.push(RestoreTarget {
            id: new_id,
            saved: p,
            spawned: true,
        });
    }

    // When a missing parent returns, its children can already be live.
    // Rebuild the chains after all new ids are known, including descendants
    // whose immediate parent stayed up throughout the retry.
    let spawned: std::collections::HashSet<_> = batch
        .targets
        .iter()
        .filter(|t| t.spawned)
        .map(|t| t.id.as_str())
        .collect();
    for (child, parent) in &batch.parents {
        if let (Some(id), Some(parent_id)) =
            (live_by_session.get(child), live_by_session.get(parent))
        {
            live_parent.insert(id.clone(), parent_id.clone());
        }
    }
    for child in batch.parents.keys() {
        let Some(id) = live_by_session.get(child) else {
            continue;
        };
        let mut chain = Vec::new();
        let mut current = id;
        let mut seen = std::collections::HashSet::from([id]);
        while let Some(parent) = live_parent.get(current) {
            if !seen.insert(parent) {
                break;
            }
            chain.push(parent.clone());
            current = parent;
        }
        if chain.is_empty() || !seen.iter().any(|p| spawned.contains(p.as_str())) {
            continue;
        }
        let encoded = encode_ancestors(&chain);
        if tmux_set_pane_option(
            config,
            id,
            libslop::TmuxOption::SlopdAncestorPanes.as_str(),
            &encoded,
        )
        .await
        .is_ok_and(|status| status.success())
        {
            if let Some(state) = panes.get(id) {
                state.identity.lock().unwrap().parent_pane_id = chain.first().cloned();
            }
        } else {
            warn!("backup: failed to restore ancestry on pane {id}");
        }
    }
    batch
}

fn merge_spawn_env(
    config: &libslop::SlopdConfig,
    request_env: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, String> {
    let mut merged = Vec::new();
    for raw_path in &config.run.env_files {
        let path = libslop::expand_path(raw_path);
        merged.extend(libslop::load_env_file(&path)?);
    }
    for (key, value) in &config.run.env {
        let expanded = libslop::expand_env_value(value)
            .map_err(|error| format!("invalid [run.env] {key}: {error}"))?;
        merged.push((key.clone(), expanded));
    }
    merged.extend(request_env);
    Ok(merged)
}

/// After sending the interrupt Escape on a `send --interrupt`, wait this long
/// before any further keystrokes. A lone Escape must register as an interrupt on
/// its own; if the next keystroke is glued to it the terminal reads the pair as
/// an escape sequence and swallows that keystroke (which ate the first character
/// of interrupt-delivered prompts). Comfortably larger than the mock terminal's
/// Escape window and any real terminal's ~25-50ms.
const INTERRUPT_SETTLE: std::time::Duration = std::time::Duration::from_millis(300);

async fn replace_lease_tags(
    config: &libslop::SlopdConfig,
    panes: &PaneMap,
    pane_id: &str,
    grant: &libslop::LeaseGrant,
) -> Result<(), String> {
    let Some(state) = panes.get(pane_id) else {
        return Err(format!("pane {pane_id} is not managed by slopd"));
    };
    let old_tags = state.identity.lock().unwrap().tags.clone();
    for tag in old_tags.iter().filter(|tag| {
        lease_tag_prefixes()
            .iter()
            .any(|prefix| tag.starts_with(prefix))
    }) {
        let option = libslop::tag_option_name(tag)?;
        let output = tmux(config)
            .args(["set-option", "-t", pane_id, "-p", "-u", &option])
            .output()
            .await
            .map_err(|error| error.to_string())?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
        }
    }
    let new_tags = lease_tags(grant);
    for tag in &new_tags {
        let option = libslop::tag_option_name(tag)?;
        let status = tmux_set_pane_option(config, pane_id, &option, "1")
            .await
            .map_err(|error| error.to_string())?;
        if !status.success() {
            return Err(format!("tmux exited with {status}"));
        }
    }
    let mut identity = state.identity.lock().unwrap();
    identity.tags.retain(|tag| {
        !lease_tag_prefixes()
            .iter()
            .any(|prefix| tag.starts_with(prefix))
    });
    identity.tags.extend(new_tags);
    Ok(())
}

fn attached_lease_id(tags: &[String]) -> Option<&str> {
    tags.iter()
        .find_map(|tag| tag.strip_prefix(LEASE_ID_TAG_PREFIX))
}

async fn refresh_attached_lease_tags(
    config: &libslop::SlopdConfig,
    panes: &PaneMap,
    grant: &libslop::LeaseGrant,
) {
    let pane_ids = panes
        .snapshot()
        .into_iter()
        .filter(|pane_id| {
            panes.get(pane_id).is_some_and(|state| {
                let identity = state.identity.lock().unwrap();
                attached_lease_id(&identity.tags) == Some(grant.lease_id.as_str())
            })
        })
        .collect::<Vec<_>>();
    for pane_id in pane_ids {
        if let Err(error) = replace_lease_tags(config, panes, &pane_id, grant).await {
            warn!(
                pane_id,
                "failed to refresh external-owner lease tags: {error}"
            );
        }
    }
}

async fn kill_managed_pane(
    config: &libslop::SlopdConfig,
    panes: &PaneMap,
    managed_panes: &ManagedPanes,
    event_tx: &EventTx,
    lifecycle: &LifecycleJournal,
    pane_id: &str,
    detected_by: DeathDetectedBy,
) -> Result<(), String> {
    if !managed_panes.contains(pane_id) {
        return Err(format!("pane {pane_id} is not managed by slopd"));
    }
    reparent_children_of(config, managed_panes, pane_id).await;
    managed_panes.remove(pane_id);
    let output = tmux(config)
        .args(["kill-pane", "-t", pane_id])
        .output()
        .await
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        warn!(
            pane_id,
            "tmux kill-pane failed (already dead?): {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let state = panes.remove(pane_id);
    if let Some(ref state) = state {
        state.cancel_drivers();
    }
    record_pane_death(
        event_tx,
        lifecycle,
        pane_id,
        DeathCause::DeliberateKill,
        detected_by,
        state.as_ref(),
        None,
        None,
        None,
    );
    Ok(())
}

fn lease_tag_value<'a>(tags: &'a [String], prefix: &str) -> Option<&'a str> {
    tags.iter().find_map(|tag| tag.strip_prefix(prefix))
}

async fn expire_external_owner_leases(
    config: &libslop::SlopdConfig,
    panes: &PaneMap,
    managed_panes: &ManagedPanes,
    event_tx: &EventTx,
    lifecycle: &LifecycleJournal,
) {
    let Ok(live) = list_panes(config, managed_panes, Some(panes)).await else {
        return;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    for pane in live {
        if pane.state != libslop::PaneState::Ready
            || lease_tag_value(&pane.tags, LEASE_POLICY_TAG_PREFIX) != Some("kill")
        {
            continue;
        }
        let Some(expires_at) = lease_tag_value(&pane.tags, LEASE_EXPIRES_TAG_PREFIX)
            .and_then(|value| value.parse::<u64>().ok())
        else {
            continue;
        };
        let grace_secs = lease_tag_value(&pane.tags, LEASE_GRACE_TAG_PREFIX)
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        if now <= expires_at.saturating_add(grace_secs) {
            continue;
        }
        info!(
            pane_id = pane.pane_id,
            expires_at, grace_secs, "reclaiming pane after external-owner lease expiry"
        );
        if let Err(error) = kill_managed_pane(
            config,
            panes,
            managed_panes,
            event_tx,
            lifecycle,
            &pane.pane_id,
            DeathDetectedBy::LeaseExpiry,
        )
        .await
        {
            warn!(
                pane_id = pane.pane_id,
                "failed to reclaim expired leased pane: {error}"
            );
        }
    }
}

async fn send_interrupt_keys(
    config: &libslop::SlopdConfig,
    pane_id: &str,
) -> Result<(), libslop::ResponseBody> {
    for key in &["C-c", "C-d", "Escape"] {
        if let Err(e) = tmux_send_keys(config, pane_id, key).await {
            return Err(libslop::ResponseBody::Error {
                message: e.to_string(),
            });
        }
    }
    Ok(())
}

/// Add creation tags using the same storage as the explicit Tag operation.
async fn add_pane_tags(
    config: &libslop::SlopdConfig,
    panes: &PaneMap,
    providers: &ProviderManager,
    pane_id: &str,
    tags: &[String],
) -> Result<(), String> {
    for tag in tags {
        let result = if let Some((provider, id)) = libslop::parse_provider_pane_id(pane_id) {
            providers.tag(provider, id, tag, false).await
        } else {
            let option = libslop::tag_option_name(tag)?;
            match tmux_set_pane_option(config, pane_id, &option, "1").await {
                Ok(status) if status.success() => {
                    let state = panes.get_or_insert(pane_id);
                    let mut identity = state.identity.lock().unwrap();
                    if !identity.tags.contains(tag) {
                        identity.tags.push(tag.clone());
                    }
                    Ok(())
                }
                Ok(status) => Err(format!("tmux exited with {status}")),
                Err(error) => Err(error.to_string()),
            }
        };
        result.map_err(|error| {
            format!("pane {pane_id} exists but could not add tag {tag:?}: {error}")
        })?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)] // wiring fn threading shared daemon state
async fn handle_request(
    body: libslop::RequestBody,
    start_time: u64,
    config: &Arc<libslop::SlopdConfig>,
    panes: &PaneMap,
    managed_panes: &ManagedPanes,
    event_tx: &EventTx,
    pane_registered: &PaneRegistered,
    session_lock: &SessionLock,
    config_generation: &Arc<std::sync::atomic::AtomicU64>,
    recovery: &Arc<Recovery>,
    hook_log: &HookLog,
    lifecycle: &LifecycleJournal,
    leases: &LeaseRegistry,
    providers: &Arc<ProviderManager>,
) -> libslop::ResponseBody {
    let tags = match &body {
        libslop::RequestBody::Run { tags, .. }
        | libslop::RequestBody::Fork { tags, .. }
        | libslop::RequestBody::Revive { tags, .. }
        | libslop::RequestBody::Restore { tags } => tags.as_slice(),
        _ => &[],
    };
    for tag in tags {
        if let Err(message) = libslop::tag_option_name(tag) {
            return libslop::ResponseBody::Error { message };
        }
    }
    match body {
        libslop::RequestBody::SelectAccountPool {
            name,
            preferred,
            exclude,
        } => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            match panes.account_health.lock().unwrap().select(
                config,
                &name,
                preferred.as_deref(),
                &exclude,
                now,
            ) {
                Ok(account) => libslop::ResponseBody::AccountPoolSelected { account },
                Err(message) => libslop::ResponseBody::Error { message },
            }
        }
        libslop::RequestBody::Accounts => match config.list_accounts() {
            Ok(accounts) => libslop::ResponseBody::Accounts { accounts },
            Err(message) => libslop::ResponseBody::Error { message },
        },
        libslop::RequestBody::ProviderTools => libslop::ResponseBody::ProviderTools {
            tools: providers.tools().await,
        },
        libslop::RequestBody::CallProviderTool {
            pane_id,
            name,
            arguments,
        } => match providers.call_tool(&pane_id, name, arguments).await {
            Ok(result) => libslop::ResponseBody::ProviderToolResult { result },
            Err(message) => libslop::ResponseBody::Error { message },
        },
        libslop::RequestBody::Status => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs();
            libslop::ResponseBody::Status {
                state: libslop::DaemonState {
                    uptime_secs: now.saturating_sub(start_time),
                    subscriber_count: event_tx.receiver_count() as u64,
                    config_generation: config_generation.load(std::sync::atomic::Ordering::Relaxed),
                    pending_restore: recovery
                        .pending
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|pending| pending.panes.len()),
                },
            }
        }

        libslop::RequestBody::SwitchTmuxFocus { window_id, pane_id } => {
            match tmux_focus::switch(config, window_id.as_deref(), pane_id.as_deref()).await {
                Ok(focus) => libslop::ResponseBody::TmuxFocus { focus },
                Err(message) => libslop::ResponseBody::Error { message },
            }
        }

        libslop::RequestBody::Kill {
            provider_options,
            pane_id,
        } => {
            if let Some((provider, ext_id)) = libslop::parse_provider_pane_id(&pane_id) {
                return match providers.close(provider, ext_id, provider_options).await {
                    Ok(()) => libslop::ResponseBody::Kill { pane_id },
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            match kill_managed_pane(
                config,
                panes,
                managed_panes,
                event_tx,
                lifecycle,
                &pane_id,
                DeathDetectedBy::KillRpc,
            )
            .await
            {
                Ok(()) => libslop::ResponseBody::Kill { pane_id },
                Err(message) => libslop::ResponseBody::Error { message },
            }
        }

        libslop::RequestBody::TmuxHook { event, pane_id } => {
            debug!("tmux-hook: {} pane={:?}", event, pane_id);
            // Remember this hook so a vanished pane found in the reconcile below
            // (or in a background tick moments later) can attribute its cause:
            // `after-kill-pane` ⇒ external kill, `window-unlinked` ⇒ closed window.
            {
                let now = std::time::Instant::now();
                let mut hooks = hook_log.lock().unwrap();
                match event.as_str() {
                    "after-kill-pane" => hooks.after_kill_pane = Some(now),
                    "window-unlinked" => hooks.window_unlinked = Some(now),
                    _ => {}
                }
            }
            if event == "window-unlinked" {
                // Killing a window's last pane fires both `after-kill-pane` and
                // `window-unlinked` concurrently as separate run-shell hooks.
                // Yield briefly so a companion `after-kill-pane` can record
                // itself in `hook_log` before we reconcile and attribute death.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            reconcile_panes(config, panes, managed_panes, event_tx, hook_log, lifecycle).await;
            libslop::ResponseBody::TmuxHooked
        }

        libslop::RequestBody::Hook {
            event,
            payload,
            pane_id,
            tmux: origin,
        } => {
            let Some(pane) = pane_id.as_deref() else {
                debug!("hook: {} ignored (no pane_id)", event);
                return libslop::ResponseBody::Hooked;
            };
            if !hook_belongs_to_tmux_server(config, origin.as_deref()).await {
                debug!(
                    "ignoring {} hook for pane {} from a foreign or unidentified tmux server: {:?}",
                    event, pane, origin,
                );
                return libslop::ResponseBody::Hooked;
            }
            debug!("hook: {} pane={} payload={}", event, pane, payload);

            // Ignore hooks from panes that were not spawned by slopd. This can happen
            // when an external Claude instance shares the same settings.json with
            // injected hooks.
            {
                if !managed_panes.contains(pane) {
                    // The registration wait only makes sense for hooks that can race a
                    // just-spawned pane's managed_panes.insert(): the very first hooks
                    // (SessionStart, InstructionsLoaded, an early PreToolUse). SessionEnd
                    // is a *terminal* event — the pane is exiting and, if it isn't
                    // already managed, it never will be. Waiting the full
                    // PANE_REGISTRATION_WAIT here would just delay the reply, and Claude
                    // cancels a SessionEnd hook that doesn't return promptly on shutdown
                    // ("SessionEnd hook [...] failed: Hook cancelled"). Answer an
                    // unmanaged pane's SessionEnd immediately instead.
                    if event != "SessionEnd" {
                        // The hook might have arrived before the Run handler's
                        // managed_panes.insert() ran (race between tmux creating the pane
                        // and the async task resuming).  Wait briefly for registration.
                        let _ = tokio::time::timeout(PANE_REGISTRATION_WAIT, async {
                            loop {
                                // Create the notified future before re-checking so we don't
                                // miss a notification that fires between the check and the await.
                                let notified = pane_registered.notified();
                                if managed_panes.contains(pane) {
                                    return;
                                }
                                notified.await;
                            }
                        })
                        .await;
                    }
                    if !managed_panes.contains(pane) {
                        debug!("ignoring hook from unmanaged pane {}", pane);
                        return libslop::ResponseBody::Hooked;
                    }
                }
            }

            let pane_state = panes.get_or_insert(pane);
            if event == "AgyStatus" {
                if let PaneRuntime::Agy(agy) = pane_state.runtime() {
                    // A PreInvocation may still be binding its session in tmux.
                    // Process the status in the same order as the other hooks.
                    let _binding = pane_state.session_binding_mutex.lock().await;
                    let expected = pane_state.identity.lock().unwrap().session_id.clone();
                    let idle = agy
                        .session
                        .lock()
                        .unwrap()
                        .status(&payload, expected.as_deref());
                    if idle
                        && *pane_state.detailed_state.lock().unwrap()
                            == libslop::PaneDetailedState::BootingUp
                    {
                        set_pane_detailed_state(
                            config,
                            pane,
                            &libslop::PaneDetailedState::Ready,
                            Some(&libslop::PaneDetailedState::BootingUp),
                            event_tx,
                            panes,
                        )
                        .await;
                    }
                }
                return libslop::ResponseBody::Hooked;
            }
            let hook_backend_hint = pane_state.runtime().backend();
            let (event, payload) = if hook_backend_hint == libslop::Backend::Agy {
                agy::normalize_hook(event, payload)
            } else {
                (event, payload)
            };
            // Serialize an actual session switch with retry delivery. Matching
            // startup hooks and ignored foreign/subagent hooks must remain free
            // without contending on an in-flight send.
            let previous_session = pane_state.identity.lock().unwrap().session_id.clone();
            let switching = event == "SessionStart"
                && previous_session.as_deref().is_some_and(|previous| {
                    payload
                        .get("session_id")
                        .and_then(|value| value.as_str())
                        .is_some_and(|next| next != previous)
                })
                && accepts_session_hook(
                    hook_backend_hint,
                    previous_session.as_deref(),
                    &event,
                    &payload,
                    &pane_state,
                );
            let _typing = if switching {
                Some(pane_state.type_mutex.lock().await)
            } else {
                None
            };
            let _binding_guard = pane_state.session_binding_mutex.lock().await;
            let hook_backend = pane_state.runtime().backend();
            let mut payload = if hook_backend == libslop::Backend::Grok {
                grok::normalize_hook_payload(payload)
            } else {
                payload
            };
            let bound_session_id = pane_state.identity.lock().unwrap().session_id.clone();
            if !accepts_session_hook(
                hook_backend,
                bound_session_id.as_deref(),
                &event,
                &payload,
                &pane_state,
            ) {
                debug!(
                    "ignoring foreign {} hook for pane {}: bound session {:?}, hook session {:?}",
                    event,
                    pane,
                    bound_session_id,
                    payload.get("session_id").and_then(|value| value.as_str()),
                );
                return libslop::ResponseBody::Hooked;
            }

            // Start (or re-start) tailing the transcript file whenever a hook
            // includes a transcript_path we haven't seen yet for this pane.
            // This covers both SessionStart and any hook fired after a slopd
            // restart where the tailer is no longer running.
            if let Some(raw_transcript_path) = hook_transcript_path(hook_backend, &event, &payload)
            {
                let state = pane_state.clone();
                // A forked Claude pane: real Claude's hooks report the SOURCE
                // transcript file until the fork's first turn writes its own file.
                // slopd minted (and pinned) the fork id, so rewrite the path to the
                // fork's own file in the same directory — the tailer waits for it to
                // appear. Non-fork panes, and hooks that already name the fork file,
                // pass through unchanged.
                let corrected = (state.runtime().backend() == libslop::Backend::Claude)
                    .then(|| state.pinned_session_id.lock().unwrap().clone())
                    .flatten()
                    .and_then(|fork_id| {
                        let p = std::path::Path::new(raw_transcript_path);
                        if p.file_stem().and_then(|s| s.to_str()) == Some(fork_id.as_str()) {
                            None
                        } else {
                            p.parent().map(|dir| {
                                dir.join(format!("{fork_id}.jsonl"))
                                    .to_string_lossy()
                                    .into_owned()
                            })
                        }
                    });
                let transcript_path: &str = corrected.as_deref().unwrap_or(raw_transcript_path);
                let already_tailing =
                    state.transcript_path.lock().unwrap().as_deref() == Some(transcript_path);
                if !already_tailing {
                    // Codex may first reveal a resumed rollout in SessionStart,
                    // after clients subscribed. Snapshot its end before returning
                    // from the hook. History remains available via ReadTranscript.
                    let offset = if hook_backend == libslop::Backend::Codex
                        && event == "SessionStart"
                        && bound_session_id.is_some()
                    {
                        tokio::fs::metadata(transcript_path)
                            .await
                            .map_or(0, |file| file.len())
                    } else {
                        0
                    };
                    debug!(
                        "hook {}: starting transcript tail for pane {} path={}",
                        event, pane, transcript_path
                    );
                    if let Err(e) = tmux_set_pane_option(
                        config,
                        pane,
                        libslop::TmuxOption::SlopdTranscriptPath.as_str(),
                        transcript_path,
                    )
                    .await
                    {
                        warn!(
                            "failed to set @slopd_transcript_path on pane {}: {}",
                            pane, e
                        );
                    }
                    start_transcript_tail(
                        config,
                        panes,
                        event_tx,
                        pane,
                        &state,
                        transcript_path,
                        offset,
                    );
                }
            }

            // Side effects for specific hooks (not state-related).
            if event == "SessionStart" {
                let pane_state = panes.get_or_insert(pane);
                match pane_state.runtime().backend() {
                    libslop::Backend::Claude => {
                        pane_state.set_runtime(PaneRuntime::Claude(ClaudeState))
                    }
                    libslop::Backend::Codex => {
                        pane_state.set_runtime(PaneRuntime::Codex(CodexState))
                    }
                    // Keep the pending submission across the first SessionStart.
                    libslop::Backend::Agy => {}
                    libslop::Backend::Grok => {
                        // The runtime may already own a reconnecting ACP driver;
                        // SessionStart only marks the visible TUI as the leader's
                        // driver and must not replace/cancel that runtime.
                    }
                    libslop::Backend::Opencode => {}
                }
                // A forked Claude pane pins the (minted) fork session id: real
                // Claude reports the *resumed source* id in this hook, not the
                // fork's, so trusting the payload would mis-bind the pane to the
                // source session. The pin wins when present; otherwise use the
                // payload id (the normal fresh/resume path).
                let pinned = matches!(
                    pane_state.runtime().backend(),
                    libslop::Backend::Claude | libslop::Backend::Grok
                )
                .then(|| pane_state.pinned_session_id.lock().unwrap().clone())
                .flatten();
                let session_id = pinned.or_else(|| {
                    payload
                        .get("session_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                });
                if let Some(session_id) = session_id {
                    debug!("SessionStart: pane={} session_id={}", pane, session_id);
                    if bound_session_id
                        .as_deref()
                        .is_some_and(|old| old != session_id)
                    {
                        pane_state.cancel_retry();
                    }
                    pane_state.note_session_id(&session_id);
                    if let Err(e) = tmux_set_pane_option(
                        config,
                        pane,
                        libslop::TmuxOption::SlopdSessionId.as_str(),
                        &session_id,
                    )
                    .await
                    {
                        warn!(
                            "failed to set @slopd_claude_session_id on pane {}: {}",
                            pane, e
                        );
                    }
                }
                pane_state
                    .session_started
                    .store(true, std::sync::atomic::Ordering::Release);
                pane_state.session_started_notify.notify_waiters();
            } else if hook_backend == libslop::Backend::Agy
                && let Some(session_id) = payload
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .filter(|id| !id.is_empty())
                && bound_session_id.as_deref() != Some(session_id)
            {
                // A different bound ID passed the pending prompt check.
                if bound_session_id.is_some() {
                    pane_state.cancel_retry();
                }
                debug!(
                    "Agy {}: binding pane {} to session_id={}",
                    event, pane, session_id
                );
                pane_state.note_session_id(session_id);
                if let Err(e) = tmux_set_pane_option(
                    config,
                    pane,
                    libslop::TmuxOption::SlopdSessionId.as_str(),
                    session_id,
                )
                .await
                {
                    warn!("failed to set @slopd_session_id on pane {}: {}", pane, e);
                }
            }
            if event == "UserPromptSubmit" {
                debug!(
                    "UserPromptSubmit: notifying pending senders for pane {}",
                    pane
                );
                let pane_state = panes.get_or_insert(pane);
                pane_state.activity.submitted();
                if hook_backend == libslop::Backend::Grok
                    && let Some(prompt_id) =
                        payload.get("prompt_id").and_then(|value| value.as_str())
                {
                    pane_state
                        .grok_unbound_prompt_active
                        .store(false, std::sync::atomic::Ordering::Release);
                    *pane_state.grok_active_prompt_id.lock().unwrap() = Some(prompt_id.to_string());
                }
                pane_state.prompt_submitted.notify_waiters();
                // A manual prompt means the user has taken over — reset the retry
                // counter so the next failure starts a fresh backoff sequence. But
                // slopd's OWN injected "continue" also fires UserPromptSubmit; that
                // one must NOT reset the counter, or max_retry_attempts could never
                // be reached and a persistently-failing turn would retry forever.
                if pane_state
                    .expecting_auto_continue
                    .swap(false, std::sync::atomic::Ordering::SeqCst)
                    && payload
                        .get("prompt")
                        .and_then(|value| value.as_str())
                        .is_none_or(|prompt| prompt == "continue")
                {
                    debug!(
                        "UserPromptSubmit: pane {} is slopd's auto-continue, preserving retry counter",
                        pane
                    );
                } else {
                    pane_state.cancel_retry();
                }
            }
            if event == "PreInvocation"
                && let PaneRuntime::Agy(agy) = pane_state.runtime()
            {
                agy.session.lock().unwrap().pre_invocation(&payload);
                pane_state.activity.submitted();
            }
            if hook_backend == libslop::Backend::Grok && event == "PreCompact" {
                // Grok client-local slash commands do not emit UserPromptSubmit.
                // PreCompact is the first authoritative acceptance signal for
                // `/compact`, including when sandboxing disables ACP and send
                // has to use the visible TUI.
                let pane_state = panes.get_or_insert(pane);
                *pane_state.grok_active_prompt_id.lock().unwrap() = None;
                pane_state
                    .grok_unbound_prompt_active
                    .store(true, std::sync::atomic::Ordering::Release);
                pane_state.prompt_submitted.notify_waiters();
            }

            let stale_grok_terminal = hook_backend == libslop::Backend::Grok
                && matches!(event.as_str(), "Stop" | "StopFailure" | "StopCancelled")
                && payload
                    .get("prompt_id")
                    .and_then(|value| value.as_str())
                    .is_some_and(|terminal| {
                        panes
                            .get_or_insert(pane)
                            .grok_active_prompt_id
                            .lock()
                            .unwrap()
                            .as_deref()
                            .is_some_and(|active| active != terminal)
                    });

            // A pane is input-ready after a failed turn, so StopFailure still
            // transitions it to Ready below. Publish the outcome (and the
            // already-decided retry policy) first so consumers do not mistake
            // that Ready edge for successful completion.
            let mut failure_emitted = false;
            if !stale_grok_terminal && event == "Stop" {
                panes.get_or_insert(pane).cancel_retry();
            } else if !stale_grok_terminal && event == "StopFailure" {
                let failover =
                    annotate_depletion(pane, hook_backend, &mut payload, config, panes).await;
                let schedule = if failover {
                    None
                } else {
                    schedule_auto_continue(pane, "StopFailure", config, panes)
                };
                annotate_retry(&mut payload, schedule);
                let _ = event_tx.send(libslop::Record {
                    source: "hook".to_string(),
                    event_type: event.clone(),
                    pane_id: pane_id.clone(),
                    payload: payload.clone(),
                    cursor: None,
                });
                failure_emitted = true;
            }

            // Codex can emit SessionStart(source=compact) after PostCompact
            // in the middle of a turn. Refresh the binding above without
            // signalling Ready or clearing that turn's reboot eligibility.
            let compacting_turn = event == "SessionStart"
                && payload["source"] == "compact"
                && bound_session_id
                    .as_deref()
                    .is_some_and(|id| payload["session_id"] == id)
                && pane_state.activity.in_turn();

            // SessionStart binds agy's identity. Only the interactive
            // client's idle status can mark the composer ready at startup.
            let agy_start = event == "SessionStart" && hook_backend == libslop::Backend::Agy;

            // Unified state transition via reducer.
            {
                if !stale_grok_terminal && !compacting_turn && !agy_start {
                    let pane_state = panes.get_or_insert(pane);
                    let current = pane_state.detailed_state.lock().unwrap().clone();
                    // Grok's /compact is a turn of its own that ends in Stop,
                    // so only Claude panes return to ready on PostCompact.
                    let compaction_began_ready = match event.as_str() {
                        "PreCompact" => {
                            pane_state.compaction_began_ready.store(
                                hook_backend == libslop::Backend::Claude
                                    && current == libslop::PaneDetailedState::Ready,
                                std::sync::atomic::Ordering::Release,
                            );
                            false
                        }
                        "PostCompact" => pane_state
                            .compaction_began_ready
                            .swap(false, std::sync::atomic::Ordering::AcqRel),
                        _ => false,
                    };
                    if let Some(new_state) = reduce_pane_state(
                        &current,
                        &PaneStateEvent::Hook {
                            event: &event,
                            notification_type: payload
                                .get("notification_type")
                                .and_then(|v| v.as_str()),
                            compaction_began_ready,
                        },
                    ) {
                        set_hook_detailed_state(
                            config,
                            pane,
                            &new_state,
                            Some(&current),
                            event_tx,
                            panes,
                        )
                        .await;
                    }
                }
            }

            if hook_backend == libslop::Backend::Grok
                && matches!(event.as_str(), "Stop" | "StopFailure" | "StopCancelled")
            {
                let terminal_prompt = payload.get("prompt_id").and_then(|value| value.as_str());
                let pane_state = panes.get_or_insert(pane);
                let mut active = pane_state.grok_active_prompt_id.lock().unwrap();
                if terminal_prompt.is_none() || terminal_prompt == active.as_deref() {
                    *active = None;
                    pane_state
                        .grok_unbound_prompt_active
                        .store(false, std::sync::atomic::Ordering::Release);
                }
            }

            if !failure_emitted {
                let _ = event_tx.send(libslop::Record {
                    source: "hook".to_string(),
                    event_type: event,
                    pane_id,
                    payload,
                    cursor: None,
                });
            }

            libslop::ResponseBody::Hooked
        }

        libslop::RequestBody::Fork {
            tags,
            provider_options,
            pane_id,
            account,
            caller,
            start_directory,
            env,
            extra_args,
        } => {
            if let Some((provider, ext_id)) = libslop::parse_provider_pane_id(&pane_id) {
                let working_dir = start_directory.map(|p| p.display().to_string());
                return match providers
                    .fork(
                        provider,
                        ext_id,
                        account,
                        working_dir,
                        extra_args,
                        env,
                        provider_options,
                    )
                    .await
                {
                    Ok((pane_id, session_id)) => {
                        if let Err(message) =
                            add_pane_tags(config, panes, providers, &pane_id, &tags).await
                        {
                            return libslop::ResponseBody::Error { message };
                        }
                        libslop::ResponseBody::Forked {
                            pane_id,
                            session_id,
                        }
                    }
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            if !managed_panes.contains(&pane_id) {
                return libslop::ResponseBody::Error {
                    message: format!("pane {} is not managed by slopd", pane_id),
                };
            }
            // Resolve the source pane's session id, cwd, account, and backend in
            // one shot. (list_panes is a couple of tmux calls per pane; fork is a
            // rare, interactive operation, so the cost is irrelevant here.)
            let src = match list_panes(config, managed_panes, Some(panes)).await {
                Ok(list) => list.into_iter().find(|p| p.pane_id == pane_id),
                Err(message) => return libslop::ResponseBody::Error { message },
            };
            let Some(src) = src else {
                return libslop::ResponseBody::Error {
                    message: format!("pane {} not found", pane_id),
                };
            };
            let source_state = panes.get_or_insert(&pane_id);
            let binding = source_state.session_binding_mutex.lock().await;
            let bound_session = source_state
                .identity
                .lock()
                .unwrap()
                .session_id
                .clone()
                .or(src.session_id.clone());
            let caller_session =
                if src.backend == libslop::Backend::Codex && bound_session.is_none() {
                    if let Some(caller) = caller.filter(|caller| {
                        caller.pane_id == pane_id && !caller.codex_thread_id.is_empty()
                    }) {
                        if hook_belongs_to_tmux_server(config, Some(&caller.tmux)).await {
                            Some(caller.codex_thread_id)
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                };
            let verify_caller = caller_session.is_some();
            let Some(src_session) = bound_session.or(caller_session) else {
                return libslop::ResponseBody::Error {
                    message: if src.backend == libslop::Backend::Codex {
                        format!(
                            "pane {pane_id} has no bound Codex thread; run slopctl fork inside that Codex pane or submit a prompt to register it"
                        )
                    } else {
                        format!(
                            "pane {pane_id} has no known session id yet; cannot fork (is the agent still booting?)"
                        )
                    },
                };
            };
            let destination =
                match config.resolve_account(Some(account.as_deref().unwrap_or(&src.account))) {
                    Ok(destination) if account.is_none() || destination.backend == src.backend => {
                        destination
                    }
                    Ok(_) => {
                        return libslop::ResponseBody::Error {
                            message: "cross-backend forks are not supported".into(),
                        };
                    }
                    Err(message) => return libslop::ResponseBody::Error { message },
                };
            let cross_account = destination.name != src.account;
            let source_path = source_state
                .transcript_path
                .lock()
                .unwrap()
                .clone()
                .or(src.transcript_path.clone());
            if cross_account {
                if !matches!(
                    src.backend,
                    libslop::Backend::Codex | libslop::Backend::Claude
                ) {
                    return libslop::ResponseBody::Error {
                        message: "cross-account forks only support Codex and Claude".into(),
                    };
                }
                if src.backend == libslop::Backend::Claude {
                    let source = match config.resolve_account(Some(&src.account)) {
                        Ok(source) => source,
                        Err(message) => return libslop::ResponseBody::Error { message },
                    };
                    let Some(path) = source_path.clone() else {
                        return libslop::ResponseBody::Error {
                            message: "source transcript is not bound".into(),
                        };
                    };
                    let target = destination.clone();
                    let session_id = src_session.clone();
                    let result = tokio::task::spawn_blocking(move || {
                        pools::transfer_claude(
                            &source,
                            &target,
                            std::path::Path::new(&path),
                            &session_id,
                        )
                    })
                    .await
                    .map_err(|e| e.to_string())
                    .and_then(|result| result);
                    if let Err(message) = result {
                        return libslop::ResponseBody::Error { message };
                    }
                }
            }
            let start_directory =
                start_directory.or_else(|| src.working_dir.as_ref().map(std::path::PathBuf::from));
            let fork_cwd = start_directory
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            // Produce the resume args that reconstruct the source session's
            // history in a *fresh* session, and learn that fresh session's id:
            //   - Claude: mint the id ourselves and let `--fork-session` copy the
            //     transcript into it (verified: `--session-id` is honored with
            //     `--fork-session`, and the original session is left untouched).
            //   - opencode: ask the source pane's own server to fork (it owns the
            //     live session in the shared store); the response carries the new
            //     id, which a pane spawned with `-s <id>` will then bind to via
            //     the existing resume path.
            let (fork_args, new_session_id) = match backend_lifecycle(src.backend)
                .fork(ForkContext {
                    pane_id: &pane_id,
                    session_id: &src_session,
                    account: &destination.name,
                    source_path: if cross_account {
                        source_path.as_deref()
                    } else {
                        None
                    },
                    cwd: &fork_cwd,
                    env: &env,
                    verify_caller,
                    extra_args,
                    config,
                    panes,
                })
                .await
            {
                Ok(plan) => plan,
                Err(message) => return libslop::ResponseBody::Error { message },
            };
            if verify_caller {
                let persisted = tmux_set_pane_option(
                    config,
                    &pane_id,
                    libslop::TmuxOption::SlopdSessionId.as_str(),
                    &src_session,
                )
                .await;
                if !persisted.is_ok_and(|status| status.success()) {
                    return libslop::ResponseBody::Error {
                        message: format!("failed to persist Codex identity for pane {pane_id}"),
                    };
                }
                source_state.note_session_id(&src_session);
            }
            drop(binding);
            // Reuse the entire Run spawn path (account resolution, env merge, port
            // allocation, spawn, session binding, ancestor-chain linkage, events)
            // by dispatching a synthetic Run. Boxed because handle_request recurses.
            // Claude only: pin the minted fork id THROUGH the Run so the Run handler
            // sets it before the pane is registered — beating the pane's SessionStart
            // hook (which reports the resumed source id, not the fork's, and would
            // otherwise mis-bind both the session id and the transcript path).
            // opencode tracks its id via the resume path, so it needs no pin.
            let pin_session_id = if matches!(
                src.backend,
                libslop::Backend::Claude | libslop::Backend::Grok
            ) {
                Some(new_session_id.clone())
            } else {
                None
            };
            let run = libslop::RequestBody::Run {
                tags,
                provider_options: None,
                parent_pane_id: Some(pane_id.clone()),
                extra_args: fork_args,
                start_directory,
                env,
                account: Some(destination.name),
                backend: Some(src.backend),
                pin_session_id,
            };
            match Box::pin(handle_request(
                run,
                start_time,
                config,
                panes,
                managed_panes,
                event_tx,
                pane_registered,
                session_lock,
                config_generation,
                recovery,
                hook_log,
                lifecycle,
                leases,
                providers,
            ))
            .await
            {
                libslop::ResponseBody::Run { pane_id } => libslop::ResponseBody::Forked {
                    pane_id,
                    session_id: new_session_id,
                },
                other => other,
            }
        }

        libslop::RequestBody::Run {
            tags,
            provider_options,
            parent_pane_id,
            extra_args,
            start_directory,
            env,
            account,
            backend,
            pin_session_id,
        } => {
            // Pick the account: an explicit --account wins; otherwise inherit the
            // parent pane's account (its @slopd_account option) so a pane spawned
            // from another pane stays on the same account by default.
            let requested_account = match account {
                Some(name) => Some(name),
                None => match parent_pane_id.as_deref() {
                    Some(parent) => read_pane_account(config, parent).await,
                    None => None,
                },
            };
            // A backend asked for without an account runs on that backend's
            // `[default_accounts]` entry, when there is one.
            let requested_account = match (requested_account, backend) {
                (None, Some(backend)) => match config.backend_default_account(backend) {
                    Ok(name) => name,
                    Err(message) => return libslop::ResponseBody::Error { message },
                },
                (requested, _) => requested,
            };
            // Resolve to the account's Claude config dir before doing anything
            // else, so an unknown account fails fast without spawning.
            let resolved = match config.resolve_account(requested_account.as_deref()) {
                Ok(mut resolved) => {
                    let account_backend = resolved.backend;
                    // Provider-backed accounts (such as worker VMs, which only run Claude)
                    // cannot switch backends via `--backend`; fail clearly instead of
                    // spawning a VM under a mismatched backend.
                    if let Some(provider_name) = resolved.provider.as_deref()
                        && let Some(requested_backend) = backend
                        && requested_backend != account_backend
                    {
                        return libslop::ResponseBody::Error {
                            message: format!(
                                "account {:?} (provider {:?}) only supports backend {}, not {}",
                                resolved.name,
                                provider_name,
                                account_backend.canonical_executable(),
                                requested_backend.canonical_executable(),
                            ),
                        };
                    }
                    // `--backend` override is authoritative: flip the backend and
                    // recompute the executable — keep it if it already matches or is
                    // a custom path, else swap a conflicting recognized name to the
                    // backend's canonical binary.
                    if let Some(backend) = backend {
                        resolved.executable = match libslop::Backend::infer_from_program(
                            resolved.executable.program(),
                        ) {
                            Some(inferred) if inferred == backend => resolved.executable.clone(),
                            Some(_) => libslop::Executable::String(
                                backend.canonical_executable().to_string(),
                            ),
                            None => resolved.executable.clone(),
                        };
                        resolved.backend = backend;
                    }
                    if resolved.backend == libslop::Backend::Agy {
                        match agy_account(resolved, account_backend) {
                            Ok(resolved) => resolved,
                            Err(message) => return libslop::ResponseBody::Error { message },
                        }
                    } else {
                        resolved
                    }
                }
                Err(message) => return libslop::ResponseBody::Error { message },
            };
            if let Some(provider_name) = resolved.provider.as_deref() {
                let start_params = libslop::provider::StartParams {
                    options: provider_options,
                    account: resolved.name,
                    backend: resolved.backend,
                    parent_id: parent_pane_id,
                    working_dir: start_directory.map(|p| p.display().to_string()),
                    extra_args,
                    env,
                };
                return match providers.start(provider_name, start_params).await {
                    Ok(pane_id) => {
                        if let Err(message) =
                            add_pane_tags(config, panes, providers, &pane_id, &tags).await
                        {
                            return libslop::ResponseBody::Error { message };
                        }
                        libslop::ResponseBody::Run { pane_id }
                    }
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            // Inject hooks into the backend-specific config file the pane reads.
            if resolved.backend.uses_injected_hooks() {
                let hook_path = config.resolved_hook_path(&resolved);
                if let Err(e) = libslop::inject_backend_hooks_into_file(
                    &hook_path,
                    &config.hook_slopctl(),
                    resolved.backend,
                ) {
                    warn!("failed to inject hooks into {}: {}", hook_path.display(), e);
                }
            }
            // Resolve start directory: per-session flag takes precedence over config default.
            // Both are `~` / `$VAR`-expanded here (against slopd's environment), so a
            // quoted `~` works and a remote `~` resolves to the remote home.
            let effective_start_dir = start_directory
                .as_deref()
                .map(libslop::expand_path)
                .or_else(|| {
                    config
                        .run
                        .start_directory
                        .as_ref()
                        .map(|p| libslop::expand_path(p))
                });
            // Merge config files, config values, then caller values (last wins).
            let merged_env = match merge_spawn_env(config, env) {
                Ok(env) => env,
                Err(message) => return libslop::ResponseBody::Error { message },
            };

            let spawn_cwd = effective_start_dir
                .clone()
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
            // Prepare backend-specific standalone launch arguments/resources.
            let prepared = match backend_lifecycle(resolved.backend)
                .prepare_run(PrepareRunContext {
                    cwd: &spawn_cwd,
                    extra_args: &extra_args,
                })
                .await
            {
                Ok(prepared) => prepared,
                Err(message) => return libslop::ResponseBody::Error { message },
            };
            // Detect a resume target in the passthrough args (any spelling:
            // `--resume <id>`, opencode's `-s <id>` / `--session <id>`). For
            // opencode the pane must be spawned with the canonical `-s <id>`
            // AND slopd must bind its tracking to this id below, skipping the
            // "POST a fresh session" step — otherwise the resumed conversation
            // is stranded on a new empty session. Claude keeps `--resume` as-is.
            let mut trailing = prepared.trailing_args(extra_args, &spawn_cwd);
            let grok_session_id = match &prepared {
                PreparedBackendRun::Grok(runtime) if !runtime.session_id.is_empty() => {
                    Some(runtime.session_id.clone())
                }
                _ => None,
            };
            let codex_session_id = match &prepared {
                PreparedBackendRun::Codex(runtime) => runtime.resume_session.clone(),
                PreparedBackendRun::Agy(runtime) => runtime.resume_session.clone(),
                _ => None,
            };
            let spawn_env = merged_env;
            if let Some(port) = prepared.opencode_port() {
                let mut v = trailing.clone();
                v.extend([
                    "--port".to_string(),
                    port.to_string(),
                    "--hostname".to_string(),
                    "127.0.0.1".to_string(),
                ]);
                trailing = v;
                // NOTE: deliberately do NOT set OPENCODE_SERVER_PASSWORD. The
                // opencode TUI is itself a client of its embedded server, and its
                // internal client does not authenticate — setting a password makes
                // the TUI 401 against its own server (`GET /config/providers`) and
                // crash on startup (verified against real opencode 1.17.x). The
                // server is therefore open on 127.0.0.1, which is the local-only
                // threat model slopd already assumes.
            }

            // Spawn through the shared chokepoint, which resolves the executable
            // to an absolute path (so the pane can't fail to find it on its PATH)
            // and surfaces a clear error if it's missing.
            let output = spawn_pane(
                config,
                session_lock,
                &SpawnSpec {
                    disable_mcp: !resolved.mcp,
                    // agy works in its process folder, the one its launch trusts.
                    working_dir: effective_start_dir
                        .as_ref()
                        .and_then(|d| d.to_str().map(str::to_string))
                        .or_else(|| {
                            (resolved.backend == libslop::Backend::Agy)
                                .then(|| spawn_cwd.to_string_lossy().into_owned())
                        }),
                    config_dir: resolved.config_dir.clone(),
                    backend: resolved.backend,
                    executable: if resolved.backend == libslop::Backend::Grok {
                        normalized_grok_executable(&resolved.executable)
                    } else {
                        resolved.executable.clone()
                    },
                    extra_env: spawn_env.clone(),
                    trailing_args: trailing,
                },
            )
            .await;
            match output {
                Ok(pane_id) => {
                    if let Err(e) = refresh_lifecycle_generation(config, lifecycle).await {
                        warn!("failed to refresh lifecycle generation after spawn: {e}");
                    }
                    debug!(
                        "spawned {:?} ({}) in pane {}",
                        resolved.executable,
                        resolved.backend.canonical_executable(),
                        pane_id
                    );
                    // Persist known identities before registration: Codex can
                    // defer SessionStart until the first prompt. Claude/Grok
                    // additionally pin their fork ID over hook-reported IDs.
                    let known_session_id = pin_session_id
                        .as_ref()
                        .or(grok_session_id.as_ref())
                        .or(codex_session_id.as_ref());
                    if let Some(pin) = pin_session_id.as_ref().or(grok_session_id.as_ref()) {
                        *panes
                            .get_or_insert(&pane_id)
                            .pinned_session_id
                            .lock()
                            .unwrap() = Some(pin.clone());
                    }
                    if let Some(id) = known_session_id {
                        let _ = tmux_set_pane_option(
                            config,
                            &pane_id,
                            libslop::TmuxOption::SlopdSessionId.as_str(),
                            id,
                        )
                        .await;
                    }
                    // Publish the resolved backend before making the pane visible
                    // to hook handlers. A fast SessionStart can already be waiting
                    // for managed_panes registration; once notified, it uses this
                    // runtime backend to choose transcript decoding. If registration
                    // wins this ordering, a Codex pane can bind as Claude permanently
                    // because the later backend attachment deliberately does not
                    // replace an already-bound runtime.
                    let state = panes.get_or_insert(&pane_id);
                    if let PreparedBackendRun::Agy(run) = &prepared {
                        // The first status callback can already be waiting for registration.
                        state.set_runtime(PaneRuntime::Agy(run.state.clone()));
                        state.identity.lock().unwrap().session_id = known_session_id.cloned();
                    } else {
                        state.mark_unbound_backend(resolved.backend);
                    }
                    let _ = tmux_set_pane_option(
                        config,
                        &pane_id,
                        libslop::TmuxOption::SlopdManaged.as_str(),
                        "true",
                    )
                    .await;
                    if let Err(message) =
                        add_pane_tags(config, panes, providers, &pane_id, &tags).await
                    {
                        return libslop::ResponseBody::Error { message };
                    }
                    managed_panes.insert(pane_id.clone());
                    // Wake any hook handlers that arrived before managed_panes.insert()
                    // (race between tmux creating the pane and this task resuming).
                    pane_registered.notify_waiters();
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let _ = tmux_set_pane_option(
                        config,
                        &pane_id,
                        libslop::TmuxOption::SlopdCreatedAt.as_str(),
                        &now.to_string(),
                    )
                    .await;
                    // Seed the in-memory identity snapshot with everything known at
                    // spawn. This is the durable record a death is described from
                    // once the pane's tmux options are gone — session id/title are
                    // merged in later as slopd learns them. A forked Claude pane
                    // already has its session id (the pin); others fill it on bind.
                    {
                        let state = panes.get_or_insert(&pane_id);
                        let mut id = state.identity.lock().unwrap();
                        id.backend = resolved.backend;
                        id.account = Some(resolved.name.clone());
                        id.parent_pane_id = parent_pane_id.clone();
                        id.working_dir = effective_start_dir
                            .as_ref()
                            .and_then(|d| d.to_str().map(str::to_string));
                        id.created_at = Some(now);
                        if let Some(pin) = known_session_id {
                            id.session_id = Some(pin.clone());
                        }
                    }
                    // Record the account so `ps` can show it, child panes can
                    // inherit it, and a slopd restart re-injects the right hooks
                    // for this pane (see load_managed_panes).
                    let _ = tmux_set_pane_option(
                        config,
                        &pane_id,
                        libslop::TmuxOption::SlopdAccount.as_str(),
                        &resolved.name,
                    )
                    .await;

                    // OpenCode panes: record backend/port/token, discover the session
                    // id, attach the HTTP runtime, and start the status-poll driver
                    // (which advances BootingUp → Ready/idle). Claude panes skip this
                    // and rely on the SessionStart hook + jsonl tailer instead.
                    match prepared {
                        PreparedBackendRun::Opencode {
                            port,
                            resume_session,
                        } => {
                            let _ = tmux_set_pane_option(
                                config,
                                &pane_id,
                                libslop::TmuxOption::SlopdBackend.as_str(),
                                "opencode",
                            )
                            .await;
                            let _ = tmux_set_pane_option(
                                config,
                                &pane_id,
                                libslop::TmuxOption::SlopdOpencodePort.as_str(),
                                &port.to_string(),
                            )
                            .await;

                            let client = pane_opencode_client(config, &pane_id, port).await;
                            let resume_session = if client.v2 {
                                read_pane_option(
                                    config,
                                    &pane_id,
                                    libslop::TmuxOption::SlopdSessionId,
                                )
                                .await
                            } else {
                                resume_session
                            };
                            // Bind the session slopd will drive. Resume: the pane was
                            // spawned with `-s <id>`, so bind directly to that id —
                            // wait (bounded) for the server to list it as it finishes
                            // booting, then track it regardless. Do NOT call
                            // ensure_session here: POSTing a fresh session would strand
                            // the resumed conversation on a new empty one. Fresh run:
                            // discover-or-create via ensure_session as before (a fresh
                            // TUI has no session until the first message).
                            let session_id = if let Some(sid) = resume_session.clone() {
                                let _ = tokio::time::timeout(
                                    libslop::OPENCODE_SESSION_TIMEOUT,
                                    async {
                                        loop {
                                            match client.session_exists(&sid).await {
                                                Ok(true) => return,
                                                _ => {
                                                    tokio::time::sleep(
                                                        std::time::Duration::from_millis(300),
                                                    )
                                                    .await
                                                }
                                            }
                                        }
                                    },
                                )
                                .await;
                                sid
                            } else {
                                match tokio::time::timeout(
                                    libslop::OPENCODE_SESSION_TIMEOUT,
                                    async {
                                        loop {
                                            // OpenCode binds its listener before the
                                            // instance behind it has finished booting.
                                            // A mutating POST /session sent during that
                                            // gap can hang until our entire attachment
                                            // deadline expires. Require a successful
                                            // non-mutating listing before creating.
                                            if client.session_ids().await.is_ok() {
                                                match client.ensure_session().await {
                                                    Ok(id) if !id.is_empty() => return id,
                                                    _ => {}
                                                }
                                            }
                                            tokio::time::sleep(std::time::Duration::from_millis(
                                                300,
                                            ))
                                            .await;
                                        }
                                    },
                                )
                                .await
                                {
                                    Ok(id) => id,
                                    Err(_) => {
                                        warn!(
                                            "opencode pane {}: timed out creating/discovering a session; state tracking will be limited",
                                            pane_id
                                        );
                                        String::new()
                                    }
                                }
                            };
                            let driver_cancel = tokio_util::sync::CancellationToken::new();
                            if !session_id.is_empty() {
                                panes.get_or_insert(&pane_id).note_session_id(&session_id);
                                let _ = tmux_set_pane_option(
                                    config,
                                    &pane_id,
                                    libslop::TmuxOption::SlopdSessionId.as_str(),
                                    &session_id,
                                )
                                .await;
                                // Point the TUI at the session slopd drives, so the pane
                                // shows the same conversation slopctl operates on. The
                                // HTTP server accepts select-session immediately, but the
                                // TUI client only acts on it once it has finished booting
                                // its UI and subscribed — calling once at spawn races that
                                // and the TUI lands on its own welcome screen instead. So
                                // re-assert it a few times over the first couple seconds;
                                // it's idempotent. Stop if activity recovery has already
                                // followed a different session chosen in the TUI.
                                // Shares the driver cancel token so it stops immediately if
                                // the pane is killed mid-boot (rather than poking a dead
                                // server for the rest of its 10 attempts).
                                let client = client.clone();
                                let sid = session_id.clone();
                                let pane = pane_id.clone();
                                let cancel = driver_cancel.clone();
                                let startup_panes = panes.clone();
                                tokio::spawn(async move {
                                    for _ in 0..10 {
                                        if cancel.is_cancelled() {
                                            return;
                                        }
                                        if startup_panes
                                            .get(&pane)
                                            .and_then(|state| state.opencode())
                                            .is_some_and(|oc| oc.session_id != sid)
                                        {
                                            return;
                                        }
                                        if let Err(e) = client.select_session(&sid).await {
                                            debug!(
                                                "opencode pane {}: select-session attempt failed: {}",
                                                pane, e
                                            );
                                        }
                                        tokio::select! {
                                            _ = cancel.cancelled() => return,
                                            _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {}
                                        }
                                    }
                                });
                            }
                            let pane_state = panes.get_or_insert(&pane_id);
                            pane_state.set_runtime(PaneRuntime::Opencode(OpencodeState::new(
                                client.clone(),
                                session_id.clone(),
                                driver_cancel.clone(),
                            )));
                            tokio::spawn(run_opencode_driver(
                                client,
                                session_id,
                                pane_id.clone(),
                                config.clone(),
                                panes.clone(),
                                event_tx.clone(),
                                driver_cancel,
                            ));
                        }
                        PreparedBackendRun::Codex(_) => {
                            let _ = tmux_set_pane_option(
                                config,
                                &pane_id,
                                libslop::TmuxOption::SlopdBackend.as_str(),
                                "codex",
                            )
                            .await;
                            let pane_state = panes.get_or_insert(&pane_id);
                            if matches!(pane_state.runtime(), PaneRuntime::Unbound(_)) {
                                pane_state.set_runtime(PaneRuntime::Codex(CodexState));
                            }
                            // Interactive Codex can defer SessionStart until the
                            // first submitted prompt, including fresh, fork, and
                            // resume TUIs. The composer is already usable, so
                            // waiting for that hook deadlocks `run` and `send`.
                            let current = pane_state.detailed_state.lock().unwrap().clone();
                            if current == libslop::PaneDetailedState::BootingUp {
                                set_pane_detailed_state(
                                    config,
                                    &pane_id,
                                    &libslop::PaneDetailedState::Ready,
                                    Some(&current),
                                    event_tx,
                                    panes,
                                )
                                .await;
                            }
                        }
                        PreparedBackendRun::Grok(runtime) => {
                            let _ = tmux_set_pane_option(
                                config,
                                &pane_id,
                                libslop::TmuxOption::SlopdBackend.as_str(),
                                "grok",
                            )
                            .await;
                            let _ = tmux_set_pane_option(
                                config,
                                &pane_id,
                                libslop::TmuxOption::SlopdGrokLeaderSocket.as_str(),
                                runtime.leader_socket.to_string_lossy().as_ref(),
                            )
                            .await;
                            if !runtime.session_id.is_empty() {
                                panes
                                    .get_or_insert(&pane_id)
                                    .note_session_id(&runtime.session_id);
                                let _ = tmux_set_pane_option(
                                    config,
                                    &pane_id,
                                    libslop::TmuxOption::SlopdSessionId.as_str(),
                                    &runtime.session_id,
                                )
                                .await;
                            }
                            let executable_spec = normalized_grok_executable(&resolved.executable);
                            let executable = match resolve_spawn_program(
                                &executable_spec,
                                &spawn_env,
                                &spawn_cwd,
                            ) {
                                Ok(executable) => executable,
                                Err(message) => {
                                    warn!("cannot attach Grok ACP sidecar: {}", message);
                                    std::path::PathBuf::from(resolved.executable.program())
                                }
                            };
                            let attach = grok::AttachSpec {
                                executable,
                                executable_args: executable_spec.args().to_vec(),
                                leader_socket: runtime.leader_socket,
                                session_id: runtime.session_id,
                                cwd: spawn_cwd,
                                config_dir: resolved.config_dir.clone(),
                                env: spawn_env,
                            };
                            let cancel = tokio_util::sync::CancellationToken::new();
                            let grok_runtime =
                                GrokState::new(cancel, Some(attach.leader_socket.clone()));
                            let pane_state = panes.get_or_insert(&pane_id);
                            pane_state.set_runtime(PaneRuntime::Grok(grok_runtime.clone()));
                            tokio::spawn(grok::run_driver(
                                attach,
                                pane_id.clone(),
                                grok_runtime,
                                pane_state,
                                panes.clone(),
                                config.clone(),
                                event_tx.clone(),
                                true,
                            ));
                        }
                        PreparedBackendRun::Claude => {
                            panes
                                .get_or_insert(&pane_id)
                                .set_runtime(PaneRuntime::Claude(ClaudeState));
                        }
                        PreparedBackendRun::Agy(_) => {
                            let _ = tmux_set_pane_option(
                                config,
                                &pane_id,
                                libslop::TmuxOption::SlopdBackend.as_str(),
                                "agy",
                            )
                            .await;
                        }
                    }

                    // Test hook: SLOPD_TEST_RUN_YIELD_MS adds an extra async sleep here so
                    // that concurrent hook tasks (e.g. SessionStart fired by mock_claude as
                    // soon as the tmux window opens) are guaranteed to be processed before we
                    // reach the guard below. This makes the race condition deterministic in
                    // the run_handler_does_not_reset_pane_state_on_concurrent_hook test.
                    // Only compiled when the "testing" feature is enabled — never in production.
                    #[cfg(feature = "testing")]
                    if let Some(ms) = std::env::var("SLOPD_TEST_RUN_YIELD_MS")
                        .ok()
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    }
                    // Guard: only set BootingUp state if no concurrent hook has already
                    // advanced it. PaneState::new() already initialises detailed_state to
                    // BootingUp; a fast-starting process (e.g. mock_claude under coverage)
                    // can fire its SessionStart hook during the await points above, setting
                    // the pane to Ready before we reach this point. Without this guard we
                    // would reset a Ready pane back to BootingUp, causing slopctl send to
                    // wait indefinitely for the pane to become ready again.
                    let current_state = panes
                        .get_or_insert(&pane_id)
                        .detailed_state
                        .lock()
                        .unwrap()
                        .clone();
                    if current_state == libslop::PaneDetailedState::BootingUp {
                        let new_state =
                            reduce_pane_state(&current_state, &PaneStateEvent::Init).unwrap();
                        set_pane_detailed_state(
                            config, &pane_id, &new_state, None, event_tx, panes,
                        )
                        .await;
                    }
                    if let Some(ref parent) = parent_pane_id {
                        // Build the ancestor chain: [parent, parent's ancestors...].
                        let mut ancestors = vec![parent.clone()];
                        // Read the parent's ancestor chain from tmux.
                        if let Ok(out) = tmux(config)
                            .args([
                                "show-options",
                                "-t",
                                parent,
                                "-p",
                                "-v",
                                libslop::TmuxOption::SlopdAncestorPanes.as_str(),
                            ])
                            .output()
                            .await
                        {
                            let parent_ancestors =
                                String::from_utf8_lossy(&out.stdout).trim().to_string();
                            for a in parent_ancestors.split(',') {
                                let a = a.trim();
                                if !a.is_empty() {
                                    ancestors.push(a.to_string());
                                }
                            }
                        }
                        let encoded = encode_ancestors(&ancestors);
                        if let Err(e) = tmux_set_pane_option(
                            config,
                            &pane_id,
                            libslop::TmuxOption::SlopdAncestorPanes.as_str(),
                            &encoded,
                        )
                        .await
                        {
                            warn!(
                                "failed to set @slopd_ancestor_panes on pane {}: {}",
                                pane_id, e
                            );
                        }
                    }
                    let _ = event_tx.send(libslop::Record {
                        source: "slopd".to_string(),
                        event_type: "PaneCreated".to_string(),
                        pane_id: Some(pane_id.clone()),
                        payload: serde_json::json!({
                            "pane_id": pane_id,
                            "parent_pane_id": parent_pane_id,
                        }),
                        cursor: None,
                    });
                    libslop::ResponseBody::Run { pane_id }
                }
                Err(message) => libslop::ResponseBody::Error { message },
            }
        }

        libslop::RequestBody::Send {
            provider_options,
            pane_id,
            prompt,
            timeout_secs,
            interrupt,
        } => {
            if let Some((provider, ext_id)) = libslop::parse_provider_pane_id(&pane_id) {
                return match providers
                    .send(
                        provider,
                        ext_id,
                        prompt,
                        timeout_secs,
                        interrupt,
                        provider_options,
                    )
                    .await
                {
                    Ok(()) => libslop::ResponseBody::Sent { pane_id },
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            if !managed_panes.contains(&pane_id) {
                return libslop::ResponseBody::Error {
                    message: format!("pane {} is not managed by slopd", pane_id),
                };
            }
            let state = panes.get_or_insert(&pane_id);
            state.cancel_retry();
            let send_transport = state.runtime().send_transport();
            if let SendTransport::Unavailable(backend) = send_transport {
                return libslop::ResponseBody::Error {
                    message: format!(
                        "{} pane {} runtime is still attaching",
                        backend.canonical_executable(),
                        pane_id
                    ),
                };
            }
            let settle_before_enter = matches!(
                &send_transport,
                SendTransport::Tui {
                    settle_before_enter: true
                } | SendTransport::Grok(_)
            );
            let backend_name = state.runtime().backend().canonical_executable();

            // Both OpenCode versions submit with a real Enter in the pane.
            // The TUI interprets the text as a prompt, built-in slash command,
            // or configured command.
            if let SendTransport::Opencode(oc) = &send_transport {
                if interrupt && let Err(e) = oc.client.abort(&oc.session_id).await {
                    warn!("opencode abort failed for pane {}: {}", pane_id, e);
                }
                let deadline =
                    tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
                loop {
                    let current_state = state.detailed_state.lock().unwrap().clone();
                    match current_state {
                        libslop::PaneDetailedState::BootingUp => {
                            let remaining =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if remaining.is_zero() {
                                return libslop::ResponseBody::Error {
                                    message: format!(
                                        "timed out after {}s waiting for opencode pane {} to become ready",
                                        timeout_secs, pane_id
                                    ),
                                };
                            }
                            tokio::time::sleep(
                                remaining.min(std::time::Duration::from_millis(300)),
                            )
                            .await;
                        }
                        libslop::PaneDetailedState::AwaitingInputPermission
                        | libslop::PaneDetailedState::AwaitingInputElicitation => {
                            return libslop::ResponseBody::Error {
                                message: format!(
                                    "pane {} cannot accept a prompt (state: {}); use --interrupt to preempt",
                                    pane_id,
                                    current_state.as_str()
                                ),
                            };
                        }
                        _ => break,
                    }
                }

                // Keep clear → insert → Enter atomic with respect to other
                // slopctl senders so their composer contents cannot interleave.
                let _guard = state.type_mutex.lock().await;

                if oc.client.v2 && !oc.input_ready.load(std::sync::atomic::Ordering::Acquire) {
                    if let Err(message) =
                        opencode_v2::wait_for_input(config, &pane_id, deadline).await
                    {
                        return libslop::ResponseBody::Error { message };
                    }
                    oc.input_ready
                        .store(true, std::sync::atomic::Ordering::Release);
                }

                // A new TUI submission supersedes any internal retry. Do not
                // guess whether this input is retryable from its spelling:
                // slash-command interpretation belongs exclusively to OpenCode.
                *oc.last_prompt.lock().unwrap() = None;
                *oc.pending_prompt.lock().unwrap() = Some(prompt.clone());
                state.cancel_retry();

                let inserted = if oc.client.v2 {
                    // V2 removed the composer HTTP routes. Clear the whole input
                    // through its native keybinding, then use bracketed paste so
                    // multiline text and slash commands retain TUI semantics.
                    async {
                        let clear = tmux(config)
                            .args([
                                "send-keys",
                                "-t",
                                &pane_id,
                                "S-Home",
                                "BSpace",
                                "S-End",
                                "BSpace",
                            ])
                            .status()
                            .await
                            .map_err(|e| e.to_string())?;
                        if !clear.success() {
                            return Err("failed to clear OpenCode prompt".into());
                        }
                        let paste = tmux_paste_text(config, &pane_id, &prompt)
                            .await
                            .map_err(|e| e.to_string())?;
                        if !paste.success() {
                            return Err("failed to paste OpenCode prompt".into());
                        }
                        Ok(())
                    }
                    .await
                } else {
                    oc.client.replace_prompt(&prompt).await
                };
                if let Err(e) = inserted {
                    *oc.pending_prompt.lock().unwrap() = None;
                    return libslop::ResponseBody::Error { message: e };
                }

                // The HTTP calls publish composer events; allow the TUI one
                // render/event-loop turn to consume them before Enter. Waiting
                // for a later session event would deadlock when an agent sends
                // to its own pane, so successful key injection is the generic
                // acceptance boundary.
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                return match tmux_send_keys(config, &pane_id, "Enter").await {
                    Ok(out) if out.success() => libslop::ResponseBody::Sent { pane_id },
                    Ok(_) => {
                        *oc.pending_prompt.lock().unwrap() = None;
                        libslop::ResponseBody::Error {
                            message: format!("tmux send-keys failed for pane {}", pane_id),
                        }
                    }
                    Err(e) => {
                        *oc.pending_prompt.lock().unwrap() = None;
                        libslop::ResponseBody::Error {
                            message: e.to_string(),
                        }
                    }
                };
            }

            if let SendTransport::Grok(grok_runtime) = &send_transport
                && let Some(client) = grok_runtime
                    .client()
                    .filter(|client| !client.is_disconnected())
            {
                if interrupt && let Err(message) = client.interrupt().await {
                    warn!("Grok ACP cancel failed for pane {}: {}", pane_id, message);
                }
                let deadline =
                    tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
                loop {
                    let current_state = state.detailed_state.lock().unwrap().clone();
                    match current_state {
                        libslop::PaneDetailedState::BootingUp => {
                            let remaining =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if remaining.is_zero() {
                                return libslop::ResponseBody::Error {
                                    message: format!(
                                        "timed out after {}s waiting for Grok pane {} to become ready",
                                        timeout_secs, pane_id
                                    ),
                                };
                            }
                            tokio::time::sleep(
                                remaining.min(std::time::Duration::from_millis(200)),
                            )
                            .await;
                        }
                        libslop::PaneDetailedState::AwaitingInputPermission
                        | libslop::PaneDetailedState::AwaitingInputElicitation => {
                            return libslop::ResponseBody::Error {
                                message: format!(
                                    "pane {} cannot accept a prompt (state: {}); use --interrupt to preempt",
                                    pane_id,
                                    current_state.as_str()
                                ),
                            };
                        }
                        _ => break,
                    }
                }

                let _guard = state.type_mutex.lock().await;
                state.cancel_retry();
                *state.grok_pending_prompt.lock().unwrap() = Some(prompt.clone());
                let submitted = state.prompt_submitted.notified();
                let response = match client.prompt(&prompt).await {
                    Ok(response) => Some(response),
                    Err(message) => {
                        *state.grok_pending_prompt.lock().unwrap() = None;
                        debug!(
                            "Grok ACP prompt transport failed for pane {}; using tmux fallback: {}",
                            pane_id, message
                        );
                        None
                    }
                };
                if let Some(response) = response {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    let result = tokio::time::timeout(remaining, async {
                        tokio::select! {
                            _ = submitted => Ok(()),
                            response = response => {
                                response
                                    .map_err(|_| "Grok ACP response waiter closed".to_string())?
                                    .map(|_| ())
                            }
                        }
                    })
                    .await;
                    *state.grok_pending_prompt.lock().unwrap() = None;
                    return match result {
                        Ok(Ok(())) => libslop::ResponseBody::Sent { pane_id },
                        Ok(Err(message)) => libslop::ResponseBody::Error { message },
                        Err(_) => libslop::ResponseBody::Error {
                            message: format!(
                                "timed out after {}s waiting for Grok to accept prompt on pane {}",
                                timeout_secs, pane_id
                            ),
                        },
                    };
                }
                drop(_guard);
            }

            let deadline =
                tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);

            // If --interrupt was requested, preempt the running turn with Escape
            // (Claude's cancel key). Unlike the Ctrl-C/Ctrl-D sequence the
            // standalone `interrupt` command uses, a lone Escape can't quit an
            // idle session and, being a single key, is cleanly separated from the
            // keystrokes that follow.
            if interrupt {
                {
                    let _guard = state.type_mutex.lock().await;
                    if let SendTransport::Agy(agy) = &send_transport {
                        agy.cancel();
                    }
                    if let Err(e) = tmux_send_keys(config, &pane_id, "Escape").await {
                        return libslop::ResponseBody::Error {
                            message: e.to_string(),
                        };
                    }
                }
                // Let the Escape settle as a standalone interrupt before typing;
                // otherwise the terminal swallows the first prompt character.
                tokio::time::sleep(INTERRUPT_SETTLE).await;
            }

            // Subscribe to DetailedStateChange events before reading current state
            // to avoid a race between the check and the subscription.
            let mut state_rx = event_tx.subscribe();

            // Wait for the pane to reach a sendable state if it isn't already.
            // BootingUp: Claude hasn't drawn its UI yet — wait for Ready.
            // AwaitingInput*: pane is at a dialog — reject immediately (interrupt
            //   should be used first if the caller wants to preempt).
            let grok_tui_queue_acceptance = loop {
                let current_state = state.detailed_state.lock().unwrap().clone();
                match current_state {
                    libslop::PaneDetailedState::BootingUp => {
                        // Wait for DetailedStateChange → ready for this pane.
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            return libslop::ResponseBody::Error {
                                message: format!(
                                    "timed out after {}s waiting for pane {} to become ready (still booting_up)",
                                    timeout_secs, pane_id
                                ),
                            };
                        }
                        match tokio::time::timeout(remaining, async {
                            loop {
                                match state_rx.recv().await {
                                    Ok(ev)
                                        if ev.event_type == "DetailedStateChange"
                                            && ev.pane_id.as_deref() == Some(&pane_id) =>
                                    {
                                        if ev.payload.get("detailed_state").and_then(|v| v.as_str())
                                            == Some("ready")
                                        {
                                            return;
                                        }
                                    }
                                    Ok(_) => continue,
                                    Err(_) => return,
                                }
                            }
                        })
                        .await
                        {
                            Ok(()) => continue,
                            Err(_) => {
                                return libslop::ResponseBody::Error {
                                    message: format!(
                                        "timed out after {}s waiting for pane {} to become ready (still booting_up)",
                                        timeout_secs, pane_id
                                    ),
                                };
                            }
                        }
                    }
                    libslop::PaneDetailedState::AwaitingInputPermission
                    | libslop::PaneDetailedState::AwaitingInputElicitation => {
                        return libslop::ResponseBody::Error {
                            message: format!(
                                "pane {} cannot accept a prompt (state: {}); use --interrupt to preempt",
                                pane_id,
                                current_state.as_str()
                            ),
                        };
                    }
                    _ => {
                        break state.runtime().backend() == libslop::Backend::Grok
                            && current_state.to_simple() == libslop::PaneState::Busy;
                    }
                }
            };

            // Acquire the type-mutex so concurrent sends don't interleave keystrokes.
            let _guard = state.type_mutex.lock().await;
            if let SendTransport::Agy(agy) = &send_transport {
                return match submit_agy_input(config, agy, &pane_id, prompt, deadline, _guard).await
                {
                    Ok(()) => libslop::ResponseBody::Sent { pane_id },
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }

            // Clear any residual input first with Ctrl-U (a queued draft, a
            // ghosted autocomplete suggestion, or leftover keystrokes) so the
            // prompt is submitted verbatim instead of concatenated onto whatever
            // was already in the box.
            if let Err(e) = tmux_send_keys(config, &pane_id, "C-u").await {
                return libslop::ResponseBody::Error {
                    message: e.to_string(),
                };
            }

            // Codex and Grok are both sensitive to rapid literal key streams.
            // Use tmux's bracketed-paste path so each TUI receives one explicit
            // paste event before the following Enter. Claude retains the
            // historical literal-key path.
            let result = if settle_before_enter {
                tmux_paste_text(config, &pane_id, &prompt).await
            } else {
                tmux_send_keys(config, &pane_id, &prompt).await
            };

            // Release the type-mutex before awaiting delivery so other senders can type.
            drop(_guard);

            match result {
                Err(e) => libslop::ResponseBody::Error {
                    message: e.to_string(),
                },
                Ok(out) if !out.success() => {
                    let msg = format!("tmux send-keys failed for pane {}", pane_id);
                    libslop::ResponseBody::Error { message: msg }
                }
                Ok(_) => {
                    // A successful paste is not a successful submission. Wait
                    // for the backend's UserPromptSubmit/task_started signal and
                    // report an error if it never arrives; returning Sent for
                    // an unconfirmed draft strands the ACP turn indefinitely.
                    // Repeated empty Enters are harmless after acceptance and
                    // cover a briefly busy TUI event loop.
                    if settle_before_enter {
                        let deadline = tokio::time::Instant::now()
                            + std::time::Duration::from_secs(timeout_secs);
                        let mut backoff = send_initial_backoff();
                        let max_backoff = std::time::Duration::from_secs(2);
                        loop {
                            let notified = state.prompt_submitted.notified();
                            match tmux_send_keys(config, &pane_id, "Enter").await {
                                Ok(out) if out.success() => {}
                                Ok(_) => {
                                    return libslop::ResponseBody::Error {
                                        message: format!(
                                            "tmux send-keys failed for pane {}",
                                            pane_id
                                        ),
                                    };
                                }
                                Err(e) => {
                                    return libslop::ResponseBody::Error {
                                        message: e.to_string(),
                                    };
                                }
                            }
                            if grok_tui_queue_acceptance {
                                return libslop::ResponseBody::Sent { pane_id };
                            }
                            let remaining =
                                deadline.saturating_duration_since(tokio::time::Instant::now());
                            if remaining.is_zero() {
                                return libslop::ResponseBody::Error {
                                    message: format!(
                                        "timed out after {}s waiting for {} to submit prompt on pane {}",
                                        timeout_secs, backend_name, pane_id
                                    ),
                                };
                            }
                            if tokio::time::timeout(backoff.min(remaining), notified)
                                .await
                                .is_ok()
                            {
                                return libslop::ResponseBody::Sent { pane_id };
                            }
                            backoff = (backoff * 2).min(max_backoff);
                        }
                    }
                    match submit_claude_input(config, &state, &pane_id, timeout_secs, false).await {
                        Ok(()) => libslop::ResponseBody::Sent { pane_id },
                        Err(message) => libslop::ResponseBody::Error { message },
                    }
                }
            }
        }

        libslop::RequestBody::Interrupt {
            provider_options,
            pane_id,
        } => {
            if let Some((provider, ext_id)) = libslop::parse_provider_pane_id(&pane_id) {
                return match providers
                    .interrupt(provider, ext_id, provider_options)
                    .await
                {
                    Ok(()) => libslop::ResponseBody::Interrupted { pane_id },
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            if !managed_panes.contains(&pane_id) {
                return libslop::ResponseBody::Error {
                    message: format!("pane {} is not managed by slopd", pane_id),
                };
            }
            let state = panes.get_or_insert(&pane_id);
            state.cancel_retry();
            panes.forget_turn(&pane_id, &state);
            let _guard = state.type_mutex.lock().await;

            if let Some(result) = state.runtime().interrupt().await {
                return match result {
                    Ok(()) => libslop::ResponseBody::Interrupted { pane_id },
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }

            if matches!(
                state.runtime().backend(),
                libslop::Backend::Codex | libslop::Backend::Grok | libslop::Backend::Agy
            ) {
                // Ctrl-D exits the standalone Codex CLI, so the generic
                // Claude sequence (Ctrl-C, Ctrl-D, Escape) destroys the pane.
                // Escape is Codex's native in-turn cancel key and is harmless
                // at the idle composer.
                if let Err(e) = tmux_send_keys(config, &pane_id, "Escape").await {
                    return libslop::ResponseBody::Error {
                        message: e.to_string(),
                    };
                }
                // agy 1.5.20 cancels the turn on Escape without firing Stop, so
                // nothing else would return the pane to ready. A later hook still
                // corrects the state if the turn kept running.
                if let PaneRuntime::Agy(agy) = state.runtime() {
                    agy.cancel();
                    // Keep a following paste separate from the standalone Escape,
                    // as in send --interrupt.
                    tokio::time::sleep(INTERRUPT_SETTLE).await;
                    let current = state.detailed_state.lock().unwrap().clone();
                    if matches!(
                        current,
                        libslop::PaneDetailedState::BusyProcessing
                            | libslop::PaneDetailedState::BusyToolUse
                            | libslop::PaneDetailedState::BusySubagent
                    ) {
                        set_pane_detailed_state(
                            config,
                            &pane_id,
                            &libslop::PaneDetailedState::Ready,
                            Some(&current),
                            event_tx,
                            panes,
                        )
                        .await;
                    }
                }
            } else if let Err(e) = send_interrupt_keys(config, &pane_id).await {
                return e;
            }

            libslop::ResponseBody::Interrupted { pane_id }
        }

        libslop::RequestBody::Tag {
            pane_id,
            tag,
            remove,
        } => {
            if let Some((provider, ext_id)) = libslop::parse_provider_pane_id(&pane_id) {
                return match providers.tag(provider, ext_id, &tag, remove).await {
                    Ok(()) if remove => libslop::ResponseBody::Untagged { pane_id, tag },
                    Ok(()) => libslop::ResponseBody::Tagged { pane_id, tag },
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            if !managed_panes.contains(&pane_id) {
                return libslop::ResponseBody::Error {
                    message: format!("pane {} is not managed by slopd", pane_id),
                };
            }
            let option_name = match libslop::tag_option_name(&tag) {
                Ok(name) => name,
                Err(e) => return libslop::ResponseBody::Error { message: e },
            };
            if remove {
                match tmux_unset_pane_option(config, &pane_id, &option_name).await {
                    Ok(s) if s.success() => {
                        if let Some(state) = panes.get(&pane_id) {
                            state.identity.lock().unwrap().tags.retain(|t| t != &tag);
                        }
                        libslop::ResponseBody::Untagged { pane_id, tag }
                    }
                    Ok(s) => libslop::ResponseBody::Error {
                        message: format!("tmux exited with {}", s),
                    },
                    Err(e) => libslop::ResponseBody::Error {
                        message: e.to_string(),
                    },
                }
            } else {
                match tmux_set_pane_option(config, &pane_id, &option_name, "1").await {
                    Ok(s) if s.success() => {
                        if let Some(state) = panes.get(&pane_id) {
                            let mut identity = state.identity.lock().unwrap();
                            if !identity.tags.contains(&tag) {
                                identity.tags.push(tag.clone());
                            }
                        }
                        libslop::ResponseBody::Tagged { pane_id, tag }
                    }
                    Ok(s) => libslop::ResponseBody::Error {
                        message: format!("tmux exited with {}", s),
                    },
                    Err(e) => libslop::ResponseBody::Error {
                        message: e.to_string(),
                    },
                }
            }
        }

        libslop::RequestBody::Tags { pane_id } => {
            if let Some((provider, ext_id)) = libslop::parse_provider_pane_id(&pane_id) {
                return match providers.tags(provider, ext_id).await {
                    Ok(tags) => libslop::ResponseBody::Tags { pane_id, tags },
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            let output = tmux(config)
                .args(["show-options", "-t", &pane_id, "-p"])
                .output()
                .await;
            match output {
                Err(e) => libslop::ResponseBody::Error {
                    message: e.to_string(),
                },
                Ok(out) if !out.status.success() => {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    libslop::ResponseBody::Error { message: stderr }
                }
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    let tags: Vec<String> = stdout
                        .lines()
                        .filter_map(|line| {
                            let opt = line.split_whitespace().next()?;
                            opt.strip_prefix(libslop::TAG_OPTION_PREFIX)
                                .map(|t| t.to_string())
                        })
                        .collect();
                    libslop::ResponseBody::Tags { pane_id, tags }
                }
            }
        }

        libslop::RequestBody::LeaseAcquire {
            scope,
            ttl_secs,
            grace_secs,
            expiry_policy,
        } => {
            if scope.is_empty() || scope.len() > 256 {
                return libslop::ResponseBody::Error {
                    message: "lease scope must contain 1 to 256 bytes".into(),
                };
            }
            if ttl_secs == 0 || ttl_secs > 86_400 {
                return libslop::ResponseBody::Error {
                    message: "lease TTL must be between 1 and 86400 seconds".into(),
                };
            }
            if grace_secs > 604_800 {
                return libslop::ResponseBody::Error {
                    message: "lease grace must not exceed 604800 seconds".into(),
                };
            }
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let mut registry = leases.lock().unwrap();
            let generation = registry
                .get(&scope)
                .map_or(1, |lease| lease.grant.generation.saturating_add(1));
            let lease = libslop::LeaseGrant {
                lease_id: uuid::Uuid::new_v4().to_string(),
                scope: scope.clone(),
                generation,
                ttl_secs,
                expires_at: now.saturating_add(ttl_secs),
                grace_secs,
                expiry_policy,
            };
            registry.insert(
                scope,
                LeaseState {
                    grant: lease.clone(),
                    released: false,
                },
            );
            drop(registry);
            libslop::ResponseBody::LeaseGranted { lease }
        }

        libslop::RequestBody::LeaseRenew {
            lease_id,
            generation,
        } => {
            let grant = {
                let mut registry = leases.lock().unwrap();
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let Some(lease) = registry.values_mut().find(|lease| {
                    !lease.released
                        && lease.grant.expires_at >= now
                        && lease.grant.lease_id == lease_id
                        && lease.grant.generation == generation
                }) else {
                    return libslop::ResponseBody::Error {
                        message: "lease expired, was released, or was superseded".into(),
                    };
                };
                lease.grant.expires_at = now.saturating_add(lease.grant.ttl_secs);
                lease.grant.clone()
            };
            refresh_attached_lease_tags(config, panes, &grant).await;
            libslop::ResponseBody::LeaseRenewed {
                expires_at: grant.expires_at,
            }
        }

        libslop::RequestBody::LeaseRelease {
            lease_id,
            generation,
        } => {
            let grant = {
                let mut registry = leases.lock().unwrap();
                let Some(lease) = registry.values_mut().find(|lease| {
                    !lease.released
                        && lease.grant.lease_id == lease_id
                        && lease.grant.generation == generation
                }) else {
                    return libslop::ResponseBody::Error {
                        message: "lease was released, superseded, or does not exist".into(),
                    };
                };
                lease.released = true;
                lease.grant.expires_at = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                lease.grant.clone()
            };
            refresh_attached_lease_tags(config, panes, &grant).await;
            libslop::ResponseBody::LeaseReleased
        }

        libslop::RequestBody::LeaseAttach {
            pane_id,
            lease_id,
            generation,
        } => {
            if !managed_panes.contains(&pane_id) {
                return libslop::ResponseBody::Error {
                    message: format!("pane {pane_id} is not managed by slopd"),
                };
            }
            let grant = {
                let registry = leases.lock().unwrap();
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let Some(lease) = registry.values().find(|lease| {
                    !lease.released
                        && lease.grant.expires_at >= now
                        && lease.grant.lease_id == lease_id
                        && lease.grant.generation == generation
                }) else {
                    return libslop::ResponseBody::Error {
                        message: "lease expired, was released, or was superseded".into(),
                    };
                };
                lease.grant.clone()
            };
            match replace_lease_tags(config, panes, &pane_id, &grant).await {
                Ok(()) => libslop::ResponseBody::LeaseAttached { pane_id },
                Err(message) => libslop::ResponseBody::Error { message },
            }
        }

        libslop::RequestBody::Ps => {
            let provider_panes = providers.list_all_panes().await;
            match list_panes(config, managed_panes, Some(panes)).await {
                Ok(mut pane_infos) => {
                    // Opportunistically refresh each pane's identity snapshot from
                    // this fresh listing — the pane title (which only tmux knows,
                    // set by the agent after spawn) and a session-id/cwd backstop.
                    // `ps` is the natural refresh point; it keeps the eventual death
                    // record's title current without any extra tmux round-trips.
                    for info in &pane_infos {
                        if let Some(state) = panes.get(&info.pane_id) {
                            let mut id = state.identity.lock().unwrap();
                            if info.pane_title.is_some() {
                                id.title = info.pane_title.clone();
                            }
                            if id.session_id.is_none() {
                                id.session_id = info.session_id.clone();
                            }
                            if id.working_dir.is_none() {
                                id.working_dir = info.working_dir.clone();
                            }
                            id.account = Some(info.account.clone());
                            id.tags = info.tags.clone();
                        }
                    }
                    pane_infos.extend(provider_panes);
                    libslop::ResponseBody::Ps { panes: pane_infos }
                }
                Err(e) => libslop::ResponseBody::Error { message: e },
            }
        }

        libslop::RequestBody::Backup => {
            let _guard = recovery.operation.lock().await;
            // A manual checkpoint explicitly chooses the current live set over
            // an older pending restore point.
            match backup_panes(config, managed_panes, lifecycle, &[]).await {
                Ok(count) => {
                    let pending = recovery.pending.lock().unwrap().take();
                    if let Some(pending) = pending
                        && let Err(e) = lifecycle.resolve_restore(&pending.source, "backup")
                    {
                        warn!("backup: failed to resolve old restore point: {e}");
                    }
                    libslop::ResponseBody::BackedUp { count }
                }
                Err(message) => libslop::ResponseBody::Error { message },
            }
        }

        libslop::RequestBody::Restore { tags } => {
            let _guard = recovery.operation.lock().await;
            // Prefer the unresolved pre-reboot checkpoint. With no pending
            // generation, use the latest checkpoint so backup→kill→restore
            // retains its historical behavior.
            let pending = recovery.pending.lock().unwrap().clone();
            let (source, mut manifest, parents) = match pending {
                Some(pending) => (pending.source, pending.panes, Some(pending.parents)),
                None => match lifecycle.manual_restore_source() {
                    Ok(Some((source, manifest))) => (source, manifest, None),
                    Ok(None) => return libslop::ResponseBody::Restored { restored: 0 },
                    Err(message) => return libslop::ResponseBody::Error { message },
                },
            };
            for pane in &mut manifest {
                for tag in &tags {
                    if !pane.tags.contains(tag) {
                        pane.tags.push(tag.clone());
                    }
                }
            }
            let batch = restore_panes(
                config,
                managed_panes,
                panes,
                event_tx,
                pane_registered,
                session_lock,
                lifecycle,
                Some(&source),
                manifest,
                parents,
                &[],
            )
            .await;
            let result = batch.confirm(config, managed_panes, panes).await;
            panes.continue_restored(config, &source, &result.targets);
            match recovery
                .finish(
                    config,
                    managed_panes,
                    lifecycle,
                    source,
                    result,
                    "manual_restore",
                )
                .await
            {
                Ok(restored) => libslop::ResponseBody::Restored { restored },
                Err(message) => libslop::ResponseBody::Error { message },
            }
        }

        libslop::RequestBody::Graveyard {
            boot,
            limit,
            filter,
            cursor,
        } => {
            let include_providers = boot.is_none() && cursor.is_none();
            let provider_entries = if include_providers {
                providers.list_closed_all(limit, &filter).await
            } else {
                Vec::new()
            };
            match lifecycle.graveyard_page(boot, limit, &filter, cursor.as_deref()) {
                Ok((mut entries, next_cursor)) => {
                    if !provider_entries.is_empty() {
                        entries.extend(provider_entries);
                        entries.sort_by_key(|entry| std::cmp::Reverse(entry.destroyed_at));
                        if next_cursor.is_none() && entries.len() > limit {
                            entries.truncate(limit);
                        }
                    }
                    libslop::ResponseBody::Graveyard {
                        entries,
                        next_cursor,
                    }
                }
                Err(message) => libslop::ResponseBody::Error { message },
            }
        }

        libslop::RequestBody::Revive {
            tags,
            provider_options,
            target,
            boot,
            env,
        } => {
            if let Some((provider, ext_target)) =
                target.as_deref().and_then(libslop::parse_provider_pane_id)
            {
                return match providers
                    .recover(provider, ext_target, env, provider_options)
                    .await
                {
                    Ok((pane_id, grave_id)) => {
                        if let Err(message) =
                            add_pane_tags(config, panes, providers, &pane_id, &tags).await
                        {
                            return libslop::ResponseBody::Error { message };
                        }
                        libslop::ResponseBody::Revived { pane_id, grave_id }
                    }
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            let _guard = recovery.operation.lock().await;
            if let Err(message) =
                refresh_or_recreate_lifecycle_generation(config, session_lock, lifecycle).await
            {
                return libslop::ResponseBody::Error { message };
            }
            let mut grave = match lifecycle.select_grave(target.as_deref(), boot) {
                Ok(grave) => grave,
                Err(message) => return libslop::ResponseBody::Error { message },
            };
            for tag in &tags {
                if !grave.pane.tags.contains(tag) {
                    grave.pane.tags.push(tag.clone());
                }
            }
            let Some(session_id) = grave.pane.session_id.as_deref() else {
                return libslop::ResponseBody::Error {
                    message: format!("grave {} has no resumable backend session", grave.grave_id),
                };
            };

            let env = match merge_spawn_env(config, env) {
                Ok(env) => env,
                Err(message) => return libslop::ResponseBody::Error { message },
            };
            let pending = recovery.pending.lock().unwrap().clone().filter(|p| {
                p.panes
                    .iter()
                    .any(|pane| pane.session_id.as_deref() == Some(session_id))
            });
            // Use the same deduplication and readiness checks for a revived
            // session, including one that is already running.
            let batch = restore_panes(
                config,
                managed_panes,
                panes,
                event_tx,
                pane_registered,
                session_lock,
                lifecycle,
                None,
                vec![grave.pane.clone()],
                pending.as_ref().map(|p| p.parents.clone()),
                &env,
            )
            .await;
            let result = batch.confirm(config, managed_panes, panes).await;
            let Some(pane_id) = result.targets.first().map(|target| target.id.clone()) else {
                return libslop::ResponseBody::Error {
                    message: format!(
                        "failed to revive grave {} (session {})",
                        grave.grave_id, session_id
                    ),
                };
            };
            if let Err(message) = add_pane_tags(config, panes, providers, &pane_id, &tags).await {
                return libslop::ResponseBody::Error { message };
            }
            if let Err(message) = lifecycle.record_revived(&grave.grave_id, &pane_id) {
                return libslop::ResponseBody::Error { message };
            }
            // Reviving the last missing conversation also completes a
            // partial reboot recovery and lets automatic backups resume.
            if let Some(mut pending) = pending {
                pending
                    .panes
                    .retain(|p| p.session_id.as_deref() != Some(session_id));
                if pending.panes.is_empty() {
                    if let Err(e) = recovery
                        .finish(
                            config,
                            managed_panes,
                            lifecycle,
                            pending.source,
                            result,
                            "revive",
                        )
                        .await
                    {
                        warn!("backup: {e}");
                    }
                } else {
                    *recovery.pending.lock().unwrap() = Some(pending);
                }
            }
            libslop::ResponseBody::Revived {
                pane_id,
                grave_id: grave.grave_id,
            }
        }

        libslop::RequestBody::ReadTranscript {
            pane_id,
            before_cursor,
            limit,
        } => {
            if let Some((provider, ext_id)) = libslop::parse_provider_pane_id(&pane_id) {
                return match providers
                    .read_transcript(provider, ext_id, before_cursor, limit)
                    .await
                {
                    Ok(records) => libslop::ResponseBody::TranscriptPage { records },
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            if !managed_panes.contains(&pane_id) {
                return libslop::ResponseBody::Error {
                    message: format!("pane {} is not managed by slopd", pane_id),
                };
            }
            if let Some(state) = panes.get(&pane_id)
                && let Some(result) = state.runtime().transcript(&pane_id).await
            {
                return match result {
                    Ok(mut records) => {
                        if let Some(before) = before_cursor {
                            records.retain(|record| {
                                record.cursor.is_some_and(|cursor| cursor < before)
                            });
                        }
                        if limit > 0 && records.len() > limit as usize {
                            records = records.split_off(records.len() - limit as usize);
                        }
                        libslop::ResponseBody::TranscriptPage { records }
                    }
                    Err(message) => libslop::ResponseBody::Error { message },
                };
            }
            let transcript_path = panes
                .get(&pane_id)
                .and_then(|state| state.transcript_path.lock().unwrap().clone());

            match transcript_path {
                None => libslop::ResponseBody::TranscriptPage { records: vec![] },
                Some(path) => {
                    let path = std::path::PathBuf::from(&path);
                    let effective_before = match before_cursor {
                        Some(c) => c,
                        None => tokio::fs::metadata(&path)
                            .await
                            .map(|m| m.len())
                            .unwrap_or(0),
                    };
                    let backend = panes
                        .get(&pane_id)
                        .map(|state| state.runtime().backend())
                        .unwrap_or(libslop::Backend::Claude);
                    match read_transcript_before(&path, effective_before, limit, backend).await {
                        Ok((records, _at_beginning)) => {
                            let codex_failure = panes
                                .get(&pane_id)
                                .and_then(|state| *state.codex_failure.lock().unwrap());
                            let records = records
                                .into_iter()
                                .map(|(cursor, event_type, mut payload)| {
                                    // A newly appended failure can be read before
                                    // the tailer has classified it. Keep that
                                    // outcome unknown until its disposition is
                                    // available instead of reporting it terminal.
                                    if event_type == "turn_failed"
                                        && let Some(failure) = codex_failure
                                        && failure.cursor == cursor
                                    {
                                        annotate_retry(&mut payload, failure.retry_schedule);
                                    }
                                    libslop::Record {
                                        cursor: Some(cursor),
                                        source: "transcript".to_string(),
                                        event_type,
                                        pane_id: Some(pane_id.clone()),
                                        payload,
                                    }
                                })
                                .collect();
                            libslop::ResponseBody::TranscriptPage { records }
                        }
                        Err(e) => libslop::ResponseBody::Error {
                            message: e.to_string(),
                        },
                    }
                }
            }
        }

        libslop::RequestBody::Subscribe { .. }
        | libslop::RequestBody::SubscribeTranscript { .. }
        | libslop::RequestBody::Unsubscribe { .. } => {
            // Handled in handle_connection before reaching here.
            unreachable!(
                "Subscribe/SubscribeTranscript/Unsubscribe should be handled before handle_request"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_id_sort_orders_numerically_then_unparseable_last() {
        let mut ids = vec!["%83", "%9", "%60", "weird", "%100", "%7"];
        ids.sort_by_key(|id| pane_id_sort_key(id));
        // %9 before %60/%83/%100 (numeric, not lexicographic); non-%N sorts last.
        assert_eq!(ids, vec!["%7", "%9", "%60", "%83", "%100", "weird"]);
    }

    #[test]
    fn extract_resume_target_recognizes_every_spelling() {
        let id = "ses_0e54cad77ffeghO0xI5t1A27d2";
        // Uniform --resume (Claude-native), plus opencode's -s / --session, and
        // the --flag=<id> forms all yield the id.
        for args in [
            vec!["--resume".to_string(), id.to_string()],
            vec!["-s".to_string(), id.to_string()],
            vec!["--session".to_string(), id.to_string()],
            vec![format!("--resume={id}")],
            vec![format!("--session={id}")],
            vec![format!("-s={id}")],
        ] {
            assert_eq!(
                extract_resume_target(&args).as_deref(),
                Some(id),
                "args: {:?}",
                args
            );
        }
        // No resume flag → None; a flag with no value → None.
        assert_eq!(
            extract_resume_target(&["--port".to_string(), "8080".to_string()]),
            None
        );
        assert_eq!(extract_resume_target(&["--resume".to_string()]), None);
    }

    #[test]
    fn strip_resume_flags_removes_flag_and_value_preserving_the_rest() {
        let id = "ses_abc";
        // Two-token form: both the flag and its value are dropped; the rest stays.
        let out = strip_resume_flags(vec![
            "--resume".to_string(),
            id.to_string(),
            "--port".to_string(),
            "0".to_string(),
        ]);
        assert_eq!(out, vec!["--port".to_string(), "0".to_string()]);
        // -s and --session forms, and the --flag=<id> forms, are all stripped.
        assert_eq!(
            strip_resume_flags(vec!["-s".to_string(), id.to_string()]),
            Vec::<String>::new()
        );
        assert_eq!(
            strip_resume_flags(vec![format!("--session={id}")]),
            Vec::<String>::new()
        );
        // Nothing to strip → unchanged.
        assert_eq!(
            strip_resume_flags(vec!["--agent".to_string(), "build".to_string()]),
            vec!["--agent".to_string(), "build".to_string()],
        );
    }

    fn policy(max_attempts: u32, initial_backoff_ms: u64, max_backoff_ms: u64) -> BackoffPolicy {
        BackoffPolicy {
            max_attempts,
            initial_backoff_ms,
            max_backoff_ms: Some(max_backoff_ms),
        }
    }

    fn uncapped_policy(max_attempts: u32, initial_backoff_ms: u64) -> BackoffPolicy {
        BackoffPolicy {
            max_attempts,
            initial_backoff_ms,
            max_backoff_ms: None,
        }
    }

    #[test]
    fn backoff_delay_doubles_then_caps() {
        let p = policy(10, 100, 1000);
        assert_eq!(p.delay_ms(1), 100); // 100 * 2^0
        assert_eq!(p.delay_ms(2), 200); // 100 * 2^1
        assert_eq!(p.delay_ms(3), 400); // 100 * 2^2
        assert_eq!(p.delay_ms(4), 800); // 100 * 2^3
        assert_eq!(p.delay_ms(5), 1000); // 1600 capped at 1000
        assert_eq!(p.delay_ms(6), 1000); // stays capped
    }

    #[test]
    fn backoff_delay_uncapped_keeps_doubling() {
        // With no cap (the default), the delay doubles every attempt forever.
        let p = uncapped_policy(20, 1000);
        assert_eq!(p.delay_ms(1), 1000); // 1s
        assert_eq!(p.delay_ms(2), 2000); // 2s
        assert_eq!(p.delay_ms(5), 16_000); // 16s
        assert_eq!(p.delay_ms(11), 1_024_000); // ~17m, no ceiling
    }

    #[test]
    fn backoff_delay_does_not_overflow_on_huge_attempt() {
        // A pathological streak must not panic via shift/mul overflow.
        // Capped: saturates to the ceiling.
        let p = policy(u32::MAX, 1000, 30_000);
        assert_eq!(p.delay_ms(u32::MAX), 30_000);
        assert_eq!(p.delay_ms(1_000_000), 30_000);
        // Uncapped: saturates u64 rather than panicking.
        let p = uncapped_policy(u32::MAX, 1000);
        assert_eq!(p.delay_ms(u32::MAX), u64::MAX);
    }

    #[test]
    fn retry_next_increments_attempt_until_cap_then_stops() {
        let p = policy(2, 100, 1000);
        let now = tokio::time::Instant::now();

        // First failure → attempt 1.
        let s1 = RetryState::next(None, &p, now).expect("attempt 1 should schedule");
        assert_eq!(s1.attempt_count, 1);
        assert_eq!(
            s1.next_send_at,
            now + tokio::time::Duration::from_millis(100)
        );

        // Second failure → attempt 2 (still within cap of 2).
        let s2 = RetryState::next(Some(&s1), &p, now).expect("attempt 2 should schedule");
        assert_eq!(s2.attempt_count, 2);
        assert_eq!(
            s2.next_send_at,
            now + tokio::time::Duration::from_millis(200)
        );

        // Third failure → attempt 3 exceeds cap → give up.
        assert!(
            RetryState::next(Some(&s2), &p, now).is_none(),
            "attempt 3 must exceed max_attempts=2 and return None"
        );
    }

    #[test]
    fn retry_next_with_zero_max_attempts_never_schedules() {
        let p = policy(0, 100, 1000);
        assert!(RetryState::next(None, &p, tokio::time::Instant::now()).is_none());
    }

    #[test]
    fn retry_matches_only_its_own_scheduled_attempt() {
        let now = tokio::time::Instant::now();
        let at = now + tokio::time::Duration::from_millis(100);
        let s = RetryState {
            attempt_count: 1,
            next_send_at: at,
        };
        assert!(s.matches(1, at), "must match its own (attempt, time)");
        assert!(!s.matches(2, at), "different attempt must not match");
        assert!(
            !s.matches(1, now),
            "different scheduled time must not match"
        );
    }

    #[test]
    fn parse_list_panes_separates_live_and_dead() {
        // Live panes report pane_dead=0 (status field empty); a dead pane reports
        // pane_dead=1 and its exit code in pane_dead_status.
        let out = "%26 0 \n%27 1 1\n%28 1 37\n";
        let (present, dead) = parse_list_panes(out);
        assert!(present.contains("%26") && present.contains("%27") && present.contains("%28"));
        // Dead panes are still listed (present), but also recorded with status.
        assert_eq!(dead.len(), 2);
        assert_eq!(dead.get("%27"), Some(&Some(1)));
        assert_eq!(dead.get("%28"), Some(&Some(37)));
        assert!(
            !dead.contains_key("%26"),
            "a live pane must not be marked dead"
        );
    }

    #[test]
    fn parse_list_panes_tolerates_blank_and_missing_status() {
        // Blank lines are skipped; a dead pane with no parsable status maps to None.
        let (present, dead) = parse_list_panes("\n%1 1\n  \n");
        assert_eq!(present.len(), 1);
        assert_eq!(dead.get("%1"), Some(&None));
    }

    #[test]
    fn dead_pane_output_tail_strips_padding_and_footer() {
        // capture-pane returns the error, blank padding, then tmux's own footer.
        let captured = "claude: cannot start\nfatal: bad config\n\n\n\nPane is dead (status 1, Fri Jun 19 18:54:16 2026)";
        let tail = dead_pane_output_tail(captured);
        assert_eq!(tail, "claude: cannot start\nfatal: bad config");
    }

    #[test]
    fn dead_pane_output_tail_empty_when_only_blanks_and_footer() {
        let captured = "\n\n\nPane is dead (status 0, Fri Jun 19 18:54:16 2026)\n\n";
        assert_eq!(dead_pane_output_tail(captured), "");
    }

    #[test]
    fn dead_pane_output_tail_keeps_last_lines_when_long() {
        // More than MAX_LINES (40) lines: only the most recent are kept.
        let captured: String = (0..100).map(|i| format!("line{}\n", i)).collect();
        let tail = dead_pane_output_tail(&captured);
        assert!(tail.ends_with("line99"));
        assert!(!tail.contains("line0\n"), "oldest lines should be dropped");
        assert!(tail.contains("line99") && tail.contains("line60"));
    }

    #[test]
    fn backend_policy_keeps_protocol_quirks_at_the_boundary() {
        assert!(!libslop::Backend::Claude.driver_owns_initial_state());
        assert!(!libslop::Backend::Codex.driver_owns_initial_state());
    }

    #[test]
    fn codex_subagent_start_does_not_replace_the_main_transcript() {
        let payload = serde_json::json!({
            "transcript_path": "/sessions/subagent.jsonl",
        });
        assert_eq!(
            hook_transcript_path(libslop::Backend::Codex, "SubagentStart", &payload,),
            None,
        );
        assert_eq!(
            hook_transcript_path(libslop::Backend::Codex, "SubagentStop", &payload),
            Some("/sessions/subagent.jsonl"),
        );
        assert_eq!(
            hook_transcript_path(libslop::Backend::Claude, "SubagentStart", &payload),
            Some("/sessions/subagent.jsonl"),
        );
    }

    fn hook_belongs_to_bound_session(
        backend: libslop::Backend,
        bound: Option<&str>,
        event: &str,
        payload: &serde_json::Value,
    ) -> bool {
        accepts_session_hook(backend, bound, event, payload, &PaneState::new())
    }

    #[test]
    fn codex_ignores_lifecycle_hooks_from_a_nested_maintenance_session() {
        let main = "main-session";
        let helper_start = serde_json::json!({
            "session_id": "memory-helper",
            "transcript_path": null,
            "cwd": "/codex/memories",
        });
        let helper_stop = serde_json::json!({
            "session_id": "memory-helper",
            "transcript_path": null,
        });
        for event in ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd"] {
            let payload = if event == "SessionStart" {
                &helper_start
            } else {
                &helper_stop
            };
            assert!(!hook_belongs_to_bound_session(
                libslop::Backend::Codex,
                Some(main),
                event,
                payload,
            ));
        }

        let main_stop = serde_json::json!({"session_id": main});
        assert!(hook_belongs_to_bound_session(
            libslop::Backend::Codex,
            Some(main),
            "Stop",
            &main_stop,
        ));
        let legitimate_rebind = serde_json::json!({
            "session_id": "next-main-session",
            "transcript_path": "/sessions/next-main-session.jsonl",
        });
        assert!(hook_belongs_to_bound_session(
            libslop::Backend::Codex,
            Some(main),
            "SessionStart",
            &legitimate_rebind,
        ));
        assert!(hook_belongs_to_bound_session(
            libslop::Backend::Claude,
            Some(main),
            "Stop",
            &helper_stop,
        ));
    }

    #[test]
    fn codex_child_hooks_cannot_bind_or_change_the_parent() {
        let mut payload = serde_json::json!({
            "session_id": "root-session",
            "agent_id": "child-session",
            "transcript_path": "/sessions/child.jsonl",
        });
        for bound in [None, Some("root-session")] {
            for event in [
                "SessionStart",
                "UserPromptSubmit",
                "PreToolUse",
                "PostToolUse",
                "PermissionRequest",
                "StopFailure",
                "Stop",
                "SessionEnd",
            ] {
                assert!(
                    !hook_belongs_to_bound_session(libslop::Backend::Codex, bound, event, &payload),
                    "{event} with {bound:?}"
                );
            }
            for event in ["SubagentStart", "SubagentStop"] {
                assert!(hook_belongs_to_bound_session(
                    libslop::Backend::Codex,
                    bound,
                    event,
                    &payload
                ));
            }
        }
        payload["agent_id"] = serde_json::json!("root-session");
        assert!(hook_belongs_to_bound_session(
            libslop::Backend::Codex,
            Some("root-session"),
            "PreToolUse",
            &payload
        ));
    }

    #[test]
    fn agy_subagent_and_foreign_hooks_cannot_bind_or_change_the_parent() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let brain = dir.path().join(".gemini/antigravity-cli/brain");
        let parent_tp = brain
            .join("main-conv/.system_generated/logs/transcript_full.jsonl")
            .to_string_lossy()
            .into_owned();
        let child_tp = brain
            .join("sub-conv/.system_generated/logs/transcript_full.jsonl")
            .to_string_lossy()
            .into_owned();
        let next_tp = brain
            .join("next-conv/.system_generated/logs/transcript_full.jsonl")
            .to_string_lossy()
            .into_owned();

        let subagent_payload = serde_json::json!({
            "session_id": "sub-conv",
            "conversationId": "sub-conv",
            "parentConversationId": "main-conv",
            "rootConversationId": "main-conv",
            "transcript_path": child_tp,
        });
        for bound in [None, Some("main-conv")] {
            for event in [
                "SessionStart",
                "PreInvocation",
                "PostInvocation",
                "PreToolUse",
                "PostToolUse",
                "Stop",
                "StopFailure",
                "StopCancelled",
            ] {
                assert!(
                    !hook_belongs_to_bound_session(
                        libslop::Backend::Agy,
                        bound,
                        event,
                        &subagent_payload,
                    ),
                    "agy subagent {event} must be rejected with bound={bound:?}"
                );
            }
        }

        // Legacy subagent payload (no parent/root fields) registered on disk under main-conv.
        let reg_dir = brain.join("main-conv/.system_generated/subagents");
        std::fs::create_dir_all(&reg_dir).unwrap();
        std::fs::write(
            reg_dir.join("sub-conv.json"),
            r#"{"conversationId":"sub-conv"}"#,
        )
        .unwrap();
        let legacy_subagent = serde_json::json!({
            "session_id": "sub-conv",
            "transcript_path": child_tp,
        });
        assert!(!hook_belongs_to_bound_session(
            libslop::Backend::Agy,
            Some("main-conv"),
            "SessionStart",
            &legacy_subagent,
        ));
        assert!(!hook_belongs_to_bound_session(
            libslop::Backend::Agy,
            Some("main-conv"),
            "Stop",
            &legacy_subagent,
        ));

        // Foreign non-SessionStart hooks from another conversation cannot flip parent state.
        let foreign_stop = serde_json::json!({
            "session_id": "other-conv",
            "rootConversationId": "other-conv",
            "transcript_path": next_tp,
        });
        for event in ["PreInvocation", "PreToolUse", "PostInvocation", "Stop"] {
            assert!(!hook_belongs_to_bound_session(
                libslop::Backend::Agy,
                Some("main-conv"),
                event,
                &foreign_stop,
            ));
        }
        // Foreign SessionStart without a transcript cannot rebind.
        let no_transcript_start = serde_json::json!({
            "session_id": "helper-conv",
            "rootConversationId": "helper-conv",
        });
        assert!(!hook_belongs_to_bound_session(
            libslop::Backend::Agy,
            Some("main-conv"),
            "SessionStart",
            &no_transcript_start,
        ));

        // Legitimate main-conversation hooks and top-level /new SessionStart are allowed.
        let main_hook = serde_json::json!({
            "session_id": "main-conv",
            "rootConversationId": "main-conv",
            "transcript_path": parent_tp,
        });
        assert!(hook_belongs_to_bound_session(
            libslop::Backend::Agy,
            Some("main-conv"),
            "Stop",
            &main_hook,
        ));
        let new_top_level = serde_json::json!({
            "session_id": "next-conv",
            "rootConversationId": "next-conv",
            "transcript_path": next_tp,
        });
        assert!(hook_belongs_to_bound_session(
            libslop::Backend::Agy,
            Some("main-conv"),
            "SessionStart",
            &new_top_level,
        ));
    }

    #[tokio::test]
    async fn transcript_window_stops_at_a_complete_page_and_keeps_byte_cursors() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        let mut data = String::from("1\n");
        data.push_str(&format!("\"{}\"\n", "λ".repeat(130_000)));
        let boundary = data.len() as u64;
        data.push_str("2\n");
        data.push_str(&" ".repeat(64 * 1024 - 4));
        data.push('\n');
        let last = data.len() as u64;
        data.push('3');
        std::fs::write(&path, &data).unwrap();

        // The first matching record starts exactly at the 64 KiB boundary.
        let (recent, len) = read_transcript_window(&path, None, 2, |pos, value| {
            assert!(pos >= boundary, "decoded older history unnecessarily");
            Some((pos, value.as_u64()?))
        })
        .await
        .unwrap();
        assert_eq!(len, data.len() as u64);
        assert_eq!(recent, [(boundary, 2), (last, 3)]);

        // A filtered record spans multiple ranges. A cursor inside a line
        // includes that line, while a cursor at its start excludes it.
        for (before, expected) in [
            (0, vec![]),
            (boundary, vec![(0, 1)]),
            (boundary + 1, vec![(0, 1), (boundary, 2)]),
            (last, vec![(0, 1), (boundary, 2)]),
            (u64::MAX, vec![(0, 1), (boundary, 2), (last, 3)]),
        ] {
            let (page, _) = read_transcript_window(&path, Some(before), 10, |pos, value| {
                Some((pos, value.as_u64()?))
            })
            .await
            .unwrap();
            assert_eq!(page, expected);
        }
        let (all, _) = read_transcript_window(&path, None, 4, |pos, _| Some(pos))
            .await
            .unwrap();
        assert_eq!(all, [0, 2, boundary, last]);
    }

    #[tokio::test]
    async fn resumed_codex_tail_starts_after_the_saved_history() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        let message = |text: &str| {
            format!(
                "{}\n",
                serde_json::json!({
                    "type": "response_item",
                    "payload": {"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}
                })
            )
        };
        let old = message("old turn");
        let offset = old.len() as u64;
        std::fs::write(&path, old + &message("first new turn")).unwrap();
        let panes = PaneMap::new();
        let state = panes.get_or_insert("%0");
        state.set_runtime(PaneRuntime::Codex(CodexState));
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let cancel = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(tail_transcript(
            TranscriptTail {
                path,
                offset,
                cancel: cancel.clone(),
            },
            "%0".to_string(),
            state,
            Arc::new(libslop::SlopdConfig::default()),
            panes,
            Arc::new(tx),
        ));
        let event = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        cancel.cancel();
        task.await.unwrap();
        assert_eq!(event.cursor, Some(offset));
        assert!(event.payload.to_string().contains("first new turn"));
    }

    #[tokio::test]
    async fn historical_codex_records_cannot_cancel_a_live_retry() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let path = dir.path().join("history.jsonl");
        std::fs::write(&path, concat!(
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n",
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\",\"error\":{\"codex_error_info\":\"usage_limit_exceeded\"}}}\n",
            "{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"replay barrier\"}]}}\n",
        )).unwrap();
        let panes = PaneMap::new();
        let state = panes.get_or_insert("%0");
        state.set_runtime(PaneRuntime::Codex(CodexState));
        let pending =
            RetryState::next(None, &policy(8, 1000, 1000), tokio::time::Instant::now()).unwrap();
        *state.retry_state.lock().unwrap() = Some(pending.clone());
        *state.codex_failure.lock().unwrap() = Some(CodexFailureState {
            cursor: 9999,
            retry_schedule: Some(RetrySchedule {
                attempt: 1,
                delay_ms: 1000,
            }),
        });
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut config = libslop::SlopdConfig::default();
        config.tmux.socket = Some(dir.path().join("nonexistent.sock"));
        let task = tokio::spawn(tail_transcript(
            TranscriptTail {
                path,
                offset: 0,
                cancel: cancel.clone(),
            },
            "%0".to_string(),
            state.clone(),
            Arc::new(config),
            panes,
            Arc::new(tx),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                let event = rx.recv().await.unwrap();
                if event.event_type == "agentMessage" {
                    break;
                }
            }
        })
        .await
        .unwrap();
        cancel.cancel();
        task.await.unwrap();
        assert!(
            state
                .retry_state
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .matches(1, pending.next_send_at)
        );
        let failure = state.codex_failure.lock().unwrap().unwrap();
        assert_eq!(failure.cursor, 9999);
        assert!(failure.retry_schedule.is_some());
    }

    #[tokio::test]
    async fn cancelled_transcript_reader_does_not_replay_buffered_history() {
        let dir = libsloptest::tempfile::tempdir().unwrap();
        let path = dir.path().join("old.jsonl");
        std::fs::write(
            &path,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n",
        )
        .unwrap();
        let panes = PaneMap::new();
        let state = panes.get_or_insert("%0");
        state.set_runtime(PaneRuntime::Codex(CodexState));
        *state.detailed_state.lock().unwrap() = libslop::PaneDetailedState::BusyProcessing;
        let binding = state.session_binding_mutex.lock().await;
        let (tx, mut rx) = tokio::sync::broadcast::channel(16);
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut config = libslop::SlopdConfig::default();
        config.tmux.socket = Some(dir.path().join("nonexistent.sock"));
        let task = tokio::spawn(tail_transcript(
            TranscriptTail {
                path,
                offset: 0,
                cancel: cancel.clone(),
            },
            "%0".to_string(),
            state.clone(),
            Arc::new(config),
            panes,
            Arc::new(tx),
        ));
        tokio::task::yield_now().await;
        cancel.cancel();
        drop(binding);
        tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            *state.detailed_state.lock().unwrap(),
            libslop::PaneDetailedState::BusyProcessing
        );
        assert!(
            rx.try_recv().is_err(),
            "cancelled history must emit no events"
        );
    }

    #[test]
    fn codex_transcript_cannot_override_an_awaiting_input_hook() {
        for record in [
            serde_json::json!({"type":"event_msg","payload":{"type":"task_started"}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"task_complete"}}),
        ] {
            let event = PaneStateEvent::TranscriptRecord {
                backend: libslop::Backend::Codex,
                record_type: "event_msg",
                record: &record,
                active_prompt_id: None,
                grok_unbound_prompt_active: false,
            };
            assert_eq!(
                reduce_pane_state(&libslop::PaneDetailedState::AwaitingInputPermission, &event,),
                None,
            );
        }
    }

    #[test]
    fn prepared_opencode_run_normalizes_resume_arguments() {
        let prepared = PreparedBackendRun::Opencode {
            port: 4321,
            resume_session: Some("session-1".to_string()),
        };
        assert_eq!(prepared.opencode_port(), Some(4321));
        assert_eq!(
            prepared.trailing_args(
                vec![
                    "--resume".to_string(),
                    "old".to_string(),
                    "--flag".to_string()
                ],
                std::path::Path::new("/tmp"),
            ),
            vec!["--flag", "-s", "session-1"],
        );
    }

    #[test]
    fn prepared_codex_run_is_standalone_and_resumes_locally() {
        let prepared = PreparedBackendRun::Codex(PreparedCodexRun {
            resume_session: Some("session-1".to_string()),
        });
        let args = prepared.trailing_args(
            vec![
                "--resume".to_string(),
                "old".to_string(),
                "--flag".to_string(),
            ],
            std::path::Path::new("/work"),
        );
        assert_eq!(
            args,
            vec![
                "-c",
                "check_for_update_on_startup=false",
                "--dangerously-bypass-hook-trust",
                "--no-alt-screen",
                "-C",
                "/work",
                "resume",
                "session-1",
                "--flag",
            ]
        );
        assert!(!args.iter().any(|arg| arg == "--remote"));
    }

    #[test]
    fn prepared_grok_run_forces_private_leader_without_clobbering_session_flags() {
        let prepared = PreparedBackendRun::Grok(PreparedGrokRun {
            session_id: "new-session".to_string(),
            leader_socket: std::path::PathBuf::from("/run/user/1000/grok.sock"),
        });
        let args = prepared.trailing_args(
            vec![
                "--no-leader".to_string(),
                "--leader-socket=/tmp/stale.sock".to_string(),
                "--resume".to_string(),
                "source-session".to_string(),
                "--fork-session".to_string(),
                "--session-id".to_string(),
                "new-session".to_string(),
            ],
            std::path::Path::new("/work"),
        );
        assert_eq!(
            &args[..4],
            [
                "--leader",
                "--leader-socket",
                "/run/user/1000/grok.sock",
                "--no-alt-screen",
            ]
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--resume", "source-session"])
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--session-id", "new-session"])
        );
        assert!(!args.iter().any(|argument| argument == "--no-leader"));
        assert!(!args.iter().any(|argument| argument.contains("stale.sock")));

        let executable = normalized_grok_executable(&libslop::Executable::Array(vec![
            "/opt/grok-wrapper".to_string(),
            "--model".to_string(),
            "grok-code-fast-1".to_string(),
            "--leader-socket=/tmp/configured.sock".to_string(),
            "--no-leader".to_string(),
        ]));
        assert_eq!(executable.program(), "/opt/grok-wrapper");
        assert_eq!(
            executable.args(),
            &["--model".to_string(), "grok-code-fast-1".to_string()]
        );
    }

    #[test]
    fn grok_hook_states_cover_native_cancellation_and_permission_notification() {
        let busy = libslop::PaneDetailedState::BusyProcessing;
        assert_eq!(
            reduce_hook_event(&busy, "StopCancelled", None, false),
            Some(libslop::PaneDetailedState::Ready)
        );
        assert_eq!(
            reduce_hook_event(&busy, "PermissionDenied", None, false),
            Some(libslop::PaneDetailedState::BusyProcessing)
        );
        assert_eq!(
            reduce_hook_event(&busy, "Notification", Some("permission_prompt"), false),
            Some(libslop::PaneDetailedState::AwaitingInputPermission)
        );
    }

    #[test]
    fn subagent_stop_resumes_a_turn_but_never_wakes_a_ready_pane() {
        use libslop::PaneDetailedState as S;
        for current in [S::BusySubagent, S::BusyProcessing, S::BusyToolUse] {
            assert_eq!(
                reduce_hook_event(&current, "SubagentStop", None, false),
                Some(S::BusyProcessing),
                "SubagentStop from {current:?}"
            );
        }
        // Claude's own helper agents: the prompt suggestion and the recap stop
        // after the turn has ended, the summarizer during compaction.
        for current in [S::Ready, S::BusyCompacting] {
            assert_eq!(
                reduce_hook_event(&current, "SubagentStop", None, false),
                None,
                "SubagentStop from {current:?}"
            );
        }
    }

    #[test]
    fn post_compact_returns_to_the_state_compaction_interrupted() {
        use libslop::PaneDetailedState as S;
        assert_eq!(
            reduce_hook_event(&S::BusyCompacting, "PostCompact", None, true),
            Some(S::Ready)
        );
        assert_eq!(
            reduce_hook_event(&S::BusyCompacting, "PostCompact", None, false),
            Some(S::BusyProcessing)
        );
    }

    #[test]
    fn parsed_pane_options_recover_grok_transport_metadata() {
        let parsed = parse_pane_options(
            "@slopd_managed true\n@slopd_backend grok\n@slopd_session_id s1\n@slopd_grok_leader_socket /tmp/grok.sock\n",
        );
        assert_eq!(parsed.backend, Some(libslop::Backend::Grok));
        assert_eq!(parsed.session_id.as_deref(), Some("s1"));
        assert_eq!(
            parsed.grok_leader_socket.as_deref(),
            Some(std::path::Path::new("/tmp/grok.sock"))
        );
    }

    #[test]
    fn pane_runtime_is_explicitly_unbound_until_backend_attaches() {
        let state = PaneState::new();
        assert!(matches!(
            state.runtime(),
            PaneRuntime::Unbound(UnboundState {
                backend: libslop::Backend::Claude,
            })
        ));
        state.mark_unbound_backend(libslop::Backend::Codex);
        assert!(matches!(
            state.runtime().send_transport(),
            SendTransport::Unavailable(libslop::Backend::Codex)
        ));
        state.set_runtime(PaneRuntime::Claude(ClaudeState));
        assert!(matches!(
            state.runtime().send_transport(),
            SendTransport::Tui {
                settle_before_enter: false
            }
        ));
    }
}
