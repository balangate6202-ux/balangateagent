//! SP-A AgentInterpreter runtime — the graph layer (Phase 2a).
//!
//! Implements the protocol's graph-construction + validation surface on top of
//! the pure `interpreter-protocol` contracts:
//! - [`adapter`]: `program_from_manifest` — converts the legacy untyped
//!   `agent_runtime::skill::SkillManifest` into a typed, checksummed
//!   `SkillProgram` (the legacy manifest is never polluted with interpreter
//!   fields; the dependency direction stays one-way).
//! - [`compiler`]: `DefaultSkillCompiler` — compiles a `SkillProgram` into an
//!   `ExecGraph` preserving every step field verbatim (the real DAG; the v1
//!   "flatten inputs" bug is fixed here).
//! - [`validate`]: the three protocol validators (structure / transition /
//!   authority) including the v1 RuntimeFeatures `SubAgent` reject — a `SubAgent`
//!   node fails at validation, before any run (contract A14; there is NO runtime
//!   "deferred" path).

pub mod adapter;
pub mod approval;
pub mod binder;
pub mod compiler;
pub mod evaluator;
pub mod executor;
pub mod interpreter;
pub mod locks;
pub mod policy;
pub mod recovery;
pub mod resolver;
pub mod store;
pub mod validate;

// `test_support` holds the reusable Spine/store/executor doubles + builders. It
// is compiled for the crate's own unit tests AND (via the `testing` feature) for
// the dedicated `tests/fault_injection.rs` §7 release-gate integration suite, so
// the gate reuses the exact same doubles rather than reinventing them.
#[cfg(any(test, feature = "testing"))]
pub mod test_support;
