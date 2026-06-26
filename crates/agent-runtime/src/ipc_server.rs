//! Drives an `AgentSession` over the IPC protocol. The server reads length-delimited
//! `ClientRequest` frames from a byte stream and writes `ServerEvent` frames back:
//! one `ToolStatus` per gate decision, an `ApprovalRequest` when the session pauses,
//! and a terminal `Result`/`Error`/`Cancelled`. The transport is any async byte
//! stream, so the same loop serves a localhost socket (via `serve_tcp_once`), a Windows
//! named pipe (via `serve_pipe_once`), or an in-memory pipe in tests — binding a
//! transport only swaps the stream type, never the gate logic.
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
use crate::model::{Model, TokenSink};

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

    // Attach a live token sink so the model's streamed text reaches the client as
    // `ServerEvent::Token` frames while the turn is still running.
    let (sink, mut token_rx) = TokenSink::channel();
    session.set_token_sink(sink);

    while let Some(request) =
        read_frame::<_, ClientRequest>(&mut reader, &mut decoder, &mut buf).await?
    {
        let outcome = match request {
            ClientRequest::StartTask { task } => {
                drive_with_tokens(&mut writer, &mut token_rx, session.start(&task)).await?
            }
            ClientRequest::Approve { approval_id } => {
                if session.pending_approval_id().as_deref() != Some(&approval_id) {
                    write_event(&mut writer, &stale_approval()).await?;
                    continue;
                }
                drive_with_tokens(&mut writer, &mut token_rx, session.approve()).await?
            }
            ClientRequest::Deny {
                approval_id,
                reason,
            } => {
                if session.pending_approval_id().as_deref() != Some(&approval_id) {
                    write_event(&mut writer, &stale_approval()).await?;
                    continue;
                }
                drive_with_tokens(&mut writer, &mut token_rx, session.deny(&reason)).await?
            }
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

/// Run one drive future to completion while forwarding any tokens it streams to the
/// client as they arrive. The drive future and the token channel are independent, so the
/// `select!` interleaves token frames with the model's progress; once the drive resolves,
/// any tokens still buffered are flushed before the caller emits the outcome. The outer
/// `Result` is a write/IO error; the inner is the drive's own result.
async fn drive_with_tokens<W, F>(
    writer: &mut W,
    token_rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>,
    drive: F,
) -> Result<Result<AgentOutcome>>
where
    W: AsyncWrite + Unpin,
    F: std::future::Future<Output = Result<AgentOutcome>>,
{
    tokio::pin!(drive);
    let mut tokens_open = true;
    let result = loop {
        if tokens_open {
            tokio::select! {
                result = &mut drive => break result,
                maybe = token_rx.recv() => match maybe {
                    Some(token) => {
                        write_event(writer, &ServerEvent::Token { text: token }).await?;
                    }
                    None => tokens_open = false,
                },
            }
        } else {
            break (&mut drive).await;
        }
    };
    while let Ok(token) = token_rx.try_recv() {
        write_event(writer, &ServerEvent::Token { text: token }).await?;
    }
    Ok(result)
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

/// Bind a Windows named pipe, wait for exactly one client to connect, and serve a
/// session over it. The same stream-generic `serve` loop drives it; a named pipe is a
/// local-only kernel object (no TCP port exposed), so it is the hardened transport for
/// a UI/host on the same machine. `pipe_name` is a full pipe path, e.g.
/// `\\.\pipe\desktop-agent`.
#[cfg(windows)]
pub async fn serve_pipe_once<M, E>(
    pipe_name: &str,
    make_session: impl FnOnce() -> AgentSession<M, E>,
) -> Result<()>
where
    M: Model,
    E: ToolExecutor,
{
    use tokio::net::windows::named_pipe::ServerOptions;
    // `first_pipe_instance` fails if another process already owns this name, so the
    // server cannot be silently shadowed by a squatting pipe of the same name.
    let server = ServerOptions::new()
        .first_pipe_instance(true)
        .create(pipe_name)?;
    server.connect().await?;
    let (reader, writer) = tokio::io::split(server);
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
                call_id: record.call_id.clone(),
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
            // approval_id = the awaiting call's id, recorded on the `needs_approval` entry.
            let approval_id = audit
                .iter()
                .rev()
                .find(|record| record.decision == "needs_approval")
                .map(|record| record.call_id.clone())
                .unwrap_or_default();
            write_event(
                writer,
                &ServerEvent::ApprovalRequest {
                    approval_id,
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
        AgentOutcome::PlanProposed { plan, .. } => {
            // The session paused awaiting a human plan decision (approve_plan/reject_plan).
            // No dedicated wire event yet; surface the plan as a log and keep the
            // connection open rather than completing the task.
            write_event(
                writer,
                &ServerEvent::Log {
                    level: "plan".to_owned(),
                    message: plan.clone(),
                },
            )
            .await?;
            Ok(false)
        }
    }
}

/// The error event written when an `Approve`/`Deny` carries an id that does not match
/// the call currently awaiting approval — the request is rejected and nothing executes.
fn stale_approval() -> ServerEvent {
    ServerEvent::Error {
        message: "stale or mismatched approval id".to_owned(),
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
