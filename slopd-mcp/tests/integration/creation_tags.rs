use super::*;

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
            wait_for_request_result(&client, addr, None, session.as_deref(), "/mcp/slopctl", id)
                .await;
        assert_eq!(result["status"], "completed", "{result}");
        previous_request = id.to_string();
        let listed =
            tool_payload(&call(330 + index as u64, "list_panes", json!({"tag":tag})).await);
        assert_eq!(listed["count"], 1, "{listed}");
    }
}
