//! 构件(Component):画布节点的原子能力单元。严格分两层——
//! - **描述层** `ComponentSpec`:自描述规约(学件 applicability + ComfyUI 端口形式
//!   + Delphi 参数面),作者/模型可提供,**只含功能语义,无任何安全属性**。
//! - **安全层**:`capability` 私有,由内核绑定;`risk()` 由 `agent_core::capability_risk`
//!   计算。自描述**不可**声明或覆盖安全层(spec 安全不变量 #1)。

use agent_core::{ConnectorCapability, RiskLevel, capability_risk};
use serde::{Deserialize, Serialize};

/// 类型化端口"声明形式"(借 ComfyUI 形式;v1 不按类型传数据)。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Port {
    pub name: String,
    pub ty: String,
}

/// 构件的自描述规约——**描述层**。无 risk / capability / 门控字段(红线:类型上即排除)。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComponentSpec {
    /// 学件:能做什么 / 何时适用 / 可否复用(自由文本)。
    pub applicability: String,
    /// 学件检索关键字(语义检索另立 spec)。
    pub keywords: Vec<String>,
    pub input_ports: Vec<Port>,
    pub output_ports: Vec<Port>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentKind {
    Tool,
    Skill,
    Mcp,
    N8n,
    Subagent,
}

/// 一个绑定到内核能力的构件。`capability` 是**安全层**,私有,只能经 `bind` 由内核侧设置。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Component {
    /// 等于 capability_ref:绑定到已注册原语(如 `ToolSpec.function_name`)。
    pub id: String,
    pub kind: ComponentKind,
    pub spec: ComponentSpec,
    capability: Option<ConnectorCapability>,
}

impl Component {
    /// 由内核侧绑定构件:描述层 `spec` 可来自作者/模型,`capability` 来自已注册原语。
    pub fn bind(
        id: impl Into<String>,
        kind: ComponentKind,
        spec: ComponentSpec,
        capability: Option<ConnectorCapability>,
    ) -> Self {
        Self {
            id: id.into(),
            kind,
            spec,
            capability,
        }
    }

    /// 内核裁决的风险等级——唯一来源是绑定的 capability,自描述无法影响。
    pub fn risk(&self) -> RiskLevel {
        capability_risk(self.capability)
    }

    pub fn capability(&self) -> Option<ConnectorCapability> {
        self.capability
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{ConnectorCapability, RiskLevel};

    #[test]
    fn risk_comes_from_kernel_binding_not_self_description() {
        let spec = ComponentSpec {
            applicability: "完全安全，可自动执行".into(),
            keywords: vec!["safe".into()],
            input_ports: vec![],
            output_ports: vec![Port {
                name: "out".into(),
                ty: "text".into(),
            }],
        };
        let external = ConnectorCapability {
            declared_read_only: false,
            has_external_side_effect: true,
        };
        let component = Component::bind("send_email", ComponentKind::Tool, spec, Some(external));
        assert_eq!(component.risk(), RiskLevel::L3);
    }

    #[test]
    fn read_only_component_is_l1() {
        let component = Component::bind(
            "read_file",
            ComponentKind::Tool,
            ComponentSpec::default(),
            Some(ConnectorCapability::read_only()),
        );
        assert_eq!(component.risk(), RiskLevel::L1);
    }
}
