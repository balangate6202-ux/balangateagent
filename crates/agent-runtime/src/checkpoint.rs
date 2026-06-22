//! Task checkpoints for persistence and restart anti-replay. Per the architecture's
//! task state machine, the agent records execution checkpoints so a session can be
//! restored after a restart and resumed without re-running already-executed side
//! effects. A `Checkpoint` is the serializable resumable state; the live model and
//! executor are rebuilt from configuration and rejoined via `AgentSession::restore`.

use std::path::Path;

use agent_core::TaskState;
use serde::{Deserialize, Serialize};

use crate::agent::DispatchRecord;
use crate::model::{ChatMessage, WireToolCall};

/// The serializable resumable state of a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub task: String,
    pub system_prompt: String,
    pub allowed_tools: Option<Vec<String>>,
    pub transcript: Vec<ChatMessage>,
    pub audit: Vec<DispatchRecord>,
    pub state: TaskState,
    pub turns: u32,
    pub pending: Vec<WireToolCall>,
    /// Ids of tool calls that already executed; replayed/restored calls with these ids
    /// are skipped rather than run again.
    pub executed_call_ids: Vec<String>,
}

impl Checkpoint {
    /// Serialize the checkpoint to JSON.
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }

    /// Parse a checkpoint from JSON.
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }

    /// Write the checkpoint to a file as JSON.
    pub fn save(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let json = self
            .to_json()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        std::fs::write(path, json)
    }

    /// Read a checkpoint from a JSON file.
    pub fn load(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let json = std::fs::read_to_string(path)?;
        Self::from_json(&json).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }
}
