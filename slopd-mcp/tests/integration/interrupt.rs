use super::*;

#[tokio::test]
async fn simple_interrupt_selects_existing_agents_without_sending_prompts() {
    let Some((env, _daemon, _claude_config)) = spawn_env() else {
        return;
    };
    let mut pane_ids = Vec::new();
    for (index, tag) in ["first", "second"].iter().enumerate() {
        // The mock's default session id is fixed; keep their transcripts separate.
        let session_id = format!("00000000-0000-4000-8000-{:012}", index + 1);
        let run = env.slopctl_raw(&[
            "run",
            "--tag",
            tag,
            "--ready-timeout",
            "20",
            "--",
            "--session-id",
            &session_id,
        ]);
        assert!(run.status.success(), "{run:?}");
        pane_ids.push(String::from_utf8_lossy(&run.stdout).trim().to_string());
    }
    let stream = tokio::net::UnixStream::connect(env.socket_path())
        .await
        .unwrap();
    let (reader, writer) = stream.into_split();
    let mut control = libslopctl::Client::new(reader, writer);
    let addr = start_mcp(env.socket_path(), None).await;
    let client = http_client();
    let (_, session) = initialize_at(&client, addr, None, "/mcp").await;
    let call = |id, name: &'static str, arguments| {
        let client = client.clone();
        let session = session.clone();
        async move {
            call_tool_at(
                &client,
                addr,
                None,
                session.as_deref(),
                "/mcp",
                id,
                name,
                arguments,
            )
            .await
        }
    };
    for (index, pane_id) in pane_ids.iter().enumerate() {
        let started = call(
            400 + index as u64,
            "message_existing_agent",
            json!({"pane_id":pane_id, "prompt":"::mock busy 60s"}),
        )
        .await;
        assert_eq!(tool_payload(&started)["status"], "pending", "{started}");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let panes = control.ps().await.unwrap();
        if panes.len() == 2
            && panes
                .iter()
                .all(|pane| pane.state == libslop::PaneState::Busy)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "panes did not become busy: {panes:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let rejected = call(
        410,
        "interrupt_agent",
        json!({"pane_id":pane_ids[0], "prompt":"must not be sent"}),
    )
    .await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    let missing = call(411, "interrupt_agent", json!({"tag":"missing"})).await;
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    assert!(
        control
            .ps()
            .await
            .unwrap()
            .iter()
            .all(|pane| pane.state == libslop::PaneState::Busy)
    );

    let interrupted =
        tool_payload(&call(412, "interrupt_agent", json!({"pane_id":pane_ids[0]})).await);
    assert_eq!(interrupted["pane_id"], pane_ids[0]);
    assert_eq!(interrupted["ready"], true, "{interrupted}");
    assert_eq!(interrupted["state"], "ready");
    assert_eq!(interrupted["detailed_state"], "ready");
    let panes = control.ps().await.unwrap();
    assert_eq!(panes.len(), 2);
    assert_eq!(
        panes
            .iter()
            .find(|pane| pane.pane_id == pane_ids[1])
            .unwrap()
            .state,
        libslop::PaneState::Busy
    );

    // An omitted selector follows the most recently messaged agent. Exercise
    // dispatch_tool as well, for clients with a cached catalog.
    let interrupted = tool_payload(
        &call(
            413,
            "dispatch_tool",
            json!({"name":"interrupt_agent", "arguments":{}}),
        )
        .await,
    );
    assert_eq!(interrupted["pane_id"], pane_ids[1]);
    assert_eq!(interrupted["ready"], true, "{interrupted}");
    let selected = tool_payload(
        &call(
            414,
            "interrupt_agent",
            json!({"tag":"first", "backend":"claude"}),
        )
        .await,
    );
    assert_eq!(selected["pane_id"], pane_ids[0]);

    let panes = control.ps().await.unwrap();
    assert_eq!(panes.len(), 2, "interrupt must not create or close panes");
    for pane_id in pane_ids {
        assert!(panes.iter().any(|pane| pane.pane_id == pane_id));
        let records = control.read_transcript(pane_id, None, 100).await.unwrap();
        let prompts: Vec<_> = records
            .iter()
            .filter(|record| record.event_type == "user")
            .collect();
        assert_eq!(
            prompts.len(),
            1,
            "interrupt must not submit another prompt: {records:?}"
        );
        assert_eq!(
            prompts[0].payload["message"]["content"]
                .as_str()
                .unwrap()
                .trim_end(),
            "::mock busy 60s"
        );
    }
}
