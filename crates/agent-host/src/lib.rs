//! Library surface for the agent host. Exposes the SP-A Spine integration
//! (`spine`) so the wiring is unit- AND integration-testable and reusable by the
//! future IPC path (Phase B), not locked inside `main.rs` (plan boundary B1).
//!
//! `main.rs` is a thin shell that selects a run mode and delegates into this lib.

pub mod registry;
pub mod spine;
