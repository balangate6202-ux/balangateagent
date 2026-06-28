//! SP-A Spine integration for the agent host (plan SP-INT).
//!
//! This module hosts the wiring that lets the real `agent-host` drive a Skill
//! through the SP-A Spine with real backends. It is built incrementally by the
//! INT-* tasks; only the pieces landed so far are wired here.
//!
//! - [`catalog`] (INT-1): `SpineToolMetadata` security catalog (B5), the
//!   conservative SideEffect/SinkClass mapping for the host's tool registry (B4),
//!   the six-scope `ResolutionContext` builder (B3), and the protocol
//!   `ExecutorCatalog` impl the resolver consumes.
//!
//! Later INT tasks add `tool_host`, `model_host`, `service`, and `cli`.

pub mod catalog;
pub mod tool_host;
