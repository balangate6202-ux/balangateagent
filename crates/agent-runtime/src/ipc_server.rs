//! Drives an `AgentSession` over the IPC protocol. The server reads length-delimited
//! `ClientRequest` frames from a byte stream and writes `ServerEvent` frames back:
//! one `ToolStatus` per gate decision, an `ApprovalRequest` when the session pauses,
//! and a terminal `Result`/`Error`/`Cancelled`. The transport is any async byte
//! stream, so the same loop serves a localhost socket (via `serve_tcp_once`) or an
//! in-memory pipe in tests; binding a named pipe later only swaps the stream type.
//!
//! Token streaming is not yet emitted because the model gateway returns whole turns;
//! when a streaming gateway lands, `ServerEvent::Token` slots into this same loop.

use agent_core::ApprovalCard;
use anyhow::Result;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::agent::{AgentOutcome, AgentSession};
use crate::dispatch::ToolExecutor;
use crate::ipc::{ClientRequest, FrameDecoder, ServerEvent, encode};
use crate::model::Model;

/// Serve one session over a read/write byte stream until the task reaches a terminal
/// state or the client disconnects.
pub async fn serve<R, W, M, E>(
    mut reader: R,
    mut writer: W,
    mut session: AgentSession<M, E>,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    M: Model,
    E: ToolExecutor,
{
    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 4096];
    let mut emitted = 0usize;

    while let Some(request) =
        read_frame::<_, ClientRequest>(&mut reader, &mut decoder, &mut buf).await?
    {
        let outcome = match request {
            ClientRequest::StartTask { task } => session.start(&task).await,
            ClientRequest::Approve => session.approve().await,
            ClientRequest::Deny { reason } => session.deny(&reason).await,
            ClientRequest::Cancel => {
                let _ = session.cancel();
                write_event(&mut writer, &ServerEvent::Cancelled).await?;
                break;
            }
        };

        if emit_outcome(&mut writer, &outcome, &mut emitted).await? {
            break;
        }
    }
    Ok(())
}

/// Bind a localhost TCP listener, accept exactly one connection, and serve a session
/// produced by `make_session` over it.
pub async fn serve_tcp_once<M, E>(
    addr: &str,
    make_session: impl FnOnce() -> AgentSession<M, E>,
) -> Result<()>
where
    M: Model,
    E: ToolExecutor,
{
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let (stream, _peer) = listener.accept().await?;
    let (reader, writer) = stream.into_split();
    serve(reader, writer, make_session()).await
}

/// Emit any newly recorded audit entries as `ToolStatus`, then the terminal or pause
/// event. Returns `true` when the task is finished (the loop should stop).
async fn emit_outcome<W>(
    writer: &mut W,
    outcome: &Result<AgentOutcome>,
    emitted: &mut usize,
) -> Result<bool>
where
    W: AsyncWrite + Unpin,
{
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            write_event(
                writer,
                &ServerEvent::Error {
                    message: error.to_string(),
                },
            )
            .await?;
            return Ok(true);
        }
    };

    let audit = outcome.audit();
    for record in &audit[*emitted..] {
        write_event(
            writer,
            &ServerEvent::ToolStatus {
                tool: record.tool.clone(),
                action: record.action.clone(),
                decision: record.decision.clone(),
                detail: record.detail.clone(),
            },
        )
        .await?;
    }
    *emitted = audit.len();

    match outcome {
        AgentOutcome::Responded { response, .. } => {
            write_event(
                writer,
                &ServerEvent::Result {
                    response: response.clone(),
                    evidence: outcome.completion_evidence().executed_actions,
                },
            )
            .await?;
            Ok(true)
        }
        AgentOutcome::AwaitingApproval { card, .. } => {
            write_event(
                writer,
                &ServerEvent::ApprovalRequest {
                    card: card_to_value(card),
                },
            )
            .await?;
            Ok(false)
        }
        AgentOutcome::Failed { reason, .. } => {
            write_event(
                writer,
                &ServerEvent::Error {
                    message: reason.clone(),
                },
            )
            .await?;
            Ok(true)
        }
    }
}

fn card_to_value(card: &ApprovalCard) -> Value {
    json!({
        "tool": card.tool,
        "action": card.action,
        "parameters": card.parameters,
        "risk": card.risk,
        "reasons": card.reasons,
        "model_explanation": card.model_explanation,
    })
}

async fn write_event<W: AsyncWrite + Unpin>(writer: &mut W, event: &ServerEvent) -> Result<()> {
    writer.write_all(&encode(event)?).await?;
    writer.flush().await?;
    Ok(())
}

async fn read_frame<R, T>(
    reader: &mut R,
    decoder: &mut FrameDecoder,
    buf: &mut [u8],
) -> Result<Option<T>>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    loop {
        if let Some(message) = decoder.next_frame()? {
            return Ok(Some(message));
        }
        let read = reader.read(buf).await?;
        if read == 0 {
            return Ok(None);
        }
        decoder.push(&buf[..read]);
    }
}
