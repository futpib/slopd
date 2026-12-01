use rmcp::model::{Tool, ToolAnnotations};
use serde_json::{Value, json};

use crate::schema;

const SIMPLE_NAMES: &[&str] = &[
    "save_memory",
    "get_memory",
    "search_memories",
    "delete_memory",
    "get_work_overview",
    "start_new_agent",
    "fork_agent",
    "message_existing_agent",
    "close_agent",
    "list_closed_agents",
    "recover_agent",
    "get_agent_result",
    "read_agent_reply",
    "configure_notifications",
    "switch_tmux_focus",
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
            "Save a fact, preference, or project context the user asked to remember, under a namespace (default \"default\") and key. Saving an existing key replaces its content and tags; an identical save changes nothing. expected_revision guards against overwriting a newer entry. Every client of this server shares one store, so don't store credentials.",
            memory_input_schema("save_memory"),
        ),
        tool(
            "get_memory",
            "Get one memory by exact namespace and key; found is false when there is none.",
            memory_input_schema("get_memory"),
        ),
        tool(
            "search_memories",
            "Search memories: every word of query must appear, ignoring case, in the namespace, key, content, or tags. An empty query lists entries, newest revision first. namespace and tags narrow the results; follow next_offset for more.",
            memory_input_schema("search_memories"),
        ),
        tool(
            "delete_memory",
            "Delete one memory by exact namespace and key. expected_revision guards against deleting a newer entry; deleted is false when it was already gone.",
            memory_input_schema("delete_memory"),
        ),
        tool(
            "configure_notifications",
            "Watch agents for finished turns (completed), terminal failures (failed), or pane exits (closed): one request_id, a list of pane_ids, or all_agents. Defaults to completed and failed for one hour. Returns a watch resource that an MCP host must subscribe to; a watch never starts a model turn by itself. Stop a watch with its watch_id and enabled=false; to change one, stop it and create another.",
            json!({
                "type": "object",
                "properties": {
                    "request_id": { "type": "string" },
                    "pane_ids": { "type": "array", "items": pane_id_schema(), "minItems": 1, "maxItems": 100, "uniqueItems": true },
                    "all_agents": { "type": "boolean", "default": false },
                    "events": { "type": "array", "items": { "type": "string", "enum": ["completed", "failed", "closed"] }, "minItems": 1, "uniqueItems": true, "default": ["completed", "failed"] },
                    "duration_seconds": { "type": "integer", "minimum": 1, "maximum": 86400, "default": 3600 },
                    "enabled": { "type": "boolean", "default": true },
                    "watch_id": { "type": "string", "description": "The watch to stop, with enabled=false." }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "switch_tmux_focus",
            "Focus a window (window_id), a pane and its window (pane_id), or a pane after checking it is in the given window (both), within slopd's tmux session. Takes stable IDs, not names or indexes, and changes nothing but focus.",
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
            "Show the live agents, one line each: title (current task), state, and a one-sentence summary. changed marks what is new since this client's last overview; closed_since_last lists agents gone. detail=true (the default for one pane_id) adds request and reply excerpts, with surrounding messages via context_before and context_after. Use it to find which agent the user means.",
            overview_schema(),
        ),
        tool(
            "start_new_agent",
            "Start a new, independent agent with prompt as its first task. Waits wait_seconds, then returns the request: completed with the reply, failed with the error, or pending while the agent keeps working, which get_agent_result follows up on. While another request is pending, a new agent needs parallel=true. Omit backend, account, model, and effort for the defaults.",
            json!({
                "type": "object",
                "properties": {
                    "backend": backend_schema(),
                    "account": { "type": "string" },
                    "model": model_schema(),
                    "effort": effort_schema(),
                    "prompt": { "type": "string", "description": "The new agent's first task." },
                    "parallel":{ "type": "boolean", "default": false, "description": "Start alongside a pending request instead of being rejected." },
                    "wait_seconds": { "type": "integer", "minimum": 0, "maximum": 300, "default": 3, "description": "Seconds to wait for the reply before returning a pending request." }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "fork_agent",
            "Start a new agent from a copy of the conversation of the agent in pane_id and send it prompt. The source agent receives nothing. The fork runs the source's backend and account in its working directory. Returns the request like start_new_agent; its pane_id is the fork.",
            json!({
                "type": "object",
                "properties": {
                    "pane_id": pane_id_schema(),
                    "prompt": { "type": "string", "description": "The fork's task." },
                    "wait_seconds": { "type": "integer", "minimum": 0, "maximum": 300, "default": 3, "description": "Seconds to wait for the reply before returning a pending request." }
                },
                "required": ["pane_id", "prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "message_existing_agent",
            "Send prompt to an existing agent: the one in pane_id, or the one contacted most recently when pane_id is omitted (tag, backend, and account narrow that choice). Use it for follow-ups, corrections, and new tasks for an agent that already exists. interrupt=true stops a busy agent's turn first. Returns the request like start_new_agent. An agent keeps the model and effort it started with.",
            json!({
                "type": "object",
                "properties": {
                    "pane_id": pane_id_schema(),
                    "tag": { "type": "string" },
                    "backend": backend_schema(),
                    "account": { "type": "string" },
                    "prompt": { "type": "string" },
                    "wait_seconds": { "type": "integer", "minimum": 0, "maximum": 300, "default": 3, "description": "Seconds to wait for the reply before returning a pending request." },
                    "interrupt": { "type": "boolean", "default": false, "description": "Interrupt a busy agent's turn before sending." }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "close_agent",
            "Close the live agent in pane_id, one pane per call.",
            pane_schema(),
        ),
        tool(
            "list_closed_agents",
            "List closed agents that can be reopened, newest first, one per conversation, with grave_id, the pane_id it had, title, and when and how it closed. Agents whose conversation is open again are left out.",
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
            "Reopen a closed agent with its whole conversation in a new pane, and return that pane_id. Pass grave_id from list_closed_agents, or the pane_id it had. It resumes on its own backend, account, and working directory and is sent no prompt. If the conversation is already open, returns that pane with already_open=true. Waits up to 30 seconds for the agent to start.",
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
            "Send prompt to an agent, choosing an existing one or creating one: the lower-level form of start_new_agent and message_existing_agent. new_agent=true always creates one, and model and effort need it. An identical call within a minute returns the original request. Returns the request like start_new_agent.",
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
                    "wait_seconds": { "type": "integer", "minimum": 0, "maximum": 300, "default": 3, "description": "Seconds to wait for the reply before returning a pending request." },
                    "interrupt": { "type": "boolean", "default": false },
                    "new_agent":{ "type": "boolean", "default": false, "description": "Create a new agent instead of choosing an existing one." }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }),
        ),
        tool(
            "get_agent_result",
            "Get the current state of work given to an agent: the request named by request_id, the latest request for pane_id, or the latest request overall. wait_seconds waits for it to finish first. A pending request may have finished since it was returned, so check here when the user asks about progress or results.",
            json!({
                "type": "object",
                "properties": {
                    "request_id": { "type": "string" },
                    "pane_id": pane_id_schema(),
                    "wait_seconds": { "type": "integer", "minimum": 0, "maximum": 300, "default": 0 }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "read_agent_reply",
            "Read an agent's complete final reply, which get_work_overview only excerpts: the reply to request_id, or to pane_id's latest turn. Long replies come in pages: call again with next_offset until it is null. status is completed, in_progress (text is the latest message so far), pending, failed, or no_reply.",
            json!({
                "type": "object",
                "properties": {
                    "request_id": { "type": "string" },
                    "pane_id": pane_id_schema(),
                    "offset": { "type": "integer", "minimum": 0, "default": 0, "description": "Character offset: next_offset from the previous page." },
                    "max_chars": { "type": "integer", "minimum": 1, "maximum": 50000, "default": 6000 }
                },
                "anyOf": [{ "required": ["request_id"] }, { "required": ["pane_id"] }],
                "additionalProperties": false
            }),
        ),
        tool(
            "send_prompt",
            "Send prompt to panes without waiting for a reply, and return the panes that accepted it. wait_for_reply waits for the reply; ask_or_tell_agent does both in one call.",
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
            "wait_for_reply",
            "Wait for the final reply of pane_id's current turn, ignoring progress messages and tool calls.",
            json!({
                "type": "object",
                "properties": {
                    "pane_id": pane_id_schema(),
                    "timeout": { "type": "integer", "minimum": 1, "maximum": 300, "default": 120 }
                },
                "required": ["pane_id"],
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
            "Read a pane's conversation text. advanced=true returns the raw diagnostic records instead.",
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
            "discover_tools",
            "Return the current definitions of every tool on this endpoint. A tool added after this conversation started is missing from your tool list; call it through dispatch_tool.",
            empty_schema(),
        ),
        tool(
            "dispatch_tool",
            "Call a tool from discover_tools by its exact name, with an arguments object matching its inputSchema, and return its result unchanged. It cannot call discover_tools or dispatch_tool.",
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
    tools
}

fn tool(name: &'static str, description: &'static str, input_schema: Value) -> Tool {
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
        "close_agent" => ("Close agent", false, true, true),
        "list_closed_agents" => ("List closed agents", true, false, true),
        "recover_agent" => ("Recover closed agent", false, false, true),
        "list_panes" => ("List live panes", true, false, true),
        "create_pane" => ("Create pane", false, false, false),
        "fork_pane" => ("Fork pane", false, false, false),
        "kill_pane" => ("Kill pane", false, true, true),
        "ask_or_tell_agent" => ("Ask or tell agent", false, false, false),
        "get_agent_result" => ("Get agent result", true, false, true),
        "read_agent_reply" => ("Read agent reply", true, false, true),
        "configure_notifications" => ("Configure agent notifications", false, false, false),
        "send_prompt" => ("Send prompt", false, false, false),
        "wait_for_reply" => ("Wait for reply", true, false, true),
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
        "get_agent_result" => {
            let mut properties = mailbox_result_properties();
            properties["status"]["enum"] = json!(["pending", "completed", "failed", "not_found"]);
            properties
        }
        "read_agent_reply" => json!({
            "request_id": { "type": ["string", "null"] },
            "pane_id": { "anyOf": [pane_id_schema(), { "type": "null" }] },
            "status": { "type": "string", "enum": ["completed", "in_progress", "pending", "failed", "no_reply"] },
            "text": { "type": ["string", "null"], "description": "This page of the reply, verbatim." },
            "offset": { "type": "integer" },
            "next_offset": { "type": ["integer", "null"], "description": "Offset of the next page; null on the last page." },
            "total_chars": { "type": "integer" },
            "error": { "type": ["string", "null"] }
        }),
        "send_prompt" => json!({
            "pane_ids": { "type": "array", "items": pane_id_schema() }
        }),
        "wait_for_reply" => json!({
            "pane_id": pane_id_schema(),
            "reply": { "type": "string", "description": "The final reply, verbatim." }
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
            "records": { "type": "array", "items": { "type": "object" } }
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
        "discover_tools" => json!({
            "tools": { "type": "array", "items": { "type": "object" }, "description": "The current tools/list definitions for this endpoint." },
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

/// A mailbox request's result. reply is present only when completed, error
/// only when failed, and pane_id once a pane was chosen.
fn mailbox_result_properties() -> Value {
    json!({
        "request_id": { "type": "string" },
        "pane_id": pane_id_schema(),
        "status": { "type": "string", "enum": ["pending", "completed", "failed"] },
        "finished": { "type": "boolean" },
        "reply": { "type": "string", "description": "The agent's final reply, verbatim." },
        "error": { "type": "string" }
    })
}

fn compact_pane_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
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
            "current_activity_excerpt": { "type": ["string", "null"], "description": "The latest progress message since the latest prompt." },
            "latest_tool_name": { "type": ["string", "null"], "description": "The latest tool used since the latest prompt." },
            "latest_reply_excerpt": { "type": ["string", "null"] },
            "latest_reply_truncated": { "type": "boolean", "description": "The excerpt is shortened; read_agent_reply returns the whole reply." },
            "reply_complete": { "type": "boolean" },
            "turn_failure": { "type": ["object", "null"], "description": "The backend failure that ended the latest turn (error_code, error.message, retryable, retry_scheduled), or null when it did not fail." },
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
            "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 },
            "advanced": { "type": "boolean", "default": false, "description": "Return raw diagnostic records." }
        },
        "required": ["pane_id"],
        "additionalProperties": false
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
            "detail": { "type": "boolean", "description": "Include request and reply excerpts. Defaults to true with pane_id, context_before, or context_after, otherwise false." }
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
