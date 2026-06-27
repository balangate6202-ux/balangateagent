//! Agent runtime: the model gateway and the policy-gated tool-calling loop that
//! connects a model to the `agent-core` security policy. The agent can never reach a
//! tool executor for a call the policy gate denies.
//!
//! Per the architecture, the code is organised as **one core base plus capability
//! packs, compiled on demand** via cargo features:
//!
//! - **Base** (always compiled): the security/runtime kernel — model gateway, the
//!   policy-gated dispatch seam, the agent session and composite executor, prompt
//!   fragments, skills, MCP, egress scanning, routing, IPC, and configuration.
//! - **`code-pack`** (default): the developer toolset — workspace read/write executor
//!   (`apply_patch`, TOCTOU-safe), shell, and Git change-sets.
//! - **`desktop-office-pack`**: web search and the n8n workflow executor.
//! - **`autonomy-pack`** / **`collaboration-pack`**: reserved for the autonomy and
//!   multi-agent delegation packs (not yet implemented).

// --- Core base (always compiled) ---
pub mod tool_index;
pub mod adapters;
pub mod agent;
pub mod embedding;
pub mod tool_adapter;
pub mod catalog;
pub mod search_tools;
pub use search_tools::search_tools;
pub mod checkpoint;
pub mod component;
pub mod composite;
pub mod config;
pub mod control;
pub mod conversation;
pub mod kernel;
pub mod decompose;
pub mod dispatch;
pub mod intent;
pub mod egress_guard;
pub mod injection_guard;
pub mod ipc;
pub mod ipc_server;
pub mod mcp;
pub mod model;
pub mod model_runtime;
pub mod prompt;
pub mod routing;
pub mod skill;
pub mod todo;
pub mod workflow;

// --- Code Pack ---
#[cfg(feature = "code-pack")]
pub mod executor;
#[cfg(feature = "code-pack")]
pub mod git_changeset;
#[cfg(feature = "code-pack")]
pub mod shell;

// --- Desktop & Office Pack ---
#[cfg(feature = "desktop-office-pack")]
pub mod n8n_executor;
#[cfg(feature = "desktop-office-pack")]
pub mod search;

// --- Autonomy Pack ---
#[cfg(feature = "autonomy-pack")]
pub mod autonomy;

// --- Collaboration Pack ---
#[cfg(feature = "collaboration-pack")]
pub mod collaboration;
#[cfg(feature = "collaboration-pack")]
pub mod delegation;

// --- Core base re-exports ---
pub use catalog::{CapabilityCatalog, effective_tools};
pub use embedding::{Embedder, Embedding, LlamaEmbedder, ScriptedEmbedder};
pub use adapters::mcp_adapter::McpToolAdapter;
pub use adapters::native_adapter::NativeToolAdapter;
pub use tool_adapter::{DiscoveredTool, ToolAdapter, discover_all};
pub use agent::{
    AgentOutcome, AgentSession, CompletionEvidence, DispatchRecord, register_plan_control_tools,
};
pub use checkpoint::Checkpoint;
pub use component::{
    Component, ComponentKind, ComponentRegistry, ComponentSpec, ComponentView, Port,
    component_views,
};
pub use composite::{CompositeExecutor, DynToolExecutor};
pub use config::{Config, ConfigError, PermissionMode, capability_from_str};
pub use conversation::{
    COMPACT_KEEP_TOKENS, COMPACT_TRIGGER_TOKENS, ConversationStore, bound_tool_result,
    estimate_tokens, plan_compaction,
};
pub use decompose::{SubTask, assemble_report, decompose_task, structural_split};
pub use control::{BudgetLedger, TaskControl, Termination};
pub use agent_core::RiskLevel;
pub use intent::{CapabilityAxis, IntentSignal};
pub use kernel::{KernelController, RetrieveGate, ResultTransition, StepResult, ToolError};
pub use dispatch::{Dispatch, ToolExecutor, ToolRegistry, ToolSpec, dispatch_tool_call};
pub use egress_guard::{EgressDecision, SecretFinding, screen as screen_egress};
pub use injection_guard::{InjectionFinding, frame_untrusted, scan_injection};
pub use ipc::{ClientRequest, FrameDecoder, ServerEvent, encode};
#[cfg(windows)]
pub use ipc_server::serve_pipe_once;
pub use ipc_server::{serve, serve_tcp_once};
pub use mcp::{
    HttpMcpTransport, McpCapabilityCatalog, McpExecutor, McpToolSpec, McpTransport,
    StdioMcpTransport, register_mcp_tools,
};
pub use model::{
    AssistantTurn, ChatMessage, CloudProvider, LlamaProvider, Model, ScriptedModel, TokenSink,
    WireToolCall,
};
pub use model_runtime::{
    LocalModelConfig, LocalModelServer, build_args as model_server_args, wait_until_ready,
};
pub use prompt::{FragmentCategory, PromptAssembler, PromptFragment};
pub use routing::{EgressCard, ModelRouter, ProviderConfig, RouteOutcome};
pub use secret_store::{EnvSecretStore, MapSecretStore, SecretRef, SecretStore, SecretString};
pub use skill::{SkillError, SkillManifest, activate as activate_skill, compute_checksum};
pub use tool_index::{Retriever, ToolIndex};
pub use todo::{TodoItem, TodoList, TodoStatus, parse_todo_write_args};
pub use workflow::{
    ControlEntry, ControlNode, Edge, WorkflowGraph, WorkflowNode, gate_node, node_risk,
};

// --- Code Pack re-exports ---
#[cfg(feature = "code-pack")]
pub use executor::WorkspaceExecutor;
#[cfg(feature = "code-pack")]
pub use git_changeset::GitChangeSet;
#[cfg(feature = "code-pack")]
pub use shell::{ShellExecutor, rank_command};

// --- Desktop & Office Pack re-exports ---
#[cfg(feature = "desktop-office-pack")]
pub use n8n_executor::N8nExecutor;
#[cfg(feature = "desktop-office-pack")]
pub use search::{
    SearchExecutor, SearchProvider, SearchResult, TavilyProvider, WebSearch, format_citations,
};

// --- Autonomy Pack re-exports ---
#[cfg(feature = "autonomy-pack")]
pub use autonomy::{
    DecompositionError, PlanResult, PlanStep, SessionStepRunner, StepEvidence, StepOutcome,
    StepProgress, StepRunner, StepStatus, TaskPlan,
};

// --- Collaboration Pack re-exports ---
#[cfg(feature = "collaboration-pack")]
pub use collaboration::{PostError, Recipient, UntrustedMessage, WorkCirclePost, validate_post};
#[cfg(feature = "collaboration-pack")]
pub use delegation::{
    ApprovalOutcome, Budget, DelegationContext, DelegationDenied, DelegationError, DelegationGrant,
    DelegationKernel, GrantRequest, GrantStatus,
};
