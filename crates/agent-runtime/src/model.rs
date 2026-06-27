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

/// A sink for streamed assistant tokens. Cheap to clone and `Send + Sync`, so it moves
/// freely into a model's async body. A sink with no channel (`TokenSink::none()`) drops
/// every token, so non-streaming callers pay nothing.
#[derive(Clone, Default)]
pub struct TokenSink {
    content: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    reasoning: Option<tokio::sync::mpsc::UnboundedSender<String>>,
}

impl TokenSink {
    /// A sink that discards tokens (the default for callers that do not stream).
    pub fn none() -> Self {
        Self::default()
    }

    /// A live content sink and the receiver that drains its tokens.
    pub fn channel() -> (Self, tokio::sync::mpsc::UnboundedReceiver<String>) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        (Self { content: Some(tx), reasoning: None }, rx)
    }

    /// Separate content + reasoning channels — for a live "thinking" display. Reasoning
    /// (Qwen3.x `reasoning_content`) is streamed on its own channel and never mixed into the
    /// answer. Returns (sink, content_rx, reasoning_rx).
    pub fn channel_with_reasoning() -> (
        Self,
        tokio::sync::mpsc::UnboundedReceiver<String>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    ) {
        let (ctx, crx) = tokio::sync::mpsc::unbounded_channel();
        let (rtx, rrx) = tokio::sync::mpsc::unbounded_channel();
        (Self { content: Some(ctx), reasoning: Some(rtx) }, crx, rrx)
    }

    /// Emit one answer fragment. A closed or absent channel silently drops it — token
    /// streaming is best-effort UX, never a correctness path.
    pub fn emit(&self, token: &str) {
        if let Some(tx) = &self.content {
            let _ = tx.send(token.to_owned());
        }
    }

    /// Emit one reasoning (thinking) fragment; best-effort, dropped if no reasoning channel.
    pub fn emit_reasoning(&self, token: &str) {
        if let Some(tx) = &self.reasoning {
            let _ = tx.send(token.to_owned());
        }
    }
}

pub trait Model {
    fn complete(
        &mut self,
        messages: &[ChatMessage],
        tools: &Value,
    ) -> impl std::future::Future<Output = Result<AssistantTurn>> + Send;

    /// Like `complete`, but emits the assistant's text to `sink` as it is produced. The
    /// network adapters stream server-side (SSE); a non-streaming model can fulfil this by
    /// chunking its finished content (see `emit_chunked`). The returned turn is identical
    /// to `complete`'s.
    fn complete_streaming(
        &mut self,
        messages: &[ChatMessage],
        tools: &Value,
        sink: TokenSink,
    ) -> impl std::future::Future<Output = Result<AssistantTurn>> + Send;
}

/// Emit a finished text body to `sink` as a sequence of whitespace-aligned token
/// fragments whose concatenation is exactly the input — for models that produce a whole
/// turn rather than a server-side token stream.
pub(crate) fn emit_chunked(content: &str, sink: &TokenSink) {
    for token in content.split_inclusive(' ') {
        sink.emit(token);
    }
}

/// Accumulates an OpenAI streaming chat completion from its `delta` chunks: content
/// fragments are appended (and emitted to the sink as they arrive), and tool-call
/// fragments are reassembled by index into whole `WireToolCall`s.
#[derive(Default)]
struct StreamAccumulator {
    content: String,
    tool_calls: Vec<WireToolCall>,
}

impl StreamAccumulator {
    fn apply(&mut self, delta: &Value, sink: &TokenSink) {
        if let Some(text) = delta.get("content").and_then(Value::as_str)
            && !text.is_empty()
        {
            self.content.push_str(text);
            sink.emit(text);
        }
        // Reasoning (Qwen3.x thinking) is streamed for a live "thinking" display only —
        // never appended to `content` (it is not the answer).
        if let Some(text) = delta.get("reasoning_content").and_then(Value::as_str)
            && !text.is_empty()
        {
            sink.emit_reasoning(text);
        }
        let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) else {
            return;
        };
        for call in calls {
            let index = call.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            while self.tool_calls.len() <= index {
                self.tool_calls.push(WireToolCall {
                    id: String::new(),
                    kind: "function".into(),
                    function: WireFunction {
                        name: String::new(),
                        arguments: String::new(),
                    },
                });
            }
            let slot = &mut self.tool_calls[index];
            if let Some(id) = call.get("id").and_then(Value::as_str)
                && !id.is_empty()
            {
                slot.id = id.to_owned();
            }
            if let Some(function) = call.get("function") {
                if let Some(name) = function.get("name").and_then(Value::as_str) {
                    slot.function.name.push_str(name);
                }
                if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                    slot.function.arguments.push_str(arguments);
                }
            }
        }
    }

    fn into_turn(self) -> Result<AssistantTurn> {
        // A thinking-only stream (reasoning but no content/tool calls) is not an error — the
        // agent loop nudges the model to finalize (matches the non-streaming path).
        let content = (!self.content.is_empty()).then_some(self.content);
        Ok(AssistantTurn {
            content,
            tool_calls: self.tool_calls,
        })
    }
}

/// Drive an OpenAI-compatible SSE `chat/completions` stream to completion: read the
/// response body incrementally, parse each `data:` line as a delta, and accumulate.
async fn stream_completion(response: reqwest::Response, sink: &TokenSink) -> Result<AssistantTurn> {
    let mut response = response;
    let mut accumulator = StreamAccumulator::default();
    let mut buffer: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        buffer.extend_from_slice(&chunk);
        while let Some(newline) = buffer.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=newline).collect();
            let line = String::from_utf8_lossy(&line[..line.len() - 1]);
            let Some(data) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(event) = serde_json::from_str::<Value>(data)
                && let Some(delta) = event.pointer("/choices/0/delta")
            {
                accumulator.apply(delta, sink);
            }
        }
    }
    accumulator.into_turn()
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

    fn complete_streaming(
        &mut self,
        _messages: &[ChatMessage],
        _tools: &Value,
        sink: TokenSink,
    ) -> impl std::future::Future<Output = Result<AssistantTurn>> + Send {
        // Pop before the async block so the future owns the reply (no `&mut self`
        // captured) and is therefore unconditionally `Send`.
        let reply = self.replies.pop_front();
        async move {
            let turn = reply.ok_or_else(|| anyhow!("scripted model has no remaining replies"))?;
            if let Some(content) = &turn.content {
                emit_chunked(content, &sink);
            }
            Ok(turn)
        }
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
                // Generous per-request cap: a 35B generating a long report can take minutes, so
                // only a truly hung generation (10+ min) errors out instead of hanging forever.
                .timeout(std::time::Duration::from_secs(600))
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

    // Only the real `content` is the answer. `reasoning_content` (Qwen3.x thinking) is NOT
    // surfaced — it's internal; a thinking-only turn yields `None`, which the agent loop turns
    // into an auto-continue ("give the final answer") rather than dumping raw reasoning.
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

    // An empty turn (no content, no tool calls) is not an error here — the agent loop nudges
    // the model to produce a final answer (bounded retries).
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

    fn complete_streaming(
        &mut self,
        messages: &[ChatMessage],
        tools: &Value,
        sink: TokenSink,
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
                    "stream": true,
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
            stream_completion(response, &sink).await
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

    fn complete_streaming(
        &mut self,
        messages: &[ChatMessage],
        tools: &Value,
        sink: TokenSink,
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
                    "stream": true,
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
            stream_completion(response, &sink).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    #[test]
    fn accumulator_reassembles_streamed_content_and_emits_each_fragment() {
        let (sink, mut rx) = TokenSink::channel();
        let mut acc = StreamAccumulator::default();
        acc.apply(&json!({"content": "hel"}), &sink);
        acc.apply(&json!({"content": "lo"}), &sink);
        let turn = acc.into_turn().unwrap();
        assert_eq!(turn.content.as_deref(), Some("hello"));
        assert!(turn.tool_calls.is_empty());
        // Each non-empty content delta was emitted to the sink, in order.
        assert_eq!(rx.try_recv().unwrap(), "hel");
        assert_eq!(rx.try_recv().unwrap(), "lo");
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn accumulator_reassembles_tool_call_fragments_by_index() {
        let sink = TokenSink::none();
        let mut acc = StreamAccumulator::default();
        // A tool call streamed across three deltas: id+name, then argument fragments.
        acc.apply(
            &json!({"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_file"}}]}),
            &sink,
        );
        acc.apply(
            &json!({"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]}),
            &sink,
        );
        acc.apply(
            &json!({"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}),
            &sink,
        );
        let turn = acc.into_turn().unwrap();
        assert!(turn.content.is_none());
        assert_eq!(turn.tool_calls.len(), 1);
        assert_eq!(turn.tool_calls[0].id, "c1");
        assert_eq!(turn.tool_calls[0].function.name, "read_file");
        assert_eq!(turn.tool_calls[0].function.arguments, r#"{"path":"a.rs"}"#);
    }

    #[tokio::test]
    async fn default_streaming_chunks_the_completion_and_preserves_the_text() {
        let mut model = ScriptedModel::new(vec![AssistantTurn::message("hello streamed world")]);
        let (sink, mut rx) = TokenSink::channel();
        let turn = model
            .complete_streaming(&[], &json!([]), sink)
            .await
            .unwrap();
        assert_eq!(turn.content.as_deref(), Some("hello streamed world"));
        let mut tokens = Vec::new();
        while let Ok(token) = rx.try_recv() {
            tokens.push(token);
        }
        assert!(tokens.len() > 1, "content was streamed as multiple tokens");
        assert_eq!(tokens.concat(), "hello streamed world");
    }
}
