//! 构件(Component):画布节点的原子能力单元。严格分两层——
//! - **描述层** `ComponentSpec`:自描述规约(学件 applicability + ComfyUI 端口形式
//!   + Delphi 参数面),作者/模型可提供,**只含功能语义,无任何安全属性**。
//! - **安全层**:`capability` 私有,由内核绑定;`risk()` 由 `agent_core::capability_risk`
//!   计算。自描述**不可**声明或覆盖安全层(spec 安全不变量 #1)。

use std::collections::HashMap;

use agent_core::{ConnectorCapability, RiskLevel, capability_risk};
use serde::{Deserialize, Serialize};

use crate::dispatch::{ToolRegistry, ToolSpec};

/// 类型化端口"声明形式"(借 ComfyUI 形式;v1 不按类型传数据)。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Port {
    pub name: String,
    pub ty: String,
}

/// 构件的自描述规约——**描述层**。无 risk / capability / 门控字段(红线:类型上即排除)。
/// 参数 schema(Delphi 参数面)在 v1 由所绑定的 `ToolSpec.parameters_schema` 提供,不在此
/// 重复(避免描述层引入 `serde_json::Value` 而破坏本结构的 `Eq`);Plan B 渲染参数面时按
/// 构件 id 从注册表/ToolSpec 取 schema。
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

/// 构件注册表:把内核已注册的能力汇集成可被节点引用的构件。v1 从 `ToolRegistry`
/// 绑定(技能/MCP 也以 ToolSpec 形式注册,故一并纳入,kind 暂统一为 Tool)。
#[derive(Debug, Clone, Default)]
pub struct ComponentRegistry {
    components: HashMap<String, Component>,
}

impl ComponentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 由一个 `ToolSpec` 绑定出构件:描述层取自 `description`/`parameters_schema`,
    /// 安全层 `capability` 原样取自 ToolSpec(内核侧来源,非自描述)。
    pub fn bind_tool(&mut self, spec: &ToolSpec) -> &mut Self {
        let component = Component::bind(
            spec.function_name.clone(),
            ComponentKind::Tool,
            ComponentSpec {
                applicability: spec.description.clone(),
                keywords: Vec::new(),
                input_ports: Vec::new(),
                output_ports: Vec::new(),
            },
            spec.capability,
        );
        self.components.insert(component.id.clone(), component);
        self
    }

    pub fn from_tools(tools: &ToolRegistry) -> Self {
        let mut registry = Self::new();
        for spec in tools.iter() {
            registry.bind_tool(spec);
        }
        registry
    }

    pub fn register(&mut self, component: Component) -> &mut Self {
        self.components.insert(component.id.clone(), component);
        self
    }

    pub fn get(&self, id: &str) -> Option<&Component> {
        self.components.get(id)
    }
}

/// 构件的前端展示视图:把描述层 + 内核算出的 risk 合成一个可序列化对象给画布调色板。
/// `risk` 由 `Component::risk()` 计算(内核),不是自描述字段。
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ComponentView {
    pub id: String,
    pub kind: ComponentKind,
    pub risk: RiskLevel,
    pub applicability: String,
    pub keywords: Vec<String>,
    pub input_ports: Vec<Port>,
    pub output_ports: Vec<Port>,
}

/// 把注册表里的全部构件转成可发给前端的视图列表(按 id 稳定排序,前端列表不抖)。
pub fn component_views(registry: &ComponentRegistry) -> Vec<ComponentView> {
    let mut views: Vec<ComponentView> = registry
        .components
        .values()
        .map(|component| ComponentView {
            id: component.id.clone(),
            kind: component.kind,
            risk: component.risk(),
            applicability: component.spec.applicability.clone(),
            keywords: component.spec.keywords.clone(),
            input_ports: component.spec.input_ports.clone(),
            output_ports: component.spec.output_ports.clone(),
        })
        .collect();
    views.sort_by(|a, b| a.id.cmp(&b.id));
    views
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

    #[test]
    fn registry_binds_tool_specs_into_components() {
        use crate::dispatch::{ToolRegistry, ToolSpec};
        use serde_json::json;
        let mut tools = ToolRegistry::new();
        tools.register(ToolSpec {
            function_name: "read_file".into(),
            tool: "fs".into(),
            action: "read".into(),
            description: "读取工作区文件".into(),
            capability: Some(ConnectorCapability::read_only()),
            uses_workspace: true,
            parameters_schema: json!({"type":"object"}),
        });
        let registry = ComponentRegistry::from_tools(&tools);
        let component = registry.get("read_file").expect("已绑定");
        assert_eq!(component.kind, ComponentKind::Tool);
        assert_eq!(component.risk(), RiskLevel::L1);
        assert_eq!(component.spec.applicability, "读取工作区文件");
    }

    #[test]
    fn component_views_expose_kernel_risk_and_self_description() {
        let mut registry = ComponentRegistry::new();
        registry.register(Component::bind(
            "send_email",
            ComponentKind::Tool,
            ComponentSpec {
                applicability: "给某人发邮件".into(),
                keywords: vec!["email".into()],
                input_ports: vec![Port {
                    name: "to".into(),
                    ty: "text".into(),
                }],
                output_ports: vec![],
            },
            Some(ConnectorCapability {
                declared_read_only: false,
                has_external_side_effect: true,
            }),
        ));
        let views = component_views(&registry);
        let view = views
            .iter()
            .find(|v| v.id == "send_email")
            .expect("present");
        assert_eq!(view.risk, RiskLevel::L3); // 内核算,非自描述
        assert_eq!(view.applicability, "给某人发邮件"); // 描述层
        assert_eq!(view.input_ports.len(), 1);
        let json = serde_json::to_string(view).unwrap();
        assert!(json.contains("send_email"));
    }
}
