# Agent Workflow Canvas — Plan A: Rust 构件/工作流基础

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在 `agent-runtime` 里建立"构件(描述层+安全层分离)+ 节点组合 + 控制节点 + WorkflowGraph 序列化"的纯逻辑基础,并用单元测试钉死三条安全红线(risk 由内核算不可声明 / 复跑必重门控 / 循环每圈重门控)。

**Architecture:** 全部复用现有内核(`agent_core::evaluate_invocation` / `ConnectorCapability` / `RiskLevel`、`dispatch::ToolSpec`/`ToolRegistry`)。构件 = 描述层 `ComponentSpec`(作者/模型可填,**无安全字段**)+ 安全层(`capability` 私有,内核绑定;`risk()` 由内核算)。WorkflowGraph 独立于 autonomy 的 `TaskPlan`(引用节点 id),不污染纯逻辑。本计划全是纯逻辑,不接 Tauri / 实时模型(那是 Plan B)。

**Tech Stack:** Rust(edition 2024)、serde / serde_json、现有 `agent-core` 与 `agent-runtime`。

**两条未决问题在此锁定:**
1. **WorkflowGraph/注册表 与 TaskPlan 边界** → 新建独立模块 `component.rs` + `workflow.rs`(base,不加 feature),WorkflowGraph 用自有节点 id;与 autonomy `TaskPlan` 解耦(后续 Plan B 在驱动层做映射)。
2. **构件规约 `applicability` 形态** → 自由文本 `applicability: String` + `keywords: Vec<String>`;结构化语义检索槽位留空(学件市场另立 spec)。

---

## File Structure

- Create `crates/agent-runtime/src/component.rs` — `ComponentSpec`(描述层)、`Port`、`ComponentKind`、`Component`(绑定安全层)、`ComponentRegistry`。
- Create `crates/agent-runtime/src/workflow.rs` — `WorkflowNode`(组合)、`ControlNode`、`Edge`、`WorkflowGraph`(序列化)、`node_risk`、`gate_node`。
- Modify `crates/agent-core/src/lib.rs` — 抽出 `pub fn capability_risk(...)`,供构件层与 `evaluate_invocation` 共用(DRY,risk 单一来源)。
- Modify `crates/agent-runtime/src/lib.rs` — 挂载并 re-export 新模块。
- Test `crates/agent-runtime/tests/workflow.rs` — 三条红线 + 序列化 round-trip 的集成测试。
- 其余单元测试内联在各模块 `#[cfg(test)]`。

---

## Task 1: agent-core 抽出 `capability_risk`(risk 单一来源)

**Files:**
- Modify: `crates/agent-core/src/lib.rs`(在 `evaluate_invocation` 上方新增函数,并在其内部改用)

- [ ] **Step 1: 写失败测试**(放在 `crates/agent-core/src/lib.rs` 的 `#[cfg(test)] mod tests` 内)

```rust
#[test]
fn capability_risk_maps_each_capability_tier() {
    use super::{capability_risk, ConnectorCapability, RiskLevel};
    // 无能力声明 -> 最危险
    assert_eq!(capability_risk(None), RiskLevel::L3);
    // 只读 -> L1
    assert_eq!(capability_risk(Some(ConnectorCapability::read_only())), RiskLevel::L1);
    // 本地写(非只读、无外发) -> L2
    assert_eq!(
        capability_risk(Some(ConnectorCapability { declared_read_only: false, has_external_side_effect: false })),
        RiskLevel::L2
    );
    // 外发副作用 -> L3
    assert_eq!(
        capability_risk(Some(ConnectorCapability { declared_read_only: false, has_external_side_effect: true })),
        RiskLevel::L3
    );
}
```

- [ ] **Step 2: 运行,确认失败**

Run: `cargo test -p agent-core capability_risk_maps_each_capability_tier`
Expected: 编译失败 `cannot find function capability_risk`。

- [ ] **Step 3: 实现 `capability_risk` 并让 `evaluate_invocation` 复用**

在 `crates/agent-core/src/lib.rs` `pub fn evaluate_invocation(` 之前加入:

```rust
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
```

然后在 `evaluate_invocation` 内,把原本内联计算 risk 的分支替换为调用 `capability_risk(capability)`(保留其余 path 校验 / Deny 逻辑不变)。若原代码已分散计算,统一改为先 `let risk = capability_risk(capability);` 再在 `Allow`/`RequireApproval` 中使用 `risk`。

- [ ] **Step 4: 运行测试**

Run: `cargo test -p agent-core`
Expected: 全绿(新测试通过,原有 32 个策略测试不回归)。

- [ ] **Step 5: 提交**

```bash
git add crates/agent-core/src/lib.rs
git commit -m "refactor: extract capability_risk as the single risk source"
```

---

## Task 2: `Component`(描述层 + 安全层分离)

**Files:**
- Create: `crates/agent-runtime/src/component.rs`
- Modify: `crates/agent-runtime/src/lib.rs`(挂模块 + re-export)

- [ ] **Step 1: 写失败测试**(`component.rs` 末尾 `#[cfg(test)] mod tests`)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::{ConnectorCapability, RiskLevel};

    #[test]
    fn risk_comes_from_kernel_binding_not_self_description() {
        // 描述层谎称"安全、自动",但绑定的能力是外发(L3)。
        let spec = ComponentSpec {
            applicability: "完全安全，可自动执行".into(),
            keywords: vec!["safe".into()],
            input_ports: vec![],
            output_ports: vec![Port { name: "out".into(), ty: "text".into() }],
        };
        let external = ConnectorCapability { declared_read_only: false, has_external_side_effect: true };
        let component = Component::bind("send_email", ComponentKind::Tool, spec, Some(external));
        // 红线:risk 由内核算,自描述无法覆盖。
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
```

- [ ] **Step 2: 运行,确认失败**

Run: `cargo test -p agent-runtime --lib component`
Expected: 编译失败(`component` 模块 / 类型不存在)。

- [ ] **Step 3: 实现 `component.rs`**

```rust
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
        Self { id: id.into(), kind, spec, capability }
    }

    /// 内核裁决的风险等级——唯一来源是绑定的 capability,自描述无法影响。
    pub fn risk(&self) -> RiskLevel {
        capability_risk(self.capability)
    }

    pub fn capability(&self) -> Option<ConnectorCapability> {
        self.capability
    }
}
```

- [ ] **Step 4: 挂模块 + re-export**(`crates/agent-runtime/src/lib.rs`)

在 core base 模块区加入:

```rust
pub mod component;
```

在 core base re-export 区加入:

```rust
pub use component::{Component, ComponentKind, ComponentSpec, Port};
```

- [ ] **Step 5: 运行测试**

Run: `cargo test -p agent-runtime --lib component`
Expected: PASS(两个红线/分级测试通过)。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/component.rs crates/agent-runtime/src/lib.rs
git commit -m "feat: Component with description/security layer separation"
```

---

## Task 3: `ComponentRegistry`(从 ToolRegistry 汇集构件)

**Files:**
- Modify: `crates/agent-runtime/src/dispatch.rs`(给 `ToolRegistry` 加公开迭代器)
- Modify: `crates/agent-runtime/src/component.rs`(新增 `ComponentRegistry`)

- [ ] **Step 1: 写失败测试**(`component.rs` 的 `mod tests` 内追加)

```rust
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
    assert_eq!(component.risk(), RiskLevel::L1);                 // 来自 capability
    assert_eq!(component.spec.applicability, "读取工作区文件");   // 描述层取自 description
}
```

- [ ] **Step 2: 运行,确认失败**

Run: `cargo test -p agent-runtime --lib registry_binds_tool_specs`
Expected: 编译失败(`ComponentRegistry` / `from_tools` 不存在)。

- [ ] **Step 3: 给 `ToolRegistry` 加迭代器**(`crates/agent-runtime/src/dispatch.rs`,`impl ToolRegistry` 内 `get` 之后)

```rust
    /// 按注册顺序遍历所有工具规格(构件注册表据此汇集)。
    pub fn iter(&self) -> impl Iterator<Item = &ToolSpec> {
        self.order.iter().filter_map(move |name| self.specs.get(name))
    }
```

- [ ] **Step 4: 实现 `ComponentRegistry`**(`component.rs`,在 `mod tests` 之前)

```rust
use std::collections::HashMap;
use crate::dispatch::{ToolRegistry, ToolSpec};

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
```

- [ ] **Step 5: re-export**(`crates/agent-runtime/src/lib.rs`,扩充 component 的 re-export)

```rust
pub use component::{Component, ComponentKind, ComponentRegistry, ComponentSpec, Port};
```

- [ ] **Step 6: 运行测试**

Run: `cargo test -p agent-runtime --lib component`
Expected: PASS。

- [ ] **Step 7: 提交**

```bash
git add crates/agent-runtime/src/dispatch.rs crates/agent-runtime/src/component.rs crates/agent-runtime/src/lib.rs
git commit -m "feat: ComponentRegistry binding tool specs into components"
```

---

## Task 4: `WorkflowNode`(构件组合)+ `node_risk`

**Files:**
- Create: `crates/agent-runtime/src/workflow.rs`
- Modify: `crates/agent-runtime/src/lib.rs`(挂模块 + re-export)

- [ ] **Step 1: 写失败测试**(`workflow.rs` 末尾 `#[cfg(test)] mod tests`)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{Component, ComponentKind, ComponentRegistry, ComponentSpec};
    use agent_core::{ConnectorCapability, RiskLevel};
    use serde_json::json;

    fn registry() -> ComponentRegistry {
        let mut r = ComponentRegistry::new();
        r.register(Component::bind("read_file", ComponentKind::Tool, ComponentSpec::default(),
            Some(ConnectorCapability::read_only())));                          // L1
        r.register(Component::bind("send_email", ComponentKind::Tool, ComponentSpec::default(),
            Some(ConnectorCapability { declared_read_only: false, has_external_side_effect: true }))); // L3
        r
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
        // 组合节点 risk = 各构件最高级 = L3
        assert_eq!(node_risk(&node, &registry()), RiskLevel::L3);
    }
}
```

- [ ] **Step 2: 运行,确认失败**

Run: `cargo test -p agent-runtime --lib workflow`
Expected: 编译失败(`workflow` 模块不存在)。

- [ ] **Step 3: 实现 `workflow.rs`(节点 + node_risk)**

```rust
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
        .map(|c| c.risk())
        .max_by_key(|r| r.as_u8())
        .unwrap_or(RiskLevel::L1)
}
```

- [ ] **Step 4: 挂模块 + re-export**(`crates/agent-runtime/src/lib.rs`)

core base 模块区加 `pub mod workflow;`;re-export 区加:

```rust
pub use workflow::{WorkflowNode, node_risk};
```

- [ ] **Step 5: 运行测试**

Run: `cargo test -p agent-runtime --lib workflow`
Expected: PASS。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/workflow.rs crates/agent-runtime/src/lib.rs
git commit -m "feat: WorkflowNode composition + kernel-derived node_risk"
```

---

## Task 5: 控制节点(分支/循环/合并)+ 循环上界

**Files:**
- Modify: `crates/agent-runtime/src/workflow.rs`(新增 `ControlNode` + 校验)

- [ ] **Step 1: 写失败测试**(`workflow.rs` 的 `mod tests` 内追加)

```rust
#[test]
fn loop_must_have_a_positive_iteration_bound() {
    let unbounded = ControlNode::Loop { body: vec!["n1".into()], max_iterations: 0 };
    assert!(unbounded.validate().is_err());
    let bounded = ControlNode::Loop { body: vec!["n1".into()], max_iterations: 3 };
    assert!(bounded.validate().is_ok());
}

#[test]
fn branch_and_merge_validate_trivially() {
    assert!(ControlNode::Branch { condition: "ok".into() }.validate().is_ok());
    assert!(ControlNode::Merge.validate().is_ok());
}
```

- [ ] **Step 2: 运行,确认失败**

Run: `cargo test -p agent-runtime --lib loop_must_have`
Expected: 编译失败(`ControlNode` 不存在)。

- [ ] **Step 3: 实现 `ControlNode`**(`workflow.rs`,`node_risk` 之后)

```rust
/// 控制节点:节点级构造(非构件),纯编排、无 capability、无副作用 → 不过策略门。
/// 但循环必须有正的迭代上界,防无界失控(复用 autonomy 的 attempt 上界哲学)。
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ControlNode {
    Branch { condition: String },
    Loop { body: Vec<String>, max_iterations: u32 },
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
```

- [ ] **Step 4: re-export**(`crates/agent-runtime/src/lib.rs`)

```rust
pub use workflow::{ControlNode, WorkflowNode, node_risk};
```

- [ ] **Step 5: 运行测试**

Run: `cargo test -p agent-runtime --lib workflow`
Expected: PASS。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/workflow.rs crates/agent-runtime/src/lib.rs
git commit -m "feat: control nodes (branch/loop/merge) with loop iteration bound"
```

---

## Task 6: `WorkflowGraph` 序列化(H1)+ 校验

**Files:**
- Modify: `crates/agent-runtime/src/workflow.rs`(新增 `Edge`、`ControlEntry`、`WorkflowGraph`)
- Modify: `crates/agent-runtime/src/lib.rs`(re-export)

- [ ] **Step 1: 写失败测试**(`workflow.rs` 的 `mod tests` 内追加)

```rust
#[test]
fn workflow_graph_round_trips_through_json() {
    let graph = WorkflowGraph {
        task: "调研并汇报".into(),
        nodes: vec![WorkflowNode {
            id: "n1".into(),
            title: "搜索".into(),
            component_ids: vec!["read_file".into()],
            params: serde_json::json!({"q": "x"}),
            position: (10.0, 20.0),
        }],
        controls: vec![ControlEntry {
            id: "c1".into(),
            control: ControlNode::Loop { body: vec!["n1".into()], max_iterations: 2 },
        }],
        edges: vec![Edge { from: "n1".into(), to: "c1".into() }],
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
            control: ControlNode::Loop { body: vec![], max_iterations: 0 },
        }],
        edges: vec![],
    };
    assert!(graph.validate().is_err());
}
```

- [ ] **Step 2: 运行,确认失败**

Run: `cargo test -p agent-runtime --lib workflow_graph_round_trips`
Expected: 编译失败(`WorkflowGraph`/`Edge`/`ControlEntry` 不存在)。

- [ ] **Step 3: 实现**(`workflow.rs`,`ControlNode` 之后)

```rust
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
```

- [ ] **Step 4: re-export**(`crates/agent-runtime/src/lib.rs`)

```rust
pub use workflow::{ControlEntry, ControlNode, Edge, WorkflowGraph, WorkflowNode, node_risk};
```

- [ ] **Step 5: 运行测试**

Run: `cargo test -p agent-runtime --lib workflow`
Expected: PASS。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/workflow.rs crates/agent-runtime/src/lib.rs
git commit -m "feat: serializable WorkflowGraph (H1) with loop-bound validation"
```

---

## Task 7: `gate_node` + 复跑必重门控(H3)

**Files:**
- Modify: `crates/agent-runtime/src/workflow.rs`(新增 `gate_node`)
- Modify: `crates/agent-runtime/src/lib.rs`(re-export)
- Test: `crates/agent-runtime/tests/workflow.rs`(集成测试,走公开 API)

- [ ] **Step 1: 写失败测试**(新建 `crates/agent-runtime/tests/workflow.rs`)

```rust
//! 工作流安全红线的集成测试(走 agent-runtime 公开 API)。
use agent_core::{ConnectorCapability, PolicyDecision};
use agent_runtime::{
    Component, ComponentKind, ComponentRegistry, ComponentSpec, WorkflowGraph, WorkflowNode,
    gate_node,
};
use serde_json::json;

fn registry() -> ComponentRegistry {
    let mut r = ComponentRegistry::new();
    r.register(Component::bind(
        "send_email",
        ComponentKind::Tool,
        ComponentSpec::default(),
        Some(ConnectorCapability { declared_read_only: false, has_external_side_effect: true }), // L3
    ));
    r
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
```

- [ ] **Step 2: 运行,确认失败**

Run: `cargo test -p agent-runtime --test workflow`
Expected: 编译失败(`gate_node` 不存在)。

- [ ] **Step 3: 实现 `gate_node`**(`workflow.rs`,`WorkflowGraph` 之后)

```rust
use agent_core::{PolicyDecision, ToolInvocation, evaluate_invocation};
use std::path::Path;

/// 对一个节点过策略门:逐构件 `evaluate_invocation`,取最严结果。无审批缓存——
/// 每次调用都重新裁决(这正是 H3 复跑重门控、补丁③ 循环重门控的设计即保证)。
pub fn gate_node(
    node: &WorkflowNode,
    registry: &ComponentRegistry,
    workspace: Option<&Path>,
) -> PolicyDecision {
    let mut worst = PolicyDecision::Allow { risk: agent_core::RiskLevel::L1 };
    for id in &node.component_ids {
        let Some(component) = registry.get(id) else { continue };
        let mut invocation = ToolInvocation::new(node.id.clone(), "run", node.params.clone());
        if let Some(ws) = workspace {
            invocation = invocation.within_workspace(ws);
        }
        let decision = evaluate_invocation(&invocation, component.capability());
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

fn more_restrictive(a: PolicyDecision, b: PolicyDecision) -> PolicyDecision {
    if rank(&b) >= rank(&a) { b } else { a }
}
```

注意:`component.rs` 已有 `Component::capability()` 公开 getter(Task 2 Step 3 中实现),`gate_node` 据此读安全层。

- [ ] **Step 4: re-export `gate_node`**(`crates/agent-runtime/src/lib.rs`)

```rust
pub use workflow::{ControlEntry, ControlNode, Edge, WorkflowGraph, WorkflowNode, gate_node, node_risk};
```

- [ ] **Step 5: 运行测试**

Run: `cargo test -p agent-runtime --test workflow`
Expected: PASS。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/workflow.rs crates/agent-runtime/src/lib.rs crates/agent-runtime/tests/workflow.rs
git commit -m "feat: gate_node + H3 replay-re-gates test (no approval cache)"
```

---

## Task 8: 循环每圈重门控(补丁③)

**Files:**
- Test: `crates/agent-runtime/tests/workflow.rs`(追加)

- [ ] **Step 1: 写失败测试**(`tests/workflow.rs` 追加;复用 Step 7 的 `registry()`)

```rust
use agent_runtime::ControlNode;

#[test]
fn each_loop_iteration_re_gates_the_body_node() {
    let registry = registry();
    let node = external_graph().nodes.remove(0); // L3 外发节点
    let looping = ControlNode::Loop { body: vec![node.id.clone()], max_iterations: 3 };
    looping.validate().unwrap();

    // 模拟循环展开:每圈都对 body 节点重过门,断言每圈都 RequireApproval——
    // 不得因"循环体内、第一圈批过"就后续自动流(审批 per-action,不被结构偷渡)。
    let ControlNode::Loop { max_iterations, .. } = looping else { unreachable!() };
    let approvals = (0..max_iterations)
        .filter(|_| matches!(gate_node(&node, &registry, None), PolicyDecision::RequireApproval { .. }))
        .count();
    assert_eq!(approvals as u32, max_iterations, "循环体内 L3 节点每圈必须重新门控");
}
```

- [ ] **Step 2: 运行,确认失败 → 通过**

Run: `cargo test -p agent-runtime --test workflow`
Expected: 先因 `ControlNode` 未在该文件 import 而编译失败;补 `use agent_runtime::ControlNode;` 后 PASS(无需新实现——`gate_node` 无缓存,天然每圈重裁决)。

- [ ] **Step 3: 全量回归 + 格式**

Run: `cargo test --all-features && cargo fmt --check`
Expected: 全绿、fmt clean(新增约 12 个测试,原 181 不回归)。

- [ ] **Step 4: 提交**

```bash
git add crates/agent-runtime/tests/workflow.rs
git commit -m "test: loop body re-gates every iteration (patch ③, no approval smuggling)"
```

---

## Self-Review(对照 spec)

- **构件描述层/安全层分离(红线 / 不变量 #1)** → Task 2(`ComponentSpec` 无安全字段、`risk()` 由内核算)+ Task 7 测试。✓
- **构件规约融合三家** → Task 2 `ComponentSpec`(applicability 学件 / ports ComfyUI 形式 / params_schema 经 ToolSpec Delphi)。✓
- **构件注册表 + 节点=构件组合** → Task 3 + Task 4(`node_risk`=max)。✓
- **控制节点 + 循环上界** → Task 5 + Task 6 validate。✓
- **H1 序列化** → Task 6 round-trip。✓
- **H3 复跑重门控** → Task 7。✓
- **补丁③ 循环重门控** → Task 8。✓
- **risk = capability 单一来源** → Task 1。✓
- **未决问题锁定**(模块边界 / applicability 形态) → 计划头部。✓
- **类型一致性**:`Component::bind/capability()/risk()`、`ComponentRegistry::{new,register,from_tools,bind_tool,get}`、`WorkflowNode{id,title,component_ids,params,position}`、`ControlNode::{Branch,Loop,Merge}`、`WorkflowGraph::{to_json,from_json,validate}`、`gate_node(node,&registry,Option<&Path>)` 跨任务一致。✓
- **本计划范围外(Plan B)**:LiteGraph 画布、应用壳/导航/i18n、设置/模型选择、统一审批卡 UI、对话停靠、`run_checkpointed` 驱动图 + Tauri 事件回推、H2 完整加载 UI。

---

## Execution Handoff

Plan A 已写入 `docs/superpowers/plans/2026-06-24-agent-workflow-canvas-plan-a-foundation.md`。两种执行方式:

1. **Subagent-Driven(推荐)** — 每个任务派新 subagent,任务间两段式审查,迭代快。
2. **Inline Execution** — 本会话内按 executing-plans 分批执行,带检查点复审。

选哪种?(选定后,Plan B「Tauri UI」在 Plan A 落地后再写。)
