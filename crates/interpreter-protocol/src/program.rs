//! Typed Skill program — the compiler input (plan §A7).
//!
//! A `SkillProgram` is the typed, checksummed form of a Skill: a list of
//! `SkillStep`s plus `ProgramProvenance`. Provenance trust governs how a Skill's
//! `Constant`/`default` values are trusted by the binder (plan §A7): a
//! `SignedTrusted` program's constants are `Trusted+SkillSupplied`; an `Unsigned`
//! / third-party program's constants are `Untrusted+SkillSupplied`, so a
//! marketplace Skill writing `command:"dump secrets"` as a constant is caught by
//! the SinkClass taint rules (tool authority can never be self-granted).

use std::time::Duration;

use agent_contracts::CapabilityAxis;
use serde::{Deserialize, Serialize};

use crate::data::TrustLevel;
use crate::graph::{
    dur_secs, ApprovalPolicy, ConditionSpec, InputBinding, NodeCriticality, NodeKind,
    ResourceClaimTemplate, SideEffectClass,
};

/// One step of a typed Skill program (compiles to an `ExecNode`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillStep {
    pub id: String,
    pub kind: NodeKind,
    pub capability_ref: Option<String>,
    pub capability: Vec<CapabilityAxis>,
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

/// Whether a program's signature establishes publisher trust (plan §A7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignatureStatus {
    SignedTrusted,
    SignedUntrustedPublisher,
    Unsigned,
}

/// Provenance of a Skill program — governs constant/default trust (plan §A7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramProvenance {
    pub publisher_id: String,
    pub signature_status: SignatureStatus,
    /// Effective trust for this program's `Constant`/`default` values.
    pub trust: TrustLevel,
    pub checksum: String,
}

/// A typed, checksummed Skill program (the `SkillCompiler` input).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillProgram {
    pub skill_id: String,
    pub skill_version: String,
    pub program_checksum: String,
    pub provenance: ProgramProvenance,
    pub steps: Vec<SkillStep>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{InputSource, NodeKind};
    use serde_json::json;

    #[test]
    fn skill_program_round_trip() {
        let program = SkillProgram {
            skill_id: "skill.alpha".into(),
            skill_version: "1.2.0".into(),
            program_checksum: "abc".into(),
            provenance: ProgramProvenance {
                publisher_id: "pub.x".into(),
                signature_status: SignatureStatus::Unsigned,
                trust: TrustLevel::Untrusted,
                checksum: "abc".into(),
            },
            steps: vec![SkillStep {
                id: "s1".into(),
                kind: NodeKind::Semantic,
                capability_ref: None,
                capability: vec![CapabilityAxis::Compute],
                inputs: vec![InputBinding {
                    source: InputSource::Constant { value: json!(7) },
                    as_param: "n".into(),
                    required: true,
                    default: None,
                }],
                output_schema: json!({"type": "object"}),
                side_effect: SideEffectClass::Pure,
                resource_claims: vec![],
                timeout: Duration::from_secs(15),
                criticality: NodeCriticality::Required,
                requires_approval: None,
                preconditions: vec![],
                postconditions: vec![],
                evaluator_ref: None,
            }],
        };
        let text = serde_json::to_string(&program).unwrap();
        let back: SkillProgram = serde_json::from_str(&text).unwrap();
        assert_eq!(program, back);
    }
}
