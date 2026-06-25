//! 工作流图:画布的数据模型。节点 = 一个或多个构件组合;连线表因果/顺序
//! (graph-as-trace,不按边传数据);控制节点纯编排、无副作用。独立于 autonomy
//! 的 `TaskPlan`,用自有节点 id。

use agent_core::RiskLevel;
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
/// 无构件(退化节点)按最低 L1 处理。
pub fn node_risk(node: &WorkflowNode, registry: &ComponentRegistry) -> RiskLevel {
    node.component_ids
        .iter()
        .filter_map(|id| registry.get(id))
        .map(|component| component.risk())
        .max_by_key(|risk| risk.as_u8())
        .unwrap_or(RiskLevel::L1)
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
}
