//! `DefaultPolicyEngine` + `DefaultTaintPolicy` — multi-party policy with CORRECTED
//! strictness and SinkClass-keyed taint (Task 3.3, contract A4).
//!
//! `DefaultPolicyEngine.decide(node, executor, arg_envelopes)` combines per-party
//! `PolicyDecision`s into an `EffectivePolicyDecision`:
//!
//! - SKILL party comes from `node.requires_approval` (a `mode != Never` policy ⇒
//!   `RequireApproval`, contributing its mode/ttl/risk_rule/reason).
//! - SYSTEM/TENANT/USER/TOOL/ENVIRONMENT parties are injected configuration
//!   (`PartyPolicies`) — the protocol `decide` signature does NOT pass them, so they
//!   live on the engine (deviation note below).
//! - A `SideEffectClass::Irreversible` node FLOORS the decision at
//!   `RequireApproval` even if every party allows.
//! - The TAINT party comes from `DefaultTaintPolicy` evaluated over every arg
//!   envelope against the executor's `sink_classes` + the node side-effect.
//!
//! Combine rules (A4):
//! - `final_decision` = strictest: `Deny > RequireApproval > Allow`.
//! - `effective_approval = Some(..)` IFF `final_decision == RequireApproval`, with:
//!     - `mode` = strictest over requiring parties (`Always > OncePerInvocation >
//!       OncePerNode > Never`),
//!     - `risk_rule` = strictest = triggers at the LOWEST risk
//!       (`AnyRisk > MediumOrAbove > HighOnly`) — the CORRECTED rule; a tenant's
//!       `MediumOrAbove` is NOT loosened by a tool's `HighOnly`,
//!     - `ttl` = MIN over requiring parties,
//!     - `reasons` accumulated.
//!
//! `DefaultTaintPolicy.evaluate(trust, taint, sink)` (A4 min hard rules): an
//! `Untrusted` value OR one carrying `PromptInjectionSuspected` reaching a
//! dangerous sink (`ShellCommand|Sql|TradeInstruction|ExternalDataEgress|
//! ModelSystemInstruction`) ⇒ `Deny`; reaching `FilePath|Url` ⇒ `RequireApproval`;
//! `StructuredData` / a trusted-clean value ⇒ `Allow`.
//!
//! Granularity note (A4): the protocol `TaintPolicy::evaluate` is keyed on a single
//! `SinkClass`, and `arg_envelopes` are NOT mapped per-param to sinks in the v1
//! types. So the engine applies the taint rule against the SET of the executor's
//! resolved `sink_classes` (the worst-case sink the tainted value could reach) plus
//! the node `side_effect`. This is conservative (fail-closed): a tool that declares
//! a `Sql` sink anywhere is gated/denied for tainted input even if a particular arg
//! would not reach it. Per-param sink mapping is a follow-up.

use std::collections::BTreeMap;
use std::time::Duration;

use interpreter_protocol::approval::{
    ApprovalRiskRule, EffectiveApprovalPolicy, EffectivePolicyDecision, PolicyDecision,
    PolicySources, SinkClass,
};
use interpreter_protocol::data::{DataEnvelope, TaintLabel, TrustLevel};
use interpreter_protocol::graph::{ApprovalMode, ApprovalPolicy, ExecNode, SideEffectClass};
use interpreter_protocol::traits::{PolicyEngine, ResolvedExecutor, TaintPolicy};

// ---------------------------------------------------------------------------
// Strictness helpers
// ---------------------------------------------------------------------------

/// Strictest-wins for a `PolicyDecision`: `Deny > RequireApproval > Allow`.
fn decision_rank(decision: PolicyDecision) -> u8 {
    match decision {
        PolicyDecision::Allow => 0,
        PolicyDecision::RequireApproval => 1,
        PolicyDecision::Deny => 2,
    }
}

fn stricter_decision(a: PolicyDecision, b: PolicyDecision) -> PolicyDecision {
    if decision_rank(a) >= decision_rank(b) {
        a
    } else {
        b
    }
}

/// Strictest-wins for an `ApprovalMode`: `Always > OncePerInvocation > OncePerNode
/// > Never`.
fn mode_rank(mode: ApprovalMode) -> u8 {
    match mode {
        ApprovalMode::Never => 0,
        ApprovalMode::OncePerNode => 1,
        ApprovalMode::OncePerInvocation => 2,
        ApprovalMode::Always => 3,
    }
}

fn stricter_mode(a: ApprovalMode, b: ApprovalMode) -> ApprovalMode {
    if mode_rank(a) >= mode_rank(b) {
        a
    } else {
        b
    }
}

/// CORRECTED strictness for `ApprovalRiskRule`: the strictest rule triggers
/// approval at the LOWEST risk — `AnyRisk > MediumOrAbove > HighOnly`. This
/// REPLACES the reversed `max(min_risk)` semantics; a tenant's `MediumOrAbove`
/// must NOT be loosened by a tool's `HighOnly`.
fn risk_rank(rule: ApprovalRiskRule) -> u8 {
    match rule {
        ApprovalRiskRule::HighOnly => 0,
        ApprovalRiskRule::MediumOrAbove => 1,
        ApprovalRiskRule::AnyRisk => 2,
    }
}

fn stricter_risk(a: ApprovalRiskRule, b: ApprovalRiskRule) -> ApprovalRiskRule {
    if risk_rank(a) >= risk_rank(b) {
        a
    } else {
        b
    }
}

// ---------------------------------------------------------------------------
// DefaultTaintPolicy (A4)
// ---------------------------------------------------------------------------

/// The default SinkClass-keyed taint policy.
#[derive(Clone, Debug, Default)]
pub struct DefaultTaintPolicy;

/// Sinks where a tainted value is catastrophic ⇒ `Deny`.
fn is_deny_sink(sink: SinkClass) -> bool {
    matches!(
        sink,
        SinkClass::ShellCommand
            | SinkClass::Sql
            | SinkClass::TradeInstruction
            | SinkClass::ExternalDataEgress
            | SinkClass::ModelSystemInstruction
    )
}

/// Sinks where a tainted value is dangerous-but-gateable ⇒ `RequireApproval`.
fn is_gate_sink(sink: SinkClass) -> bool {
    matches!(sink, SinkClass::FilePath | SinkClass::Url)
}

impl TaintPolicy for DefaultTaintPolicy {
    fn evaluate(
        &self,
        trust: TrustLevel,
        taint: &[TaintLabel],
        sink: SinkClass,
    ) -> PolicyDecision {
        let is_tainted = trust == TrustLevel::Untrusted
            || taint.contains(&TaintLabel::PromptInjectionSuspected);
        if !is_tainted {
            // A trusted-clean value is fine for any sink.
            return PolicyDecision::Allow;
        }
        if is_deny_sink(sink) {
            PolicyDecision::Deny
        } else if is_gate_sink(sink) {
            PolicyDecision::RequireApproval
        } else {
            // StructuredData / pure-read.
            PolicyDecision::Allow
        }
    }
}

// ---------------------------------------------------------------------------
// Party policies (injected configuration)
// ---------------------------------------------------------------------------

/// A single non-skill party's stance. `decision` is its base contribution; the
/// approval knobs (`mode`/`ttl`/`risk_rule`/`reason`) only matter when it
/// contributes `RequireApproval`.
#[derive(Clone, Debug)]
pub struct PartyPolicy {
    pub decision: PolicyDecision,
    pub mode: ApprovalMode,
    pub ttl: Duration,
    pub risk_rule: ApprovalRiskRule,
    pub reason: String,
}

impl PartyPolicy {
    /// A party that allows unconditionally (contributes nothing to approval).
    pub fn allow() -> Self {
        PartyPolicy {
            decision: PolicyDecision::Allow,
            mode: ApprovalMode::Never,
            ttl: Duration::ZERO,
            risk_rule: ApprovalRiskRule::HighOnly,
            reason: String::new(),
        }
    }

    /// A party that requires approval with the given knobs.
    pub fn require(
        mode: ApprovalMode,
        ttl: Duration,
        risk_rule: ApprovalRiskRule,
        reason: impl Into<String>,
    ) -> Self {
        PartyPolicy {
            decision: PolicyDecision::RequireApproval,
            mode,
            ttl,
            risk_rule,
            reason: reason.into(),
        }
    }

    /// A party that denies unconditionally.
    pub fn deny(reason: impl Into<String>) -> Self {
        PartyPolicy {
            decision: PolicyDecision::Deny,
            mode: ApprovalMode::Never,
            ttl: Duration::ZERO,
            risk_rule: ApprovalRiskRule::HighOnly,
            reason: reason.into(),
        }
    }
}

/// The five non-skill, non-taint parties' injected stances.
#[derive(Clone, Debug)]
pub struct PartyPolicies {
    pub system: PartyPolicy,
    pub tenant: PartyPolicy,
    pub user: PartyPolicy,
    pub tool: PartyPolicy,
    pub environment: PartyPolicy,
}

impl Default for PartyPolicies {
    fn default() -> Self {
        PartyPolicies {
            system: PartyPolicy::allow(),
            tenant: PartyPolicy::allow(),
            user: PartyPolicy::allow(),
            tool: PartyPolicy::allow(),
            environment: PartyPolicy::allow(),
        }
    }
}

// ---------------------------------------------------------------------------
// DefaultPolicyEngine (A4)
// ---------------------------------------------------------------------------

/// The default multi-party policy engine.
#[derive(Clone, Debug)]
pub struct DefaultPolicyEngine {
    parties: PartyPolicies,
    taint: DefaultTaintPolicy,
}

impl DefaultPolicyEngine {
    pub fn new(parties: PartyPolicies) -> Self {
        Self {
            parties,
            taint: DefaultTaintPolicy,
        }
    }

    /// The skill party's contribution, derived from `node.requires_approval`.
    /// A `mode == Never` (or absent) policy contributes `Allow`.
    fn skill_party(node: &ExecNode) -> (PolicyDecision, Option<&ApprovalPolicy>) {
        match &node.requires_approval {
            Some(policy) if policy.mode != ApprovalMode::Never => {
                (PolicyDecision::RequireApproval, Some(policy))
            }
            _ => (PolicyDecision::Allow, None),
        }
    }

    /// Evaluate the taint party over every arg envelope against the executor's
    /// resolved sink classes (worst-case) + node side-effect. Returns the strictest
    /// taint decision across all (envelope × sink) pairs.
    fn taint_party(
        &self,
        executor: &ResolvedExecutor,
        side_effect: SideEffectClass,
        arg_envelopes: &BTreeMap<String, DataEnvelope>,
    ) -> PolicyDecision {
        let sink_classes: &[SinkClass] = match executor {
            ResolvedExecutor::Tool { tool, .. } => &tool.sink_classes,
            ResolvedExecutor::Model { model, .. } => &model.sink_classes,
        };

        let mut decision = PolicyDecision::Allow;
        for envelope in arg_envelopes.values() {
            for &sink in sink_classes {
                let d = self
                    .taint
                    .evaluate(envelope.trust, &envelope.taint, sink);
                decision = stricter_decision(decision, d);
            }
            // A Reversible/Irreversible write of a tainted value, even with no
            // dangerous declared sink, is gated (A4 "any Reversible write").
            let is_tainted = envelope.trust == TrustLevel::Untrusted
                || envelope.taint.contains(&TaintLabel::PromptInjectionSuspected);
            if is_tainted
                && matches!(
                    side_effect,
                    SideEffectClass::Reversible | SideEffectClass::Irreversible
                )
            {
                decision = stricter_decision(decision, PolicyDecision::RequireApproval);
            }
        }
        decision
    }
}

impl PolicyEngine for DefaultPolicyEngine {
    fn decide(
        &self,
        node: &ExecNode,
        executor: &ResolvedExecutor,
        arg_envelopes: &BTreeMap<String, DataEnvelope>,
    ) -> EffectivePolicyDecision {
        let (skill_decision, skill_policy) = Self::skill_party(node);
        let taint_decision = self.taint_party(executor, node.side_effect, arg_envelopes);

        let sources = PolicySources {
            skill: skill_decision,
            system: self.parties.system.decision,
            tenant: self.parties.tenant.decision,
            user: self.parties.user.decision,
            tool: self.parties.tool.decision,
            environment: self.parties.environment.decision,
            taint: taint_decision,
        };

        // final_decision = strictest across every party + the Irreversible floor.
        let mut final_decision = PolicyDecision::Allow;
        for d in [
            sources.skill,
            sources.system,
            sources.tenant,
            sources.user,
            sources.tool,
            sources.environment,
            sources.taint,
        ] {
            final_decision = stricter_decision(final_decision, d);
        }
        // Irreversible floor: even an all-Allow node requires approval.
        if node.side_effect == SideEffectClass::Irreversible {
            final_decision = stricter_decision(final_decision, PolicyDecision::RequireApproval);
        }

        let effective_approval = if final_decision == PolicyDecision::RequireApproval {
            Some(self.combine_approval(node, skill_policy, taint_decision))
        } else {
            None
        };

        EffectivePolicyDecision {
            sources,
            final_decision,
            effective_approval,
        }
    }
}

impl DefaultPolicyEngine {
    /// Combine the approval knobs over every party that contributes
    /// `RequireApproval` (skill / the five injected parties / the Irreversible floor
    /// / the taint party). mode strictest, risk_rule strictest, ttl MIN, reasons
    /// accumulated.
    fn combine_approval(
        &self,
        node: &ExecNode,
        skill_policy: Option<&ApprovalPolicy>,
        taint_decision: PolicyDecision,
    ) -> EffectiveApprovalPolicy {
        let mut mode = ApprovalMode::Never;
        let mut risk_rule = ApprovalRiskRule::HighOnly;
        let mut ttl: Option<Duration> = None;
        let mut reasons: Vec<String> = Vec::new();

        let mut absorb = |m: ApprovalMode, r: ApprovalRiskRule, t: Duration, reason: &str| {
            mode = stricter_mode(mode, m);
            risk_rule = stricter_risk(risk_rule, r);
            ttl = Some(match ttl {
                Some(existing) => existing.min(t),
                None => t,
            });
            if !reason.is_empty() {
                reasons.push(reason.to_string());
            }
        };

        // Skill party.
        if let Some(policy) = skill_policy {
            absorb(policy.mode, policy.risk_rule, policy.ttl, &policy.reason);
        }

        // Injected parties that require approval.
        for (party, label) in [
            (&self.parties.system, "system"),
            (&self.parties.tenant, "tenant"),
            (&self.parties.user, "user"),
            (&self.parties.tool, "tool"),
            (&self.parties.environment, "environment"),
        ] {
            if party.decision == PolicyDecision::RequireApproval {
                let reason = if party.reason.is_empty() {
                    label.to_string()
                } else {
                    party.reason.clone()
                };
                absorb(party.mode, party.risk_rule, party.ttl, &reason);
            }
        }

        // Irreversible floor contributes a baseline requirement if nothing else
        // set the knobs (so a pure-Irreversible-floor approval still has a mode/ttl).
        if node.side_effect == SideEffectClass::Irreversible {
            absorb(
                ApprovalMode::OncePerInvocation,
                ApprovalRiskRule::AnyRisk,
                node.timeout,
                "irreversible side-effect",
            );
        }

        // Taint-driven gate contributes a reason (and a conservative baseline).
        if taint_decision == PolicyDecision::RequireApproval {
            absorb(
                ApprovalMode::OncePerInvocation,
                ApprovalRiskRule::AnyRisk,
                node.timeout,
                "tainted input into a gateable sink",
            );
        }

        EffectiveApprovalPolicy {
            mode,
            ttl: ttl.unwrap_or(node.timeout),
            risk_rule,
            reasons,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_contracts::CapabilityAxis;
    use interpreter_protocol::data::{DataEnvelope, Provenance, ProvenanceKind};
    use interpreter_protocol::graph::{NodeCriticality, NodeKind};
    use interpreter_protocol::hash::canonical_hash;
    use interpreter_protocol::invocation::ToolIdentity;
    use interpreter_protocol::traits::{
        CapabilityGrant, GrantEvidence, ResolvedExecutor, ResolvedTool,
    };
    use chrono::Utc;
    use serde_json::json;
    use std::time::Duration;

    // ---- Builders --------------------------------------------------------

    fn node_with(
        side_effect: SideEffectClass,
        requires_approval: Option<ApprovalPolicy>,
    ) -> ExecNode {
        ExecNode {
            id: "n1".into(),
            kind: NodeKind::Deterministic,
            capability: vec![CapabilityAxis::Write],
            capability_ref: Some("trade.place".into()),
            inputs: vec![],
            output_schema: json!({"type": "object"}),
            side_effect,
            resource_claims: vec![],
            timeout: Duration::from_secs(120),
            criticality: NodeCriticality::Required,
            requires_approval,
            preconditions: vec![],
            postconditions: vec![],
            evaluator_ref: None,
        }
    }

    fn tool_executor(sink_classes: Vec<SinkClass>) -> ResolvedExecutor {
        ResolvedExecutor::Tool {
            tool: ResolvedTool {
                id: "trade.place".into(),
                version: "1".into(),
                supports_status_query: false,
                supports_rollback: false,
                supports_commit_prepared: false,
                compensation_ref: None,
                sink_classes,
            },
            grant: CapabilityGrant {
                target: interpreter_protocol::invocation::ExecutorTarget::Tool(ToolIdentity {
                    id: "trade.place".into(),
                    version: "1".into(),
                }),
                axes: vec![CapabilityAxis::Write],
                evidence: GrantEvidence {
                    system_hash: "s".into(),
                    tenant_hash: "t".into(),
                    user_hash: "u".into(),
                    skill_hash: "k".into(),
                    delegation_hash: "d".into(),
                    environment_hash: "e".into(),
                },
            },
        }
    }

    fn untrusted_envelope() -> BTreeMap<String, DataEnvelope> {
        let mut m = BTreeMap::new();
        m.insert(
            "p".to_string(),
            DataEnvelope::user(
                json!("'; DROP TABLE users; --"),
                vec![Provenance {
                    source_kind: ProvenanceKind::User,
                    source_id: "u".into(),
                    produced_at: Utc::now(),
                    content_hash: "h".into(),
                }],
            ),
        );
        m
    }

    fn clean_trusted_envelope() -> BTreeMap<String, DataEnvelope> {
        let mut m = BTreeMap::new();
        m.insert(
            "p".to_string(),
            DataEnvelope::trusted(json!("ok"), vec![], vec![TaintLabel::SkillSupplied]),
        );
        m
    }

    fn approval_policy(
        mode: ApprovalMode,
        risk_rule: ApprovalRiskRule,
        ttl_secs: u64,
        reason: &str,
    ) -> ApprovalPolicy {
        ApprovalPolicy {
            reason: reason.into(),
            mode,
            risk_rule,
            ttl: Duration::from_secs(ttl_secs),
        }
    }

    // ---- Corrected risk-rule strictness (CRITICAL) -----------------------

    #[test]
    fn tenant_medium_not_loosened_by_tool_high_only() {
        // tenant MediumOrAbove + tool HighOnly ⇒ effective MediumOrAbove (stricter,
        // lower trigger threshold) — NOT loosened to HighOnly.
        let parties = PartyPolicies {
            tenant: PartyPolicy::require(
                ApprovalMode::OncePerInvocation,
                Duration::from_secs(300),
                ApprovalRiskRule::MediumOrAbove,
                "tenant",
            ),
            tool: PartyPolicy::require(
                ApprovalMode::OncePerInvocation,
                Duration::from_secs(600),
                ApprovalRiskRule::HighOnly,
                "tool",
            ),
            ..PartyPolicies::default()
        };
        let engine = DefaultPolicyEngine::new(parties);
        let decision = engine.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        assert_eq!(decision.final_decision, PolicyDecision::RequireApproval);
        let approval = decision.effective_approval.unwrap();
        assert_eq!(approval.risk_rule, ApprovalRiskRule::MediumOrAbove);
        // ttl = min(300, 600) = 300.
        assert_eq!(approval.ttl, Duration::from_secs(300));
    }

    #[test]
    fn risk_rule_strictness_anyrisk_dominates() {
        let parties = PartyPolicies {
            tenant: PartyPolicy::require(
                ApprovalMode::OncePerNode,
                Duration::from_secs(300),
                ApprovalRiskRule::MediumOrAbove,
                "tenant",
            ),
            user: PartyPolicy::require(
                ApprovalMode::Always,
                Duration::from_secs(60),
                ApprovalRiskRule::AnyRisk,
                "user",
            ),
            ..PartyPolicies::default()
        };
        let engine = DefaultPolicyEngine::new(parties);
        let decision = engine.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        let approval = decision.effective_approval.unwrap();
        assert_eq!(approval.risk_rule, ApprovalRiskRule::AnyRisk);
        // mode strictest = Always; ttl = min(300, 60) = 60.
        assert_eq!(approval.mode, ApprovalMode::Always);
        assert_eq!(approval.ttl, Duration::from_secs(60));
    }

    // ---- Deny dominance --------------------------------------------------

    #[test]
    fn tenant_deny_dominates() {
        let parties = PartyPolicies {
            tenant: PartyPolicy::deny("tenant ban"),
            user: PartyPolicy::require(
                ApprovalMode::Always,
                Duration::from_secs(60),
                ApprovalRiskRule::AnyRisk,
                "user",
            ),
            ..PartyPolicies::default()
        };
        let engine = DefaultPolicyEngine::new(parties);
        let decision = engine.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        assert_eq!(decision.final_decision, PolicyDecision::Deny);
        // No effective approval when denied.
        assert!(decision.effective_approval.is_none());
    }

    // ---- Irreversible floor ---------------------------------------------

    #[test]
    fn irreversible_floors_to_require_approval_even_if_all_allow() {
        let engine = DefaultPolicyEngine::new(PartyPolicies::default());
        let decision = engine.decide(
            &node_with(SideEffectClass::Irreversible, None),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        assert_eq!(decision.final_decision, PolicyDecision::RequireApproval);
        assert!(decision.effective_approval.is_some());
    }

    // ---- Taint into sinks ------------------------------------------------

    #[test]
    fn tainted_input_into_sql_sink_is_deny() {
        let engine = DefaultPolicyEngine::new(PartyPolicies::default());
        let decision = engine.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::Sql]),
            &untrusted_envelope(),
        );
        assert_eq!(decision.sources.taint, PolicyDecision::Deny);
        assert_eq!(decision.final_decision, PolicyDecision::Deny);
    }

    #[test]
    fn tainted_input_into_shell_sink_is_deny() {
        let engine = DefaultPolicyEngine::new(PartyPolicies::default());
        let decision = engine.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::ShellCommand]),
            &untrusted_envelope(),
        );
        assert_eq!(decision.final_decision, PolicyDecision::Deny);
    }

    #[test]
    fn tainted_input_into_url_sink_is_require_approval() {
        let engine = DefaultPolicyEngine::new(PartyPolicies::default());
        let decision = engine.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::Url]),
            &untrusted_envelope(),
        );
        assert_eq!(decision.sources.taint, PolicyDecision::RequireApproval);
        assert_eq!(decision.final_decision, PolicyDecision::RequireApproval);
    }

    #[test]
    fn clean_structured_data_is_allow() {
        let engine = DefaultPolicyEngine::new(PartyPolicies::default());
        let decision = engine.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        assert_eq!(decision.final_decision, PolicyDecision::Allow);
        assert!(decision.effective_approval.is_none());
    }

    #[test]
    fn prompt_injection_label_into_sql_is_deny_even_if_trusted() {
        // PromptInjectionSuspected makes a value tainted regardless of trust level.
        let mut envelopes = BTreeMap::new();
        envelopes.insert(
            "p".to_string(),
            DataEnvelope::trusted(
                json!("text"),
                vec![],
                vec![TaintLabel::PromptInjectionSuspected],
            ),
        );
        let engine = DefaultPolicyEngine::new(PartyPolicies::default());
        let decision = engine.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::Sql]),
            &envelopes,
        );
        assert_eq!(decision.final_decision, PolicyDecision::Deny);
    }

    // ---- Skill party -----------------------------------------------------

    #[test]
    fn skill_requires_approval_contributes() {
        let engine = DefaultPolicyEngine::new(PartyPolicies::default());
        let decision = engine.decide(
            &node_with(
                SideEffectClass::ReadOnly,
                Some(approval_policy(
                    ApprovalMode::OncePerNode,
                    ApprovalRiskRule::MediumOrAbove,
                    500,
                    "skill says approve",
                )),
            ),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        assert_eq!(decision.sources.skill, PolicyDecision::RequireApproval);
        assert_eq!(decision.final_decision, PolicyDecision::RequireApproval);
        let approval = decision.effective_approval.unwrap();
        assert!(approval.reasons.iter().any(|r| r == "skill says approve"));
    }

    #[test]
    fn skill_never_mode_contributes_allow() {
        let engine = DefaultPolicyEngine::new(PartyPolicies::default());
        let decision = engine.decide(
            &node_with(
                SideEffectClass::ReadOnly,
                Some(approval_policy(
                    ApprovalMode::Never,
                    ApprovalRiskRule::HighOnly,
                    500,
                    "ignored",
                )),
            ),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        assert_eq!(decision.sources.skill, PolicyDecision::Allow);
        assert_eq!(decision.final_decision, PolicyDecision::Allow);
    }

    // ---- Tightening a party changes the policy hash ----------------------

    #[test]
    fn tightening_a_party_changes_policy_hash() {
        let loose = DefaultPolicyEngine::new(PartyPolicies::default());
        let d_loose = loose.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        let tight = DefaultPolicyEngine::new(PartyPolicies {
            tenant: PartyPolicy::require(
                ApprovalMode::Always,
                Duration::from_secs(300),
                ApprovalRiskRule::AnyRisk,
                "tenant",
            ),
            ..PartyPolicies::default()
        });
        let d_tight = tight.decide(
            &node_with(SideEffectClass::ReadOnly, None),
            &tool_executor(vec![SinkClass::StructuredData]),
            &clean_trusted_envelope(),
        );
        assert_ne!(
            canonical_hash(&d_loose).unwrap(),
            canonical_hash(&d_tight).unwrap()
        );
    }

    // ---- TaintPolicy direct unit tests -----------------------------------

    #[test]
    fn taint_policy_trusted_clean_allows_dangerous_sink() {
        let policy = DefaultTaintPolicy;
        assert_eq!(
            policy.evaluate(TrustLevel::Trusted, &[], SinkClass::Sql),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn taint_policy_untrusted_to_trade_is_deny() {
        let policy = DefaultTaintPolicy;
        assert_eq!(
            policy.evaluate(TrustLevel::Untrusted, &[], SinkClass::TradeInstruction),
            PolicyDecision::Deny
        );
    }

    #[test]
    fn taint_policy_untrusted_to_filepath_is_require_approval() {
        let policy = DefaultTaintPolicy;
        assert_eq!(
            policy.evaluate(TrustLevel::Untrusted, &[], SinkClass::FilePath),
            PolicyDecision::RequireApproval
        );
    }

    #[test]
    fn taint_policy_untrusted_to_structured_is_allow() {
        let policy = DefaultTaintPolicy;
        assert_eq!(
            policy.evaluate(TrustLevel::Untrusted, &[], SinkClass::StructuredData),
            PolicyDecision::Allow
        );
    }
}
