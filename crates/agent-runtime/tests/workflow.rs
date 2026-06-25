//! 工作流安全红线的集成测试(走 agent-runtime 公开 API):
//! - H3 复跑必重门控:载入存盘图复跑 = 新会话,每节点重过门,L3 必重审批(无审批缓存)。
//! - 补丁③ 循环每圈重门控:循环体内 L3 节点每次迭代都重新门控,不被首圈偷渡。

use agent_core::{ConnectorCapability, PolicyDecision};
use agent_runtime::{
    Component, ComponentKind, ComponentRegistry, ComponentSpec, ControlNode, WorkflowGraph,
    WorkflowNode, gate_node,
};
use serde_json::json;

fn registry() -> ComponentRegistry {
    let mut registry = ComponentRegistry::new();
    registry.register(Component::bind(
        "send_email",
        ComponentKind::Tool,
        ComponentSpec::default(),
        Some(ConnectorCapability {
            declared_read_only: false,
            has_external_side_effect: true,
        }), // L3
    ));
    registry
}

fn external_graph() -> WorkflowGraph {
    WorkflowGraph {
        task: "外发".into(),
        nodes: vec![WorkflowNode {
            id: "n1".into(),
            title: "发邮件".into(),
            component_ids: vec!["send_email".into()],
            params: json!({}),
            position: (0.0, 0.0),
        }],
        controls: vec![],
        edges: vec![],
    }
}

#[test]
fn replaying_a_loaded_graph_re_gates_every_node() {
    let registry = registry();
    // 复跑 = 把存盘的图重新载入(新会话),没有任何审批缓存。
    let loaded = WorkflowGraph::from_json(&external_graph().to_json().unwrap()).unwrap();
    let decision = gate_node(&loaded.nodes[0], &registry, None);
    // L3 节点复跑必重新弹审批——不被"上次批过"偷渡。
    assert!(matches!(decision, PolicyDecision::RequireApproval { .. }));
}

#[test]
fn a_node_with_no_components_fails_closed() {
    let registry = registry();
    let node = WorkflowNode {
        id: "empty".into(),
        title: "空节点".into(),
        component_ids: vec![],
        params: json!({}),
        position: (0.0, 0.0),
    };
    // 无构件不得静默放行。
    assert!(matches!(
        gate_node(&node, &registry, None),
        PolicyDecision::RequireApproval { .. }
    ));
}

#[test]
fn a_node_referencing_a_missing_component_fails_closed() {
    let registry = registry();
    let node = WorkflowNode {
        id: "n".into(),
        title: "缺构件".into(),
        component_ids: vec!["does_not_exist".into()],
        params: json!({}),
        position: (0.0, 0.0),
    };
    // 拼错/未加载的构件 = 未知能力 → 必审批。
    assert!(matches!(
        gate_node(&node, &registry, None),
        PolicyDecision::RequireApproval { .. }
    ));
}

#[test]
fn each_loop_iteration_re_gates_the_body_node() {
    let registry = registry();
    let node = external_graph().nodes.remove(0); // L3 外发节点
    let looping = ControlNode::Loop {
        body: vec![node.id.clone()],
        max_iterations: 3,
    };
    looping.validate().unwrap();

    // 模拟循环展开:每圈都对 body 节点重过门,断言每圈都 RequireApproval——
    // 不得因"循环体内、第一圈批过"就后续自动流(审批 per-action,不被结构偷渡)。
    let ControlNode::Loop { max_iterations, .. } = looping else {
        unreachable!()
    };
    let approvals = (0..max_iterations)
        .filter(|_| {
            matches!(
                gate_node(&node, &registry, None),
                PolicyDecision::RequireApproval { .. }
            )
        })
        .count();
    assert_eq!(
        approvals as u32, max_iterations,
        "循环体内 L3 节点每圈必须重新门控"
    );
}
