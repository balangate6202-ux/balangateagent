use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Component, Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

fn lexical_join(base: &Path, relative: &Path) -> Option<PathBuf> {
    let mut result = PathBuf::from(base);
    for component in relative.components() {
        match component {
            Component::Normal(part) => result.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !result.pop() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    Some(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Classification {
    Public,
    Internal,
    Confidential,
    Restricted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataRecord {
    pub id: Uuid,
    pub source: String,
    pub classification: Classification,
    pub parent_ids: Vec<Uuid>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    pub data_id: Uuid,
    pub parent_data_ids: Vec<Uuid>,
    pub classification: Classification,
    pub side_effect: SideEffectStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SideEffectStatus {
    None,
    Confirmed,
    Pending,
}

impl AuditEvent {
    pub fn security_decision(
        data_id: Uuid,
        parent_data_ids: Vec<Uuid>,
        classification: Classification,
    ) -> Self {
        Self {
            data_id,
            parent_data_ids,
            classification,
            side_effect: SideEffectStatus::None,
        }
    }
}

impl DataRecord {
    pub fn new(id: Uuid, source: impl Into<String>, classification: Classification) -> Self {
        Self {
            id,
            source: source.into(),
            classification,
            parent_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ClassificationError {
    #[error("classification downgrade denied")]
    DowngradeDenied,
}

pub fn derive_data(id: Uuid, source: impl Into<String>, parents: &[DataRecord]) -> DataRecord {
    let classification = parents
        .iter()
        .map(|parent| parent.classification)
        .max()
        .unwrap_or(Classification::Restricted);
    DataRecord {
        id,
        source: source.into(),
        classification,
        parent_ids: parents.iter().map(|parent| parent.id).collect(),
    }
}

pub fn reclassify(
    mut record: DataRecord,
    requested: Classification,
) -> Result<DataRecord, ClassificationError> {
    if requested < record.classification {
        return Err(ClassificationError::DowngradeDenied);
    }
    record.classification = requested;
    Ok(record)
}

pub fn reclassify_with_audit(
    record: DataRecord,
    requested: Classification,
) -> Result<(DataRecord, AuditEvent), ClassificationError> {
    let updated = reclassify(record, requested)?;
    let audit = AuditEvent::security_decision(
        updated.id,
        updated.parent_ids.clone(),
        updated.classification,
    );
    Ok((updated, audit))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum RiskLevel {
    L0,
    L1,
    L2,
    L3,
}

impl RiskLevel {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::L0 => 0,
            Self::L1 => 1,
            Self::L2 => 2,
            Self::L3 => 3,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolInvocation {
    pub tool: String,
    pub action: String,
    pub parameters: Value,
    pub workspace: Option<std::path::PathBuf>,
}

impl ToolInvocation {
    pub fn new(tool: impl Into<String>, action: impl Into<String>, parameters: Value) -> Self {
        Self {
            tool: tool.into(),
            action: action.into(),
            parameters,
            workspace: None,
        }
    }

    pub fn within_workspace(mut self, workspace: impl Into<std::path::PathBuf>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectorCapability {
    pub declared_read_only: bool,
    pub has_external_side_effect: bool,
}

impl ConnectorCapability {
    pub const fn read_only() -> Self {
        Self {
            declared_read_only: true,
            has_external_side_effect: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyDecision {
    Allow {
        risk: RiskLevel,
    },
    RequireApproval {
        risk: RiskLevel,
        reasons: Vec<String>,
    },
    Deny {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalCard {
    pub tool: String,
    pub action: String,
    pub parameters: Value,
    pub risk: RiskLevel,
    pub reasons: Vec<String>,
    pub model_explanation: Option<String>,
}

impl ApprovalCard {
    pub fn from_invocation(
        invocation: &ToolInvocation,
        decision: &PolicyDecision,
        model_explanation: Option<String>,
    ) -> Option<Self> {
        let (risk, reasons) = match decision {
            PolicyDecision::RequireApproval { risk, reasons } => (*risk, reasons.clone()),
            PolicyDecision::Allow { risk } => (*risk, Vec::new()),
            PolicyDecision::Deny { .. } => return None,
        };
        Some(Self {
            tool: invocation.tool.clone(),
            action: invocation.action.clone(),
            parameters: invocation.parameters.clone(),
            risk,
            reasons,
            model_explanation,
        })
    }
}

/// 由 capability 客观推导风险等级——构件层与策略门的**唯一** risk 来源。
/// 无能力声明或外发副作用 = L3;只读 = L1;其余(本地写)= L2。
pub fn capability_risk(capability: Option<ConnectorCapability>) -> RiskLevel {
    match capability {
        None => RiskLevel::L3,
        Some(cap) if cap.has_external_side_effect => RiskLevel::L3,
        Some(cap) if cap.declared_read_only => RiskLevel::L1,
        Some(_) => RiskLevel::L2,
    }
}

pub fn evaluate_invocation(
    invocation: &ToolInvocation,
    capability: Option<ConnectorCapability>,
) -> PolicyDecision {
    if !invocation.parameters.is_object() {
        return PolicyDecision::Deny {
            reason: "parameters must be a JSON object".into(),
        };
    }
    for key in ["path", "src", "dest", "cwd", "output"] {
        if let Some(path) = invocation.parameters.get(key).and_then(Value::as_str) {
            let Some(workspace) = invocation.workspace.as_ref() else {
                return PolicyDecision::Deny {
                    reason: "path requires authorized workspace".into(),
                };
            };
            let target = std::path::Path::new(path);
            if target.is_absolute() {
                return PolicyDecision::Deny {
                    reason: "path escapes authorized workspace".into(),
                };
            }
            let Ok(canonical_workspace) = std::fs::canonicalize(workspace) else {
                return PolicyDecision::Deny {
                    reason: "authorized workspace is unavailable".into(),
                };
            };
            let Some(candidate) = lexical_join(workspace, target) else {
                return PolicyDecision::Deny {
                    reason: "path escapes authorized workspace".into(),
                };
            };
            if !candidate.starts_with(workspace) {
                return PolicyDecision::Deny {
                    reason: "path escapes authorized workspace".into(),
                };
            }
            let existing_parent = candidate
                .parent()
                .and_then(|p| std::fs::canonicalize(p).ok());
            if existing_parent.is_some_and(|p| !p.starts_with(&canonical_workspace)) {
                return PolicyDecision::Deny {
                    reason: "path escapes authorized workspace".into(),
                };
            }
        }
    }

    let risk = capability_risk(capability);
    match risk {
        RiskLevel::L1 => PolicyDecision::Allow { risk },
        RiskLevel::L3 if capability.is_none() => PolicyDecision::RequireApproval {
            risk,
            reasons: vec!["unknown connector capability".into()],
        },
        RiskLevel::L3 => PolicyDecision::RequireApproval {
            risk,
            reasons: vec!["external side effect".into()],
        },
        // A local, non-external write (e.g. a file edit) is L2: it needs preview/confirm
        // but is reversible and not an exfiltration/escalation. L3 is reserved for
        // external send, delete, and privilege escalation.
        _ => PolicyDecision::RequireApproval {
            risk,
            reasons: vec!["local write requires preview".into()],
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    Local,
    Cloud,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelProvider {
    pub id: String,
    pub kind: ProviderKind,
}

impl ModelProvider {
    pub fn new(id: impl Into<String>, kind: ProviderKind) -> Self {
        Self {
            id: id.into(),
            kind,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteDecision {
    Selected(String),
    Denied(String),
}

pub fn choose_route(
    classification: Option<Classification>,
    providers: &[ModelProvider],
) -> RouteDecision {
    let classification = classification.unwrap_or(Classification::Restricted);
    let eligible = match classification {
        Classification::Restricted | Classification::Confidential => providers
            .iter()
            .find(|provider| provider.kind == ProviderKind::Local),
        Classification::Public | Classification::Internal => providers
            .iter()
            .find(|provider| provider.kind == ProviderKind::Local)
            .or_else(|| {
                providers
                    .iter()
                    .find(|provider| provider.kind == ProviderKind::Cloud)
            }),
    };

    eligible
        .map(|provider| RouteDecision::Selected(provider.id.clone()))
        .unwrap_or_else(|| RouteDecision::Denied("no eligible local provider".into()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskState {
    Planning,
    Running,
    AwaitingApproval,
    Waiting,
    Verifying,
    Suspended,
    Completed,
    Failed,
    Cancelled,
}

impl TaskState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planning => "planning",
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::Waiting => "waiting",
            Self::Verifying => "verifying",
            Self::Suspended => "suspended",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskEvent {
    Start,
    RequestApproval,
    Verify,
    Complete,
    Cancel,
    ApprovalTimedOut,
    ApprovalGranted,
    ApprovalDenied,
    VerificationFailed { repairs_used: u8, max_repairs: u8 },
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum TaskTransitionError {
    #[error("event is invalid for the current task state")]
    InvalidTransition,
}

pub fn transition(state: TaskState, event: TaskEvent) -> Result<TaskState, TaskTransitionError> {
    match (state, event) {
        (TaskState::Planning, TaskEvent::Start) => Ok(TaskState::Running),
        (TaskState::Running, TaskEvent::RequestApproval) => Ok(TaskState::AwaitingApproval),
        (TaskState::Running, TaskEvent::Verify) => Ok(TaskState::Verifying),
        (TaskState::Verifying, TaskEvent::Complete) => Ok(TaskState::Completed),
        (
            TaskState::Planning
            | TaskState::Running
            | TaskState::AwaitingApproval
            | TaskState::Waiting
            | TaskState::Verifying
            | TaskState::Suspended,
            TaskEvent::Cancel,
        ) => Ok(TaskState::Cancelled),
        (TaskState::AwaitingApproval, TaskEvent::ApprovalTimedOut) => Ok(TaskState::Suspended),
        // A human grant or rejection of a single action returns the task to Running:
        // a grant authorizes that action, a rejection lets the agent adapt around it.
        (TaskState::AwaitingApproval, TaskEvent::ApprovalGranted | TaskEvent::ApprovalDenied) => {
            Ok(TaskState::Running)
        }
        (
            TaskState::Verifying,
            TaskEvent::VerificationFailed {
                repairs_used,
                max_repairs,
            },
        ) if repairs_used >= max_repairs => Ok(TaskState::Failed),
        (TaskState::Verifying, TaskEvent::VerificationFailed { .. }) => Ok(TaskState::Running),
        _ => Err(TaskTransitionError::InvalidTransition),
    }
}

pub fn resume_after_reconcile(events: &[AuditEvent]) -> Result<TaskState, TaskTransitionError> {
    if events
        .iter()
        .all(|event| event.side_effect != SideEffectStatus::Pending)
    {
        Ok(TaskState::Running)
    } else {
        Err(TaskTransitionError::InvalidTransition)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn capability_risk_maps_each_capability_tier() {
        use super::{ConnectorCapability, RiskLevel, capability_risk};
        assert_eq!(capability_risk(None), RiskLevel::L3);
        assert_eq!(
            capability_risk(Some(ConnectorCapability::read_only())),
            RiskLevel::L1
        );
        assert_eq!(
            capability_risk(Some(ConnectorCapability {
                declared_read_only: false,
                has_external_side_effect: false
            })),
            RiskLevel::L2
        );
        assert_eq!(
            capability_risk(Some(ConnectorCapability {
                declared_read_only: false,
                has_external_side_effect: true
            })),
            RiskLevel::L3
        );
    }
}
