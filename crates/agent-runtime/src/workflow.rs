//! 工作流图:画布的数据模型。节点 = 一个或多个构件组合;连线表因果/顺序
//! (graph-as-trace,不按边传数据);控制节点纯编排、无副作用。独立于 autonomy
//! 的 `TaskPlan`,用自有节点 id。

use std::path::Path;

use agent_core::{PolicyDecision, RiskLevel, ToolInvocation, evaluate_invocation};
use serde::{Deserialize, Serialize};

use crate::component::ComponentRegistry;

/// 画布节点:一个或多个构件的组合 + 参数实例 + 画布坐标。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowNode {
    pub id: String,
    pub title: String,
    pub component_ids: Vec<String>,
    pub params: serde_json::Value,
    pub position: (f32, f32),
}

/// 节点的内核风险 = 其构件风险的最高级(仍由内核算,自描述无法影响)。
/// **Fail-closed**:无构件、或引用了注册表里不存在的构件,一律按最危险 L3 处理
/// ——与策略门对"未知能力"的判定一致,避免缺构件/拼错 id 被静默放行。
pub fn node_risk(node: &WorkflowNode, registry: &ComponentRegistry) -> RiskLevel {
    if node.component_ids.is_empty() {
        return RiskLevel::L3;
    }
    node.component_ids
        .iter()
        .map(|id| {
            registry
                .get(id)
                .map_or(RiskLevel::L3, |component| component.risk())
        })
        .max_by_key(|risk| risk.as_u8())
        .unwrap_or(RiskLevel::L3)
}

/// 控制节点:节点级构造(非构件),纯编排、无 capability、无副作用 → 不过策略门。
/// 但循环必须有正的迭代上界,防无界失控(复用 autonomy 的 attempt 上界哲学)。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlNode {
    Branch {
        condition: String,
    },
    Loop {
        body: Vec<String>,
        max_iterations: u32,
    },
    Merge,
}

impl ControlNode {
    pub fn validate(&self) -> Result<(), String> {
        if let ControlNode::Loop { max_iterations, .. } = self
            && *max_iterations == 0
        {
            return Err("loop control node must have a positive iteration bound".into());
        }
        Ok(())
    }
}

/// 连线:表因果/顺序(graph-as-trace,不按边传数据)。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Edge {
    pub from: String,
    pub to: String,
}

/// 控制节点在图里的带 id 条目。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ControlEntry {
    pub id: String,
    pub control: ControlNode,
}

/// 可序列化的工作流图(H1):节点 + 控制节点 + 连线 + 画布坐标。可存盘、可加载(H2)。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkflowGraph {
    pub task: String,
    pub nodes: Vec<WorkflowNode>,
    pub controls: Vec<ControlEntry>,
    pub edges: Vec<Edge>,
}

impl WorkflowGraph {
    pub fn to_json(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }
    pub fn from_json(json: &str) -> serde_json::Result<Self> {
        serde_json::from_str(json)
    }
    /// 结构校验:所有循环控制节点必须有正的迭代上界。
    pub fn validate(&self) -> Result<(), String> {
        for entry in &self.controls {
            entry.control.validate()?;
        }
        Ok(())
    }
}

/// 对一个节点过策略门:逐构件 `evaluate_invocation`,取最严结果。无审批缓存——
/// 每次调用都重新裁决(这正是 H3 复跑重门控、补丁③ 循环重门控的设计即保证)。
pub fn gate_node(
    node: &WorkflowNode,
    registry: &ComponentRegistry,
    workspace: Option<&Path>,
) -> PolicyDecision {
    // Fail-closed:无构件的节点不得静默放行。
    if node.component_ids.is_empty() {
        return PolicyDecision::RequireApproval {
            risk: RiskLevel::L3,
            reasons: vec!["node has no components".into()],
        };
    }
    let mut worst = PolicyDecision::Allow {
        risk: RiskLevel::L1,
    };
    for id in &node.component_ids {
        // 缺失构件 = 未知能力:capability 取 None,策略门据此判 L3(fail-closed),
        // 不能因 id 拼错/未加载就跳过该构件而放行。
        let capability = registry
            .get(id)
            .and_then(|component| component.capability());
        let mut invocation = ToolInvocation::new(node.id.clone(), "run", node.params.clone());
        if let Some(workspace) = workspace {
            invocation = invocation.within_workspace(workspace);
        }
        let decision = evaluate_invocation(&invocation, capability);
        worst = more_restrictive(worst, decision);
    }
    worst
}

fn rank(decision: &PolicyDecision) -> u8 {
    match decision {
        PolicyDecision::Allow { .. } => 0,
        PolicyDecision::RequireApproval { .. } => 1,
        PolicyDecision::Deny { .. } => 2,
    }
}

fn max_risk(a: RiskLevel, b: RiskLevel) -> RiskLevel {
    if b.as_u8() > a.as_u8() { b } else { a }
}

/// 取两个裁决里更严的一个。同为 RequireApproval 时合并 reasons(多构件节点的审批卡
/// 应汇总各构件的原因,而非只保留最后一个)。
fn more_restrictive(a: PolicyDecision, b: PolicyDecision) -> PolicyDecision {
    use std::cmp::Ordering;
    match rank(&a).cmp(&rank(&b)) {
        Ordering::Less => b,
        Ordering::Greater => a,
        Ordering::Equal => match (a, b) {
            (
                PolicyDecision::RequireApproval {
                    risk: ra,
                    reasons: mut ra_reasons,
                },
                PolicyDecision::RequireApproval {
                    risk: rb,
                    reasons: rb_reasons,
                },
            ) => {
                ra_reasons.extend(rb_reasons);
                PolicyDecision::RequireApproval {
                    risk: max_risk(ra, rb),
                    reasons: ra_reasons,
                }
            }
            (PolicyDecision::Allow { risk: ra }, PolicyDecision::Allow { risk: rb }) => {
                PolicyDecision::Allow {
                    risk: max_risk(ra, rb),
                }
            }
            (a, _) => a,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{Component, ComponentKind, ComponentRegistry, ComponentSpec};
    use agent_core::{ConnectorCapability, RiskLevel};
    use serde_json::json;

    fn registry() -> ComponentRegistry {
        let mut registry = ComponentRegistry::new();
        registry.register(Component::bind(
            "read_file",
            ComponentKind::Tool,
            ComponentSpec::default(),
            Some(ConnectorCapability::read_only()),
        )); // L1
        registry.register(Component::bind(
            "send_email",
            ComponentKind::Tool,
            ComponentSpec::default(),
            Some(ConnectorCapability {
                declared_read_only: false,
                has_external_side_effect: true,
            }),
        )); // L3
        registry
    }

    #[test]
    fn node_risk_is_the_max_of_its_components() {
        let node = WorkflowNode {
            id: "n1".into(),
            title: "读取并外发".into(),
            component_ids: vec!["read_file".into(), "send_email".into()],
            params: json!({}),
            position: (0.0, 0.0),
        };
        assert_eq!(node_risk(&node, &registry()), RiskLevel::L3);
    }

    #[test]
    fn loop_must_have_a_positive_iteration_bound() {
        let unbounded = ControlNode::Loop {
            body: vec!["n1".into()],
            max_iterations: 0,
        };
        assert!(unbounded.validate().is_err());
        let bounded = ControlNode::Loop {
            body: vec!["n1".into()],
            max_iterations: 3,
        };
        assert!(bounded.validate().is_ok());
    }

    #[test]
    fn branch_and_merge_validate_trivially() {
        assert!(
            ControlNode::Branch {
                condition: "ok".into()
            }
            .validate()
            .is_ok()
        );
        assert!(ControlNode::Merge.validate().is_ok());
    }

    #[test]
    fn workflow_graph_round_trips_through_json() {
        let graph = WorkflowGraph {
            task: "调研并汇报".into(),
            nodes: vec![WorkflowNode {
                id: "n1".into(),
                title: "搜索".into(),
                component_ids: vec!["read_file".into()],
                params: json!({"q": "x"}),
                position: (10.0, 20.0),
            }],
            controls: vec![ControlEntry {
                id: "c1".into(),
                control: ControlNode::Loop {
                    body: vec!["n1".into()],
                    max_iterations: 2,
                },
            }],
            edges: vec![Edge {
                from: "n1".into(),
                to: "c1".into(),
            }],
        };
        let restored = WorkflowGraph::from_json(&graph.to_json().unwrap()).unwrap();
        assert_eq!(restored, graph);
    }

    #[test]
    fn graph_validation_rejects_unbounded_loops() {
        let graph = WorkflowGraph {
            task: "t".into(),
            nodes: vec![],
            controls: vec![ControlEntry {
                id: "c1".into(),
                control: ControlNode::Loop {
                    body: vec![],
                    max_iterations: 0,
                },
            }],
            edges: vec![],
        };
        assert!(graph.validate().is_err());
    }
}
