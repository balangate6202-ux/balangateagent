//! Typed control-flow graph (`ExecGraph`) and its nodes — spec §2.1, plan §A.
//!
//! The compiler turns a `SkillProgram` into an `ExecGraph`: a typed DAG the
//! interpreter executes deterministically. Node `kind` is fixed at compile time;
//! the model may only fill content in `Semantic` nodes, never change structure or
//! authority (design red line). These are the UNCHANGED base shapes from spec §2,
//! with the v6/plan §A correction that `ApprovalPolicy` uses `risk_rule:
//! ApprovalRiskRule` (NOT `min_risk`) — see plan §A4.

use std::time::Duration;

use agent_contracts::CapabilityAxis;
use serde::{Deserialize, Serialize};

use crate::approval::ApprovalRiskRule;

/// serde helper: represent a `Duration` as whole seconds (`u64`). Used wherever a
/// `Duration` crosses the wire/store so the encoding is stable and integer-only
/// (canonical hashing rejects floats).
pub mod dur_secs {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::time::Duration;

    pub fn serialize<S: Serializer>(value: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(value.as_secs())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Duration, D::Error> {
        let secs = u64::deserialize(deserializer)?;
        Ok(Duration::from_secs(secs))
    }
}

/// The three node kinds — fixed at compile time (design invariant 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NodeKind {
    /// Tool-backed deterministic action.
    Deterministic,
    /// Model-backed content fill; MUST be `side_effect = Pure`.
    Semantic,
    /// Child run delegation. DEFERRED in v1 (rejected at structure validation).
    SubAgent,
}

/// Side-effect class — drives approval/recovery/concurrency/semantic constraints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SideEffectClass {
    Pure,
    ReadOnly,
    Reversible,
    Irreversible,
}

/// Lock access mode for a resource claim.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessMode {
    SharedRead,
    ExclusiveWrite,
}

/// Resource-lock *template*: many lock keys (e.g. `account:600519.SH`,
/// `file:X`) are only known after parameter binding, so the Skill declares a
/// namespace + which param to read; the Runtime resolves the final key. The Skill
/// is never trusted to write the final key directly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceClaimTemplate {
    pub namespace: String,
    pub key_from_param: Option<String>,
    pub access: AccessMode,
}

/// A resolved resource claim — produced by the Runtime after binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedResourceClaim {
    pub key: String,
    pub access: AccessMode,
}

/// How often approval must be re-collected for a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalMode {
    Never,
    OncePerInvocation,
    OncePerNode,
    Always,
}

/// Skill-author-declared approval policy for a node. Plan §A4: carries
/// `risk_rule: ApprovalRiskRule` (NOT `min_risk`) so multi-party combine is
/// strictest-wins by lowest trigger threshold.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPolicy {
    pub reason: String,
    pub mode: ApprovalMode,
    pub risk_rule: ApprovalRiskRule,
    #[serde(with = "dur_secs")]
    pub ttl: Duration,
}

/// Where an input value comes from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputSource {
    /// First nodes: from the `TaskSpec` / user input.
    Task { json_pointer: String },
    /// Upstream node output.
    Node { node_id: String, json_pointer: String },
    /// Inline constant — trust derived from program provenance (plan §A7).
    Constant { value: serde_json::Value },
    /// Secret reference — never inlines the secret; resolved at runtime.
    SecretRef { secret_id: String },
}

/// A single input binding for a node parameter.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputBinding {
    pub source: InputSource,
    pub as_param: String,
    pub required: bool,
    pub default: Option<serde_json::Value>,
}

/// Deterministic business condition (e.g. `effective_samples >= 10`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConditionKind {
    NumericMin,
    NumericMax,
    Equals,
    Exists,
}

/// A precondition/postcondition over the node's I/O JSON.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConditionSpec {
    pub kind: ConditionKind,
    pub json_pointer: String,
    pub value: serde_json::Value,
}

/// Whether a node is required for task success or merely optional.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeCriticality {
    Required,
    Optional,
}

/// A node in the executable graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecNode {
    pub id: String,
    pub kind: NodeKind,
    /// Requested coarse capability axes — a REQUEST, not a grant. Authority is
    /// adjudicated at prepare-time (third-party Skills cannot self-grant).
    pub capability: Vec<CapabilityAxis>,
    /// Abstract capability id → bound to a concrete tool at dispatch.
    pub capability_ref: Option<String>,
    pub inputs: Vec<InputBinding>,
    pub output_schema: serde_json::Value,
    pub side_effect: SideEffectClass,
    pub resource_claims: Vec<ResourceClaimTemplate>,
    #[serde(with = "dur_secs")]
    pub timeout: Duration,
    pub criticality: NodeCriticality,
    pub requires_approval: Option<ApprovalPolicy>,
    pub preconditions: Vec<ConditionSpec>,
    pub postconditions: Vec<ConditionSpec>,
    pub evaluator_ref: Option<String>,
}

/// The compiled executable graph — a typed DAG with provenance metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecGraph {
    pub graph_id: String,
    pub revision: u32,
    /// Protocol + compiler versions: ReExecution must freeze the compile inputs.
    pub protocol_version: String,
    pub compiler_version: String,
    /// Proves this graph came from this exact TaskSpec + compiler.
    pub task_spec_hash: String,
    pub skill_id: String,
    pub skill_checksum: String,
    pub nodes: Vec<ExecNode>,
}

/// Per-node lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeState {
    Pending,
    Running,
    Suspended,
    Done,
    Failed,
    Blocked,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_node() -> ExecNode {
        ExecNode {
            id: "n1".into(),
            kind: NodeKind::Deterministic,
            capability: vec![CapabilityAxis::Read, CapabilityAxis::Network],
            capability_ref: Some("market.quote".into()),
            inputs: vec![InputBinding {
                source: InputSource::Task {
                    json_pointer: "/symbol".into(),
                },
                as_param: "symbol".into(),
                required: true,
                default: None,
            }],
            output_schema: json!({"type": "object"}),
            side_effect: SideEffectClass::ReadOnly,
            resource_claims: vec![ResourceClaimTemplate {
                namespace: "account".into(),
                key_from_param: Some("symbol".into()),
                access: AccessMode::SharedRead,
            }],
            timeout: Duration::from_secs(30),
            criticality: NodeCriticality::Required,
            requires_approval: Some(ApprovalPolicy {
                reason: "trade".into(),
                mode: ApprovalMode::OncePerInvocation,
                risk_rule: ApprovalRiskRule::MediumOrAbove,
                ttl: Duration::from_secs(600),
            }),
            preconditions: vec![],
            postconditions: vec![ConditionSpec {
                kind: ConditionKind::Exists,
                json_pointer: "/price".into(),
                value: json!(null),
            }],
            evaluator_ref: None,
        }
    }

    #[test]
    fn exec_node_json_round_trip() {
        let node = sample_node();
        let text = serde_json::to_string(&node).unwrap();
        let back: ExecNode = serde_json::from_str(&text).unwrap();
        assert_eq!(node, back);
        // Duration is serialized as seconds.
        assert!(text.contains("\"timeout\":30"));
        assert!(text.contains("\"ttl\":600"));
    }

    #[test]
    fn exec_graph_json_round_trip() {
        let graph = ExecGraph {
            graph_id: "g1".into(),
            revision: 3,
            protocol_version: "sp-a/1".into(),
            compiler_version: "compiler/1".into(),
            task_spec_hash: "deadbeef".into(),
            skill_id: "skill.alpha".into(),
            skill_checksum: "cafebabe".into(),
            nodes: vec![sample_node()],
        };
        let text = serde_json::to_string(&graph).unwrap();
        let back: ExecGraph = serde_json::from_str(&text).unwrap();
        assert_eq!(graph, back);
    }
}
