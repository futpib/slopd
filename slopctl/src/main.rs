use clap::{Parser, Subcommand};
use tokio::net::UnixStream;
use tracing::debug;

#[derive(Parser)]
#[command(name = "slopctl", about = "Control a running slopd daemon", version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("GIT_COMMIT"), ")"))]
struct Cli {
    #[arg(short, long, action = clap::ArgAction::Count, help = "Increase log verbosity (-v INFO, -vv DEBUG, -vvv TRACE)")]
    verbose: u8,

    /// Read configuration from this file instead of the default slopctl and
    /// slopd config files. A single file can configure both (each reads only the
    /// keys it knows). Supports `~` and `$VAR` expansion.
    #[arg(long, value_name = "PATH", global = true)]
    config: Option<std::path::PathBuf>,

    /// Connect to this slopd control socket, overriding `[control] socket` in
    /// the selected slopd config and the default
    /// `$XDG_RUNTIME_DIR/slopd/slopd.sock`. Supports `~` and `$VAR` expansion.
    #[arg(long, value_name = "PATH", global = true)]
    socket: Option<std::path::PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show client, configuration, and supported-command information.
    Info {
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Forward an agent lifecycle hook event to slopd (called by agent hooks).
    Hook {
        /// The agent whose hook this is. agy needs a JSON object on stdout, so
        /// `--backend agy` prints `{"decision":"allow"}` for `PreToolUse` and
        /// `{}` for other events.
        #[arg(long, value_parser = ["claude", "opencode", "codex", "grok", "agy"])]
        backend: Option<String>,
        /// Hook event name (e.g. UserPromptSubmit).
        event: String,
    },
    /// Forward a tmux hook event to slopd (called by tmux hooks).
    TmuxHook {
        /// Tmux hook event name (e.g. pane-exited).
        event: String,
        /// Pane ID from the hook (#{hook_pane}), if available.
        pane_id: Option<String>,
    },
    #[command(flatten)]
    Common(libslopctl::CommonCommand),
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();

    let level = libslop::verbosity_to_level(cli.verbose);
    tracing_subscriber::fmt()
        .with_max_level(level)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level.as_str())),
        )
        .with_writer(std::io::stderr)
        .init();

    // Validate filter arguments eagerly before touching the socket.
    if let Command::Common(ref cmd) = cli.command {
        libslopctl::validate_command_filters(cmd).unwrap_or_else(|e| libslopctl::die_err(e));
    }
    if matches!(
        &cli.command,
        Command::Common(
            libslopctl::CommonCommand::Fork { pane_id: None, .. }
                | libslopctl::CommonCommand::Tags { pane_id: None }
        )
    ) && std::env::var("TMUX_PANE").is_err()
    {
        eprintln!("error: <PANE_ID> is required when $TMUX_PANE is not set");
        std::process::exit(2);
    }

    // A single `--config` file (when given) configures both slopctl and the
    // slopd bits read below for the interactive viewer; each struct ignores keys
    // it does not recognize.
    let config_override = cli.config.as_deref().map(libslop::expand_path);
    let config = match &config_override {
        Some(p) => libslop::SlopctlConfig::load_from(p),
        None => libslop::SlopctlConfig::load(),
    };
    let slopd_config = match &config_override {
        Some(p) => libslop::SlopdConfig::load_from(p),
        None => libslop::SlopdConfig::load(),
    };

    let socket_path = cli
        .socket
        .as_deref()
        .map(libslop::expand_path)
        .unwrap_or_else(|| slopd_config.control_socket_path());
    debug!("connecting to {}", socket_path.display());

    if let Command::Info { json } = &cli.command {
        let config_path = config_override
            .clone()
            .unwrap_or_else(libslop::SlopdConfig::config_path);
        let capabilities = [
            "info",
            "status",
            "status_json",
            "accounts",
            "provider_tools",
            "pane_list",
            "run",
            "fork",
            "send",
            "interrupt",
            "kill",
            "listen",
            "wait",
            "transcript_pagination",
            "tags",
            "backup",
            "restore",
            "graveyard",
            "revive",
        ];
        if *json {
            println!(
                "{}",
                serde_json::json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "commit": env!("GIT_COMMIT"),
                    "config_path": config_path.to_string_lossy(),
                    "socket_path": socket_path.to_string_lossy(),
                    "capabilities": capabilities,
                })
            );
        } else {
            println!(
                "slopctl {} ({})",
                env!("CARGO_PKG_VERSION"),
                env!("GIT_COMMIT")
            );
            println!("config: {}", config_path.display());
            println!("socket: {}", socket_path.display());
            println!("capabilities: {}", capabilities.join(", "));
        }
        return;
    }

    // Hook must never exit 2 — that would block the Claude action.
    // Exit 1 on errors (so failures are visible), but never 2.
    if let Command::Hook { event, backend } = cli.command {
        // agy reads a JSON object from every hook, and PreToolUse fails closed
        // (denies the tool call) unless the response has an explicit decision.
        // Its hooks.json is shared with the Antigravity IDE and agy sessions
        // outside slopd, so a hook that cannot reach slopd still answers with a
        // non-blocking JSON object and exits 0 rather than breaking their turns.
        if backend.as_deref() == Some("agy") {
            // A status command's stdout is drawn by agy. Keep it empty.
            if event != "AgyStatus" {
                println!("{}", agy_hook_response(&event));
            }
            let root = std::env::var("ANTIGRAVITY_ROOT_CONVERSATION_ID").ok();
            if let Err(e) = forward_hook(&socket_path, event, root.as_deref()).await {
                eprintln!("slopctl hook: {}", e);
            }
            std::process::exit(0);
        }
        match forward_hook(&socket_path, event, None).await {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("slopctl hook: {}", e);
                std::process::exit(1);
            }
        }
    }

    // tmux-hook is fire-and-forget like hook; exit 1 on errors, never 2.
    if let Command::TmuxHook { event, pane_id } = cli.command {
        let stream = match UnixStream::connect(&socket_path).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!(
                    "slopctl tmux-hook: failed to connect to {}: {}",
                    socket_path.display(),
                    e
                );
                std::process::exit(1);
            }
        };
        let (reader, writer) = stream.into_split();
        let mut client = libslopctl::Client::new(reader, writer);
        match client.tmux_hook(event, pane_id).await {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("slopctl tmux-hook: {}", e);
                std::process::exit(1);
            }
        }
    }

    let stream = UnixStream::connect(&socket_path).await.unwrap_or_else(|e| {
        eprintln!("Failed to connect to {}: {}", socket_path.display(), e);
        std::process::exit(1);
    });

    let (reader, writer) = stream.into_split();
    let mut client = libslopctl::Client::new(reader, writer);
    if let (Ok(pane_id), Ok(tmux), Ok(codex_thread_id)) = (
        std::env::var("TMUX_PANE"),
        std::env::var("TMUX"),
        std::env::var("CODEX_THREAD_ID"),
    ) && !codex_thread_id.is_empty()
    {
        client.set_fork_caller(libslop::ForkCaller {
            pane_id,
            tmux,
            codex_thread_id,
        });
    }

    if let Command::Common(cmd) = cli.command {
        // The interactive viewer attaches to slopd's tmux, so resolve its socket
        // (from slopd's config) and session name to build the default command and
        // expose them as {{socket}} / {{session}} substitutions.
        let socket = slopd_config
            .tmux
            .socket
            .as_deref()
            .map(libslop::expand_path)
            .map(|p| p.to_string_lossy().into_owned());
        let session = slopd_config.tmux.session();
        let command = config.interactive_command(socket.as_deref(), &session);
        let ctx = libslopctl::CommandContext {
            parent_pane_id: std::env::var("TMUX_PANE").ok(),
            fallback_pane_id: std::env::var("TMUX_PANE").ok(),
            interactive: Some(libslopctl::InteractiveRun {
                command,
                run_type: config.run.interactive_type,
                vars: vec![
                    ("socket".to_string(), socket.unwrap_or_default()),
                    ("session".to_string(), session),
                ],
            }),
            // slopctl talks to a local slopd over a Unix socket: same filesystem,
            // so a relative --start-directory resolves against slopctl's cwd.
            local: true,
        };
        libslopctl::execute_command(&mut client, cmd, &ctx)
            .await
            .unwrap_or_else(|e| libslopctl::die_err(e));
    }
}

/// Non-blocking JSON stdout response required by agy for each hook event.
/// `PreToolUse` requires an explicit `"decision"` (an empty `{}` denies the
/// tool call); `"allow"` delegates to the session's normal permission policy.
fn agy_hook_response(event: &str) -> &'static str {
    match event {
        "PreToolUse" => r#"{"decision":"allow"}"#,
        _ => "{}",
    }
}

/// Read a hook payload from stdin and forward it to slopd.
async fn forward_hook(
    socket_path: &std::path::Path,
    event: String,
    agy_root: Option<&str>,
) -> Result<(), String> {
    let mut stdin = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut stdin)
        .map_err(|e| format!("failed to read stdin: {}", e))?;
    let mut payload: serde_json::Value =
        serde_json::from_str(&stdin).map_err(|e| format!("failed to parse payload: {}", e))?;
    if event == "AgyStatus" {
        // Status also includes account, usage and workspace metadata. None
        // of that belongs on the hook socket or in the daemon's debug log.
        payload = serde_json::json!({
            "conversation_id": payload["conversation_id"].as_str(),
            "agent_state": payload["agent_state"].as_str(),
        });
    }
    // A second agy launched by run_command reports itself as the JSON root,
    // but its hook still inherits the launching conversation's root in env.
    if let Some(root) = agy_root.map(str::trim).filter(|id| !id.is_empty())
        && let Some(id) = payload
            .get("conversationId")
            .or_else(|| payload.get("conversation_id"))
            .and_then(|id| id.as_str())
        && id != root
    {
        return Ok(());
    }
    let stream = UnixStream::connect(socket_path)
        .await
        .map_err(|e| format!("failed to connect to {}: {}", socket_path.display(), e))?;
    let (reader, writer) = stream.into_split();
    let mut client = libslopctl::Client::new(reader, writer);
    client
        .hook(
            event,
            payload,
            std::env::var("TMUX_PANE").ok(),
            std::env::var("TMUX").ok(),
        )
        .await
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::agy_hook_response;

    #[test]
    fn agy_pre_tool_use_allows_and_other_events_return_empty_object() {
        let pre: serde_json::Value = serde_json::from_str(agy_hook_response("PreToolUse")).unwrap();
        assert_eq!(pre, serde_json::json!({ "decision": "allow" }));
        for event in [
            "SessionStart",
            "PostToolUse",
            "PreInvocation",
            "PostInvocation",
            "Stop",
        ] {
            let value: serde_json::Value = serde_json::from_str(agy_hook_response(event)).unwrap();
            assert_eq!(value, serde_json::json!({}), "{event}");
        }
    }
}
