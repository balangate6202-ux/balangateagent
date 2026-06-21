//! Agent runtime: the model gateway and the policy-gated tool-calling loop that
//! connects a model to the `agent-core` security policy. The agent can never reach
//! a tool executor for a call the policy gate denies.

pub mod agent;
pub mod composite;
pub mod config;
pub mod dispatch;
pub mod egress_guard;
pub mod executor;
pub mod git_changeset;
pub mod ipc;
pub mod ipc_server;
pub mod mcp;
pub mod model;
pub mod n8n_executor;
pub mod prompt;
pub mod routing;
pub mod search;
pub mod shell;
pub mod skill;

pub use agent::{AgentOutcome, AgentSession, DispatchRecord};
pub use composite::{CompositeExecutor, DynToolExecutor};
pub use config::{Config, ConfigError, PermissionMode, capability_from_str};
pub use dispatch::{Dispatch, ToolExecutor, ToolRegistry, ToolSpec, dispatch_tool_call};
pub use egress_guard::{EgressDecision, SecretFinding, screen as screen_egress};
pub use executor::WorkspaceExecutor;
pub use git_changeset::GitChangeSet;
pub use ipc::{ClientRequest, FrameDecoder, ServerEvent, encode};
pub use ipc_server::{serve, serve_tcp_once};
pub use mcp::{McpCapabilityCatalog, McpExecutor, McpToolSpec, McpTransport, register_mcp_tools};
pub use model::{
    AssistantTurn, ChatMessage, CloudProvider, LlamaProvider, Model, ScriptedModel, WireToolCall,
};
pub use n8n_executor::N8nExecutor;
pub use prompt::{FragmentCategory, PromptAssembler, PromptFragment};
pub use routing::{EgressCard, ModelRouter, ProviderConfig, RouteOutcome};
pub use search::{
    SearchExecutor, SearchProvider, SearchResult, TavilyProvider, WebSearch, format_citations,
};
pub use secret_store::{EnvSecretStore, MapSecretStore, SecretRef, SecretStore, SecretString};
pub use shell::{ShellExecutor, rank_command};
pub use skill::{SkillError, SkillManifest, activate as activate_skill, compute_checksum};
