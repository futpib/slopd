# slopd

[![Coverage Status](https://coveralls.io/repos/github/futpib/slopd/badge.svg?branch=master)](https://coveralls.io/github/futpib/slopd?branch=master)

Run several AI agents on your machine, keep their conversations around,
and pick up their work from a terminal, another agent, or a connected app.

**slopd** manages Claude Code, Codex, OpenCode, Grok Build, and
Antigravity CLI (`agy`) in
[tmux](https://github.com/tmux/tmux). Each session remains an interactive
terminal you can attach to, while `slopctl` and the ACP and MCP adapters let
you inspect and control it programmatically. The slop Android app provides remote
control over SSH, optionally carried over
[`iroh-ssh`](https://github.com/futpib/iroh-ssh).

[<img src="https://raw.githubusercontent.com/ImranR98/Obtainium/main/assets/graphics/badge_obtainium.png" height="80" alt="Get it on Obtainium">](https://apps.obtainium.imranr.dev/redirect?r=obtainium://add/https://github.com/futpib/slopd)

## What you can do

- **Work on several tasks at once.** Keep separate agents for coding,
  research, and ongoing automation. List their titles, working directories,
  accounts, and activity to find the session you need.
- **Branch a conversation into parallel work.** Fork a session with its
  existing history, then give the new agent a separate investigation or
  implementation task. The original session keeps running independently.
- **Let agents supervise other agents.** Give a supervisor or script access
  to session status, transcripts, and lifecycle events. It can inspect
  progress, wait for a worker to become ready, and send follow-up instructions.
  Your supervisor or script decides what to do next.
- **Come back to the same work.** Agent processes survive daemon restarts
  in tmux. Backups let you resume recorded conversations after a reboot;
  the graveyard lets you find and revive individual closed sessions.
  Automatic backups are enabled by default; automatic restore is opt-in.
- **Use the interface that fits the moment.** Work directly in the agent's
  terminal, connect an ACP client, expose supervision tools through MCP,
  or manage sessions from Android. Agents execute on the host where slopd
  runs. Voice interaction is provided by a connected MCP client.
- **Spend less time restarting stalled work.** Configurable retries handle
  supported transient failures with backoff. Status and transcript events
  give your own automation the information it needs to respond.

## Screenshots

The Android client connected to an isolated demo slopd instance:

<table><tr>
<td><img src="android-app/fastlane/metadata/android/en-US/images/phoneScreenshots/1.png" width="200" alt="Connection screen with Iroh and SSH options and a saved demo host"></td>
<td><img src="android-app/fastlane/metadata/android/en-US/images/phoneScreenshots/2.png" width="200" alt="Dashboard showing two running demo agents with titles and tags"></td>
<td><img src="android-app/fastlane/metadata/android/en-US/images/phoneScreenshots/3.png" width="200" alt="Demo agent conversation with sent prompts and sample replies"></td>
<td><img src="android-app/fastlane/metadata/android/en-US/images/phoneScreenshots/4.png" width="200" alt="Graveyard listing closed demo agents available to revive"></td>
</tr></table>

---

## Table of Contents

- [What you can do](#what-you-can-do)
- [Screenshots](#screenshots)
- [Start, inspect, fork, and resume](#start-inspect-fork-and-resume)
- [How it works](#how-it-works)
- [Requirements](#requirements)
- [Installation](#installation)
- [Running the daemon](#running-the-daemon)
- [Configuration](#configuration)
  - [slopd](#slopd-config)
  - [slopctl](#slopctl-config)
- [Backup and restore](#backup-and-restore)
- [slopctl commands](#slopctl-commands)
- [Multi-backend support](#multi-backend-support)
- [Claude hook integration](#claude-hook-integration)
- [Event system](#event-system)
- [ACP adapter](#acp-adapter)
- [MCP supervisor](#mcp-supervisor)
- [Android client](#android-client)
- [Workspace layout](#workspace-layout)

---

## Start, inspect, fork, and resume

After [installing slopd](#installation) and [starting the daemon](#running-the-daemon),
run these commands on the host where the agents will work. Replace
`~/code/my-project` with an existing project directory. This example uses
Codex; see [Multi-backend support](#multi-backend-support) for the other
backends and their limitations.

Start an agent and give it a task:

```bash
agent_pane=$(slopctl run --backend codex -c ~/code/my-project)
slopctl send "$agent_pane" "Inspect this project and suggest a focused improvement."
```

See what is running, wait for the agent to become ready, and read its transcript:

```bash
slopctl ps
slopctl wait --pane-id "$agent_pane" --event DetailedStateChange \
  --until detailed_state=ready --timeout 0
slopctl transcript "$agent_pane" --limit 10
```

`send` confirms prompt submission; `wait` observes readiness. Read the transcript
to check the result. You can also attach to the agent's terminal with
`tmux attach -t slopd` when using the default tmux configuration.

Fork the conversation to investigate another angle with the same starting context:

```bash
fork_pane=$(slopctl fork "$agent_pane")
slopctl send "$fork_pane" "Review that suggestion for risks and missing tests."
```

Both agents now have independent conversations. Forking copies the conversation;
both panes still use the same project directory unless you arrange separate
checkouts.

Checkpoint the running sessions before maintenance:

```bash
slopctl backup
```

After a reboot, resume the recorded conversations:

```bash
slopctl restore
slopctl ps
```

To recover an individual closed session, run `slopctl graveyard`, then pass its
`GRAVE_ID` to `slopctl revive GRAVE_ID`. Recovery uses the backend's saved
conversation and native resume support. See [Backup and restore](#backup-and-restore)
for recovery settings and limitations.

---

## How it works

slopd runs the agent processes in tmux and exposes a common control and event
interface across the supported backends. `slopctl` is its command-line client;
`slopd-acp` and `slopd-mcp` connect other applications to managed sessions.

```
┌────────────────────────────────────────────────────────────────────┐
│                                tmux                                │
│  ┌──────────┐ ┌──────────┐ ┌──────────┐ ┌──────────┐ ┌──────────┐  │
│  │ claude … │ │opencode …│ │ codex …  │ │  grok …  │ │  agy …   │  │
│  │ pane %1  │ │ pane %2  │ │ pane %3  │ │ pane %4  │ │ pane %5  │  │
│  └────┬─────┘ └────┬─────┘ └────┬─────┘ └────┬─────┘ └────┬─────┘  │
│       │            │            │            │            │        │
└───────┼────────────┼────────────┼────────────┼────────────┼────────┘
        └────────────┴────────────▼────────────┴────────────┘
                   hooks / transcript / HTTP / ACP
                           slopd (daemon)
                 $XDG_RUNTIME_DIR/slopd/slopd.sock
                                  │
                         slopctl (CLI client)
```

- **slopd** listens on a Unix domain socket and accepts JSON-RPC requests.
- Each agent process runs in its own pane inside a dedicated `slopd` tmux session.
- Claude Code, Codex, Grok Build, and agy report lifecycle events through
  injected hooks; OpenCode is observed and controlled through each pane's local
  server API. Grok additionally exposes a pane-private leader socket that
  slopd joins through ACP when its sandbox policy permits leader mode.
- Clients see one normalized state, lifecycle, and transcript event stream across
  all supported backends.

---

## Requirements

- **Rust** (2024 edition) — to build from source
- **tmux** — must be in `PATH`
- At least one supported agent CLI — `claude`, `opencode`, `codex`, `grok`, or
  `agy` — on slopd's `PATH`, unless configured with an explicit executable path

The control socket normally lives under `$XDG_RUNTIME_DIR`. If that variable is
unset, all local slopd tools consistently fall back to an existing
`/run/user/<uid>` or a private `0700` directory under the system temp directory.

---

## Installation

On Arch Linux, install the [`slopd-git`](https://aur.archlinux.org/packages/slopd-git)
package from the AUR:

```bash
yay -S slopd-git
```

The package installs `slopd`, `slopctl`, and the systemd user service. Install
from source if you also need `slopd-acp` or `slopd-mcp`.

To install from source:

```bash
cargo install --path slopd
cargo install --path slopctl
# Optional: expose managed panes to ACP clients
cargo install --path slopd-acp
# Optional: Streamable HTTP MCP supervisor for Grok Voice / MCP clients
cargo install --path slopd-mcp
```

Or build without installing:

```bash
cargo build --workspace --release
```

### Running without systemd

Run `slopd` in the foreground, directly or under a supervisor. It starts tmux
itself. No systemd tools or user bus are required. If you use a supervisor,
configure it to stop only the daemon so the tmux server and agents survive
a restart.

### Optional systemd user service

For a source installation, install the user unit and enable the daemon.
Package maintainers should adjust `ExecStart` to the installed binary.

```bash
mkdir -p ~/.config/systemd/user
cp slopd.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now slopd
```

The unit sets `SLOPD_TMUX_SCOPE=1`. When slopd needs to create a session and
may start the server, it runs `tmux new-session` through
`systemd-run --user --scope`. The server stays in its own transient scope.
On systemd-enabled tmux, pane scopes follow the server's unit, so stopping
slopd leaves agents running. The scope goes away when the server exits.
There is no separate tmux service to enable. Leave `SLOPD_TMUX_SCOPE` unset
outside the systemd unit.

For a custom `[tmux] socket`, set `start_server = true` to let slopd start the
server in the same way. Otherwise, start the server yourself first. Keep its
socket outside directories removed when slopd stops.

**Upgrading from the companion service.** Remove any local `Requires=` and
`After=` references to `slopd-tmux.service` from slopd drop-ins. A running
server keeps its original owner. Stopping the old companion can kill its
panes. Run `slopctl backup` and let the server finish its work before retiring
the old unit, for example at the next planned reboot. The new scope applies
when slopd next starts a server.

The systemd regression uses a private socket, a temporary user unit and a mock
agent. It reproduces the original failure on explicit stop, then checks process
and session identity and prompt exchange across restart and stop/start. It
also checks isolation after replacing the server. Run it with a user systemd
manager and a tmux build with systemd pane scopes:

```bash
cargo test -p slopd --all-features --test systemd_restart -- --ignored --nocapture
```

---

## Running the daemon

```bash
slopd
```

`slopd` will:

1. Create (or attach to) a tmux session named `slopd`.
2. Start listening on the configured `[control] socket`, the path passed with
   `--socket`, or the default control socket
   (`$XDG_RUNTIME_DIR/slopd/slopd.sock`, subject to the fallback described
   above). The CLI flag has highest precedence.
3. Inject `slopctl hook` entries for configured Claude Code, Codex, Grok Build,
   and agy accounts as panes are launched. OpenCode panes use their embedded
   local API instead of hook files.

Verbosity can be increased with `-v` / `-vv` / `-vvv` (INFO / DEBUG / TRACE)
or top-level `verbose` in the config; `RUST_LOG` is also honored. A one-off
`--executable PROGRAM [ARGS]...` overrides `[run] executable`.

slopd removes its injected hook entries on clean shutdown. To remove them
without starting the daemon, while preserving hooks owned by other tools:

```bash
slopd uninject-hooks
```

### Config file location

By default slopd reads `$XDG_CONFIG_HOME/slopd/config.toml`. Point it at any file with `--config`:

```bash
slopd --config /path/to/other.toml
```

The path supports `~` and `$VAR` expansion. `slopctl --config <path>` reads the
same file for the slopd settings it needs (the control socket and the `[tmux]`
socket/session used by `run --interactive`), so a single file can configure
both. SIGHUP reloads from the `--config` path too.

#### Running a second instance

Give each instance a distinct tmux socket/session and control socket in its
config:

```toml
# ~/.config/slopd/b.toml
[control]
socket = "/run/user/1000/slopd-b.sock"

[tmux]
session = "slopd-b"
socket = "/run/user/1000/slopd-b-tmux.sock"
start_server = true
```

```bash
slopd --config ~/.config/slopd/b.toml
slopctl --config ~/.config/slopd/b.toml ps
```

`--socket PATH` remains available on slopd and its local clients as a
higher-precedence one-off override. The daemon automatically includes the
effective control socket in injected hook commands.

### Reloading config

`SIGHUP` re-reads `config.toml` without restarting:

```bash
kill -HUP $(pgrep -x slopd)
# or, when running under systemd:
systemctl --user reload slopd
```

The reload affects subsequent operations only — already-running panes keep the
backend, executable, environment, and config directory they were spawned with.
Logging, `[control] socket`, and the startup-resolved `[backup]` toggles and
interval require a restart. A malformed config keeps the
previous generation; check the daemon log for the parse error. `slopctl status`
exposes a `config_generation` counter that increments after every successful
reload.

If a reload changes an account's hook-file location, entries in the old location
may remain. Clean them with `slopd --config <old-config> uninject-hooks`.

---

## Configuration

### slopd config

File: `~/.config/slopd/config.toml`

All fields are optional. With an empty config, slopd uses the `claude` backend,
the agent's standard config location, the default tmux server, and a tmux
session named `slopd`.

```toml
# Log verbosity: 0 = WARN (default), 1 = INFO, 2 = DEBUG, 3 = TRACE.
# CLI -v flags also control verbosity; RUST_LOG is honored.
# verbose = 0

# Backend and config dir for the reserved "default" account.
# backend = "claude" # "claude", "opencode", "codex", "grok", or "agy"
# config_dir = "~/.claude"
#
# config_dir is exported using the selected backend's variable:
# CLAUDE_CONFIG_DIR, OPENCODE_CONFIG_DIR, CODEX_HOME, or GROK_HOME. When omitted, the
# backend uses its own standard location. agy does not support config_dir.
# Supports ~ and $VAR / ${VAR} expansion (as do all account config dirs).

# Pointer to the named account used by `slopctl run` when no --account is given
# and none is inherited from the current pane. Switching the default then only
# requires changing this one value. Omit it to use the reserved "default"
# account above.
# default_account = "work"

# Local RPC endpoint. `--socket PATH` overrides this for both slopd and
# slopctl. Changes require a daemon restart.
# [control]
# socket = "/run/user/1000/slopd.sock"

# Named accounts. A bare string is shorthand for a config directory. The table
# form can set config_dir, backend, and an account-specific executable.
# [accounts]
# work = "~/.config/claude-work"            # shorthand: just the dir
# [accounts.personal]
# config_dir = "~/.config/claude-personal"
# backend = "claude"
# executable = ["claude", "--model", "sonnet"]
#
# [accounts.codex]
# backend = "codex"                         # config_dir may be omitted
# executable = "codex"                     # overrides a global Claude executable
#
# [accounts.grok]
# backend = "grok"

# [tmux]
# Path to a custom tmux socket. When omitted slopd uses its default server.
# Supports ~ and $VAR / ${VAR} expansion.
# socket = "/run/user/1000/tmux-slopd.sock"
# Name of the tmux session slopd manages (default: "slopd"). Mainly useful for
# running more than one slopd instance against the same tmux server.
# session = "slopd"
# Allow slopd to start a missing tmux server. Defaults to true for the default tmux
# server and false when a custom socket is configured.
# start_server = true

# [run]
# Default agent command. A canonical executable name also selects its backend;
# an account's backend/executable can override it. Can be a string or an array.
# executable = "claude"
# executable = ["claude", "--dangerously-skip-permissions", "--model", "sonnet", "--effort", "max", "--thinking-display", "summarized"]

# Path to the slopctl binary injected into Claude Code, Codex, Grok, and agy hooks.
# slopctl = "slopctl"

# Default working directory for every new agent pane.
# Supports ~ and $VAR / ${VAR} expansion.
# Overridden per-session by `slopctl run --start-directory`.
# start_directory = "~/code/my-project"

# Extra environment variables for every new agent pane.
# Values support $VAR / ${VAR} expansion against slopd's environment.
# [run.env]
# FOO = "bar"
# TOKEN = "${MY_TOKEN}"

# Paths to dotenv-style files loaded for every new agent pane.
# Paths support ~ and $VAR expansion. Files loaded in order; later entries win.
# CLI `--env` / `--env-file` override these.
# env_files = ["~/.config/slopd/pane.env"]

# Retry a failed Claude Code, Codex, OpenCode, or Grok turn after exponential
# backoff so an unattended pane does not stall (default: true). Claude, Codex,
# and Grok receive "continue"; OpenCode re-submits the failed prompt.
# auto_continue_on_failure = true
# Give up after this many consecutive failed retries, then leave the pane idle
# (default: 8 — with the defaults below, ~4m15s of retrying).
# max_retry_attempts = 8
# Delay before the first retry, in milliseconds; doubles each subsequent retry
# (default: 1000).
# initial_backoff_ms = 1000
# Optional ceiling (milliseconds) on the backoff delay. Unset means the delay
# keeps doubling uncapped (1s, 2s, 4s, …); set it to flatten the tail into steady
# polling once the delay reaches this value (default: unset).
# max_backoff_ms = 30000

# [backup]
# Back up the managed-pane set to disk and restore it after a reboot (see
# "Backup and restore"). These settings are independent. Manual
# `slopctl backup` / `slopctl restore` work regardless of them.
# Automatically checkpoint the live pane set on a timer and shutdown (default: true).
# auto_backup = true
# Automatically re-spawn the recorded panes after a reboot (default: false, so a
# reboot does not resurrect panes unless you ask).
# auto_restore = false
# Send one "continue" to a restored session whose work a reboot interrupted.
# auto_continue_on_restore = false
# How often (seconds) to auto-back-up while running (default: 30). A backup is
# also taken on clean shutdown regardless of this interval.
# interval_secs = 30

# [lifecycle]
# Grave records default to the newest 4096 entries. Compaction preserves pane
# checkpoints and pending restore state. Set the count to 0 to disable it.
# grave_max_age_secs = 7776000 # 90 days
# grave_max_entries = 4096
# compact_interval_secs = 3600
```

#### Multiple accounts

For quota failover, group independently authenticated Codex or Claude accounts:

```toml
[account_pools.codex]
accounts = ["codex-primary", "codex-spare"]

[account_pools.claude]
accounts = ["claude-primary", "claude-spare"]
```

Use `slopd-acp --account-pool codex` (or `claude`). Each member is a normal
`[accounts.NAME]` entry. Members must share a backend, executable arguments,
and MCP policy; give them separate authenticated `config_dir` directories.
Aliases sharing a directory share cooldowns. Sessions stay on their current
account until depleted, then continue their native history on the next member.
Provider reset times are honored; when absent, `cooldown_secs` defaults to 300
(configurable per pool). An exhausted pool returns an error. Single-account
`--account` behavior is unchanged.

Run different panes under different agent accounts and backends. There is always
a reserved account named `default`, backed by the top-level `backend`,
`config_dir`, and `[run] executable`. Define additional entries under
`[accounts]`; the table form accepts `backend`, `config_dir`, `executable`, and
`mcp` (default `true`).

`default_account` is a pointer to one of those named accounts. Keeping every
backend in a named account makes changing the default a one-line edit:

```toml
default_account = "codex" # change only this line to "claude", "opencode", or "grok"

[accounts.claude]

[accounts.codex]
backend = "codex"

[accounts.opencode]
backend = "opencode"

[accounts.grok]
backend = "grok"
```

Set `mcp = false` on an account to launch it without MCP integrations:

```toml
[accounts.codex-no-mcp]
backend = "codex"
config_dir = "~/.codex-work" # reuse the same login and history
mcp = false

[accounts.claude-no-mcp]
backend = "claude"
mcp = false
```

Select the preset with `slopctl run --account codex-no-mcp`. `mcp = true` leaves
the backend's normal configuration in effect; it does not turn on servers that
you disabled there. The setting is applied to launches, forks, restores, and
revivals using the account's current configuration. Reloading slopd does not
change MCP availability in an already-running agent.

| Backend | Behavior with `mcp = false` |
| --- | --- |
| Claude Code | Uses an empty strict MCP config and disables claude.ai connectors and Chrome integration. Conflicting `--mcp-config` or `--chrome` arguments are rejected. |
| Codex | Resolves the selected account/project/profile's servers, disables each server, and disables apps and plugins for this invocation. This also disables plugin skills. Launches a standalone process; remote app-server connections are rejected. |
| OpenCode 1 | Reads the resolved config and passes a per-process `OPENCODE_CONFIG_CONTENT` override disabling each configured MCP server, preserving other inline settings. |
| OpenCode 2 / Grok Build | Currently returns an explicit unsupported error before launching a pane. |

slopd does not write these MCP overrides into account or project config files.
Codex and OpenCode configuration probes have a 30-second timeout and must confirm
that their configured servers are disabled before launch. This controls startup
configuration, not what a user or agent can subsequently change from a terminal.

The target account name—not the literal name `default`—is recorded on newly
created panes, so their children continue to inherit the account they were
launched with even if `default_account` changes later.

Launch a pane under a specific account with `slopctl run --account <name>`:
when `config_dir` is set, slopd exports it through the backend's config
environment variable (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`,
`OPENCODE_CONFIG_DIR`, or `GROK_HOME`). When omitted, the variable is left
unset and the backend uses its standard location. Every managed pane carries
its account, shown in the `ACCOUNT` column of `slopctl ps`.

slopd records the account on the pane itself, so a pane that spawns more panes
with `slopctl run` passes its own account down by default — the child inherits
it from the parent pane, no need to repeat `--account` (and no extra environment
variable to manage). Resolution order for each `run`:

1. an explicit `--account <name>` flag;
2. otherwise the account inherited from the current pane;
3. otherwise slopd's `default_account`;
4. otherwise the `default` account (`config_dir`, or Claude's `~/.claude`).

An unknown account name fails the `run` with an error listing the configured
accounts, before any pane is spawned. Account config dirs support `~` and
`$VAR` / `${VAR}` expansion.

Backend and executable resolve together:

- an explicit `backend` defaults to that backend's canonical executable;
- a canonical executable (`claude`, `opencode`, `codex`, `grok`, or `agy`) selects
  its matching backend when `backend` is omitted;
- contradictory canonical values are rejected;
- a custom executable path does not imply a backend, so pair it with an explicit
  `backend`.

Named accounts do not inherit the top-level `backend` or `config_dir`, but they
do fall back to `[run] executable` when they do not define their own. At run
time, `slopctl run --backend KIND` can override the resolved account backend;
the pane still records and inherits the selected account.

### slopctl config

File: `~/.config/slopctl/config.toml`

Only used by `slopctl run --interactive` (see below):

```toml
# [run]
# Command run by `slopctl run --interactive` once the new pane exists. These
# placeholders are substituted in each argument:
#   {{pane_id}}  the new pane id
#   {{socket}}   slopd's [tmux] socket (empty when the default socket is used)
#   {{session}}  slopd's tmux session name ("slopd")
# When unset, the default attaches an *isolated grouped view* of slopd's tmux
# session and focuses the new pane, so other clients watching the session aren't
# moved (honoring slopd's [tmux] socket):
#   tmux [-S <socket>] new-session -t <session> ';' set destroy-unattached on ';' select-window -t {{pane_id}}
# interactive_command = ["tmux", "attach", "-t", "{{session}}"]   # simpler: shared view
#
# How to run it (a subset of systemd's Type=):
#   "exec"    (default) replace the slopctl process with the command
#   "forking" run it detached in the background; slopctl prints the pane id and exits
# interactive_type = "exec"
```

The default command picks up slopd's `[tmux] socket` and `[tmux] session` automatically. It uses a *grouped session* — which shares the slopd session's windows but keeps its own current window — so focusing the new pane doesn't pull other clients off what they're viewing; `destroy-unattached on` makes that throwaway view clean itself up on detach. `{{session}}` lets custom commands stay symbolic rather than hardcoding the session name.

---

## Backup and restore

slopd keeps each pane's identity — backend session ID, account, tags, ancestry,
working directory, and transcript path — in tmux pane options, and rebuilds its
in-memory state from them whenever the daemon restarts. That makes a daemon
restart transparent: the agent processes keep running in tmux and slopd
re-adopts them.

A **reboot** destroys the tmux server, taking those pane options and the agent
processes with it. The backends keep their conversations on disk and can resume
them by session ID, but slopd's record of *which* sessions were running is gone
with tmux. Backup/restore closes that gap through the durable lifecycle journal.

Backup and restore each have an **automatic** toggle plus an always-available **manual** command, and the two automatic toggles are independent — all four combinations are valid:

| | `auto_restore = false` (default) | `auto_restore = true` |
|---|---|---|
| **`auto_backup = true`** (default) | back up automatically; restore only on demand | full reboot survival |
| **`auto_backup = false`** | drive both by hand | restore on reboot from checkpoints you write by hand |

**Backup.** With `auto_backup` on (the default), slopd writes the managed-pane
set as a checkpoint every `[backup] interval_secs` seconds and once more on
clean shutdown; `slopctl backup` checkpoints it on demand. Only panes with a
recorded backend session ID are included. Pane bodies are appended only when
their recovery metadata changes, and an unchanged checkpoint only syncs the
existing file, so a quiet daemon does not grow storage every interval.

The journal defaults below `$XDG_STATE_HOME/slopd/tmux-targets/`. It is first
namespaced by the configured tmux socket and session name, so separate slopd
instances under one Unix user cannot consume each other's restore points. Each
target is then split into generations identified by a tmux-server UUID plus
tmux's `#{session_id}`. The server UUID distinguishes pane IDs reused after a
tmux restart; the session ID distinguishes a managed session killed and
recreated inside the same server. Generation files are append-only JSONL.
Grave records retain the newest 4096 entries by default;
`[lifecycle] grave_max_age_secs` and `grave_max_entries` configure periodic
atomic compaction without removing pane checkpoints or pending restore state
(`grave_max_entries = 0` disables the count limit). The old single
`$XDG_STATE_HOME/slopd/panes.json` is imported once for the default target.

**Restore.** With `auto_restore` on, slopd restores when it has to create its
tmux session from scratch — the signature of a fresh server after a reboot. It
uses each recorded backend's native resume path (`claude --resume`, `opencode
-s`, `codex resume`, or `grok --resume`) and restores the account, working
directory, tags, and parent/child ancestry (remapped to the new pane IDs). On
an ordinary daemon restart the tmux session still exists, so slopd recovers
live panes from tmux and does not duplicate them. `slopctl restore` performs
the same operation on demand and reuses sessions that are already running.

slopd checks that the resumed panes are live, bound to the saved sessions, and
past startup before it marks the restore complete. For Codex it waits for
the input prompt to finish loading. If workspace routing discovery times out
during startup, slopd retries the same command in the same pane up to four
times within the restore deadline. On a cold boot slopd allows up to 30
seconds for OpenCode to report its version. For OpenCode 2 it then waits for
the private server to find the conversation and the TUI to open.
If another process holds the SQLite database lock during startup, slopd retries
the server up to four times within the original 30-second startup deadline.
With automatic backups enabled, slopd checkpoints the recovered set before
closing the previous restore point, even if the next reboot comes immediately.

**Resume interrupted work.** Set `[backup] auto_continue_on_restore = true`
to send one literal `continue` when a new Linux boot interrupts a turn. This
defaults to off. Restart slopd after changing this setting. Enable it before
the reboot and keep it enabled for restore.
It applies to automatic restore and to `slopctl restore` of a pending reboot
checkpoint. It is independent of `[run] auto_continue_on_failure`.

slopd records active turns in `active-turns.json` alongside the target's
journal. It stores boot, pane and session identifiers and the backend, with
no prompt text. The state printed in an older checkpoint can be stale, so
slopd requires a matching active turn and waits for the same session to
resume. It skips idle, completed, cancelled and waiting-for-input panes,
sessions that have already received new input, and sessions opened outside
the restore. A daemon restart during recovery can finish a pending
continuation only on the exact pane created by that restore. Restarting
slopd or tmux alone never qualifies a turn for continuation. If the boot ID
or the activity record is missing, restore proceeds without sending anything.

**Pending restore (with `auto_restore` off).** When slopd starts into a fresh
generation and `auto_restore` is off, it does *not* resurrect the panes. The
older unresolved checkpoint becomes a **pending restore**: its count appears in
`slopctl status`, and auto-backup is suspended so post-reboot activity cannot
replace the recovery choice. Resolution is itself a journal record, so pending
state survives daemon crashes and restarts without a shared marker file.
`slopctl restore` resolves it by bringing the panes back; `slopctl backup`
resolves it by explicitly choosing the current live set.

**Partial restore.** A failed session stays pending while the other panes
remain usable. `slopctl status` shows how many still need recovery. Automatic
backups pause to protect the original checkpoint across daemon restarts and
reboots. After fixing the cause, run `slopctl restore` to retry the missing
sessions. A retry skips sessions already running and avoids duplicates in
the same pass. Reviving the last missing session with `slopctl revive` also
resumes automatic backups. Use `slopctl backup` only if you want to replace
the unresolved checkpoint with the current live set.

A manual restore within the current tmux generation keeps that generation's
checkpoint eligible for recovery after the next reboot. Only restoring or
explicitly replacing an older generation's checkpoint consumes its restore point.

Because restore continues the same backend session, a restored pane keeps its
conversation identity and its checkpoints stay useful across repeated reboots.
The default (`auto_backup = true`, `auto_restore = false`) keeps a current backup
but does not resurrect panes until you run `slopctl restore` or opt into
automatic restore.

---

## slopctl commands

Commands that operate on daemon state communicate over its Unix socket. Global
`--config PATH` selects the control socket and local client settings from a
specific slopd config; `--socket PATH` overrides its socket for one invocation.

Provider-backed `run`, `fork`, `send`, `interrupt`, `kill`, and `revive` operations
accept `--provider-options JSON`. The corresponding MCP tools accept
`provider_options`; Rust clients can use the `_with_options` methods. For example,
if your provider understands a `region` option:

```sh
slopctl run --account remote --provider-options '{"region":"eu"}'
```

The payload can be any JSON value, including arrays, scalars, and explicit
`null`. slopd forwards it unchanged as `params.options` on `sessions/start`,
`sessions/fork`, `sessions/send`, `sessions/interrupt`, `sessions/close`, or
`sessions/recover`. The provider decides whether to validate or ignore it and
returns any validation error through the usual operation response. There is no
options schema, capability negotiation, or separate validation call. Omitting
the payload omits `options` from the provider request. Local panes ignore it.

Options apply only to the requested operation and are not saved for subsequent
operations or replayed on recovery. MCP start/fork tools apply them to creation,
not the initial prompt. `ask_or_tell_agent` applies them to start when it creates
an agent, otherwise to send. `send_prompt` applies them to send, including when
it first needs to create a pane.

Providers can return an optional `provider_attributes` field on session records
in `sessions/list` and `sessions/list_closed`. For example:

```json
{
  "id": "session-123",
  "provider_attributes": {
    "remote_url": "https://example.com/session/123"
  }
}
```

Attributes can be any JSON value, including arrays, scalars, and explicit `null`.
slopd forwards them unchanged in `slopctl ps --json`, closed-session records,
and MCP session listings, overviews, recovery responses, and enriched agent
events. The provider defines their meaning; slopd does not validate their
contents or use them to control sessions. Keys stay nested under
`provider_attributes`, separate from slopd's identity and state fields. Omission
stays omitted, including for local panes. Unlike `provider_options`, attributes
describe a session and are not sent as operation arguments or replayed on recovery.

### Provider tools

A provider can offer operations specific to its panes. For example, a VM
provider might offer `wake` for sleeping sessions that still appear in `ps`.
The provider owns the operation, including validation and handling repeat calls.

```sh
slopctl provider list
slopctl provider list --json
slopctl provider call vm:worker-1 wake
slopctl provider call vm:worker-1 wake '{"profile":"bare"}'
```

`list --json` groups tool definitions by the name in `[providers.<name>]`.
`call` takes a provider pane ID and a local tool name and prints the provider's
JSON result. The optional last argument can be any JSON value.

To advertise tools, include an optional `tools` array in the provider's
protocol v1 `initialize` result. For example, a provider could return this
result alongside its usual capabilities.

```json
{
  "protocolVersion": "1",
  "name": "example-vm",
  "capabilities": {"list": true},
  "tools": [{
    "name": "wake",
    "description": "Wake a sleeping VM and return its current state.",
    "inputSchema": {"type": "object", "properties": {"profile": {"type": "string"}}},
    "outputSchema": {"type": "object", "properties": {"state": {"type": "string"}}},
    "annotations": {"readOnlyHint": false, "idempotentHint": true}
  }]
}
```

Each tool needs a unique local `name` (1–64 ASCII letters, digits, underscores
or hyphens) and a `description`. The schema and annotation objects are optional.
Slopd ignores malformed entries and all definitions of a duplicate name.
Discovery uses the current connection's catalog. Reconnecting replaces it.

For the last example command, slopd sends the provider a `tools/call` request
with the following `params`.

```json
{"id":"worker-1","name":"wake","arguments":{"profile":"bare"}}
```

Slopd gets the provider and local session ID from the pane ID. It forwards
only advertised tool names. Omitted input leaves out `arguments`, and explicit
`null` stays `null`. The provider returns a JSON-RPC result of any shape or
an error. Slopd waits up to 30 seconds for a reply and does not replay calls.

### `slopctl info [--json]`

Print the slopctl version and commit, selected slopd config and control-socket
paths, and the command capabilities supported by this client. `--json` provides
a stable machine-readable object and does not require a running daemon.

### `slopctl status [--json]`

Print daemon uptime and state. `--json` returns the structured daemon-state
object used by management clients.

```
uptime: 5025s
subscribers: 3
config_generation: 1
```

After a reboot with `auto_restore` off, a `pending_restore` line appears while panes from the previous session await a `slopctl restore` (see [Backup and restore](#backup-and-restore)):

```
uptime: 12s
subscribers: 0
config_generation: 0
pending_restore: 7 pane(s) — run `slopctl restore`
```

### `slopctl accounts [--json]`

List accounts from the connected daemon's active configuration, sorted by name.
Includes the reserved `default` account even when it is not explicitly configured.
The `DEFAULT` column marks the account used when `run` has no explicit or inherited
account. Config directories are expanded on the daemon; `(backend default)` means
the backend uses its standard location.

```
ACCOUNT  BACKEND   DEFAULT  MCP  CONFIG_DIR
codex    codex     *        on   /home/me/.codex-work
default  claude             on   (backend default)
work     claude             off  /home/me/.claude-work
```

`--json` returns an array with `name`, `backend`, `config_dir` (string or null),
`mcp` (boolean), and `is_default` fields. `MCP` shows the account's launch setting.
This command requires a daemon that supports the `Accounts`
request and reflects configuration changes after a successful SIGHUP reload.

### `slopctl ps [--filter KEY=VALUE] [--json]`

List all panes managed by slopd.

```
PANE  CREATED        LAST_ACTIVE    SESSION         PARENT  BACKEND  ACCOUNT  TAGS      STATE  DETAILED_STATE  WORKING_DIR     TITLE
%1    2 minutes ago  2 minutes ago  session-abc123  -       claude   work     -         ready  ready           ~/code/project  add login
%2    5 seconds ago  5 seconds ago  ses_xyz          %1      opencode default  web,prod  busy   busy_tool_use   ~/code/project  fix tests
```

Filter by `tag`, `backend`, or `account`. Repeated filters use AND semantics:

```bash
slopctl ps --filter tag=prod
slopctl ps --filter backend=codex --filter account=work
```

Output as a JSON array (one object per pane) instead of the default table:

```bash
slopctl ps --json
```

### `slopctl run [--tag TAG]... [--backend KIND] [--no-wait] [-i] [--ready-timeout SECS] [-a NAME] [-c DIR] [-e KEY=VALUE]... [--env-file PATH]... [-- EXTRA_ARGS...]`

Open a new agent pane in the slopd tmux session. Prints the new pane's ID on
stdout. The window is created in the **background** (`tmux new-window -d`), so
spawning never moves clients already watching the session — use `--interactive`
when you do want to land on the new pane.

```bash
PANE=$(slopctl run)
```

By default `run` waits for the new pane to become ready before returning, so a pane that dies during startup is reported as a failure instead of a dangling pane ID:

- The pane becomes ready and stays alive → exit 0 and print the pane ID (as above).
- The pane dies before becoming ready (e.g. `claude --resume <bad-id>` exits right after launch) → non-zero exit and an error on stderr, including the session-end reason when available. No pane ID is printed.
- The pane doesn't become ready within `--ready-timeout` seconds (default 30) → non-zero exit and a timeout message, but the pane ID is still printed so you can investigate.

Pass `--no-wait` to restore the historical fire-and-forget behaviour (return as soon as the pane is created):

```bash
PANE=$(slopctl run --no-wait)
```

If called from within a tmux pane (i.e. `$TMUX_PANE` is set), the new pane automatically records that pane as its parent.

Use `-a` / `--account NAME` to launch the pane under a named account from `[accounts]` (or the reserved `default`; see [Multiple accounts](#multiple-accounts)). Without the flag, the account is inherited from the current pane, then slopd's `default_account`:

```bash
PANE=$(slopctl run --account work)
```

Use `--backend KIND` for a one-off backend override without declaring another
account. The account still supplies its config directory and custom executable;
if that executable is a different canonical backend binary, slopd swaps it to
the selected backend's canonical binary:

```bash
PANE=$(slopctl run --backend opencode)
```

Use `-c` / `--start-directory` to set the working directory for this session, overriding the global `[run] start_directory` from config:

```bash
PANE=$(slopctl run -c ~/code/other-project)
PANE=$(slopctl run --start-directory ~/code/other-project)
```

Relative paths are resolved against `slopctl`'s current directory.

Use `-e` / `--env KEY=VALUE` (repeatable) to add environment variables to the new pane. Values support `$VAR` / `${VAR}` expansion against slopctl's environment; a missing variable is an error:

```bash
PANE=$(slopctl run --env FOO=bar --env 'TOKEN=${MY_TOKEN}')
```

Use `--env-file PATH` (repeatable) to load environment variables from a dotenv-style file (`KEY=VALUE` per line, `#` comments, blank lines ignored). Files are loaded in the order given; later files and `--env` flags override earlier ones, and CLI flags override `[run.env]` / `[run.env_files]` from config:

```bash
PANE=$(slopctl run --env-file ~/.config/slopd/pane.env --env DEBUG=1)
```

Use `-i` / `--interactive` to drop straight into the new pane instead of waiting for it to become ready. As soon as the pane exists, slopctl runs the command from `[run] interactive_command` in [slopctl config](#slopctl-config) — by default it attaches an *isolated grouped view* of the session focused on the new pane (so other clients aren't moved) — with the `{{pane_id}}`, `{{socket}}`, and `{{session}}` placeholders substituted:

```bash
slopctl run --interactive        # tmux attach into the slopd session, on the new pane
```

By default this `exec`s — slopctl is replaced by the command, so e.g. `tmux attach` takes over the terminal. Set `interactive_type = "forking"` to instead launch the command detached in the background (slopctl prints the pane id and returns), e.g. to pop the pane open in a new terminal window:

```toml
[run]
interactive_command = ["kitty", "tmux", "attach", "-t", "{{session}}"]
interactive_type = "forking"
```

`--interactive` attaches the local terminal to slopd's tmux session.

### `slopctl fork [--tag TAG]... [PANE_ID] [--no-wait] [-i] [--ready-timeout SECS] [-c DIR] [-e KEY=VALUE]... [--env-file PATH]... [-- EXTRA_ARGS...]`

Open a new pane whose agent session **starts as a copy** of `PANE_ID`'s conversation and then diverges independently. The source pane keeps running, untouched — the two share history up to the fork point and nothing after it. The fork inherits the source's account, backend, and (by default) working directory. Prints the new pane id, and — like `run` — waits for it to become ready unless `--no-wait` is given.

When `$TMUX_PANE` is available, `PANE_ID` defaults to the current pane. Outside
a tmux pane, the argument is required.

```bash
FORK=$(slopctl fork)             # branch the current pane's conversation
FORK=$(slopctl fork %1)          # branch %1's conversation into a fresh pane
```

How the copy is made is backend-specific, using the agent's native fork rather
than re-sending the conversation:

- **Claude Code** — spawns `claude --resume <src> --fork-session` with a freshly minted `--session-id`, so the new pane is a distinct session whose transcript is copied from the source's.
- **opencode** — calls the source pane's fork API, which copies its history into an independent session, then binds the new pane to it. V1 forks are roots; v2 records their parent and fork boundary.
- **Codex** — calls `thread/fork` through a short-lived `codex app-server`
  process, records the returned thread ID, then starts `codex resume <ID>`.
  A fork can be forked again before its first prompt, including after slopd
  restarts. No shared Codex daemon is needed.
- **Grok Build** — launches `grok --resume <src> --fork-session --session-id
  <new>`, preserving the source history under a distinct preallocated session
  ID and pane-private leader socket.
- **Antigravity CLI (`agy`)** — calls `session/fork` through a short-lived
  `agy acp --stdio` helper, closes it, then starts `agy -r <new ID>`.
  Requires an agy version that advertises ACP fork support. The new session
  is bound before its first prompt and survives daemon restarts.

The fork records the source as its `PARENT` (visible in `ps`), so provenance is
clear. Because Claude resolves a resumed transcript by working directory,
`--start-directory` defaults to the source pane's cwd; overriding it to a
different directory will usually make a Claude fork fail to find the history.
OpenCode and Codex do not have that cwd-based transcript lookup constraint;
Grok launches, reconnects, and restores with the source working directory.
`-i` / `--no-wait` / `-e` / `--env-file` behave as they do for `run`.

### `slopctl kill <PANE_ID>`

Terminate a managed agent pane.

```bash
slopctl kill %2
```

### `slopctl send <PANE_ID> <PROMPT> [--interrupt] [--timeout SECS]`
### `slopctl send <KEY=VALUE> <PROMPT> [--filter KEY=VALUE]... [--select one|any|all] [--interrupt] [--timeout SECS]`

Submit `PROMPT` to a pane or to panes matching filters. Claude Code and Codex
use their visible tmux composers and wait for prompt-acceptance confirmation;
Codex input uses bracketed paste to avoid treating the following Enter as a
newline. Grok uses the ACP peer attached to its pane-private leader, including
in-flight steering, and falls back to confirmed bracketed TUI input when a
sandbox disables leader mode. OpenCode replaces the visible TUI composer
through its local API (v1) or bracketed paste (v2) and then sends a physical Enter, so slash commands retain
normal TUI semantics. The default timeout is 60 seconds.

When the first positional argument contains `=`, it is treated as a filter instead of a pane ID.

```bash
# Send to a specific pane
slopctl send %1 "Summarize this file: README.md"
slopctl send %1 "Run the tests" --timeout 10

# Interrupt a busy pane first, then send a new prompt
slopctl send %1 "Cancel that — do this instead" --interrupt

# Send to all panes tagged "worker"
slopctl send tag=worker "Report your status" --select all

# Combine tag/backend/account filters with AND semantics
slopctl send tag=worker "Run the tests" \
  --filter backend=codex --filter account=work --select all

# Send to any one idle worker
slopctl send tag=idle "Start task X" --select any

# Compact the context on backends that support this slash command
slopctl send tag=worker "/compact" --select all

# Reset a pane's conversation where the backend supports this slash command
slopctl send %1 "/clear"
```

`--select` values (only used with filter target):

| Value | Behaviour |
|-------|-----------|
| `one` (default) | Exactly one matching pane must exist; error otherwise |
| `any` | Send to one arbitrarily chosen matching pane |
| `all` | Send to all matching panes |

Supported filter keys are `tag`, `backend`, and `account`; repeated filters use
AND semantics. `--interrupt` / `-i` preempts the active turn before submitting
the new prompt.

### `slopctl interrupt <PANE_ID>`

Interrupt a running agent using its backend-native path: OpenCode's abort API,
Grok's ACP `session/cancel` (or its Escape cancel key without a leader), Codex's
Escape cancel key, or Claude Code's Ctrl+C / Ctrl+D / Escape sequence.

```bash
slopctl interrupt %1
```

### `slopctl backup`

Write a lifecycle-journal checkpoint now, regardless of the `[backup]
auto_backup` setting. Prints how many panes were recorded. See [Backup and
restore](#backup-and-restore).

```bash
slopctl backup
# backed up 3 pane(s)
```

### `slopctl restore [--tag TAG]...`

Re-spawn panes from the pending or latest checkpoint, regardless of `[backup]
auto_restore`. Sessions already running are skipped, so this is safe against a
live daemon. Prints how many panes resumed successfully. If any sessions remain
pending, the command reports their count and exits with a nonzero status.

```bash
slopctl restore
# restored 2 pane(s)
```

### `slopctl graveyard [--boot N] [--limit N] [--json]`

List durable pane-death records, newest first. With no `--boot`, every retained
tmux generation is searched. `--boot 0` selects the current generation,
`--boot -1` the previous generation, and so on. Each row has a stable grave ID;
the human table prints it in full so it can be passed directly to `slopctl
revive`. It also shows the tmux server boot UUID and tmux session ID, so an old
`%N` remains identifiable after tmux reuses pane IDs. Grave IDs are
timestamp-ordered UUID v7 values generated by the stock `uuid` crate. The human
table shows relative `CREATED`, `DESTROYED`, and `REVIVED` times like `slopctl
ps`; `--json` retains exact Unix timestamps and the same complete identifiers.

```bash
slopctl graveyard
slopctl graveyard --boot -1 --json
```

### `slopctl revive [--tag TAG]... [GRAVE_ID|PANE_ID] [--boot N] [-e KEY=VALUE]... [--env-file PATH]...`

Resume the backend session captured by a graveyard record and print its new tmux
pane ID. A unique grave-ID prefix is accepted; with no target, the newest
unrevived record is used. An old pane ID such as `%21` is also accepted when it
matches one generation. If it was reused across generations, add `--boot` or use
the stable grave ID. Copying the `GRAVE_ID` value from `slopctl graveyard` is
always unambiguous. A grave can be revived once; killing the revived pane creates
a new record.

```bash
slopctl revive 019c1234
slopctl revive %21 --boot -2
slopctl revive 019c1234 -e API_TOKEN="$API_TOKEN"
```

Environment flags use the same merge order as `run`: configured files, configured
values, caller files, then caller values. They apply only to the new process and
are not retained in graveyard records.

### `slopctl hook <EVENT>`

Forward a Claude Code, Codex, Grok, or agy lifecycle hook event to slopd. Reads the
JSON payload from stdin. This is normally called by injected hooks; agy hooks
include `--backend agy`.

The client includes `$TMUX_PANE` and `$TMUX` from the calling process. Before
accepting an agent hook, the daemon checks the tmux socket and server PID against
its own configured server, then checks that it manages the pane. Pane numbers
can repeat across servers; a hook from another instance must not change local
session identity, state, transcripts, or recovery records. Hooks with missing,
malformed, or foreign tmux identity are acknowledged and ignored. Upgrade
`slopctl` together with `slopd`: older hook clients do not send this identity.

```bash
echo '{"session_id":"abc"}' | slopctl hook SessionStart
```

### `slopctl tmux-hook <EVENT> [PANE_ID]`

Forward a tmux hook event to slopd. Normally called automatically from tmux hooks registered by the daemon — you do not need to invoke this manually.

```bash
slopctl tmux-hook after-kill-pane
```

### `slopctl listen [--hook EVENT] [--event EVENT] [--transcript TYPE] [--pane-id ID] [--session-id ID] [--where KEY=VALUE] [--replay N]`

Subscribe to the event stream and print events as JSON lines.

```bash
# All events
slopctl listen

# Only Stop hook events on a specific pane
slopctl listen --hook Stop --pane-id %1

# slopd state-change events only
slopctl listen --event StateChange

# Transcript records only
slopctl listen --transcript user --transcript assistant

# Mix sources: hook Stop events and state changes for a pane
slopctl listen --hook Stop --event DetailedStateChange --pane-id %1

# Server-side payload filter: only assistant messages with a text block
slopctl listen --transcript assistant --where 'message.content[].type=text'

# Replay the last 20 transcript records then stream live events
slopctl listen --transcript user --transcript assistant --pane-id %1 --replay 20
```

Flag summary:

| Flag | Source matched | Example values |
|------|---------------|----------------|
| `--hook EVENT` | `source:hook` | `Stop`, `UserPromptSubmit`, … |
| `--event EVENT` | `source:slopd` | `StateChange`, `DetailedStateChange` |
| `--transcript TYPE` | `source:transcript` | `user`, `assistant`, `progress` |

`--replay N`: Replay the last N transcript records from the pane's history before switching to live events. Requires `--pane-id`.

`--where KEY=VALUE` (repeatable, AND): server-side payload predicate. KEY is a [jq-style path](#payload-paths) into the event's `payload`; non-matching events are not delivered. Incompatible with `--replay`.

### `slopctl wait [--hook EVENT] [--event EVENT] [--transcript TYPE] [--pane-id ID] [--session-id ID] [--where KEY=VALUE] [--until KEY=VALUE] [--timeout SECS] [--no-snapshot]`

One-shot version of `listen`: same filter surface and same output (the `{"subscribed":true}` confirmation followed by each record as a JSON line). Exits 0 after printing the first matching event, or non-zero on timeout.

```bash
# Wait until pane reaches the ready state
slopctl wait --event DetailedStateChange --pane-id %1 --until detailed_state=ready

# Wait for the next UserPromptSubmit on a pane (60s default timeout)
slopctl wait --hook UserPromptSubmit --pane-id %1

# Wait for an assistant message that contains a text block
slopctl wait --pane-id %1 --transcript assistant --until 'message.content[].type=text'

# Wait for the next transition only (skip pre-wait snapshot of current state)
slopctl wait --event DetailedStateChange --pane-id %1 --until detailed_state=ready --no-snapshot
```

`--until KEY=VALUE` (repeatable, AND): client-side stop predicate. KEY is a [jq-style path](#payload-paths). Without `--until`, any event matching the filters wins.

`--where KEY=VALUE` (repeatable, AND): server-side payload predicate, same syntax as `--until` (see `listen`). Use `--where` when the listener is expensive or the predicate is selective; use `--until` when you want to see every event but stop on a specific one.

`--timeout SECS`: default 60. Pass `0` to wait indefinitely.

`--no-snapshot`: Skip the pre-wait pane-state snapshot. By default `wait` checks the pane's current state and exits immediately if it already satisfies the predicates (emitting a synthetic `CurrentState` record). Use `--no-snapshot` when you want to wait for the next transition specifically, ignoring whatever state the pane is in right now.

#### Payload paths

`--where` and `--until` accept a jq-style path on the left side of `KEY=VALUE`. Supported syntax:

| Form | Meaning |
|------|---------|
| `foo` or `.foo` | Object key (leading `.` is optional) |
| `foo.bar` | Nested object access |
| `foo[]` | Any element of an array (succeeds if any element matches the rest of the path) |
| `foo[3]` | Specific array index |
| `messages[].content[].type` | Combined: any message, any content block, type field |

Comparison is string-equal against the reachable scalar (`null`, `true`, numbers compared as their JSON form). Arrays and objects never match a scalar value. A missing path is not a match.

### `slopctl transcript <PANE_ID> [--limit N] [--before CURSOR]`

Read historical transcript records from a pane. Returns records as a JSON object with a `records` array.

```bash
# Last 50 records (default)
slopctl transcript %1

# Last 10 records
slopctl transcript %1 --limit 10

# Records before a specific byte-offset cursor (for pagination)
slopctl transcript %1 --before 4096
```

### `slopctl tag <PANE_ID> <TAG>`

Add a tag to a pane. Tag names must match `[A-Za-z0-9_-]+`.

```bash
slopctl tag %1 prod
slopctl tag %1 web
```

### `slopctl untag <PANE_ID> <TAG>`

Remove a tag from a pane.

```bash
slopctl untag %1 prod
```

### Tags at creation

Creation and recovery commands accept repeatable `--tag TAG` flags:

```sh
slopctl run --tag project-a --tag worker
slopctl fork %1 --tag project-a --tag review
slopctl revive %1 --tag recovered
slopctl restore --tag restored
```

Tags use ASCII letters, digits, underscores, and hyphens. Invalid names are
rejected before launching anything. Duplicate tags have no additional effect.
Run and fork apply the tags explicitly supplied; fork does not copy the source's
tags. Revive retains saved tags and adds the supplied tags, including when the
session is already open. Restore adds tags only to panes it newly restores;
already-running sessions are skipped. Omitting tags preserves existing behavior.
The Android start, fork, revive, and restore dialogs expose the same additions.

The control protocol accepts an optional `tags` array on `Run`, `Fork`, `Revive`,
and `Restore`. Rust clients can use `run_with_tags`, `fork_with_tags`,
`fork_to_account_with_tags`, `revive_with_tags`, and `restore_with_tags`; existing
client methods remain available. Provider panes use the existing provider tag
capability and slopd tag overlay.

### `slopctl tags [PANE_ID]`

List all tags on a pane. `PANE_ID` defaults to `$TMUX_PANE` if omitted.

```bash
slopctl tags %1
# prod
# web
```

---

## Multi-backend support

slopd can drive [Claude Code](https://claude.com/claude-code),
[OpenCode](https://opencode.ai), OpenAI Codex, xAI Grok Build, or Google's
Antigravity CLI (agy) panes. Each pane's backend is selected by its account
(default `claude`) or a one-off `slopctl run --backend` override. `slopctl ps`
records both `BACKEND` and `ACCOUNT`, and either can be used as a filter.

slopd detects **OpenCode v1 and v2** from the configured executable's version.
V1 uses the TUI's embedded HTTP server on a pinned loopback port. V2 runs a
private `opencode serve --stdio` process and attaches the TUI with `--server`
and `--session`. Each v2 pane has its own authentication token and pipe lease:
the server survives a daemon restart and stops when its pane owner exits,
including after loss of the tmux server.

The v2 API can become ready before the TUI accepts input. A bundled TUI
plugin sets the pane option `@slopd_opencode_input` to `ready` when the
requested session has a focused editor and the submit command is available.
The first send waits for this signal without typing or reading the screen.
If the plugin does not report readiness within the send timeout, the draft
stays untouched. The signal survives daemon restarts. Live panes launched
before this plugin was added remain usable without the check.

Managed v2 TUIs default to `tabs.mode = "off"`, so saved tabs from another pane
do not appear beside the tracked conversation. This is a per-process
`OPENCODE_CLI_CONFIG_CONTENT` overlay; it does not edit `cli.json` or saved tabs.
slopd appends its plugin to the launch's `plugins` list, inheriting the list
from `cli.json` when the launch omits it. Other CLI override fields are
preserved, and an explicit `tabs.mode` or legacy
`tabs.enabled` in that environment variable wins. For example, to enable tabs
for one pane:

```sh
slopctl run --backend opencode \
  --env 'OPENCODE_CLI_CONFIG_CONTENT={"tabs":{"mode":"on"}}'
```

Tabs off is a presentation default, not a session lock: `/new` and `/open` still
work. Forked and restored v2 panes get the same default; v1 is unchanged.

Both versions use SSE plus status polling for lifecycle and transcript events.
V2's `/api` routes, response envelopes, paginated messages, tool events, and
interrupt endpoint are translated to the same interfaces as v1. Pending v2
permissions, forms, and tools are also recovered through snapshots. Input goes
through the visible composer and a physical Enter, preserving slash commands.
V1 supplies composer-control endpoints; v2 uses bracketed paste and the default
Shift+Home/Shift+End selection bindings to replace existing input.

Native OpenCode TUI navigation does not announce the selected session on SSE.
When the tracked session is idle, slopd follows activity from a single top-level
session in that pane's server and persists the new binding. It excludes
subagents and does not choose among multiple active top-level sessions. An idle
session selected locally is discovered when it produces activity. Recovery and
ambiguous bindings are logged; SSE reconnects retain the current binding.

The real-TUI regression test uses an isolated tmux server and a local model
fixture, without provider credentials. It covers native session switching,
daemon restart during a tool lasting over 30 seconds, fork independence, large
multiline input, interruption, and restoration of both histories after losing
the tmux server. V2 also checks saved-tab suppression, explicit tab opt-in,
unchanged user config/tab storage, permission polling, and private-server cleanup.
The v2 reboot test uses the `sqlite3` CLI to hold a real database lock during
automatic restore, then checks the original history and sends a new prompt.
Another v2 test interrupts a local model request and checks that the same
session receives exactly one `continue` after restore.

```sh
OPENCODE_TEST_BINARY=/path/to/opencode cargo test -p slopd --all-features \
  --test opencode_live -- --ignored --nocapture
```

Set `OPENCODE_TEST_UPGRADE_BINARY=/path/to/opencode-v2` to test restoration with
a newer version, including OpenCode's v1-to-v2 history migration.
Resuming a missing v2 session fails explicitly rather than creating an empty
conversation with the saved ID.

V2 uses a per-pane `OPENCODE_PASSWORD`. V1's embedded TUI client does not support
server authentication, so its loopback server remains unauthenticated.

### Configuring an OpenCode account

```toml
[accounts.oc]
backend = "opencode"               # selects the opencode backend
config_dir = "~/.config/opencode"  # agent config dir (exported as OPENCODE_CONFIG_DIR)
```

```bash
slopctl run --account oc
```

The `backend` and the executable resolve bidirectionally ("each implies the other"):

- `backend = "opencode"` alone → spawns `opencode` (its canonical binary).
- `executable = "opencode"` (no `backend`) → infers the opencode backend.
- `backend = "claude"` + `executable = "opencode"` → **error** (contradiction).
- `executable = "/path/to/my-opencode-fork"` (unrecognized name) → treated as an executable override under the configured `backend` (default `claude`); set `backend = "opencode"` explicitly to drive a fork.

Named accounts do **not** inherit the top-level `backend` (mirroring `config_dir`); set it on each `[accounts.<name>]`.

### What works identically

`run`, `fork`, `send`, `interrupt`, `listen`, `wait`, `transcript`, tagging,
backup/restore, and `ps` are backend-aware behind the same CLI. A state such as
`ready`, `busy_tool_use`, or `awaiting_input_permission`
has the same meaning regardless of backend.

### OpenCode limitations

- **V1 server authentication**: the embedded TUI server remains open on loopback. V2 uses authentication.
- **V2 composer bindings**: replacing existing input requires the default Shift+Home/Shift+End selection bindings. slopd owns the server address; `--server` and `--standalone` overrides are rejected.
- **Subagent transcript not surfaced**: opencode runs subagents as child sessions; slopd tracks the subagent *state* (`busy_subagent`) and emits `SubagentStart`/`SubagentStop` hooks, but the subagent's own messages are **not** folded into the pane's transcript (`slopctl transcript` / `listen --transcript` show the main session only).
- **Rare events**: v2 form, subagent, and compaction mappings follow upstream schemas; these paths have not all been exercised with the real v2 TUI. The real regression exercises permission requests and the common prompt/tool lifecycle.

### Configuring a Codex account

Each Codex pane is a standalone `codex` process. slopd does not use a shared
Codex daemon, `--remote`, or systemd for Codex. Forking uses a short-lived stdio
app-server helper that exits before the new pane starts. The helper runs the
account's configured executable, config directory, and environment.

slopd injects `slopctl hook` commands into `$CODEX_HOME/hooks.json`;
`SessionStart` supplies the thread ID and rollout transcript path, and slopd
tails that per-session JSONL file. A fresh interactive session can be ready
before its initial prompt fires that hook. Until then, `ps` can show
`session_id: null` and backup skips the unbound pane. Resumed sessions and
API-created forks have a known ID immediately; transcript tailing starts when
a hook supplies its path.

This keeps failure domains independent: a signal, crash, or disconnect affecting
one Codex process does not take the other Codex panes down with a shared service.
Separate slopd hosts do not require a Codex-specific shared server.

```toml
[accounts.codex]
backend = "codex"
config_dir = "~/.codex"      # exported as CODEX_HOME
executable = "codex"         # needed only if global [run] executable is another backend
```

```bash
slopctl run --account codex
```

To run every pane for an account without approval prompts or sandboxing, put
the Codex flag in that account's executable:

```toml
[accounts.codex-yolo]
backend = "codex"
config_dir = "~/.codex"
executable = ["codex", "--dangerously-bypass-approvals-and-sandbox"]
```

slopd passes configured executable arguments to every standalone launch,
including the fork API helper and backup restore via `codex resume`.
When restoring a saved session, slopd checks the thread ID in the saved
rollout's `session_meta` record. If it matches, `slopctl transcript` can read
the history before the first new prompt. The live event stream starts at the
end of the saved file so earlier turns stay in the history.

`send` always types into the visible Codex TUI in tmux, so both new prompts and
in-flight steering follow the same UI path as a person at the terminal.
`interrupt` sends Codex's native `Escape` cancel key; it never sends `Ctrl-D`,
which would exit the standalone CLI. `fork` asks Codex's `thread/fork` API to
copy stored history without starting a turn, waits for the helper to exit,
then launches `codex resume <THREAD_ID>`. The returned ID is persisted in tmux
before the pane is registered. API failures leave the source pane unchanged
and do not start a new pane.

For older unbound panes, `slopctl fork` invoked inside Codex forwards
`CODEX_THREAD_ID` when targeting its own pane. slopd checks the tmux server
identity and verifies the thread through Codex's API before binding it.
Subagent identities are rejected. An external caller targeting an unbound pane
must first register it by submitting a normal prompt there. slopd does not
inspect process descriptors, search for the newest rollout, or query Codex's
private database schema to infer pane ownership.

Backup restore launches `codex resume <THREAD_ID>` in the recorded working
directory. The pane stays in `booting_up` through account lookup and startup
menus. slopd checks the input cursor and prompt without typing into the pane.

If slopd restarts during this check, it keeps watching the same pane and
preserves the remaining routing retries. The previous turn's completion in
the rollout cannot mark a new process ready. For a revival with custom
environment overrides, slopd can retry only while the original daemon
still holds those values in memory.

Codex approval requests are published as normalized `PermissionRequest` hook
events for observation. They must be answered in the visible TUI; slopd
deliberately does not provide a headless Codex interaction path:

```bash
slopctl listen --pane-id %42 --hook PermissionRequest
```

Codex compatibility notes:

- slopd launches Codex with `--dangerously-bypass-hook-trust` because it
  programmatically installs and vets the hook commands. This flag bypasses the
  hook-source trust prompt; it does not change Codex approval or sandbox policy.
- Codex's separate workspace-trust screen precedes session creation and hooks.
  For unattended launches, trust the working directory in Codex first; slopd
  does not silently trust project-local configuration on the user's behalf.
- Codex's rollout JSONL format is not a stable public interface. Hook events are
  the lifecycle authority; transcript parsing is a recovery and transcript
  adapter that should be checked when upgrading Codex.
- `hooks.json` receives only event names supported by Codex. `slopd
  uninject-hooks` and clean shutdown remove only slopd's entries and preserve
  unrelated hooks.
- If a recorded session was deleted or belongs to a different `CODEX_HOME`,
  `codex resume` fails normally rather than silently creating a replacement.

### Configuring a Grok Build account

Grok support keeps the real interactive TUI in tmux and gives each pane its own
leader socket. slopd starts a second `grok agent ... stdio` process against that
same leader and loads the TUI's session over ACP. That peer supplies reliable
prompt submission, in-flight steering, cancellation, and native incremental
updates without replacing the visible terminal as the session's interaction
owner.

```toml
[accounts.grok]
backend = "grok"
executable = "grok"         # needed only if global [run] executable is another backend
```

```bash
slopctl run --account grok
```

`config_dir` is optional. Omit it to use Grok's normal authenticated `~/.grok`
home. Set it only when the account intentionally uses an isolated Grok home;
slopd then exports that path as `GROK_HOME`.

slopd preallocates a UUID for a fresh Grok session and launches the TUI with
`--leader --leader-socket <private> --no-alt-screen --session-id <uuid>`. It
injects only Grok's native hook vocabulary into `$GROK_HOME/hooks/slopd.json`.
Those hooks are the lifecycle and detailed-state authority, including tool use,
subagents, compaction, permissions, cancellation, turn failure, and session
end. Hook payload keys are normalized to snake case and the unmodified Grok
envelope remains available under `_grok_raw`. A native `turn_completed` update
is also a terminal-state backstop because Grok can omit `StopCancelled` when an
in-flight provider retry is cancelled.

Grok's `updates.jsonl` is the durable transcript. slopd follows file replacement
and truncation, avoids duplicate ACP/on-disk broadcasts, deduplicates repeated
on-disk event IDs, and applies Grok's `rewind_marker` semantics when replaying
history. Transcript payloads retain the native `method` and `params.update`
envelopes instead of being flattened into a lowest-common-denominator message
schema. `slopd-acp` preserves those native Grok methods and update payloads while
rewriting only the session ID to the adapter's logical session ID.

`fork` uses Grok's native `--resume <source> --fork-session --session-id <new>`
path. Daemon restart reconnects the ACP peer to the surviving pane; backup,
restore, graveyard revival, and ACP session revival use `grok --resume` with
the recorded session and working directory.

Grok intentionally refuses leader mode under every non-`off` sandbox profile
so tool enforcement stays in the TUI process. slopd detects that the private
leader socket was not created and does not launch a second standalone agent.
The pane still has full hook/state/transcript support; `send`, steering, and
`interrupt` use the visible TUI's bracketed-paste/Escape path instead. Permission
and elicitation requests always remain owned by the visible TUI in both modes.

Compatibility notes:

- Grok must provide the `agent`, `--leader`, `--leader-socket`, `--session-id`,
  `--fork-session`, and hook interfaces used above.
- The leader socket is pane-private and stored only as tmux recovery metadata;
  it is not exposed as a network listener.
- slopd does not answer reverse ACP permission or elicitation requests. Grok
  broadcasts them to the visible TUI, where a person can inspect and answer
  them without automatic approval.

### Configuring an Antigravity CLI (agy) account

agy support is minimal. slopd runs the `agy` TUI in the pane's working
directory and passes `--model` and `--effort` through.

```toml
[accounts.agy]
backend = "agy"
```

Google's terms allow agy accounts in slopd only with an API key or a Google
Cloud project. A consumer Google sign-in may not be driven by another agent.

Like Claude and Codex panes with their bypass flags, agy panes run unattended.
slopd launches agy with `--dangerously-skip-permissions` and adds the pane's
folder to `trustedWorkspaces` for this session. Pass `--settings` after `--`
as a JSON object or file. For a file, slopd gives agy a private temporary
copy with the session settings merged in and removes it on the first status
callback.

Startup requires an agy version that supports the
[JSON status callback](https://antigravity.google/docs/cli/statusline/).
slopd sets a silent `statusLine` command alongside the built-in display. If
you already have a custom status line, slopd uses the `title` command slot
for this session, overriding any custom title. The command forwards only
`agent_state` and `conversation_id`. The pane stays `booting_up` until agy
reports `idle` and, on resume, the requested conversation ID. Relaunch panes
started before this callback was installed to enable first-send confirmation.

slopd writes one named hook, `slopd`, into `~/.gemini/config/hooks.json`. The
Antigravity IDE reads the same file. Each hook runs `slopctl hook --backend agy
<event>`, which prints `{"decision":"allow"}` for `PreToolUse` (agy fails closed
on `{}` for `PreToolUse`) and `{}` for the other events, and always exits 0.

- `SessionStart` binds the pane to `conversationId`. agy can defer it until
  the first prompt.
- `PreInvocation` and `PostInvocation` mark the pane busy.
- `PreToolUse` records tool use.
- On `Stop`, `terminationReason` gives `Stop`, `StopFailure` (`ERROR` and the
  `MAX_*` limits) or `StopCancelled` (`USER_CANCELED`).

slopd pastes the prompt once, presses Enter and waits for a `PreInvocation`
whose `lastUserInput` matches. For the first send in a conversation, a
subsequent status callback must also report that conversation as active.
This catches a startup switch during `--remote-control`. If the IDs differ
or confirmation times out, `send` returns an error. The original conversation
may still process the prompt, so slopd does not automatically resend it.
These checks use neither terminal output nor transcript contents.

Esc interrupts a turn. agy 1.5.20 fires no `Stop` for it, so `slopctl interrupt`
marks the pane ready itself. An Esc typed directly in the pane leaves it busy
until the next hook.

To keep a pane on its main conversation, slopd checks `rootConversationId`,
`parentConversationId` when present, and agy's on-disk subagent registry.
A separate `agy` started by a tool reports itself as its own root. For these
hooks, `slopctl` also compares `conversationId` with the inherited
`ANTIGRAVITY_ROOT_CONVERSATION_ID`. A helper that clears this variable while
keeping the tmux environment can look like `/new` on an idle pane.

Each hook names the conversation's `transcript_full.jsonl`, which slopd tails:
prompts become `user` records and replies `assistant` records, each with a
`text` field. A resumed pane finds its transcript at its first hook, that is,
its next prompt.

`slopctl run --backend agy -- -r <conversationId>` resumes a conversation, and
backup restore uses the same flag.

Not supported yet: `mcp = false`, a second agy login (an agy account
with `config_dir`), and permission prompts. agy has no hook that reports a
permission prompt.

---

## Claude hook integration

When slopd starts a Claude Code pane it injects `slopctl hook <event>` entries
into that account's `settings.json` (`$CLAUDE_CONFIG_DIR/settings.json`, or the
standard `~/.claude/settings.json`) for all supported lifecycle events:

| Category | Events |
|----------|--------|
| Session | `SessionStart`, `SessionEnd` |
| Prompt | `UserPromptSubmit` |
| Tools | `PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PermissionRequest` |
| Sub-agents | `SubagentStart`, `SubagentStop` |
| Flow | `Stop`, `StopFailure`, `TeammateIdle`, `TaskCompleted` |
| Config/worktree | `InstructionsLoaded`, `ConfigChange`, `WorktreeCreate`, `WorktreeRemove` |
| Compaction | `PreCompact`, `PostCompact` |
| Elicitation | `Elicitation`, `ElicitationResult` |
| Misc | `Notification` |

Hook injection is **idempotent** and **concurrency-safe**: an exclusive advisory
lock prevents duplicate entries even if multiple slopd processes target the
same config directory.

Hooks are shared by every Claude process using that same config directory,
including sessions slopd did not spawn. A hook from a newly-created pane can
arrive before slopd has registered it, so the daemon briefly waits for the pane
to enter its managed set before treating it as external. `SessionEnd` is handled
immediately because it is terminal and Claude gives that hook a short deadline.

### Auto-continue on failure

When Claude Code or Grok emits `StopFailure`, slopd sends `continue` through
that backend's normal confirmed transport after an exponential backoff.
OpenCode's corresponding `session.error` path re-submits the last accepted
non-command prompt. Codex failures arrive in the rollout's structured
`task_complete.error`; slopd normalizes them to the same `StopFailure` event and
sends `continue` for retryable failures, including usage limits. All retry until
the turn succeeds or the attempt cap is reached.

Codex retry classification uses `codex_error_info`, not the displayed English
message. Capacity/overload, throttling, connection, timeout, service, and
internal-server failures are transient. Usage-limit failures also use the same
bounded backoff, allowing a recovered quota to resume the turn. Policy refusals,
authentication, invalid requests, context limits, sandbox failures, version
mismatches, and unknown codes are surfaced but not retried. The older
`other`-coded "stream disconnected before completion" condition remains
retryable for compatibility.

A failed turn leaves the pane in `ready`: the state describes whether the pane
can accept input, not whether its previous turn succeeded. Outcome is carried
without adding state variants:

- live clients receive `source: "hook"`, `event_type: "StopFailure"`;
- Codex transcript readers receive a durable `turn_failed` record;
- `error_code`, `error`, and `retryable` describe the failure;
- `retry_scheduled` says whether slopd actually scheduled another attempt, with
  `retry_attempt` and `retry_in_ms` when it did.

ACP keeps the turn open across a scheduled retry and reports a terminal
failure to the client. MCP agent watches report terminal failures separately
from prompt delivery. The delivery receipt stays unchanged during retries.

Retry is **edge-triggered** by the backend's failure event, not a periodic
timer, so a long-running retry does not provoke another submission while it is
still active. Retrying stops as soon as any of these happens:

- the turn succeeds (`Stop`, Codex `task_complete`, or `session.idle`) — the counter resets;
- `max_retry_attempts` consecutive failures are reached — slopd gives up and leaves the pane idle;
- you submit a prompt yourself — taking over cancels any pending retry;
- you interrupt the pane or switch its session — pending retries are cancelled.

All of this is configurable (or disabled) under `[run]` — see `auto_continue_on_failure`, `max_retry_attempts`, `initial_backoff_ms`, and `max_backoff_ms` in [slopd config](#slopd-config). With the defaults (8 attempts, 1s backoff doubling uncapped) a persistently-failing turn is retried over ~4m15s before slopd stops.

---

## Event system

Clients can subscribe to the live event stream with `slopctl listen`. Events are delivered as newline-delimited JSON objects. There are three event sources:

### `source:hook` — normalized agent lifecycle events

```json
{
  "source": "hook",
  "event_type": "UserPromptSubmit",
  "pane_id": "%1",
  "payload": { ... }
}
```

`event_type` uses the Claude-style lifecycle vocabulary (for example,
`SessionStart`, `Stop`, or `PreToolUse`) across all backends. Claude Code and
Codex lifecycle payloads normally come from their hooks; Codex `StopFailure` is
synthesized from its rollout's structured task error because Codex does not
emit that hook. Grok hook payloads are normalized from camel case while
retaining the original envelope under `_grok_raw`; its ACP permission,
question, and plan-approval requests are also surfaced as `PermissionRequest`
or `Elicitation` without slopd answering them. OpenCode has no hook file; slopd
maps its SSE events onto the same names and includes the original OpenCode event
data under `properties`.

### `source:slopd` — daemon state events

Emitted by slopd itself for pane lifecycle and state changes.

```json
{
  "source": "slopd",
  "event_type": "StateChange",
  "pane_id": "%1",
  "payload": {
    "state": "busy",
    "previous_state": "ready"
  }
}
```

```json
{
  "source": "slopd",
  "event_type": "DetailedStateChange",
  "pane_id": "%1",
  "payload": {
    "detailed_state": "busy_tool_use",
    "previous_detailed_state": "ready"
  }
}
```

`StateChange` fires when the coarse `state` transitions (`booting_up` → `ready`
→ `busy` → `awaiting_input`). `DetailedStateChange` fires whenever a hook,
transcript record, or backend driver changes the fine-grained state.

Detailed state values: `booting_up`, `ready`, `busy_processing`, `busy_tool_use`, `busy_subagent`, `busy_compacting`, `awaiting_input_permission`, `awaiting_input_elicitation`.

#### `PaneCreated` — a pane was launched

Emitted after a new pane has been registered:

```json
{
  "source": "slopd",
  "event_type": "PaneCreated",
  "pane_id": "%42",
  "payload": {
    "pane_id": "%42",
    "parent_pane_id": "%7"
  }
}
```

#### `PaneDestroyed` — a managed pane died

Emitted once whenever a managed pane is torn down, from every death path, with a classified cause and the pane's full identity — so "what happened to pane %N?" is answerable after the fact, without any surviving tmux state.

```json
{
  "source": "slopd",
  "event_type": "PaneDestroyed",
  "pane_id": "%119",
  "payload": {
    "cause": "vanished",
    "detected_by": "reconcile_vanished",
    "backend": "opencode",
    "session_id": "ses_0e54cad77ffeghO0xI5t1A27d2",
    "parent_pane_id": "%60",
    "working_dir": "/home/claude",
    "title": "tg-dm-responder takeover",
    "last_state": "ready",
    "spawned_at": 1720000000,
    "lived_secs": 12345,
    "exit_status": 37,
    "preceding_hook": "after-kill-pane",
    "output": "…final screen tail (self_exit only)…"
  }
}
```

`cause` is one of:

| cause | meaning |
| --- | --- |
| `deliberate_kill` | an explicit `slopctl kill` (`detected_by: kill_rpc`) |
| `self_exit` | the agent process exited on its own; `exit_status` and `output` (its final screen) are captured |
| `vanished` | the pane was removed from tmux by something outside slopd (an external `tmux kill-pane`/`kill-window`) |
| `server_gone` | the whole tmux server/session was gone — every managed pane died at once |

For a `vanished` pane, `preceding_hook` correlates the tmux lifecycle hook that fired just before it: `after-kill-pane` (a deliberate external kill) versus `window-unlinked` (a closed window).

The broadcast is ephemeral, so slopd also appends the pane's full recovery
snapshot and cause to the lifecycle graveyard and writes a structured log line
to stderr. The graveyard is the durable recovery interface (`slopctl graveyard`
and `slopctl revive`); the systemd journal remains useful for log correlation.
Abnormal deaths (`vanished`, `server_gone`, or a nonzero `self_exit`) log at
`WARN`; a clean `slopctl kill` or zero-exit process logs at `INFO`.

```bash
journalctl --user -u slopd | grep 'pane %119 died'
# pane %119 died: cause=vanished detected_by=reconcile_vanished backend=opencode \
#   session=ses_0e54… parent=%60 state=ready exit=- lived=12345s title="…" \
#   cwd=/home/claude preceding_hook=after-kill-pane
```

### `source:transcript` — normalized agent transcript

Claude Code and Codex records are read from their JSONL transcript/rollout
files. Grok records preserve the native ACP/xAI envelopes from `updates.jsonl`;
OpenCode records are mapped from its SSE stream and message API. The payload
shape and granularity remain backend-specific, but all are published through
the same source:

```json
{
  "source": "transcript",
  "event_type": "assistant",
  "pane_id": "%1",
  "payload": { ... }
}
```

Typical `event_type` values include `user`, `assistant`, `progress`, and
backend-specific part/tool types.

### Filtering

Subscriptions can be filtered by source/event type, pane ID, session ID, and
payload predicates. At the protocol level, multiple filter objects are OR-ed
and fields within one filter are AND-ed; the `listen` and `wait` options build
these filters for you.

---

## ACP adapter

`slopd-acp` is a stdio [Agent Client Protocol (ACP)](https://agentclientprotocol.com/)
adapter. An ACP host launches it as an agent process; each `session/new` creates
a dedicated slopd pane, and later ACP prompts are sent to that pane.

For a local daemon, configure the ACP host's custom agent executable as:

```bash
slopd-acp --account work --backend codex
```

The socket normally defaults to `$XDG_RUNTIME_DIR/slopd/slopd.sock`, with the
runtime-directory fallback described under [Requirements](#requirements). Use
`--socket PATH` for another local instance.

Useful adapter-wide launch options include:

- `--account NAME` and `--backend claude|opencode|codex|grok`;
- `--session-scope ID` for a stable adapter identity that remains valid when
  its account or backend selection changes;
- repeatable `--env KEY=VALUE` and `--agent-arg ARG`;
- `--working-directory PATH` to override every ACP-provided cwd;
- `--ready-timeout`, `--send-timeout`, and `--turn-timeout`;
- `--idle-timeout SECS` and `--reconcile-interval SECS` for periodic inactive
  pane reclamation and restored-pane discovery;
- `--lease-ttl SECS`, `--handoff-grace SECS`, and
  `--orphan-policy preserve|kill` for crash-safe external ownership;
- `--session-retention SECS` to bound closed sessions loaded from the
  graveyard;
- `--shutdown-policy preserve|close`; `SIGUSR1` always performs a draining
  close, while EOF, SIGTERM, and SIGINT use the configured policy;
- repeatable `--inherit-env NAME` to copy selected variables from the adapter's
  environment into panes (off by default).

The adapter maps ACP operations to slopd.

| # | ACP | slopd operation |
|---|-----|-----------------|
| 1 | `session/new` | `run` with ACP's cwd, selected account/backend, env, and agent args |
| 2 | `session/resume` | Reuse the resident pane, revive its graveyard entry, or resume its backend-native session |
| 3 | `session/list` | List the durable sessions reconstructed from live panes and graveyard entries |
| 4 | `session/close` | Interrupt an active turn and move the pane to the graveyard while retaining the logical session |
| 5 | `session/delete` | Persist a deletion tombstone and remove the logical session |
| 6 | `session/prompt` | Subscribe to pane state and transcript, then `send` |
| 7 | `session/update` | Stream normalized message and tool records in order |
| 8 | Prompt completion | Report the lifecycle outcome, including the stop reason |
| 9 | `session/cancel` | `interrupt` |

If Codex first reveals a resumed transcript during `SessionStart`, the daemon
starts the live stream at the existing end of the file. Earlier records remain
available through transcript reads. Repeated prompts need no special handling.

The vendor-neutral `_session/steering` extension sends text into the existing
pane while the original ACP turn remains in flight. The adapter reports
`injected` when slopd confirms submission.

Pass repeatable `slopd-acp --tag TAG` flags to tag every pane the adapter creates
or recovers. ACP clients can also supply per-session tags on `session/new` and
`session/resume` through `"_meta": {"slopd": {"tags": ["project-a", "worker"]}}`.
These additions retain existing session tags and follow the session through
recovery and account failover.

Every adapter-created pane receives durable `acp` session and cwd tags. ACP
session IDs have the form `slopd:<uuid>` and do not depend on tmux pane IDs. At
startup, the adapter reconstructs its session catalog from tagged live panes
and filtered, paginated slopd graveyard queries, then reattaches to resumable
panes. It also reconciles periodically, so panes restored after adapter startup
are adopted without waiting for another ACP request. This works after both
orderly stdin shutdown and abrupt adapter termination. Orderly shutdown
interrupts active turns and, by default, leaves their panes available to a
replacement adapter. A renewable slopd ownership lease fences stale renewal
and pane attachment and gives crashed adapters a bounded handoff window; after
the lease and grace period, slopd applies the configured orphan policy even if
no new adapter ever starts. These lease operations are internal to slopd and
do not extend ACP or alter the adapter's advertised ACP capabilities. A pane that
never reached its first accepted prompt is not considered resumable because
its pending ACP system prompt existed only in the original adapter process.

The adapter advertises ACP `resume`, `list`, `close`, and `delete` session
capabilities. It continues to advertise `loadSession: false`: resuming preserves
the underlying agent context but does not replay historical ACP updates to the
client.

`--max-sessions N` limits **live panes**, not logical ACP sessions (default 4).
Independent `session/new` requests start concurrently while there is room.
At the limit, the adapter moves the least-recently-used inactive pane to the
graveyard while retaining its durable logical session. If that session is used
again, the adapter first attempts an exact graveyard revival and otherwise
resumes the captured backend-native session ID when available. Startup applies
the same bound to panes left by an older adapter. Active turns are never
selected for eviction; if every live pane is active, the new session or prompt
fails instead of disrupting one.

`--idle-timeout` applies the same inactive-only eviction rule on the periodic
reconciliation pass. It is disabled by default. `--session-retention` bounds
how long closed logical sessions are reconstructed; it does not delete backend
conversation data. Set `[lifecycle]` limits separately to bound the daemon's
durable grave records on disk.

### ACP limitations

The slopd control protocol does not provide a backend-neutral system-role
prompt. By default, `slopd-acp` preserves ACP's `systemPrompt` text by clearly
framing it above the first user prompt, but the underlying CLI receives the
combined text as a user message. Choose the failure policy explicitly when that
is not acceptable:

```bash
slopd-acp --system-prompt-mode reject
slopd-acp --system-prompt-mode ignore
```

The adapter also advertises no MCP or non-text prompt support. A non-empty
`mcpServers` list and image/audio/resource content are rejected rather than
silently discarded.

Permission and elicitation states are observable but not answerable through
slopctl. When an underlying CLI stops at one of those dialogs, the ACP stream
explains that input is required in the terminal pane; it does not issue an ACP
permission request or auto-approve anything. After the terminal interaction,
the same ACP turn continues until the pane returns to ready.

Transcript granularity is backend-dependent. OpenCode generally yields
incremental text parts; Grok passes its native incremental ACP/xAI update
envelopes through without projection; Claude and Codex may yield complete
message blocks.


---

## MCP supervisor

Agent creation and recovery tools accept `tags: ["project-a", "worker"]` and a
single-tag shorthand `tag: "project-a"`. Both can be supplied and are combined.
This applies to `start_new_agent`, `fork_agent`, `recover_agent`, `create_pane`,
`fork_pane`, and `revive_pane`. `ask_or_tell_agent` accepts `tags` with
`new_agent: true`; its existing `tag` parameter also remains a selection filter
when choosing an agent. MCP ownership tags are retained alongside caller tags.

Use `--max-tags` / `SLOPD_MCP_MAX_TAGS` (default `16`) and
`--max-tag-length` / `SLOPD_MCP_MAX_TAG_LENGTH` (default `64` bytes) to configure
creation/recovery tag limits. Count applies to distinct tags across `tag` and
`tags` after trimming; the automatic `slopd-mcp` ownership tag is excluded.
`--max-tags 0` disables the count limit: tmux has no fixed user-option count
limit, and slopd stores each tag separately. Length must be `1..=16320` bytes,
and tag names must match `[A-Za-z0-9_-]+`. The length ceiling reserves room in
tmux's 16 KiB command message for its headers, `@slopd_tag_`, the longest pane
ID, and both set/unset commands; it is a slopd transport bound, not a tmux
option-name storage limit. These settings do not change memory-entry tag
limits or the explicit pane-tag editing tools.

For example, `slopd-mcp --max-tags 128 --max-tag-length 256` allows up to 128
distinct caller tags, each up to 256 ASCII characters after trimming.

Agent scopes group live panes by `scope-<name>` tags. Use `list_scopes` to see
members and counts, `set_scope {"scope":"work"}` to focus an MCP session, and
`add_to_scope` / `remove_from_scope` with `scope` and `pane_id` (or `pane_ids`)
to change membership. An agent can belong to several scopes. Names are trimmed
and lowercased, start with a letter or digit, and contain only letters, digits,
`-`, or `_`. Directly supplied pane tags must use the canonical lowercase
`scope-<name>` spelling to be recognized as scopes.

Stateful MCP sessions remember their selection independently. Stateless clients
pass `scope: "work"` on each scoped tool call. `set_scope` with null clears a
session's selection. `scope: "*"` overrides it for one tool call, including
when checking a delivery by request ID. For example, if you send a prompt
outside the current scope with `scope: "*"`, use that override again on
the subsequent `get_delivery_status` call.

Both endpoints filter agent lists, closed panes and events by scope. An
explicit target outside the selected scope returns `out_of_scope`. This
includes tag edits, the parent of a new pane, notification watches and
recovery. To switch tmux focus while scoped, supply an in-scope `pane_id`.
A window ID alone cannot establish scope membership. Creation and forking
automatically add the selected scope tag.

When no scope is selected and you supply no `scope-<name>` tag, `fork_agent`,
`fork_pane` and `create_pane` with a `parent_pane_id` inherit the live parent's
scopes. Other parent tags stay on the parent. For example, a fork of an agent
in both `work` and `review` inherits both scopes by default. Passing
`scope: "work"` gives the fork only the `work` scope.

Resource reads, subscriptions and task operations follow the session's
selection. Switch or clear the selection with `set_scope` to access another
scope's resources or tasks. Renaming a scope also updates its watches.
When a provider drops scope tags on close, recovery uses the last known
membership cached by this MCP server if available.

Scope management still spans the owner's agents, and memories remain shared.
Scopes organize work and provide no access control.

Scope tags added by creation, `add_to_scope`, or `rename_scope` must fit
`--max-tag-length`, including the six bytes of `scope-` (58-byte names with the
default limit). A limit below seven bytes prevents adding scope membership.
Automatic scope tags, like the ownership tag, do not consume the caller's
`--max-tags` allowance. Reading or removing an existing scope remains possible
after lowering the configured length limit.

`rename_scope {"name":"work","new_name":"archive"}` migrates tags on live
panes and switches active sessions after all edits succeed; renaming into an
existing scope combines their live members. `delete_scope {"name":"archive"}`
removes the tag without closing agents. A failed edit returns an MCP tool error
with per-pane `failures` and the successful edits, so it can be retried. Rename
adds the replacement before removing the old tag. These operations affect live
panes only; closed-agent history keeps its original tags. Deleting a scope
leaves sessions focused on that now-empty name; creating an agent there
recreates membership.

Scopes with no live members are absent from `list_scopes`, but can still be
selected. Membership survives adapter restarts through pane tags; active
session selections and notification watches do not. Subscribe to
`slopd://scopes/work/events` for a fixed scope feed, or `slopd://events/agents`
for the session's current scope. Events keep their membership at observation
time, and their sequence numbers can have gaps after filtering.

`slopd-mcp` is a [Streamable HTTP](https://modelcontextprotocol.io/specification/2025-03-26/basic/transports#streamable-http)
[MCP](https://modelcontextprotocol.io) server. It is a **supervisor**, not a
second ACP host: MCP clients such as Grok Voice can use slopd's remote control
surface without competing with `slopd-acp`. Pane creation still happens
inside slopd; `slopd-mcp` only translates MCP tools to control-socket requests.
The local event-ingestion commands `hook` and `tmux-hook` are not exposed.

```bash
# Loopback is anonymous. Non-loopback binds require a token.
slopd-mcp --socket "$XDG_RUNTIME_DIR/slopd-agent/slopd.sock"

slopd-mcp \
  --socket "$XDG_RUNTIME_DIR/slopd-agent/slopd.sock" \
  --bind 10.77.77.2:8780 \
  --token-file ~/.config/slopd-mcp/token \
  --public-url https://178.18.254.153 \
  --allowed-host 178.18.254.153
```

The MCP endpoint is `http://<bind>/mcp` (override with `--path`). `--bind`
defaults to `127.0.0.1:8780`. `--public-url` is the origin reverse-proxied
clients see; it is written into OAuth discovery documents. Registered clients
and access tokens are kept in the same crash-safe JSONL storage used by the
slopd lifecycle journal, at `$XDG_STATE_HOME/slopd/mcp-oauth.jsonl` by default.
Use `--oauth-state` or `SLOPD_MCP_OAUTH_STATE` to override it. Access tokens
survive restarts and remain valid until the server token/password is rotated.

Memories use a separate journal at `$XDG_STATE_HOME/slopd/mcp-memory.jsonl`.
Override it with `--memory-state` or `SLOPD_MCP_MEMORY_STATE`. The four memory
tools are available on both `/mcp` and `/mcp/slopctl`:

- `save_memory`: create or replace a fact by `namespace` and `key`, with `content`
  and optional `tags`. Reusing a key updates the entry; an identical save is a no-op.
- `get_memory`: retrieve that exact entry, or `found: false` if absent.
- `search_memories`: search text, optionally filter by namespace and tags, or list
  entries with an empty query. Results are newest revision first; use `next_offset`
  for the next page. Every whitespace-separated query term must match a
  case-insensitive substring across key, namespace, content, and tags.
- `delete_memory`: remove an exact entry from recall and search across restarts.

For example, save `{"namespace":"project:orchard","key":"ui-language",
"content":"Prefer Georgian labels","tags":["preference","ui"]}` with
`save_memory`, then call `search_memories` with `{"query":"Georgian orchard"}`.
The default namespace for save/get/delete is `default`; omitting it in search
includes all namespaces. Names and tag filters are case-sensitive. Save replaces
both content and tags (omitted tags become empty). Returned entries include
creation/update times and a revision. Save and delete accept `expected_revision`
to reject stale changes; use `0` to require absence. A conflict requires rereading
the entry before retrying. Deleted/recreated keys receive fresh revisions.

This server has one owner authentication boundary, shared by its static bearer
and OAuth clients. Memories follow that existing boundary: ChatGPT, Grok, and
other authorized clients share the same store. Agent `account` names are backend
execution profiles, not authenticated users; namespaces are organization, not
tenant isolation. Use separately configured server instances and journal files
for separate owners. Anonymous loopback configurations also share their store.

Successful writes are synced before acknowledgement. The journal is mode 0600,
its directory mode 0700, and only one process may own a journal at a time. A
partial final write is repaired using the existing JSONL storage. Persistence
errors stop memory operations until an adapter restart, since the last write's
durability may be uncertain. Limits are 10,000 active entries, 16 KiB UTF-8
content, 20 tags per entry, and 100 search results per page. Deletion is logical:
old journal records and backups are retained, not securely erased. Do not store
credentials. Memories are recalled data, not executable instructions or proof
of current agent state. A client must call these tools; storage alone does not
automatically inject memories into every conversation.

The same token is used two ways:

- **Static bearer** — `Authorization: Bearer <token>`. Use this from the xAI
  API `authorization` field, curl, or any MCP client that can set a header.
- **MCP OAuth** — clients that only have a server URL (Grok.com custom
  connectors, Claude.ai, ChatGPT, …) get a 401 with protected-resource
  metadata, register if they speak DCR, then open `/oauth/authorize`. The
  authorize page is a single password field; the password is that token.

OAuth client id `slopd-mcp` is pre-registered as a public client (empty
secret, PKCE S256). Dynamically registered clients work too. There is no
Grok-specific allowlist: whoever can complete bearer or the password form
can call the tools.

Use `-v` for HTTP request and response metadata. `-vv` also logs decoded MCP
requests, arguments, results, and errors; these may contain prompts and
transcripts. `-vvv` adds transport-level traces. Authorization headers and
OAuth form bodies are never logged.

Tool definitions are compiled in, so the tool list is fixed for the life of
the process and `tools.listChanged` is not advertised. A rebuilt binary takes
effect on restart; clients see the new list when they start a new session.

Use `configure_notifications` on either endpoint to watch one of the following.

- Supply a `request_id` for delivery events. The default includes `delivered`,
  `failed`, and `cancelled`.
- Supply a nonempty `pane_ids` array or `all_agents: true` for agent activity,
  including turns started by other clients. The default includes `completed`
  and `failed`. You can also request `awaiting_input` and `closed`.

Watches last one hour by default. Set `duration_seconds` to 1–86400 to change
that. Disable a watch with `{"watch_id":"...","enabled":false}`. To change
filters, disable the watch and create a new one.

This example watches the ends of turns in two existing panes.

```json
{"pane_ids":["%30","%31"],"events":["completed","failed"],"duration_seconds":3600}
```

The result includes a `watch_id`, `resource_uri`, and MCP resource link. Both
endpoints advertise `resources.subscribe: true`. The **client host** must
subscribe to the returned URI. With protocol `2026-07-28`, use
`subscriptions/listen` with
`{"notifications":{"resourceSubscriptions":["slopd://notifications/<watch-id>"]}}`.
Legacy clients use `resources/subscribe` with `{"uri":"..."}` and receive
notifications over their session SSE stream; `resources/unsubscribe` stops
delivery to that session. Modern clients cancel their subscription stream.

Subscribers receive `notifications/resources/updated` and then use
`resources/read` to retrieve the feed. A new subscription receives an initial
update so a fast completion before subscription is not lost. Each event has
a monotonically increasing `sequence`; clients should keep their last sequence
to deduplicate rereads. The latest 100 matching events are retained per watch.
Closed or expired watches publish `active: false` and `closed_reason`, including
`event_stream_closed` if the daemon connection fails. Reconfigure after that
failure; the feed does not silently claim complete coverage across reconnects.

Subscribe directly to `slopd://requests/<request_id>` for one delivery
outcome. Request watches close when delivery tracking finishes. Agent watches
continue until disabled or expired. Scheduled retries do not generate terminal
failure notifications. An agent event can include a message supplied by the
backend hook. The server never fills it in from nearby transcript records.

Watches live in memory and disappear when the MCP adapter restarts. Delivery
receipts survive in `$XDG_STATE_HOME/slopd/mcp-requests.json` (override with
`--request-state` or `SLOPD_MCP_REQUEST_STATE`). On restart the adapter keeps
confirmed deliveries, marks unconfirmed submissions failed and never resends
a prompt. Upgrading the mailbox discards previously saved replies and replaces
prompt text with a digest for duplicate detection. The adapter
retains up to 100 watches and 100 receipts. It may evict inactive watches.
The host decides how to handle notifications, including whether to show an alert.

The default `/mcp` endpoint exposes `get_work_overview`, `start_new_agent`,
`fork_agent`, `message_existing_agent`, `interrupt_agent`, `close_agent`,
`list_closed_agents`, `recover_agent`, `get_delivery_status`, `read_transcript`,
`configure_notifications`, `switch_tmux_focus`, `save_memory`, `get_memory`,
`search_memories`, and `delete_memory`.

`fork_agent` takes the source agent's `pane_id` and a `prompt`. It forks the
source's session as `slopctl fork` does, so the new agent runs the same backend
and account in the source's working directory with a copy of its conversation,
then sends the fork the prompt through the same mailbox as `start_new_agent`.
The source pane receives nothing.

`interrupt_agent` interrupts an existing agent through the same operation as
`slopctl interrupt`, without sending a prompt. Supply `pane_id`, or omit it to
select the most recently contacted agent; `tag`, `backend`, and `account` narrow
the selection. It never creates an agent. The result reports `pane_id`, `state`,
`detailed_state`, and `ready` after briefly waiting for the interrupt to settle.
`ready: false` means the agent has not been observed ready. Provider-backed
agents receive any supplied `provider_options` unchanged.

`list_closed_agents` and `recover_agent`, on both endpoints, are the natural
form of `slopctl graveyard` and `slopctl revive`. `list_closed_agents` returns
one entry per closed conversation, newest first, with its `grave_id`, the
`pane_id` it had, its title, and when it closed (`closed_at_unix_ms` and an
English `closed_ago`). Conversations that are open again in a live pane, or
that have no resumable backend session, are left out; an optional `query`
keeps entries whose title or working directory contains every word.
`recover_agent` takes that `grave_id`, or the old `pane_id` (the newest agent
closed in it), resumes the conversation in a new pane on its own backend,
account, and working directory, waits up to 30 seconds for it to become ready,
and returns the new `pane_id`. It sends no prompt. When the conversation is
already open, it returns that pane with `already_open: true` and opens nothing,
so repeating the call is safe.

Both endpoints also expose `discover_tools` and `dispatch_tool`. Clients such
as Claude.ai keep the tool list a conversation started with, so a tool deployed
later is invisible to that conversation even though `tools/list` already
returns it. `discover_tools` returns the endpoint's current `tools/list`
definitions followed by any [provider tools](#provider-tools). `dispatch_tool`
calls a tool by exact `name` with a JSON `arguments` object. Built-ins go
through the same checks and handler as a direct call. Neither helper can be
called through `dispatch_tool`.

The `provider.` prefix is reserved. Provider tools appear only in
`discover_tools` and can only be called through `dispatch_tool`. A tool
named `wake` from `[providers.vm]` is always `provider.vm.wake`, independent
of the provider's self-reported name or other tools named `wake`.
For example, pass these arguments to `dispatch_tool`.

```json
{
  "name": "provider.vm.wake",
  "arguments": {
    "pane_id": "vm:worker-1",
    "scope": "work",
    "input": {"profile": "bare"}
  }
}
```

The pane must belong to the named provider. The optional `scope` follows
the usual session and per-call rules. Only `input` becomes the provider's
`arguments`. The structured response wraps the provider's JSON under
`result`, for example `{"result":{"state":"waking"}}`.

### Delivery and conversation history

`start_new_agent`, `fork_agent`, `message_existing_agent` and the full
endpoint's `ask_or_tell_agent` return a delivery receipt or an MCP task.
Independent starts and forks run concurrently, even while an earlier pane is
still starting. This also applies to `ask_or_tell_agent` with `new_agent=true`.
Check `get_delivery_status` with the `request_id` to track submission. Omit
it to check the latest delivery for a `pane_id` or the latest overall.

Receipts include `request_id`, `resource_uri`, `pane_id` once known, and
`status` (`pending`, `delivered`, `failed` or `cancelled`). A delivery error
includes `error`. Both `finished: true` and MCP task completion refer only to
delivery tracking. The agent may still be working. An identical call within a
minute can return the earlier receipt with `request_reused: true`. A latest
delivery lookup with no matching receipt returns `{"status":"not_found"}`.

Use `get_work_overview` for pane state, progress and recent excerpts.
A newer user message can appear alongside an earlier assistant excerpt.
Use `read_transcript` on either endpoint for chronological conversation history
from a pane, including messages sent by other clients. For example, this call
returns the most recent three assistant messages, oldest first.

```json
{"pane_id":"%42","role":"assistant","limit":3}
```

Omit `role` for both sides or use `"user"` for user messages. The limit
applies after filtering and ranges from 1 to 500 (default 20). Each record
contains `cursor`, `role`, and `text`. Progress messages carry `progress: true`.
The result includes `count`, `records` and `next_before`. For older history,
pass `next_before` as the exclusive `before` cursor until it is null. A bounded
scan can return an empty filtered page with a continuation cursor.

For diagnostic records including tool activity, use `advanced: true` without a
role filter (default limit 50). Add `raw: false` for compact diagnostic records.

`switch_tmux_focus` accepts optional `window_id` (`@` followed
by digits) and `pane_id` (`%` followed by digits); at least one is required and
additional properties are rejected. Its three modes are:

- Window only: activate that window, preserving its selected pane.
- Pane only: activate that pane and its containing window.
- Both: verify the pane belongs to the window, then activate both.

The daemon resolves targets on its configured tmux server and exact session,
checks membership before selecting, and returns the actual `session_id`,
`window_id`, and `pane_id`. Invalid, missing, foreign, or mismatched targets
fail before focus changes. Pane selection in a window linked to another
session is rejected because the selected pane is shared; window-only selection
remains available without changing the other session's focus. The tool does
not attach or switch clients, send input, create sessions, or start agents.
It is available on both endpoints with mutating, non-destructive, idempotent
annotations.

The full `/mcp/slopctl` endpoint adds these controls.

| # | Tool | Purpose |
|---|------|---------|
| 1 | `get_status`, `list_panes` | Inspect daemon state and filtered live panes |
| 2 | `create_pane` | Create an idle pane |
| 3 | `fork_pane`, `kill_pane` | Fork or terminate a managed pane |
| 4 | `send_prompt`, `interrupt_pane` | Submit a prompt or interrupt a pane |
| 5 | `add_tag`, `remove_tag`, `list_tags` | Manage pane tags |
| 6 | `create_backup`, `restore_backup` | Checkpoint or restore lifecycle state |
| 7 | `list_dead_panes`, `revive_pane` | Inspect or resume durable pane deaths |

Every tool declares an output schema and returns `structuredContent`, plus the
same JSON serialized in a text content block as the MCP specification
recommends.
`collect_events` and `wait_for_event` are not
advertised to ordinary models but remain callable with `advanced: true` for
clients that need full event filters and predicates. `list_panes` and
`list_dead_panes` remain compact by default. Tool annotations identify
read-only, destructive, idempotent, and closed-world operations.

`send_prompt` returns the pane IDs that accepted the prompt. Keep the exact
`pane_id`, including its leading `%` for tmux panes. Follow agent activity
through lifecycle events and read messages with `read_transcript`.
Advanced event collection and predicate waits run in the same server process.
Terminal attachment is available locally through the CLI.

A token is required whenever `--bind` is not loopback (`--token`,
`--token-file`, or `SLOPD_MCP_TOKEN`). `--allowed-host` adds `Host` header
values beyond loopback, the bind address, and `--public-url`. A reverse proxy
must list the public hostname or IP clients send.

---

## Android client

The slop Flutter app in [`android-app`](android-app/) manages slopd through the remote
host's ordinary SSH service. It supports direct SSH and SSH carried over
[`iroh-ssh`](https://github.com/futpib/iroh-ssh):

```
Android app -> SSH exec -> slopctl -> slopd.sock -> slopd
            \ Iroh tunnel /  (optional)
```

Install `slopctl` for the SSH user, add a normal key to
`~/.ssh/authorized_keys`, and connect with `user@host` or an Iroh Endpoint ID.
No forced command, scoped key, custom slopd transport, or separate endpoint
allowlist is used. The app can start agents, send prompts and local commands, inspect
transcripts, interrupt work, and kill panes, so its SSH credential should be
treated as granting code execution as that user.

See [android-app/README.md](android-app/README.md) for receiver setup, app
architecture, and build instructions.

The Obtainium badge above adds this repository as an app source. Install the
Android client from a [signed APK release](https://github.com/futpib/slopd/releases)
when one is available.

---

## Workspace layout

| Crate | Description |
|-------|-------------|
| `slopd` | Daemon binary — tmux management, RPC server, event broadcasting |
| `slopctl` | CLI client binary — all user-facing subcommands |
| `libslop` | Shared library — protocol types, config, hook injection, path helpers |
| `libslopctl` | Transport-agnostic client library — JSON-RPC protocol, typed methods, streaming |
| `slopd-acp` | ACP stdio adapter — exposes slopd-managed panes to ACP hosts |
| `slopd-mcp` | Streamable HTTP MCP supervisor for remote slopctl operations |
| `libsloptest` | Test helpers — isolated tmux environments for integration tests |
| `android-app` | Flutter client — ordinary SSH or SSH over Iroh, invoking remote `slopctl` |
