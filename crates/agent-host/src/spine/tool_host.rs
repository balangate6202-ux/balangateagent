//! INT-2 — the host-backed [`ToolHost`] (plan boundary B9).
//!
//! This adapts the host's real [`CompositeExecutor`] (an `agent_runtime`
//! `ToolExecutor` routing by `(tool, action)` and returning a bare
//! `Result<Value, String>` — success value OR opaque error string, with NO
//! effect-state) into the interpreter-runtime [`ToolHost`] seam the
//! `DefaultNodeExecutor` calls. The crux is the **conservative EffectState
//! mapping (B9)**: because the executor only hands back an opaque error string, it
//! can NEVER prove that a write left nothing behind, so an ambiguous write failure
//! maps to [`EffectState::Unknown`] — never `None`. Faking `None` there would let
//! the SP-A recovery layer auto-retry a write that may have already applied.
//!
//! ## EffectState decision table (B9)
//! | tool side-effect | executor outcome              | EffectState |
//! |------------------|-------------------------------|-------------|
//! | ReadOnly/Pure    | `Ok(_)`                       | `None`      |
//! | ReadOnly/Pure    | `Err(_)` (no write possible)  | `None`      |
//! | write (Rev/Irr)  | `Ok(_)` (clear success)       | `Committed` |
//! | write (Rev/Irr)  | `Err(_)` (opaque — can't tell)| `Unknown`   |
//! | any              | pre-execution failure*        | `None`      |
//!
//! *Pre-execution = the function maps to no known tool, so nothing ran. That is the
//! ONLY failure we can prove happened before any side effect; everything else from a
//! write tool is conservatively `Unknown`.
//!
//! ## Deviations from the task sketch (verified against the real signatures)
//! - `ToolHost::invoke` takes `&[SecretMaterial]` (the Phase-4b signature). The
//!   sample tools carry no secrets, so it is accepted and IGNORED for v1 (documented
//!   below); the executor is called with the real, secret-free args.
//! - `materialize_exact` is NOT part of `ToolHost` (it lives on `SecretMaterializer`,
//!   which the `DefaultNodeExecutor` owns and calls BEFORE `invoke`). So there is no
//!   secret method to implement here — see `secret_material` handling in `invoke`.
//! - `invocation_id` is `canonical_hash(&ExecutorIdentity)` — the EXACT scheme the
//!   runtime's `execute()` uses (`executor.rs`), so a `Started` event the runtime
//!   logs pairs with the `Finished` receipt this host returns in
//!   `RunStore::recover_effect_state`.

use std::collections::BTreeMap;

use async_trait::async_trait;

use agent_runtime::{ToolExecutor, ToolSpec};
use interpreter_protocol::data::{DataEnvelope, Provenance, ProvenanceKind};
use interpreter_protocol::graph::SideEffectClass;
use interpreter_protocol::hash::canonical_hash;
use interpreter_protocol::invocation::{
    EffectState, ExecutionError, ExecutionReceipt, ExecutorIdentity, NodeOutcome,
    PreparedInvocation,
};
use interpreter_protocol::traits::SecretMaterial;
use interpreter_runtime::executor::ToolHost;

use crate::spine::catalog::metadata_for;

/// One routing entry: how to reach a tool function on the `CompositeExecutor` plus
/// the conservative side-effect class that drives the B9 EffectState mapping.
#[derive(Clone, Debug)]
struct ToolRoute {
    /// `CompositeExecutor` routing key (e.g. "fs", "shell").
    tool: String,
    /// The action within that executor (e.g. "read", "patch").
    action: String,
    /// Declared side-effect class (from the INT-1 catalog `metadata_for`).
    side_effect: SideEffectClass,
}

/// The host-backed [`ToolHost`]: routes a `PreparedInvocation` to the real
/// `CompositeExecutor` and maps the bare `Result<Value, String>` to a receipt with
/// conservative EffectState (B9).
pub struct HostToolHost<E: ToolExecutor + Send + Sync> {
    executor: E,
    /// `function_name → ToolRoute`. Built from the host registry's `ToolSpec`s, so a
    /// function the registry does not know is genuinely absent (⇒ pre-execution
    /// failure, EffectState::None, `tool_present` false).
    routes: BTreeMap<String, ToolRoute>,
    /// The host's `(policy_epoch, authority_epoch)` TOCTOU anchors. Fixed/config for
    /// v1 (single-machine host with a static registry); the resolver/policy stamp
    /// these at prepare and `revalidate` re-reads them via `epochs()`.
    epochs: (u64, u64),
}

impl<E: ToolExecutor + Send + Sync> HostToolHost<E> {
    /// Build a host tool host from the executor, the host registry's tool specs
    /// (which carry the `(tool, action)` routing pair), and the host epochs.
    ///
    /// The side-effect class for each function comes from the INT-1 catalog
    /// [`metadata_for`] so the EffectState mapping is driven by the tool's DECLARED
    /// side-effect (B4/B5), not guessed at the call site.
    pub fn new(executor: E, specs: &[ToolSpec], epochs: (u64, u64)) -> Self {
        let routes = specs
            .iter()
            .map(|spec| {
                let meta = metadata_for(spec);
                (
                    spec.function_name.clone(),
                    ToolRoute {
                        tool: spec.tool.clone(),
                        action: spec.action.clone(),
                        side_effect: meta.side_effect,
                    },
                )
            })
            .collect();
        Self {
            executor,
            routes,
            epochs,
        }
    }

    /// The function name an `ExecutorTarget::Tool` carries. The catalog keys tools by
    /// `tool_id == function_name` (see `metadata_for`), so the prepared invocation's
    /// `ExecutorIdentity::Tool { id, .. }` `id` IS the function name.
    fn function_name<'a>(executor: &'a ExecutorIdentity) -> Option<&'a str> {
        match executor {
            ExecutorIdentity::Tool { id, .. } => Some(id.as_str()),
            _ => None,
        }
    }

    /// Look up the route for a prepared invocation's executor target.
    fn route_for(&self, identity: &ExecutorIdentity) -> Option<&ToolRoute> {
        Self::function_name(identity).and_then(|name| self.routes.get(name))
    }
}

/// The `ExecutorIdentity` carried by the receipt, derived from the prepared target.
/// This MUST mirror `DefaultNodeExecutor::identity_of` so the receipt's identity (and
/// therefore its `invocation_id`) matches what the runtime computed for the
/// `InvocationStarted` event.
fn identity_of(inv: &PreparedInvocation) -> ExecutorIdentity {
    use interpreter_protocol::invocation::ExecutorTarget;
    match &inv.executor {
        ExecutorTarget::Tool(tool) => ExecutorIdentity::Tool {
            id: tool.id.clone(),
            version: tool.version.clone(),
        },
        ExecutorTarget::Model(model) => ExecutorIdentity::Model {
            provider: model.provider.clone(),
            model: model.model.clone(),
            config_hash: model.config_hash.clone(),
        },
        ExecutorTarget::SubAgent(profile) => ExecutorIdentity::SubAgent {
            child_run_id: profile.profile_id.clone(),
        },
    }
}

/// Strip reserved `__`-prefixed keys from the prepared args before calling the
/// executor. The runtime injects `__output_schema` / `__input_trust` / `__input_taint`
/// / `__param_trust` for Semantic nodes; those are EXECUTION METADATA, never real
/// tool parameters, and must not be forwarded to a tool. A non-object args value is
/// passed through verbatim (no keys to strip).
fn strip_reserved_keys(args: &serde_json::Value) -> serde_json::Value {
    match args {
        serde_json::Value::Object(map) => {
            let cleaned: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .filter(|(key, _)| !key.starts_with("__"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            serde_json::Value::Object(cleaned)
        }
        other => other.clone(),
    }
}

/// Whether a side-effect class denotes a tool that can mutate state outside the
/// process (a "write"). Only `ReadOnly`/`Pure` cannot — those map to `None` on both
/// success and failure.
fn is_write(side_effect: SideEffectClass) -> bool {
    matches!(
        side_effect,
        SideEffectClass::Reversible | SideEffectClass::Irreversible
    )
}

/// Wrap a successful executor value in a `DataEnvelope` (the Success payload). Tool
/// output is `Untrusted` by default (a tool reads the outside world) — but the
/// sample fs tools return host-local structured data; we conservatively mark it
/// `Untrusted` so downstream taint rules stay closed. Provenance records the tool.
fn success_envelope(value: serde_json::Value, identity: &ExecutorIdentity) -> DataEnvelope {
    let source_id = match identity {
        ExecutorIdentity::Tool { id, .. } => id.clone(),
        ExecutorIdentity::Model { model, .. } => model.clone(),
        ExecutorIdentity::SubAgent { child_run_id } => child_run_id.clone(),
    };
    let content_hash = canonical_hash(&value).unwrap_or_default();
    DataEnvelope::user(
        value,
        vec![Provenance {
            source_kind: ProvenanceKind::Tool,
            source_id,
            produced_at: chrono::Utc::now(),
            content_hash,
        }],
    )
}

#[async_trait]
impl<E: ToolExecutor + Send + Sync> ToolHost for HostToolHost<E> {
    async fn invoke(
        &self,
        inv: &PreparedInvocation,
        _secret_material: &[SecretMaterial],
    ) -> ExecutionReceipt {
        let identity = identity_of(inv);
        // The pairing key MUST match what the STORE logs for `InvocationStarted`:
        // `RunStore::commit_invocation_start` (store.rs) sets
        // `invocation_id = canonical_hash(&prepared.identity)` — the LOGICAL
        // `InvocationIdentity` (run/graph/node/generation), NOT the ExecutorIdentity —
        // and `recover_effect_state` pairs Started↔Finished on that exact value. So we
        // hash `inv.identity` here. (Note: the built-in `DefaultNodeExecutor::execute`
        // currently hashes the ExecutorIdentity instead, which is a latent mismatch
        // with the store; we follow the STORE, which is the recovery authority.)
        let invocation_id = canonical_hash(&inv.identity).unwrap_or_default();

        // The receipt builder closure keeps idempotency_key/executor/attempt/sub
        // consistent across every return path.
        let receipt = |effect_state: EffectState, outcome: NodeOutcome| ExecutionReceipt {
            invocation_id: invocation_id.clone(),
            executor: identity.clone(),
            // `attempt` is informational on the receipt; the runtime convention sets it
            // to 0 (the prepared invocation carries no attempt — that lives on the
            // PrepareRequest). Technical retries reuse the same idempotency_key.
            attempt: 0,
            idempotency_key: inv.idempotency_key.clone(),
            effect_state,
            outcome,
            sub: None,
        };

        // (1) Resolve the function → route. An unknown function is a PRE-EXECUTION
        // failure: nothing ran, so EffectState::None is provably correct (B9).
        let Some(route) = self.route_for(&identity) else {
            let name = Self::function_name(&identity)
                .unwrap_or("<non-tool executor>")
                .to_string();
            return receipt(
                EffectState::None,
                NodeOutcome::ExecutionError(ExecutionError {
                    kind: "unknown_tool".to_string(),
                    message: format!("no host tool routes function {name:?}"),
                    retriable: false,
                }),
            );
        };

        // (2) Build the real call parameters: the prepared args with every reserved
        // `__`-prefixed key removed (those are Semantic execution metadata, never
        // tool params).
        let parameters = strip_reserved_keys(&inv.normalized_args);

        // (3) Call the executor → bare Result<Value, String> (no effect-state).
        let outcome = self
            .executor
            .execute(&route.tool, &route.action, &parameters)
            .await;

        // (4) Map to a receipt with conservative EffectState (B9).
        let writes = is_write(route.side_effect);
        match outcome {
            Ok(value) => {
                // A clear success: a write committed; a read had no effect.
                let effect_state = if writes {
                    EffectState::Committed
                } else {
                    EffectState::None
                };
                receipt(
                    effect_state,
                    NodeOutcome::Success(success_envelope(value, &identity)),
                )
            }
            Err(message) => {
                // The executor returns only an opaque string — it CANNOT prove a write
                // left nothing behind. A write failure is therefore Unknown (never
                // None: that would license an auto-retry of a possibly-applied write).
                // A read-only failure provably wrote nothing ⇒ None.
                let effect_state = if writes {
                    EffectState::Unknown
                } else {
                    EffectState::None
                };
                receipt(
                    effect_state,
                    NodeOutcome::ExecutionError(ExecutionError {
                        kind: "tool".to_string(),
                        message,
                        // A write whose effect is Unknown must NOT be silently retried;
                        // recovery decides. A read-only failure is safely retriable.
                        retriable: !writes,
                    }),
                )
            }
        }
    }

    async fn epochs(&self) -> (u64, u64) {
        self.epochs
    }

    async fn tool_present(&self, executor: &ExecutorIdentity) -> bool {
        self.route_for(executor).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use interpreter_protocol::approval::{
        EffectivePolicyDecision, PolicyDecision, PolicySources,
    };
    use interpreter_protocol::graph::ResolvedResourceClaim;
    use interpreter_protocol::invocation::{
        InvocationIdentity, ToolIdentity,
    };
    use interpreter_protocol::invocation::ExecutorTarget;
    use interpreter_protocol::traits::{CapabilityGrant, GrantEvidence};
    use serde_json::{json, Value};

    use crate::registry::build_registry;

    // ---- A scripted executor double -------------------------------------
    //
    // Records the parameters it was called with (so we can assert reserved keys are
    // stripped) and returns a scripted Ok/Err.

    struct ScriptedExecutor {
        result: Result<Value, String>,
        seen_params: Arc<Mutex<Option<Value>>>,
        seen_route: Arc<Mutex<Option<(String, String)>>>,
    }

    impl ScriptedExecutor {
        fn ok(value: Value) -> Self {
            Self {
                result: Ok(value),
                seen_params: Arc::new(Mutex::new(None)),
                seen_route: Arc::new(Mutex::new(None)),
            }
        }
        fn err(message: &str) -> Self {
            Self {
                result: Err(message.to_string()),
                seen_params: Arc::new(Mutex::new(None)),
                seen_route: Arc::new(Mutex::new(None)),
            }
        }
    }

    impl ToolExecutor for ScriptedExecutor {
        fn execute(
            &self,
            tool: &str,
            action: &str,
            parameters: &Value,
        ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
            *self.seen_params.lock().unwrap() = Some(parameters.clone());
            *self.seen_route.lock().unwrap() = Some((tool.to_string(), action.to_string()));
            std::future::ready(self.result.clone())
        }
    }

    // ---- Prepared invocation builder ------------------------------------

    fn specs() -> Vec<ToolSpec> {
        build_registry(".").iter().cloned().collect()
    }

    /// A minimal `PreparedInvocation` targeting `function_name` with the given args.
    /// Only the fields the tool host reads (executor, normalized_args,
    /// idempotency_key, identity.execution_generation) are meaningful; the rest are
    /// inert placeholders so the struct is well-formed.
    fn prepared(function_name: &str, args: Value) -> PreparedInvocation {
        let target = ExecutorTarget::Tool(ToolIdentity {
            id: function_name.to_string(),
            version: "1".to_string(),
        });
        let grant = CapabilityGrant {
            target: target.clone(),
            axes: vec![],
            evidence: GrantEvidence {
                system_hash: "s".into(),
                tenant_hash: "t".into(),
                user_hash: "u".into(),
                skill_hash: "k".into(),
                delegation_hash: "d".into(),
                environment_hash: "e".into(),
            },
        };
        let decision = EffectivePolicyDecision {
            sources: PolicySources {
                skill: PolicyDecision::Allow,
                system: PolicyDecision::Allow,
                tenant: PolicyDecision::Allow,
                user: PolicyDecision::Allow,
                tool: PolicyDecision::Allow,
                environment: PolicyDecision::Allow,
                taint: PolicyDecision::Allow,
            },
            final_decision: PolicyDecision::Allow,
            effective_approval: None,
        };
        let now = chrono::Utc::now();
        PreparedInvocation {
            identity: InvocationIdentity {
                run_id: "run-1".into(),
                graph_revision: 1,
                node_id: "n1".into(),
                execution_generation: 0,
            },
            executor: target,
            normalized_args: args,
            normalized_args_hash: "h".into(),
            grant,
            capability_grant_hash: "g".into(),
            policy_decision: decision,
            policy_hash: "p".into(),
            resolved_resource_claims: Vec::<ResolvedResourceClaim>::new(),
            idempotency_key: None,
            approval_subject: None,
            prepared_at: now,
            expires_at: now + chrono::Duration::seconds(300),
            policy_epoch: 1,
            authority_epoch: 1,
            prepared_hash: "ph".into(),
        }
    }

    fn host(executor: ScriptedExecutor) -> HostToolHost<ScriptedExecutor> {
        HostToolHost::new(executor, &specs(), (1, 1))
    }

    // ====================================================================
    // B9 EffectState mapping
    // ====================================================================

    #[tokio::test]
    async fn readonly_ok_is_success_with_effect_state_none() {
        let exec = ScriptedExecutor::ok(json!({"content": "hello"}));
        let seen = exec.seen_params.clone();
        let host = host(exec);
        let inv = prepared("read_file", json!({"path": "a.rs"}));

        let receipt = host.invoke(&inv, &[]).await;

        assert_eq!(receipt.effect_state, EffectState::None);
        match receipt.outcome {
            NodeOutcome::Success(env) => {
                // The executor's value flows into the DataEnvelope.
                assert_eq!(env.value, json!({"content": "hello"}));
            }
            other => panic!("expected Success, got {other:?}"),
        }
        // It actually routed to the executor (fs.read).
        assert_eq!(seen.lock().unwrap().clone(), Some(json!({"path": "a.rs"})));
    }

    #[tokio::test]
    async fn readonly_err_is_execution_error_with_effect_state_none() {
        let host = host(ScriptedExecutor::err("file not found"));
        let inv = prepared("read_file", json!({"path": "missing.rs"}));

        let receipt = host.invoke(&inv, &[]).await;

        // A read-only failure provably wrote nothing.
        assert_eq!(receipt.effect_state, EffectState::None);
        match receipt.outcome {
            NodeOutcome::ExecutionError(err) => {
                assert_eq!(err.message, "file not found");
                assert!(err.retriable, "read-only failure is safely retriable");
            }
            other => panic!("expected ExecutionError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn write_ok_is_success_with_effect_state_committed() {
        let exec = ScriptedExecutor::ok(json!({"applied": true}));
        let route = exec.seen_route.clone();
        let host = host(exec);
        let inv = prepared(
            "apply_patch",
            json!({"path": "a.rs", "expected": "x", "replacement": "y"}),
        );

        let receipt = host.invoke(&inv, &[]).await;

        // A clear write success commits.
        assert_eq!(receipt.effect_state, EffectState::Committed);
        assert!(matches!(receipt.outcome, NodeOutcome::Success(_)));
        // Routed to fs.patch.
        assert_eq!(
            route.lock().unwrap().clone(),
            Some(("fs".to_string(), "patch".to_string()))
        );
    }

    #[tokio::test]
    async fn write_err_opaque_is_effect_state_unknown_not_none() {
        // The KEY B9 test: an opaque write failure must be Unknown, never None.
        let host = host(ScriptedExecutor::err("io error mid-write"));
        let inv = prepared(
            "apply_patch",
            json!({"path": "a.rs", "expected": "x", "replacement": "y"}),
        );

        let receipt = host.invoke(&inv, &[]).await;

        assert_eq!(
            receipt.effect_state,
            EffectState::Unknown,
            "ambiguous write failure must be Unknown, never None"
        );
        assert_ne!(receipt.effect_state, EffectState::None);
        match receipt.outcome {
            NodeOutcome::ExecutionError(err) => {
                assert_eq!(err.message, "io error mid-write");
                assert!(
                    !err.retriable,
                    "an Unknown write must not be auto-retried"
                );
            }
            other => panic!("expected ExecutionError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn run_shell_err_opaque_is_effect_state_unknown() {
        // run_shell is also a non-ReadOnly write ⇒ opaque failure is Unknown.
        let host = host(ScriptedExecutor::err("command lost"));
        let inv = prepared("run_shell", json!({"command": "echo hi"}));

        let receipt = host.invoke(&inv, &[]).await;

        assert_eq!(receipt.effect_state, EffectState::Unknown);
    }

    // ====================================================================
    // Reserved-key stripping
    // ====================================================================

    #[tokio::test]
    async fn reserved_double_underscore_keys_stripped_before_executor() {
        let exec = ScriptedExecutor::ok(json!({"content": "x"}));
        let seen = exec.seen_params.clone();
        let host = host(exec);
        let inv = prepared(
            "read_file",
            json!({
                "path": "a.rs",
                "__output_schema": {"type": "object"},
                "__input_trust": "Untrusted",
                "__input_taint": [],
                "__param_trust": {"path": "Trusted"}
            }),
        );

        let _ = host.invoke(&inv, &[]).await;

        // The executor saw ONLY the real param, none of the reserved keys.
        let params = seen.lock().unwrap().clone().unwrap();
        assert_eq!(params, json!({"path": "a.rs"}));
        let obj = params.as_object().unwrap();
        assert!(obj.keys().all(|k| !k.starts_with("__")));
    }

    // ====================================================================
    // Unknown function / presence
    // ====================================================================

    #[tokio::test]
    async fn unknown_function_is_pre_execution_failure_effect_state_none() {
        let host = host(ScriptedExecutor::err("should not be called"));
        let inv = prepared("delete_everything", json!({}));

        let receipt = host.invoke(&inv, &[]).await;

        // Nothing ran ⇒ provably no effect.
        assert_eq!(receipt.effect_state, EffectState::None);
        match receipt.outcome {
            NodeOutcome::ExecutionError(err) => {
                assert_eq!(err.kind, "unknown_tool");
                assert!(!err.retriable);
            }
            other => panic!("expected ExecutionError, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn tool_present_tracks_the_registry() {
        let host = host(ScriptedExecutor::ok(json!({})));
        let known = ExecutorIdentity::Tool {
            id: "apply_patch".into(),
            version: "1".into(),
        };
        let unknown = ExecutorIdentity::Tool {
            id: "delete_everything".into(),
            version: "1".into(),
        };
        assert!(host.tool_present(&known).await);
        assert!(!host.tool_present(&unknown).await);
        // A non-tool executor is never present on a ToolHost.
        let model = ExecutorIdentity::Model {
            provider: "local".into(),
            model: "llama".into(),
            config_hash: "cfg".into(),
        };
        assert!(!host.tool_present(&model).await);
    }

    #[tokio::test]
    async fn epochs_returns_the_configured_anchors() {
        let host = HostToolHost::new(ScriptedExecutor::ok(json!({})), &specs(), (7, 9));
        assert_eq!(host.epochs().await, (7, 9));
    }

    // ====================================================================
    // invocation_id scheme matches the runtime (recover_effect_state pairs up)
    // ====================================================================

    #[tokio::test]
    async fn invocation_id_pairs_with_the_store_started_event() {
        let host = host(ScriptedExecutor::ok(json!({"content": "x"})));
        let inv = prepared("read_file", json!({"path": "a.rs"}));

        let receipt = host.invoke(&inv, &[]).await;

        // The store logs InvocationStarted with canonical_hash(&prepared.identity)
        // (store.rs::invocation_id_of), and recover_effect_state pairs Started↔Finished
        // on that value. Our receipt's invocation_id must equal it so the pairing works.
        let expected = canonical_hash(&inv.identity).unwrap();
        assert_eq!(receipt.invocation_id, expected);
        assert_eq!(receipt.executor, identity_of(&inv));
    }
}
