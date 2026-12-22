use super::*;

#[tokio::test]
async fn creation_tag_limits_from_cli_and_env_round_trip_through_tmux() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        return;
    };
    let client = http_client();
    for use_flags in [false, true] {
        let state = libsloptest::tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_slopd-mcp"));
        command
            .args(["--bind", &addr.to_string(), "--token", "tag-limits-test"])
            .arg("--socket")
            .arg(env.socket_path())
            .arg("--oauth-state")
            .arg(state.path().join("oauth.jsonl"))
            .arg("--memory-state")
            .arg(state.path().join("memory.jsonl"))
            .arg("--request-state")
            .arg(state.path().join("requests.json"))
            .env("SLOPD_MCP_MAX_TAGS", "1")
            .env("SLOPD_MCP_MAX_TAG_LENGTH", "3");
        if use_flags {
            command.args(["--max-tags", "0", "--max-tag-length", "16320"]);
        }
        let mut server = Daemon(Some(command.spawn().unwrap()));
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                assert!(server.0.as_mut().unwrap().try_wait().unwrap().is_none());
                if let Ok(response) = client.get(format!("http://{addr}/mcp")).send().await
                    && response.status() == reqwest::StatusCode::UNAUTHORIZED
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        let (_, session) =
            initialize_at(&client, addr, Some("tag-limits-test"), "/mcp/slopctl").await;
        let call = |id, name: &'static str, arguments| {
            let client = client.clone();
            let session = session.clone();
            async move {
                call_tool_at(
                    &client,
                    addr,
                    Some("tag-limits-test"),
                    session.as_deref(),
                    "/mcp/slopctl",
                    id,
                    name,
                    arguments,
                )
                .await
            }
        };
        let max_length = if use_flags {
            slopd_mcp::TagLimits::TMUX_MAX_TAG_LENGTH
        } else {
            3
        };
        let mut invalid = vec![json!({"tag":"a".repeat(max_length + 1)})];
        if !use_flags {
            invalid.push(json!({"tag":"one", "tags":["two"]}));
        }
        for (id, args) in invalid.into_iter().enumerate() {
            let rejected = call(400 + id as u64, "create_pane", args).await;
            assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
        }
        let empty = tool_payload(&call(410, "list_panes", json!({})).await);
        assert_eq!(empty["count"], 0, "invalid tags must not launch a pane");
        let tag = "a".repeat(max_length);
        let mut tags = vec![tag.clone(), format!(" {tag} ")];
        if use_flags {
            tags.extend((0..32).map(|i| format!("t{i}")));
        }
        let created =
            tool_payload(&call(411, "create_pane", json!({"tag":tag, "tags":tags})).await);
        let pane = created["pane_id"].as_str().expect("created pane");
        let options = env
            .tmux
            .tmux()
            .args(["show-options", "-t", pane, "-p"])
            .output()
            .unwrap();
        assert!(options.status.success());
        let option = libslop::tag_option_name(&tag).unwrap();
        let stored: Vec<_> = String::from_utf8(options.stdout)
            .unwrap()
            .lines()
            .filter(|line| line.starts_with(libslop::TAG_OPTION_PREFIX))
            .map(str::to_owned)
            .collect();
        assert!(
            stored.contains(&format!("{option} 1")),
            "full tag must reach tmux"
        );
        assert_eq!(stored.len(), if use_flags { 34 } else { 2 });
        let listed = tool_payload(&call(412, "list_tags", json!({"pane_id":pane})).await);
        assert!(
            listed["tags"].as_array().unwrap().contains(&json!(tag)),
            "full tag must round trip through slopd"
        );
        let removed = call(413, "remove_tag", json!({"pane_id":pane, "tag":tag})).await;
        assert_eq!(tool_payload(&removed)["tag"], tag);
        let options = env
            .tmux
            .tmux()
            .args(["show-options", "-t", pane, "-p"])
            .output()
            .unwrap();
        assert!(options.status.success());
        assert!(
            !String::from_utf8(options.stdout)
                .unwrap()
                .lines()
                .any(|line| line.starts_with(&option))
        );
        // Scope membership uses the same configured length, including its prefix.
        let scope = if use_flags {
            "s".repeat(200)
        } else {
            "work".into()
        };
        let joined = call(420, "add_to_scope", json!({"pane_id":pane, "scope":scope})).await;
        if use_flags {
            assert_eq!(tool_payload(&joined)["scope"]["name"], scope);
            let renamed = call(
                421,
                "rename_scope",
                json!({"name":scope, "new_name":"r".repeat(201)}),
            )
            .await;
            assert_eq!(tool_payload(&renamed)["renamed"], true);
            let removed = call(
                422,
                "remove_from_scope",
                json!({"pane_id":pane, "scope":"r".repeat(201)}),
            )
            .await;
            assert_eq!(tool_payload(&removed)["untagged_panes"], json!([pane]));
        } else {
            assert_eq!(joined["error"]["code"], -32602, "{joined}");
            // An existing tag can still be removed after lowering the limit.
            let tagged = call(423, "add_tag", json!({"pane_id":pane,"tag":"scope-work"})).await;
            assert!(tagged.get("error").is_none(), "{tagged}");
            let child = call(426, "create_pane", json!({"parent_pane_id":pane})).await;
            assert_eq!(child["error"]["code"], -32602, "{child}");
            let renamed = call(
                424,
                "rename_scope",
                json!({"name":"work","new_name":"pets"}),
            )
            .await;
            assert_eq!(renamed["error"]["code"], -32602, "{renamed}");
            let deleted = call(425, "delete_scope", json!({"name":"work"})).await;
            assert_eq!(tool_payload(&deleted)["untagged_panes"], json!([pane]));
        }
        let killed = call(414, "kill_pane", json!({"pane_id":pane})).await;
        assert!(killed.get("error").is_none(), "{killed}");
    }
}

#[tokio::test]
async fn creation_tools_apply_tags_and_validate_before_launching() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        return;
    };
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize_at(&client, addr, None, "/mcp/slopctl").await;
    let call = |id, name: &'static str, arguments| {
        let client = client.clone();
        let session = session.clone();
        async move {
            call_tool_at(
                &client,
                addr,
                None,
                session.as_deref(),
                "/mcp/slopctl",
                id,
                name,
                arguments,
            )
            .await
        }
    };
    for (index, name) in ["start_new_agent", "create_pane", "ask_or_tell_agent"]
        .iter()
        .enumerate()
    {
        let arguments = match *name {
            "create_pane" => json!({"tags":["invalid tag"]}),
            "ask_or_tell_agent" => {
                json!({"prompt":"should not start", "new_agent":true, "tags":["invalid tag"]})
            }
            _ => json!({"prompt":"should not start", "tags":["invalid tag"]}),
        };
        let rejected = call(index as u64 + 300, name, arguments).await;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    }
    for (index, arguments) in [
        json!({"tag":123}),
        json!({"tag":"a".repeat(65)}),
        json!({"tags":(0..17).map(|i| format!("t{i}")).collect::<Vec<_>>()}),
    ]
    .into_iter()
    .enumerate()
    {
        let rejected = call(303 + index as u64, "create_pane", arguments).await;
        assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    }
    let empty = tool_payload(&call(310, "list_panes", json!({})).await);
    assert_eq!(empty["count"], 0);

    let created = tool_payload(
        &call(
            311,
            "create_pane",
            json!({"tag":" project-a ", "tags":[" worker ", "worker"]}),
        )
        .await,
    );
    let source = created["pane_id"].as_str().unwrap();
    let forked = tool_payload(
        &call(
            312,
            "fork_pane",
            json!({"pane_id":source, "tag":null, "tags":["review"]}),
        )
        .await,
    );
    let fork = forked["pane_id"].as_str().unwrap();
    let listed = tool_payload(&call(313, "list_panes", json!({})).await);
    let panes = listed["panes"].as_array().unwrap();
    let source_info = panes.iter().find(|pane| pane["pane_id"] == source).unwrap();
    for tag in ["project-a", "worker", "slopd-mcp"] {
        assert!(
            source_info["tags"]
                .as_array()
                .unwrap()
                .contains(&json!(tag)),
            "{source_info}"
        );
    }
    assert_eq!(
        source_info["tags"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|tag| **tag == "worker")
            .count(),
        1
    );
    let fork_info = panes.iter().find(|pane| pane["pane_id"] == fork).unwrap();
    assert!(
        fork_info["tags"]
            .as_array()
            .unwrap()
            .contains(&json!("review"))
    );
    assert!(
        !fork_info["tags"]
            .as_array()
            .unwrap()
            .contains(&json!("project-a"))
    );

    call(314, "kill_pane", json!({"pane_id":fork})).await;
    let revived = tool_payload(
        &call(
            315,
            "revive_pane",
            json!({"target":fork, "tag":"recovered"}),
        )
        .await,
    );
    let pane_id = revived["pane_id"].as_str().unwrap();
    let recovered = tool_payload(
        &call(
            316,
            "recover_agent",
            json!({"grave_id":revived["grave_id"], "tag":"  ", "tags":["already-open"]}),
        )
        .await,
    );
    assert_eq!(recovered["already_open"], true, "{recovered}");
    assert_eq!(recovered["pane_id"], pane_id);
    let listed = tool_payload(&call(317, "list_panes", json!({})).await);
    let pane = listed["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"] == pane_id)
        .unwrap();
    for tag in ["review", "recovered", "already-open"] {
        assert!(
            pane["tags"].as_array().unwrap().contains(&json!(tag)),
            "{pane}"
        );
    }

    let mut previous_request = String::new();
    for (index, tag) in ["first-group", "second-group"].iter().enumerate() {
        let started = tool_payload(
            &call(
                320 + index as u64,
                "ask_or_tell_agent",
                json!({"new_agent":true,"prompt":"same task","tags":[tag]}),
            )
            .await,
        );
        let id = started["request_id"].as_str().unwrap();
        assert_ne!(
            id, previous_request,
            "tags must distinguish creation requests"
        );
        let result =
            wait_for_delivery(&client, addr, None, session.as_deref(), "/mcp/slopctl", id).await;
        assert_eq!(result["status"], "delivered", "{result}");
        previous_request = id.to_string();
        let listed =
            tool_payload(&call(330 + index as u64, "list_panes", json!({"tag":tag})).await);
        assert_eq!(listed["count"], 1, "{listed}");
    }
}
