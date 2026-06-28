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
//! - [`model_host`] (INT-3): the host-backed [`ModelHost`] over the real local
//!   Llama model (B8 real identity + B10 health check).
//!
//! - [`service`] (INT-4): [`service::SpineService`] — the single seam that composes
//!   the whole Spine over the REAL host backends (B1) and IS the skill-execution path
//!   (B2), shared by the CLI (INT-5) now and the IPC path (Phase B) later.
//!
//! Later INT tasks add `cli`.

pub mod catalog;
pub mod cli;
pub mod model_host;
pub mod service;
pub mod tool_host;

/// The host's `(policy_epoch, authority_epoch)` TOCTOU anchors. Single-machine host
/// with a static registry/model config, so these are fixed for v1. Both the
/// [`tool_host::HostToolHost`] and [`model_host::HostModelHost`] report THIS pair via
/// `epochs()` so the `DefaultNodeExecutor`'s revalidate sees one consistent epoch
/// space regardless of which backend resolved a node (a Tool node and a Model node in
/// the same run must agree, else a Model node would spuriously fail TOCTOU).
pub const HOST_EPOCHS: (u64, u64) = (1, 1);
