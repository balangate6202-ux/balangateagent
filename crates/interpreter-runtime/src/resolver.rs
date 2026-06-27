//! `DefaultExecutorResolver` — six-scope capability resolution with grant evidence
//! for BOTH tools and models (Task 3.2, contract A2).
//!
//! Dispatches on `node.kind` BEFORE resolving (a Semantic node never touches the
//! tool path):
//!
//! - `Deterministic` → TOOL path: the tool (`node.capability_ref`) must be present
//!   in the SIX-SCOPE intersection
//!   `system.tools ∩ tenant.tools ∩ user.tools ∩ skill.tools ∩ delegation.tools ∩
//!   environment.tools` (a scope's `ToolSet.allowed == None` means ALL — no
//!   restriction). Missing from ANY one scope ⇒ `ResolveError` (fail-closed).
//! - `Semantic` → MODEL path: the IDENTICAL six-scope intersection over `.models`.
//!   Model authority is NOT a simplified path — same intersection + per-scope
//!   evidence as tools.
//! - `SubAgent` → `ResolveError::UnsupportedNodeKind` (defense in depth; the
//!   primary reject is the structure validator).
//!
//! The resulting `CapabilityGrant.evidence` carries six per-scope hashes
//! (`canonical_hash` of each scope's relevant set), so the grant PROVES it came
//! from the intersection rather than an ad-hoc construction. `capability_grant_hash
//! = canonical_hash(&grant)` is computed by the caller (covers `target`+`evidence`).
//!
//! Deviation notes vs the A2 sketch:
//! - `ScopeSets` carries only name SETS (`ToolSet`/`ModelSet`), NOT per-tool axis
//!   maps, so `grant.axes = node.capability` (the requested axes). Per-axis
//!   adjudication is the `PolicyValidator::validate_authority_delta` job; the
//!   resolver's job is the executor-presence intersection + evidence.
//! - `ResolvedTool`/`ResolvedModel` carry version/sink_classes/recovery flags that
//!   the `ResolutionContext` does not hold, so a `ToolCatalog`/`ModelCatalog`
//!   (injected) supplies that metadata once the executor is confirmed in-scope.
//!   A confirmed-in-scope tool/model missing from the catalog ⇒
//!   `ResolveError::Unavailable` (fail-closed).

use interpreter_protocol::graph::{ExecNode, NodeKind};
use interpreter_protocol::hash::canonical_hash;
use interpreter_protocol::invocation::{ExecutorTarget, ModelIdentity, ToolIdentity};
use interpreter_protocol::traits::{
    CapabilityGrant, GrantEvidence, ResolutionContext, ResolveError, ResolvedExecutor,
    ResolvedModel, ResolvedTool, ScopeSets,
};

/// Supplies the concrete metadata for a confirmed-in-scope tool/model. The
/// `ResolutionContext` only proves authority (name sets); the catalog provides the
/// resolved identity + sink_classes + recovery capabilities.
pub trait ExecutorCatalog {
    fn tool(&self, tool_id: &str) -> Option<ResolvedTool>;
    fn model(&self, model_id: &str) -> Option<ResolvedModel>;
}

/// The default six-scope resolver. Holds a catalog for resolved-executor metadata.
pub struct DefaultExecutorResolver<'a> {
    catalog: &'a dyn ExecutorCatalog,
}

impl<'a> DefaultExecutorResolver<'a> {
    pub fn new(catalog: &'a dyn ExecutorCatalog) -> Self {
        Self { catalog }
    }

    /// Test whether `name` is permitted by a single scope's allow-list. `None`
    /// (no restriction) means ALL; `Some(list)` requires membership.
    fn scope_permits(allowed: &Option<Vec<String>>, name: &str) -> bool {
        match allowed {
            None => true,
            Some(list) => list.iter().any(|allowed_name| allowed_name == name),
        }
    }

    /// Build the six per-scope evidence hashes for the TOOL axis. Each hash is over
    /// that scope's `tools.allowed` set (the authority basis for the grant).
    fn tool_evidence(ctx: &ResolutionContext) -> Result<GrantEvidence, ResolveError> {
        Ok(GrantEvidence {
            system_hash: hash_tools(&ctx.system)?,
            tenant_hash: hash_tools(&ctx.tenant)?,
            user_hash: hash_tools(&ctx.user)?,
            skill_hash: hash_tools(&ctx.skill)?,
            delegation_hash: hash_tools(&ctx.delegation)?,
            environment_hash: hash_tools(&ctx.environment)?,
        })
    }

    /// Build the six per-scope evidence hashes for the MODEL axis.
    fn model_evidence(ctx: &ResolutionContext) -> Result<GrantEvidence, ResolveError> {
        Ok(GrantEvidence {
            system_hash: hash_models(&ctx.system)?,
            tenant_hash: hash_models(&ctx.tenant)?,
            user_hash: hash_models(&ctx.user)?,
            skill_hash: hash_models(&ctx.skill)?,
            delegation_hash: hash_models(&ctx.delegation)?,
            environment_hash: hash_models(&ctx.environment)?,
        })
    }

    fn resolve_tool(
        &self,
        node: &ExecNode,
        ctx: &ResolutionContext,
    ) -> Result<ResolvedExecutor, ResolveError> {
        let tool_id = node
            .capability_ref
            .as_deref()
            .ok_or_else(|| ResolveError::Unavailable(
                "Deterministic node has no capability_ref".to_string(),
            ))?;

        // Six-scope intersection: present in EVERY scope (None ⇒ ALL). The first
        // scope that excludes the tool fails closed, naming that scope.
        let scopes: [(&str, &ScopeSets); 6] = [
            ("system", &ctx.system),
            ("tenant", &ctx.tenant),
            ("user", &ctx.user),
            ("skill", &ctx.skill),
            ("delegation", &ctx.delegation),
            ("environment", &ctx.environment),
        ];
        for (scope_name, scope) in scopes {
            if !Self::scope_permits(&scope.tools.allowed, tool_id) {
                return Err(ResolveError::NotInIntersection {
                    scope: scope_name.to_string(),
                    target: tool_id.to_string(),
                });
            }
        }

        // Confirmed in-scope → fetch concrete metadata (fail-closed if absent).
        let tool = self
            .catalog
            .tool(tool_id)
            .ok_or_else(|| ResolveError::Unavailable(format!("tool not in catalog: {tool_id}")))?;

        let grant = CapabilityGrant {
            target: ExecutorTarget::Tool(ToolIdentity {
                id: tool.id.clone(),
                version: tool.version.clone(),
            }),
            // Requested axes (per-axis adjudication is the PolicyValidator's job).
            axes: node.capability.clone(),
            evidence: Self::tool_evidence(ctx)?,
        };

        Ok(ResolvedExecutor::Tool { tool, grant })
    }

    fn resolve_model(
        &self,
        node: &ExecNode,
        ctx: &ResolutionContext,
    ) -> Result<ResolvedExecutor, ResolveError> {
        // A Semantic node identifies its model via capability_ref; if absent, the
        // resolution context still must produce a model. We require a capability_ref
        // as the model id (the catalog maps it to provider/model/config).
        let model_id = node
            .capability_ref
            .as_deref()
            .ok_or_else(|| ResolveError::Unavailable(
                "Semantic node has no capability_ref (model id)".to_string(),
            ))?;

        let scopes: [(&str, &ScopeSets); 6] = [
            ("system", &ctx.system),
            ("tenant", &ctx.tenant),
            ("user", &ctx.user),
            ("skill", &ctx.skill),
            ("delegation", &ctx.delegation),
            ("environment", &ctx.environment),
        ];
        for (scope_name, scope) in scopes {
            if !Self::scope_permits(&scope.models.allowed, model_id) {
                return Err(ResolveError::NotInIntersection {
                    scope: scope_name.to_string(),
                    target: model_id.to_string(),
                });
            }
        }

        let model = self
            .catalog
            .model(model_id)
            .ok_or_else(|| ResolveError::Unavailable(format!("model not in catalog: {model_id}")))?;

        let grant = CapabilityGrant {
            target: ExecutorTarget::Model(ModelIdentity {
                provider: model.provider.clone(),
                model: model.model.clone(),
                config_hash: model.config_hash.clone(),
            }),
            axes: node.capability.clone(),
            evidence: Self::model_evidence(ctx)?,
        };

        Ok(ResolvedExecutor::Model { model, grant })
    }
}

/// Hash a scope's tool allow-list (the authority basis). A canonicalization error
/// is surfaced as `ResolveError::Unavailable` (the scope set is unhashable —
/// fail-closed).
fn hash_tools(scope: &ScopeSets) -> Result<String, ResolveError> {
    canonical_hash(&scope.tools)
        .map_err(|err| ResolveError::Unavailable(format!("tool scope not hashable: {err}")))
}

fn hash_models(scope: &ScopeSets) -> Result<String, ResolveError> {
    canonical_hash(&scope.models)
        .map_err(|err| ResolveError::Unavailable(format!("model scope not hashable: {err}")))
}

impl interpreter_protocol::traits::ExecutorResolver for DefaultExecutorResolver<'_> {
    fn resolve(
        &self,
        node: &ExecNode,
        ctx: &ResolutionContext,
    ) -> Result<ResolvedExecutor, ResolveError> {
        // Dispatch on kind BEFORE resolving (A2).
        match node.kind {
            NodeKind::Deterministic => self.resolve_tool(node, ctx),
            NodeKind::Semantic => self.resolve_model(node, ctx),
            NodeKind::SubAgent => Err(ResolveError::UnsupportedNodeKind(NodeKind::SubAgent)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_contracts::CapabilityAxis;
    use interpreter_protocol::approval::SinkClass;
    use interpreter_protocol::graph::{NodeCriticality, SideEffectClass};
    use interpreter_protocol::traits::{ExecutorResolver, ModelSet, ToolSet};
    use serde_json::json;
    use std::time::Duration;

    // ---- Catalog test double ---------------------------------------------

    struct StubCatalog;

    impl ExecutorCatalog for StubCatalog {
        fn tool(&self, tool_id: &str) -> Option<ResolvedTool> {
            if tool_id == "trade.place" {
                Some(ResolvedTool {
                    id: tool_id.to_string(),
                    version: "1.0".into(),
                    supports_status_query: true,
                    supports_rollback: false,
                    supports_commit_prepared: false,
                    compensation_ref: None,
                    sink_classes: vec![SinkClass::TradeInstruction],
                })
            } else {
                None
            }
        }
        fn model(&self, model_id: &str) -> Option<ResolvedModel> {
            if model_id == "llm.summarize" {
                Some(ResolvedModel {
                    provider: "local".into(),
                    model: "llama".into(),
                    config_hash: "cfg".into(),
                    sink_classes: vec![SinkClass::StructuredData],
                })
            } else {
                None
            }
        }
    }

    fn node(kind: NodeKind, capability_ref: Option<&str>) -> ExecNode {
        ExecNode {
            id: "n1".into(),
            kind,
            capability: vec![CapabilityAxis::Read, CapabilityAxis::Network],
            capability_ref: capability_ref.map(|s| s.to_string()),
            inputs: vec![],
            output_schema: json!({"type": "object"}),
            side_effect: SideEffectClass::Reversible,
            resource_claims: vec![],
            timeout: Duration::from_secs(30),
            criticality: NodeCriticality::Required,
            requires_approval: None,
            preconditions: vec![],
            postconditions: vec![],
            evaluator_ref: None,
        }
    }

    /// A scope sets value with the given tool/model allow lists.
    fn scope(tools: Option<Vec<&str>>, models: Option<Vec<&str>>) -> ScopeSets {
        ScopeSets {
            tools: ToolSet {
                allowed: tools.map(|v| v.into_iter().map(String::from).collect()),
            },
            models: ModelSet {
                allowed: models.map(|v| v.into_iter().map(String::from).collect()),
            },
        }
    }

    /// A context where every scope permits the tool `trade.place` and model
    /// `llm.summarize` (all six scopes None ⇒ ALL by default unless overridden).
    fn permissive_ctx() -> ResolutionContext {
        let all = || scope(None, None);
        ResolutionContext {
            system: all(),
            tenant: all(),
            user: all(),
            skill: all(),
            delegation: all(),
            environment: all(),
        }
    }

    #[test]
    fn tool_present_in_all_six_scopes_resolves_with_six_evidence_hashes() {
        let catalog = StubCatalog;
        let resolver = DefaultExecutorResolver::new(&catalog);
        // Every scope explicitly lists the tool.
        let listed = || scope(Some(vec!["trade.place"]), None);
        let ctx = ResolutionContext {
            system: listed(),
            tenant: listed(),
            user: listed(),
            skill: listed(),
            delegation: listed(),
            environment: listed(),
        };
        let resolved = resolver
            .resolve(&node(NodeKind::Deterministic, Some("trade.place")), &ctx)
            .unwrap();
        match resolved {
            ResolvedExecutor::Tool { grant, tool } => {
                assert_eq!(tool.id, "trade.place");
                // Six per-scope evidence hashes, all populated (64-char blake3 hex).
                let ev = &grant.evidence;
                for h in [
                    &ev.system_hash,
                    &ev.tenant_hash,
                    &ev.user_hash,
                    &ev.skill_hash,
                    &ev.delegation_hash,
                    &ev.environment_hash,
                ] {
                    assert_eq!(h.len(), 64);
                }
                // capability_grant_hash (computed by caller) serializes cleanly.
                let grant_hash = canonical_hash(&grant).unwrap();
                assert_eq!(grant_hash.len(), 64);
                assert_eq!(grant.axes, vec![CapabilityAxis::Read, CapabilityAxis::Network]);
            }
            _ => panic!("expected a tool executor"),
        }
    }

    #[test]
    fn tool_missing_from_any_one_scope_fails_closed() {
        let catalog = StubCatalog;
        let resolver = DefaultExecutorResolver::new(&catalog);
        // user scope excludes the tool (allows only some other tool).
        let mut ctx = permissive_ctx();
        ctx.user = scope(Some(vec!["other.tool"]), None);
        let err = resolver
            .resolve(&node(NodeKind::Deterministic, Some("trade.place")), &ctx)
            .unwrap_err();
        assert_eq!(
            err,
            ResolveError::NotInIntersection {
                scope: "user".into(),
                target: "trade.place".into()
            }
        );
    }

    #[test]
    fn semantic_node_resolves_via_model_intersection() {
        let catalog = StubCatalog;
        let resolver = DefaultExecutorResolver::new(&catalog);
        let listed = || scope(None, Some(vec!["llm.summarize"]));
        let ctx = ResolutionContext {
            system: listed(),
            tenant: listed(),
            user: listed(),
            skill: listed(),
            delegation: listed(),
            environment: listed(),
        };
        let resolved = resolver
            .resolve(&node(NodeKind::Semantic, Some("llm.summarize")), &ctx)
            .unwrap();
        match resolved {
            ResolvedExecutor::Model { grant, model } => {
                assert_eq!(model.model, "llama");
                // Same per-scope evidence as tools — model authority not simplified.
                assert_eq!(grant.evidence.tenant_hash.len(), 64);
            }
            _ => panic!("expected a model executor"),
        }
    }

    #[test]
    fn model_missing_from_one_scope_fails_closed() {
        let catalog = StubCatalog;
        let resolver = DefaultExecutorResolver::new(&catalog);
        let mut ctx = permissive_ctx();
        ctx.tenant = scope(None, Some(vec!["other.model"]));
        let err = resolver
            .resolve(&node(NodeKind::Semantic, Some("llm.summarize")), &ctx)
            .unwrap_err();
        assert_eq!(
            err,
            ResolveError::NotInIntersection {
                scope: "tenant".into(),
                target: "llm.summarize".into()
            }
        );
    }

    #[test]
    fn subagent_node_is_unsupported_kind() {
        let catalog = StubCatalog;
        let resolver = DefaultExecutorResolver::new(&catalog);
        let err = resolver
            .resolve(&node(NodeKind::SubAgent, None), &permissive_ctx())
            .unwrap_err();
        assert_eq!(err, ResolveError::UnsupportedNodeKind(NodeKind::SubAgent));
    }

    #[test]
    fn evidence_hash_changes_when_a_scope_set_changes() {
        let catalog = StubCatalog;
        let resolver = DefaultExecutorResolver::new(&catalog);
        let ctx1 = permissive_ctx();
        let grant1 = match resolver
            .resolve(&node(NodeKind::Deterministic, Some("trade.place")), &ctx1)
            .unwrap()
        {
            ResolvedExecutor::Tool { grant, .. } => grant,
            _ => unreachable!(),
        };

        // Tighten the tenant scope to an explicit list (still includes the tool).
        let mut ctx2 = permissive_ctx();
        ctx2.tenant = scope(Some(vec!["trade.place"]), None);
        let grant2 = match resolver
            .resolve(&node(NodeKind::Deterministic, Some("trade.place")), &ctx2)
            .unwrap()
        {
            ResolvedExecutor::Tool { grant, .. } => grant,
            _ => unreachable!(),
        };

        // The tenant evidence hash changed (None set vs explicit-list set), and so
        // does the overall grant hash.
        assert_ne!(grant1.evidence.tenant_hash, grant2.evidence.tenant_hash);
        assert_ne!(
            canonical_hash(&grant1).unwrap(),
            canonical_hash(&grant2).unwrap()
        );
    }

    #[test]
    fn in_scope_tool_missing_from_catalog_is_unavailable() {
        let catalog = StubCatalog;
        let resolver = DefaultExecutorResolver::new(&catalog);
        // Tool authorized in all scopes but not present in the catalog.
        let listed = || scope(Some(vec!["ghost.tool"]), None);
        let ctx = ResolutionContext {
            system: listed(),
            tenant: listed(),
            user: listed(),
            skill: listed(),
            delegation: listed(),
            environment: listed(),
        };
        let err = resolver
            .resolve(&node(NodeKind::Deterministic, Some("ghost.tool")), &ctx)
            .unwrap_err();
        assert!(matches!(err, ResolveError::Unavailable(_)));
    }
}
