use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Subcommand;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::debug;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    Parse(serde_json::Error),
    Server(String),
    UnexpectedResponse(String),
    ConnectionClosed,
    Timeout,
    FilterError(String),
    SelectError(String),
    /// A `run` failed after the pane was created (e.g. it died before becoming
    /// ready). The message is already user-facing; no prefix is added.
    RunFailed(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {}", e),
            Error::Parse(e) => write!(f, "parse error: {}", e),
            Error::Server(msg) => write!(f, "server error: {}", msg),
            Error::UnexpectedResponse(r) => write!(f, "unexpected response: {}", r),
            Error::ConnectionClosed => write!(f, "connection closed unexpectedly"),
            Error::Timeout => write!(f, "timed out waiting for response from slopd"),
            Error::FilterError(msg) => write!(f, "filter error: {}", msg),
            Error::SelectError(msg) => write!(f, "select error: {}", msg),
            Error::RunFailed(msg) => write!(f, "{}", msg),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        Error::Parse(e)
    }
}

fn parse_provider_options(value: &str) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_str(value)
}

#[derive(Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SelectMode {
    /// Require exactly one matching pane; error otherwise.
    One,
    /// Pick one at random from matches; error if none.
    Any,
    /// Send to all matching panes; error if none.
    All,
}

#[derive(Subcommand)]
pub enum ProviderCommand {
    /// List tools advertised by connected providers.
    List {
        /// Include the full schemas and annotations as JSON, grouped by provider.
        #[arg(long)]
        json: bool,
    },
    /// Call a provider tool on a pane and print its JSON result.
    Call {
        /// Provider-qualified pane ID, e.g. vm:worker-1.
        pane_id: String,
        /// Local tool name from provider list, e.g. wake.
        name: String,
        /// Optional provider-defined arguments, passed unchanged.
        #[arg(value_name = "JSON", value_parser = parse_provider_options, allow_negative_numbers = true)]
        arguments: Option<serde_json::Value>,
    },
}

#[derive(Subcommand)]
pub enum CommonCommand {
    /// Discover and call provider-defined pane tools.
    #[command(subcommand)]
    Provider(ProviderCommand),
    /// List configured accounts and the daemon's default account.
    Accounts {
        /// Output as JSON array instead of table.
        #[arg(long)]
        json: bool,
    },
    /// Show slopd uptime and state.
    Status {
        /// Output the daemon state as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List panes in the slopd session.
    Ps {
        /// Filter by key=value (repeatable, AND semantics). Supported keys: tag.
        #[arg(long = "filter", value_name = "KEY=VALUE")]
        filters: Vec<String>,
        /// Output as JSON array instead of table.
        #[arg(long)]
        json: bool,
    },
    /// Open a new agent pane in the slopd tmux session.
    Run {
        /// Add a tag to the resulting pane (repeatable).
        #[arg(long = "tag", value_name = "TAG", value_parser = parse_tag)]
        tags: Vec<String>,
        /// JSON passed unchanged to the session provider for this operation.
        #[arg(long, value_name = "JSON", value_parser = parse_provider_options)]
        provider_options: Option<serde_json::Value>,
        /// Working directory for the new pane. A relative path (e.g. `.`) is
        /// resolved against slopctl's current directory (local slopctl only; over
        /// a remote connection a relative path is rejected, since the
        /// client's cwd has no meaning on the server). Supports ~ and $VAR /
        /// ${VAR} expansion (applied by slopd, so a quoted ~ works and resolves
        /// against the daemon's home). Overrides [run] start_directory from
        /// config.toml.
        #[arg(short = 'c', long, value_name = "DIR")]
        start_directory: Option<PathBuf>,
        /// Extra environment variables for the new pane (repeatable).
        /// Format: KEY=VALUE. The value supports $VAR / ${VAR} expansion
        /// against slopctl's environment; missing variables are an error.
        /// Overrides values from --env-file and [run.env]/[run.env_files] in config.
        #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
        envs: Vec<String>,
        /// Path to a dotenv-style file of KEY=VALUE lines (repeatable). Supports
        /// ~ and $VAR / ${VAR} expansion (against slopctl's environment).
        /// Files are loaded in order; later files (and --env) override earlier ones.
        /// Overrides entries from [run.env_files] / [run.env] in config.
        #[arg(long = "env-file", value_name = "PATH")]
        env_files: Vec<PathBuf>,
        /// Named account to launch the pane under (configured in slopd's
        /// config.toml under [accounts], or the reserved "default"). When
        /// omitted, the pane inherits the current pane's account, then falls
        /// back to slopd's default_account.
        #[arg(short = 'a', long, value_name = "NAME")]
        account: Option<String>,
        /// Override the pane's agent backend — `claude`, `opencode`, `codex`, `grok`, or `agy`. By default
        /// the account's resolved backend is used. An explicit override wins: the
        /// executable is kept if it already matches or is a custom path, else
        /// swapped to the backend's canonical binary. Handy for `slopctl run
        /// --backend opencode` without declaring an account.
        #[arg(long, value_name = "KIND")]
        backend: Option<String>,
        /// Instead of waiting for the pane to become ready, hand off to a viewer
        /// once it exists: run slopctl's configured [run] interactive_command
        /// (default `tmux attach -t slopd`), with `{{pane_id}}` replaced by the
        /// new pane id. `exec`s by default (replacing slopctl); set [run]
        /// interactive_type = "forking" to run it in the background instead.
        /// Local slopctl only.
        #[arg(short = 'i', long)]
        interactive: bool,
        /// Don't wait for the new pane to become ready; print the pane id as soon
        /// as it is created (the historical fire-and-forget behaviour). By
        /// default `run` waits until the pane is ready, or fails if it dies or
        /// times out first.
        #[arg(long)]
        no_wait: bool,
        /// Seconds to wait for the new pane to become ready before giving up.
        /// On timeout the pane id is still printed (so it can be investigated)
        /// and the exit code is non-zero. Ignored with --no-wait.
        #[arg(long, default_value = "30", value_name = "SECS")]
        ready_timeout: u64,
        /// Extra arguments passed to the agent executable (after --).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Fork a running pane: open a new pane whose agent session begins as a copy
    /// of the source pane's conversation, then diverges independently. The source
    /// pane keeps running, untouched. The fork inherits the source's account,
    /// backend, and (by default) working directory.
    Fork {
        /// Add a tag to the resulting pane (repeatable).
        #[arg(long = "tag", value_name = "TAG", value_parser = parse_tag)]
        tags: Vec<String>,
        /// JSON passed unchanged to the session provider for this operation.
        #[arg(long, value_name = "JSON", value_parser = parse_provider_options)]
        provider_options: Option<serde_json::Value>,
        /// Tmux pane ID to fork from (e.g. %42). Defaults to $TMUX_PANE for
        /// local slopctl if omitted.
        pane_id: Option<String>,
        /// Working directory for the forked pane. Defaults to the source pane's
        /// cwd (Claude resolves its transcript by cwd, so overriding this to a
        /// different directory will usually make the fork fail to find history).
        /// Supports ~ and $VAR / ${VAR} expansion (applied by slopd).
        #[arg(short = 'c', long, value_name = "DIR")]
        start_directory: Option<PathBuf>,
        /// Extra environment variables for the forked pane (repeatable).
        /// Format: KEY=VALUE, with $VAR / ${VAR} expansion against slopctl's env.
        #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
        envs: Vec<String>,
        /// Path to a dotenv-style file of KEY=VALUE lines (repeatable).
        #[arg(long = "env-file", value_name = "PATH")]
        env_files: Vec<PathBuf>,
        /// Hand off to a viewer once the forked pane exists (see `run --interactive`).
        #[arg(short = 'i', long)]
        interactive: bool,
        /// Don't wait for the forked pane to become ready; print its id as soon
        /// as it is created.
        #[arg(long)]
        no_wait: bool,
        /// Seconds to wait for the forked pane to become ready before giving up.
        #[arg(long, default_value = "30", value_name = "SECS")]
        ready_timeout: u64,
        /// Extra arguments passed to the forked backend invocation (after --).
        #[arg(last = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },
    /// Terminate a managed agent pane.
    Kill {
        /// JSON passed unchanged to the session provider for this operation.
        #[arg(long, value_name = "JSON", value_parser = parse_provider_options)]
        provider_options: Option<serde_json::Value>,
        /// Tmux pane ID (e.g. %42).
        pane_id: String,
    },
    /// Type a prompt into pane(s) and wait for UserPromptSubmit confirmation.
    Send {
        /// JSON passed unchanged to the session provider for this operation.
        #[arg(long, value_name = "JSON", value_parser = parse_provider_options)]
        provider_options: Option<serde_json::Value>,
        /// Tmux pane ID (e.g. %42) or filter (e.g. tag=worker).
        pane_id: String,
        /// Prompt text to send.
        prompt: String,
        /// Additional filter by key=value (repeatable, AND semantics). Supported keys: tag.
        #[arg(long = "filter", value_name = "KEY=VALUE")]
        filters: Vec<String>,
        /// How to select among matching panes: one (error if not exactly one), any (pick one at random), all.
        #[arg(long, default_value = "one")]
        select: SelectMode,
        /// Seconds to wait for UserPromptSubmit confirmation per pane.
        #[arg(long, default_value = "60")]
        timeout: u64,
        /// Interrupt the pane before sending (equivalent to slopctl interrupt then send).
        #[arg(long, short = 'i')]
        interrupt: bool,
    },
    /// Send Ctrl+C, Ctrl+D, and Escape to interrupt a running agent.
    Interrupt {
        /// JSON passed unchanged to the session provider for this operation.
        #[arg(long, value_name = "JSON", value_parser = parse_provider_options)]
        provider_options: Option<serde_json::Value>,
        /// Tmux pane ID (e.g. %42).
        pane_id: String,
    },
    /// Subscribe to a stream of events and print each as a JSON line.
    Listen {
        /// Filter by hook event name (repeatable; omit for all events). Matches source:hook events.
        #[arg(long = "hook", value_name = "EVENT")]
        hooks: Vec<String>,
        /// Filter by slopd event name (repeatable). Matches source:slopd events (e.g. StateChange, DetailedStateChange).
        #[arg(long = "event", value_name = "EVENT")]
        events: Vec<String>,
        /// Filter by transcript record type (repeatable). Matches source:transcript events (e.g. user, assistant, progress).
        #[arg(long = "transcript", value_name = "TYPE")]
        transcripts: Vec<String>,
        /// Only receive events from this tmux pane. Must be a tmux pane id
        /// (e.g. %42); a UUID-shaped value is rejected with a hint pointing
        /// at --session-id (use that flag for backend session UUIDs).
        #[arg(long, value_name = "PANE_ID")]
        pane_id: Option<String>,
        /// Only receive events from this backend session.
        #[arg(long, value_name = "SESSION_ID")]
        session_id: Option<String>,
        /// Server-side payload predicate(s) of the form KEY=VALUE (repeatable, AND).
        /// KEY is a jq-style path into the event's `payload`. Supports `.foo`,
        /// `.foo[]` (any array element), `.foo[3]`, and combinations
        /// (e.g. `message.content[].type`). The leading dot is optional:
        /// `state=ready` and `.state=ready` are equivalent. Comparison is
        /// string-equality against the reachable scalar; arrays/objects never
        /// match. Pushed down to slopd so non-matching events are not delivered.
        #[arg(long = "where", value_name = "KEY=VALUE")]
        where_preds: Vec<String>,
        /// Replay the last N transcript records before switching to live events (requires --pane-id).
        #[arg(long, value_name = "N")]
        replay: Option<u64>,
    },
    /// Subscribe to events and exit on the first one matching the filters
    /// (and optional --until predicates), or fail with non-zero exit on timeout.
    /// Mirrors the filter surface of `listen`.
    Wait {
        /// Filter by hook event name (repeatable; omit for all events). Matches source:hook events.
        #[arg(long = "hook", value_name = "EVENT")]
        hooks: Vec<String>,
        /// Filter by slopd event name (repeatable). Matches source:slopd events (e.g. StateChange, DetailedStateChange).
        #[arg(long = "event", value_name = "EVENT")]
        events: Vec<String>,
        /// Filter by transcript record type (repeatable). Matches source:transcript events (e.g. user, assistant, progress).
        #[arg(long = "transcript", value_name = "TYPE")]
        transcripts: Vec<String>,
        /// Only receive events from this tmux pane. Must be a tmux pane id
        /// (e.g. %42); a UUID-shaped value is rejected with a hint pointing
        /// at --session-id (use that flag for backend session UUIDs).
        #[arg(long, value_name = "PANE_ID")]
        pane_id: Option<String>,
        /// Only receive events from this backend session.
        #[arg(long, value_name = "SESSION_ID")]
        session_id: Option<String>,
        /// Server-side payload predicate(s) (same syntax as --until; leading
        /// dot optional). Pushed down to slopd so non-matching events are not
        /// delivered. Use this when the listener is expensive or the predicate
        /// is selective.
        #[arg(long = "where", value_name = "KEY=VALUE")]
        where_preds: Vec<String>,
        /// Client-side stop predicate(s) of the form KEY=VALUE (repeatable, AND).
        /// KEY is a jq-style path into the event's `payload`: `.foo`,
        /// `.foo[]` (any array element), `.foo[3]`, and combinations
        /// (e.g. `message.content[].type`). Comparison is string-equality
        /// against the reachable scalar; arrays/objects never match.
        /// The leading dot is optional: `state=ready` and `.state=ready` are equivalent.
        #[arg(long = "until", value_name = "KEY=VALUE")]
        until: Vec<String>,
        /// Skip the pre-wait pane-state snapshot and go straight to live events.
        /// By default `wait` snapshots the targeted pane via `ps` and exits 0
        /// with a synthetic `CurrentState` record if the snapshot already
        /// satisfies `--where` / `--until`. Use this flag when you want to wait
        /// for the next transition specifically, ignoring whatever state the
        /// pane is in right now.
        #[arg(long = "no-snapshot")]
        no_snapshot: bool,
        /// Seconds to wait before failing with non-zero exit. 0 disables the timeout.
        #[arg(long, default_value = "60")]
        timeout: u64,
    },
    /// Read historical transcript records from a pane.
    Transcript {
        /// Tmux pane ID (e.g. %42).
        pane_id: String,
        /// Byte-offset cursor; return records strictly before this offset.
        #[arg(long)]
        before: Option<u64>,
        /// Maximum number of records to return.
        #[arg(long, default_value = "50")]
        limit: u64,
    },
    /// Add a tag to a pane.
    Tag {
        /// Tmux pane ID (e.g. %42).
        pane_id: String,
        /// Tag name (ASCII letters, digits, _, -).
        tag: String,
    },
    /// Remove a tag from a pane.
    Untag {
        /// Tmux pane ID (e.g. %42).
        pane_id: String,
        /// Tag name to remove.
        tag: String,
    },
    /// List all tags on a pane.
    Tags {
        /// Tmux pane ID (e.g. %42). Defaults to $TMUX_PANE if omitted.
        pane_id: Option<String>,
    },
    /// Write a lifecycle-journal checkpoint (regardless of `auto_backup`).
    Backup,
    /// Re-spawn panes from the pending/latest checkpoint (`auto_restore` aside).
    /// Sessions already running are skipped, so this is safe on a live daemon.
    Restore {
        /// Add a tag to each newly restored pane (repeatable).
        #[arg(long = "tag", value_name = "TAG", value_parser = parse_tag)]
        tags: Vec<String>,
    },
    /// List panes retained in the lifecycle graveyard, newest first.
    Graveyard {
        /// Restrict to a tmux session generation: 0 is current, -1 previous.
        #[arg(long, value_name = "N", allow_hyphen_values = true)]
        boot: Option<i32>,
        /// Maximum number of records to print.
        #[arg(long, default_value = "50", value_name = "N")]
        limit: usize,
        /// Output as JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Resume a pane retained in the lifecycle graveyard.
    Revive {
        /// Add a tag to the resulting pane (repeatable).
        #[arg(long = "tag", value_name = "TAG", value_parser = parse_tag)]
        tags: Vec<String>,
        /// JSON passed unchanged to the session provider for this operation.
        #[arg(long, value_name = "JSON", value_parser = parse_provider_options)]
        provider_options: Option<serde_json::Value>,
        /// Grave id (or unique prefix), old pane id (e.g. %21), or omit for
        /// the newest not-yet-revived entry.
        target: Option<String>,
        /// Restrict pane-id lookup to a tmux session generation: 0 is current,
        /// -1 previous.
        #[arg(long, value_name = "N", allow_hyphen_values = true)]
        boot: Option<i32>,
        /// Extra environment variables for the revived pane (repeatable).
        /// Format: KEY=VALUE, with $VAR / ${VAR} expansion against slopctl's env.
        #[arg(short = 'e', long = "env", value_name = "KEY=VALUE")]
        envs: Vec<String>,
        /// Path to a dotenv-style file of KEY=VALUE lines (repeatable).
        #[arg(long = "env-file", value_name = "PATH")]
        env_files: Vec<PathBuf>,
    },
}

/// Context that differs between local and remote clients.
pub struct CommandContext {
    /// For `Run`: the parent pane ID. A local client can set this to $TMUX_PANE.
    /// The daemon also uses it to inherit the parent pane's account when `--account`
    /// is not given.
    pub parent_pane_id: Option<String>,
    /// For commands with an optional pane ID: fallback pane ID. Local slopctl
    /// sets this to $TMUX_PANE; remote clients use None.
    pub fallback_pane_id: Option<String>,
    /// For `run --interactive`: how to launch the viewer command. `None` means
    /// interactive run is unsupported here (remote clients cannot attach to a
    /// remote tmux). slopctl populates it from its config.
    pub interactive: Option<InteractiveRun>,
    /// Whether slopd is reached over a local Unix socket (same filesystem). When
    /// true, client-relative paths like `--start-directory` are resolved here;
    /// when false (remote client), the client's cwd is meaningless on the server,
    /// so a relative path is rejected rather than silently misinterpreted.
    pub local: bool,
}

/// Resolved `run --interactive` settings: the command template (with `{{name}}`
/// placeholders), how to run it, and the substitution variables known ahead of
/// time (e.g. `socket`, `session`). `pane_id` is added once the pane exists.
pub struct InteractiveRun {
    pub command: Vec<String>,
    pub run_type: libslop::RunType,
    pub vars: Vec<(String, String)>,
}

/// Parse a tag using the daemon's tag-name rules.
pub fn parse_tag(tag: &str) -> Result<String, String> {
    libslop::tag_option_name(tag)?;
    Ok(tag.to_string())
}

pub fn die(msg: &str) -> ! {
    eprintln!("error: {}", msg);
    std::process::exit(1);
}

pub fn die_err(e: Error) -> ! {
    die(&e.to_string());
}

/// Build a merged CLI env list: entries from env-files (in flag
/// order) followed by entries from --env flags (in flag order). Values in
/// --env are expanded against slopctl's environment; entries from env-files
/// are returned as dotenvy parses them. Env-file paths are `~` / `$VAR`-expanded
/// (against slopctl's environment) so a quoted `~` works. Later entries override
/// earlier ones (the wire format preserves order; slopd and tmux both apply last-wins).
pub fn build_cli_env(
    env_files: &[PathBuf],
    envs: &[String],
) -> Result<Vec<(String, String)>, Error> {
    let mut out = Vec::new();
    for path in env_files {
        let path = libslop::expand_path(path);
        let pairs = libslop::load_env_file(&path).map_err(Error::FilterError)?;
        out.extend(pairs);
    }
    for raw in envs {
        let pair = libslop::parse_env_kv(raw).map_err(Error::FilterError)?;
        out.push(pair);
    }
    Ok(out)
}

/// Parse "key=value" filter strings. Returns an error on malformed input.
pub fn parse_filters(raw: Vec<String>) -> Result<Vec<(String, String)>, Error> {
    raw.into_iter()
        .map(|f| match f.split_once('=') {
            Some((k, v)) => {
                if !matches!(k, "tag" | "backend" | "account") {
                    return Err(Error::FilterError(format!(
                        "unknown filter key {:?}: supported keys are 'tag', 'backend', 'account'",
                        k
                    )));
                }
                Ok((k.to_string(), v.to_string()))
            }
            None => Err(Error::FilterError(format!(
                "invalid filter {:?}: expected key=value",
                f
            ))),
        })
        .collect()
}

/// Apply parsed filters to a pane list. AND semantics: pane must satisfy all filters.
pub fn apply_filters(
    panes: Vec<libslop::PaneInfo>,
    filters: &[(String, String)],
) -> Vec<libslop::PaneInfo> {
    if filters.is_empty() {
        return panes;
    }
    panes
        .into_iter()
        .filter(|pane| {
            filters.iter().all(|(key, value)| {
                match key.as_str() {
                    "tag" => pane.tags.iter().any(|t| t == value),
                    // Match the backend by its canonical binary name.
                    "backend" => pane.backend.canonical_executable() == value,
                    "account" => pane.account == *value,
                    _ => false,
                }
            })
        })
        .collect()
}

/// Validate filters for a command before connecting.
pub fn validate_command_filters(command: &CommonCommand) -> Result<(), Error> {
    match command {
        CommonCommand::Ps { filters, .. } => {
            parse_filters(filters.clone())?;
        }
        CommonCommand::Send {
            pane_id, filters, ..
        } => {
            if pane_id.contains('=') {
                let mut all = vec![pane_id.clone()];
                all.extend(filters.clone());
                parse_filters(all)?;
            } else {
                parse_filters(filters.clone())?;
            }
        }
        CommonCommand::Listen {
            where_preds,
            pane_id,
            session_id,
            ..
        } => {
            parse_payload_predicates(where_preds.clone())?;
            resolve_pane_id_or_session(pane_id.clone(), session_id.clone())?;
        }
        CommonCommand::Wait {
            where_preds,
            until,
            pane_id,
            session_id,
            ..
        } => {
            parse_payload_predicates(where_preds.clone())?;
            parse_payload_predicates(until.clone())?;
            resolve_pane_id_or_session(pane_id.clone(), session_id.clone())?;
        }
        _ => {}
    }
    Ok(())
}

/// Return true for strings shaped like a UUID (8-4-4-4-12 hex digits). Used to
/// detect when a caller has passed a backend session UUID to `--pane-id` so we
/// can point them at `--session-id` instead of silently subscribing to nothing.
fn looks_like_uuid(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 5 {
        return false;
    }
    const EXPECTED: [usize; 5] = [8, 4, 4, 4, 12];
    parts
        .iter()
        .zip(EXPECTED.iter())
        .all(|(p, &n)| p.len() == n && p.chars().all(|c| c.is_ascii_hexdigit()))
}

/// Validate the `--pane-id` argument shape. Accepts tmux pane ids (`%<digits>`)
/// and provider-namespaced pane ids (`<provider>:<session>`). A UUID-shaped
/// value is rejected with a hint pointing at `--session-id` — we deliberately
/// do NOT silently route across flags, to keep filter semantics explicit.
fn validate_pane_id_arg(arg: &str) -> Result<(), Error> {
    if libslop::is_valid_pane_id(arg) {
        return Ok(());
    }
    if looks_like_uuid(arg) {
        return Err(Error::FilterError(format!(
            "--pane-id {:?} looks like a backend session UUID; use --session-id for UUIDs \
             (`--pane-id` is for pane ids like %42 or vm:worker-1)",
            arg
        )));
    }
    Err(Error::FilterError(format!(
        "--pane-id {:?} is not a tmux pane id (`%<digits>`, e.g. %42) or provider pane id (`<provider>:<id>`); \
         use --session-id for a backend session UUID",
        arg
    )))
}

/// Validate `--pane-id` and `--session-id` argument shapes. `--pane-id` must
/// be a tmux pane id (`%<n>`); passing a UUID errors with a `--session-id`
/// hint rather than silently routing across flags. Returns the values
/// unchanged on success.
pub fn resolve_pane_id_or_session(
    pane_id: Option<String>,
    session_id: Option<String>,
) -> Result<(Option<String>, Option<String>), Error> {
    if let Some(ref pane_arg) = pane_id {
        validate_pane_id_arg(pane_arg)?;
    }
    Ok((pane_id, session_id))
}

/// Print a table of pane info to stdout.
///
/// The column set is **fixed** (always the same columns in the same order), so
/// the layout never shifts with daemon state. For robust programmatic parsing,
/// prefer `slopctl ps --json` (a stable `PaneInfo` array) — the human table's
/// column *widths* still adapt to content.
/// Max width of the `TITLE` column in the human table; longer titles are cut with
/// an ellipsis. `--json` is unaffected (it serializes the full `pane_title`).
const TITLE_MAX: usize = 50;
type PsColumn<'a> = (&'static str, Box<dyn Fn(&libslop::PaneInfo) -> String + 'a>);

/// Truncate a title to [`TITLE_MAX`] display chars, appending `…` when cut.
/// Char-based (not byte-based) so a multibyte title isn't split mid-codepoint.
fn truncate_title(title: &str) -> String {
    if title.chars().count() <= TITLE_MAX {
        return title.to_string();
    }
    let mut out: String = title.chars().take(TITLE_MAX.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn timestamp_ago(fmt: &timeago::Formatter, epoch: std::time::Duration, timestamp: u64) -> String {
    fmt.convert(epoch.saturating_sub(std::time::Duration::from_secs(timestamp)))
}

fn format_graveyard_table(entries: &[libslop::GraveEntry], epoch: std::time::Duration) -> String {
    let fmt = timeago::Formatter::new();
    let header = [
        "GRAVE_ID",
        "PANE",
        "BOOT_ID",
        "TMUX_SESSION",
        "CREATED",
        "DESTROYED",
        "REVIVED",
        "BACKEND",
        "ACCOUNT",
        "STATUS",
        "TITLE",
    ];
    let rows = entries
        .iter()
        .map(|entry| {
            let status = entry
                .revived_as
                .as_deref()
                .map(|pane_id| format!("revived:{pane_id}"))
                .unwrap_or_else(|| entry.cause.clone());
            let revived_at = entry
                .revived_at
                .map(|timestamp| timestamp_ago(&fmt, epoch, timestamp))
                .unwrap_or_else(|| "-".to_string());
            vec![
                entry.grave_id.clone(),
                entry.pane.pane_id.clone(),
                entry.tmux_boot_id.clone(),
                entry.tmux_session_id.clone(),
                timestamp_ago(&fmt, epoch, entry.pane.created_at),
                timestamp_ago(&fmt, epoch, entry.destroyed_at),
                revived_at,
                entry.pane.backend.canonical_executable().to_string(),
                entry.pane.account.clone(),
                status,
                entry
                    .pane
                    .pane_title
                    .as_deref()
                    .map(truncate_title)
                    .unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect::<Vec<_>>();
    format_table(&header, &rows)
}

fn format_table(header: &[&str], rows: &[Vec<String>]) -> String {
    let widths: Vec<usize> = (0..header.len())
        .map(|column| {
            rows.iter()
                .map(|row| row[column].len())
                .fold(header[column].len(), usize::max)
        })
        .collect();
    let render = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(column, value)| format!("{:<width$}", value, width = widths[column]))
            .collect::<Vec<_>>()
            .join("  ")
    };
    let mut lines = Vec::with_capacity(rows.len() + 1);
    lines.push(render(
        &header
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>(),
    ));
    lines.extend(rows.iter().map(|row| render(row)));
    lines.join("\n")
}

pub fn print_ps(panes: Vec<libslop::PaneInfo>) {
    let fmt = timeago::Formatter::new();
    let epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();

    // Single ordered source of truth for the columns: (header, value-fn). Header
    // and rows are both derived from this, so they can never drift apart (no
    // magic indices) and the set never changes with state.
    let cols: Vec<PsColumn<'_>> = vec![
        ("PANE", Box::new(|p| p.pane_id.clone())),
        (
            "CREATED",
            Box::new(|p| timestamp_ago(&fmt, epoch, p.created_at)),
        ),
        (
            "LAST_ACTIVE",
            Box::new(|p| timestamp_ago(&fmt, epoch, p.last_active)),
        ),
        (
            "SESSION",
            Box::new(|p| p.session_id.as_deref().unwrap_or("-").to_string()),
        ),
        (
            "PARENT",
            Box::new(|p| p.parent_pane_id.as_deref().unwrap_or("-").to_string()),
        ),
        (
            "BACKEND",
            Box::new(|p| p.backend.canonical_executable().to_string()),
        ),
        ("ACCOUNT", Box::new(|p| p.account.clone())),
        (
            "TAGS",
            Box::new(|p| {
                if p.tags.is_empty() {
                    "-".to_string()
                } else {
                    p.tags.join(",")
                }
            }),
        ),
        ("STATE", Box::new(|p| p.state.as_str().to_string())),
        (
            "DETAILED_STATE",
            Box::new(|p| p.detailed_state.as_str().to_string()),
        ),
        (
            "WORKING_DIR",
            Box::new(|p| p.working_dir.as_deref().unwrap_or("-").to_string()),
        ),
        // Last column: the agent's self-assigned pane title. Truncated so a long
        // title can't blow out the table; `--json` carries the full value.
        (
            "TITLE",
            Box::new(|p| {
                p.pane_title
                    .as_deref()
                    .map(truncate_title)
                    .unwrap_or_else(|| "-".to_string())
            }),
        ),
    ];

    let header: Vec<&str> = cols.iter().map(|(h, _)| *h).collect();
    let rows: Vec<Vec<String>> = panes
        .iter()
        .map(|p| cols.iter().map(|(_, f)| f(p)).collect())
        .collect();

    println!("{}", format_table(&header, &rows));
}

/// Shared state for the background demux task.
struct DemuxState {
    /// Pending one-shot request waiters, keyed by request ID.
    pending: HashMap<u64, oneshot::Sender<libslop::Response>>,
    /// Active subscription channels, keyed by subscription request ID.
    subscriptions: HashMap<u64, mpsc::UnboundedSender<libslop::Response>>,
}

/// Background demux task: reads lines from the transport, routes responses to
/// the appropriate waiter (oneshot for request/response, mpsc for subscriptions).
async fn demux_loop<R: tokio::io::AsyncRead + Unpin>(
    mut lines: tokio::io::Lines<BufReader<R>>,
    state: Arc<Mutex<DemuxState>>,
) {
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) | Err(_) => {
                // Connection closed — wake all waiters with an error-like drop.
                let mut s = state.lock().await;
                s.pending.clear();
                s.subscriptions.clear();
                return;
            }
        };
        debug!("received: {}", line);
        let response: libslop::Response = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                debug!("demux: failed to parse response: {}", e);
                continue;
            }
        };
        let id = response.id;
        let mut s = state.lock().await;
        if let Some(tx) = s.subscriptions.get(&id) {
            let _ = tx.send(response);
        } else if let Some(tx) = s.pending.remove(&id) {
            let _ = tx.send(response);
        }
        // Responses for unknown IDs are silently dropped (same as before).
    }
}

/// Transport-agnostic client for the slopd JSON-RPC protocol.
///
/// Supports two modes:
/// - **Direct mode** (before any subscription): reads/writes synchronously on
///   the connection. Simple and zero-overhead.
/// - **Multiplexed mode** (after the first `subscribe`/`subscribe_transcript`):
///   a background task demuxes incoming lines by ID, routing subscription
///   records to mpsc channels and request-response pairs to oneshot channels.
pub struct Client<R: tokio::io::AsyncRead + Unpin, W: tokio::io::AsyncWrite + Unpin> {
    /// Present in direct mode; taken when transitioning to multiplexed.
    lines: Option<tokio::io::Lines<BufReader<R>>>,
    writer: W,
    next_id: u64,
    /// Present in multiplexed mode.
    demux: Option<Arc<Mutex<DemuxState>>>,
    fork_caller: Option<libslop::ForkCaller>,
}

impl<R: tokio::io::AsyncRead + Unpin + Send + 'static, W: tokio::io::AsyncWrite + Unpin>
    Client<R, W>
{
    const REQUEST_TIMEOUT_SECS: u64 = 15;

    pub fn new(reader: R, writer: W) -> Self {
        Self {
            lines: Some(BufReader::new(reader).lines()),
            writer,
            next_id: 1,
            demux: None,
            fork_caller: None,
        }
    }

    /// Set only by a local CLI; remote clients must not forward local identity.
    pub fn set_fork_caller(&mut self, caller: libslop::ForkCaller) {
        self.fork_caller = Some(caller);
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Ensure the background demux task is running (transition to multiplexed mode).
    fn ensure_demux(&mut self) {
        if self.demux.is_some() {
            return;
        }
        let lines = self
            .lines
            .take()
            .expect("lines must be present in direct mode");
        let state = Arc::new(Mutex::new(DemuxState {
            pending: HashMap::new(),
            subscriptions: HashMap::new(),
        }));
        self.demux = Some(Arc::clone(&state));
        tokio::spawn(demux_loop(lines, state));
    }

    /// Write a request to the transport.
    async fn write_request(&mut self, request: &libslop::Request) -> Result<(), Error> {
        let mut json = serde_json::to_string(request)?;
        debug!("sending: {}", json);
        json.push('\n');
        self.writer.write_all(json.as_bytes()).await?;
        Ok(())
    }

    fn request_timeout() -> std::time::Duration {
        #[cfg(feature = "testing")]
        if let Some(ms) = std::env::var("SLOPCTL_TEST_REQUEST_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
        {
            return std::time::Duration::from_millis(ms);
        }
        std::time::Duration::from_secs(Self::REQUEST_TIMEOUT_SECS)
    }

    /// Send a request and wait for the response with matching id.
    pub async fn request(
        &mut self,
        body: libslop::RequestBody,
    ) -> Result<libslop::ResponseBody, Error> {
        let timeout = Self::request_timeout()
            + match &body {
                // With no override, the account can select OpenCode. The
                // daemon returns the pane ID only after session discovery.
                libslop::RequestBody::Run {
                    backend: None | Some(libslop::Backend::Opencode),
                    ..
                } => libslop::OPENCODE_VERSION_TIMEOUT + libslop::OPENCODE_SESSION_TIMEOUT,
                // These operations can queue behind automatic recovery.
                // Restore and revive then wait for their own panes to start.
                libslop::RequestBody::Backup => libslop::RESTORE_READY_TIMEOUT,
                libslop::RequestBody::Restore { .. } | libslop::RequestBody::Revive { .. } => {
                    libslop::RESTORE_READY_TIMEOUT * 2
                }
                libslop::RequestBody::CallProviderTool { .. } => {
                    libslop::provider::PROVIDER_TOOL_TIMEOUT
                }
                _ => std::time::Duration::ZERO,
            };
        self.request_with_timeout(body, timeout).await
    }

    async fn request_with_timeout(
        &mut self,
        body: libslop::RequestBody,
        timeout: std::time::Duration,
    ) -> Result<libslop::ResponseBody, Error> {
        let id = self.alloc_id();
        let request = libslop::Request { id, body };

        if let Some(ref demux) = self.demux {
            // Multiplexed mode: register a oneshot, send, then await.
            let (tx, rx) = oneshot::channel();
            demux.lock().await.pending.insert(id, tx);
            self.write_request(&request).await?;
            let response = tokio::time::timeout(timeout, rx)
                .await
                .map_err(|_| Error::Timeout)?
                .map_err(|_| Error::ConnectionClosed)?;
            return match response.body {
                libslop::ResponseBody::Error { message } => Err(Error::Server(message)),
                body => Ok(body),
            };
        }

        // Direct mode: read lines until the matching response arrives.
        self.write_request(&request).await?;
        let lines = self
            .lines
            .as_mut()
            .expect("lines must be present in direct mode");
        let read_loop = async {
            loop {
                match lines.next_line().await? {
                    Some(line) => {
                        debug!("received: {}", line);
                        let response: libslop::Response = serde_json::from_str(&line)?;
                        if response.id == id {
                            return match response.body {
                                libslop::ResponseBody::Error { message } => {
                                    Err(Error::Server(message))
                                }
                                body => Ok(body),
                            };
                        }
                    }
                    None => return Err(Error::ConnectionClosed),
                }
            }
        };
        tokio::time::timeout(timeout, read_loop)
            .await
            .map_err(|_| Error::Timeout)?
    }

    pub async fn status(&mut self) -> Result<libslop::DaemonState, Error> {
        match self.request(libslop::RequestBody::Status).await? {
            libslop::ResponseBody::Status { state } => Ok(state),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn provider_tools(&mut self) -> Result<libslop::provider::ProviderTools, Error> {
        match self.request(libslop::RequestBody::ProviderTools).await? {
            libslop::ResponseBody::ProviderTools { tools } => Ok(tools),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn call_provider_tool(
        &mut self,
        pane_id: String,
        name: String,
        arguments: Option<serde_json::Value>,
    ) -> Result<serde_json::Value, Error> {
        match self
            .request(libslop::RequestBody::CallProviderTool {
                pane_id,
                name,
                arguments,
            })
            .await?
        {
            libslop::ResponseBody::ProviderToolResult { result } => Ok(result),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn switch_tmux_focus(
        &mut self,
        window_id: Option<String>,
        pane_id: Option<String>,
    ) -> Result<libslop::TmuxFocus, Error> {
        libslop::validate_tmux_focus_target(window_id.as_deref(), pane_id.as_deref())
            .map_err(Error::SelectError)?;
        match self
            .request(libslop::RequestBody::SwitchTmuxFocus { window_id, pane_id })
            .await?
        {
            libslop::ResponseBody::TmuxFocus { focus } => Ok(focus),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn accounts(&mut self) -> Result<Vec<libslop::AccountInfo>, Error> {
        match self.request(libslop::RequestBody::Accounts).await? {
            libslop::ResponseBody::Accounts { accounts } => Ok(accounts),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn ps(&mut self) -> Result<Vec<libslop::PaneInfo>, Error> {
        match self.request(libslop::RequestBody::Ps).await? {
            libslop::ResponseBody::Ps { panes } => Ok(panes),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    /// Write a lifecycle checkpoint now; returns the number of panes recorded.
    pub async fn backup(&mut self) -> Result<usize, Error> {
        match self.request(libslop::RequestBody::Backup).await? {
            libslop::ResponseBody::BackedUp { count } => Ok(count),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    /// Restore panes from the pending/latest checkpoint; returns the number re-spawned
    /// (sessions already running are skipped and not counted).
    pub async fn restore(&mut self) -> Result<usize, Error> {
        self.restore_with_tags(Vec::new()).await
    }

    pub async fn restore_with_tags(&mut self, tags: Vec<String>) -> Result<usize, Error> {
        match self.request(libslop::RequestBody::Restore { tags }).await? {
            libslop::ResponseBody::Restored { restored } => Ok(restored),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    /// Read durable pane-death records, newest first.
    pub async fn graveyard(
        &mut self,
        boot: Option<i32>,
        limit: usize,
    ) -> Result<Vec<libslop::GraveEntry>, Error> {
        let (entries, _) = self
            .graveyard_page(boot, limit, libslop::GraveyardFilter::default(), None)
            .await?;
        Ok(entries)
    }

    /// Read one filtered page of durable pane-death records, newest first.
    pub async fn graveyard_page(
        &mut self,
        boot: Option<i32>,
        limit: usize,
        filter: libslop::GraveyardFilter,
        cursor: Option<String>,
    ) -> Result<(Vec<libslop::GraveEntry>, Option<String>), Error> {
        match self
            .request(libslop::RequestBody::Graveyard {
                boot,
                limit,
                filter,
                cursor,
            })
            .await?
        {
            libslop::ResponseBody::Graveyard {
                entries,
                next_cursor,
            } => Ok((entries, next_cursor)),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    /// Resume one durable pane-death record.
    pub async fn revive(
        &mut self,
        target: Option<String>,
        boot: Option<i32>,
        env: Vec<(String, String)>,
    ) -> Result<(String, String), Error> {
        self.revive_with_options(target, boot, env, None).await
    }

    pub async fn revive_with_options(
        &mut self,
        target: Option<String>,
        boot: Option<i32>,
        env: Vec<(String, String)>,
        provider_options: Option<serde_json::Value>,
    ) -> Result<(String, String), Error> {
        self.revive_with_tags(target, boot, env, Vec::new(), provider_options)
            .await
    }

    pub async fn revive_with_tags(
        &mut self,
        target: Option<String>,
        boot: Option<i32>,
        env: Vec<(String, String)>,
        tags: Vec<String>,
        provider_options: Option<serde_json::Value>,
    ) -> Result<(String, String), Error> {
        match self
            .request(libslop::RequestBody::Revive {
                tags,
                target,
                boot,
                env,
                provider_options,
            })
            .await?
        {
            libslop::ResponseBody::Revived { pane_id, grave_id } => Ok((pane_id, grave_id)),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn run(
        &mut self,
        parent_pane_id: Option<String>,
        extra_args: Vec<String>,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        account: Option<String>,
        backend: Option<libslop::Backend>,
    ) -> Result<String, Error> {
        self.run_with_options(
            parent_pane_id,
            extra_args,
            start_directory,
            env,
            account,
            backend,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // mirrors the Run request fields
    pub async fn run_with_options(
        &mut self,
        parent_pane_id: Option<String>,
        extra_args: Vec<String>,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        account: Option<String>,
        backend: Option<libslop::Backend>,
        provider_options: Option<serde_json::Value>,
    ) -> Result<String, Error> {
        self.run_with_tags(
            parent_pane_id,
            extra_args,
            start_directory,
            env,
            account,
            backend,
            Vec::new(),
            provider_options,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // mirrors the creation request fields
    pub async fn run_with_tags(
        &mut self,
        parent_pane_id: Option<String>,
        extra_args: Vec<String>,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        account: Option<String>,
        backend: Option<libslop::Backend>,
        tags: Vec<String>,
        provider_options: Option<serde_json::Value>,
    ) -> Result<String, Error> {
        match self
            .request(libslop::RequestBody::Run {
                tags,
                provider_options,
                parent_pane_id,
                extra_args,
                start_directory,
                env,
                account,
                backend,
                pin_session_id: None,
            })
            .await?
        {
            libslop::ResponseBody::Run { pane_id } => Ok(pane_id),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    /// Fork a running pane. Returns `(new_pane_id, new_session_id)`.
    pub async fn fork(
        &mut self,
        pane_id: String,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        extra_args: Vec<String>,
    ) -> Result<(String, String), Error> {
        self.fork_to_account(pane_id, start_directory, env, extra_args, None)
            .await
    }

    pub async fn fork_with_options(
        &mut self,
        pane_id: String,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        extra_args: Vec<String>,
        provider_options: Option<serde_json::Value>,
    ) -> Result<(String, String), Error> {
        self.fork_to_account_with_options(
            pane_id,
            start_directory,
            env,
            extra_args,
            None,
            provider_options,
        )
        .await
    }

    pub async fn fork_with_tags(
        &mut self,
        pane_id: String,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        extra_args: Vec<String>,
        tags: Vec<String>,
        provider_options: Option<serde_json::Value>,
    ) -> Result<(String, String), Error> {
        self.fork_to_account_with_tags(
            pane_id,
            start_directory,
            env,
            extra_args,
            None,
            tags,
            provider_options,
        )
        .await
    }

    /// Fork native history into another account of the same backend.
    pub async fn fork_to_account(
        &mut self,
        pane_id: String,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        extra_args: Vec<String>,
        account: Option<String>,
    ) -> Result<(String, String), Error> {
        self.fork_to_account_with_options(pane_id, start_directory, env, extra_args, account, None)
            .await
    }

    pub async fn fork_to_account_with_options(
        &mut self,
        pane_id: String,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        extra_args: Vec<String>,
        account: Option<String>,
        provider_options: Option<serde_json::Value>,
    ) -> Result<(String, String), Error> {
        self.fork_to_account_with_tags(
            pane_id,
            start_directory,
            env,
            extra_args,
            account,
            Vec::new(),
            provider_options,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)] // mirrors the creation request fields
    pub async fn fork_to_account_with_tags(
        &mut self,
        pane_id: String,
        start_directory: Option<PathBuf>,
        env: Vec<(String, String)>,
        extra_args: Vec<String>,
        account: Option<String>,
        tags: Vec<String>,
        provider_options: Option<serde_json::Value>,
    ) -> Result<(String, String), Error> {
        match self
            .request(libslop::RequestBody::Fork {
                tags,
                provider_options,
                account,
                caller: self
                    .fork_caller
                    .as_ref()
                    .filter(|caller| caller.pane_id == pane_id)
                    .cloned(),
                pane_id,
                start_directory,
                env,
                extra_args,
            })
            .await?
        {
            libslop::ResponseBody::Forked {
                pane_id,
                session_id,
            } => Ok((pane_id, session_id)),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    /// Select a healthy account from a daemon-owned pool.
    pub async fn select_account_pool(
        &mut self,
        name: String,
        preferred: Option<String>,
        exclude: Vec<String>,
    ) -> Result<libslop::AccountInfo, Error> {
        match self
            .request(libslop::RequestBody::SelectAccountPool {
                name,
                preferred,
                exclude,
            })
            .await?
        {
            libslop::ResponseBody::AccountPoolSelected { account } => Ok(account),
            other => Err(Error::UnexpectedResponse(format!("{other:?}"))),
        }
    }

    pub async fn kill(&mut self, pane_id: String) -> Result<String, Error> {
        self.kill_with_options(pane_id, None).await
    }

    pub async fn kill_with_options(
        &mut self,
        pane_id: String,
        provider_options: Option<serde_json::Value>,
    ) -> Result<String, Error> {
        match self
            .request(libslop::RequestBody::Kill {
                pane_id,
                provider_options,
            })
            .await?
        {
            libslop::ResponseBody::Kill { pane_id } => Ok(pane_id),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn send_prompt(
        &mut self,
        pane_id: String,
        prompt: String,
        timeout_secs: u64,
        interrupt: bool,
    ) -> Result<String, Error> {
        self.send_prompt_with_options(pane_id, prompt, timeout_secs, interrupt, None)
            .await
    }

    pub async fn send_prompt_with_options(
        &mut self,
        pane_id: String,
        prompt: String,
        timeout_secs: u64,
        interrupt: bool,
        provider_options: Option<serde_json::Value>,
    ) -> Result<String, Error> {
        // Send waits for slopd's server-side timeout plus a margin.
        let client_timeout =
            std::time::Duration::from_secs(timeout_secs + Self::REQUEST_TIMEOUT_SECS);
        match self
            .request_with_timeout(
                libslop::RequestBody::Send {
                    provider_options,
                    pane_id,
                    prompt,
                    timeout_secs,
                    interrupt,
                },
                client_timeout,
            )
            .await?
        {
            libslop::ResponseBody::Sent { pane_id } => Ok(pane_id),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn interrupt(&mut self, pane_id: String) -> Result<String, Error> {
        self.interrupt_with_options(pane_id, None).await
    }

    pub async fn interrupt_with_options(
        &mut self,
        pane_id: String,
        provider_options: Option<serde_json::Value>,
    ) -> Result<String, Error> {
        match self
            .request(libslop::RequestBody::Interrupt {
                pane_id,
                provider_options,
            })
            .await?
        {
            libslop::ResponseBody::Interrupted { pane_id } => Ok(pane_id),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn hook(
        &mut self,
        event: String,
        payload: serde_json::Value,
        pane_id: Option<String>,
        tmux: Option<String>,
    ) -> Result<(), Error> {
        match self
            .request(libslop::RequestBody::Hook {
                event,
                payload,
                pane_id,
                tmux,
            })
            .await?
        {
            libslop::ResponseBody::Hooked => Ok(()),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn tmux_hook(&mut self, event: String, pane_id: Option<String>) -> Result<(), Error> {
        match self
            .request(libslop::RequestBody::TmuxHook { event, pane_id })
            .await?
        {
            libslop::ResponseBody::TmuxHooked => Ok(()),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn tag(&mut self, pane_id: String, tag: String) -> Result<(String, String), Error> {
        match self
            .request(libslop::RequestBody::Tag {
                pane_id,
                tag,
                remove: false,
            })
            .await?
        {
            libslop::ResponseBody::Tagged { pane_id, tag } => Ok((pane_id, tag)),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn untag(&mut self, pane_id: String, tag: String) -> Result<(String, String), Error> {
        match self
            .request(libslop::RequestBody::Tag {
                pane_id,
                tag,
                remove: true,
            })
            .await?
        {
            libslop::ResponseBody::Untagged { pane_id, tag } => Ok((pane_id, tag)),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn tags(&mut self, pane_id: String) -> Result<Vec<String>, Error> {
        match self.request(libslop::RequestBody::Tags { pane_id }).await? {
            libslop::ResponseBody::Tags { pane_id: _, tags } => Ok(tags),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn acquire_lease(
        &mut self,
        scope: String,
        ttl_secs: u64,
        grace_secs: u64,
        expiry_policy: libslop::LeaseExpiryPolicy,
    ) -> Result<libslop::LeaseGrant, Error> {
        match self
            .request(libslop::RequestBody::LeaseAcquire {
                scope,
                ttl_secs,
                grace_secs,
                expiry_policy,
            })
            .await?
        {
            libslop::ResponseBody::LeaseGranted { lease } => Ok(lease),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn renew_lease(&mut self, lease_id: String, generation: u64) -> Result<u64, Error> {
        match self
            .request(libslop::RequestBody::LeaseRenew {
                lease_id,
                generation,
            })
            .await?
        {
            libslop::ResponseBody::LeaseRenewed { expires_at } => Ok(expires_at),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn release_lease(&mut self, lease_id: String, generation: u64) -> Result<(), Error> {
        match self
            .request(libslop::RequestBody::LeaseRelease {
                lease_id,
                generation,
            })
            .await?
        {
            libslop::ResponseBody::LeaseReleased => Ok(()),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn attach_lease(
        &mut self,
        pane_id: String,
        lease_id: String,
        generation: u64,
    ) -> Result<String, Error> {
        match self
            .request(libslop::RequestBody::LeaseAttach {
                pane_id,
                lease_id,
                generation,
            })
            .await?
        {
            libslop::ResponseBody::LeaseAttached { pane_id } => Ok(pane_id),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    pub async fn read_transcript(
        &mut self,
        pane_id: String,
        before_cursor: Option<u64>,
        limit: u64,
    ) -> Result<Vec<libslop::Record>, Error> {
        match self
            .request(libslop::RequestBody::ReadTranscript {
                pane_id,
                before_cursor,
                limit,
            })
            .await?
        {
            libslop::ResponseBody::TranscriptPage { records } => Ok(records),
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }

    /// Send a prompt to panes matching filters, with selection mode.
    ///
    /// Returns the list of pane IDs that were successfully sent to.
    pub async fn send_filtered(
        &mut self,
        filters: &[(String, String)],
        prompt: &str,
        select: &SelectMode,
        timeout_secs: u64,
        interrupt: bool,
    ) -> Result<Vec<String>, Error> {
        self.send_filtered_with_options(filters, prompt, select, timeout_secs, interrupt, None)
            .await
    }

    pub async fn send_filtered_with_options(
        &mut self,
        filters: &[(String, String)],
        prompt: &str,
        select: &SelectMode,
        timeout_secs: u64,
        interrupt: bool,
        provider_options: Option<serde_json::Value>,
    ) -> Result<Vec<String>, Error> {
        let all_panes = self.ps().await?;
        let matched = apply_filters(all_panes, filters);

        let filter_desc = filters
            .iter()
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join(", ");

        let target_pane_ids: Vec<String> = match select {
            SelectMode::One => {
                if matched.len() != 1 {
                    return Err(Error::SelectError(format!(
                        "expected exactly one pane matching {}, found {}",
                        filter_desc,
                        matched.len()
                    )));
                }
                vec![matched.into_iter().next().unwrap().pane_id]
            }
            SelectMode::Any => {
                if matched.is_empty() {
                    return Err(Error::SelectError(format!(
                        "no panes match filter {}",
                        filter_desc
                    )));
                }
                use std::time::{SystemTime, UNIX_EPOCH};
                let idx = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .subsec_nanos() as usize
                    % matched.len();
                vec![matched.into_iter().nth(idx).unwrap().pane_id]
            }
            SelectMode::All => {
                if matched.is_empty() {
                    return Err(Error::SelectError(format!(
                        "no panes match filter {}",
                        filter_desc
                    )));
                }
                matched.into_iter().map(|p| p.pane_id).collect()
            }
        };

        // In multiplexed mode we must go through request() one at a time,
        // since the demux task handles routing.
        let client_timeout =
            std::time::Duration::from_secs(timeout_secs + Self::REQUEST_TIMEOUT_SECS);
        if self.demux.is_some() {
            let mut out = Vec::new();
            for pane_id in target_pane_ids {
                let body = libslop::RequestBody::Send {
                    provider_options: provider_options.clone(),
                    pane_id: pane_id.clone(),
                    prompt: prompt.to_string(),
                    timeout_secs,
                    interrupt,
                };
                match self.request_with_timeout(body, client_timeout).await? {
                    libslop::ResponseBody::Sent { pane_id } => out.push(pane_id),
                    libslop::ResponseBody::Error { message } => {
                        return Err(Error::Server(format!(
                            "error sending to {}: {}",
                            pane_id, message
                        )));
                    }
                    _ => {
                        return Err(Error::Server(format!(
                            "unexpected response for {}",
                            pane_id
                        )));
                    }
                }
            }
            return Ok(out);
        }

        // Direct mode: pipeline all requests, then collect responses by ID.
        let mut pending: HashMap<u64, String> = HashMap::new();
        for pane_id in &target_pane_ids {
            let id = self.alloc_id();
            let body = libslop::RequestBody::Send {
                provider_options: provider_options.clone(),
                pane_id: pane_id.clone(),
                prompt: prompt.to_string(),
                timeout_secs,
                interrupt,
            };
            let request = libslop::Request { id, body };
            self.write_request(&request).await?;
            pending.insert(id, pane_id.clone());
        }

        let lines = self
            .lines
            .as_mut()
            .expect("lines must be present in direct mode");
        let mut results: HashMap<u64, libslop::ResponseBody> = HashMap::new();
        let read_loop = async {
            while results.len() < pending.len() {
                match lines.next_line().await? {
                    Some(line) => {
                        debug!("received: {}", line);
                        let response: libslop::Response = serde_json::from_str(&line)?;
                        if pending.contains_key(&response.id) {
                            results.insert(response.id, response.body);
                        }
                    }
                    None => return Err(Error::ConnectionClosed),
                }
            }
            Ok::<(), Error>(())
        };
        tokio::time::timeout(client_timeout, read_loop)
            .await
            .map_err(|_| Error::Timeout)??;

        // Return results in send order.
        let mut out = Vec::new();
        let mut ids: Vec<u64> = pending.keys().copied().collect();
        ids.sort();
        for req_id in ids {
            let pane_id = &pending[&req_id];
            match &results[&req_id] {
                libslop::ResponseBody::Sent { pane_id } => out.push(pane_id.clone()),
                libslop::ResponseBody::Error { message } => {
                    return Err(Error::Server(format!(
                        "error sending to {}: {}",
                        pane_id, message
                    )));
                }
                _ => {
                    return Err(Error::Server(format!(
                        "unexpected response for {}",
                        pane_id
                    )));
                }
            }
        }

        Ok(out)
    }

    /// Subscribe to events. Returns a Subscription handle; the client remains
    /// usable for further requests on the same connection.
    pub async fn subscribe(
        &mut self,
        filters: Vec<libslop::EventFilter>,
    ) -> Result<Subscription, Error> {
        self.ensure_demux();

        let id = self.alloc_id();
        let request = libslop::Request {
            id,
            body: libslop::RequestBody::Subscribe { filters },
        };

        // Register the subscription channel *before* sending so we don't miss
        // the Subscribed confirmation.
        let (tx, rx) = mpsc::unbounded_channel();
        let demux = Arc::clone(self.demux.as_ref().unwrap());
        demux.lock().await.subscriptions.insert(id, tx);

        self.write_request(&request).await?;

        // Wait for the Subscribed confirmation.
        let mut rx = rx;
        // Exactly one response is expected: the Subscribed confirmation, or an
        // error. (Not a loop — every branch resolves on the first message.)
        match rx.recv().await {
            Some(response) => match response.body {
                libslop::ResponseBody::Subscribed => {}
                libslop::ResponseBody::Error { message } => {
                    demux.lock().await.subscriptions.remove(&id);
                    return Err(Error::Server(message));
                }
                other => {
                    demux.lock().await.subscriptions.remove(&id);
                    return Err(Error::UnexpectedResponse(format!("{:?}", other)));
                }
            },
            None => {
                return Err(Error::ConnectionClosed);
            }
        }

        Ok(Subscription { rx, id })
    }

    /// Subscribe to a pane's transcript with replay. Returns a Subscription
    /// handle; the client remains usable for further requests.
    pub async fn subscribe_transcript(
        &mut self,
        pane_id: String,
        last_n: u64,
    ) -> Result<Subscription, Error> {
        self.ensure_demux();

        let id = self.alloc_id();
        let request = libslop::Request {
            id,
            body: libslop::RequestBody::SubscribeTranscript { pane_id, last_n },
        };

        let (tx, rx) = mpsc::unbounded_channel();
        let demux = Arc::clone(self.demux.as_ref().unwrap());
        demux.lock().await.subscriptions.insert(id, tx);

        self.write_request(&request).await?;

        // Wait for the Subscribed confirmation.
        let mut rx = rx;
        // Exactly one response is expected: the Subscribed confirmation, or an
        // error. (Not a loop — every branch resolves on the first message.)
        match rx.recv().await {
            Some(response) => match response.body {
                libslop::ResponseBody::Subscribed => {}
                libslop::ResponseBody::Error { message } => {
                    demux.lock().await.subscriptions.remove(&id);
                    return Err(Error::Server(message));
                }
                other => {
                    demux.lock().await.subscriptions.remove(&id);
                    return Err(Error::UnexpectedResponse(format!("{:?}", other)));
                }
            },
            None => {
                return Err(Error::ConnectionClosed);
            }
        }

        Ok(Subscription { rx, id })
    }

    /// Cancel an active subscription. The server will stop streaming records
    /// for the given subscription.
    pub async fn unsubscribe(&mut self, subscription: &Subscription) -> Result<(), Error> {
        self.unsubscribe_by_id(subscription.id).await
    }

    /// Cancel an active subscription by its request ID.
    pub async fn unsubscribe_by_id(&mut self, subscription_id: u64) -> Result<(), Error> {
        match self
            .request(libslop::RequestBody::Unsubscribe { subscription_id })
            .await?
        {
            libslop::ResponseBody::Unsubscribed { .. } => {
                if let Some(ref demux) = self.demux {
                    demux.lock().await.subscriptions.remove(&subscription_id);
                }
                Ok(())
            }
            other => Err(Error::UnexpectedResponse(format!("{:?}", other))),
        }
    }
}

/// A subscription stream that yields Record items from slopd.
pub struct Subscription {
    rx: mpsc::UnboundedReceiver<libslop::Response>,
    id: u64,
}

/// The result of calling `next()` on a Subscription.
pub enum SubscriptionItem {
    Record(libslop::Record),
    Subscribed,
}

impl Subscription {
    /// The request ID of this subscription (needed for unsubscribe).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Read the next record from the subscription.
    /// Returns `Ok(None)` when the connection closes or the subscription is cancelled.
    pub async fn next(&mut self) -> Result<Option<SubscriptionItem>, Error> {
        match self.rx.recv().await {
            Some(response) => {
                debug!("subscription {}: received {:?}", self.id, response.body);
                match response.body {
                    libslop::ResponseBody::Record(record) => {
                        Ok(Some(SubscriptionItem::Record(record)))
                    }
                    libslop::ResponseBody::Subscribed => Ok(Some(SubscriptionItem::Subscribed)),
                    libslop::ResponseBody::Error { message } => Err(Error::Server(message)),
                    _ => Ok(None),
                }
            }
            None => Ok(None),
        }
    }
}

/// Build the EventFilter list for `listen`/`wait` from CLI-shaped inputs.
///
/// Empty hooks/events/transcripts and no pane/session/where means "match
/// everything" (empty filter list). If only pane/session/where are set,
/// returns a single catch-all filter scoped to those constraints. Path
/// predicates from `--where` are AND-ed into every emitted filter so they
/// apply uniformly across hook/event/transcript sources.
pub fn build_listen_filters(
    hooks: Vec<String>,
    events: Vec<String>,
    transcripts: Vec<String>,
    pane_id: Option<String>,
    session_id: Option<String>,
    where_preds: Vec<libslop::PayloadPredicate>,
) -> Vec<libslop::EventFilter> {
    if hooks.is_empty()
        && events.is_empty()
        && transcripts.is_empty()
        && pane_id.is_none()
        && session_id.is_none()
        && where_preds.is_empty()
    {
        return vec![];
    }
    if hooks.is_empty() && events.is_empty() && transcripts.is_empty() {
        return vec![libslop::EventFilter {
            pane_id,
            session_id,
            payload_path_match: where_preds,
            ..Default::default()
        }];
    }
    let hook_filters = hooks.into_iter().map(|h| libslop::EventFilter {
        source: Some("hook".to_string()),
        event_type: Some(h),
        pane_id: pane_id.clone(),
        session_id: session_id.clone(),
        payload_path_match: where_preds.clone(),
        ..Default::default()
    });
    let event_filters = events.into_iter().map(|e| libslop::EventFilter {
        source: Some("slopd".to_string()),
        event_type: Some(e),
        pane_id: pane_id.clone(),
        session_id: None,
        payload_path_match: where_preds.clone(),
        ..Default::default()
    });
    let transcript_filters = transcripts.into_iter().map(|t| libslop::EventFilter {
        source: Some("transcript".to_string()),
        event_type: Some(t),
        pane_id: pane_id.clone(),
        session_id: session_id.clone(),
        payload_path_match: where_preds.clone(),
        ..Default::default()
    });
    hook_filters
        .chain(event_filters)
        .chain(transcript_filters)
        .collect()
}

/// CLI helper: parse `--until` / `--where` flag values into the shared
/// `libslop::PayloadPredicate` type, mapping libslop's String error into our
/// `Error::FilterError`.
pub fn parse_payload_predicates(raw: Vec<String>) -> Result<Vec<libslop::PayloadPredicate>, Error> {
    libslop::parse_payload_predicates(raw).map_err(Error::FilterError)
}

/// Print the `{"subscribed":true}` confirmation, then print every Record from
/// the subscription as a JSON line. After printing each record, `should_stop`
/// is consulted; returning true ends the loop with `Ok(())`. Returns
/// `Err(ConnectionClosed)` if the subscription closes before that. Used by
/// both `listen` (never stops on its own) and `wait` (stops on first match).
async fn print_subscription_until<F>(
    subscription: &mut Subscription,
    mut should_stop: F,
) -> Result<(), Error>
where
    F: FnMut(&libslop::Record) -> bool,
{
    println!("{{\"subscribed\":true}}");
    loop {
        match subscription.next().await? {
            Some(SubscriptionItem::Record(record)) => {
                println!("{}", serde_json::to_string(&record).unwrap());
                if should_stop(&record) {
                    return Ok(());
                }
            }
            Some(SubscriptionItem::Subscribed) => {}
            None => return Err(Error::ConnectionClosed),
        }
    }
}

/// Build a synthetic `CurrentState` record for a pane's current state. Used by
/// `--seed-current` to short-circuit the wait when the pane already satisfies
/// the predicates. The payload mirrors what a real `DetailedStateChange` carries
/// (`state` and `detailed_state`) plus the pane's `session_id`, so predicates
/// against any of those work against the seed.
fn build_seed_record(pane: &libslop::PaneInfo) -> libslop::Record {
    let payload = serde_json::json!({
        "state": pane.state.as_str(),
        "detailed_state": pane.detailed_state.as_str(),
        "session_id": pane.session_id,
        "seeded_current": true,
    });
    libslop::Record {
        cursor: None,
        source: "slopd".to_string(),
        event_type: "CurrentState".to_string(),
        pane_id: Some(pane.pane_id.clone()),
        payload,
    }
}

/// If `--seed-current` is set and the current snapshot of the targeted pane
/// satisfies all `--where` and `--until` predicates, return a synthetic
/// `CurrentState` record. Returns `Ok(None)` to fall through to live event
/// waiting. Skipped (returns None) when `--hook`/`--transcript` filters are
/// set or when `--event` excludes state-relevant types, because the seed
/// represents a steady state — not a hook/transcript record.
#[allow(clippy::too_many_arguments)] // mirrors the wait/listen CLI filter surface
async fn seed_current_if_match<R, W>(
    client: &mut Client<R, W>,
    pane_id: Option<&str>,
    session_id: Option<&str>,
    hooks: &[String],
    events: &[String],
    transcripts: &[String],
    where_preds: &[libslop::PayloadPredicate],
    until_preds: &[libslop::PayloadPredicate],
) -> Result<Option<libslop::Record>, Error>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    // The synthetic event is conceptually "slopd / state", not a hook or a
    // transcript record. If the user is filtering on those sources we can't
    // honestly seed.
    if !hooks.is_empty() || !transcripts.is_empty() {
        return Ok(None);
    }
    // If --event is set, only seed when one of the requested event types is a
    // state-relevant kind. Otherwise the seed would silently match an event
    // the user didn't actually ask for.
    if !events.is_empty() {
        const STATE_EVENTS: &[&str] = &["CurrentState", "StateChange", "DetailedStateChange"];
        if !events.iter().any(|e| STATE_EVENTS.contains(&e.as_str())) {
            return Ok(None);
        }
    }

    let panes = client.ps().await?;
    for pane in &panes {
        if let Some(pid) = pane_id
            && pane.pane_id != pid
        {
            continue;
        }
        if let Some(sid) = session_id
            && pane.session_id.as_deref() != Some(sid)
        {
            continue;
        }
        let record = build_seed_record(pane);
        if !libslop::predicates_match(&record.payload, where_preds) {
            continue;
        }
        if !libslop::predicates_match(&record.payload, until_preds) {
            continue;
        }
        return Ok(Some(record));
    }
    Ok(None)
}

/// Run the Listen command: build filters, subscribe, print events until SIGTERM or EOF.
#[allow(clippy::too_many_arguments)] // mirrors the `listen` CLI flag surface
pub async fn execute_listen<R, W>(
    client: &mut Client<R, W>,
    hooks: Vec<String>,
    events: Vec<String>,
    transcripts: Vec<String>,
    pane_id: Option<String>,
    session_id: Option<String>,
    where_preds: Vec<String>,
    replay: Option<u64>,
) -> Result<(), Error>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    let where_parsed = parse_payload_predicates(where_preds)?;
    let (pane_id, session_id) = resolve_pane_id_or_session(pane_id, session_id)?;
    let mut subscription = if let Some(last_n) = replay {
        if !where_parsed.is_empty() {
            eprintln!(
                "error: --where is incompatible with --replay (transcript replay does not filter by payload)"
            );
            std::process::exit(2);
        }
        let replay_pane_id = match pane_id {
            Some(ref id) => id.clone(),
            None => {
                // The user may have passed a UUID for --pane-id; we already
                // routed it to session_id, but --replay needs a real tmux pane.
                if session_id.is_some() {
                    eprintln!(
                        "error: --replay requires a tmux pane id (e.g. %42), not a session UUID"
                    );
                } else {
                    eprintln!("error: --replay requires --pane-id");
                }
                std::process::exit(2);
            }
        };
        client.subscribe_transcript(replay_pane_id, last_n).await?
    } else {
        let filters = build_listen_filters(
            hooks,
            events,
            transcripts,
            pane_id,
            session_id,
            where_parsed,
        );
        client.subscribe(filters).await?
    };

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("failed to install SIGTERM handler");

    // listen never stops voluntarily, so should_stop is always false; only
    // SIGTERM or EOF (returned as Err::ConnectionClosed) breaks the loop.
    tokio::select! {
        _ = sigterm.recv() => Ok(()),
        result = print_subscription_until(&mut subscription, |_| false) => {
            match result {
                Err(Error::ConnectionClosed) => Ok(()),
                other => other,
            }
        }
    }
}

/// Run the Wait command: subscribe with the listen-shaped filters, then print
/// records as JSON lines exactly like `listen` does. Exits 0 after printing the
/// first record that satisfies all `--until` predicates; exits 2 on timeout.
///
/// Before entering the live wait, the pane's current state is snapshotted via
/// `ps` and checked against the predicates: if the snapshot already matches, a
/// synthetic `CurrentState` record is emitted and the wait exits 0 without
/// consuming any event. This closes the subscribe-then-snapshot race. Skipped
/// (falls through to live waiting) when `no_snapshot` is set, when neither
/// `--pane-id` nor `--session-id` is set, or when filters constrain to
/// sources other than slopd state.
#[allow(clippy::too_many_arguments)] // mirrors the `wait` CLI flag surface
pub async fn execute_wait<R, W>(
    client: &mut Client<R, W>,
    hooks: Vec<String>,
    events: Vec<String>,
    transcripts: Vec<String>,
    pane_id: Option<String>,
    session_id: Option<String>,
    where_preds: Vec<String>,
    until: Vec<String>,
    no_snapshot: bool,
    timeout_secs: u64,
) -> Result<(), Error>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    let predicates = parse_payload_predicates(until)?;
    let where_parsed = parse_payload_predicates(where_preds)?;
    let (pane_id, session_id) = resolve_pane_id_or_session(pane_id, session_id)?;

    // Subscribe FIRST so we don't miss a transition between seed-check and
    // wait-start. If the snapshot matches we emit the synthetic record and
    // exit without consuming any event.
    let filters = build_listen_filters(
        hooks.clone(),
        events.clone(),
        transcripts.clone(),
        pane_id.clone(),
        session_id.clone(),
        where_parsed.clone(),
    );
    let mut subscription = client.subscribe(filters).await?;
    println!("{{\"subscribed\":true}}");

    if !no_snapshot && (pane_id.is_some() || session_id.is_some()) {
        let seeded = seed_current_if_match(
            client,
            pane_id.as_deref(),
            session_id.as_deref(),
            &hooks,
            &events,
            &transcripts,
            &where_parsed,
            &predicates,
        )
        .await?;
        if let Some(record) = seeded {
            println!("{}", serde_json::to_string(&record).unwrap());
            return Ok(());
        }
    }

    let wait_loop = async {
        loop {
            match subscription.next().await? {
                Some(SubscriptionItem::Record(record)) => {
                    println!("{}", serde_json::to_string(&record).unwrap());
                    if libslop::predicates_match(&record.payload, &predicates) {
                        return Ok(());
                    }
                }
                Some(SubscriptionItem::Subscribed) => {}
                None => return Err(Error::ConnectionClosed),
            }
        }
    };

    if timeout_secs == 0 {
        return wait_loop.await;
    }

    let duration = std::time::Duration::from_secs(timeout_secs);
    match tokio::time::timeout(duration, wait_loop).await {
        Ok(result) => result,
        Err(_) => {
            eprintln!(
                "error: timed out after {}s waiting for matching event",
                timeout_secs
            );
            std::process::exit(2);
        }
    }
}

/// Settle window: once the freshly-spawned pane first reaches a non-booting
/// detailed state we keep watching this long for an early death (SessionEnd or
/// PaneDestroyed) before declaring success. The pane reaches `ready` at
/// SessionStart but a broken session (e.g. a bad `--resume` target) exits
/// ~1-2s *later* with `reason=prompt_input_exit`, so success cannot be declared
/// the instant `ready` is observed — we must outlast that failure window.
const RUN_SETTLE: std::time::Duration = std::time::Duration::from_secs(3);

fn run_settle_duration() -> std::time::Duration {
    #[cfg(feature = "testing")]
    if let Some(ms) = std::env::var("SLOPD_TEST_RUN_SETTLE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return std::time::Duration::from_millis(ms);
    }
    RUN_SETTLE
}

/// Optional diagnostics about why a pane died, used to enrich the `run` error.
/// The two death paths populate different fields: the SessionEnd hook carries a
/// `reason`; slopd's reconciler-emitted PaneDestroyed carries the captured
/// `output` (the pane's final screen) and the process `exit_status`.
#[derive(Default)]
struct PaneDeathDiagnostics<'a> {
    /// SessionEnd `reason` (hook path), e.g. `prompt_input_exit`.
    reason: Option<&'a str>,
    /// Process exit status from tmux's `pane_dead_status` (PaneDestroyed path).
    exit_status: Option<i64>,
    /// Tail of the pane's final screen captured at death (PaneDestroyed path).
    output: Option<&'a str>,
}

/// Build the user-facing error for a pane that died during the readiness wait.
/// Beyond the bare "died before becoming ready", this folds in whatever
/// diagnostics we observed — the SessionEnd reason, the process exit status, and
/// the pane's captured final output — so the caller learns *why* it died instead
/// of just *that* it died.
fn run_died_error(pane_id: &str, diag: PaneDeathDiagnostics) -> Error {
    let mut msg = format!("pane {} died before becoming ready", pane_id);
    // A parenthetical qualifier: prefer the SessionEnd reason, else the exit code.
    if let Some(r) = diag.reason {
        msg.push_str(&format!(" (session ended: {})", r));
    } else if let Some(code) = diag.exit_status {
        msg.push_str(&format!(" (exit status {})", code));
    }
    // The captured final screen, if any — this is the actual error the process
    // (e.g. claude) printed on its way out.
    if let Some(out) = diag.output.map(str::trim_end).filter(|s| !s.is_empty()) {
        msg.push_str("\n--- last output from the pane ---\n");
        msg.push_str(out);
    }
    Error::RunFailed(msg)
}

/// Resolve a `--start-directory` value before sending it to slopd.
///
/// slopd is a daemon with its own (arbitrary) working directory, so a *relative*
/// path like `.` is meaningless by the time it arrives there: slopd would
/// resolve it against the daemon's cwd, not the directory the user ran `slopctl`
/// from. Make relative paths absolute against slopctl's own cwd so they mean
/// what the caller expects.
///
/// Paths beginning with `~` or containing `$VAR` are left untouched on purpose:
/// slopd expands those against *its* environment, so a quoted `~` resolves to
/// the daemon's (possibly remote) home. Already-absolute paths pass through
/// unchanged.
/// Whether a `--start-directory` is left for slopd to interpret rather than
/// resolved by the client: `~`/`$VAR` (expanded against slopd's environment) and
/// already-absolute paths. Anything else is relative to the caller's cwd.
fn start_directory_deferred_to_daemon(path: &std::path::Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with('~') || s.contains('$') || path.is_absolute()
}

fn resolve_local_start_directory(path: PathBuf) -> PathBuf {
    if start_directory_deferred_to_daemon(&path) {
        return path;
    }
    match std::env::current_dir() {
        Ok(cwd) => cwd.join(path),
        Err(_) => path,
    }
}

/// Validate a `--start-directory` for a remote connection, where the
/// client's cwd is meaningless on the server. `~`/`$VAR` and absolute paths defer
/// to the remote (resolved there); a relative path is ambiguous and rejected so
/// it can't silently resolve against the wrong machine's filesystem.
fn check_remote_start_directory(path: &std::path::Path) -> Result<(), Error> {
    if start_directory_deferred_to_daemon(path) {
        Ok(())
    } else {
        Err(Error::RunFailed(format!(
            "relative --start-directory {:?} is ambiguous over a remote connection \
             (it would resolve on the client, not the server); use an absolute path \
             or one starting with ~ or $VAR",
            path
        )))
    }
}

/// Run the Run command. By default this waits for the freshly-spawned pane to
/// become ready before returning, turning a silently-dead pane into a visible
/// failure:
///
/// - the pane reaches a live state and survives a short settle window →
///   print the pane id and exit 0 (same output as before).
/// - a `SessionEnd` hook or `PaneDestroyed` event for the pane arrives first →
///   return an error (non-zero exit), including the SessionEnd `reason` if seen.
/// - the ready timeout elapses before the pane becomes live → print the pane id
///   (so the caller can still investigate) and exit 2.
///
/// With `no_wait` it restores the historical fire-and-forget behaviour: issue
/// the Run request and print the pane id as soon as the pane is created.
///
/// Correctness rests on slopd handling a connection's requests sequentially: we
/// Subscribe (which registers our broadcast receiver) and wait for the
/// confirmation *before* issuing Run, so we cannot miss the new pane's state
/// transitions or an early death — including the `SessionStart`/`SessionEnd`
/// hooks, which broadcast to the same channel. The pane id isn't known at
/// subscribe time, so we subscribe to the relevant event *types* across all
/// panes and filter by pane id on the client side once Run returns.
#[allow(clippy::too_many_arguments)] // mirrors the `run` CLI flag surface (+account)
pub async fn execute_run<R, W>(
    client: &mut Client<R, W>,
    parent_pane_id: Option<String>,
    extra_args: Vec<String>,
    start_directory: Option<PathBuf>,
    env: Vec<(String, String)>,
    account: Option<String>,
    backend: Option<libslop::Backend>,
    no_wait: bool,
    ready_timeout_secs: u64,
    tags: Vec<String>,
    provider_options: Option<serde_json::Value>,
) -> Result<(), Error>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    if no_wait {
        let pane_id = client
            .run_with_tags(
                parent_pane_id,
                extra_args,
                start_directory,
                env,
                account,
                backend,
                tags,
                provider_options,
            )
            .await?;
        println!("{}", pane_id);
        return Ok(());
    }

    let mut subscription = client.subscribe(ready_event_filters()).await?;

    let pane_id = client
        .run_with_tags(
            parent_pane_id,
            extra_args,
            start_directory,
            env,
            account,
            backend,
            tags,
            provider_options,
        )
        .await?;

    wait_pane_ready(&mut subscription, pane_id, ready_timeout_secs).await
}

/// The event filters a `run`/`fork` readiness wait subscribes to: the pane's
/// detailed-state transitions (to see it go live), plus the two death signals
/// (`PaneDestroyed`, `SessionEnd`) so a pane that dies while booting fails fast
/// instead of hanging until the timeout.
fn ready_event_filters() -> Vec<libslop::EventFilter> {
    vec![
        libslop::EventFilter {
            source: Some("slopd".to_string()),
            event_type: Some("DetailedStateChange".to_string()),
            ..Default::default()
        },
        libslop::EventFilter {
            source: Some("slopd".to_string()),
            event_type: Some("PaneDestroyed".to_string()),
            ..Default::default()
        },
        libslop::EventFilter {
            source: Some("hook".to_string()),
            event_type: Some("SessionEnd".to_string()),
            ..Default::default()
        },
    ]
}

/// Wait for a freshly-spawned pane to become ready, printing its id on success.
/// `subscription` must have been created (with `ready_event_filters`) *before*
/// the pane was spawned, so no early state change is missed. Shared by `run` and
/// `fork`. On a clean timeout it prints the id and exits the process with code 2
/// (the pane is left alive for investigation); if the pane dies it returns an
/// enriched error.
async fn wait_pane_ready(
    subscription: &mut Subscription,
    pane_id: String,
    ready_timeout_secs: u64,
) -> Result<(), Error> {
    let overall_deadline =
        std::time::Instant::now() + std::time::Duration::from_secs(ready_timeout_secs);
    // Set once the pane first reaches a live (non-booting) state; thereafter the
    // wait races this settle deadline instead of the overall ready timeout.
    let mut settle_deadline: Option<std::time::Instant> = None;

    loop {
        let deadline = settle_deadline.unwrap_or(overall_deadline);
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            if settle_deadline.is_some() {
                // Became live and survived the settle window: healthy.
                println!("{}", pane_id);
                return Ok(());
            }
            // Never became live within the budget. Print the id anyway so the
            // caller can investigate, then exit non-zero.
            println!("{}", pane_id);
            eprintln!(
                "error: timed out after {}s waiting for pane {} to become ready",
                ready_timeout_secs, pane_id,
            );
            std::process::exit(2);
        }

        match tokio::time::timeout(remaining, subscription.next()).await {
            Err(_) => continue, // deadline hit mid-recv; re-evaluate at top of loop
            Ok(Ok(Some(SubscriptionItem::Record(record)))) => {
                if record.pane_id.as_deref() != Some(pane_id.as_str()) {
                    continue;
                }
                match (record.source.as_str(), record.event_type.as_str()) {
                    ("hook", "SessionEnd") => {
                        let reason = record.payload.get("reason").and_then(|v| v.as_str());
                        return Err(run_died_error(
                            &pane_id,
                            PaneDeathDiagnostics {
                                reason,
                                ..Default::default()
                            },
                        ));
                    }
                    ("slopd", "PaneDestroyed") => {
                        // slopd's reconciler enriches this with the dead pane's
                        // exit status and captured final screen (when remain-on-exit
                        // let it linger long enough to read). Surface both.
                        let exit_status =
                            record.payload.get("exit_status").and_then(|v| v.as_i64());
                        let output = record.payload.get("output").and_then(|v| v.as_str());
                        return Err(run_died_error(
                            &pane_id,
                            PaneDeathDiagnostics {
                                exit_status,
                                output,
                                ..Default::default()
                            },
                        ));
                    }
                    ("slopd", "DetailedStateChange") => {
                        let live = record
                            .payload
                            .get("detailed_state")
                            .and_then(|v| v.as_str())
                            .is_some_and(|s| s != libslop::PaneDetailedState::BootingUp.as_str());
                        if live && settle_deadline.is_none() {
                            settle_deadline =
                                Some(std::time::Instant::now() + run_settle_duration());
                        }
                    }
                    _ => {}
                }
            }
            Ok(Ok(Some(SubscriptionItem::Subscribed))) => {}
            Ok(Ok(None)) | Ok(Err(_)) => {
                return Err(Error::RunFailed(format!(
                    "lost connection to slopd while waiting for pane {} to become ready",
                    pane_id,
                )));
            }
        }
    }
}

/// Fork counterpart of `execute_run`: subscribe, ask slopd to fork the source
/// pane, then wait for the new pane to become ready. Mirrors `execute_run`'s
/// readiness/`no_wait` semantics exactly (shared `wait_pane_ready`).
#[allow(clippy::too_many_arguments)] // mirrors the fork CLI flags
pub async fn execute_fork<R, W>(
    client: &mut Client<R, W>,
    source_pane_id: String,
    start_directory: Option<PathBuf>,
    env: Vec<(String, String)>,
    extra_args: Vec<String>,
    no_wait: bool,
    ready_timeout_secs: u64,
    tags: Vec<String>,
    provider_options: Option<serde_json::Value>,
) -> Result<(), Error>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    if no_wait {
        let (pane_id, _session_id) = client
            .fork_with_tags(
                source_pane_id,
                start_directory,
                env,
                extra_args,
                tags,
                provider_options,
            )
            .await?;
        println!("{}", pane_id);
        return Ok(());
    }

    let mut subscription = client.subscribe(ready_event_filters()).await?;

    let (pane_id, _session_id) = client
        .fork_with_tags(
            source_pane_id,
            start_directory,
            env,
            extra_args,
            tags,
            provider_options,
        )
        .await?;

    wait_pane_ready(&mut subscription, pane_id, ready_timeout_secs).await
}

/// Interactive counterpart of `execute_fork`, mirroring `execute_run_interactive`:
/// fork without waiting for readiness, then hand off to the viewer command with
/// its `{pane_id}` placeholder replaced by the new pane id.
#[allow(clippy::too_many_arguments)] // mirrors the fork CLI flags
pub async fn execute_fork_interactive<R, W>(
    client: &mut Client<R, W>,
    source_pane_id: String,
    start_directory: Option<PathBuf>,
    env: Vec<(String, String)>,
    extra_args: Vec<String>,
    viewer: &InteractiveRun,
    tags: Vec<String>,
    provider_options: Option<serde_json::Value>,
) -> Result<(), Error>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    let (pane_id, _session_id) = client
        .fork_with_tags(
            source_pane_id,
            start_directory,
            env,
            extra_args,
            tags,
            provider_options,
        )
        .await?;
    let mut vars: Vec<(&str, &str)> = viewer
        .vars
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    vars.push(("pane_id", &pane_id));
    let argv = libslop::SlopctlConfig::substitute(&viewer.command, &vars);
    run_viewer_command(&argv, viewer.run_type, &pane_id)
}

/// Run for `run --interactive`: create the pane (without waiting for it to
/// become ready), then hand off to the viewer command — its `{}` placeholders
/// replaced with the new pane id — per the configured run type.
#[allow(clippy::too_many_arguments)] // mirrors the `run` CLI flag surface
pub async fn execute_run_interactive<R, W>(
    client: &mut Client<R, W>,
    parent_pane_id: Option<String>,
    extra_args: Vec<String>,
    start_directory: Option<PathBuf>,
    env: Vec<(String, String)>,
    account: Option<String>,
    backend: Option<libslop::Backend>,
    viewer: &InteractiveRun,
    tags: Vec<String>,
    provider_options: Option<serde_json::Value>,
) -> Result<(), Error>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    let pane_id = client
        .run_with_tags(
            parent_pane_id,
            extra_args,
            start_directory,
            env,
            account,
            backend,
            tags,
            provider_options,
        )
        .await?;
    // Pre-resolved vars (socket, session, …) plus the now-known pane id.
    let mut vars: Vec<(&str, &str)> = viewer
        .vars
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    vars.push(("pane_id", &pane_id));
    let argv = libslop::SlopctlConfig::substitute(&viewer.command, &vars);
    run_viewer_command(&argv, viewer.run_type, &pane_id)
}

/// Launch the (already pane-id-substituted) viewer command. `Exec` replaces this
/// process with it (only returns on failure); `Forking` runs it detached in the
/// background, prints the pane id, and returns.
fn run_viewer_command(
    argv: &[String],
    run_type: libslop::RunType,
    pane_id: &str,
) -> Result<(), Error> {
    let Some((program, args)) = argv.split_first() else {
        return Err(Error::RunFailed("interactive_command is empty".to_string()));
    };
    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    match run_type {
        libslop::RunType::Exec => {
            use std::os::unix::process::CommandExt;
            // Replaces the slopctl process on success; only returns on error.
            let err = cmd.exec();
            Err(Error::RunFailed(format!(
                "failed to exec interactive command {:?}: {}",
                argv, err,
            )))
        }
        libslop::RunType::Forking => {
            use std::os::unix::process::CommandExt;
            use std::process::Stdio;
            // Detach: a fresh process group + null stdio so it survives slopctl
            // exiting and doesn't fight over the terminal.
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            cmd.process_group(0);
            cmd.spawn().map_err(|e| {
                Error::RunFailed(format!(
                    "failed to spawn interactive command {:?}: {}",
                    argv, e,
                ))
            })?;
            // Background mode reports the pane id like `run --no-wait` does.
            println!("{}", pane_id);
            Ok(())
        }
    }
}

/// Execute a CommonCommand against the given client.
pub async fn execute_command<R, W>(
    client: &mut Client<R, W>,
    command: CommonCommand,
    ctx: &CommandContext,
) -> Result<(), Error>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    W: tokio::io::AsyncWrite + Unpin,
{
    // Handle Send-with-filter first.
    if let CommonCommand::Send { ref pane_id, .. } = command
        && pane_id.contains('=')
        && let CommonCommand::Send {
            pane_id,
            prompt,
            filters,
            select,
            timeout,
            interrupt,
            provider_options,
        } = command
    {
        let mut all_filters = vec![pane_id];
        all_filters.extend(filters);
        let parsed = parse_filters(all_filters)?;
        let pane_ids = client
            .send_filtered_with_options(
                &parsed,
                &prompt,
                &select,
                timeout,
                interrupt,
                provider_options,
            )
            .await?;
        for id in pane_ids {
            println!("{}", id);
        }
        return Ok(());
    }

    match command {
        CommonCommand::Provider(ProviderCommand::List { json }) => {
            let tools = client.provider_tools().await?;
            if json {
                println!("{}", serde_json::to_string(&tools)?);
            } else {
                for (provider, tools) in tools {
                    for tool in tools {
                        println!("{provider}\t{}\t{}", tool.name, tool.description);
                    }
                }
            }
        }
        CommonCommand::Provider(ProviderCommand::Call {
            pane_id,
            name,
            arguments,
        }) => {
            println!(
                "{}",
                client.call_provider_tool(pane_id, name, arguments).await?
            );
        }
        CommonCommand::Accounts { json } => {
            let accounts = client.accounts().await?;
            if json {
                println!("{}", serde_json::to_string(&accounts).unwrap());
            } else {
                let width = accounts
                    .iter()
                    .map(|a| a.name.len())
                    .max()
                    .unwrap_or(0)
                    .max(7);
                println!(
                    "{:<width$}  {:<8}  {:<7}  {:<3}  CONFIG_DIR",
                    "ACCOUNT", "BACKEND", "DEFAULT", "MCP"
                );
                for account in accounts {
                    let config_dir = account
                        .config_dir
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "(backend default)".to_string());
                    println!(
                        "{:<width$}  {:<8}  {:<7}  {:<3}  {}",
                        account.name,
                        account.backend.canonical_executable(),
                        if account.is_default { "*" } else { "" },
                        if account.mcp { "on" } else { "off" },
                        config_dir
                    );
                }
            }
        }
        CommonCommand::Status { json } => {
            let state = client.status().await?;
            if json {
                println!("{}", serde_json::to_string(&state).unwrap());
            } else {
                println!("uptime: {}s", state.uptime_secs);
                println!("subscribers: {}", state.subscriber_count);
                println!("config_generation: {}", state.config_generation);
                if let Some(n) = state.pending_restore {
                    println!("pending_restore: {} pane(s) — run `slopctl restore`", n);
                }
            }
        }
        CommonCommand::Ps { filters, json } => {
            let parsed = parse_filters(filters)?;
            let all_panes = client.ps().await?;
            let panes = apply_filters(all_panes, &parsed);
            if json {
                println!("{}", serde_json::to_string(&panes).unwrap());
            } else {
                print_ps(panes);
            }
        }
        CommonCommand::Run {
            tags,
            provider_options,
            extra_args,
            start_directory,
            envs,
            env_files,
            account,
            backend,
            interactive,
            no_wait,
            ready_timeout,
        } => {
            let env = build_cli_env(&env_files, &envs)?;
            let backend = match backend.as_deref() {
                Some("claude") => Some(libslop::Backend::Claude),
                Some("opencode") => Some(libslop::Backend::Opencode),
                Some("codex") => Some(libslop::Backend::Codex),
                Some("grok") => Some(libslop::Backend::Grok),
                Some("agy") => Some(libslop::Backend::Agy),
                Some(other) => {
                    return Err(Error::RunFailed(format!(
                        "invalid --backend {other:?}: expected \"claude\", \"opencode\", \"codex\", \"grok\", or \"agy\""
                    )));
                }
                None => None,
            };
            // Resolve / validate --start-directory before the value leaves this
            // process. Over a local socket a relative path resolves against
            // slopctl's cwd; over a remote connection the client's cwd is
            // meaningless on the server, so a relative path is rejected instead.
            let start_directory = if ctx.local {
                start_directory.map(resolve_local_start_directory)
            } else {
                if let Some(ref dir) = start_directory {
                    check_remote_start_directory(dir)?;
                }
                start_directory
            };
            // Pass --account through verbatim; when it's None the daemon inherits
            // the parent pane's account (via parent_pane_id), then default_account.
            if interactive {
                let Some(viewer) = ctx.interactive.as_ref() else {
                    return Err(Error::RunFailed(
                        "`run --interactive` is not supported for remote endpoints".to_string(),
                    ));
                };
                execute_run_interactive(
                    client,
                    ctx.parent_pane_id.clone(),
                    extra_args,
                    start_directory,
                    env,
                    account,
                    backend,
                    viewer,
                    tags,
                    provider_options,
                )
                .await?;
            } else {
                execute_run(
                    client,
                    ctx.parent_pane_id.clone(),
                    extra_args,
                    start_directory,
                    env,
                    account,
                    backend,
                    no_wait,
                    ready_timeout,
                    tags,
                    provider_options,
                )
                .await?;
            }
        }
        CommonCommand::Fork {
            tags,
            provider_options,
            pane_id,
            start_directory,
            envs,
            env_files,
            interactive,
            no_wait,
            ready_timeout,
            extra_args,
        } => {
            let pane_id = pane_id.or(ctx.fallback_pane_id.clone()).ok_or_else(|| {
                Error::RunFailed("<PANE_ID> is required when $TMUX_PANE is not set".to_string())
            })?;
            let env = build_cli_env(&env_files, &envs)?;
            // Resolve / validate --start-directory exactly like `run` (local cwd
            // vs. rejected-over-remote). When omitted, slopd defaults it to the
            // source pane's cwd.
            let start_directory = if ctx.local {
                start_directory.map(resolve_local_start_directory)
            } else {
                if let Some(ref dir) = start_directory {
                    check_remote_start_directory(dir)?;
                }
                start_directory
            };
            if interactive {
                let Some(viewer) = ctx.interactive.as_ref() else {
                    return Err(Error::RunFailed(
                        "`fork --interactive` is not supported for remote endpoints".to_string(),
                    ));
                };
                execute_fork_interactive(
                    client,
                    pane_id,
                    start_directory,
                    env,
                    extra_args,
                    viewer,
                    tags,
                    provider_options,
                )
                .await?;
            } else {
                execute_fork(
                    client,
                    pane_id,
                    start_directory,
                    env,
                    extra_args,
                    no_wait,
                    ready_timeout,
                    tags,
                    provider_options,
                )
                .await?;
            }
        }
        CommonCommand::Kill {
            pane_id,
            provider_options,
        } => {
            let pane_id = client.kill_with_options(pane_id, provider_options).await?;
            println!("{}", pane_id);
        }
        CommonCommand::Send {
            pane_id,
            prompt,
            timeout,
            interrupt,
            provider_options,
            ..
        } => {
            let pane_id = client
                .send_prompt_with_options(pane_id, prompt, timeout, interrupt, provider_options)
                .await?;
            println!("{}", pane_id);
        }
        CommonCommand::Interrupt {
            pane_id,
            provider_options,
        } => {
            let pane_id = client
                .interrupt_with_options(pane_id, provider_options)
                .await?;
            println!("{}", pane_id);
        }
        CommonCommand::Tag { pane_id, tag } => {
            let (pane_id, tag) = client.tag(pane_id, tag).await?;
            println!("{} {}", pane_id, tag);
        }
        CommonCommand::Untag { pane_id, tag } => {
            let (pane_id, tag) = client.untag(pane_id, tag).await?;
            println!("{} {}", pane_id, tag);
        }
        CommonCommand::Tags { pane_id } => {
            let pane_id = pane_id.or(ctx.fallback_pane_id.clone()).unwrap();
            let tags = client.tags(pane_id).await?;
            for tag in tags {
                println!("{}", tag);
            }
        }
        CommonCommand::Transcript {
            pane_id,
            before,
            limit,
        } => {
            let records = client.read_transcript(pane_id, before, limit).await?;
            let out = serde_json::json!({ "records": records });
            println!("{}", out);
        }
        CommonCommand::Listen {
            hooks,
            events,
            transcripts,
            pane_id,
            session_id,
            where_preds,
            replay,
        } => {
            execute_listen(
                client,
                hooks,
                events,
                transcripts,
                pane_id,
                session_id,
                where_preds,
                replay,
            )
            .await?;
        }
        CommonCommand::Wait {
            hooks,
            events,
            transcripts,
            pane_id,
            session_id,
            where_preds,
            until,
            no_snapshot,
            timeout,
        } => {
            execute_wait(
                client,
                hooks,
                events,
                transcripts,
                pane_id,
                session_id,
                where_preds,
                until,
                no_snapshot,
                timeout,
            )
            .await?;
        }
        CommonCommand::Backup => {
            let count = client.backup().await?;
            println!("backed up {} pane(s)", count);
        }
        CommonCommand::Restore { tags } => {
            let restored = client.restore_with_tags(tags).await?;
            println!("restored {} pane(s)", restored);
        }
        CommonCommand::Graveyard { boot, limit, json } => {
            let entries = client.graveyard(boot, limit).await?;
            if json {
                println!("{}", serde_json::to_string(&entries).unwrap());
            } else if !entries.is_empty() {
                let epoch = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                println!("{}", format_graveyard_table(&entries, epoch));
            }
        }
        CommonCommand::Revive {
            tags,
            provider_options,
            target,
            boot,
            envs,
            env_files,
        } => {
            let env = build_cli_env(&env_files, &envs)?;
            let (pane_id, _grave_id) = client
                .revive_with_tags(target, boot, env, tags, provider_options)
                .await?;
            println!("{}", pane_id);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_columns_align_when_values_are_wider_than_headers() {
        let table = format_table(
            &["GRAVE", "PANE", "CREATED"],
            &[vec![
                "019fba29".to_string(),
                "%27".to_string(),
                "6 seconds ago".to_string(),
            ]],
        );
        let mut lines = table.lines();
        let header = lines.next().unwrap();
        let row = lines.next().unwrap();
        assert_eq!(header.find("GRAVE"), row.find("019fba29"));
        assert_eq!(header.find("PANE"), row.find("%27"));
        assert_eq!(header.find("CREATED"), row.find("6 seconds ago"));
        assert!(!table.contains('\t'));
    }

    #[test]
    fn graveyard_table_shows_copyable_ids_for_clustered_uuid_v7_entries() {
        let ids = [
            "019fe160-fd0e-7603-9dd9-d4719fadcf98",
            "019fe160-f53f-7e21-a814-457d32feac67",
        ];
        let entries = ids
            .iter()
            .enumerate()
            .map(|(index, id)| {
                let mut pane = pane_with(libslop::Backend::Claude, "claude", &[]);
                pane.pane_id = format!("%{}", index + 1);
                libslop::GraveEntry {
                    grave_id: (*id).to_string(),
                    tmux_boot_id: "dd427521-a4db-49b3-844a-4ed3d6f75f3d".to_string(),
                    tmux_session_id: "$0".to_string(),
                    destroyed_at: index as u64,
                    cause: "self_exit".to_string(),
                    detected_by: "reconcile_dead_pane".to_string(),
                    pane,
                    revived_at: None,
                    revived_as: None,
                }
            })
            .collect::<Vec<_>>();

        let table = format_graveyard_table(&entries, std::time::Duration::from_secs(2));
        let mut lines = table.lines();
        let header = lines.next().unwrap();
        let first = lines.next().unwrap();
        let second = lines.next().unwrap();
        assert_eq!(header.find("GRAVE_ID"), first.find(ids[0]));
        assert_eq!(header.find("GRAVE_ID"), second.find(ids[1]));
        assert_eq!(
            header.find("BOOT_ID"),
            first.find("dd427521-a4db-49b3-844a-4ed3d6f75f3d")
        );
        assert_eq!(header.find("TMUX_SESSION"), first.find("$0"));
    }

    fn died_msg(diag: PaneDeathDiagnostics) -> String {
        match run_died_error("%28", diag) {
            Error::RunFailed(m) => m,
            other => panic!("expected RunFailed, got {:?}", other),
        }
    }

    #[test]
    fn run_died_error_bare_when_no_diagnostics() {
        assert_eq!(
            died_msg(PaneDeathDiagnostics::default()),
            "pane %28 died before becoming ready"
        );
    }

    #[test]
    fn run_died_error_includes_session_end_reason() {
        let msg = died_msg(PaneDeathDiagnostics {
            reason: Some("prompt_input_exit"),
            ..Default::default()
        });
        assert_eq!(
            msg,
            "pane %28 died before becoming ready (session ended: prompt_input_exit)"
        );
    }

    #[test]
    fn run_died_error_includes_exit_status_and_output() {
        let msg = died_msg(PaneDeathDiagnostics {
            exit_status: Some(1),
            output: Some("Error: invalid setting in .claude/settings.json\n"),
            ..Default::default()
        });
        assert!(
            msg.contains("pane %28 died before becoming ready (exit status 1)"),
            "got: {}",
            msg
        );
        assert!(
            msg.contains("--- last output from the pane ---"),
            "got: {}",
            msg
        );
        assert!(
            msg.contains("Error: invalid setting in .claude/settings.json"),
            "got: {}",
            msg
        );
        // Trailing newline in the captured output is trimmed, not doubled.
        assert!(msg.ends_with("settings.json"), "got: {:?}", msg);
    }

    #[test]
    fn run_died_error_reason_wins_over_exit_status() {
        // The SessionEnd path has a reason but no exit status; if both were ever
        // present, the human-readable reason takes the parenthetical.
        let msg = died_msg(PaneDeathDiagnostics {
            reason: Some("other"),
            exit_status: Some(2),
            ..Default::default()
        });
        assert!(msg.contains("(session ended: other)"), "got: {}", msg);
        assert!(!msg.contains("exit status"), "got: {}", msg);
    }

    #[test]
    fn run_died_error_omits_empty_output_block() {
        // Whitespace-only captured output adds no "last output" block.
        let msg = died_msg(PaneDeathDiagnostics {
            exit_status: Some(37),
            output: Some("   \n  \n"),
            ..Default::default()
        });
        assert_eq!(msg, "pane %28 died before becoming ready (exit status 37)");
    }

    #[test]
    fn check_remote_start_directory_rejects_relative_only() {
        use std::path::Path;
        // Relative paths are ambiguous over a remote link -> rejected.
        assert!(check_remote_start_directory(Path::new(".")).is_err());
        assert!(check_remote_start_directory(Path::new("foo/bar")).is_err());
        // `~`/`$VAR`/absolute defer to the remote -> accepted.
        assert!(check_remote_start_directory(Path::new("~/proj")).is_ok());
        assert!(check_remote_start_directory(Path::new("$HOME/proj")).is_ok());
        assert!(check_remote_start_directory(Path::new("/abs/path")).is_ok());
        // The rejection names the path and explains the remote ambiguity.
        if let Err(Error::RunFailed(msg)) = check_remote_start_directory(Path::new(".")) {
            assert!(
                msg.contains("relative") && msg.contains("remote"),
                "message should explain the relative/remote ambiguity; got: {}",
                msg
            );
        } else {
            panic!("a relative --start-directory should be rejected as RunFailed");
        }
    }

    #[tokio::test]
    async fn execute_command_rejects_relative_start_directory_over_remote() {
        // A remote connection: ctx.local == false. A relative
        // --start-directory is rejected *before* any request is sent, so the
        // dummy empty/sink client is never actually driven.
        let mut client = Client::new(tokio::io::empty(), tokio::io::sink());
        let ctx = CommandContext {
            parent_pane_id: None,
            fallback_pane_id: None,
            interactive: None,
            local: false,
        };
        let run = CommonCommand::Run {
            tags: Vec::new(),
            provider_options: None,
            start_directory: Some(std::path::PathBuf::from(".")),
            envs: vec![],
            env_files: vec![],
            account: None,
            backend: None,
            interactive: false,
            no_wait: true,
            ready_timeout: 30,
            extra_args: vec![],
        };
        match execute_command(&mut client, run, &ctx).await {
            Err(Error::RunFailed(msg)) => assert!(
                msg.contains("relative") && msg.contains("remote"),
                "should explain the relative/remote ambiguity; got: {}",
                msg
            ),
            Ok(()) => {
                panic!("relative --start-directory over a remote connection must be rejected")
            }
            Err(_) => panic!("expected RunFailed for a relative remote --start-directory"),
        }
    }

    #[test]
    fn looks_like_uuid_accepts_canonical_uuid() {
        assert!(looks_like_uuid("31a02dee-3e6d-42f0-b7c4-4382305b7e10"));
        assert!(looks_like_uuid("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"));
        assert!(looks_like_uuid("01234567-89ab-cdef-0123-456789abcdef"));
    }

    #[test]
    fn looks_like_uuid_rejects_non_uuid() {
        assert!(!looks_like_uuid("%79"));
        assert!(!looks_like_uuid("not-a-uuid"));
        assert!(!looks_like_uuid(""));
        // Right length but contains a non-hex char.
        assert!(!looks_like_uuid("31a02dee-3e6d-42f0-b7c4-4382305b7e1z"));
        // Wrong group lengths.
        assert!(!looks_like_uuid("31a02de-3e6d-42f0-b7c4-4382305b7e10"));
    }

    #[test]
    fn validate_pane_id_arg_accepts_tmux_pane() {
        assert!(validate_pane_id_arg("%0").is_ok());
        assert!(validate_pane_id_arg("%79").is_ok());
        assert!(validate_pane_id_arg("%12345").is_ok());
    }

    #[test]
    fn validate_pane_id_arg_rejects_uuid_with_session_id_hint() {
        let err = validate_pane_id_arg("31a02dee-3e6d-42f0-b7c4-4382305b7e10").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("--pane-id"),
            "missing flag name in error: {}",
            msg
        );
        assert!(msg.contains("UUID"), "missing UUID hint in error: {}", msg);
        assert!(
            msg.contains("--session-id"),
            "must point at --session-id: {}",
            msg
        );
    }

    #[test]
    fn validate_pane_id_arg_rejects_garbage() {
        let err = validate_pane_id_arg("not-a-pane-id").unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("--pane-id"),
            "missing flag name in error: {}",
            msg
        );
        assert!(msg.contains("tmux pane id"), "missing shape hint: {}", msg);
        assert!(
            msg.contains("--session-id"),
            "should still hint at session-id: {}",
            msg
        );
    }

    #[test]
    fn validate_pane_id_arg_rejects_percent_without_digits() {
        // `%` alone or `%abc` shouldn't be treated as a tmux pane id.
        assert!(validate_pane_id_arg("%").is_err());
        assert!(validate_pane_id_arg("%abc").is_err());
    }

    #[test]
    fn validate_pane_id_arg_accepts_provider_pane() {
        assert!(validate_pane_id_arg("vm:fix-bug-aab-1428").is_ok());
        assert!(validate_pane_id_arg("remote_1:sess-42").is_ok());
    }

    fn pane_with(backend: libslop::Backend, account: &str, tags: &[&str]) -> libslop::PaneInfo {
        libslop::PaneInfo {
            pane_id: "%1".into(),
            created_at: 0,
            last_active: 0,
            session_id: None,
            parent_pane_id: None,
            tags: tags.iter().map(|t| (*t).to_string()).collect(),
            state: libslop::PaneState::Ready,
            detailed_state: libslop::PaneDetailedState::Ready,
            working_dir: None,
            transcript_path: None,
            account: account.into(),
            backend,
            pane_title: None,
            provider_attributes: None,
        }
    }

    #[test]
    fn parse_filters_accepts_tag_backend_account() {
        assert!(parse_filters(vec!["tag=x".into()]).is_ok());
        assert!(parse_filters(vec!["backend=opencode".into()]).is_ok());
        assert!(parse_filters(vec!["account=work".into()]).is_ok());
        assert!(
            parse_filters(vec!["agent=opencode".into()]).is_err(),
            "'agent' is not a filter key"
        );
        assert!(parse_filters(vec!["bogus=x".into()]).is_err());
    }

    #[test]
    fn apply_filters_match_by_backend_and_account() {
        let panes = vec![
            pane_with(libslop::Backend::Opencode, "oc", &[]),
            pane_with(libslop::Backend::Claude, "work", &["prod"]),
            pane_with(libslop::Backend::Claude, "default", &[]),
        ];
        let be_oc = apply_filters(panes.clone(), &[("backend".into(), "opencode".into())]);
        assert_eq!(be_oc.len(), 1);
        let acct = apply_filters(panes.clone(), &[("account".into(), "work".into())]);
        assert_eq!(acct.len(), 1);
        let claude_prod = apply_filters(
            panes,
            &[
                ("backend".into(), "claude".into()),
                ("tag".into(), "prod".into()),
            ],
        );
        assert_eq!(claude_prod.len(), 1);
    }

    #[test]
    fn resolve_pane_id_or_session_passes_through_tmux_pane() {
        let (p, s) = resolve_pane_id_or_session(Some("%79".into()), None).unwrap();
        assert_eq!(p.as_deref(), Some("%79"));
        assert_eq!(s, None);
    }

    #[test]
    fn resolve_pane_id_or_session_rejects_uuid_in_pane_id() {
        let uuid = "31a02dee-3e6d-42f0-b7c4-4382305b7e10";
        let err = resolve_pane_id_or_session(Some(uuid.into()), None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("UUID"), "should explain it's a UUID: {}", msg);
        assert!(
            msg.contains("--session-id"),
            "should point at --session-id: {}",
            msg
        );
    }

    #[test]
    fn resolve_pane_id_or_session_keeps_explicit_session_id() {
        let uuid = "31a02dee-3e6d-42f0-b7c4-4382305b7e10";
        let (p, s) = resolve_pane_id_or_session(None, Some(uuid.into())).unwrap();
        assert_eq!(p, None);
        assert_eq!(s.as_deref(), Some(uuid));
    }

    #[test]
    fn resolve_pane_id_or_session_rejects_garbage() {
        let err = resolve_pane_id_or_session(Some("garbage".into()), None).unwrap_err();
        assert!(err.to_string().contains("--pane-id"));
    }

    fn fake_pane(
        pane_id: &str,
        state: libslop::PaneDetailedState,
        session_id: Option<&str>,
    ) -> libslop::PaneInfo {
        libslop::PaneInfo {
            pane_id: pane_id.to_string(),
            created_at: 0,
            last_active: 0,
            session_id: session_id.map(String::from),
            parent_pane_id: None,
            tags: vec![],
            state: state.to_simple(),
            detailed_state: state,
            working_dir: None,
            transcript_path: None,
            account: libslop::DEFAULT_ACCOUNT.to_string(),
            backend: libslop::Backend::Claude,
            pane_title: None,
            provider_attributes: None,
        }
    }

    #[test]
    fn build_seed_record_has_state_and_detailed_state_in_payload() {
        let pane = fake_pane("%79", libslop::PaneDetailedState::Ready, Some("abc-123"));
        let record = build_seed_record(&pane);
        assert_eq!(record.source, "slopd");
        assert_eq!(record.event_type, "CurrentState");
        assert_eq!(record.pane_id.as_deref(), Some("%79"));
        assert_eq!(record.payload["state"], "ready");
        assert_eq!(record.payload["detailed_state"], "ready");
        assert_eq!(record.payload["session_id"], "abc-123");
        assert_eq!(record.payload["seeded_current"], true);
    }

    #[test]
    fn build_seed_record_predicate_match_against_state() {
        let pane = fake_pane("%79", libslop::PaneDetailedState::Ready, None);
        let record = build_seed_record(&pane);
        let predicates = parse_payload_predicates(vec!["state=ready".into()]).unwrap();
        assert!(libslop::predicates_match(&record.payload, &predicates));
        let no_match = parse_payload_predicates(vec!["state=busy".into()]).unwrap();
        assert!(!libslop::predicates_match(&record.payload, &no_match));
    }

    #[test]
    fn build_seed_record_predicate_match_against_detailed_state() {
        let pane = fake_pane(
            "%79",
            libslop::PaneDetailedState::AwaitingInputPermission,
            None,
        );
        let record = build_seed_record(&pane);
        let predicates =
            parse_payload_predicates(vec!["detailed_state=awaiting_input_permission".into()])
                .unwrap();
        assert!(libslop::predicates_match(&record.payload, &predicates));
    }

    /// Verify that the leading-dot equivalence promised in --help text is the
    /// behavior of the underlying parser; this guards the help docs against
    /// drift from the implementation.
    #[test]
    fn where_predicate_leading_dot_optional() {
        let with_dot = parse_payload_predicates(vec![".state=ready".into()]).unwrap();
        let without_dot = parse_payload_predicates(vec!["state=ready".into()]).unwrap();
        assert_eq!(with_dot.len(), 1);
        assert_eq!(without_dot.len(), 1);
        assert_eq!(with_dot[0].path, without_dot[0].path);
        assert_eq!(with_dot[0].expected, "ready");
        assert_eq!(without_dot[0].expected, "ready");
    }

    /// A nested path's leading dot is also optional (consistency with top-level).
    #[test]
    fn where_predicate_leading_dot_optional_nested() {
        let with_dot =
            parse_payload_predicates(vec![".message.content[].type=text".into()]).unwrap();
        let without_dot =
            parse_payload_predicates(vec!["message.content[].type=text".into()]).unwrap();
        assert_eq!(with_dot[0].path, without_dot[0].path);
    }
}
