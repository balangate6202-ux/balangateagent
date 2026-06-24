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
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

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
    fn add(&self, other: &Budget) -> Budget {
        Budget {
            tokens: self.tokens + other.tokens,
            tool_calls: self.tool_calls + other.tool_calls,
        }
    }
    const ZERO: Budget = Budget {
        tokens: 0,
        tool_calls: 0,
    };
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GrantStatus {
    Active = 0,
    /// Recoverable: a parent-suspend cascade pauses the subtree without cancelling
    /// in-flight calls; each node is resumed individually after its own reconcile.
    Suspended = 1,
    Revoked = 2,
    Expired = 3,
    /// Terminal: a parent-terminate cascade cancels in-flight work and freezes side
    /// effects as non-replayable (the runtime keeps them in the checkpoint's executed
    /// set); unused budget is reclaimed to the parent.
    Terminated = 4,
}

impl GrantStatus {
    /// Decode a status byte. Fail-closed: an unrecognized value reads as `Terminated`
    /// (the most restrictive terminal state) rather than defaulting to `Active`.
    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Active,
            1 => Self::Suspended,
            2 => Self::Revoked,
            3 => Self::Expired,
            _ => Self::Terminated,
        }
    }
}

/// A live, shareable handle to one grant's status. The kernel writes it on every
/// suspend/terminate/revoke/resume cascade; a session holding a clone reads the current
/// value before each delegated call, so a cascade takes effect mid-flight without the
/// session polling the kernel. Cloning shares the same cell (an in-flight session and the
/// kernel see each other's view).
#[derive(Clone, Debug)]
pub struct LiveStatus(Arc<AtomicU8>);

impl LiveStatus {
    fn new(status: GrantStatus) -> Self {
        Self(Arc::new(AtomicU8::new(status as u8)))
    }

    /// The grant's current status, as last written by the kernel.
    pub fn get(&self) -> GrantStatus {
        GrantStatus::from_u8(self.0.load(Ordering::Acquire))
    }

    fn set(&self, status: GrantStatus) {
        self.0.store(status as u8, Ordering::Release);
    }
}

// Two handles are equal when they currently read the same status, so a `DelegationContext`
// carrying a live handle can still derive `PartialEq`/`Eq`.
impl PartialEq for LiveStatus {
    fn eq(&self, other: &Self) -> bool {
        self.get() == other.get()
    }
}
impl Eq for LiveStatus {}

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
    #[error("grant is not suspended and cannot be resumed")]
    NotSuspended,
    #[error("grant cannot resume until its reconcile passes")]
    ReconcileRequired,
}

pub const MAX_DEPTH: u8 = 3;
pub const MAX_FANOUT: usize = 8;

/// A session-side view of a grant's authority, consulted before every tool call so the
/// delegation actually constrains execution (not just the grant algebra). When built via
/// `DelegationKernel::context_for`, it carries a `live` handle, so a kernel
/// suspend/terminate/revoke cascade denies the session's next call without any polling.
/// Built via `from_grant`, it is a plain snapshot (`status` is the only source).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegationContext {
    pub grant_id: GrantId,
    pub status: GrantStatus,
    /// Live link to the kernel's status cell, when the context was issued by the kernel.
    pub live: Option<LiveStatus>,
    pub tool_grants: Vec<String>,
    pub remaining_calls: u32,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum DelegationDenied {
    #[error("delegation grant is not active")]
    NotActive,
    #[error("tool {0:?} is not granted by the delegation")]
    NotGranted(String),
    #[error("delegation tool-call budget is exhausted")]
    BudgetExhausted,
}

impl DelegationContext {
    /// A snapshot context with no live link: `status` is fixed at construction.
    pub fn from_grant(grant: &DelegationGrant) -> Self {
        Self {
            grant_id: grant.id,
            status: grant.status,
            live: None,
            tool_grants: grant.tool_grants.clone(),
            remaining_calls: grant.budget.tool_calls,
        }
    }

    /// The authoritative current status: the live cell when present (so a kernel cascade
    /// is reflected immediately), otherwise the cached snapshot.
    fn current_status(&self) -> GrantStatus {
        match &self.live {
            Some(live) => live.get(),
            None => self.status,
        }
    }

    /// Authorize a tool call under this grant, consuming one tool-call from its budget.
    /// Reads the live status first, so a cascade that lands mid-session is enforced here.
    pub fn authorize(&mut self, function_name: &str) -> Result<(), DelegationDenied> {
        if self.current_status() != GrantStatus::Active {
            return Err(DelegationDenied::NotActive);
        }
        if !self.tool_grants.iter().any(|t| t == function_name) {
            return Err(DelegationDenied::NotGranted(function_name.to_owned()));
        }
        if self.remaining_calls == 0 {
            return Err(DelegationDenied::BudgetExhausted);
        }
        self.remaining_calls -= 1;
        Ok(())
    }

    /// Refresh the cached snapshot status (for a context with no live link).
    pub fn set_status(&mut self, status: GrantStatus) {
        self.status = status;
    }
}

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
    /// Live status cell per grant, shared with any session running under it.
    statuses: HashMap<GrantId, LiveStatus>,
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
        self.statuses
            .insert(id, LiveStatus::new(GrantStatus::Active));
        id
    }

    pub fn get(&self, id: GrantId) -> Option<&DelegationGrant> {
        self.grants.get(&id)
    }

    /// A live session-side context for a grant: its `authorize` reads the shared status
    /// cell, so a later kernel cascade denies the session's next call automatically.
    pub fn context_for(&self, id: GrantId) -> Option<DelegationContext> {
        let grant = self.grants.get(&id)?;
        Some(DelegationContext {
            grant_id: id,
            status: grant.status,
            live: self.statuses.get(&id).cloned(),
            tool_grants: grant.tool_grants.clone(),
            remaining_calls: grant.budget.tool_calls,
        })
    }

    /// Set a grant's status in both the kernel record and its live cell, so any session
    /// holding the cell observes the change before its next delegated call.
    fn write_status(&mut self, id: GrantId, status: GrantStatus) {
        if let Some(grant) = self.grants.get_mut(&id) {
            grant.status = status;
        }
        if let Some(live) = self.statuses.get(&id) {
            live.set(status);
        }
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
        self.statuses
            .insert(id, LiveStatus::new(GrantStatus::Active));
        self.children.entry(parent_id).or_default().push(id);
        Ok(id)
    }

    /// Revoke a grant with immediate effect.
    pub fn revoke(&mut self, id: GrantId) {
        if self.grants.contains_key(&id) {
            self.write_status(id, GrantStatus::Revoked);
        }
    }

    /// Parent-suspend cascade: recoverably suspend the grant and all descendants. Does
    /// not cancel in-flight work and does not reclaim budget (the subtree can resume).
    pub fn suspend(&mut self, id: GrantId) {
        for node in self.subtree(id) {
            if self.grants.get(&node).map(|g| g.status) == Some(GrantStatus::Active) {
                self.write_status(node, GrantStatus::Suspended);
            }
        }
    }

    /// Parent-terminate cascade: terminally stop the grant and all descendants, freeze
    /// their side effects as non-replayable, and reclaim the subtree's unused budget to
    /// the parent above it.
    pub fn terminate(&mut self, id: GrantId) {
        let subtree = self.subtree(id);
        let reclaimed = subtree
            .iter()
            .filter_map(|node| self.grants.get(node))
            .fold(Budget::ZERO, |acc, grant| acc.add(&grant.budget));
        if let Some(parent_id) = self.grants.get(&id).and_then(|g| g.parent_grant)
            && let Some(parent) = self.grants.get_mut(&parent_id)
        {
            parent.budget = parent.budget.add(&reclaimed);
        }
        for node in subtree {
            self.write_status(node, GrantStatus::Terminated);
            if let Some(grant) = self.grants.get_mut(&node) {
                grant.budget = Budget::ZERO;
            }
        }
    }

    /// Resume a single suspended grant — per-node, never cascading to children. `reconciled`
    /// is the result of the node's own `resume_after_reconcile` (no pending side effects,
    /// boundary unchanged); a parent resuming does not revive its children automatically.
    pub fn resume(&mut self, id: GrantId, reconciled: bool) -> Result<(), DelegationError> {
        let status = self
            .grants
            .get(&id)
            .ok_or(DelegationError::ParentNotActive)?
            .status;
        if status != GrantStatus::Suspended {
            return Err(DelegationError::NotSuspended);
        }
        if !reconciled {
            return Err(DelegationError::ReconcileRequired);
        }
        self.write_status(id, GrantStatus::Active);
        Ok(())
    }

    /// The grant plus all of its descendants (breadth-first).
    fn subtree(&self, id: GrantId) -> Vec<GrantId> {
        let mut out = vec![id];
        let mut i = 0;
        while i < out.len() {
            if let Some(children) = self.children.get(&out[i]) {
                out.extend(children.iter().copied());
            }
            i += 1;
        }
        out
    }

    /// Check a grant may still be used at logical time `now`. Called before every
    /// delegated action: revoked/suspended/expired grants are denied immediately.
    pub fn check_usable(&self, id: GrantId, now: u64) -> Result<(), DelegationError> {
        let grant = self
            .grants
            .get(&id)
            .ok_or(DelegationError::ParentNotActive)?;
        match grant.status {
            GrantStatus::Revoked
            | GrantStatus::Suspended
            | GrantStatus::Expired
            | GrantStatus::Terminated => {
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

    /// root -> child -> grandchild, each narrowing via budget. Returns (kernel, ids).
    fn three_level_tree() -> (DelegationKernel, [GrantId; 3]) {
        let (mut kernel, root) = kernel_with_root();
        let child = kernel
            .issue(
                root,
                request_with_budget("child", 600, 8),
                ApprovalOutcome::NotEvaluated,
            )
            .unwrap();
        let grandchild = kernel
            .issue(
                child,
                request_with_budget("grand", 300, 4),
                ApprovalOutcome::NotEvaluated,
            )
            .unwrap();
        (kernel, [root, child, grandchild])
    }

    #[test]
    fn parent_suspend_cascades_recoverably_without_budget_change() {
        let (mut kernel, [root, child, grand]) = three_level_tree();
        let child_budget_before = kernel.get(child).unwrap().budget;
        kernel.suspend(root);
        for id in [root, child, grand] {
            assert_eq!(kernel.get(id).unwrap().status, GrantStatus::Suspended);
            assert!(kernel.check_usable(id, 0).is_err());
        }
        // recoverable: budget is untouched
        assert_eq!(kernel.get(child).unwrap().budget, child_budget_before);
    }

    #[test]
    fn parent_terminate_cascades_and_reclaims_budget() {
        let (mut kernel, [root, child, grand]) = three_level_tree();
        // root started with 1000, issued child(600) -> 400 remaining.
        assert_eq!(kernel.get(root).unwrap().budget.tokens, 400);
        // child started with 600, issued grand(300) -> 300 remaining.
        // subtree(child) budget = child(300) + grand(300) = 600 -> returns to root.
        kernel.terminate(child);
        for id in [child, grand] {
            assert_eq!(kernel.get(id).unwrap().status, GrantStatus::Terminated);
            assert_eq!(kernel.get(id).unwrap().budget, Budget::ZERO);
        }
        assert_eq!(kernel.get(root).unwrap().budget.tokens, 400 + 600);
        assert_eq!(kernel.get(root).unwrap().status, GrantStatus::Active);
    }

    #[test]
    fn resume_is_per_node_and_requires_reconcile() {
        let (mut kernel, [root, child, grand]) = three_level_tree();
        kernel.suspend(root);

        // Parent resume does NOT revive children.
        kernel.resume(root, true).unwrap();
        assert_eq!(kernel.get(root).unwrap().status, GrantStatus::Active);
        assert_eq!(kernel.get(child).unwrap().status, GrantStatus::Suspended);
        assert_eq!(kernel.get(grand).unwrap().status, GrantStatus::Suspended);

        // A child cannot resume until its own reconcile passes.
        assert_eq!(
            kernel.resume(child, false),
            Err(DelegationError::ReconcileRequired)
        );
        assert_eq!(kernel.get(child).unwrap().status, GrantStatus::Suspended);
        kernel.resume(child, true).unwrap();
        assert_eq!(kernel.get(child).unwrap().status, GrantStatus::Active);
        // grandchild still suspended (independent reconcile)
        assert_eq!(kernel.get(grand).unwrap().status, GrantStatus::Suspended);
    }

    #[test]
    fn a_live_context_observes_kernel_cascades_without_manual_refresh() {
        let (mut kernel, root) = kernel_with_root();
        let child = kernel
            .issue(root, narrowed_request("c"), ApprovalOutcome::NotEvaluated)
            .unwrap();
        let mut context = kernel.context_for(child).unwrap();

        // Authorized while active.
        assert!(context.authorize("read_file").is_ok());

        // A parent-suspend cascade flips the shared cell; the SAME context (no manual
        // set_status) now denies, because authorize reads the live status.
        kernel.suspend(root);
        assert_eq!(
            context.authorize("read_file"),
            Err(DelegationDenied::NotActive)
        );

        // Per-node resume revives it, observed live again.
        kernel.resume(child, true).unwrap();
        assert!(context.authorize("read_file").is_ok());

        // Terminate is terminal and likewise observed live.
        kernel.terminate(child);
        assert_eq!(
            context.authorize("read_file"),
            Err(DelegationDenied::NotActive)
        );
    }

    #[test]
    fn a_snapshot_context_does_not_see_later_cascades() {
        // `from_grant` has no live link, so it stays at its captured status — this is why
        // the live path exists.
        let (mut kernel, root) = kernel_with_root();
        let child = kernel
            .issue(root, narrowed_request("c"), ApprovalOutcome::NotEvaluated)
            .unwrap();
        let mut snapshot = DelegationContext::from_grant(kernel.get(child).unwrap());
        kernel.suspend(root);
        // The snapshot is stale: it still authorizes despite the kernel suspend.
        assert!(snapshot.authorize("read_file").is_ok());
    }

    #[test]
    fn resuming_a_non_suspended_grant_is_rejected() {
        let (mut kernel, [root, _, _]) = three_level_tree();
        assert_eq!(
            kernel.resume(root, true),
            Err(DelegationError::NotSuspended)
        );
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
