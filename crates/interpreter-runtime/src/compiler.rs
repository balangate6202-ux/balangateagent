//! `DefaultSkillCompiler` — `SkillProgram` → `ExecGraph` (Task 3.4, real DAG).
//!
//! Maps each `SkillStep` 1:1 into an `ExecNode`, carrying EVERY field verbatim.
//! This is the home of the v1 bug fix: the old compiler dropped/`vec![]`-defaulted
//! `inputs`, flattening the dependency graph. Here `inputs` (and every other
//! field) survive, so edges expressed via `InputSource::Node{node_id,..}` remain
//! intact — the ExecGraph is a real DAG. Edges are implicit in the input
//! bindings; the compiler keeps no separate edge list. Structural soundness
//! (dangling inputs, cycles, criticality, node-kind support) is the validator's
//! job; the compiler only rejects duplicate step ids (a hard well-formedness
//! precondition for node-id–keyed edge resolution).

use interpreter_protocol::graph::{ExecGraph, ExecNode};
use interpreter_protocol::hash::canonical_hash;
use interpreter_protocol::program::{SkillProgram, SkillStep};
use interpreter_protocol::traits::{CompileError, SkillCompiler, TaskSpec};
use std::collections::BTreeSet;

/// Protocol version stamped onto every compiled graph (matches plan "sp-a-v1").
pub const PROTOCOL_VERSION: &str = "sp-a-v1";

/// The default DAG compiler. `compiler_version` is stamped onto each `ExecGraph`
/// so a `ReExecution` replay can freeze the exact compile inputs.
#[derive(Clone, Debug)]
pub struct DefaultSkillCompiler {
    pub compiler_version: String,
}

impl Default for DefaultSkillCompiler {
    fn default() -> Self {
        Self {
            compiler_version: "interpreter-runtime/0.1.0".to_string(),
        }
    }
}

/// Map a `SkillStep` into an `ExecNode`, preserving ALL fields verbatim.
///
/// No defaults, no dropping: `inputs` (the dependency edges) carry over intact.
fn node_from_step(step: &SkillStep) -> ExecNode {
    ExecNode {
        id: step.id.clone(),
        kind: step.kind,
        capability: step.capability.clone(),
        capability_ref: step.capability_ref.clone(),
        inputs: step.inputs.clone(),
        output_schema: step.output_schema.clone(),
        side_effect: step.side_effect,
        resource_claims: step.resource_claims.clone(),
        timeout: step.timeout,
        criticality: step.criticality,
        requires_approval: step.requires_approval.clone(),
        preconditions: step.preconditions.clone(),
        postconditions: step.postconditions.clone(),
        evaluator_ref: step.evaluator_ref.clone(),
    }
}

impl SkillCompiler for DefaultSkillCompiler {
    type Program = SkillProgram;

    fn compile(
        &self,
        program: &SkillProgram,
        task: &TaskSpec,
    ) -> Result<ExecGraph, CompileError> {
        // Reject duplicate step ids up front: node ids are the edge-resolution
        // key, so duplicates would make `InputSource::Node{node_id}` ambiguous.
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for step in &program.steps {
            if !seen.insert(step.id.as_str()) {
                return Err(CompileError::InvalidStep(format!(
                    "duplicate step id: {}",
                    step.id
                )));
            }
        }

        let nodes: Vec<ExecNode> = program.steps.iter().map(node_from_step).collect();

        // CanonicalizationError has no dedicated CompileError variant; surface it
        // as InvalidStep (a malformed task spec, e.g. containing a JSON float, is
        // not compilable).
        let task_spec_hash = canonical_hash(task).map_err(|err| {
            CompileError::InvalidStep(format!("task spec is not canonicalizable: {err}"))
        })?;

        Ok(ExecGraph {
            graph_id: format!("{}-{}", program.skill_id, program.program_checksum),
            revision: 1,
            protocol_version: PROTOCOL_VERSION.to_string(),
            compiler_version: self.compiler_version.clone(),
            task_spec_hash,
            skill_id: program.skill_id.clone(),
            skill_checksum: program.program_checksum.clone(),
            nodes,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_contracts::CapabilityAxis;
    use interpreter_protocol::data::TrustLevel;
    use interpreter_protocol::graph::{
        InputBinding, InputSource, NodeCriticality, NodeKind, SideEffectClass,
    };
    use interpreter_protocol::program::{ProgramProvenance, SignatureStatus};
    use serde_json::json;
    use std::time::Duration;

    fn provenance() -> ProgramProvenance {
        ProgramProvenance {
            publisher_id: "pub.x".into(),
            signature_status: SignatureStatus::Unsigned,
            trust: TrustLevel::Untrusted,
            checksum: "c".into(),
        }
    }

    fn step(id: &str, inputs: Vec<InputBinding>) -> SkillStep {
        SkillStep {
            id: id.into(),
            kind: NodeKind::Deterministic,
            capability_ref: Some("market.quote".into()),
            capability: vec![CapabilityAxis::Read],
            inputs,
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

    fn program(steps: Vec<SkillStep>) -> SkillProgram {
        SkillProgram {
            skill_id: "skill.alpha".into(),
            skill_version: "1.0.0".into(),
            program_checksum: "deadbeef".into(),
            provenance: provenance(),
            steps,
        }
    }

    fn task() -> TaskSpec {
        TaskSpec {
            task_id: "t1".into(),
            inputs: json!({"symbol": "600519.SH"}),
        }
    }

    #[test]
    fn compiles_two_step_dag_preserving_dependency() {
        // step "b" depends on step "a" via an InputSource::Node binding.
        let a = step("a", vec![]);
        let b_input = InputBinding {
            source: InputSource::Node {
                node_id: "a".into(),
                json_pointer: "/result".into(),
            },
            as_param: "upstream".into(),
            required: true,
            default: None,
        };
        let b = step("b", vec![b_input.clone()]);
        let graph = DefaultSkillCompiler::default()
            .compile(&program(vec![a, b]), &task())
            .unwrap();

        assert_eq!(graph.nodes.len(), 2);
        // The dependency edge survived — NOT flattened to vec![].
        let node_b = graph.nodes.iter().find(|n| n.id == "b").unwrap();
        assert_eq!(node_b.inputs, vec![b_input]);
        assert!(matches!(
            node_b.inputs[0].source,
            InputSource::Node { ref node_id, .. } if node_id == "a"
        ));
    }

    #[test]
    fn carries_all_fields_and_metadata() {
        let graph = DefaultSkillCompiler::default()
            .compile(&program(vec![step("a", vec![])]), &task())
            .unwrap();
        assert_eq!(graph.revision, 1);
        assert_eq!(graph.protocol_version, "sp-a-v1");
        assert_eq!(graph.skill_id, "skill.alpha");
        assert_eq!(graph.skill_checksum, "deadbeef");
        assert_eq!(graph.graph_id, "skill.alpha-deadbeef");
        assert_eq!(graph.task_spec_hash.len(), 64);
        let node = &graph.nodes[0];
        assert_eq!(node.capability_ref.as_deref(), Some("market.quote"));
        assert_eq!(node.capability, vec![CapabilityAxis::Read]);
    }

    #[test]
    fn duplicate_step_id_is_compile_error() {
        let err = DefaultSkillCompiler::default()
            .compile(&program(vec![step("a", vec![]), step("a", vec![])]), &task())
            .unwrap_err();
        assert!(matches!(err, CompileError::InvalidStep(_)));
    }
}
