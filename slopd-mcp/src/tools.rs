use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Value, json};

use crate::schema;

/// Only discover_tools and dispatch_tool expose this namespace.
pub(crate) const PROVIDER_PREFIX: &str = "provider.";

pub(crate) fn provider_tool(provider: &str, tool: libslop::provider::ProviderTool) -> Value {
    json!({
        "name": format!("{PROVIDER_PREFIX}{provider}.{}", tool.name),
        "description": tool.description,
        "inputSchema": {
            "type": "object",
            "properties": {
                "pane_id": { "type": "string", "pattern": format!(r"^{provider}:[^\s:]+$") },
                "scope": { "type": "string", "description": "Use the selected scope by default, or * for an unscoped call." },
                "input": tool.input_schema
            },
            "required": ["pane_id"],
            "additionalProperties": false
        },
        "outputSchema": {
            "type": "object",
            "properties": { "result": tool.output_schema },
            "required": ["result"],
            "additionalProperties": false
        },
        "annotations": tool.annotations
    })
}

const SIMPLE_NAMES: &[&str] = &[
    "save_memory",
    "get_memory",
    "search_memories",
    "delete_memory",
    "get_work_overview",
    "start_new_agent",
    "fork_agent",
    "message_existing_agent",
    "interrupt_agent",
    "close_agent",
    "list_closed_agents",
    "recover_agent",
    "get_delivery_status",
    "read_transcript",
    "configure_notifications",
    "switch_tmux_focus",
    "list_scopes",
    "set_scope",
    "rename_scope",
    "delete_scope",
    "add_to_scope",
    "remove_from_scope",
    "discover_tools",
    "dispatch_tool",
];

pub fn simple_names() -> &'static [&'static str] {
    SIMPLE_NAMES
}

pub fn simple() -> Vec<Tool> {
    all()
        .into_iter()
        .filter(|tool| SIMPLE_NAMES.contains(&tool.name.as_ref()))
        .collect()
}

pub fn all() -> Vec<Tool> {
    let tools = vec![
        tool(
            "save_memory",
            "Remember a fact for later: save a preference, decision, or project context under a namespace (default \"default\") and key. Store, record, or update; replaces an existing key's content and tags, and expected_revision guards against overwriting newer entries. Shared store, so never save credentials.",
            memory_input_schema("save_memory"),
        ),
        tool(
            "get_memory",
            "Recall one saved memory by exact namespace and key. Get, fetch, or lookup a single entry; found is false when absent.",
            memory_input_schema("get_memory"),
        ),
        tool(
            "search_memories",
            "Search saved memories by words, or list them. Find or query across namespaces: every query word must match the namespace, key, content, or tags, ignoring case; an empty query lists entries newest first, with optional namespace, tags, and pagination.",
            memory_input_schema("search_memories"),
        ),
        tool(
            "delete_memory",
            "Forget one saved memory: delete, remove, or erase it by exact namespace and key. expected_revision guards against deleting a newer entry; deleted is false when already absent.",
            memory_input_schema("delete_memory"),
        ),
        tool(
            "configure_notifications",
            "Watch prompt delivery by request_id (delivered, failed, cancelled) or agent lifecycle by pane_ids or all_agents (completed, failed, awaiting_input, closed). Agent watches default to completed and failed. Stop a watch with watch_id and enabled=false.",
            json!({
                "type": "object",
                "properties": {
                    "request_id": { "type": "string" },
                    "pane_ids": { "type": "array", "items": pane_id_schema(), "minItems": 1, "maxItems": 100, "uniqueItems": true },
                    "all_agents": { "type": "boolean", "default": false },
                    "events": { "type": "array", "items": { "type": "string", "enum": ["delivered", "cancelled", "completed", "failed", "awaiting_input", "closed"] }, "minItems": 1, "uniqueItems": true },
                    "duration_seconds": { "type": "integer", "minimum": 1, "maximum": 86400, "default": 3600 },
                    "enabled": { "type": "boolean", "default": true },
                    "watch_id": { "type": "string", "description": "The watch to stop, with enabled=false." }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "switch_tmux_focus",
            "Bring a pane or window to the front of slopd's tmux screen: focus, select, show, or switch the view to a window_id or pane_id in its terminal multiplexer. Takes stable IDs, not names or indexes, and changes focus only.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": { "type": "string", "pattern": "^@[0-9]+$", "description": "tmux window ID, for example @12." },
                    "pane_id": tmux_pane_id_schema()
                },
                "anyOf": [{ "required": ["window_id"] }, { "required": ["pane_id"] }],
                "additionalProperties": false
            }),
        ),
        tool(
            "get_status",
            "Show slopd daemon uptime and state.",
            empty_schema(),
        ),
        tool(
            "get_work_overview",
            "Status of every agent right now: a live overview of what each running agent, session, and worker VM is doing, with title, state, progress, and a one-sentence summary, plus changed and recently gone markers. Check agent status here. detail=true (default for one pane_id) adds excerpts and context_before/context_after.",
            overview_schema(),
        ),
        tool(
            "start_new_agent",
            "Start a new coding agent on a task: launch, spawn, or create a brand-new independent agent or worker VM (account \"vm\") with prompt as its first task. Returns immediately with a pending delivery request_id and subscribable resource (slopd://requests/<id>). Independent starts run concurrently. Omit backend, account, model, and effort for defaults.",
            json!({
                "type": "object",
                "properties": {
                    "backend": backend_schema(),
                    "account": { "type": "string" },
                    "model": model_schema(),
                    "effort": effort_schema(),
                    "prompt": { "type": "string", "description": "The new agent's first task." }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "fork_agent",
            "Fork an agent's conversation into a new agent: clone, branch, or duplicate the conversation in pane_id into an independent copy and send it prompt. The source receives nothing; the copy keeps its backend, account, and working directory and returns immediately with a pending delivery request.",
            json!({
                "type": "object",
                "properties": {
                    "pane_id": pane_id_schema(),
                    "prompt": { "type": "string", "description": "The fork's task." }
                },
                "required": ["pane_id", "prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "message_existing_agent",
            "Send prompt to an existing agent: the one in pane_id, or the one contacted most recently when pane_id is omitted (tag, backend, and account narrow that choice). Use it for follow-ups, corrections, and new tasks for an existing agent. interrupt=true stops a busy turn first. Returns right away like start_new_agent. Keeps its starting model and effort.",
            json!({
                "type": "object",
                "properties": {
                    "pane_id": pane_id_schema(),
                    "tag": { "type": "string" },
                    "backend": backend_schema(),
                    "account": { "type": "string" },
                    "prompt": { "type": "string" },
                    "interrupt": { "type": "boolean", "default": false, "description": "Interrupt a busy agent's turn before sending." }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "interrupt_agent",
            "Interrupt an existing agent's current turn without sending a prompt. Select pane_id, or the agent contacted most recently when omitted; tag, backend, and account narrow that choice. Returns the observed state after interruption. Never creates an agent.",
            json!({
                "type": "object",
                "properties": {
                    "pane_id": pane_id_schema(),
                    "tag": { "type": "string" },
                    "backend": backend_schema(),
                    "account": { "type": "string" }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "close_agent",
            "Close a live agent by pane_id, one pane per call: kill, stop, terminate, shut down, or end a running agent session or worker VM.",
            pane_schema(),
        ),
        tool(
            "list_closed_agents",
            "List closed agents that can be reopened: recently stopped, dead, archived, or sleeping agents in the graveyard, newest first, one per conversation, with grave_id, prior pane_id, title, time, and cause. Omits conversations already open again.",
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "maxLength": 200, "description": "Words that must all appear, ignoring case, in the agent's title or working directory." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "default": 10 }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "recover_agent",
            "Reopen a closed agent with its full conversation: recover, revive, resume, restore, or wake a closed, stopped, or sleeping agent pane by grave_id or prior pane_id. Resumes on its own backend, account, and working directory with no prompt; returns already_open=true if live. Waits up to 30 seconds for startup.",
            json!({
                "type": "object",
                "properties": {
                    "grave_id": { "type": "string", "minLength": 1, "description": "From list_closed_agents." },
                    "pane_id": {
                        "type": "string",
                        "pattern": PANE_ID_PATTERN,
                        "description": "The pane_id the agent had (for example %146 or vm:worker-1). tmux reuses pane IDs, so this picks the agent closed there most recently."
                    }
                },
                "anyOf": [{ "required": ["grave_id"] }, { "required": ["pane_id"] }],
                "additionalProperties": false
            }),
        ),
        tool(
            "list_panes",
            "List live panes and state counts without reading their conversations. Filters combine with AND; raw returns full records.",
            filter_schema(),
        ),
        tool(
            "create_pane",
            "Create an idle agent pane without giving it work. ask_or_tell_agent creates an agent and gives it work in one call.",
            spawn_schema(false),
        ),
        tool(
            "fork_pane",
            "Fork a pane into an independent agent session and return the new pane_id.",
            spawn_schema(true),
        ),
        tool(
            "kill_pane",
            "Terminate a managed agent pane.",
            pane_schema(),
        ),
        tool(
            "ask_or_tell_agent",
            "Send prompt to an agent, choosing an existing one or creating one: the lower-level form of start_new_agent and message_existing_agent. new_agent=true always creates one, and model and effort need it. An identical call within a minute returns the original request. Returns right away like start_new_agent.",
            json!({
                "type": "object",
                "properties": {
                    "pane_id": pane_id_schema(),
                    "tag": { "type": "string" },
                    "backend": backend_schema(),
                    "account": { "type": "string" },
                    "model": model_schema(),
                    "effort": effort_schema(),
                    "prompt": { "type": "string" },
                    "interrupt": { "type": "boolean", "default": false },
                    "new_agent":{ "type": "boolean", "default": false, "description": "Create a new agent instead of choosing an existing one." }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "get_delivery_status",
            "Check prompt delivery by request_id, or the latest delivery for pane_id or overall. Use get_work_overview for agent progress and read_transcript for messages.",
            json!({
                "type": "object",
                "properties": {
                    "request_id": { "type": "string" },
                    "pane_id": pane_id_schema()
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "send_prompt",
            "Send a prompt to panes and return the panes that accepted it. Use ask_or_tell_agent for asynchronous delivery.",
            json!({
                "type": "object",
                "properties": {
                    "pane_id": pane_id_schema(),
                    "tag": { "type": "string" },
                    "backend": backend_schema(),
                    "account": { "type": "string" },
                    "prompt": { "type": "string" },
                    "select": { "type": "string", "enum": ["one", "any", "all"], "default": "one" },
                    "interrupt": { "type": "boolean", "default": false },
                    "timeout": { "type": "integer", "minimum": 1, "maximum": 300, "default": 60 }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "interrupt_pane",
            "Send Ctrl+C, Ctrl+D, and Escape to interrupt a pane.",
            pane_schema(),
        ),
        tool(
            "read_transcript",
            "Read recent conversation messages in chronological order. Filter by role to get just assistant or user messages. Pass next_before as before for older history. Use advanced=true for diagnostic records.",
            transcript_schema(),
        ),
        tool("add_tag", "Add a tag to a pane.", tag_schema()),
        tool("remove_tag", "Remove a tag from a pane.", tag_schema()),
        tool("list_tags", "List all tags on a pane.", pane_schema()),
        tool(
            "create_backup",
            "Write a lifecycle-journal checkpoint now.",
            empty_schema(),
        ),
        tool(
            "restore_backup",
            "Restore missing panes from the pending or latest checkpoint.",
            empty_schema(),
        ),
        tool(
            "list_dead_panes",
            "List durable pane-death records, newest first. Returns compact records unless raw is true.",
            json!({
                "type": "object",
                "properties": {
                    "boot": { "type": "integer" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 500, "default": 50 },
                    "raw": { "type": "boolean", "default": false }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "revive_pane",
            "Resume a pane retained in the lifecycle graveyard.",
            json!({
                "type": "object",
                "properties": {
                    "target": { "type": "string" },
                    "boot": { "type": "integer" },
                    "env": string_array("Extra KEY=VALUE environment entries."),
                    "env_files": string_array("Server-local dotenv files, loaded in order.")
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "list_scopes",
            "List all active agent scopes (derived from pane tags) with their matching live agents, counts, state counts, and event resource URI, plus your current active scope and any unscoped agents.",
            empty_schema(),
        ),
        tool(
            "set_scope",
            "Focus this caller on one named agent scope, or unscope to see all agents (default). Omit scope or pass null or \"*\" to unscope. Stateful MCP sessions keep the active scope; stateless callers pass scope on subsequent calls.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": ["string", "null"],
                        "description": "Scope name to activate, or null / \"*\" / omitted to unscope and see every agent."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "rename_scope",
            "Rename an agent scope by migrating its tag on live panes to the new name and updating active sessions.",
            json!({
                "type": "object",
                "properties": {
                    "name": scope_name_schema(),
                    "new_name": scope_name_schema()
                },
                "required": ["name", "new_name"],
                "additionalProperties": false
            }),
        ),
        tool(
            "delete_scope",
            "Delete an agent scope by stripping its tag from live panes without stopping or closing any agents.",
            json!({
                "type": "object",
                "properties": {
                    "name": scope_name_schema()
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        ),
        tool(
            "add_to_scope",
            "Add one or more live agents (by pane_id or pane_ids) to a scope by tagging them. Creates the scope if none carried it yet; agents can belong to multiple scopes.",
            json!({
                "type": "object",
                "properties": {
                    "scope": scope_name_schema(),
                    "pane_id": pane_id_schema(),
                    "pane_ids": { "type": "array", "items": pane_id_schema(), "minItems": 1, "maxItems": 100 }
                },
                "required": ["scope"],
                "anyOf": [
                    { "required": ["pane_id"] },
                    { "required": ["pane_ids"] }
                ],
                "additionalProperties": false
            }),
        ),
        tool(
            "remove_from_scope",
            "Remove one or more live agents (by pane_id or pane_ids) from a scope by stripping its tag.",
            json!({
                "type": "object",
                "properties": {
                    "scope": scope_name_schema(),
                    "pane_id": pane_id_schema(),
                    "pane_ids": { "type": "array", "items": pane_id_schema(), "minItems": 1, "maxItems": 100 }
                },
                "required": ["scope"],
                "anyOf": [
                    { "required": ["pane_id"] },
                    { "required": ["pane_ids"] }
                ],
                "additionalProperties": false
            }),
        ),
        tool(
            "discover_tools",
            "List current tools and full schemas, including tools added after this chat started. Use when a tool or parameter seems missing. Provider pane tools appear only here as provider.<provider>.<tool>. Call them with dispatch_tool.",
            empty_schema(),
        ),
        tool(
            "dispatch_tool",
            "Call a tool by exact name from discover_tools with a JSON arguments object, even if your tool list is out of date. Provider tools require pane_id and accept optional scope and input. Only input goes to the provider as arguments. Its response is under result. Cannot call discover_tools or dispatch_tool.",
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Exact tool name from discover_tools." },
                    "arguments": { "type": "object", "additionalProperties": true, "description": "The tool's arguments as a JSON object; {} for none." }
                },
                "required": ["name", "arguments"],
                "additionalProperties": false
            }),
        ),
    ];
    assert!(
        tools
            .iter()
            .all(|tool| !tool.name.starts_with(PROVIDER_PREFIX)),
        "the provider. namespace is reserved for dispatch_tool"
    );
    tools
}

fn tool(name: &'static str, description: &'static str, mut input_schema: Value) -> Tool {
    if matches!(
        name,
        "start_new_agent"
            | "fork_agent"
            | "message_existing_agent"
            | "interrupt_agent"
            | "close_agent"
            | "recover_agent"
            | "ask_or_tell_agent"
            | "create_pane"
            | "fork_pane"
            | "send_prompt"
            | "interrupt_pane"
            | "kill_pane"
            | "revive_pane"
    ) {
        input_schema["properties"]["provider_options"] = json!({
            "description": "Optional provider-defined JSON passed unchanged as options for this operation. The provider validates or ignores it; local panes ignore it. On start/fork tools it applies to creation only, not the initial prompt. ask_or_tell_agent applies it to start if creating, otherwise send."
        });
    }
    if matches!(
        name,
        "start_new_agent"
            | "fork_agent"
            | "recover_agent"
            | "ask_or_tell_agent"
            | "create_pane"
            | "fork_pane"
            | "revive_pane"
    ) {
        input_schema["properties"]["tags"] = json!({
            "type": "array", "items": {"type": "string", "pattern": "^[A-Za-z0-9_-]+$"},
            "description": "Tags to add to the resulting pane, retaining existing tags. For ask_or_tell_agent, requires new_agent=true."
        });
        if name != "ask_or_tell_agent" {
            input_schema["properties"]["tag"] = json!({
                "type": "string", "pattern": "^[A-Za-z0-9_-]+$",
                "description": "A single tag to add; combines with tags when both are supplied."
            });
        }
    }
    if matches!(
        name,
        "get_work_overview"
            | "list_closed_agents"
            | "start_new_agent"
            | "fork_agent"
            | "message_existing_agent"
            | "interrupt_agent"
            | "close_agent"
            | "configure_notifications"
            | "get_delivery_status"
            | "read_transcript"
            | "recover_agent"
            | "switch_tmux_focus"
            | "add_tag"
            | "remove_tag"
            | "list_tags"
            | "list_dead_panes"
            | "list_panes"
            | "ask_or_tell_agent"
            | "send_prompt"
            | "interrupt_pane"
            | "kill_pane"
            | "fork_pane"
            | "create_pane"
            | "revive_pane"
    ) {
        input_schema["properties"]["scope"] = json!({
            "type": "string",
            "description": "Optional agent scope name to filter or target; pass \"*\" for an explicit unscoped call."
        });
    }
    let (title, read_only, destructive, idempotent) = metadata(name);
    Tool::new(name, description, schema(input_schema))
        .with_title(title)
        .with_raw_output_schema(schema(output_schema(name)))
        .with_annotations(
            ToolAnnotations::with_title(title)
                .read_only(read_only)
                .destructive(destructive)
                .idempotent(idempotent)
                .open_world(false),
        )
}

fn metadata(name: &str) -> (&'static str, bool, bool, bool) {
    match name {
        "save_memory" => ("Save or update memory", false, true, true),
        "get_memory" => ("Recall a memory", true, false, true),
        "search_memories" => ("Search memories", true, false, true),
        "delete_memory" => ("Delete a memory", false, true, true),
        "switch_tmux_focus" => ("Switch tmux focus", false, false, true),
        "get_status" => ("Get daemon status", true, false, true),
        "get_work_overview" => ("Get work overview", true, false, true),
        "start_new_agent" => ("Start new agent", false, false, false),
        "fork_agent" => ("Fork agent", false, false, false),
        "message_existing_agent" => ("Message existing agent", false, false, false),
        "interrupt_agent" => ("Interrupt agent", false, true, false),
        "close_agent" => ("Close agent", false, true, true),
        "list_closed_agents" => ("List closed agents", true, false, true),
        "recover_agent" => ("Recover closed agent", false, false, true),
        "list_panes" => ("List live panes", true, false, true),
        "create_pane" => ("Create pane", false, false, false),
        "fork_pane" => ("Fork pane", false, false, false),
        "kill_pane" => ("Kill pane", false, true, true),
        "ask_or_tell_agent" => ("Ask or tell agent", false, false, false),
        "get_delivery_status" => ("Get delivery status", true, false, true),
        "configure_notifications" => ("Configure agent notifications", false, false, false),
        "send_prompt" => ("Send prompt", false, false, false),
        "interrupt_pane" => ("Interrupt pane", false, true, false),
        "collect_events" => ("Collect events", true, false, true),
        "wait_for_event" => ("Wait for event", true, false, true),
        "read_transcript" => ("Read transcript", true, false, true),
        "add_tag" => ("Add tag", false, false, true),
        "remove_tag" => ("Remove tag", false, true, true),
        "list_tags" => ("List tags", true, false, true),
        "create_backup" => ("Create backup", false, false, false),
        "restore_backup" => ("Restore backup", false, false, true),
        "list_dead_panes" => ("List dead panes", true, false, true),
        "revive_pane" => ("Revive pane", false, false, false),
        "list_scopes" => ("List agent scopes", true, false, true),
        "set_scope" => ("Set active agent scope", false, false, true),
        "rename_scope" => ("Rename agent scope", false, false, true),
        "delete_scope" => ("Delete agent scope", false, true, false),
        "add_to_scope" => ("Add agents to scope", false, false, true),
        "remove_from_scope" => ("Remove agents from scope", false, true, true),
        "discover_tools" => ("Discover current tools", true, false, true),
        "dispatch_tool" => ("Call a tool by name", false, true, false),
        _ => unreachable!("missing MCP tool metadata for {name}"),
    }
}

fn output_schema(name: &str) -> Value {
    let properties = match name {
        "save_memory" => {
            json!({"created": {"type":"boolean"}, "changed": {"type":"boolean"}, "memory": memory_entry_schema()})
        }
        "get_memory" => {
            json!({"found": {"type":"boolean"}, "memory": {"anyOf":[memory_entry_schema(), {"type":"null"}]}})
        }
        "search_memories" => {
            json!({"memories": {"type":"array", "items": memory_entry_schema()}, "total": {"type":"integer"}, "next_offset": {"type":["integer","null"]}})
        }
        "delete_memory" => json!({"deleted": {"type":"boolean"}}),
        "switch_tmux_focus" => json!({
            "session_id": { "type": "string", "pattern": "^\\$[0-9]+$" },
            "window_id": { "type": "string", "pattern": "^@[0-9]+$" },
            "pane_id": tmux_pane_id_schema()
        }),
        "configure_notifications" => json!({
            "watch_id": { "type": "string" },
            "resource_uri": { "type": "string" },
            "active": { "type": "boolean" },
            "configuration": { "type": "object" },
            "expires_at_unix_ms": { "type": "integer" },
            "sequence": { "type": "integer" },
            "events": { "type": "array", "items": { "type": "object" } },
            "closed_reason": { "type": "string" }
        }),
        "get_status" => json!({
            "uptime_secs": { "type": "integer" },
            "subscriber_count": { "type": "integer" },
            "config_generation": { "type": "integer" },
            "pending_restore": { "type": ["integer", "null"] }
        }),
        "get_work_overview" => json!({
            "count": { "type": "integer" },
            "state_counts": {
                "type": "object",
                "properties": {
                    "busy": { "type": "integer" },
                    "ready": { "type": "integer" },
                    "awaiting_input": { "type": "integer" },
                    "booting_up": { "type": "integer" }
                },
                "required": ["busy", "ready", "awaiting_input", "booting_up"],
                "additionalProperties": false
            },
            "panes": { "type": "array", "items": overview_pane_schema() },
            "first_overview": { "type": "boolean", "description": "This client had no earlier overview to compare with, so nothing is marked changed." },
            "closed_since_last": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": { "pane_id": pane_id_schema(), "title": { "type": ["string", "null"] } },
                    "required": ["pane_id", "title"],
                    "additionalProperties": false
                }
            }
        }),
        "list_panes" => json!({
            "count": { "type": "integer" },
            "state_counts": {
                "type": "object",
                "properties": {
                    "busy": { "type": "integer" },
                    "ready": { "type": "integer" },
                    "awaiting_input": { "type": "integer" },
                    "booting_up": { "type": "integer" }
                },
                "required": ["busy", "ready", "awaiting_input", "booting_up"],
                "additionalProperties": false
            },
            "panes": { "type": "array", "items": compact_pane_schema() }
        }),
        "create_pane" => json!({
            "pane_id": pane_id_schema(),
            "ready": { "type": "boolean" }
        }),
        "fork_pane" => json!({
            "pane_id": pane_id_schema(),
            "session_id": { "type": "string" },
            "ready": { "type": "boolean" }
        }),
        "kill_pane" | "interrupt_pane" => json!({ "pane_id": pane_id_schema() }),
        "interrupt_agent" => json!({
            "pane_id": pane_id_schema(),
            "state": { "type": "string", "enum": ["busy", "ready", "awaiting_input", "booting_up"] },
            "detailed_state": { "type": "string" },
            "ready": { "type": "boolean", "description": "The agent was observed ready after interruption." }
        }),
        "close_agent" => json!({
            "pane_id": pane_id_schema(),
            "closed": { "type": "boolean" }
        }),
        "list_closed_agents" => json!({
            "count": { "type": "integer" },
            "agents": { "type": "array", "items": closed_agent_schema(), "description": "Recoverable agents, newest closed first, one per conversation." },
            "more": { "type": "boolean", "description": "More recoverable agents exist beyond limit." }
        }),
        "recover_agent" => json!({
            "provider_attributes": provider_attributes_schema(),
            "pane_id": { "type": "string", "pattern": PANE_ID_PATTERN, "description": "The live pane now holding the agent." },
            "recovered_from_pane_id": { "type": "string", "pattern": PANE_ID_PATTERN, "description": "The pane_id the agent had before it closed." },
            "grave_id": { "type": "string" },
            "title": { "type": ["string", "null"] },
            "backend": backend_schema(),
            "account": { "type": "string" },
            "working_dir": { "type": ["string", "null"] },
            "already_open": { "type": "boolean", "description": "The conversation was already open in pane_id, so nothing new was opened." },
            "ready": { "type": "boolean", "description": "The agent finished starting and can take a prompt." },
            "state": { "type": "string", "enum": ["busy", "ready", "awaiting_input", "booting_up"] }
        }),
        "start_new_agent" | "fork_agent" | "message_existing_agent" | "ask_or_tell_agent" => {
            let mut properties = mailbox_result_properties();
            properties["request_reused"] = json!({ "type": "boolean", "description": "Present and true when an identical call within the last minute returned that earlier request instead of sending the prompt again." });
            properties
        }
        "get_delivery_status" => {
            let mut properties = mailbox_result_properties();
            properties["status"]["enum"] =
                json!(["pending", "delivered", "failed", "cancelled", "not_found"]);
            properties
        }
        "send_prompt" => json!({
            "pane_ids": { "type": "array", "items": pane_id_schema() }
        }),
        "collect_events" => json!({
            "records": { "type": "array", "items": { "type": "object" } },
            "timed_out": { "type": "boolean" }
        }),
        "wait_for_event" => json!({
            "record": { "type": "object" },
            "snapshot": { "type": "boolean" }
        }),
        "read_transcript" => json!({
            "count": { "type": "integer" },
            "records": { "type": "array", "items": { "type": "object" } },
            "next_before": { "type": ["integer", "null"], "description": "Exclusive cursor for the next older page, or null at the beginning." }
        }),
        "add_tag" | "remove_tag" => json!({
            "pane_id": pane_id_schema(),
            "tag": { "type": "string" }
        }),
        "list_tags" => json!({
            "pane_id": pane_id_schema(),
            "tags": { "type": "array", "items": { "type": "string" } }
        }),
        "create_backup" => json!({ "count": { "type": "integer" } }),
        "restore_backup" => json!({ "restored": { "type": "integer" } }),
        "list_dead_panes" => json!({
            "count": { "type": "integer" },
            "entries": { "type": "array", "items": { "type": "object" } }
        }),
        "revive_pane" => json!({
            "pane_id": pane_id_schema(),
            "grave_id": { "type": "string" }
        }),
        "list_scopes" => json!({
            "current_scope": { "type": ["string", "null"] },
            "stateless_client": { "type": "boolean" },
            "count": { "type": "integer" },
            "scopes": { "type": "array", "items": scope_summary_schema() },
            "unscoped_count": { "type": "integer" },
            "unscoped_agents": { "type": "array", "items": scope_agent_schema() }
        }),
        "set_scope" => json!({
            "scope": { "type": ["string", "null"] },
            "scoped": { "type": "boolean" },
            "persisted_in_session": { "type": "boolean" },
            "stateless_client": { "type": "boolean" },
            "mode": { "type": "string", "enum": ["session", "explicit_arg"] },
            "instruction": { "type": "string" },
            "events_resource_uri": { "type": ["string", "null"] },
            "live_count": { "type": "integer" },
            "agents": { "type": "array", "items": scope_agent_schema() }
        }),
        "rename_scope" | "add_to_scope" | "remove_from_scope" => json!({
            "scope": scope_summary_schema(),
            "renamed": { "type": "boolean" },
            "failures": { "type": "array", "items": { "type": "object" } },
            "tagged_panes": { "type": "array", "items": pane_id_schema() },
            "untagged_panes": { "type": "array", "items": pane_id_schema() }
        }),
        "delete_scope" => json!({
            "name": { "type": "string" },
            "deleted": { "type": "boolean" },
            "failures": { "type": "array", "items": { "type": "object" } },
            "untagged_panes": { "type": "array", "items": pane_id_schema() }
        }),
        "discover_tools" => json!({
            "tools": { "type": "array", "items": { "type": "object" }, "description": "This endpoint's tools/list definitions followed by tools advertised by connected providers." },
            "dispatch_excluded": { "type": "array", "items": { "type": "string" }, "description": "Tools callable directly but not through dispatch_tool." }
        }),
        // The selected tool's own result, whatever its shape.
        "dispatch_tool" => json!({}),
        _ => unreachable!("missing MCP output schema for {name}"),
    };
    json!({ "type": "object", "properties": properties, "additionalProperties": true })
}

fn memory_input_schema(name: &str) -> Value {
    let mut properties = json!({
        "namespace": {"type":"string", "minLength":1, "maxLength":100, "description":"Defaults to \"default\" for get, save, and delete; search covers every namespace."}
    });
    let required = match name {
        "search_memories" => {
            properties["query"] = json!({"type":"string", "maxLength":512, "default":""});
            properties["limit"] =
                json!({"type":"integer", "minimum":1, "maximum":100, "default":20});
            properties["offset"] = json!({"type":"integer", "minimum":0, "default":0});
            vec![]
        }
        _ => {
            properties["key"] = json!({"type":"string", "minLength":1, "maxLength":200, "description":"Case-sensitive key within the namespace."});
            if name != "get_memory" {
                properties["expected_revision"] = json!({"type":"integer", "minimum":0, "description":"The revision the entry must have; 0 means it must not exist."});
            }
            if name == "save_memory" {
                properties["content"] = json!({"type":"string", "minLength":1, "maxLength":16384, "description":"At most 16384 UTF-8 bytes."});
                vec!["key", "content"]
            } else {
                vec!["key"]
            }
        }
    };
    if matches!(name, "save_memory" | "search_memories") {
        properties["tags"] = json!({"type":"array", "maxItems":20, "items":{"type":"string","minLength":1,"maxLength":64}, "default":[]});
    }
    json!({"type":"object", "properties":properties, "required":required, "additionalProperties":false})
}

fn memory_entry_schema() -> Value {
    json!({
        "type":"object",
        "properties": {
            "namespace":{"type":"string"}, "key":{"type":"string"}, "content":{"type":"string"},
            "tags":{"type":"array", "items":{"type":"string"}}, "revision":{"type":"integer"},
            "created_at_unix_ms":{"type":"integer"}, "updated_at_unix_ms":{"type":"integer"}
        },
        "required":["namespace","key","content","tags","revision","created_at_unix_ms","updated_at_unix_ms"],
        "additionalProperties":false
    })
}

/// Delivery receipt, including the pane once allocated and any delivery error.
fn mailbox_result_properties() -> Value {
    json!({
        "request_id": { "type": "string" },
        "resource_uri": { "type": "string", "description": "Subscribable MCP resource URI for this request (slopd://requests/<request_id>)." },
        "pane_id": pane_id_schema(),
        "status": { "type": "string", "enum": ["pending", "delivered", "failed", "cancelled"] },
        "finished": { "type": "boolean", "description": "True when delivery tracking has ended. Agent execution is independent." },
        "error": { "type": "string" }
    })
}

fn provider_attributes_schema() -> Value {
    json!({ "description": "Opaque provider-supplied session attributes. Any JSON value; absent when the provider supplies none." })
}

fn compact_pane_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "provider_attributes": provider_attributes_schema(),
            "pane_id": pane_id_schema(),
            "backend": backend_schema(),
            "account": { "type": "string" },
            "state": {
                "type": "string",
                "enum": ["busy", "ready", "awaiting_input", "booting_up"],
                "description": "busy: working; ready: idle; awaiting_input: blocked on the user; booting_up: starting."
            },
            "detailed_state": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } },
            "title": { "type": ["string", "null"], "description": "A label; backend is the agent type." },
            "working_dir": { "type": "string" },
            "parent_pane_id": { "anyOf": [pane_id_schema(), { "type": "null" }] }
        },
        "required": ["pane_id", "backend", "account", "state", "detailed_state", "tags", "title", "working_dir", "parent_pane_id"],
        "additionalProperties": true
    })
}

pub(crate) fn closed_agent_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "provider_attributes": provider_attributes_schema(),
            "grave_id": { "type": "string", "description": "Reopens the agent with recover_agent." },
            "pane_id": { "type": "string", "pattern": PANE_ID_PATTERN, "description": "The pane_id the agent had; that pane is gone." },
            "title": { "type": ["string", "null"] },
            "backend": backend_schema(),
            "account": { "type": "string" },
            "working_dir": { "type": ["string", "null"] },
            "closed_at_unix_ms": { "type": "integer" },
            "closed_ago": { "type": "string", "description": "For example 5 minutes ago." },
            "cause": { "type": "string", "description": "deliberate_kill: closed through slopd, for example by close_agent; self_exit: the agent exited by itself; vanished: its pane disappeared; server_gone: the tmux server stopped." }
        },
        "required": ["grave_id", "pane_id", "title", "backend", "account", "working_dir", "closed_at_unix_ms", "closed_ago", "cause"],
        "additionalProperties": false
    })
}

pub(crate) fn overview_pane_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "provider_attributes": provider_attributes_schema(),
            "pane_id": pane_id_schema(),
            "backend": backend_schema(),
            "account": { "type": "string" },
            "state": { "type": "string", "enum": ["busy", "ready", "awaiting_input", "booting_up"] },
            "detailed_state": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } },
            "title": { "type": ["string", "null"], "description": "The current task; backend is the agent type." },
            "pane_title": { "type": ["string", "null"], "description": "The agent's own title, from its first task." },
            "summary": { "type": ["string", "null"], "description": "One sentence: what the agent is doing, or what its latest reply says." },
            "changed": { "type": "array", "items": { "type": "string", "enum": ["new_agent", "new_task", "new_reply", "finished", "failed", "state_changed"] }, "description": "What changed since this client's previous overview; absent when nothing did." },
            "working_dir": { "type": ["string", "null"] },
            "last_request_excerpt": { "type": ["string", "null"], "description": "The latest user prompt." },
            "task_context_excerpt": { "type": ["string", "null"], "description": "The agent message just before the latest prompt, which short references in it may point to." },
            "current_activity_excerpt": { "type": ["string", "null"], "description": "The most recent assistant activity when it is a progress update." },
            "latest_tool_name": { "type": ["string", "null"], "description": "The latest tool in the recorded history." },
            "latest_reply_excerpt": { "type": ["string", "null"], "description": "The latest assistant message excluding progress updates. It may predate the latest user message." },
            "latest_reply_truncated": { "type": "boolean", "description": "Use read_transcript for the full message." },
            "turn_failure": { "type": ["object", "null"], "description": "Latest recorded failure, including retry information, until another assistant message or turn completion appears." },
            "context_before": { "type": "array", "items": overview_context_schema(), "description": "Messages just before the latest prompt, oldest first." },
            "context_after": { "type": "array", "items": overview_context_schema(), "description": "The newest agent messages after the latest prompt, oldest first." },
            "more_before": { "type": "boolean", "description": "Earlier messages exist beyond context_before." },
            "more_after": { "type": "boolean", "description": "More messages exist beyond context_after." },
            "transcript_error": { "type": ["string", "null"] }
        },
        "required": ["pane_id", "title", "state", "summary"],
        "additionalProperties": false
    })
}

fn overview_context_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "role": { "type": "string", "enum": ["user", "assistant"] },
            "kind": { "type": "string", "enum": ["request", "progress", "reply"] },
            "text": { "type": "string" }
        },
        "required": ["role", "kind", "text"],
        "additionalProperties": false
    })
}

fn transcript_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pane_id": pane_id_schema(),
            "limit": { "type": "integer", "minimum": 1, "maximum": 500, "description": "Number of matching messages. Defaults to 20, or 50 in advanced mode." },
            "role": { "type": "string", "enum": ["assistant", "user"], "description": "Filter conversation messages before applying the limit." },
            "before": { "type": "integer", "minimum": 0, "description": "Only include records strictly before this cursor." },
            "advanced": { "type": "boolean", "default": false, "description": "Return diagnostic records. Incompatible with role." },
            "raw": { "type": "boolean", "description": "With advanced=true, use false for compact records. Defaults to true." }
        },
        "required": ["pane_id"],
        "additionalProperties": false
    })
}

fn scope_name_schema() -> Value {
    json!({
        "type": "string",
        "pattern": "^[A-Za-z0-9][A-Za-z0-9_-]*$",
        "description": "Scope name slug, for example \"work\" or \"pets\". Names are lowercased; new membership tags must fit max-tag-length including the scope- prefix."
    })
}

fn scope_agent_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pane_id": pane_id_schema(),
            "title": { "type": ["string", "null"] },
            "state": { "type": "string", "enum": ["busy", "ready", "awaiting_input", "booting_up"] },
            "backend": backend_schema(),
            "account": { "type": "string" },
            "tags": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["pane_id", "title", "state", "backend", "account", "tags"],
        "additionalProperties": false
    })
}

fn scope_summary_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "name": { "type": "string" },
            "events_resource_uri": { "type": "string" },
            "live_count": { "type": "integer" },
            "state_counts": {
                "type": "object",
                "properties": {
                    "busy": { "type": "integer" },
                    "ready": { "type": "integer" },
                    "awaiting_input": { "type": "integer" },
                    "booting_up": { "type": "integer" }
                },
                "required": ["busy", "ready", "awaiting_input", "booting_up"],
                "additionalProperties": false
            },
            "agents": { "type": "array", "items": scope_agent_schema() }
        },
        "required": ["name", "events_resource_uri", "live_count", "state_counts", "agents"],
        "additionalProperties": true
    })
}

fn empty_schema() -> Value {
    json!({ "type": "object", "properties": {}, "additionalProperties": false })
}

fn pane_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "pane_id": pane_id_schema() },
        "required": ["pane_id"],
        "additionalProperties": false
    })
}

const PANE_ID_PATTERN: &str = "^(%[0-9]+|[a-z0-9][a-z0-9_-]*:[^\\s:]+)$";

fn tmux_pane_id_schema() -> Value {
    json!({
        "type": "string",
        "pattern": "^%[0-9]+$",
        "description": "tmux pane ID with its leading %, for example %146."
    })
}

fn pane_id_schema() -> Value {
    json!({
        "type": "string",
        "pattern": PANE_ID_PATTERN,
        "description": "Pane ID: a tmux ID such as %146 or a provider ID such as vm:worker-1."
    })
}

fn tag_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pane_id": pane_id_schema(),
            "tag": { "type": "string" }
        },
        "required": ["pane_id", "tag"],
        "additionalProperties": false
    })
}

fn backend_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["claude", "opencode", "codex", "grok", "agy"],
        "description": "Agent type; omit for slopd's configured default."
    })
}

fn model_schema() -> Value {
    json!({
        "type": "string",
        "description": "The new agent's model (--model); omit for the account default. Claude takes an alias such as sonnet, opus, or fable, or a full model ID; Codex a model slug; OpenCode provider/model; Grok a Grok model ID; agy an Antigravity model name."
    })
}

fn effort_schema() -> Value {
    json!({
        "type": "string",
        "enum": ["none", "minimal", "low", "medium", "high", "xhigh", "max"],
        "description": "The new agent's reasoning effort; omit for the account default. Claude and agy accept low to max, Codex none to max; OpenCode and Grok have none."
    })
}

fn filter_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "tag": { "type": "string" },
            "backend": backend_schema(),
            "account": { "type": "string" },
            "raw": { "type": "boolean", "default": false }
        },
        "additionalProperties": false
    })
}

fn overview_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "pane_id": pane_id_schema(),
            "tag": { "type": "string" },
            "backend": backend_schema(),
            "account": { "type": "string" },
            "context_before": { "type": "integer", "minimum": 0, "maximum": 100, "default": 0, "description": "Messages to include from just before the latest prompt." },
            "context_after": { "type": "integer", "minimum": 0, "maximum": 100, "default": 0, "description": "Newest agent messages to include from after the latest prompt." },
            "detail": { "type": "boolean", "description": "Include the latest user and assistant excerpts independently. Defaults to true with pane_id, context_before, or context_after, otherwise false." }
        },
        "additionalProperties": false
    })
}

fn string_array(description: &'static str) -> Value {
    json!({ "type": "array", "items": { "type": "string" }, "description": description })
}

fn spawn_schema(fork: bool) -> Value {
    let mut schema = json!({
        "type": "object",
        "properties": {
            "start_directory": { "type": "string", "description": "Absolute, ~, or environment-expanded server path." },
            "env": string_array("Extra KEY=VALUE environment entries."),
            "env_files": string_array("Server-local dotenv files, loaded in order."),
            "extra_args": string_array("Extra arguments passed to the agent executable."),
            "no_wait": { "type": "boolean", "default": false },
            "ready_timeout": { "type": "integer", "minimum": 1, "maximum": 300, "default": 30 }
        },
        "additionalProperties": false
    });
    let properties = schema["properties"].as_object_mut().unwrap();
    if fork {
        properties.insert("pane_id".into(), pane_id_schema());
        schema["required"] = json!(["pane_id"]);
    } else {
        properties.insert("parent_pane_id".into(), pane_id_schema());
        properties.insert("account".into(), json!({ "type": "string" }));
        properties.insert("backend".into(), backend_schema());
    }
    schema
}
