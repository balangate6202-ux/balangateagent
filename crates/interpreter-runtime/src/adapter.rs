//! `program_from_manifest` — legacy `SkillManifest` → typed `SkillProgram` (Task 3.0).
//!
//! The legacy `agent_runtime::skill::SkillManifest` is deliberately NOT polluted
//! with interpreter fields (that is the whole point of the one-way dependency:
//! `interpreter-protocol`/`interpreter-runtime` know about `agent-runtime`, never
//! the reverse). The typed `SkillStep`s are produced elsewhere (the typed-program
//! source) and handed in by the caller; this converter only stitches the manifest
//! identity, the typed steps and the caller-supplied provenance into a
//! `SkillProgram`, computing a stable content checksum.

use agent_runtime::skill::SkillManifest;
use interpreter_protocol::hash::{canonical_hash, CanonicalizationError};
use interpreter_protocol::program::{ProgramProvenance, SkillProgram, SkillStep};

/// Convert a legacy `SkillManifest` plus typed steps into a `SkillProgram`.
///
/// `skill_id`/`skill_version` are taken from the manifest's `id`/`version`.
/// `program_checksum` is `canonical_hash` over the tuple
/// `(skill_id, skill_version, steps)` — so it is stable across runs and changes
/// whenever any step (or the identity) changes, but is independent of the
/// manifest's own SHA-256 `checksum` (which covers the untyped prompt content,
/// not the typed program). `provenance` is carried verbatim from the caller.
pub fn program_from_manifest(
    manifest: &SkillManifest,
    steps: Vec<SkillStep>,
    provenance: ProgramProvenance,
) -> Result<SkillProgram, CanonicalizationError> {
    let skill_id = manifest.id.clone();
    let skill_version = manifest.version.clone();
    // Hash covers identity + steps so two different skills with identical steps
    // still get distinct checksums, and any step edit moves the checksum.
    let program_checksum = canonical_hash(&(&skill_id, &skill_version, &steps))?;
    Ok(SkillProgram {
        skill_id,
        skill_version,
        program_checksum,
        provenance,
        steps,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_contracts::CapabilityAxis;
    use interpreter_protocol::data::TrustLevel;
    use interpreter_protocol::graph::{
        InputBinding, InputSource, NodeCriticality, NodeKind, SideEffectClass,
    };
    use interpreter_protocol::program::SignatureStatus;
    use serde_json::json;
    use std::time::Duration;

    fn manifest() -> SkillManifest {
        SkillManifest {
            id: "skill.alpha".into(),
            version: "1.2.0".into(),
            fragments: vec![],
            tool_grants: vec![],
            checksum: "sha256-content".into(),
            requested_tools: vec![],
            capability_axes: vec![],
            retrieval_doc: String::new(),
        }
    }

    fn provenance() -> ProgramProvenance {
        ProgramProvenance {
            publisher_id: "pub.x".into(),
            signature_status: SignatureStatus::Unsigned,
            trust: TrustLevel::Untrusted,
            checksum: "sha256-content".into(),
        }
    }

    fn step(id: &str, timeout_secs: u64) -> SkillStep {
        SkillStep {
            id: id.into(),
            kind: NodeKind::Deterministic,
            capability_ref: Some("market.quote".into()),
            capability: vec![CapabilityAxis::Read],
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
            resource_claims: vec![],
            timeout: Duration::from_secs(timeout_secs),
            criticality: NodeCriticality::Required,
            requires_approval: None,
            preconditions: vec![],
            postconditions: vec![],
            evaluator_ref: None,
        }
    }

    #[test]
    fn maps_identity_and_carries_provenance() {
        let steps = vec![step("a", 10), step("b", 20)];
        let program = program_from_manifest(&manifest(), steps, provenance()).unwrap();
        assert_eq!(program.skill_id, "skill.alpha");
        assert_eq!(program.skill_version, "1.2.0");
        assert_eq!(program.provenance, provenance());
        assert_eq!(program.steps.len(), 2);
        assert_eq!(program.program_checksum.len(), 64);
    }

    #[test]
    fn checksum_is_stable_for_identical_input() {
        let p1 = program_from_manifest(&manifest(), vec![step("a", 10)], provenance()).unwrap();
        let p2 = program_from_manifest(&manifest(), vec![step("a", 10)], provenance()).unwrap();
        assert_eq!(p1.program_checksum, p2.program_checksum);
    }

    #[test]
    fn checksum_changes_when_a_step_changes() {
        let base = program_from_manifest(&manifest(), vec![step("a", 10)], provenance()).unwrap();
        // Mutate one field of one step.
        let changed =
            program_from_manifest(&manifest(), vec![step("a", 99)], provenance()).unwrap();
        assert_ne!(base.program_checksum, changed.program_checksum);
    }
}
