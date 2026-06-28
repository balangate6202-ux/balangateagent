//! `DefaultEvaluator` — the deterministic step result evaluator (Task 6.1,
//! contracts A8/A12).
//!
//! `evaluate(node, receipt) -> Verdict` is the bridge from a raw
//! [`ExecutionReceipt`] to a [`Verdict`] the scheduler acts on:
//!
//! - A non-`Success` outcome maps to `NeedsRecovery` with the matching
//!   [`FailureClass`]: a `SchemaViolation{detail}` → `SchemaViolation(detail)`;
//!   an `ExecutionError(e)` → `ToolError(e)`.
//! - A `Success(envelope)` is checked against the node's `postconditions`
//!   (deterministic business conditions over the output JSON). The FIRST failing
//!   condition yields `NeedsRecovery(PostconditionFailed(json_pointer))`.
//! - All postconditions pass → `Verdict::Pass(StepEvidence{ node_id, output_hash
//!   = canonical_hash(value), postconditions_passed: true })`.
//!
//! Conditions are evaluated against the output `envelope.value` at the
//! condition's `json_pointer`:
//! - `NumericMin`: the value at the pointer (as f64) ≥ `spec.value` (as f64).
//! - `NumericMax`: ≤.
//! - `Equals`: the value at the pointer `==` `spec.value`.
//! - `Exists`: the pointer resolves to a present value.
//!
//! Evaluation NEVER panics: a missing pointer (for a numeric/equals condition) or
//! a non-numeric value (for a numeric condition) is a postcondition FAILURE, not a
//! crash. `InsufficientEvidence` is reserved for explicit evidence specs (none in
//! v1); a postcondition miss is always `PostconditionFailed`.

use interpreter_protocol::graph::{ConditionKind, ConditionSpec, ExecNode};
use interpreter_protocol::hash::canonical_hash;
use interpreter_protocol::invocation::{ExecutionReceipt, NodeOutcome};
use interpreter_protocol::recovery::{FailureClass, StepEvidence, Verdict};
use interpreter_protocol::traits::Evaluator;

/// The default deterministic evaluator (Task 6.1).
#[derive(Clone, Debug, Default)]
pub struct DefaultEvaluator;

impl DefaultEvaluator {
    /// A fresh evaluator (stateless).
    pub fn new() -> Self {
        DefaultEvaluator
    }
}

impl Evaluator for DefaultEvaluator {
    fn evaluate(&self, node: &ExecNode, receipt: &ExecutionReceipt) -> Verdict {
        let envelope = match &receipt.outcome {
            NodeOutcome::SchemaViolation { detail } => {
                return Verdict::NeedsRecovery(FailureClass::SchemaViolation(detail.clone()));
            }
            NodeOutcome::ExecutionError(err) => {
                return Verdict::NeedsRecovery(FailureClass::ToolError(err.clone()));
            }
            NodeOutcome::Success(envelope) => envelope,
        };

        // Evaluate each postcondition against the output value. The first failing
        // condition short-circuits to NeedsRecovery(PostconditionFailed(pointer)).
        for spec in &node.postconditions {
            if !condition_holds(spec, &envelope.value) {
                return Verdict::NeedsRecovery(FailureClass::PostconditionFailed(
                    spec.json_pointer.clone(),
                ));
            }
        }

        // All postconditions passed → Pass with output-hash evidence. A value that
        // somehow cannot be canonicalized (e.g. an embedded float) is itself a
        // postcondition-quality failure, not a panic.
        match canonical_hash(&envelope.value) {
            Ok(output_hash) => Verdict::Pass(StepEvidence {
                node_id: node.id.clone(),
                output_hash,
                postconditions_passed: true,
            }),
            Err(_) => Verdict::NeedsRecovery(FailureClass::PostconditionFailed(
                "<output not canonicalizable>".to_string(),
            )),
        }
    }
}

/// Whether a single condition holds against the output `value`. A missing pointer
/// or a type mismatch is a FALSE (postcondition failure), never a panic.
fn condition_holds(spec: &ConditionSpec, value: &serde_json::Value) -> bool {
    match spec.kind {
        ConditionKind::Exists => value.pointer(&spec.json_pointer).is_some(),
        ConditionKind::Equals => value
            .pointer(&spec.json_pointer)
            .map(|found| found == &spec.value)
            .unwrap_or(false),
        ConditionKind::NumericMin => compare_numeric(spec, value, |actual, bound| actual >= bound),
        ConditionKind::NumericMax => compare_numeric(spec, value, |actual, bound| actual <= bound),
    }
}

/// Resolve the pointer + spec value to f64 and apply `cmp`. Any missing/non-numeric
/// operand fails the condition (returns false) rather than panicking.
fn compare_numeric(
    spec: &ConditionSpec,
    value: &serde_json::Value,
    cmp: impl Fn(f64, f64) -> bool,
) -> bool {
    let actual = value.pointer(&spec.json_pointer).and_then(as_f64);
    let bound = as_f64(&spec.value);
    match (actual, bound) {
        (Some(actual), Some(bound)) => cmp(actual, bound),
        _ => false,
    }
}

/// Numeric coercion for a JSON value (integer or float). Non-numbers → `None`.
fn as_f64(value: &serde_json::Value) -> Option<f64> {
    value.as_f64()
}

#[cfg(test)]
mod tests {
    use super::*;

    use interpreter_protocol::data::DataEnvelope;
    use interpreter_protocol::graph::{
        ExecNode, NodeCriticality, NodeKind, SideEffectClass,
    };
    use interpreter_protocol::invocation::{
        EffectState, ExecutionError, ExecutionReceipt, ExecutorIdentity, NodeOutcome,
    };
    use serde_json::json;
    use std::time::Duration;

    // ---- builders ---------------------------------------------------------

    fn node_with_postconditions(postconditions: Vec<ConditionSpec>) -> ExecNode {
        ExecNode {
            id: "n1".into(),
            kind: NodeKind::Deterministic,
            capability: vec![],
            capability_ref: Some("market.quote".into()),
            inputs: vec![],
            output_schema: json!({"type": "object"}),
            side_effect: SideEffectClass::ReadOnly,
            resource_claims: vec![],
            timeout: Duration::from_secs(30),
            criticality: NodeCriticality::Required,
            requires_approval: None,
            preconditions: vec![],
            postconditions,
            evaluator_ref: None,
        }
    }

    fn success_receipt(value: serde_json::Value) -> ExecutionReceipt {
        ExecutionReceipt {
            invocation_id: "inv-1".into(),
            executor: ExecutorIdentity::Tool {
                id: "tool.x".into(),
                version: "1".into(),
            },
            attempt: 0,
            idempotency_key: None,
            effect_state: EffectState::None,
            outcome: NodeOutcome::Success(DataEnvelope::trusted(value, vec![], vec![])),
            sub: None,
        }
    }

    fn cond(kind: ConditionKind, json_pointer: &str, value: serde_json::Value) -> ConditionSpec {
        ConditionSpec {
            kind,
            json_pointer: json_pointer.into(),
            value,
        }
    }

    // ---- tests ------------------------------------------------------------

    #[test]
    fn postcondition_met_yields_pass_with_output_hash() {
        let node = node_with_postconditions(vec![cond(
            ConditionKind::NumericMin,
            "/score",
            json!(10),
        )]);
        let value = json!({"score": 12});
        let receipt = success_receipt(value.clone());
        let verdict = DefaultEvaluator::new().evaluate(&node, &receipt);
        match verdict {
            Verdict::Pass(evidence) => {
                assert_eq!(evidence.node_id, "n1");
                assert!(evidence.postconditions_passed);
                assert_eq!(evidence.output_hash, canonical_hash(&value).unwrap());
            }
            other => panic!("expected Pass, got {other:?}"),
        }
    }

    #[test]
    fn numeric_min_below_threshold_needs_recovery_postcondition_failed() {
        let node = node_with_postconditions(vec![cond(
            ConditionKind::NumericMin,
            "/score",
            json!(10),
        )]);
        let receipt = success_receipt(json!({"score": 3}));
        let verdict = DefaultEvaluator::new().evaluate(&node, &receipt);
        assert_eq!(
            verdict,
            Verdict::NeedsRecovery(FailureClass::PostconditionFailed("/score".into()))
        );
    }

    #[test]
    fn numeric_max_above_threshold_needs_recovery() {
        let node = node_with_postconditions(vec![cond(
            ConditionKind::NumericMax,
            "/loss",
            json!(5),
        )]);
        let receipt = success_receipt(json!({"loss": 9}));
        let verdict = DefaultEvaluator::new().evaluate(&node, &receipt);
        assert_eq!(
            verdict,
            Verdict::NeedsRecovery(FailureClass::PostconditionFailed("/loss".into()))
        );
    }

    #[test]
    fn numeric_max_at_or_below_passes() {
        let node = node_with_postconditions(vec![cond(
            ConditionKind::NumericMax,
            "/loss",
            json!(5),
        )]);
        let receipt = success_receipt(json!({"loss": 5}));
        assert!(matches!(
            DefaultEvaluator::new().evaluate(&node, &receipt),
            Verdict::Pass(_)
        ));
    }

    #[test]
    fn equals_match_passes_mismatch_recovers() {
        let node = node_with_postconditions(vec![cond(
            ConditionKind::Equals,
            "/status",
            json!("ok"),
        )]);
        let pass = success_receipt(json!({"status": "ok"}));
        assert!(matches!(
            DefaultEvaluator::new().evaluate(&node, &pass),
            Verdict::Pass(_)
        ));
        let fail = success_receipt(json!({"status": "error"}));
        assert_eq!(
            DefaultEvaluator::new().evaluate(&node, &fail),
            Verdict::NeedsRecovery(FailureClass::PostconditionFailed("/status".into()))
        );
    }

    #[test]
    fn exists_present_passes_absent_recovers() {
        let node = node_with_postconditions(vec![cond(
            ConditionKind::Exists,
            "/price",
            json!(null),
        )]);
        let pass = success_receipt(json!({"price": 100}));
        assert!(matches!(
            DefaultEvaluator::new().evaluate(&node, &pass),
            Verdict::Pass(_)
        ));
        let fail = success_receipt(json!({"other": 1}));
        assert_eq!(
            DefaultEvaluator::new().evaluate(&node, &fail),
            Verdict::NeedsRecovery(FailureClass::PostconditionFailed("/price".into()))
        );
    }

    #[test]
    fn missing_pointer_for_numeric_is_postcondition_failure_not_panic() {
        let node = node_with_postconditions(vec![cond(
            ConditionKind::NumericMin,
            "/missing",
            json!(1),
        )]);
        let receipt = success_receipt(json!({"score": 5}));
        assert_eq!(
            DefaultEvaluator::new().evaluate(&node, &receipt),
            Verdict::NeedsRecovery(FailureClass::PostconditionFailed("/missing".into()))
        );
    }

    #[test]
    fn first_failing_condition_is_reported() {
        let node = node_with_postconditions(vec![
            cond(ConditionKind::Exists, "/a", json!(null)),
            cond(ConditionKind::NumericMin, "/b", json!(10)),
        ]);
        // /a exists, /b fails → /b reported.
        let receipt = success_receipt(json!({"a": 1, "b": 3}));
        assert_eq!(
            DefaultEvaluator::new().evaluate(&node, &receipt),
            Verdict::NeedsRecovery(FailureClass::PostconditionFailed("/b".into()))
        );
    }

    #[test]
    fn no_postconditions_always_passes() {
        let node = node_with_postconditions(vec![]);
        let receipt = success_receipt(json!({"anything": true}));
        assert!(matches!(
            DefaultEvaluator::new().evaluate(&node, &receipt),
            Verdict::Pass(_)
        ));
    }

    #[test]
    fn schema_violation_outcome_needs_recovery_schema_violation() {
        let node = node_with_postconditions(vec![]);
        let receipt = ExecutionReceipt {
            invocation_id: "inv".into(),
            executor: ExecutorIdentity::Tool {
                id: "t".into(),
                version: "1".into(),
            },
            attempt: 0,
            idempotency_key: None,
            effect_state: EffectState::None,
            outcome: NodeOutcome::SchemaViolation {
                detail: "missing field price".into(),
            },
            sub: None,
        };
        assert_eq!(
            DefaultEvaluator::new().evaluate(&node, &receipt),
            Verdict::NeedsRecovery(FailureClass::SchemaViolation("missing field price".into()))
        );
    }

    #[test]
    fn execution_error_outcome_needs_recovery_tool_error() {
        let node = node_with_postconditions(vec![]);
        let err = ExecutionError {
            kind: "network".into(),
            message: "timeout".into(),
            retriable: true,
        };
        let receipt = ExecutionReceipt {
            invocation_id: "inv".into(),
            executor: ExecutorIdentity::Tool {
                id: "t".into(),
                version: "1".into(),
            },
            attempt: 0,
            idempotency_key: None,
            effect_state: EffectState::None,
            outcome: NodeOutcome::ExecutionError(err.clone()),
            sub: None,
        };
        assert_eq!(
            DefaultEvaluator::new().evaluate(&node, &receipt),
            Verdict::NeedsRecovery(FailureClass::ToolError(err))
        );
    }
}
