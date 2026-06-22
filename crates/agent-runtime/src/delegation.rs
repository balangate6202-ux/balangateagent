//! Delegation grant algebra (Collaboration Pack, Phase A). Per
//! `2026-06-22-multi-agent-collaboration-pack.md`, a child grant may only *narrow* the
//! parent's authority: every dimension is `<=` the parent and at least one is strictly
//! smaller; time and budget are drawn from the parent's remaining allowance and
//! deducted on issue. Depth (<= 3) and fan-out (<= 8) are capped, the topology must stay
//! acyclic, near-L3 delegation requires human approval (fail-closed on timeout/deny),
//! and grants can be revoked/expired with immediate effect.
//!
//! This is pure logic — no live agents or processes. Time is a logical `u64` clock so
//! tests are deterministic; the production kernel substitutes a real clock.

use std::collections::{HashMap, HashSet};

use agent_core::Classification;

pub type GrantId = u64;
pub type AgentId = String;
pub type TaskId = String;

/// Resource budget carried by a grant (its *remaining* allowance).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub tokens: u64,
    pub tool_calls: u32,
}

impl Budget {
    fn covers(&self, other: &Budget) -> bool {
        self.tokens >= other.tokens && self.tool_calls >= other.tool_calls
    }
    fn deduct(&self, other: &Budget) -> Budget {
        Budget {
            tokens: self.tokens - other.tokens,
            tool_calls: self.tool_calls - other.tool_calls,
        }
    }
    fn strictly_less_than(&self, other: &Budget) -> bool {
        self.tokens < other.tokens || self.tool_calls < other.tool_calls
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantStatus {
    Active,
    Suspended,
    Revoked,
    Expired,
}

/// A delegation authorization. The live model/executor are rejoined elsewhere; this is
/// the authorization envelope only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegationGrant {
    pub id: GrantId,
    pub parent_grant: Option<GrantId>,
    pub parent_agent: AgentId,
    pub child_agent: AgentId,
    pub parent_task: TaskId,
    pub status: GrantStatus,
    pub workspace_roots: Vec<String>,
    pub max_classification: Classification,
    pub tool_grants: Vec<String>,
    pub expires_at: u64,
    pub budget: Budget,
    pub depth: u8,
}

/// What a parent asks to grant a child. Validated against the parent before issue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantRequest {
    pub child_agent: AgentId,
    pub parent_task: TaskId,
    pub workspace_roots: Vec<String>,
    pub max_classification: Classification,
    pub tool_grants: Vec<String>,
    pub expires_at: u64,
    pub budget: Budget,
}

/// The outcome of the human approval step required for near-L3 delegation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalOutcome {
    /// No approval was sought (only valid for low-risk delegation).
    NotEvaluated,
    Approved,
    Denied,
    TimedOut,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DelegationError {
    #[error("workspace roots are not a subset of the parent's")]
    WorkspaceEscapes,
    #[error("classification exceeds the parent's")]
    ClassificationExceeds,
    #[error("tool grants are not a subset of the parent's")]
    ToolEscapes,
    #[error("expiry exceeds the parent's remaining time")]
    ExpiryExceeds,
    #[error("budget exceeds the parent's remaining budget")]
    BudgetExceeds,
    #[error("grant does not narrow the parent in any dimension")]
    NotNarrowing,
    #[error("delegation depth would exceed the limit of {0}")]
    DepthExceeded(u8),
    #[error("fan-out would exceed the limit of {0}")]
    FanoutExceeded(u8),
    #[error("delegating to {0:?} would create a cycle")]
    Cycle(AgentId),
    #[error("parent grant is not active")]
    ParentNotActive,
    #[error("near-L3 delegation requires human approval")]
    ApprovalRequired,
    #[error("delegation approval was denied")]
    ApprovalDenied,
    #[error("delegation approval timed out")]
    ApprovalTimedOut,
}

pub const MAX_DEPTH: u8 = 3;
pub const MAX_FANOUT: usize = 8;

/// Near-L3 proxy: delegating Confidential/Restricted authority needs human approval.
/// The production kernel also flags grants whose tools carry external/delete/escalation
/// capability.
pub fn requires_human_approval(request: &GrantRequest) -> bool {
    request.max_classification >= Classification::Confidential
}

fn is_subset(child: &[String], parent: &[String]) -> bool {
    let parent_set: HashSet<&String> = parent.iter().collect();
    child.iter().all(|item| parent_set.contains(item))
}

/// True if `child` narrows the parent in at least one dimension.
fn narrows(request: &GrantRequest, parent: &DelegationGrant) -> bool {
    let workspace_narrower = request.workspace_roots.len() < parent.workspace_roots.len();
    let class_narrower = request.max_classification < parent.max_classification;
    let tools_narrower = request.tool_grants.len() < parent.tool_grants.len();
    let expiry_narrower = request.expires_at < parent.expires_at;
    let budget_narrower = request.budget.strictly_less_than(&parent.budget);
    workspace_narrower || class_narrower || tools_narrower || expiry_narrower || budget_narrower
}

/// Tracks the delegation tree, enforces the caps/topology, and accounts budget.
#[derive(Default)]
pub struct DelegationKernel {
    grants: HashMap<GrantId, DelegationGrant>,
    children: HashMap<GrantId, Vec<GrantId>>,
    next_id: GrantId,
}

impl DelegationKernel {
    pub fn new() -> Self {
        Self::default()
    }

    /// Seed a root grant (human-issued, full authority). Returns its id.
    pub fn register_root(
        &mut self,
        agent: impl Into<String>,
        task: impl Into<String>,
        workspace_roots: Vec<String>,
        max_classification: Classification,
        tool_grants: Vec<String>,
        expires_at: u64,
        budget: Budget,
    ) -> GrantId {
        let id = self.next_id;
        self.next_id += 1;
        self.grants.insert(
            id,
            DelegationGrant {
                id,
                parent_grant: None,
                parent_agent: "human".into(),
                child_agent: agent.into(),
                parent_task: task.into(),
                status: GrantStatus::Active,
                workspace_roots,
                max_classification,
                tool_grants,
                expires_at,
                budget,
                depth: 0,
            },
        );
        id
    }

    pub fn get(&self, id: GrantId) -> Option<&DelegationGrant> {
        self.grants.get(&id)
    }

    /// Validate and issue a child grant under `parent_id`. `approval` must be `Approved`
    /// when the delegation is near-L3; otherwise it is ignored. Side effects (budget
    /// deduction, tree update) happen only on success.
    pub fn issue(
        &mut self,
        parent_id: GrantId,
        request: GrantRequest,
        approval: ApprovalOutcome,
    ) -> Result<GrantId, DelegationError> {
        let parent = self
            .grants
            .get(&parent_id)
            .ok_or(DelegationError::ParentNotActive)?
            .clone();
        if parent.status != GrantStatus::Active {
            return Err(DelegationError::ParentNotActive);
        }

        // Caps.
        if parent.depth + 1 > MAX_DEPTH {
            return Err(DelegationError::DepthExceeded(MAX_DEPTH));
        }
        if self.children.get(&parent_id).map_or(0, Vec::len) >= MAX_FANOUT {
            return Err(DelegationError::FanoutExceeded(MAX_FANOUT as u8));
        }

        // Monotonic narrowing: every dimension <= parent.
        if !is_subset(&request.workspace_roots, &parent.workspace_roots) {
            return Err(DelegationError::WorkspaceEscapes);
        }
        if request.max_classification > parent.max_classification {
            return Err(DelegationError::ClassificationExceeds);
        }
        if !is_subset(&request.tool_grants, &parent.tool_grants) {
            return Err(DelegationError::ToolEscapes);
        }
        if request.expires_at > parent.expires_at {
            return Err(DelegationError::ExpiryExceeds);
        }
        if !parent.budget.covers(&request.budget) {
            return Err(DelegationError::BudgetExceeds);
        }
        // ... and at least one strictly narrower (no pure copy).
        if !narrows(&request, &parent) {
            return Err(DelegationError::NotNarrowing);
        }

        // Acyclic: the child agent must not already be on the path to the root.
        if self
            .ancestor_agents(parent_id)
            .contains(&request.child_agent)
        {
            return Err(DelegationError::Cycle(request.child_agent));
        }

        // Signing is a controlled action: near-L3 needs human approval, fail-closed.
        if requires_human_approval(&request) {
            match approval {
                ApprovalOutcome::Approved => {}
                ApprovalOutcome::Denied => return Err(DelegationError::ApprovalDenied),
                ApprovalOutcome::TimedOut => return Err(DelegationError::ApprovalTimedOut),
                ApprovalOutcome::NotEvaluated => return Err(DelegationError::ApprovalRequired),
            }
        }

        // All checks passed: deduct the parent's budget and record the grant.
        let id = self.next_id;
        self.next_id += 1;
        let new_parent_budget = parent.budget.deduct(&request.budget);
        self.grants
            .get_mut(&parent_id)
            .expect("parent exists")
            .budget = new_parent_budget;
        self.grants.insert(
            id,
            DelegationGrant {
                id,
                parent_grant: Some(parent_id),
                parent_agent: parent.child_agent.clone(),
                child_agent: request.child_agent,
                parent_task: request.parent_task,
                status: GrantStatus::Active,
                workspace_roots: request.workspace_roots,
                max_classification: request.max_classification,
                tool_grants: request.tool_grants,
                expires_at: request.expires_at,
                budget: request.budget,
                depth: parent.depth + 1,
            },
        );
        self.children.entry(parent_id).or_default().push(id);
        Ok(id)
    }

    /// Revoke a grant with immediate effect.
    pub fn revoke(&mut self, id: GrantId) {
        if let Some(grant) = self.grants.get_mut(&id) {
            grant.status = GrantStatus::Revoked;
        }
    }

    /// Check a grant may still be used at logical time `now`. Called before every
    /// delegated action: revoked/suspended/expired grants are denied immediately.
    pub fn check_usable(&self, id: GrantId, now: u64) -> Result<(), DelegationError> {
        let grant = self
            .grants
            .get(&id)
            .ok_or(DelegationError::ParentNotActive)?;
        match grant.status {
            GrantStatus::Revoked | GrantStatus::Suspended | GrantStatus::Expired => {
                return Err(DelegationError::ParentNotActive);
            }
            GrantStatus::Active => {}
        }
        if now >= grant.expires_at {
            return Err(DelegationError::ParentNotActive);
        }
        Ok(())
    }

    /// The set of agents on the path from `grant_id` up to the root.
    fn ancestor_agents(&self, grant_id: GrantId) -> HashSet<AgentId> {
        let mut agents = HashSet::new();
        let mut current = Some(grant_id);
        while let Some(id) = current {
            if let Some(grant) = self.grants.get(&id) {
                agents.insert(grant.child_agent.clone());
                agents.insert(grant.parent_agent.clone());
                current = grant.parent_grant;
            } else {
                break;
            }
        }
        agents
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kernel_with_root() -> (DelegationKernel, GrantId) {
        let mut kernel = DelegationKernel::new();
        let root = kernel.register_root(
            "root-agent",
            "task-0",
            vec!["/ws/a".into(), "/ws/b".into()],
            Classification::Internal,
            vec![
                "read_file".into(),
                "search_text".into(),
                "apply_patch".into(),
            ],
            100,
            Budget {
                tokens: 1000,
                tool_calls: 50,
            },
        );
        (kernel, root)
    }

    fn narrowed_request(child: &str) -> GrantRequest {
        request_with_budget(child, 300, 10)
    }

    /// A request that narrows the root (fewer roots, fewer tools) with an explicit
    /// budget, so chained/repeated delegations can each narrow further and fit.
    fn request_with_budget(child: &str, tokens: u64, tool_calls: u32) -> GrantRequest {
        GrantRequest {
            child_agent: child.into(),
            parent_task: "task-0".into(),
            workspace_roots: vec!["/ws/a".into()],
            max_classification: Classification::Internal,
            tool_grants: vec!["read_file".into()],
            expires_at: 80,
            budget: Budget { tokens, tool_calls },
        }
    }

    #[test]
    fn valid_narrowing_grant_issues_and_deducts_parent_budget() {
        let (mut kernel, root) = kernel_with_root();
        let child = kernel
            .issue(
                root,
                narrowed_request("child-1"),
                ApprovalOutcome::NotEvaluated,
            )
            .unwrap();
        assert_eq!(kernel.get(child).unwrap().depth, 1);
        // parent budget reduced by the child's allocation
        assert_eq!(kernel.get(root).unwrap().budget.tokens, 700);
        assert_eq!(kernel.get(root).unwrap().budget.tool_calls, 40);
    }

    #[test]
    fn each_dimension_exceeding_parent_is_rejected() {
        let (mut kernel, root) = kernel_with_root();
        let mut req = narrowed_request("c");
        req.workspace_roots = vec!["/ws/c".into()];
        assert_eq!(
            kernel.issue(root, req, ApprovalOutcome::NotEvaluated),
            Err(DelegationError::WorkspaceEscapes)
        );

        let mut req = narrowed_request("c");
        req.max_classification = Classification::Restricted;
        // Restricted also triggers approval, but classification check comes first.
        assert_eq!(
            kernel.issue(root, req, ApprovalOutcome::Approved),
            Err(DelegationError::ClassificationExceeds)
        );

        let mut req = narrowed_request("c");
        req.tool_grants = vec!["delete_all".into()];
        assert_eq!(
            kernel.issue(root, req, ApprovalOutcome::NotEvaluated),
            Err(DelegationError::ToolEscapes)
        );

        let mut req = narrowed_request("c");
        req.expires_at = 200;
        assert_eq!(
            kernel.issue(root, req, ApprovalOutcome::NotEvaluated),
            Err(DelegationError::ExpiryExceeds)
        );

        let mut req = narrowed_request("c");
        req.budget = Budget {
            tokens: 9999,
            tool_calls: 1,
        };
        assert_eq!(
            kernel.issue(root, req, ApprovalOutcome::NotEvaluated),
            Err(DelegationError::BudgetExceeds)
        );
    }

    #[test]
    fn pure_copy_without_narrowing_is_rejected() {
        let (mut kernel, root) = kernel_with_root();
        let req = GrantRequest {
            child_agent: "c".into(),
            parent_task: "task-0".into(),
            workspace_roots: vec!["/ws/a".into(), "/ws/b".into()],
            max_classification: Classification::Internal,
            tool_grants: vec![
                "read_file".into(),
                "search_text".into(),
                "apply_patch".into(),
            ],
            expires_at: 100,
            budget: Budget {
                tokens: 1000,
                tool_calls: 50,
            },
        };
        assert_eq!(
            kernel.issue(root, req, ApprovalOutcome::NotEvaluated),
            Err(DelegationError::NotNarrowing)
        );
    }

    #[test]
    fn budgets_cannot_be_summed_past_the_parent_total() {
        let (mut kernel, root) = kernel_with_root();
        let mut a = narrowed_request("a");
        a.budget = Budget {
            tokens: 700,
            tool_calls: 10,
        };
        kernel
            .issue(root, a, ApprovalOutcome::NotEvaluated)
            .unwrap();
        // remaining 300; a second 700 must fail
        let mut b = narrowed_request("b");
        b.budget = Budget {
            tokens: 700,
            tool_calls: 10,
        };
        assert_eq!(
            kernel.issue(root, b, ApprovalOutcome::NotEvaluated),
            Err(DelegationError::BudgetExceeds)
        );
    }

    #[test]
    fn depth_four_is_rejected() {
        let (mut kernel, root) = kernel_with_root();
        // Each level narrows its parent via a strictly smaller budget.
        let budgets = [800u64, 600, 400];
        let mut parent = root;
        for (i, tokens) in budgets.iter().enumerate() {
            parent = kernel
                .issue(
                    parent,
                    request_with_budget(&format!("d{}", i + 1), *tokens, 4),
                    ApprovalOutcome::NotEvaluated,
                )
                .unwrap();
            assert_eq!(kernel.get(parent).unwrap().depth, (i + 1) as u8);
        }
        // depth would be 4 -> rejected (before any budget check)
        assert_eq!(
            kernel.issue(
                parent,
                request_with_budget("d4", 100, 1),
                ApprovalOutcome::NotEvaluated
            ),
            Err(DelegationError::DepthExceeded(MAX_DEPTH))
        );
    }

    #[test]
    fn ninth_child_is_rejected() {
        let (mut kernel, root) = kernel_with_root();
        // Cheap children so the root's budget covers all 8; the 9th hits the fan-out cap.
        for i in 0..MAX_FANOUT {
            kernel
                .issue(
                    root,
                    request_with_budget(&format!("c{i}"), 1, 1),
                    ApprovalOutcome::NotEvaluated,
                )
                .unwrap();
        }
        assert_eq!(
            kernel.issue(
                root,
                request_with_budget("c9", 1, 1),
                ApprovalOutcome::NotEvaluated
            ),
            Err(DelegationError::FanoutExceeded(MAX_FANOUT as u8))
        );
    }

    #[test]
    fn cyclic_delegation_is_rejected() {
        let (mut kernel, root) = kernel_with_root(); // root agent = "root-agent"
        let child = kernel
            .issue(
                root,
                narrowed_request("child-1"),
                ApprovalOutcome::NotEvaluated,
            )
            .unwrap();
        // child delegates back to root-agent -> cycle
        let mut back = narrowed_request("root-agent");
        back.budget = Budget {
            tokens: 50,
            tool_calls: 1,
        };
        assert_eq!(
            kernel.issue(child, back, ApprovalOutcome::NotEvaluated),
            Err(DelegationError::Cycle("root-agent".into()))
        );
    }

    #[test]
    fn near_l3_delegation_is_fail_closed_without_approval() {
        let mut kernel = DelegationKernel::new();
        let root = kernel.register_root(
            "root",
            "t",
            vec!["/ws".into()],
            Classification::Restricted,
            vec!["send".into()],
            100,
            Budget {
                tokens: 100,
                tool_calls: 10,
            },
        );
        // Child stays Confidential (<= Restricted) but is still sensitive -> needs approval.
        let req = GrantRequest {
            child_agent: "c".into(),
            parent_task: "t".into(),
            workspace_roots: vec!["/ws".into()],
            max_classification: Classification::Confidential,
            tool_grants: vec!["send".into()],
            expires_at: 50,
            budget: Budget {
                tokens: 10,
                tool_calls: 1,
            },
        };
        assert_eq!(
            kernel.issue(root, req.clone(), ApprovalOutcome::NotEvaluated),
            Err(DelegationError::ApprovalRequired)
        );
        assert_eq!(
            kernel.issue(root, req.clone(), ApprovalOutcome::Denied),
            Err(DelegationError::ApprovalDenied)
        );
        assert_eq!(
            kernel.issue(root, req.clone(), ApprovalOutcome::TimedOut),
            Err(DelegationError::ApprovalTimedOut)
        );
        assert!(kernel.issue(root, req, ApprovalOutcome::Approved).is_ok());
    }

    #[test]
    fn revoked_and_expired_grants_are_denied_immediately() {
        let (mut kernel, root) = kernel_with_root();
        let child = kernel
            .issue(root, narrowed_request("c"), ApprovalOutcome::NotEvaluated)
            .unwrap();
        assert!(kernel.check_usable(child, 10).is_ok());

        kernel.revoke(child);
        assert!(kernel.check_usable(child, 10).is_err());

        // A fresh grant expiring at 80 is unusable at/after 80.
        let other = kernel
            .issue(root, narrowed_request("c2"), ApprovalOutcome::NotEvaluated)
            .unwrap();
        assert!(kernel.check_usable(other, 79).is_ok());
        assert!(kernel.check_usable(other, 80).is_err());
    }

    #[test]
    fn issuing_under_a_revoked_parent_is_rejected() {
        let (mut kernel, root) = kernel_with_root();
        let child = kernel
            .issue(root, narrowed_request("c"), ApprovalOutcome::NotEvaluated)
            .unwrap();
        kernel.revoke(child);
        assert_eq!(
            kernel.issue(child, narrowed_request("g"), ApprovalOutcome::NotEvaluated),
            Err(DelegationError::ParentNotActive)
        );
    }
}
