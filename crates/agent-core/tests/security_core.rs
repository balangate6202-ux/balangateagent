use agent_core::{
    ApprovalCard, AuditEvent, Classification, ClassificationError, ConnectorCapability, DataRecord,
    ModelProvider, PolicyDecision, ProviderKind, RiskLevel, RouteDecision, SideEffectStatus,
    TaskEvent, TaskState, ToolInvocation, choose_route, derive_data, evaluate_invocation,
    reclassify, transition,
};
use serde_json::json;
use uuid::Uuid;

#[test]
fn public_contracts_are_available() {
    assert!(Classification::Restricted > Classification::Internal);
    assert_eq!(RiskLevel::L3.as_u8(), 3);
    assert_eq!(TaskState::Suspended.as_str(), "suspended");
}

#[test]
fn derived_data_inherits_the_highest_parent_classification() {
    let internal = DataRecord::new(Uuid::new_v4(), "workspace", Classification::Internal);
    let restricted = DataRecord::new(Uuid::new_v4(), "browser", Classification::Restricted);
    let parent_ids = vec![internal.id, restricted.id];

    let derived = derive_data(Uuid::new_v4(), "summary", &[internal, restricted]);

    assert_eq!(derived.classification, Classification::Restricted);
    assert_eq!(derived.parent_ids, parent_ids);
}

#[test]
fn parentless_derived_data_fails_closed_to_restricted() {
    assert_eq!(
        derive_data(Uuid::new_v4(), "unknown", &[]).classification,
        Classification::Restricted
    );
}

#[test]
fn multi_hop_derivation_preserves_highest_classification_and_lineage() {
    let source = DataRecord::new(Uuid::new_v4(), "source", Classification::Restricted);
    let middle = derive_data(Uuid::new_v4(), "middle", &[source.clone()]);
    let final_record = derive_data(Uuid::new_v4(), "final", &[middle.clone()]);
    assert_eq!(final_record.classification, Classification::Restricted);
    assert_eq!(final_record.parent_ids, vec![middle.id]);
}

#[test]
fn classification_cannot_be_downgraded() {
    let record = DataRecord::new(Uuid::new_v4(), "browser", Classification::Restricted);

    assert_eq!(
        reclassify(record, Classification::Internal),
        Err(ClassificationError::DowngradeDenied)
    );
}

#[test]
fn classification_upgrade_emits_an_audit_event() {
    let record = DataRecord::new(Uuid::new_v4(), "workspace", Classification::Internal);
    let (updated, audit) =
        agent_core::reclassify_with_audit(record, Classification::Confidential).unwrap();
    assert_eq!(updated.classification, Classification::Confidential);
    assert_eq!(audit.classification, Classification::Confidential);
}

#[test]
fn unknown_connector_action_requires_l3_approval() {
    let invocation = ToolInvocation::new("mcp", "unknown", json!({"query": "status"}));

    assert_eq!(
        evaluate_invocation(&invocation, None),
        PolicyDecision::RequireApproval {
            risk: RiskLevel::L3,
            reasons: vec!["unknown connector capability".into()],
        }
    );
}

#[test]
fn external_side_effect_remains_l3_even_if_capability_claims_read_only() {
    let invocation = ToolInvocation::new("n8n", "send", json!({"recipient": "ops"}));
    let capability = ConnectorCapability {
        declared_read_only: true,
        has_external_side_effect: true,
    };
    assert!(matches!(
        evaluate_invocation(&invocation, Some(capability)),
        PolicyDecision::RequireApproval {
            risk: RiskLevel::L3,
            ..
        }
    ));
}

#[test]
fn local_write_requires_l2_preview_not_l3() {
    // Not read-only, no external side effect: a reversible local write.
    let invocation = ToolInvocation::new("fs", "patch", json!({"text": "x"}));
    let capability = ConnectorCapability {
        declared_read_only: false,
        has_external_side_effect: false,
    };
    assert!(matches!(
        evaluate_invocation(&invocation, Some(capability)),
        PolicyDecision::RequireApproval {
            risk: RiskLevel::L2,
            ..
        }
    ));
}

#[test]
fn explicit_read_only_connector_action_is_allowed_at_l1() {
    let invocation = ToolInvocation::new("mcp", "search", json!({"query": "status"}));
    let capability = ConnectorCapability::read_only();

    assert_eq!(
        evaluate_invocation(&invocation, Some(capability)),
        PolicyDecision::Allow {
            risk: RiskLevel::L1
        }
    );
}

#[test]
fn malformed_parameters_are_denied() {
    let invocation = ToolInvocation::new("mcp", "search", json!(null));

    assert_eq!(
        evaluate_invocation(&invocation, Some(ConnectorCapability::read_only())),
        PolicyDecision::Deny {
            reason: "parameters must be a JSON object".into(),
        }
    );
}

#[test]
fn path_escape_is_denied_before_policy_evaluation() {
    let invocation = ToolInvocation::new(
        "file",
        "read",
        json!({"path": "workspace/../../../etc/passwd"}),
    );
    assert!(matches!(
        evaluate_invocation(&invocation, Some(ConnectorCapability::read_only())),
        PolicyDecision::Deny { .. }
    ));
}

#[test]
fn declared_destination_path_cannot_escape_workspace() {
    let workspace = std::env::temp_dir().join(format!("agent-core-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&workspace).unwrap();
    let invocation = ToolInvocation::new("file", "copy", json!({"dest": "../../outside"}))
        .within_workspace(&workspace);
    assert!(matches!(
        evaluate_invocation(&invocation, Some(ConnectorCapability::read_only())),
        PolicyDecision::Deny { .. }
    ));
    std::fs::remove_dir_all(workspace).unwrap();
}

#[test]
fn nonexistent_nested_target_inside_workspace_is_allowed() {
    let workspace = std::env::temp_dir().join(format!("agent-core-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&workspace).unwrap();
    let invocation = ToolInvocation::new("file", "write", json!({"path": "new/nested/report.txt"}))
        .within_workspace(&workspace);
    assert!(matches!(
        evaluate_invocation(&invocation, Some(ConnectorCapability::read_only())),
        PolicyDecision::Allow { .. }
    ));
    std::fs::remove_dir_all(workspace).unwrap();
}

#[test]
fn absolute_path_is_denied_without_an_authorized_workspace_context() {
    let invocation = ToolInvocation::new(
        "file",
        "read",
        json!({"path": "C:\\Windows\\System32\\config\\SAM"}),
    );
    assert!(matches!(
        evaluate_invocation(&invocation, Some(ConnectorCapability::read_only())),
        PolicyDecision::Deny { .. }
    ));
}

#[test]
fn unc_path_is_denied() {
    let invocation =
        ToolInvocation::new("file", "read", json!({"path": "\\\\server\\share\\secret"}));
    assert!(matches!(
        evaluate_invocation(&invocation, Some(ConnectorCapability::read_only())),
        PolicyDecision::Deny { .. }
    ));
}

#[test]
fn encoded_parent_marker_is_treated_as_literal_filename_not_path_escape() {
    let workspace = std::env::temp_dir().join(format!("agent-core-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&workspace).unwrap();
    let invocation = ToolInvocation::new("file", "read", json!({"path": "%2e%2e/notes.txt"}))
        .within_workspace(&workspace);
    assert!(matches!(
        evaluate_invocation(&invocation, Some(ConnectorCapability::read_only())),
        PolicyDecision::Allow { .. }
    ));
    std::fs::remove_dir_all(workspace).unwrap();
}

#[cfg(windows)]
#[test]
fn symlinked_parent_outside_workspace_is_denied() {
    let root = std::env::temp_dir().join(format!("agent-core-{}", Uuid::new_v4()));
    let workspace = root.join("workspace");
    let outside = root.join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let link = workspace.join("link");
    let status = std::process::Command::new("cmd")
        .args([
            "/C",
            "mklink",
            "/J",
            link.to_str().unwrap(),
            outside.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(status.success());
    let invocation = ToolInvocation::new("file", "read", json!({"path": "link/secret.txt"}))
        .within_workspace(&workspace);
    assert!(matches!(
        evaluate_invocation(&invocation, Some(ConnectorCapability::read_only())),
        PolicyDecision::Deny { .. }
    ));
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn granting_approval_returns_the_task_to_running() {
    assert_eq!(
        transition(TaskState::AwaitingApproval, TaskEvent::ApprovalGranted),
        Ok(TaskState::Running)
    );
}

#[test]
fn denying_approval_returns_the_task_to_running() {
    assert_eq!(
        transition(TaskState::AwaitingApproval, TaskEvent::ApprovalDenied),
        Ok(TaskState::Running)
    );
}

#[test]
fn approval_resolution_is_invalid_outside_awaiting_approval() {
    assert!(transition(TaskState::Running, TaskEvent::ApprovalGranted).is_err());
}

#[test]
fn approval_timeout_suspends_a_running_task() {
    assert_eq!(
        transition(TaskState::AwaitingApproval, TaskEvent::ApprovalTimedOut),
        Ok(TaskState::Suspended)
    );
}

#[test]
fn suspended_task_requires_reconciliation_before_resuming() {
    let pending = AuditEvent {
        data_id: Uuid::new_v4(),
        parent_data_ids: vec![],
        classification: Classification::Restricted,
        side_effect: SideEffectStatus::Pending,
    };
    let complete =
        AuditEvent::security_decision(Uuid::new_v4(), vec![], Classification::Restricted);
    assert!(agent_core::resume_after_reconcile(&[pending]).is_err());
    assert_eq!(
        agent_core::resume_after_reconcile(&[complete]),
        Ok(TaskState::Running)
    );
}

#[test]
fn verification_repair_limit_fails_the_task() {
    assert_eq!(
        transition(
            TaskState::Verifying,
            TaskEvent::VerificationFailed {
                repairs_used: 2,
                max_repairs: 2
            },
        ),
        Ok(TaskState::Failed)
    );
}

#[test]
fn verification_failure_below_repair_limit_returns_to_running() {
    assert_eq!(
        transition(
            TaskState::Verifying,
            TaskEvent::VerificationFailed {
                repairs_used: 1,
                max_repairs: 2
            }
        ),
        Ok(TaskState::Running)
    );
}

#[test]
fn normal_task_lifecycle_transitions_are_explicit() {
    assert_eq!(
        transition(TaskState::Planning, TaskEvent::Start),
        Ok(TaskState::Running)
    );
    assert_eq!(
        transition(TaskState::Running, TaskEvent::Verify),
        Ok(TaskState::Verifying)
    );
    assert_eq!(
        transition(TaskState::Verifying, TaskEvent::Complete),
        Ok(TaskState::Completed)
    );
}

#[test]
fn restricted_data_is_never_routed_to_a_cloud_provider() {
    let providers = vec![
        ModelProvider::new("cloud", ProviderKind::Cloud),
        ModelProvider::new("local", ProviderKind::Local),
    ];

    assert_eq!(
        choose_route(Some(Classification::Restricted), &providers),
        RouteDecision::Selected("local".into())
    );
}

#[test]
fn unknown_classification_fails_closed_to_local_only() {
    let providers = vec![ModelProvider::new("cloud", ProviderKind::Cloud)];

    assert_eq!(
        choose_route(None, &providers),
        RouteDecision::Denied("no eligible local provider".into())
    );
}

#[test]
fn internal_data_prefers_local_provider_regardless_of_provider_order() {
    let providers = vec![
        ModelProvider::new("cloud", ProviderKind::Cloud),
        ModelProvider::new("local", ProviderKind::Local),
    ];
    assert_eq!(
        choose_route(Some(Classification::Internal), &providers),
        RouteDecision::Selected("local".into())
    );
}

#[test]
fn approval_card_uses_normalized_invocation_not_model_explanation() {
    let invocation = ToolInvocation::new("n8n", "send", json!({"recipient": "ops"}));
    let card = ApprovalCard::from_invocation(
        &invocation,
        &PolicyDecision::RequireApproval {
            risk: RiskLevel::L3,
            reasons: vec!["external side effect".into()],
        },
        Some("safe to send".into()),
    )
    .expect("approval decision creates a card");

    assert_eq!(card.parameters, json!({"recipient": "ops"}));
    assert_eq!(card.model_explanation.as_deref(), Some("safe to send"));
}

#[test]
fn denied_invocation_never_creates_an_approval_card() {
    let invocation = ToolInvocation::new("shell", "run", json!({"command": "rm"}));
    assert!(
        ApprovalCard::from_invocation(
            &invocation,
            &PolicyDecision::Deny {
                reason: "blocked".into()
            },
            None
        )
        .is_none()
    );
}

#[test]
fn audit_event_keeps_classification_and_lineage() {
    let data_id = Uuid::new_v4();
    let parent_id = Uuid::new_v4();
    let event = AuditEvent::security_decision(data_id, vec![parent_id], Classification::Restricted);

    assert_eq!(event.data_id, data_id);
    assert_eq!(event.parent_data_ids, vec![parent_id]);
    assert_eq!(event.classification, Classification::Restricted);
}
