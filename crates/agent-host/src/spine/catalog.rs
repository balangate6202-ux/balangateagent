//! INT-1 — security-metadata catalog + six-scope authorization context (B3/B4/B5).
//!
//! This is what makes the SP-A integration's security REAL rather than faked: the
//! host's tool registry is mapped into conservative side-effect / sink / approval
//! metadata (`SpineToolMetadata`, B5), and the six authority scopes the resolver
//! intersects are constructed SEPARATELY from distinct provenances (B3). The
//! `ExecutorCatalog` impl feeds the resolved metadata (`ResolvedTool`/
//! `ResolvedModel`) the `DefaultExecutorResolver` consumes once an executor is
//! confirmed in-scope.
//!
//! Conservative mapping (B4) is the load-bearing security decision here: a tool is
//! only `ReadOnly` when it cannot mutate state, and a write is `Irreversible`
//! unless the executor can *guarantee* compensation. The current
//! `CompositeExecutor` has no snapshot / reverse-patch / transactional workspace,
//! so `apply_patch` and `run_shell` are `Irreversible` + `RequireApproval` — we do
//! NOT mark `apply_patch` `Reversible` just because git can usually revert.
//! Unknown tools fail closed to the most restrictive metadata.

use std::collections::BTreeMap;

use agent_runtime::ToolSpec;
use interpreter_protocol::approval::{PolicyDecision, SinkClass};
use interpreter_protocol::graph::{AccessMode, ResourceClaimTemplate, SideEffectClass};
use interpreter_protocol::traits::{
    ModelSet, ResolutionContext, ResolvedModel, ResolvedTool, ScopeSets, ToolSet,
};
use interpreter_runtime::resolver::ExecutorCatalog;

/// Security metadata for one host tool (plan B5). Carried by the catalog so the
/// resolver/policy see REAL semantics, not just a function name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpineToolMetadata {
    pub tool_id: String,
    pub version: String,
    pub side_effect: SideEffectClass,
    pub sink_classes: Vec<SinkClass>,
    pub resource_claims: Vec<ResourceClaimTemplate>,
    pub approval_floor: PolicyDecision,
    pub supports_status_query: bool,
    pub compensation_ref: Option<String>,
}

/// Metadata version stamped on every tool. The host registry is compiled in, so a
/// single version tracks the whole mapping; bump when the B4 table changes.
const METADATA_VERSION: &str = "1";

/// Build a `workspace:{root}` resource template. The lock key is the whole
/// workspace, so it is fixed (no `key_from_param`).
fn workspace_claim(access: AccessMode) -> ResourceClaimTemplate {
    ResourceClaimTemplate {
        namespace: "workspace".into(),
        key_from_param: None,
        access,
    }
}

/// Build a `file:{path}` resource template whose final key is the bound value of
/// the named parameter (the Skill is never trusted to write the final key — the
/// Runtime resolves `key_from_param` after binding; see `ResourceClaimTemplate`).
fn file_claim(param: &str, access: AccessMode) -> ResourceClaimTemplate {
    ResourceClaimTemplate {
        namespace: "file".into(),
        key_from_param: Some(param.to_string()),
        access,
    }
}

/// The fail-closed default for any tool not in the known host registry: treat it
/// as the most dangerous shape — an irreversible shell-class write requiring
/// approval, with no status query and no compensation (plan B4 "default unknown
/// tools to the most restrictive").
fn most_restrictive(tool_id: &str) -> SpineToolMetadata {
    SpineToolMetadata {
        tool_id: tool_id.to_string(),
        version: METADATA_VERSION.into(),
        side_effect: SideEffectClass::Irreversible,
        sink_classes: vec![SinkClass::ShellCommand],
        resource_claims: vec![workspace_claim(AccessMode::ExclusiveWrite)],
        approval_floor: PolicyDecision::RequireApproval,
        supports_status_query: false,
        compensation_ref: None,
    }
}

/// Map one host `ToolSpec` to its conservative security metadata (plan B4 table).
///
/// Mapping is by `function_name` (the host registry is a closed, compiled set).
/// Anything not in the table defaults to [`most_restrictive`] (fail closed).
pub fn metadata_for(spec: &ToolSpec) -> SpineToolMetadata {
    let id = spec.function_name.clone();
    match spec.function_name.as_str() {
        // ReadOnly, whole-workspace shared read (no per-file param).
        "list_files" | "search_text" => SpineToolMetadata {
            tool_id: id,
            version: METADATA_VERSION.into(),
            side_effect: SideEffectClass::ReadOnly,
            sink_classes: vec![SinkClass::FilePath],
            resource_claims: vec![workspace_claim(AccessMode::SharedRead)],
            approval_floor: PolicyDecision::Allow,
            supports_status_query: false,
            compensation_ref: None,
        },
        // ReadOnly, per-file shared read (path from the `path` param).
        "read_file" => SpineToolMetadata {
            tool_id: id,
            version: METADATA_VERSION.into(),
            side_effect: SideEffectClass::ReadOnly,
            sink_classes: vec![SinkClass::FilePath],
            resource_claims: vec![file_claim("path", AccessMode::SharedRead)],
            approval_floor: PolicyDecision::Allow,
            supports_status_query: false,
            compensation_ref: None,
        },
        // Irreversible write (NO reliable snapshot/reverse-patch/transaction →
        // cannot guarantee compensation). Per-file exclusive write + approval.
        "apply_patch" => SpineToolMetadata {
            tool_id: id,
            version: METADATA_VERSION.into(),
            side_effect: SideEffectClass::Irreversible,
            sink_classes: vec![SinkClass::FilePath],
            resource_claims: vec![file_claim("path", AccessMode::ExclusiveWrite)],
            approval_floor: PolicyDecision::RequireApproval,
            supports_status_query: false,
            compensation_ref: None,
        },
        // Irreversible shell command over the whole workspace + approval.
        "run_shell" => SpineToolMetadata {
            tool_id: id,
            version: METADATA_VERSION.into(),
            side_effect: SideEffectClass::Irreversible,
            sink_classes: vec![SinkClass::ShellCommand],
            resource_claims: vec![workspace_claim(AccessMode::ExclusiveWrite)],
            approval_floor: PolicyDecision::RequireApproval,
            supports_status_query: false,
            compensation_ref: None,
        },
        // Unknown ⇒ fail closed (plan B4).
        _ => most_restrictive(&id),
    }
}

/// Build a `ScopeSets` from an optional tool list + an optional model list.
/// `None` means "ALL" (no restriction) per `ToolSet`/`ModelSet` semantics; this is
/// how an unrestricted scope (e.g. delegation with no parent agent) is expressed.
fn scope_sets(tools: Option<Vec<String>>, models: Option<Vec<String>>) -> ScopeSets {
    ScopeSets {
        tools: ToolSet { allowed: tools },
        models: ModelSet { allowed: models },
    }
}

/// Build the six-scope [`ResolutionContext`] the resolver intersects (plan B3).
///
/// Each scope is constructed SEPARATELY from a distinct provenance — they are NOT
/// aliases of the registry. The resolver does the real 6-way intersection
/// (`system ∩ tenant ∩ user ∩ skill ∩ delegation ∩ environment`); this builder's
/// only job is to populate each scope from the correct source so a tool the Skill
/// did not declare is genuinely absent from `skill` and therefore excluded.
///
/// Provenance of each argument (single-machine host, v1):
/// - `system_tools`   — the host's compile-time/system-config registry tool names.
/// - `user_tools`     — `agent.toml` `allowed_tools` if present; today that field
///   does NOT exist on `agent_runtime::config::Config`, so the caller passes the
///   documented default (= `system_tools`). TODO: add a real `allowed_tools` field
///   to the config and thread it here so the user scope can actually restrict.
/// - `skill_tools`    — the SkillProgram's declared tool set (passed by the caller).
/// - `available_tools`— tools actually available on this platform/workspace now
///   (the `environment` scope; for v1 = the live registry, but a SEPARATE field).
/// - `local_models`   — the local model id(s) the host can serve.
///
/// Scopes derived inside this builder:
/// - `tenant`     = `system_tools` (single machine), but a SEPARATE field — not
///   semantically aliased to system.
/// - `delegation` = ALL (`None`): there is no parent agent, so delegation imposes
///   no restriction. Models get the same treatment.
///
/// Models get the IDENTICAL six-scope structure: `local_models` populates system /
/// tenant / user / delegation(=ALL) / environment, and the skill model scope is
/// the models the skill declares (`skill_models`) — or all-local if the skill
/// declares none (`None` ⇒ ALL). Authority is NOT "a local model exists ⇒
/// authorized": a skill that declares a narrower model set still restricts.
#[allow(clippy::too_many_arguments)]
pub fn build_resolution_context(
    system_tools: &[String],
    user_tools: &[String],
    skill_tools: &[String],
    available_tools: &[String],
    local_models: &[String],
    skill_models: Option<&[String]>,
) -> ResolutionContext {
    let to_vec = |s: &[String]| s.to_vec();

    // Models: local models authorize the model-bearing scopes; the skill scope is
    // what the skill declares (or ALL-local if unspecified).
    let local_models_vec: Vec<String> = to_vec(local_models);
    let skill_models_set: Option<Vec<String>> = match skill_models {
        Some(list) => Some(to_vec(list)),
        // Skill declared no model restriction ⇒ all-local (ALL within this host).
        None => Some(local_models_vec.clone()),
    };

    ResolutionContext {
        // system: the host's compiled registry.
        system: scope_sets(Some(to_vec(system_tools)), Some(local_models_vec.clone())),
        // tenant: = system_tools on a single machine, but its OWN field.
        tenant: scope_sets(Some(to_vec(system_tools)), Some(local_models_vec.clone())),
        // user: agent.toml allowed_tools (or the documented default = system_tools).
        user: scope_sets(Some(to_vec(user_tools)), Some(local_models_vec.clone())),
        // skill: ONLY what the SkillProgram declares (tools AND models).
        skill: scope_sets(Some(to_vec(skill_tools)), skill_models_set),
        // delegation: no parent agent ⇒ ALL (None ⇒ unrestricted) for both axes.
        delegation: scope_sets(None, None),
        // environment: tools actually available now (separate from the registry).
        environment: scope_sets(Some(to_vec(available_tools)), Some(local_models_vec)),
    }
}

/// The host's `ExecutorCatalog`: maps a confirmed-in-scope tool/model id to its
/// resolved metadata (sink classes, recovery flags, etc.). Backed by the
/// `SpineToolMetadata` map (from the registry) + the local model list.
///
/// The `ResolutionContext` proves authority (name sets); this catalog supplies the
/// concrete metadata once the resolver has confirmed the executor is in-scope. A
/// confirmed-in-scope tool/model absent here ⇒ the resolver returns
/// `ResolveError::Unavailable` (fail closed).
pub struct SpineCatalog {
    tools: BTreeMap<String, SpineToolMetadata>,
    models: BTreeMap<String, ResolvedModel>,
}

impl SpineCatalog {
    /// Build a catalog from the host registry's tool specs + the local model
    /// identities. Each `ToolSpec` is mapped through [`metadata_for`] (conservative
    /// B4) so the catalog carries real security metadata, and each model is keyed
    /// by its model id.
    pub fn new(specs: &[ToolSpec], models: Vec<ResolvedModel>) -> Self {
        let tools = specs
            .iter()
            .map(|spec| (spec.function_name.clone(), metadata_for(spec)))
            .collect();
        let models = models
            .into_iter()
            .map(|m| (m.model.clone(), m))
            .collect();
        Self { tools, models }
    }

    /// The security metadata for a tool id (for the policy layer / tests).
    pub fn tool_metadata(&self, tool_id: &str) -> Option<&SpineToolMetadata> {
        self.tools.get(tool_id)
    }
}

impl ExecutorCatalog for SpineCatalog {
    fn tool(&self, tool_id: &str) -> Option<ResolvedTool> {
        self.tools.get(tool_id).map(|meta| ResolvedTool {
            id: meta.tool_id.clone(),
            version: meta.version.clone(),
            supports_status_query: meta.supports_status_query,
            // The host's CompositeExecutor has no rollback / prepared-commit path
            // (B4/B9): conservatively false until a tool genuinely supports them.
            supports_rollback: false,
            supports_commit_prepared: false,
            compensation_ref: meta.compensation_ref.clone(),
            sink_classes: meta.sink_classes.clone(),
        })
    }

    fn model(&self, model_id: &str) -> Option<ResolvedModel> {
        self.models.get(model_id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::build_registry;
    use agent_contracts::CapabilityAxis;
    use interpreter_protocol::graph::{
        ExecNode, NodeCriticality, NodeKind, SideEffectClass as SE,
    };
    use interpreter_protocol::traits::{ExecutorResolver, ResolveError};
    use interpreter_runtime::resolver::DefaultExecutorResolver;
    use serde_json::json;
    use std::time::Duration;

    fn specs() -> Vec<ToolSpec> {
        build_registry(".").iter().cloned().collect()
    }

    fn spec_named(name: &str) -> ToolSpec {
        specs()
            .into_iter()
            .find(|s| s.function_name == name)
            .expect("registry has the tool")
    }

    // ---- B4: per-tool conservative mapping --------------------------------

    #[test]
    fn list_files_and_search_text_are_readonly_shared_read_allow() {
        for name in ["list_files", "search_text"] {
            let meta = metadata_for(&spec_named(name));
            assert_eq!(meta.side_effect, SideEffectClass::ReadOnly, "{name}");
            assert_eq!(meta.sink_classes, vec![SinkClass::FilePath], "{name}");
            assert_eq!(meta.approval_floor, PolicyDecision::Allow, "{name}");
            assert!(!meta.supports_status_query, "{name}");
            assert_eq!(meta.compensation_ref, None, "{name}");
            assert_eq!(meta.resource_claims.len(), 1, "{name}");
            assert_eq!(meta.resource_claims[0].namespace, "workspace", "{name}");
            assert_eq!(
                meta.resource_claims[0].access,
                AccessMode::SharedRead,
                "{name}"
            );
            assert_eq!(meta.resource_claims[0].key_from_param, None, "{name}");
        }
    }

    #[test]
    fn read_file_is_readonly_per_file_shared_read() {
        let meta = metadata_for(&spec_named("read_file"));
        assert_eq!(meta.side_effect, SideEffectClass::ReadOnly);
        assert_eq!(meta.sink_classes, vec![SinkClass::FilePath]);
        assert_eq!(meta.approval_floor, PolicyDecision::Allow);
        assert_eq!(meta.resource_claims[0].namespace, "file");
        assert_eq!(meta.resource_claims[0].access, AccessMode::SharedRead);
        // Per-file key resolved from the bound `path` param.
        assert_eq!(
            meta.resource_claims[0].key_from_param.as_deref(),
            Some("path")
        );
    }

    #[test]
    fn apply_patch_is_irreversible_require_approval_not_reversible() {
        let meta = metadata_for(&spec_named("apply_patch"));
        // The load-bearing assertion: NOT Reversible (git-can-revert is not a
        // reliable compensation path for the current executor).
        assert_eq!(meta.side_effect, SideEffectClass::Irreversible);
        assert_ne!(meta.side_effect, SideEffectClass::Reversible);
        assert_eq!(meta.approval_floor, PolicyDecision::RequireApproval);
        assert_eq!(meta.sink_classes, vec![SinkClass::FilePath]);
        assert_eq!(meta.resource_claims[0].namespace, "file");
        assert_eq!(meta.resource_claims[0].access, AccessMode::ExclusiveWrite);
        assert_eq!(
            meta.resource_claims[0].key_from_param.as_deref(),
            Some("path")
        );
        assert_eq!(meta.compensation_ref, None);
    }

    #[test]
    fn run_shell_is_shell_command_irreversible_require_approval() {
        let meta = metadata_for(&spec_named("run_shell"));
        assert_eq!(meta.side_effect, SideEffectClass::Irreversible);
        assert_eq!(meta.sink_classes, vec![SinkClass::ShellCommand]);
        assert_eq!(meta.approval_floor, PolicyDecision::RequireApproval);
        assert_eq!(meta.resource_claims[0].namespace, "workspace");
        assert_eq!(meta.resource_claims[0].access, AccessMode::ExclusiveWrite);
    }

    #[test]
    fn unknown_tool_defaults_to_most_restrictive() {
        let unknown = ToolSpec {
            function_name: "delete_everything".into(),
            tool: "fs".into(),
            action: "nuke".into(),
            description: "not in the host registry".into(),
            capability: None,
            uses_workspace: true,
            parameters_schema: json!({"type":"object"}),
        };
        let meta = metadata_for(&unknown);
        assert_eq!(meta.side_effect, SideEffectClass::Irreversible);
        assert_eq!(meta.sink_classes, vec![SinkClass::ShellCommand]);
        assert_eq!(meta.approval_floor, PolicyDecision::RequireApproval);
        assert!(!meta.supports_status_query);
        assert_eq!(meta.compensation_ref, None);
    }

    // ---- B3: six scopes built separately ----------------------------------

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn six_scopes_are_populated_and_independent() {
        let system = names(&["list_files", "read_file", "apply_patch"]);
        let user = system.clone(); // documented default (no allowed_tools field).
        let skill = names(&["read_file"]); // skill declares ONLY read_file.
        let env = system.clone();
        let models = names(&["llama"]);

        let ctx = build_resolution_context(&system, &user, &skill, &env, &models, None);

        // Every scope is populated (not accidentally None/ALL where it shouldn't be).
        assert_eq!(ctx.system.tools.allowed.as_ref().unwrap(), &system);
        assert_eq!(ctx.tenant.tools.allowed.as_ref().unwrap(), &system);
        assert_eq!(ctx.user.tools.allowed.as_ref().unwrap(), &user);
        assert_eq!(ctx.skill.tools.allowed.as_ref().unwrap(), &skill);
        // delegation = ALL (no parent agent).
        assert!(ctx.delegation.tools.allowed.is_none());
        assert_eq!(ctx.environment.tools.allowed.as_ref().unwrap(), &env);

        // Independence: skill is a SEPARATE, narrower field than the registry.
        assert_ne!(
            ctx.skill.tools.allowed.as_ref().unwrap(),
            ctx.system.tools.allowed.as_ref().unwrap()
        );

        // Models carry the same six-scope structure.
        assert_eq!(ctx.system.models.allowed.as_ref().unwrap(), &models);
        assert_eq!(ctx.tenant.models.allowed.as_ref().unwrap(), &models);
        assert_eq!(ctx.user.models.allowed.as_ref().unwrap(), &models);
        // skill_models unspecified ⇒ all-local.
        assert_eq!(ctx.skill.models.allowed.as_ref().unwrap(), &models);
        assert!(ctx.delegation.models.allowed.is_none());
        assert_eq!(ctx.environment.models.allowed.as_ref().unwrap(), &models);
    }

    #[test]
    fn skill_can_declare_a_narrower_model_set() {
        let tools = names(&["read_file"]);
        let models = names(&["llama", "qwen"]);
        let skill_models = names(&["llama"]);
        let ctx = build_resolution_context(
            &tools,
            &tools,
            &tools,
            &tools,
            &models,
            Some(&skill_models),
        );
        assert_eq!(ctx.skill.models.allowed.as_ref().unwrap(), &skill_models);
        // Host still serves both; the skill scope restricts.
        assert_eq!(ctx.system.models.allowed.as_ref().unwrap(), &models);
    }

    // ---- B3 end-to-end via the real resolver ------------------------------

    fn det_node(tool_id: &str) -> ExecNode {
        ExecNode {
            id: "n1".into(),
            kind: NodeKind::Deterministic,
            capability: vec![CapabilityAxis::Read],
            capability_ref: Some(tool_id.to_string()),
            inputs: vec![],
            output_schema: json!({"type": "object"}),
            side_effect: SE::ReadOnly,
            resource_claims: vec![],
            timeout: Duration::from_secs(30),
            criticality: NodeCriticality::Required,
            requires_approval: None,
            preconditions: vec![],
            postconditions: vec![],
            evaluator_ref: None,
        }
    }

    fn host_catalog() -> SpineCatalog {
        let models = vec![ResolvedModel {
            provider: "local".into(),
            model: "llama".into(),
            config_hash: "cfg".into(),
            sink_classes: vec![SinkClass::StructuredData],
        }];
        SpineCatalog::new(&specs(), models)
    }

    #[test]
    fn resolver_resolves_a_skill_declared_tool() {
        let catalog = host_catalog();
        let resolver = DefaultExecutorResolver::new(&catalog);
        let system = names(&["list_files", "read_file", "apply_patch", "run_shell"]);
        let skill = names(&["read_file"]);
        let ctx = build_resolution_context(
            &system, &system, &skill, &system, &names(&["llama"]), None,
        );
        // read_file IS declared by the skill ⇒ resolves, with real sink metadata.
        let resolved = resolver.resolve(&det_node("read_file"), &ctx).unwrap();
        match resolved {
            interpreter_protocol::traits::ResolvedExecutor::Tool { tool, .. } => {
                assert_eq!(tool.id, "read_file");
                assert_eq!(tool.sink_classes, vec![SinkClass::FilePath]);
            }
            _ => panic!("expected a tool executor"),
        }
    }

    #[test]
    fn skill_not_declaring_a_tool_excludes_it_not_in_intersection() {
        let catalog = host_catalog();
        let resolver = DefaultExecutorResolver::new(&catalog);
        let system = names(&["list_files", "read_file", "apply_patch", "run_shell"]);
        let skill = names(&["read_file"]); // apply_patch NOT declared by the skill.
        let ctx = build_resolution_context(
            &system, &system, &skill, &system, &names(&["llama"]), None,
        );
        // apply_patch is in system/tenant/user/env but NOT skill ⇒ fails closed
        // naming the skill scope (the effective intersection excludes it).
        let err = resolver
            .resolve(&det_node("apply_patch"), &ctx)
            .unwrap_err();
        assert_eq!(
            err,
            ResolveError::NotInIntersection {
                scope: "skill".into(),
                target: "apply_patch".into()
            }
        );
    }
}
