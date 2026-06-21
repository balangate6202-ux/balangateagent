//! Runtime configuration. Per the design spec, model and provider endpoints — and the
//! permission policy — are configuration values, not compiled assumptions. This module
//! parses a TOML config and maps it onto the runtime types (`ProviderConfig`, capability
//! catalogs, secret references), so the same binary serves different setups without a
//! rebuild. Secrets are referenced by id (`*_ref`), never inlined.

use std::collections::HashMap;

use agent_core::{ConnectorCapability, ProviderKind};
use secret_store::SecretRef;
use serde::Deserialize;

use crate::routing::ProviderConfig;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("failed to parse config: {0}")]
    Parse(String),
    #[error("default model {0:?} is not among the configured providers")]
    UnknownDefaultModel(String),
    #[error("unknown capability {0:?} (expected read_only, local_write, external, or unknown)")]
    UnknownCapability(String),
    #[error("no model providers configured")]
    NoProviders,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    pub workspace: WorkspaceConfig,
    pub model: ModelConfig,
    #[serde(default)]
    pub policy: PolicyConfig,
    #[serde(default)]
    pub n8n: Option<N8nConfig>,
    #[serde(default)]
    pub mcp: McpConfig,
    #[serde(default)]
    pub search: SearchConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceConfig {
    pub root: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelConfig {
    pub default: String,
    #[serde(default)]
    pub providers: Vec<ProviderEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProviderEntry {
    pub id: String,
    pub kind: ProviderKindConfig,
    pub endpoint: String,
    pub model: String,
    #[serde(default)]
    pub api_key_ref: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKindConfig {
    Local,
    Cloud,
}

impl From<ProviderKindConfig> for ProviderKind {
    fn from(kind: ProviderKindConfig) -> Self {
        match kind {
            ProviderKindConfig::Local => ProviderKind::Local,
            ProviderKindConfig::Cloud => ProviderKind::Cloud,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub enum PermissionMode {
    #[serde(rename = "allow")]
    Allow,
    #[serde(rename = "ask")]
    Ask,
    #[serde(rename = "deny")]
    Deny,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PolicyConfig {
    #[serde(default = "ask")]
    pub file: PermissionMode,
    #[serde(default = "ask")]
    pub shell: PermissionMode,
    #[serde(default = "allow")]
    pub network: PermissionMode,
}

fn ask() -> PermissionMode {
    PermissionMode::Ask
}
fn allow() -> PermissionMode {
    PermissionMode::Allow
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            file: PermissionMode::Ask,
            shell: PermissionMode::Ask,
            network: PermissionMode::Allow,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct N8nConfig {
    pub base_url: String,
    #[serde(default)]
    pub api_key_ref: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct McpConfig {
    #[serde(default)]
    pub servers: Vec<McpServerEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpServerEntry {
    pub id: String,
    #[serde(default)]
    pub tools: Vec<McpToolEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct McpToolEntry {
    pub name: String,
    pub capability: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SearchConfig {
    #[serde(default)]
    pub providers: Vec<SearchProviderEntry>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SearchProviderEntry {
    pub kind: String,
    #[serde(default)]
    pub api_key_ref: Option<String>,
}

/// Map a capability string to a `ConnectorCapability`. "unknown" yields `None`, which
/// the policy gate escalates to approval.
pub fn capability_from_str(value: &str) -> Result<Option<ConnectorCapability>, ConfigError> {
    match value {
        "read_only" => Ok(Some(ConnectorCapability::read_only())),
        "local_write" => Ok(Some(ConnectorCapability {
            declared_read_only: false,
            has_external_side_effect: false,
        })),
        "external" => Ok(Some(ConnectorCapability {
            declared_read_only: false,
            has_external_side_effect: true,
        })),
        "unknown" => Ok(None),
        other => Err(ConfigError::UnknownCapability(other.to_owned())),
    }
}

impl Config {
    pub fn from_toml(source: &str) -> Result<Self, ConfigError> {
        let config: Config =
            toml::from_str(source).map_err(|e| ConfigError::Parse(e.to_string()))?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        if self.model.providers.is_empty() {
            return Err(ConfigError::NoProviders);
        }
        if !self
            .model
            .providers
            .iter()
            .any(|p| p.id == self.model.default)
        {
            return Err(ConfigError::UnknownDefaultModel(self.model.default.clone()));
        }
        for server in &self.mcp.servers {
            for tool in &server.tools {
                capability_from_str(&tool.capability)?;
            }
        }
        Ok(())
    }

    /// Model providers as routing entries for `ModelRouter`.
    pub fn provider_configs(&self) -> Vec<ProviderConfig> {
        self.model
            .providers
            .iter()
            .map(|p| ProviderConfig {
                id: p.id.clone(),
                kind: p.kind.into(),
                model_id: p.model.clone(),
            })
            .collect()
    }

    /// The capability catalog for one MCP server, for `register_mcp_tools`.
    pub fn mcp_catalog(&self, server_id: &str) -> HashMap<String, ConnectorCapability> {
        let mut catalog = HashMap::new();
        if let Some(server) = self.mcp.servers.iter().find(|s| s.id == server_id) {
            for tool in &server.tools {
                if let Ok(Some(cap)) = capability_from_str(&tool.capability) {
                    catalog.insert(tool.name.clone(), cap);
                }
            }
        }
        catalog
    }

    /// The n8n API key reference, if configured.
    pub fn n8n_key_ref(&self) -> Option<SecretRef> {
        self.n8n
            .as_ref()
            .and_then(|n| n.api_key_ref.as_ref())
            .map(SecretRef::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[workspace]
root = "."

[model]
default = "qwen-local"
[[model.providers]]
id = "qwen-local"
kind = "local"
endpoint = "http://127.0.0.1:1234"
model = "qwen/qwen3.6-35b-a3b"
[[model.providers]]
id = "openai"
kind = "cloud"
endpoint = "https://api.openai.com"
model = "gpt-x"
api_key_ref = "OPENAI_API_KEY"

[policy]
file = "ask"
shell = "ask"
network = "allow"

[n8n]
base_url = "http://localhost:5678"
api_key_ref = "N8N_API_KEY"

[[mcp.servers]]
id = "mcp:weather"
[[mcp.servers.tools]]
name = "get_forecast"
capability = "read_only"
[[mcp.servers.tools]]
name = "post_alert"
capability = "external"

[[search.providers]]
kind = "tavily"
api_key_ref = "TAVILY_API_KEY"
"#;

    #[test]
    fn parses_a_full_config() {
        let config = Config::from_toml(SAMPLE).unwrap();
        assert_eq!(config.workspace.root, ".");
        assert_eq!(config.model.default, "qwen-local");
        assert_eq!(config.model.providers.len(), 2);
        assert_eq!(
            config.n8n.as_ref().unwrap().base_url,
            "http://localhost:5678"
        );
        assert_eq!(config.search.providers[0].kind, "tavily");
    }

    #[test]
    fn maps_provider_configs_and_mcp_catalog() {
        let config = Config::from_toml(SAMPLE).unwrap();
        let providers = config.provider_configs();
        assert_eq!(providers.len(), 2);
        assert_eq!(providers[0].id, "qwen-local");
        assert_eq!(providers[0].kind, ProviderKind::Local);

        let catalog = config.mcp_catalog("mcp:weather");
        // get_forecast is read-only; post_alert is external (both catalogued).
        assert_eq!(
            catalog.get("get_forecast"),
            Some(&ConnectorCapability::read_only())
        );
        assert!(catalog.get("post_alert").unwrap().has_external_side_effect);
    }

    #[test]
    fn rejects_default_model_not_in_providers() {
        let bad = r#"
[workspace]
root = "."
[model]
default = "missing"
[[model.providers]]
id = "qwen-local"
kind = "local"
endpoint = "http://127.0.0.1:1234"
model = "q"
"#;
        assert_eq!(
            Config::from_toml(bad).unwrap_err(),
            ConfigError::UnknownDefaultModel("missing".into())
        );
    }

    #[test]
    fn rejects_unknown_capability() {
        let bad = r#"
[workspace]
root = "."
[model]
default = "q"
[[model.providers]]
id = "q"
kind = "local"
endpoint = "e"
model = "m"
[[mcp.servers]]
id = "mcp:x"
[[mcp.servers.tools]]
name = "t"
capability = "superuser"
"#;
        assert_eq!(
            Config::from_toml(bad).unwrap_err(),
            ConfigError::UnknownCapability("superuser".into())
        );
    }

    #[test]
    fn defaults_apply_when_policy_is_omitted() {
        let minimal = r#"
[workspace]
root = "."
[model]
default = "q"
[[model.providers]]
id = "q"
kind = "local"
endpoint = "e"
model = "m"
"#;
        let config = Config::from_toml(minimal).unwrap();
        assert!(matches!(config.policy.network, PermissionMode::Allow));
        assert!(matches!(config.policy.shell, PermissionMode::Ask));
        assert!(config.n8n.is_none());
    }
}
