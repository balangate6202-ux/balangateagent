//! SP-A AgentInterpreter protocol crate.
//!
//! Phase 0 only ships the canonical hashing primitive (`hash`). Further protocol
//! modules (approval subjects, capability grants, idempotency keys, prepared
//! invocations) are added in later phases.

pub mod hash;
