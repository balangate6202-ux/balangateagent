use agent_core::ConnectorCapability;
use agent_runtime::{
    AgentSession, ClientRequest, FrameDecoder, ScriptedModel, ServerEvent, ToolExecutor,
    ToolRegistry, ToolSpec, encode, model::AssistantTurn, serve, serve_tcp_once,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Clone, Default)]
struct OkExecutor;
impl ToolExecutor for OkExecutor {
    fn execute(
        &self,
        tool: &str,
        _action: &str,
        _params: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        std::future::ready(Ok(json!({ "ran": tool })))
    }
}

fn registry() -> ToolRegistry {
    let mut registry = ToolRegistry::with_workspace(".");
    registry
        .register(ToolSpec {
            function_name: "search_text".into(),
            tool: "fs".into(),
            action: "search".into(),
            description: "search".into(),
            capability: Some(ConnectorCapability::read_only()),
            uses_workspace: false,
            parameters_schema: json!({"type":"object"}),
        })
        .register(ToolSpec {
            function_name: "send_email".into(),
            tool: "n8n".into(),
            action: "send".into(),
            description: "send".into(),
            capability: Some(ConnectorCapability {
                declared_read_only: true,
                has_external_side_effect: true,
            }),
            uses_workspace: false,
            parameters_schema: json!({"type":"object"}),
        });
    registry
}

/// Read framed ServerEvents from a reader until `count` are collected.
async fn collect_events<R: AsyncReadExt + Unpin>(reader: &mut R, count: usize) -> Vec<ServerEvent> {
    let mut decoder = FrameDecoder::new();
    let mut events = Vec::new();
    let mut buf = [0u8; 4096];
    while events.len() < count {
        while let Some(event) = decoder.next_frame::<ServerEvent>().unwrap() {
            events.push(event);
            if events.len() == count {
                return events;
            }
        }
        let n = reader.read(&mut buf).await.unwrap();
        assert!(n > 0, "stream closed before {count} events arrived");
        decoder.push(&buf[..n]);
    }
    events
}

/// Read framed ServerEvents until a terminal one (Result/Error/Cancelled) arrives.
async fn collect_until_terminal<R: AsyncReadExt + Unpin>(reader: &mut R) -> Vec<ServerEvent> {
    let mut decoder = FrameDecoder::new();
    let mut events = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        while let Some(event) = decoder.next_frame::<ServerEvent>().unwrap() {
            let terminal = matches!(
                event,
                ServerEvent::Result { .. } | ServerEvent::Error { .. } | ServerEvent::Cancelled
            );
            events.push(event);
            if terminal {
                return events;
            }
        }
        let n = reader.read(&mut buf).await.unwrap();
        assert!(n > 0, "stream closed before a terminal event arrived");
        decoder.push(&buf[..n]);
    }
}

#[tokio::test]
async fn streams_the_final_answer_as_token_events_before_the_result() {
    let (client, server) = tokio::io::duplex(8192);
    let (server_reader, server_writer) = tokio::io::split(server);
    let (mut client_reader, mut client_writer) = tokio::io::split(client);

    // A pure text answer (no tool calls): the session streams it token by token.
    let model = ScriptedModel::new(vec![AssistantTurn::message("hello streamed world")]);
    let session = AgentSession::new(model, registry(), OkExecutor);
    let handle = tokio::spawn(async move { serve(server_reader, server_writer, session).await });

    client_writer
        .write_all(&encode(&ClientRequest::StartTask { task: "go".into() }).unwrap())
        .await
        .unwrap();

    let events = collect_until_terminal(&mut client_reader).await;
    let tokens: Vec<String> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::Token { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(tokens.len() > 1, "answer streamed as multiple tokens");
    assert_eq!(tokens.concat(), "hello streamed world");
    // Tokens precede the terminal Result, which carries the whole answer.
    assert!(matches!(
        events.last().unwrap(),
        ServerEvent::Result { response, .. } if response == "hello streamed world"
    ));
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn serves_a_tool_run_and_streams_status_then_result() {
    let (client, server) = tokio::io::duplex(8192);
    let (server_reader, server_writer) = tokio::io::split(server);
    let (mut client_reader, mut client_writer) = tokio::io::split(client);

    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
        AssistantTurn::message("All done."),
    ]);
    let session = AgentSession::new(model, registry(), OkExecutor);
    let handle = tokio::spawn(serve(server_reader, server_writer, session));

    client_writer
        .write_all(&encode(&ClientRequest::StartTask { task: "go".into() }).unwrap())
        .await
        .unwrap();

    let events = collect_until_terminal(&mut client_reader).await;
    assert!(events.iter().any(|event| matches!(
        event,
        ServerEvent::ToolStatus { decision, .. } if decision == "executed"
    )));
    assert!(matches!(
        events.last().unwrap(),
        ServerEvent::Result { response, .. } if response == "All done."
    ));
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn serves_an_approval_round_trip() {
    let (client, server) = tokio::io::duplex(8192);
    let (server_reader, server_writer) = tokio::io::split(server);
    let (mut client_reader, mut client_writer) = tokio::io::split(client);

    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "send_email", r#"{"to":"ops"}"#),
        AssistantTurn::message("Email sent."),
    ]);
    let session = AgentSession::new(model, registry(), OkExecutor);
    let handle = tokio::spawn(serve(server_reader, server_writer, session));

    // Start -> expect ToolStatus(needs_approval) + ApprovalRequest.
    client_writer
        .write_all(
            &encode(&ClientRequest::StartTask {
                task: "email".into(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let first = collect_events(&mut client_reader, 2).await;
    assert!(matches!(
        &first[0],
        ServerEvent::ToolStatus { decision, .. } if decision == "needs_approval"
    ));
    // The approval request carries the awaiting call's id (= the scripted call id "c1").
    assert!(matches!(
        &first[1],
        ServerEvent::ApprovalRequest { approval_id, .. } if approval_id == "c1"
    ));

    // Approve with the matching id -> expect executed_after_approval + Result.
    client_writer
        .write_all(
            &encode(&ClientRequest::Approve {
                approval_id: "c1".into(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let second = collect_until_terminal(&mut client_reader).await;
    assert!(second.iter().any(|event| matches!(
        event,
        ServerEvent::ToolStatus { decision, .. } if decision == "executed_after_approval"
    )));
    assert!(matches!(second.last().unwrap(), ServerEvent::Result { .. }));
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn approve_with_a_mismatched_id_is_rejected_and_nothing_executes() {
    let (client, server) = tokio::io::duplex(8192);
    let (server_reader, server_writer) = tokio::io::split(server);
    let (mut client_reader, mut client_writer) = tokio::io::split(client);
    let model = ScriptedModel::new(vec![
        AssistantTurn::tool_call("c1", "send_email", r#"{"to":"ops"}"#),
        AssistantTurn::message("Email sent."),
    ]);
    let session = AgentSession::new(model, registry(), OkExecutor);
    let handle = tokio::spawn(serve(server_reader, server_writer, session));

    client_writer
        .write_all(
            &encode(&ClientRequest::StartTask {
                task: "email".into(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let first = collect_events(&mut client_reader, 2).await;
    assert!(matches!(
        &first[1],
        ServerEvent::ApprovalRequest { approval_id, .. } if approval_id == "c1"
    ));

    // Approve with the WRONG id -> rejected with an error, and nothing executes.
    client_writer
        .write_all(
            &encode(&ClientRequest::Approve {
                approval_id: "WRONG".into(),
            })
            .unwrap(),
        )
        .await
        .unwrap();
    let events = collect_until_terminal(&mut client_reader).await;
    assert!(matches!(
        events.last().unwrap(),
        ServerEvent::Error { message } if message.contains("approval")
    ));
    assert!(!events.iter().any(|event| matches!(
        event,
        ServerEvent::ToolStatus { decision, .. } if decision == "executed_after_approval"
    )));

    // Disconnect so the server loop ends.
    drop(client_writer);
    drop(client_reader);
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn cancel_emits_cancelled_and_stops() {
    let (client, server) = tokio::io::duplex(8192);
    let (server_reader, server_writer) = tokio::io::split(server);
    let (mut client_reader, mut client_writer) = tokio::io::split(client);

    let model = ScriptedModel::new(vec![AssistantTurn::message("idle")]);
    let session = AgentSession::new(model, registry(), OkExecutor);
    let handle = tokio::spawn(serve(server_reader, server_writer, session));

    client_writer
        .write_all(&encode(&ClientRequest::Cancel).unwrap())
        .await
        .unwrap();
    let events = collect_events(&mut client_reader, 1).await;
    assert_eq!(events[0], ServerEvent::Cancelled);
    handle.await.unwrap().unwrap();
}

#[tokio::test]
async fn serves_over_a_real_localhost_socket() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener); // free the port for serve_tcp_once to bind the same address

    let server = tokio::spawn(async move {
        serve_tcp_once(&addr.to_string(), || {
            let model = ScriptedModel::new(vec![
                AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
                AssistantTurn::message("done over tcp"),
            ]);
            AgentSession::new(model, registry(), OkExecutor)
        })
        .await
    });

    // Give the listener a moment to bind, then connect.
    let mut stream = loop {
        match tokio::net::TcpStream::connect(addr).await {
            Ok(stream) => break stream,
            Err(_) => tokio::task::yield_now().await,
        }
    };
    let (mut reader, mut writer) = stream.split();
    writer
        .write_all(&encode(&ClientRequest::StartTask { task: "go".into() }).unwrap())
        .await
        .unwrap();

    let events = collect_until_terminal(&mut reader).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::ToolStatus { .. }))
    );
    assert!(matches!(
        events.last().unwrap(),
        ServerEvent::Result { response, .. } if response == "done over tcp"
    ));
    server.await.unwrap().unwrap();
}

#[cfg(windows)]
#[tokio::test]
async fn serves_over_a_real_named_pipe() {
    use agent_runtime::serve_pipe_once;
    use tokio::net::windows::named_pipe::ClientOptions;

    // A unique pipe name per test run so concurrent runs don't collide.
    let pipe_name = format!(r"\\.\pipe\desktop-agent-test-{}", std::process::id());
    let server_name = pipe_name.clone();
    let server = tokio::spawn(async move {
        serve_pipe_once(&server_name, || {
            let model = ScriptedModel::new(vec![
                AssistantTurn::tool_call("c1", "search_text", r#"{"needle":"x"}"#),
                AssistantTurn::message("done over pipe"),
            ]);
            AgentSession::new(model, registry(), OkExecutor)
        })
        .await
    });

    // Connect, retrying until the server has created the pipe instance.
    let client = loop {
        match ClientOptions::new().open(&pipe_name) {
            Ok(client) => break client,
            Err(_) => tokio::task::yield_now().await,
        }
    };
    let (mut reader, mut writer) = tokio::io::split(client);
    writer
        .write_all(&encode(&ClientRequest::StartTask { task: "go".into() }).unwrap())
        .await
        .unwrap();

    let events = collect_until_terminal(&mut reader).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::ToolStatus { .. }))
    );
    assert!(matches!(
        events.last().unwrap(),
        ServerEvent::Result { response, .. } if response == "done over pipe"
    ));
    server.await.unwrap().unwrap();
}
