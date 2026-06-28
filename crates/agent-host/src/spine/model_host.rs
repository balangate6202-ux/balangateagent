//! INT-3 — the host-backed [`ModelHost`] over the real local Llama model (plan
//! boundaries B8 + B10).
//!
//! This adapts the host's real [`LlamaProvider`] (an `agent_runtime` [`Model`]
//! speaking native OpenAI chat-completions) into the interpreter-runtime
//! [`ModelHost`] seam the `DefaultNodeExecutor` calls for Semantic nodes.
//!
//! ## B8 — real identity, derived from `agent.toml`
//! The `ExecutorIdentity::Model { provider, model, config_hash }` is built from the
//! configured DEFAULT provider, never hardcoded. The `config_hash` is a
//! [`canonical_hash`] over the EXACT inputs that change the model's behaviour:
//! `endpoint`, `model`, `temperature`, and `system_prompt`. Change any of those and
//! the identity changes — so a prepared invocation bound to one model config will not
//! silently execute against a different one (TOCTOU at the identity level).
//!
//! Note `canonical_hash` rejects floats outright (no `f64` in a hashed payload), so
//! the temperature is hashed via a fixed-precision STRING representation (stable,
//! lossless for our 1-decimal config values) rather than as a raw float.
//!
//! ## Division of labour with `execute_model` (schema validation)
//! The `DefaultNodeExecutor::execute_model` is the validator: it calls
//! `ModelHost::complete`, then runs `schema_validate(output_schema, value)` itself and
//! drives the budgeted retry on a `SchemaViolation`. So this `ModelHost` does NOT
//! validate the returned JSON against the schema — it faithfully calls the model and
//! returns the model's raw JSON (`Ok(value)`) or a transport/parse error (`Err`). The
//! schema is still RENDERED into the prompt as an instruction (best-effort steering),
//! but we never assume the local model honours it; the executor is the authority.
//!
//! ## B10 — health check, no hardcoded endpoint
//! [`HostModelHost::health_check`] (and `model_present`) probe the CONFIGURED endpoint
//! (`GET {endpoint}/v1/models`) — the same loopback endpoint the completion path POSTs
//! to. There is no hardcoded port anywhere; the endpoint comes only from the config.
//! The probe returns an error / `false` when the endpoint is unreachable. The adapter
//! BUILDS without the model running (construction does no I/O); only an actual run (or
//! an explicit health check) needs the server.
//!
//! ## Deviations from the task sketch (verified against the real signatures)
//! - `agent_runtime::Model::complete` takes `&mut self` (and is `impl Future`, not
//!   `async_trait`). `ModelHost::complete` is `&self`. We bridge by holding the
//!   provider behind a `tokio::sync::Mutex` and locking it for the single completion
//!   call — there is no shared mutable state beyond the HTTP client, so contention is
//!   just serialization of in-flight completions on one host model (acceptable; the
//!   local model serves one request at a time anyway).
//! - The provider exposes no `endpoint()` accessor, so we keep our own copy of the
//!   endpoint (from config) for the health probe. It is the SAME string passed to
//!   `LlamaProvider::new`, so the probe targets exactly the completion endpoint.

use async_trait::async_trait;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;

use agent_runtime::config::{Config, ProviderEntry, ProviderKindConfig};
use agent_runtime::{ChatMessage, LlamaProvider, Model};
use interpreter_protocol::hash::canonical_hash;
use interpreter_protocol::invocation::ExecutorIdentity;
use interpreter_runtime::executor::ModelHost;

use crate::spine::HOST_EPOCHS;

/// The default low temperature for deterministic step execution — mirrors the value
/// the host's `build_session` uses for the agent loop (`main.rs`). A Semantic step
/// wants stable, near-greedy output, not creative sampling.
const STEP_EXECUTOR_TEMPERATURE: f64 = 0.1;

/// The system instruction framing a Semantic step: the model is a deterministic step
/// executor that must return ONLY JSON conforming to the given schema. Documented as a
/// constant so it participates in the identity (`config_hash`) — changing the framing
/// changes the model's effective behaviour and therefore its identity.
const STEP_EXECUTOR_SYSTEM_PROMPT: &str =
    "You are a deterministic step executor. Return ONLY JSON conforming to the given \
     schema. Do not include any prose, explanation, or markdown fences — output the \
     raw JSON value only.";

/// The exact inputs that determine the model's behaviour, hashed into `config_hash`
/// (B8). Hashed as a struct (canonical, field-order independent). `temperature` is a
/// STRING because `canonical_hash` forbids floats in a hashed payload.
#[derive(Serialize)]
struct ModelConfigDigest<'a> {
    endpoint: &'a str,
    model: &'a str,
    /// Fixed-precision decimal text of the temperature (floats are not hashable).
    temperature: String,
    system_prompt: &'a str,
}

/// Compute the B8 `config_hash` over (endpoint, model, temperature, system_prompt).
/// Pure + deterministic — testable without any network.
fn compute_config_hash(
    endpoint: &str,
    model: &str,
    temperature: f64,
    system_prompt: &str,
) -> Result<String, String> {
    let digest = ModelConfigDigest {
        endpoint,
        model,
        // {:.6} gives a stable, lossless rendering for our config-scale values and
        // never emits a bare integer (so 0.1 and 0.10 collide intentionally, while
        // 0.1 vs 0.2 differ).
        temperature: format!("{temperature:.6}"),
        system_prompt,
    };
    canonical_hash(&digest).map_err(|e| format!("config hash: {e}"))
}

/// The host-backed [`ModelHost`]: drives the real [`LlamaProvider`] for Semantic
/// nodes and reports a B8 real identity derived from `agent.toml`.
pub struct HostModelHost {
    /// The real provider, behind a `Mutex` because `Model::complete` needs `&mut self`
    /// while the `ModelHost::complete` seam is `&self`.
    provider: Mutex<LlamaProvider>,
    /// The B8 identity: `Model { provider, model, config_hash }`, all from config.
    identity: ExecutorIdentity,
    /// The configured endpoint (copy of what `LlamaProvider::new` got) — used by the
    /// B10 health probe. No hardcoded port; this is the config value.
    endpoint: String,
    /// The system instruction prepended to every Semantic completion. Part of the
    /// identity (`config_hash`).
    system_prompt: String,
    /// A short-timeout, no-proxy HTTP client for the loopback health probe. Separate
    /// from the provider's generous-timeout completion client so an unreachable
    /// endpoint fails fast instead of waiting out the completion timeout.
    probe: reqwest::Client,
}

impl HostModelHost {
    /// Build the model host from the host config. Picks the DEFAULT provider (which
    /// must be Local, exactly like `build_session`), constructs the `LlamaProvider`
    /// from the provider's endpoint + model, and derives the B8 identity. Does NO
    /// network I/O — the adapter builds without the model running.
    pub fn from_config(config: &Config) -> Result<Self, String> {
        let provider_entry = default_local_provider(config)?;
        Self::from_provider_entry(provider_entry, STEP_EXECUTOR_SYSTEM_PROMPT.to_string())
    }

    /// Build from an explicit provider entry + system prompt. Factored out so tests can
    /// supply a synthetic local provider entry without a full `Config`.
    pub fn from_provider_entry(
        provider_entry: &ProviderEntry,
        system_prompt: String,
    ) -> Result<Self, String> {
        let endpoint = provider_entry.endpoint.clone();
        let model_name = provider_entry.model.clone();
        let temperature = STEP_EXECUTOR_TEMPERATURE;

        let config_hash =
            compute_config_hash(&endpoint, &model_name, temperature, &system_prompt)?;

        let identity = ExecutorIdentity::Model {
            // The protocol identity's `provider` is the provider's stable id from
            // config (e.g. "qwen-local"), so two configs pointing the same model at
            // different endpoints/ids stay distinguishable.
            provider: provider_entry.id.clone(),
            model: model_name.clone(),
            config_hash,
        };

        let provider = LlamaProvider::new(&endpoint, &model_name, temperature);

        let probe = reqwest::ClientBuilder::new()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .map_err(|e| format!("probe client build: {e}"))?;

        Ok(Self {
            provider: Mutex::new(provider),
            identity,
            endpoint,
            system_prompt,
            probe,
        })
    }

    /// B10 health check: probe the CONFIGURED endpoint for reachability. Targets
    /// `GET {endpoint}/v1/models` (an OpenAI-compatible liveness endpoint served by
    /// llama.cpp / LM Studio next to `/v1/chat/completions`). Returns `Err` if the
    /// endpoint is unreachable or answers non-success — without requiring a live model
    /// for the adapter to have been BUILT. The CLI (INT-5) calls this before a run.
    pub async fn health_check(&self) -> Result<(), String> {
        let url = format!("{}/v1/models", self.endpoint);
        let response = self
            .probe
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("model endpoint unreachable at {url}: {e}"))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!(
                "model endpoint {url} returned HTTP {}",
                response.status()
            ))
        }
    }

    /// Build the chat messages for a Semantic completion: a SYSTEM turn carrying the
    /// step-executor framing plus the schema rendered as an instruction, and a USER
    /// turn carrying the already-built (taint-isolated, by the executor) prompt. The
    /// schema is steering only — the executor is the schema authority.
    fn build_messages(&self, prompt: &str, output_schema: &Value) -> Vec<ChatMessage> {
        let schema_text = serde_json::to_string(output_schema).unwrap_or_else(|_| "{}".to_string());
        let system = format!(
            "{}\nReturn JSON matching this schema: {}",
            self.system_prompt, schema_text
        );
        vec![
            ChatMessage::new("system", system),
            ChatMessage::new("user", prompt.to_string()),
        ]
    }
}

/// Pick the configured DEFAULT provider and require it to be Local (B8 — the model
/// comes from config; the host MVP only backs a local default, exactly like
/// `build_session`).
fn default_local_provider(config: &Config) -> Result<&ProviderEntry, String> {
    let provider = config
        .model
        .providers
        .iter()
        .find(|p| p.id == config.model.default)
        // `Config::validate` already guarantees this, but we do not panic on the
        // build path — return an error instead.
        .ok_or_else(|| {
            format!(
                "default model {:?} is not among the configured providers",
                config.model.default
            )
        })?;
    if provider.kind != ProviderKindConfig::Local {
        return Err(
            "agent-host MVP supports a local default provider; configure a local model".to_string(),
        );
    }
    Ok(provider)
}

/// Parse the model's assistant text into a JSON value. The model SHOULD return raw
/// JSON (the system prompt asks for it), but local models often wrap output in a
/// triple-backtick fenced block (`json ...`) — so we strip a single leading/trailing
/// markdown fence before parsing. A value that still does not parse is an `Err` (the
/// executor surfaces it as a retriable model error; a malformed-but-parseable
/// non-conforming value is the executor's `SchemaViolation` path, not ours).
fn parse_model_json(content: &str) -> Result<Value, String> {
    let trimmed = strip_code_fence(content.trim());
    serde_json::from_str::<Value>(trimmed)
        .map_err(|e| format!("model did not return parseable JSON: {e}"))
}

/// Strip a single surrounding triple-backtick fence (optionally tagged ```json) from
/// `text`, returning the inner body. If there is no complete fence, returns `text`
/// unchanged.
fn strip_code_fence(text: &str) -> &str {
    let Some(after_open) = text.strip_prefix("```") else {
        return text;
    };
    // Drop an optional language tag on the opening fence line.
    let body = match after_open.split_once('\n') {
        Some((_lang_line, rest)) => rest,
        None => return text,
    };
    // Drop the closing fence (the last ``` and anything after it on its line).
    match body.rfind("```") {
        Some(close) => body[..close].trim_matches('\n'),
        None => text,
    }
}

#[async_trait]
impl ModelHost for HostModelHost {
    async fn complete(
        &self,
        prompt: &str,
        output_schema: &Value,
    ) -> Result<Value, String> {
        let messages = self.build_messages(prompt, output_schema);
        // No tools for a Semantic step — it returns a JSON value, not a tool call.
        let no_tools = serde_json::json!([]);
        let turn = {
            let mut provider = self.provider.lock().await;
            provider
                .complete(&messages, &no_tools)
                .await
                .map_err(|e| format!("model completion failed: {e}"))?
        };
        // The Semantic step's answer is the assistant text content. A pure tool-call
        // turn (no content) cannot be a step result — surface that as an error so the
        // executor retries rather than the runtime panicking.
        let content = turn
            .content
            .ok_or_else(|| "model returned no text content for a JSON step".to_string())?;
        // Faithfully return the model's JSON. Schema validation is the executor's job
        // (execute_model runs `schema_validate` + drives the budgeted retry).
        parse_model_json(&content)
    }

    fn identity(&self) -> ExecutorIdentity {
        self.identity.clone()
    }

    async fn epochs(&self) -> (u64, u64) {
        // Shared with the tool host so a Tool node and a Model node in the same run
        // agree on the epoch space at revalidate time.
        HOST_EPOCHS
    }

    async fn model_present(&self, _executor: &ExecutorIdentity) -> bool {
        // Lightweight reachability of the configured endpoint — the same probe the
        // CLI runs via `health_check`. Unreachable ⇒ not present (no panic, no
        // hardcoded port). `revalidate` calls this to fail closed if the model went
        // away between prepare and execute.
        self.health_check().await.is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_runtime::config::Config;

    // A config whose default points at a local provider on a DEFINITELY-CLOSED port,
    // so the health-probe failure path is exercised without a live server.
    const CLOSED_PORT_CONFIG: &str = r#"
[workspace]
root = "."
[model]
default = "qwen-local"
[[model.providers]]
id = "qwen-local"
kind = "local"
endpoint = "http://127.0.0.1:1"
model = "qwen/qwen3-test"
"#;

    fn closed_port_config() -> Config {
        Config::from_toml(CLOSED_PORT_CONFIG).expect("sample config parses")
    }

    fn host_on_closed_port() -> HostModelHost {
        HostModelHost::from_config(&closed_port_config()).expect("builds without a live model")
    }

    // ====================================================================
    // B8 — identity comes from Config (no hardcoded values)
    // ====================================================================

    #[test]
    fn identity_is_model_with_provider_and_model_from_config() {
        let host = host_on_closed_port();
        match host.identity() {
            ExecutorIdentity::Model {
                provider,
                model,
                config_hash,
            } => {
                // Straight from agent.toml — not hardcoded.
                assert_eq!(provider, "qwen-local");
                assert_eq!(model, "qwen/qwen3-test");
                assert_eq!(config_hash.len(), 64, "config_hash is a 64-hex blake3 digest");
            }
            other => panic!("expected Model identity, got {other:?}"),
        }
    }

    // ====================================================================
    // B8 — config_hash incorporates endpoint+model+params+system_prompt and
    // changes when ANY of them changes.
    // ====================================================================

    #[test]
    fn config_hash_changes_with_each_input() {
        let base = compute_config_hash("http://127.0.0.1:1234", "m", 0.1, "sys").unwrap();

        let diff_endpoint =
            compute_config_hash("http://127.0.0.1:9999", "m", 0.1, "sys").unwrap();
        let diff_model = compute_config_hash("http://127.0.0.1:1234", "m2", 0.1, "sys").unwrap();
        let diff_temp = compute_config_hash("http://127.0.0.1:1234", "m", 0.7, "sys").unwrap();
        let diff_prompt =
            compute_config_hash("http://127.0.0.1:1234", "m", 0.1, "other sys").unwrap();

        assert_ne!(base, diff_endpoint, "endpoint changes the hash");
        assert_ne!(base, diff_model, "model changes the hash");
        assert_ne!(base, diff_temp, "temperature changes the hash");
        assert_ne!(base, diff_prompt, "system_prompt changes the hash");
    }

    #[test]
    fn config_hash_is_stable_for_identical_inputs() {
        let a = compute_config_hash("http://127.0.0.1:1234", "m", 0.1, "sys").unwrap();
        let b = compute_config_hash("http://127.0.0.1:1234", "m", 0.1, "sys").unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn endpoint_and_model_come_from_config_not_a_hardcoded_port() {
        // The endpoint used for the probe URL is the config endpoint verbatim.
        let host = host_on_closed_port();
        assert_eq!(host.endpoint, "http://127.0.0.1:1");
    }

    // ====================================================================
    // B8 — only a Local default provider is backed (mirrors build_session).
    // ====================================================================

    #[test]
    fn rejects_cloud_default_provider() {
        let cloud = r#"
[workspace]
root = "."
[model]
default = "openai"
[[model.providers]]
id = "openai"
kind = "cloud"
endpoint = "https://api.openai.com"
model = "gpt-x"
api_key_ref = "OPENAI_API_KEY"
"#;
        let config = Config::from_toml(cloud).unwrap();
        let err = match HostModelHost::from_config(&config) {
            Err(err) => err,
            Ok(_) => panic!("expected a cloud-default rejection, got a built host"),
        };
        assert!(err.contains("local"), "cloud default is rejected: {err}");
    }

    // ====================================================================
    // Prompt assembly — system framing + schema instruction + prompt as user.
    // ====================================================================

    #[test]
    fn build_messages_has_system_framing_schema_and_user_prompt() {
        let host = host_on_closed_port();
        let schema = serde_json::json!({"type": "object", "required": ["answer"]});
        let messages = host.build_messages("SUMMARIZE THIS", &schema);

        assert_eq!(messages.len(), 2);

        // (1) system turn: framing + the schema rendered as an instruction.
        assert_eq!(messages[0].role, "system");
        let system = messages[0].content.as_deref().unwrap();
        assert!(system.contains("deterministic step executor"));
        assert!(
            system.contains("Return JSON matching this schema:"),
            "schema is rendered as an instruction"
        );
        assert!(system.contains("\"required\""), "the schema text is included");

        // (2) user turn: the executor-built prompt verbatim.
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[1].content.as_deref(), Some("SUMMARIZE THIS"));
    }

    // ====================================================================
    // JSON parse helper — valid JSON ⇒ Ok; non-JSON ⇒ Err; fenced ⇒ unwrapped.
    // ====================================================================

    #[test]
    fn parses_plain_json_object() {
        let value = parse_model_json(r#"{"answer": 42}"#).unwrap();
        assert_eq!(value, serde_json::json!({"answer": 42}));
    }

    #[test]
    fn parses_json_wrapped_in_a_markdown_fence() {
        let fenced = "```json\n{\"answer\": 42}\n```";
        let value = parse_model_json(fenced).unwrap();
        assert_eq!(value, serde_json::json!({"answer": 42}));
    }

    #[test]
    fn parses_json_wrapped_in_a_bare_fence() {
        let fenced = "```\n[1, 2, 3]\n```";
        let value = parse_model_json(fenced).unwrap();
        assert_eq!(value, serde_json::json!([1, 2, 3]));
    }

    #[test]
    fn non_json_text_is_an_error() {
        let err = parse_model_json("I cannot do that, Dave.").unwrap_err();
        assert!(err.contains("parseable JSON"), "got: {err}");
    }

    // ====================================================================
    // B10 — health_check / model_present fail cleanly against an unreachable
    // endpoint, WITHOUT a live model.
    // ====================================================================

    #[tokio::test]
    async fn health_check_fails_cleanly_against_unreachable_endpoint() {
        let host = host_on_closed_port();
        let result = host.health_check().await;
        assert!(result.is_err(), "a closed port is not reachable");
        let err = result.unwrap_err();
        assert!(
            err.contains("unreachable") || err.contains("HTTP"),
            "clean failure message, got: {err}"
        );
    }

    #[tokio::test]
    async fn model_present_is_false_against_unreachable_endpoint() {
        let host = host_on_closed_port();
        let identity = host.identity();
        assert!(
            !host.model_present(&identity).await,
            "an unreachable model is not present"
        );
    }

    #[tokio::test]
    async fn epochs_match_the_shared_host_anchors() {
        let host = host_on_closed_port();
        assert_eq!(host.epochs().await, HOST_EPOCHS);
    }
}
