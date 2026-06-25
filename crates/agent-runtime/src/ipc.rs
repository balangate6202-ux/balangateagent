//! The local IPC protocol between the desktop UI and the agent runtime. Messages are
//! length-delimited JSON frames (a 4-byte big-endian length prefix followed by the
//! JSON payload), which is transport-agnostic: the same frames can run over a Windows
//! named pipe, a localhost socket, or stdio. The wire transport itself is chosen at
//! the application layer; this module owns only the message contract and the codec so
//! both ends — and their tests — agree on the framing.

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

/// A request from the UI to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientRequest {
    StartTask {
        task: String,
    },
    /// Authorize the pending approval-gated call. `approval_id` must equal the id of the
    /// call currently awaiting approval, or the request is rejected (no execution).
    Approve {
        approval_id: String,
    },
    Deny {
        approval_id: String,
        reason: String,
    },
    Cancel,
}

/// An event streamed from the agent to the UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerEvent {
    /// A streamed chunk of model output.
    Token { text: String },
    /// A tool call was gated/executed; mirrors a `DispatchRecord`. `call_id` uniquely
    /// identifies this invocation so a canvas can key one node per call (trace fidelity).
    ToolStatus {
        call_id: String,
        tool: String,
        action: String,
        decision: String,
        detail: String,
    },
    /// A tool call needs human approval; carries the approval card payload and the
    /// `approval_id` (= the awaiting call's id) that `Approve`/`Deny` must echo back.
    ApprovalRequest { approval_id: String, card: Value },
    /// A human-readable log line.
    Log { level: String, message: String },
    /// The task finished with a final response, carrying the objective completion
    /// evidence (the actions that actually executed) so the result is not the model's
    /// word alone.
    Result {
        response: String,
        #[serde(default)]
        evidence: Vec<String>,
    },
    /// The task was cancelled by the user.
    Cancelled,
    /// The task failed.
    Error { message: String },
}

const MAX_FRAME_LEN: usize = 16 * 1024 * 1024;

/// Encode a message as one length-delimited JSON frame.
pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(message)?;
    let len = u32::try_from(payload.len()).map_err(|_| anyhow!("IPC frame exceeds u32 length"))?;
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Accumulates bytes from a stream and yields whole decoded frames as they complete.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append bytes received from the transport.
    pub fn push(&mut self, bytes: &[u8]) {
        self.buffer.extend_from_slice(bytes);
    }

    /// Decode the next complete frame, or `Ok(None)` if more bytes are needed.
    pub fn next_frame<T: DeserializeOwned>(&mut self) -> Result<Option<T>> {
        if self.buffer.len() < 4 {
            return Ok(None);
        }
        let len = u32::from_be_bytes([
            self.buffer[0],
            self.buffer[1],
            self.buffer[2],
            self.buffer[3],
        ]) as usize;
        if len > MAX_FRAME_LEN {
            return Err(anyhow!("IPC frame length {len} exceeds limit"));
        }
        if self.buffer.len() < 4 + len {
            return Ok(None);
        }
        let payload: Vec<u8> = self.buffer.drain(..4 + len).skip(4).collect();
        Ok(Some(serde_json::from_slice(&payload)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_round_trips_through_a_frame() {
        let message = ClientRequest::StartTask {
            task: "rename sum to total".into(),
        };
        let frame = encode(&message).unwrap();
        let mut decoder = FrameDecoder::new();
        decoder.push(&frame);
        let decoded: ClientRequest = decoder.next_frame().unwrap().unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn event_round_trips_through_a_frame() {
        let message = ServerEvent::ApprovalRequest {
            approval_id: "c1".into(),
            card: json!({"tool": "n8n", "risk": "L3"}),
        };
        let frame = encode(&message).unwrap();
        let mut decoder = FrameDecoder::new();
        decoder.push(&frame);
        let decoded: ServerEvent = decoder.next_frame().unwrap().unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn a_partial_frame_yields_none_until_complete() {
        let frame = encode(&ClientRequest::Approve {
            approval_id: "c1".into(),
        })
        .unwrap();
        let (head, tail) = frame.split_at(3);
        let mut decoder = FrameDecoder::new();
        decoder.push(head);
        assert!(decoder.next_frame::<ClientRequest>().unwrap().is_none());
        decoder.push(tail);
        assert_eq!(
            decoder.next_frame::<ClientRequest>().unwrap(),
            Some(ClientRequest::Approve {
                approval_id: "c1".into()
            })
        );
    }

    #[test]
    fn two_frames_in_one_buffer_decode_in_order() {
        let mut bytes = encode(&ServerEvent::Token { text: "a".into() }).unwrap();
        bytes.extend(
            encode(&ServerEvent::Result {
                response: "done".into(),
                evidence: vec![],
            })
            .unwrap(),
        );
        let mut decoder = FrameDecoder::new();
        decoder.push(&bytes);
        assert_eq!(
            decoder.next_frame::<ServerEvent>().unwrap(),
            Some(ServerEvent::Token { text: "a".into() })
        );
        assert_eq!(
            decoder.next_frame::<ServerEvent>().unwrap(),
            Some(ServerEvent::Result {
                response: "done".into(),
                evidence: vec![],
            })
        );
        assert!(decoder.next_frame::<ServerEvent>().unwrap().is_none());
    }
}
