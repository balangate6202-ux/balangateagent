//! The three SP-A graph validators (Task 3.4) — structure / transition / authority.
//!
//! These implement the protocol traits `GraphValidator`, `GraphTransitionValidator`
//! and `PolicyValidator`. Note the ACTUAL protocol `GraphError` variant names
//! differ from the task sketch; the mapping used here is:
//!   - UnsupportedNodeKind   -> `GraphError::UnsupportedNodeKind`
//!   - SemanticNotPure       -> `GraphError::SemanticWithSideEffect`
//!   - DanglingInput         -> `GraphError::DanglingBinding`
//!   - CriticalityViolation  -> `GraphError::CriticalityDependency`
//!   - Cycle                 -> `GraphError::Cycle`
//!
//! The SubAgent reject lives HERE (structure validation), before any run — v1
//! `RuntimeFeatures.supported_node_kinds = {Deterministic, Semantic}`, so a
//! SubAgent node fails `validate_structure`. There is NO runtime "deferred" path
//! (contract A14).

use std::collections::{BTreeMap, BTreeSet};

use interpreter_protocol::graph::{
    ExecGraph, ExecNode, InputSource, NodeCriticality, NodeKind, NodeState, SideEffectClass,
};
use interpreter_protocol::run::{RunSnapshot, RuntimeFeatures};
use interpreter_protocol::traits::{
    AuthorityEnvelope, GraphError, GraphTransitionValidator, GraphValidator, PolicyError,
    PolicyValidator, TransitionError,
};

// ---------------------------------------------------------------------------
// StructureValidator
// ---------------------------------------------------------------------------

/// Structural soundness of a freshly compiled `ExecGraph` (contract A14/A2).
#[derive(Clone, Debug, Default)]
pub struct StructureValidator;

/// A Node-source binding's upstream id and whether the binding is "hard"
/// (required AND no default) — i.e. its absence/failure breaks a Required node.
struct NodeDep<'a> {
    upstream_id: &'a str,
    hard: bool,
}

/// Collect the Node-sourced dependencies of a node (with the hard/soft flag).
fn node_deps(node: &ExecNode) -> Vec<NodeDep<'_>> {
    node.inputs
        .iter()
        .filter_map(|binding| match &binding.source {
            InputSource::Node { node_id, .. } => Some(NodeDep {
                upstream_id: node_id.as_str(),
                // "required input" per plan §A/0.0-3: required == true AND no default.
                hard: binding.required && binding.default.is_none(),
            }),
            _ => None,
        })
        .collect()
}

impl GraphValidator for StructureValidator {
    fn validate_structure(
        &self,
        graph: &ExecGraph,
        features: &RuntimeFeatures,
    ) -> Result<(), GraphError> {
        // Index nodes by id for existence + criticality lookups.
        let by_id: BTreeMap<&str, &ExecNode> =
            graph.nodes.iter().map(|n| (n.id.as_str(), n)).collect();

        for node in &graph.nodes {
            // 1. Node kind must be supported (SubAgent rejected in v1).
            if !features.supported_node_kinds.contains(&node.kind) {
                return Err(GraphError::UnsupportedNodeKind(node.kind));
            }

            // 2. Semantic nodes must be Pure (model fill, no side effects).
            if node.kind == NodeKind::Semantic && node.side_effect != SideEffectClass::Pure {
                return Err(GraphError::SemanticWithSideEffect(node.id.clone()));
            }

            // 2b. Reserved-key guard (defense-in-depth): a binding's `as_param` must
            //     not start with `__`. The Semantic executor stashes reserved
            //     execution metadata (`__output_schema`/`__input_trust`/
            //     `__input_taint`/`__param_trust`) under `__`-prefixed keys in
            //     `normalized_args`; a user binding to such a name could shadow or
            //     forge that metadata. Reject at structure validation, before any run.
            for binding in &node.inputs {
                if binding.as_param.starts_with("__") {
                    return Err(GraphError::DanglingBinding {
                        node_id: node.id.clone(),
                        detail: format!(
                            "reserved parameter name: `as_param` may not start with '__' \
                             (got '{}')",
                            binding.as_param
                        ),
                    });
                }
            }

            // 3. Every Node-sourced input must reference an existing node.
            for dep in node_deps(node) {
                if !by_id.contains_key(dep.upstream_id) {
                    return Err(GraphError::DanglingBinding {
                        node_id: node.id.clone(),
                        detail: format!("input references unknown node '{}'", dep.upstream_id),
                    });
                }
            }

            // 4. Criticality<->dependency (corrected rule, plan §A/0.0-3): a
            //    Required node's HARD inputs (required, no default) must come from
            //    a Required upstream. An optional/defaulted binding MAY depend on
            //    an Optional upstream.
            if node.criticality == NodeCriticality::Required {
                for dep in node_deps(node).into_iter().filter(|d| d.hard) {
                    if let Some(upstream) = by_id.get(dep.upstream_id) {
                        if upstream.criticality == NodeCriticality::Optional {
                            return Err(GraphError::CriticalityDependency {
                                node_id: node.id.clone(),
                                detail: format!(
                                    "required node depends (hard) on optional node '{}'",
                                    dep.upstream_id
                                ),
                            });
                        }
                    }
                }
            }
        }

        // 5. No cycles over Node-source edges (DFS with a recursion stack).
        detect_cycle(graph, &by_id)?;

        Ok(())
    }
}

/// DFS cycle detection over Node-source edges (edge: node -> its upstream dep).
fn detect_cycle(
    graph: &ExecGraph,
    by_id: &BTreeMap<&str, &ExecNode>,
) -> Result<(), GraphError> {
    #[derive(Clone, Copy, PartialEq)]
    enum Mark {
        Visiting,
        Done,
    }
    let mut marks: BTreeMap<&str, Mark> = BTreeMap::new();

    // Iterative DFS so deep graphs cannot overflow the stack.
    for start in graph.nodes.iter().map(|n| n.id.as_str()) {
        if marks.contains_key(start) {
            continue;
        }
        // Stack of (node, next-dep-index).
        let mut stack: Vec<(&str, usize)> = vec![(start, 0)];
        marks.insert(start, Mark::Visiting);
        while let Some((current, idx)) = stack.last().copied() {
            let deps: Vec<&str> = by_id
                .get(current)
                .map(|n| node_deps(n).into_iter().map(|d| d.upstream_id).collect())
                .unwrap_or_default();
            if idx < deps.len() {
                stack.last_mut().unwrap().1 += 1;
                let next = deps[idx];
                match marks.get(next) {
                    Some(Mark::Visiting) => {
                        return Err(GraphError::Cycle(format!(
                            "cycle detected at node '{next}'"
                        )));
                    }
                    Some(Mark::Done) => {}
                    None => {
                        marks.insert(next, Mark::Visiting);
                        stack.push((next, 0));
                    }
                }
            } else {
                marks.insert(current, Mark::Done);
                stack.pop();
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// TransitionValidator
// ---------------------------------------------------------------------------

/// Validates a candidate graph against the current run state (minimal v1:
/// monotonic revision + Done-node preservation; full GraphPatch deferred).
#[derive(Clone, Debug, Default)]
pub struct TransitionValidator;

impl GraphTransitionValidator for TransitionValidator {
    fn validate_transition(
        &self,
        current: &RunSnapshot,
        candidate: &ExecGraph,
    ) -> Result<(), TransitionError> {
        // Candidate must strictly advance the revision.
        if candidate.revision <= current.graph_revision {
            return Err(TransitionError::BaseMismatch);
        }

        // Any node that is Done in the snapshot must still exist in the candidate.
        let candidate_ids: BTreeSet<&str> =
            candidate.nodes.iter().map(|n| n.id.as_str()).collect();
        for (node_id, state) in &current.node_states {
            if *state == NodeState::Done && !candidate_ids.contains(node_id.as_str()) {
                return Err(TransitionError::MutatesDone(node_id.clone()));
            }
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// AuthorityValidator
// ---------------------------------------------------------------------------

/// Validates that a candidate graph does not expand authority beyond the current
/// envelope. The protocol `AuthorityEnvelope` carries granted capability *axes*
/// (not a tool allow-list), so the check is: every node's requested
/// `capability` axes must be a subset of `current.axes`; any ungranted axis is an
/// escalation. (Adapted from the task's "ungranted tool" sketch, which does not
/// map to the actual envelope shape — tool-level adjudication is the resolver's
/// job at prepare-time, per A2.)
#[derive(Clone, Debug, Default)]
pub struct AuthorityValidator;

impl PolicyValidator for AuthorityValidator {
    fn validate_authority_delta(
        &self,
        current: &AuthorityEnvelope,
        candidate: &ExecGraph,
    ) -> Result<(), PolicyError> {
        // CapabilityAxis is not Ord, so a linear membership check (the axis set is
        // tiny — four variants) rather than a BTreeSet.
        for node in &candidate.nodes {
            for axis in &node.capability {
                if !current.axes.contains(axis) {
                    return Err(PolicyError::AuthorityEscalation(format!(
                        "node '{}' requests ungranted capability axis {:?}",
                        node.id, axis
                    )));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_contracts::CapabilityAxis;
    use interpreter_protocol::budget::BudgetLedger;
    use interpreter_protocol::graph::{InputBinding, InputSource};
    use serde_json::json;
    use std::time::Duration;

    fn features_v1() -> RuntimeFeatures {
        let mut kinds = BTreeSet::new();
        kinds.insert(NodeKind::Deterministic);
        kinds.insert(NodeKind::Semantic);
        RuntimeFeatures {
            supported_node_kinds: kinds,
        }
    }

    fn node(id: &str) -> ExecNode {
        ExecNode {
            id: id.into(),
            kind: NodeKind::Deterministic,
            capability: vec![CapabilityAxis::Read],
            capability_ref: Some("market.quote".into()),
            inputs: vec![],
            output_schema: json!({"type": "object"}),
            side_effect: SideEffectClass::ReadOnly,
            resource_claims: vec![],
            timeout: Duration::from_secs(30),
            criticality: NodeCriticality::Required,
            requires_approval: None,
            preconditions: vec![],
            postconditions: vec![],
            evaluator_ref: None,
        }
    }

    fn node_input(upstream: &str, required: bool, default: Option<serde_json::Value>) -> InputBinding {
        InputBinding {
            source: InputSource::Node {
                node_id: upstream.into(),
                json_pointer: "/result".into(),
            },
            as_param: "upstream".into(),
            required,
            default,
        }
    }

    fn graph(nodes: Vec<ExecNode>) -> ExecGraph {
        ExecGraph {
            graph_id: "g".into(),
            revision: 1,
            protocol_version: "sp-a-v1".into(),
            compiler_version: "test".into(),
            task_spec_hash: "h".into(),
            skill_id: "skill.alpha".into(),
            skill_checksum: "c".into(),
            nodes,
        }
    }

    // ---- StructureValidator ----

    #[test]
    fn subagent_node_is_unsupported_kind() {
        let mut n = node("a");
        n.kind = NodeKind::SubAgent;
        let err = StructureValidator
            .validate_structure(&graph(vec![n]), &features_v1())
            .unwrap_err();
        assert!(matches!(err, GraphError::UnsupportedNodeKind(NodeKind::SubAgent)));
    }

    #[test]
    fn semantic_with_side_effect_is_rejected() {
        let mut n = node("a");
        n.kind = NodeKind::Semantic;
        n.side_effect = SideEffectClass::Reversible;
        let err = StructureValidator
            .validate_structure(&graph(vec![n]), &features_v1())
            .unwrap_err();
        assert!(matches!(err, GraphError::SemanticWithSideEffect(_)));
    }

    #[test]
    fn dangling_node_input_is_rejected() {
        let mut b = node("b");
        b.inputs = vec![node_input("missing", true, None)];
        let err = StructureValidator
            .validate_structure(&graph(vec![b]), &features_v1())
            .unwrap_err();
        assert!(matches!(err, GraphError::DanglingBinding { .. }));
    }

    #[test]
    fn reserved_double_underscore_as_param_is_rejected() {
        // A binding whose `as_param` starts with `__` could shadow/forge the
        // executor's reserved metadata keys → rejected at structure validation.
        let mut n = node("a");
        n.inputs = vec![InputBinding {
            source: InputSource::Task {
                json_pointer: "/x".into(),
            },
            as_param: "__output_schema".into(),
            required: true,
            default: None,
        }];
        let err = StructureValidator
            .validate_structure(&graph(vec![n]), &features_v1())
            .unwrap_err();
        match err {
            GraphError::DanglingBinding { detail, .. } => {
                assert!(detail.contains("reserved parameter name"), "detail: {detail}");
            }
            other => panic!("expected DanglingBinding, got {other:?}"),
        }
    }

    #[test]
    fn normal_as_param_is_accepted() {
        // A non-reserved param name passes the reserved-key guard.
        let mut n = node("a");
        n.inputs = vec![InputBinding {
            source: InputSource::Task {
                json_pointer: "/x".into(),
            },
            as_param: "symbol".into(),
            required: true,
            default: None,
        }];
        assert!(StructureValidator
            .validate_structure(&graph(vec![n]), &features_v1())
            .is_ok());
    }

    #[test]
    fn required_hard_dep_on_optional_is_criticality_violation() {
        let mut a = node("a");
        a.criticality = NodeCriticality::Optional;
        let mut b = node("b"); // Required by default
        b.inputs = vec![node_input("a", true, None)];
        let err = StructureValidator
            .validate_structure(&graph(vec![a, b]), &features_v1())
            .unwrap_err();
        assert!(matches!(err, GraphError::CriticalityDependency { .. }));
    }

    #[test]
    fn required_soft_dep_on_optional_is_ok() {
        let mut a = node("a");
        a.criticality = NodeCriticality::Optional;
        let mut b = node("b");
        // binding has a default -> soft dependency, allowed to ride an Optional.
        b.inputs = vec![node_input("a", true, Some(json!(0)))];
        assert!(StructureValidator
            .validate_structure(&graph(vec![a, b]), &features_v1())
            .is_ok());
    }

    #[test]
    fn two_cycle_is_rejected() {
        let mut a = node("a");
        a.inputs = vec![node_input("b", true, None)];
        let mut b = node("b");
        b.inputs = vec![node_input("a", true, None)];
        let err = StructureValidator
            .validate_structure(&graph(vec![a, b]), &features_v1())
            .unwrap_err();
        assert!(matches!(err, GraphError::Cycle(_)));
    }

    #[test]
    fn valid_linear_graph_is_ok() {
        let a = node("a");
        let mut b = node("b");
        b.inputs = vec![node_input("a", true, None)];
        assert!(StructureValidator
            .validate_structure(&graph(vec![a, b]), &features_v1())
            .is_ok());
    }

    // ---- TransitionValidator ----

    fn snapshot(revision: u32, states: Vec<(&str, NodeState)>) -> RunSnapshot {
        RunSnapshot {
            run_id: "r".into(),
            graph_revision: revision,
            node_states: states
                .into_iter()
                .map(|(id, s)| (id.to_string(), s))
                .collect(),
            budget: BudgetLedger {
                step: 0,
                retrieval: 0,
                retry: 0,
                replan: 0,
            },
            suspensions: vec![],
            pending_recoveries: vec![],
        }
    }

    #[test]
    fn removing_a_done_node_is_mutates_done() {
        let current = snapshot(1, vec![("a", NodeState::Done), ("b", NodeState::Pending)]);
        // candidate (revision 2) drops node "a".
        let mut candidate = graph(vec![node("b")]);
        candidate.revision = 2;
        let err = TransitionValidator
            .validate_transition(&current, &candidate)
            .unwrap_err();
        assert!(matches!(err, TransitionError::MutatesDone(id) if id == "a"));
    }

    #[test]
    fn non_advancing_revision_is_base_mismatch() {
        let current = snapshot(2, vec![]);
        let mut candidate = graph(vec![node("a")]);
        candidate.revision = 2;
        let err = TransitionValidator
            .validate_transition(&current, &candidate)
            .unwrap_err();
        assert!(matches!(err, TransitionError::BaseMismatch));
    }

    #[test]
    fn advancing_revision_preserving_done_is_ok() {
        let current = snapshot(1, vec![("a", NodeState::Done)]);
        let mut candidate = graph(vec![node("a"), node("b")]);
        candidate.revision = 2;
        assert!(TransitionValidator
            .validate_transition(&current, &candidate)
            .is_ok());
    }

    // ---- AuthorityValidator ----

    fn envelope(axes: Vec<CapabilityAxis>) -> AuthorityEnvelope {
        AuthorityEnvelope {
            policy_epoch: 1,
            authority_epoch: 1,
            axes,
        }
    }

    #[test]
    fn node_requesting_ungranted_axis_is_escalation() {
        let mut n = node("a");
        n.capability = vec![CapabilityAxis::Write];
        let err = AuthorityValidator
            .validate_authority_delta(&envelope(vec![CapabilityAxis::Read]), &graph(vec![n]))
            .unwrap_err();
        assert!(matches!(err, PolicyError::AuthorityEscalation(_)));
    }

    #[test]
    fn node_within_granted_axes_is_ok() {
        let n = node("a"); // requests Read
        assert!(AuthorityValidator
            .validate_authority_delta(
                &envelope(vec![CapabilityAxis::Read, CapabilityAxis::Network]),
                &graph(vec![n])
            )
            .is_ok());
    }
}
