//! SP-A AgentInterpreter protocol crate.
//!
//! The pure-contract layer for the AgentInterpreter spine: the typed control-flow
//! graph, parameter/data envelopes, prepared invocations, approval subjects,
//! budget/recovery/run/trace types and the SP-A trait surface. Implementations
//! live in `interpreter-runtime` (Phase 3+). This crate depends ONLY on
//! `agent-contracts` (+ serde/serde_json/chrono/blake3/async-trait).
//!
//! Authority: plan v3 §A1–A14 governs the corrected/added contracts; spec §2
//! provides the unchanged base shapes.

pub mod hash;

pub mod approval;
pub mod budget;
pub mod data;
pub mod graph;
pub mod invocation;
pub mod program;
pub mod recovery;
pub mod run;
pub mod trace;
pub mod traits;
