//! Model gateway: a stable streaming-chat-with-tools interface plus a local
//! llama.cpp/LM Studio adapter. The wire protocol is native OpenAI tool calling,
//! which the Phase 0 benchmark proved reliable for the local Qwen model (100%
//! tool-call parse rate). Additional adapters (Ollama, cloud) implement the same
//! `Model` trait without touching the agent loop.

use std::collections::VecDeque;

use anyhow::{Result, anyhow};
use secret_store::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A tool call exactly as an OpenAI-compatible endpoint emits and accepts it.
/// `arguments` is a JSON-encoded string, not an object, per the OpenAI schema.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireToolCall {
    #[serde(default)]
    pub id: String,
    #[serde(rename = "type", default = "function_kind")]
    pub kind: String,
    pub function: WireFunction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireFunction {
    pub name: String,
    #[serde(default)]
    pub arguments: String,
}

fn function_kind() -> String {
    "function".to_owned()
}

/// One conversation message in the OpenAI chat schema. Assistant turns may carry
/// `tool_calls`; tool results are `role: "tool"` messages keyed by `tool_call_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<WireToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ChatMessage {
    /// A plain message with textual content, used for system and user turns.
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    /// An assistant turn that requests one or more tool calls.
    pub fn assistant_tool_calls(tool_calls: Vec<WireToolCall>) -> Self {
        Self {
            role: "assistant".into(),
            content: None,
            tool_calls,
            tool_call_id: None,
        }
    }

    /// The result (or rejection) of a tool call, answered to its originating id.
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }
}

/// A single assistant response: either textual content, tool calls, or both.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct AssistantTurn {
    pub content: Option<String>,
    pub tool_calls: Vec<WireToolCall>,
}

impl AssistantTurn {
    /// A final textual answer with no tool calls.
    pub fn message(content: impl Into<String>) -> Self {
        Self {
            content: Some(content.into()),
            tool_calls: Vec::new(),
        }
    }

    /// A turn that requests exactly one tool call with raw JSON-encoded arguments.
    pub fn tool_call(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            content: None,
            tool_calls: vec![WireToolCall {
                id: id.into(),
                kind: "function".into(),
                function: WireFunction {
                    name: name.into(),
                    arguments: arguments.into(),
                },
            }],
        }
    }
}

pub trait Model {
    fn complete(
        &mut self,
        messages: &[ChatMessage],
        tools: &Value,
    ) -> impl std::future::Future<Output = Result<AssistantTurn>> + Send;
}

/// A deterministic model that replays scripted turns, for tests and offline replay.
pub struct ScriptedModel {
    replies: VecDeque<AssistantTurn>,
}

impl ScriptedModel {
    pub fn new(replies: impl IntoIterator<Item = AssistantTurn>) -> Self {
        Self {
            replies: replies.into_iter().collect(),
        }
    }
}

impl Model for ScriptedModel {
    fn complete(
        &mut self,
        _messages: &[ChatMessage],
        _tools: &Value,
    ) -> impl std::future::Future<Output = Result<AssistantTurn>> + Send {
        std::future::ready(
            self.replies
                .pop_front()
                .ok_or_else(|| anyhow!("scripted model has no remaining replies")),
        )
    }
}

/// Adapter for a local llama.cpp/LM Studio OpenAI-compatible endpoint.
pub struct LlamaProvider {
    client: reqwest::Client,
    endpoint: String,
    model: String,
    temperature: f64,
}

impl LlamaProvider {
    pub fn new(endpoint: impl Into<String>, model: impl Into<String>, temperature: f64) -> Self {
        // Target a loopback endpoint, so never inherit a workstation HTTP proxy.
        Self {
            client: reqwest::ClientBuilder::new()
                .no_proxy()
                .build()
                .expect("local model HTTP client configuration is valid"),
            endpoint: endpoint.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            temperature,
        }
    }
}

/// Extract the assistant turn from an OpenAI chat-completion response. An empty
/// `content` string is normalized to `None` so a pure tool-call turn carries no text.
fn assistant_turn_from_response(response: &Value) -> Result<AssistantTurn> {
    let message = response
        .pointer("/choices/0/message")
        .ok_or_else(|| anyhow!("model response lacks choices[0].message"))?;

    let content = message
        .get("content")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);

    let tool_calls = match message.get("tool_calls") {
        Some(Value::Null) | None => Vec::new(),
        Some(value @ Value::Array(_)) => serde_json::from_value(value.clone())
            .map_err(|error| anyhow!("malformed tool_calls in model response: {error}"))?,
        Some(other) => return Err(anyhow!("tool_calls was not an array: {other}")),
    };

    if content.is_none() && tool_calls.is_empty() {
        return Err(anyhow!("model response had neither content nor tool calls"));
    }

    Ok(AssistantTurn {
        content,
        tool_calls,
    })
}

impl Model for LlamaProvider {
    fn complete(
        &mut self,
        messages: &[ChatMessage],
        tools: &Value,
    ) -> impl std::future::Future<Output = Result<AssistantTurn>> + Send {
        let endpoint = self.endpoint.clone();
        let model = self.model.clone();
        let client = self.client.clone();
        let temperature = self.temperature;
        let messages = messages.to_vec();
        let tools = tools.clone();
        async move {
            let response = client
                .post(format!("{endpoint}/v1/chat/completions"))
                .json(&serde_json::json!({
                    "model": model,
                    "messages": messages,
                    "temperature": temperature,
                    "stream": false,
                    "tools": tools,
                    "tool_choice": "auto",
                }))
                .send()
                .await?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await?;
                return Err(anyhow!("model endpoint returned HTTP {status}: {body}"));
            }

            let response = response.json::<Value>().await?;
            assistant_turn_from_response(&response)
        }
    }
}

/// Adapter for a cloud OpenAI-compatible endpoint. Same wire protocol as the local
/// provider plus bearer authentication. Selecting this provider does not by itself
/// transmit data — the router's egress approval must be cleared first (see `routing`).
pub struct CloudProvider {
    client: reqwest::Client,
    endpoint: String,
    model: String,
    api_key: SecretString,
    temperature: f64,
}

impl CloudProvider {
    pub fn new(
        endpoint: impl Into<String>,
        model: impl Into<String>,
        api_key: SecretString,
        temperature: f64,
    ) -> Self {
        Self {
            client: reqwest::Client::new(),
            endpoint: endpoint.into().trim_end_matches('/').to_owned(),
            model: model.into(),
            api_key,
            temperature,
        }
    }
}

impl Model for CloudProvider {
    fn complete(
        &mut self,
        messages: &[ChatMessage],
        tools: &Value,
    ) -> impl std::future::Future<Output = Result<AssistantTurn>> + Send {
        let endpoint = self.endpoint.clone();
        let model = self.model.clone();
        let client = self.client.clone();
        let api_key = self.api_key.clone();
        let temperature = self.temperature;
        let messages = messages.to_vec();
        let tools = tools.clone();
        async move {
            let response = client
                .post(format!("{endpoint}/v1/chat/completions"))
                .bearer_auth(api_key.expose())
                .json(&serde_json::json!({
                    "model": model,
                    "messages": messages,
                    "temperature": temperature,
                    "stream": false,
                    "tools": tools,
                    "tool_choice": "auto",
                }))
                .send()
                .await?;

            if !response.status().is_success() {
                let status = response.status();
                let body = response.text().await?;
                return Err(anyhow!("cloud endpoint returned HTTP {status}: {body}"));
            }

            let response = response.json::<Value>().await?;
            assistant_turn_from_response(&response)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::assistant_turn_from_response;
    use serde_json::json;

    #[test]
    fn reads_native_tool_calls() {
        let response = json!({
            "choices": [{ "message": {
                "content": "",
                "tool_calls": [{
                    "id": "c1", "type": "function",
                    "function": { "name": "read_file", "arguments": "{\"path\":\"a.rs\"}" }
                }]
            }}]
        });
        let turn = assistant_turn_from_response(&response).unwrap();
        assert_eq!(turn.content, None);
        assert_eq!(turn.tool_calls[0].function.name, "read_file");
    }

    #[test]
    fn reads_final_content() {
        let response = json!({ "choices": [{ "message": { "content": "done" } }] });
        let turn = assistant_turn_from_response(&response).unwrap();
        assert_eq!(turn.content.as_deref(), Some("done"));
        assert!(turn.tool_calls.is_empty());
    }
}
