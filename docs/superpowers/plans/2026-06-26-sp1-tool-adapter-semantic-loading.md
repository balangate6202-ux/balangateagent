# SP1 — ToolAdapter 抽象 + 语义按需加载 实施计划

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把所有来源的工具/技能标准化注册进可检索索引,由 Kernel 用确定性控制流 + 本地 embedding 语义检索按需加载相关子集给模型。

**Architecture:** 新增 `ToolAdapter`(只发现+执行,不声明能力)+ 本地 `CapabilityCatalog`(能力/风险/core/逻辑名解析,内核所有)+ embedding 索引/检索器 + Kernel 确定性控制循环(预算账本 + 六项交集过滤 + 终止原因进 trace)。模型决策面仅 4 个内容项;一切"是否/够没够/终止"由 Kernel 算。

**Tech Stack:** Rust(`agent-runtime` / `agent-core`)、`rusqlite`(向量索引)、`reqwest`(llama-server `--embedding` HTTP)、现有 `ToolExecutor`/`CompositeExecutor`/`SkillManifest`/`DelegationGrant`/`ScriptedModel`。

**Spec:** `docs/superpowers/specs/2026-06-26-tool-adapter-semantic-loading-design.md`(逐节引用见各 Task)。

---

## 文件结构(先锁分解)

| 文件 | 职责 | 新建/改 |
|---|---|---|
| `crates/agent-runtime/src/intent.rs` | `CapabilityAxis` 枚举 + `IntentSignal`(契约①) | 新建 |
| `crates/agent-runtime/src/control.rs` | `BudgetLedger` + `Termination` 原因枚举 + `TaskControl` | 新建 |
| `crates/agent-runtime/src/catalog.rs` | `CapabilityCatalog`:`capability_of`/`risk_of`/`is_core`/`resolve`;`effective_tools` 六项交集纯函数 | 新建 |
| `crates/agent-runtime/src/tool_adapter.rs` | `ToolAdapter` trait + `DiscoveredTool` + `register_adapters`(收集→ToolRegistry) | 新建 |
| `crates/agent-runtime/src/adapters/mcp_adapter.rs` | `McpToolAdapter`(包 `StdioMcpTransport`) | 新建 |
| `crates/agent-runtime/src/adapters/native_adapter.rs` | `NativeToolAdapter`(包内存 executor + 其 ToolSpec) | 新建 |
| `crates/agent-runtime/src/embedding.rs` | `Embedder` trait + `LlamaEmbedder`(HTTP,失败闭合) | 新建 |
| `crates/agent-runtime/src/tool_index.rs` | `ToolIndex`(sqlite 存/对账 diff) + `Retriever`(cosine) | 新建 |
| `crates/agent-runtime/src/skill.rs` | `SkillManifest` 加 `requested_tools`/`capability_axes`/`retrieval_doc` | 改 |
| `crates/agent-runtime/src/agent.rs` | `AgentSession` 控制循环:两段闸门、`via_skill` per-step、转移表、终止进 trace | 改 |
| `crates/agent-runtime/src/lib.rs` | 导出新模块 | 改 |

`risk(t)` 对齐现有 `agent_core::RiskLevel`(L0–L3);spec 里的 Low/Med/High 映射为 `ceiling = if via_skill { L3 } else { L1 }`(旁路只放 ≤L1 低危)。

---

## Task 1: CapabilityAxis + IntentSignal(契约①,纯类型)

**Spec:** C.1 / C.2。

**Files:**
- Create: `crates/agent-runtime/src/intent.rs`
- Modify: `crates/agent-runtime/src/lib.rs`(加 `pub mod intent;` + re-export)

- [ ] **Step 1: 写失败测试**(在 `intent.rs` 末尾)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_required_axes_from_controlled_vocab() {
        let v = json!({"summary": "查行业板块", "required_capabilities": ["Read", "Network"]});
        let sig: IntentSignal = serde_json::from_value(v).unwrap();
        assert_eq!(sig.required_capabilities, vec![CapabilityAxis::Read, CapabilityAxis::Network]);
    }

    #[test]
    fn empty_required_means_trivial() {
        let v = json!({"summary": "只是聊天", "required_capabilities": []});
        let sig: IntentSignal = serde_json::from_value(v).unwrap();
        assert!(sig.required_capabilities.is_empty());
    }

    #[test]
    fn rejects_axis_outside_vocab() {
        // 受控词表:模型不能自由生成 "need_file_access" 这类标签
        let v = json!({"summary": "x", "required_capabilities": ["need_file_access"]});
        assert!(serde_json::from_value::<IntentSignal>(v).is_err());
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime intent::`
Expected: 编译失败(`CapabilityAxis`/`IntentSignal` 未定义)。

- [ ] **Step 3: 写最小实现**(在 `intent.rs` 顶部)

```rust
//! 契约①:模型在【粗能力轴】上声明意图。轴是 Kernel 暴露给模型的唯一能力词表——
//! 故意不是具体 tool、不是 risk 等级;细粒度由 Kernel 私有裁决(见 spec C.1)。

use serde::{Deserialize, Serialize};

/// 暴露给模型声明意图的粗能力轴。受控枚举:序列化名固定,模型不能自造标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityAxis {
    Read,
    Write,
    Network,
    Compute,
}

/// 模型在意图步产出的结构化信号(纯请求/内容,Kernel 处置)。
#[derive(Clone, Debug, Deserialize)]
pub struct IntentSignal {
    pub summary: String,
    /// 只能取自受控枚举;空 = trivial(不触发检索,见 spec B.3)。
    pub required_capabilities: Vec<CapabilityAxis>,
}
```

- [ ] **Step 4: 在 lib.rs 接线**

`crates/agent-runtime/src/lib.rs` 的 `// --- Core base ---` 模块区加 `pub mod intent;`,re-export 区加:
```rust
pub use intent::{CapabilityAxis, IntentSignal};
```

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime intent::`
Expected: 3 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/intent.rs crates/agent-runtime/src/lib.rs
git commit -m "feat(sp1): CapabilityAxis + IntentSignal — contract① controlled-vocab intent"
```

---

## Task 2: BudgetLedger + Termination(确定性控制的计数器与终止原因)

**Spec:** B.1 / B.3(终止原因)/ F.6。

**Files:**
- Create: `crates/agent-runtime/src/control.rs`
- Modify: `crates/agent-runtime/src/lib.rs`

- [ ] **Step 1: 写失败测试**(`control.rs` 末尾)

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrement_reports_exhaustion() {
        let mut l = BudgetLedger { step_budget: 1, retrieval_budget: 0, retry_budget: 2 };
        assert!(l.spend_step().is_ok());          // 1 -> 0
        assert_eq!(l.spend_step(), Err(Termination::StepExhausted));
        assert_eq!(l.spend_retrieval(), Err(Termination::BudgetExhausted("retrieval")));
    }

    #[test]
    fn termination_reason_is_explicit() {
        // 终止原因必须可枚举可比较(E 测试要断言 kernel 终止 vs 模型自述)
        let done = Termination::Completed;
        assert_ne!(done, Termination::StepExhausted);
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime control::`
Expected: 编译失败。

- [ ] **Step 3: 写最小实现**(`control.rs` 顶部)

```rust
//! Kernel 确定性控制:预算账本 + 终止原因。一切"够没够/终止"由计数器决定,
//! 模型不产出控制 token(spec B 节)。

use std::collections::HashSet;
use crate::intent::CapabilityAxis;

/// 为什么这次任务停了 —— 必须显式、可进 trace(spec B.3 / F.6)。
/// `Completed` 由 audit 派生的证据触发,不是模型自述。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Termination {
    Completed,
    BudgetExhausted(&'static str), // which: "retrieval" | "retry"
    StepExhausted,
}

/// 每任务计数器。每次 spend_* 扣减,归零返回对应 Termination(强制终止)。
#[derive(Clone, Debug)]
pub struct BudgetLedger {
    pub step_budget: u32,
    pub retrieval_budget: u32,
    pub retry_budget: u32,
}

impl BudgetLedger {
    pub fn spend_step(&mut self) -> Result<(), Termination> {
        self.step_budget = self.step_budget.checked_sub(1).ok_or(Termination::StepExhausted)?;
        if self.step_budget == 0 { /* 下一次 spend 会触发;本次允许收尾 */ }
        Ok(())
    }
    pub fn spend_retrieval(&mut self) -> Result<(), Termination> {
        self.retrieval_budget = self
            .retrieval_budget
            .checked_sub(1)
            .ok_or(Termination::BudgetExhausted("retrieval"))?;
        Ok(())
    }
    pub fn spend_retry(&mut self) -> Result<(), Termination> {
        self.retry_budget = self
            .retry_budget
            .checked_sub(1)
            .ok_or(Termination::BudgetExhausted("retry"))?;
        Ok(())
    }
}

/// 每任务控制状态。`via_skill` 故意【不在此】——它是 per-step 派生值(spec D.1)。
#[derive(Clone, Debug)]
pub struct TaskControl {
    pub loaded_axes: HashSet<CapabilityAxis>, // 每任务重置;随成功加载单调增长
    pub ledger: BudgetLedger,
}

impl TaskControl {
    pub fn new(ledger: BudgetLedger) -> Self {
        Self { loaded_axes: HashSet::new(), ledger }
    }
}
```

修正 `spend_step`:`checked_sub(1)` 在 0 时返回 None → 这正是"归零即终止",删掉那行无用 if。最终 `spend_step` 体:
```rust
    pub fn spend_step(&mut self) -> Result<(), Termination> {
        self.step_budget = self.step_budget.checked_sub(1).ok_or(Termination::StepExhausted)?;
        Ok(())
    }
```

- [ ] **Step 4: 接线 lib.rs**

加 `pub mod control;` + `pub use control::{BudgetLedger, TaskControl, Termination};`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime control::`
Expected: 2 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/control.rs crates/agent-runtime/src/lib.rs
git commit -m "feat(sp1): BudgetLedger + Termination reason + TaskControl (kernel-owned)"
```

---

## Task 3: CapabilityCatalog + `effective_tools` 六项交集(可审计核心)

**Spec:** C.4 / C.6 / D.4(resolve 进 trace)。这是整份 spec 最该测的纯函数——每个交集算子逐个验收窄。

**Files:**
- Create: `crates/agent-runtime/src/catalog.rs`
- Modify: `crates/agent-runtime/src/lib.rs`

- [ ] **Step 1: 写失败测试**(`catalog.rs` 末尾)—— 六项交集逐项 + 关键不变量

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::RiskLevel;

    // 造一个最小 catalog:三个已知工具 + core 标记 + 一个别名。
    fn fixture() -> CapabilityCatalog {
        let mut c = CapabilityCatalog::new();
        c.insert("mcp:pg/pg_query", RiskLevel::L1, false, &["pg_query"]);     // 低危,别名 pg_query
        c.insert("native/fs_write", RiskLevel::L3, false, &["fs_write"]);     // 高危
        c.insert("native/search_tools", RiskLevel::L0, true, &["search_tools"]); // core
        c
    }

    #[test]
    fn unknown_capability_is_excluded_fail_closed() {
        let c = fixture();
        // "native/unlisted" 不在 catalog → catalog_allowed 不含它(fail-closed)
        assert!(!c.is_allowed("native/unlisted"));
        assert!(c.is_allowed("mcp:pg/pg_query"));
    }

    #[test]
    fn resolve_maps_logical_to_namespaced_and_drops_unknown() {
        let c = fixture();
        let (resolved, dropped) = c.resolve(&["pg_query".into(), "ghost_tool".into()]);
        assert_eq!(resolved, vec!["mcp:pg/pg_query".to_string()]);
        assert_eq!(dropped, vec!["ghost_tool".to_string()]); // 丢弃项要能上报(进 trace)
    }

    #[test]
    fn effective_tools_intersects_all_six_terms() {
        let c = fixture();
        let candidates = vec!["mcp:pg/pg_query".into(), "native/fs_write".into(), "native/unlisted".into()];
        let live = |t: &str| t != "native/fs_write"; // fs_write 当前不可用
        // via_skill=true(High ceiling),无委派(None→ALL),requested 只含 pg_query
        let eff = effective_tools(
            &c, &candidates, /*via_skill*/ true, /*delegation*/ None,
            /*requested*/ Some(&["pg_query".into()]), &live,
        );
        // unlisted 被 catalog 剔;fs_write 被 availability 剔;requested 只留 pg_query
        assert_eq!(eff, vec!["mcp:pg/pg_query".to_string()]);
    }

    #[test]
    fn none_delegation_means_all_not_empty() {
        let c = fixture();
        let candidates = vec!["mcp:pg/pg_query".into()];
        let live = |_: &str| true;
        // delegation=None 必须放开(ALL),不能当空集把所有工具剔掉
        let eff = effective_tools(&c, &candidates, true, None, None, &live);
        assert_eq!(eff, vec!["mcp:pg/pg_query".to_string()]);
    }

    #[test]
    fn delegation_envelope_narrows() {
        let c = fixture();
        let candidates = vec!["mcp:pg/pg_query".into(), "native/search_tools".into()];
        let live = |_: &str| true;
        let grant = vec!["native/search_tools".to_string()]; // 委派只授 search_tools
        let eff = effective_tools(&c, &candidates, true, Some(&grant), None, &live);
        assert_eq!(eff, vec!["native/search_tools".to_string()]);
    }

    #[test]
    fn bypass_ceiling_is_low_excludes_high_risk() {
        let c = fixture();
        let candidates = vec!["mcp:pg/pg_query".into(), "native/fs_write".into()];
        let live = |_: &str| true;
        // via_skill=false(旁路)→ ceiling=L1 → 高危 fs_write(L3)被剔,无 Skill 背书碰不到
        let eff = effective_tools(&c, &candidates, false, None, None, &live);
        assert_eq!(eff, vec!["mcp:pg/pg_query".to_string()]);
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime catalog::`
Expected: 编译失败(`CapabilityCatalog`/`effective_tools` 未定义)。

- [ ] **Step 3: 写最小实现**(`catalog.rs` 顶部)

```rust
//! 本地 CapabilityCatalog(内核所有)+ effective_tools 六项交集。
//! 能力/风险/授权永不来自 adapter/Skill;描述层只能请求,这里裁决(spec C.4/C.6)。

use std::collections::HashMap;
use agent_core::RiskLevel;

struct Entry {
    risk: RiskLevel,
    is_core: bool,
    aliases: Vec<String>, // 逻辑/裸名 → 本条全名
}

/// 按命名空间全名(`mcp:pg/pg_query`)登记每个工具的风险/core/别名。
#[derive(Default)]
pub struct CapabilityCatalog {
    by_name: HashMap<String, Entry>,
}

impl CapabilityCatalog {
    pub fn new() -> Self { Self::default() }

    pub fn insert(&mut self, full_name: &str, risk: RiskLevel, is_core: bool, aliases: &[&str]) {
        self.by_name.insert(
            full_name.to_string(),
            Entry { risk, is_core, aliases: aliases.iter().map(|s| s.to_string()).collect() },
        );
    }

    /// 已知(catalog 有记录)= 允许进交集;未知 → fail-closed 剔除(spec C.6)。
    pub fn is_allowed(&self, full_name: &str) -> bool { self.by_name.contains_key(full_name) }

    pub fn risk_of(&self, full_name: &str) -> Option<RiskLevel> {
        self.by_name.get(full_name).map(|e| e.risk)
    }

    pub fn is_core(&self, full_name: &str) -> bool {
        self.by_name.get(full_name).map(|e| e.is_core).unwrap_or(false)
    }

    /// 逻辑名 → 命名空间全名。返回 (解析到的全名, 丢弃的逻辑名)。丢弃项由调用方进 trace(D.4)。
    pub fn resolve(&self, logical: &[String]) -> (Vec<String>, Vec<String>) {
        let mut resolved = Vec::new();
        let mut dropped = Vec::new();
        for name in logical {
            match self.by_name.iter().find(|(full, e)| {
                full.as_str() == name || e.aliases.iter().any(|a| a == name)
            }) {
                Some((full, _)) => resolved.push(full.clone()),
                None => dropped.push(name.clone()),
            }
        }
        (resolved, dropped)
    }
}

/// 旁路 ceiling=L1(只放低危),Skill 背书 ceiling=L3(可含高危)。常量,与 axes 无关(spec C.4)。
fn ceiling(via_skill: bool) -> RiskLevel { if via_skill { RiskLevel::L3 } else { RiskLevel::L1 } }

/// 实际授权 = 六项交集(spec C.4)。delegation=None → ALL(不是空集!)。
/// `is_live`:可用性,call 前剔 stale。`requested`(已 resolve 的全名)仅经 Skill 时传入。
pub fn effective_tools(
    catalog: &CapabilityCatalog,
    candidates: &[String],
    via_skill: bool,
    delegation: Option<&[String]>,
    requested: Option<&[String]>,
    is_live: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let cap = ceiling(via_skill);
    candidates
        .iter()
        .filter(|t| catalog.is_allowed(t))                                   // catalog_allowed(未知剔)
        .filter(|t| delegation.map_or(true, |g| g.iter().any(|x| x == *t)))  // None → ALL
        .filter(|t| catalog.risk_of(t).map_or(false, |r| r <= cap))          // ceiling
        .filter(|t| is_live(t))                                              // availability
        .filter(|t| requested.map_or(true, |r| r.iter().any(|x| x == *t)))   // 经 Skill 时再 ∩ requested
        .cloned()
        .collect()
}
```

> `RiskLevel` 需支持 `<=`。若 `agent_core::RiskLevel` 未 derive `PartialOrd`/`Ord`,本 Task 顺带在 `agent-core` 给它加 `#[derive(PartialOrd, Ord)]`(L0<L1<L2<L3),并提交在同一 commit。

- [ ] **Step 4: 接线 lib.rs**

加 `pub mod catalog;` + `pub use catalog::{CapabilityCatalog, effective_tools};`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime catalog::`
Expected: 6 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/catalog.rs crates/agent-runtime/src/lib.rs crates/agent-core/src/lib.rs
git commit -m "feat(sp1): CapabilityCatalog + effective_tools six-term intersection (auditable core)"
```

---

## Task 4: ToolAdapter trait + DiscoveredTool + 注册器

**Spec:** C.5 / A.2。

**Files:**
- Create: `crates/agent-runtime/src/tool_adapter.rs`
- Modify: `crates/agent-runtime/src/lib.rs`

- [ ] **Step 1: 写失败测试**(`tool_adapter.rs` 末尾)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeAdapter;
    impl ToolAdapter for FakeAdapter {
        fn id(&self) -> &str { "mcp:pg" }
        fn discover(&self) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<DiscoveredTool>, String>> + Send + '_>> {
            Box::pin(async {
                Ok(vec![DiscoveredTool {
                    function_name: "mcp:pg/pg_query".into(),
                    description: "run a read-only SQL query".into(),
                    parameters_schema: json!({"type": "object"}),
                }])
            })
        }
    }

    #[tokio::test]
    async fn registrar_collects_namespaced_tools() {
        let adapters: Vec<Box<dyn ToolAdapter>> = vec![Box::new(FakeAdapter)];
        let discovered = discover_all(&adapters).await;
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].function_name, "mcp:pg/pg_query");
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime tool_adapter::`
Expected: 编译失败。

- [ ] **Step 3: 写最小实现**(`tool_adapter.rs` 顶部)

```rust
//! 工具来源的标准化抽象:adapter 只负责【发现 + 执行】,绝不声明能力(spec C.5)。
//! 执行仍走现有 ToolExecutor/CompositeExecutor seam;本 trait 只新增"发现"。

use std::future::Future;
use std::pin::Pin;
use serde_json::Value;

/// 一个被发现的工具:命名空间全名 + 描述 + 参数 schema。【无 capability 字段】。
#[derive(Clone, Debug)]
pub struct DiscoveredTool {
    pub function_name: String, // "mcp:<id>/<tool>" / "native/<tool>"
    pub description: String,
    pub parameters_schema: Value,
}

/// 工具来源。`discover()` 返回全量快照(用于索引对账 diff,spec D.3)。
pub trait ToolAdapter: Send + Sync {
    fn id(&self) -> &str;
    fn discover(&self)
        -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredTool>, String>> + Send + '_>>;
}

/// 收集所有 adapter 的全量快照。单个 adapter 失败不连累其它(失败闭合)。
pub async fn discover_all(adapters: &[Box<dyn ToolAdapter>]) -> Vec<DiscoveredTool> {
    let mut out = Vec::new();
    for a in adapters {
        match a.discover().await {
            Ok(mut tools) => out.append(&mut tools),
            Err(e) => eprintln!("adapter {} discover failed: {e}", a.id()),
        }
    }
    out
}
```

- [ ] **Step 4: 接线 lib.rs**

加 `pub mod tool_adapter;` + `pub use tool_adapter::{DiscoveredTool, ToolAdapter, discover_all};`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime tool_adapter::`
Expected: 1 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/tool_adapter.rs crates/agent-runtime/src/lib.rs
git commit -m "feat(sp1): ToolAdapter trait + DiscoveredTool + discover_all registrar"
```

---

## Task 5: McpToolAdapter(包 StdioMcpTransport)

**Spec:** D.8。命名空间 `mcp:<id>/<tool>`。

**Files:**
- Create: `crates/agent-runtime/src/adapters/mod.rs`(`pub mod mcp_adapter; pub mod native_adapter;`)
- Create: `crates/agent-runtime/src/adapters/mcp_adapter.rs`
- Modify: `crates/agent-runtime/src/lib.rs`(加 `pub mod adapters;`)

> 先确认 `McpToolSpec` 字段:`grep -n "pub struct McpToolSpec" -A6 crates/agent-runtime/src/mcp.rs`。下方按 `{ name, description, input_schema }` 写;若字段名不同,按实际改。

- [ ] **Step 1: 写失败测试**(`mcp_adapter.rs` 末尾)

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespaces_tool_names_under_server_id() {
        // 纯命名逻辑可单测,不需真 transport
        assert_eq!(namespaced("mcp:pg", "pg_query"), "mcp:pg/pg_query");
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime mcp_adapter::`
Expected: 编译失败。

- [ ] **Step 3: 写最小实现**(`mcp_adapter.rs`)

```rust
//! McpToolAdapter:把一个已连的 MCP server 暴露成 ToolAdapter(spec D.8)。
//! 执行仍由现有 McpExecutor 处理;本 adapter 只做"发现"。

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use crate::mcp::{McpTransport, StdioMcpTransport};
use crate::tool_adapter::{DiscoveredTool, ToolAdapter};

pub(crate) fn namespaced(server_id: &str, tool: &str) -> String {
    format!("{server_id}/{tool}")
}

pub struct McpToolAdapter {
    server_id: String,
    transport: Arc<StdioMcpTransport>,
}

impl McpToolAdapter {
    pub fn new(server_id: impl Into<String>, transport: Arc<StdioMcpTransport>) -> Self {
        Self { server_id: server_id.into(), transport }
    }
}

impl ToolAdapter for McpToolAdapter {
    fn id(&self) -> &str { &self.server_id }

    fn discover(&self)
        -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredTool>, String>> + Send + '_>> {
        Box::pin(async move {
            let tools = self.transport.list_tools().await.map_err(|e| e.to_string())?;
            Ok(tools
                .into_iter()
                .map(|t| DiscoveredTool {
                    function_name: namespaced(&self.server_id, &t.name),
                    description: t.description,
                    parameters_schema: t.input_schema,
                })
                .collect())
        })
    }
}
```

- [ ] **Step 4: 接线**

`adapters/mod.rs` 建好;`lib.rs` 加 `pub mod adapters;` + `pub use adapters::mcp_adapter::McpToolAdapter;`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime mcp_adapter::`
Expected: 1 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/adapters/ crates/agent-runtime/src/lib.rs
git commit -m "feat(sp1): McpToolAdapter — discover MCP server tools, namespaced mcp:<id>/<tool>"
```

---

## Task 6: NativeToolAdapter(包内存 executor 的工具规格)

**Spec:** D.8。命名空间 `native/<tool>`。把现在散在 `agent-ui` `build_chat_registry` 里手写的 ToolSpec 集中成 adapter 的发现源。

**Files:**
- Create: `crates/agent-runtime/src/adapters/native_adapter.rs`
- Modify: `crates/agent-runtime/src/adapters/mod.rs` / `lib.rs`

- [ ] **Step 1: 写失败测试**(`native_adapter.rs` 末尾)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn discovers_registered_native_tools_namespaced() {
        let a = NativeToolAdapter::new(vec![DiscoveredTool {
            function_name: "native/fs_read".into(),
            description: "read a file in the workspace".into(),
            parameters_schema: json!({"type": "object"}),
        }]);
        let tools = a.discover().await.unwrap();
        assert_eq!(tools[0].function_name, "native/fs_read");
        assert_eq!(a.id(), "native");
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime native_adapter::`
Expected: 编译失败。

- [ ] **Step 3: 写最小实现**(`native_adapter.rs`)

```rust
//! NativeToolAdapter:把进程内工具(fs/shell/search 等)的发现集中到一处(spec D.8)。
//! 它只持有这些工具的 DiscoveredTool;执行仍走各自现有的 ToolExecutor。

use std::future::Future;
use std::pin::Pin;

use crate::tool_adapter::{DiscoveredTool, ToolAdapter};

pub struct NativeToolAdapter {
    tools: Vec<DiscoveredTool>, // 由调用方按 "native/<tool>" 构造(命名空间已含在内)
}

impl NativeToolAdapter {
    pub fn new(tools: Vec<DiscoveredTool>) -> Self { Self { tools } }
}

impl ToolAdapter for NativeToolAdapter {
    fn id(&self) -> &str { "native" }

    fn discover(&self)
        -> Pin<Box<dyn Future<Output = Result<Vec<DiscoveredTool>, String>> + Send + '_>> {
        let tools = self.tools.clone();
        Box::pin(async move { Ok(tools) })
    }
}
```

- [ ] **Step 4: 接线**

`adapters/mod.rs` 加 `pub mod native_adapter;`;`lib.rs` re-export `pub use adapters::native_adapter::NativeToolAdapter;`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime native_adapter::`
Expected: 1 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/adapters/ crates/agent-runtime/src/lib.rs
git commit -m "feat(sp1): NativeToolAdapter — central discovery source for in-process tools"
```

---

## Task 7: SkillManifest 扩展(requested_tools / capability_axes / retrieval_doc)

**Spec:** C.3。`requested_tools` 语义锁死 = 请求子集,永不授权。

**Files:**
- Modify: `crates/agent-runtime/src/skill.rs`

> 先看现有结构:`grep -n "pub struct SkillManifest" -A12 crates/agent-runtime/src/skill.rs`,在其后追加字段并保持现有字段不动。

- [ ] **Step 1: 写失败测试**(`skill.rs` 测试模块内追加)

```rust
    #[test]
    fn parses_requested_tools_as_logical_names() {
        let json = r#"{
            "id": "post-market-review", "checksum": "deadbeef", "description": "盘后复盘",
            "requested_tools": ["pg_query", "baostock_kline"],
            "capability_axes": ["Read"],
            "retrieval_doc": "A股盘后复盘:行业板块/资金流向/技术面"
        }"#;
        let m: SkillManifest = serde_json::from_str(json).unwrap();
        // 逻辑名,非命名空间全名(解析在 catalog 运行时做)
        assert_eq!(m.requested_tools, vec!["pg_query", "baostock_kline"]);
        assert_eq!(m.capability_axes, vec![crate::intent::CapabilityAxis::Read]);
    }
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime skill::`
Expected: 编译失败(字段缺失)。

- [ ] **Step 3: 写最小实现** —— 给 `SkillManifest` 加字段

在 `SkillManifest` struct 现有字段后追加(用 `#[serde(default)]` 兼容老 manifest):
```rust
    /// requested subset, upper bound on intent, NOT a grant. 作者写的【逻辑/裸名】。
    /// 实际可达由 catalog.resolve + effective_tools 交集决定(spec C.3/C.4)。只能收窄。
    #[serde(default)]
    pub requested_tools: Vec<String>,
    /// 仅用于检索与 loaded_axes 累加;不参与 ceiling(spec C.3)。
    #[serde(default)]
    pub capability_axes: Vec<crate::intent::CapabilityAxis>,
    /// 注册时被 embedding 的检索文本。
    #[serde(default)]
    pub retrieval_doc: String,
```

- [ ] **Step 4: 跑测试确认通过**

Run: `cargo test -p agent-runtime skill::`
Expected: 全绿(含原有 skill 测试)。

- [ ] **Step 5: 提交**

```bash
git add crates/agent-runtime/src/skill.rs
git commit -m "feat(sp1): SkillManifest += requested_tools (logical, request-only) / axes / retrieval_doc"
```

---

## Task 8: Embedder(本地 embedding 客户端,失败闭合)

**Spec:** D.5 / D.7(embedding down → 失败闭合)。

**Files:**
- Create: `crates/agent-runtime/src/embedding.rs`
- Modify: `crates/agent-runtime/src/lib.rs`、`crates/agent-runtime/Cargo.toml`(确保 `reqwest` 已在 deps;若无则加 `reqwest = { version = "0.12", features = ["json"] }`)

- [ ] **Step 1: 写失败测试**(`embedding.rs` 末尾)—— 用 ScriptedEmbedder 测契约

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn scripted_embedder_returns_vector() {
        let e = ScriptedEmbedder::new(vec![vec![1.0, 0.0, 0.0]]);
        assert_eq!(e.embed("anything").await.unwrap(), vec![1.0, 0.0, 0.0]);
    }

    #[tokio::test]
    async fn embedder_error_is_propagated_for_fail_closed() {
        // 失败必须以 Err 上报,供检索层降级(不 panic、不静默成全 0)
        let e = ScriptedEmbedder::failing();
        assert!(e.embed("x").await.is_err());
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime embedding::`
Expected: 编译失败。

- [ ] **Step 3: 写最小实现**(`embedding.rs`)

```rust
//! 本地 embedding 客户端(spec D.5)。失败一律以 Err 上报,由检索层降级(D.7),
//! 绝不 panic、不静默返回零向量(那会污染检索)。

use std::future::Future;
use std::pin::Pin;

pub type Embedding = Vec<f32>;

pub trait Embedder: Send + Sync {
    fn embed<'a>(&'a self, text: &'a str)
        -> Pin<Box<dyn Future<Output = Result<Embedding, String>> + Send + 'a>>;
}

/// 对接 llama-server `--embedding` 的 HTTP 客户端。
pub struct LlamaEmbedder {
    endpoint: String, // 如 "http://127.0.0.1:8081/embedding"
    client: reqwest::Client,
}

impl LlamaEmbedder {
    pub fn new(endpoint: impl Into<String>) -> Self {
        Self { endpoint: endpoint.into(), client: reqwest::Client::new() }
    }
}

impl Embedder for LlamaEmbedder {
    fn embed<'a>(&'a self, text: &'a str)
        -> Pin<Box<dyn Future<Output = Result<Embedding, String>> + Send + 'a>> {
        Box::pin(async move {
            let resp = self
                .client
                .post(&self.endpoint)
                .json(&serde_json::json!({ "content": text }))
                .send()
                .await
                .map_err(|e| format!("embedding request failed: {e}"))?;
            let body: serde_json::Value =
                resp.json().await.map_err(|e| format!("embedding decode failed: {e}"))?;
            // llama.cpp 返回 {"embedding": [..]} 或 [{"embedding":[..]}];两种都兜
            let arr = body
                .get("embedding")
                .or_else(|| body.get(0).and_then(|x| x.get("embedding")))
                .and_then(|v| v.as_array())
                .ok_or("embedding field missing")?;
            Ok(arr.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect())
        })
    }
}

/// 测试用:按序返回预设向量,或恒失败。
pub struct ScriptedEmbedder {
    vectors: std::sync::Mutex<std::collections::VecDeque<Embedding>>,
    fail: bool,
}
impl ScriptedEmbedder {
    pub fn new(vectors: Vec<Embedding>) -> Self {
        Self { vectors: std::sync::Mutex::new(vectors.into()), fail: false }
    }
    pub fn failing() -> Self {
        Self { vectors: std::sync::Mutex::new(Default::default()), fail: true }
    }
}
impl Embedder for ScriptedEmbedder {
    fn embed<'a>(&'a self, _text: &'a str)
        -> Pin<Box<dyn Future<Output = Result<Embedding, String>> + Send + 'a>> {
        let fail = self.fail;
        let next = self.vectors.lock().unwrap().pop_front();
        Box::pin(async move {
            if fail { return Err("embedding server unavailable".into()); }
            next.ok_or_else(|| "no scripted embedding left".into())
        })
    }
}
```

- [ ] **Step 4: 接线 lib.rs**

加 `pub mod embedding;` + `pub use embedding::{Embedder, Embedding, LlamaEmbedder, ScriptedEmbedder};`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime embedding::`
Expected: 2 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/embedding.rs crates/agent-runtime/src/lib.rs crates/agent-runtime/Cargo.toml
git commit -m "feat(sp1): Embedder trait + LlamaEmbedder (HTTP) + ScriptedEmbedder (fail-closed)"
```

---

## Task 9: ToolIndex + Retriever(sqlite + cosine + 对账 diff)

**Spec:** C.7 / C.8 / D.3(对账)。

**Files:**
- Create: `crates/agent-runtime/src/tool_index.rs`
- Modify: `crates/agent-runtime/src/lib.rs`、`Cargo.toml`(加 `rusqlite = { version = "0.31", features = ["bundled"] }`)

- [ ] **Step 1: 写失败测试**(`tool_index.rs` 末尾)—— 对账 diff + cosine + within 过滤

```rust
#[cfg(test)]
mod tests {
    use super::*;

    fn vec3(a: f32, b: f32, c: f32) -> Vec<f32> { vec![a, b, c] }

    #[test]
    fn reconcile_inserts_new_and_deletes_vanished() {
        let mut idx = ToolIndex::open_in_memory().unwrap();
        idx.upsert_tool("mcp:pg/pg_query", "sql", &vec3(1.0, 0.0, 0.0)).unwrap();
        idx.upsert_tool("mcp:pg/old_tool", "old", &vec3(0.0, 1.0, 0.0)).unwrap();
        // 对账:快照里 old_tool 消失 → 应被删
        idx.reconcile_tools(&["mcp:pg/pg_query".to_string()]).unwrap();
        assert!(idx.contains("mcp:pg/pg_query").unwrap());
        assert!(!idx.contains("mcp:pg/old_tool").unwrap()); // stale 已删,不会再被召回
    }

    #[test]
    fn retrieve_ranks_by_cosine_and_respects_within() {
        let mut idx = ToolIndex::open_in_memory().unwrap();
        idx.upsert_tool("a", "x", &vec3(1.0, 0.0, 0.0)).unwrap();
        idx.upsert_tool("b", "y", &vec3(0.0, 1.0, 0.0)).unwrap();
        let q = vec3(0.9, 0.1, 0.0);
        let r = Retriever::new(&idx);
        // 无 within:a 排第一
        assert_eq!(r.retrieve_tools(&q, None, 1).unwrap(), vec!["a".to_string()]);
        // within 限定只在 {b} 里检索:即便 a 更近也只返回 b
        assert_eq!(r.retrieve_tools(&q, Some(&["b".into()]), 1).unwrap(), vec!["b".to_string()]);
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime tool_index::`
Expected: 编译失败。

- [ ] **Step 3: 写最小实现**(`tool_index.rs`)

```rust
//! 工具/技能向量索引(sqlite)+ 检索器(cosine)。对账保证索引不留 stale(spec D.3),
//! within 过滤让"Skill 声明的工具子集内再检索"(spec C.8)。

use rusqlite::Connection;

pub struct ToolIndex { conn: Connection }

fn to_blob(v: &[f32]) -> Vec<u8> { v.iter().flat_map(|f| f.to_le_bytes()).collect() }
fn from_blob(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}
fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na * nb) }
}

impl ToolIndex {
    pub fn open_in_memory() -> rusqlite::Result<Self> { Self::from_conn(Connection::open_in_memory()?) }
    pub fn open(path: &std::path::Path) -> rusqlite::Result<Self> { Self::from_conn(Connection::open(path)?) }

    fn from_conn(conn: Connection) -> rusqlite::Result<Self> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS tool_index(function_name TEXT PRIMARY KEY, description TEXT, embedding BLOB);",
        )?;
        Ok(Self { conn })
    }

    pub fn upsert_tool(&mut self, name: &str, desc: &str, emb: &[f32]) -> rusqlite::Result<()> {
        self.conn.execute(
            "INSERT INTO tool_index(function_name, description, embedding) VALUES (?1, ?2, ?3)
             ON CONFLICT(function_name) DO UPDATE SET description=?2, embedding=?3",
            rusqlite::params![name, desc, to_blob(emb)],
        )?;
        Ok(())
    }

    pub fn contains(&self, name: &str) -> rusqlite::Result<bool> {
        Ok(self.conn.query_row(
            "SELECT 1 FROM tool_index WHERE function_name=?1", [name], |_| Ok(())).is_ok())
    }

    /// 对账:删除不在 snapshot 里的工具(spec D.3)。snapshot = adapter.discover() 的全量全名集。
    pub fn reconcile_tools(&mut self, snapshot: &[String]) -> rusqlite::Result<()> {
        let existing: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT function_name FROM tool_index")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(Result::ok).collect()
        };
        for name in existing {
            if !snapshot.iter().any(|s| s == &name) {
                self.conn.execute("DELETE FROM tool_index WHERE function_name=?1", [&name])?;
            }
        }
        Ok(())
    }

    fn all(&self) -> rusqlite::Result<Vec<(String, Vec<f32>)>> {
        let mut stmt = self.conn.prepare("SELECT function_name, embedding FROM tool_index")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, from_blob(&r.get::<_, Vec<u8>>(1)?)))
        })?;
        Ok(rows.filter_map(Result::ok).collect())
    }
}

/// 检索器:对 ToolIndex 的 cosine 暴力检索。search_tools 元工具也调它(同一过滤,spec C.8)。
pub struct Retriever<'a> { index: &'a ToolIndex }

impl<'a> Retriever<'a> {
    pub fn new(index: &'a ToolIndex) -> Self { Self { index } }

    /// 召回 top-k。`within=Some(set)` 时只在该集合内检索(Skill 声明子集)。
    pub fn retrieve_tools(&self, query: &[f32], within: Option<&[String]>, k: usize)
        -> rusqlite::Result<Vec<String>> {
        let mut scored: Vec<(String, f32)> = self
            .index
            .all()?
            .into_iter()
            .filter(|(name, _)| within.map_or(true, |w| w.iter().any(|x| x == name)))
            .map(|(name, emb)| (name, cosine(query, &emb)))
            .collect();
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        Ok(scored.into_iter().take(k).map(|(name, _)| name).collect())
    }
}
```

> Skill 索引(`skill_index`)结构同理(`skill_id/description/embedding` + `requested_tools` 存逻辑名,**不存 resolve 结果**,spec C.7)。`retrieve_skills` 与 `retrieve_tools` 同形,本 Task 先落 tool 一侧;skill 一侧在接线 Task 10 时按需补一个 `upsert_skill`/`retrieve_skills`(同样的 cosine,within=None)。

- [ ] **Step 4: 接线 lib.rs**

加 `pub mod tool_index;` + `pub use tool_index::{Retriever, ToolIndex};`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime tool_index::`
Expected: 2 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/tool_index.rs crates/agent-runtime/src/lib.rs crates/agent-runtime/Cargo.toml
git commit -m "feat(sp1): ToolIndex(sqlite)+Retriever(cosine)+reconcile diff (no stale recall)"
```

---

## Task 10: KernelController — 确定性控制循环(两段闸门 / transient·permanent / 终止进 trace)

**Spec:** B.2 / B.3 / D.1 / F.6。这是 #2(stale 不烧 retry)、#3(终止原因进 trace)的落地处。控制转移是**纯函数**,可脱离真模型单测。

**Files:**
- Create: `crates/agent-runtime/src/kernel.rs`
- Modify: `crates/agent-runtime/src/lib.rs`

- [ ] **Step 1: 写失败测试**(`kernel.rs` 末尾)—— 闸门 + 错误分类 + 终止进 trace

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{BudgetLedger, TaskControl, Termination};
    use crate::intent::CapabilityAxis::*;

    fn ctl() -> TaskControl {
        TaskControl::new(BudgetLedger { step_budget: 5, retrieval_budget: 2, retry_budget: 1 })
    }

    #[test]
    fn gate_empty_required_is_trivial() {
        let k = KernelController::new(ctl());
        assert_eq!(k.retrieve_gate(&[]), RetrieveGate::Trivial);
    }

    #[test]
    fn gate_missing_axis_triggers_retrieval() {
        let mut k = KernelController::new(ctl()); // loaded_axes 初始空
        assert_eq!(k.retrieve_gate(&[Read]), RetrieveGate::Retrieve);
        k.mark_loaded(&[Read]); // 加载后
        assert_eq!(k.retrieve_gate(&[Read]), RetrieveGate::PlanWithLoaded);
    }

    #[test]
    fn permanent_error_reconciles_not_retries() {
        let mut k = KernelController::new(ctl());
        // permanent(工具下线)→ 对账+重检索,【不】扣 retry_budget(修复 #2)
        let t = k.on_tool_result(StepResult::Error(ToolError::Permanent)).unwrap();
        assert_eq!(t, ResultTransition::ReconcileAndReretrieve);
        assert_eq!(k.control().ledger.retry_budget, 1); // 没被烧
    }

    #[test]
    fn transient_error_retries_until_budget_then_terminates() {
        let mut k = KernelController::new(ctl()); // retry_budget=1
        assert_eq!(k.on_tool_result(StepResult::Error(ToolError::Transient)).unwrap(),
                   ResultTransition::Retry);                       // 1 -> 0
        // 再来一次瞬时错:retry 归零 → 终止节点,原因 BudgetExhausted("retry")
        let term = k.on_tool_result(StepResult::Error(ToolError::Transient)).unwrap_err();
        assert_eq!(term, Termination::BudgetExhausted("retry"));
        // 终止原因必须进 trace(修复 #3 / F.6)
        assert!(k.trace().iter().any(|n| n == "terminate: BudgetExhausted(retry)"));
    }

    #[test]
    fn completion_is_kernel_recorded_not_model_self_report() {
        let mut k = KernelController::new(ctl());
        let term = k.on_tool_result(StepResult::EvidenceSatisfied).unwrap_err();
        assert_eq!(term, Termination::Completed);
        assert!(k.trace().iter().any(|n| n == "terminate: Completed"));
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime kernel::`
Expected: 编译失败。

- [ ] **Step 3: 写最小实现**(`kernel.rs`)

```rust
//! Kernel 确定性控制循环(spec B)。模型只产出内容;一切"是否/够没够/终止"在此用计数器
//! 和集合运算决定。错误分 transient(重试)/ permanent(对账+重检索,不烧 retry,修复 #2)。
//! 终止原因 append trace(修复 #3 / F.6),E 测试据此断言 kernel 终止 vs 模型自述。

use crate::control::{TaskControl, Termination};
use crate::intent::CapabilityAxis;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RetrieveGate { Trivial, Retrieve, PlanWithLoaded }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolError { Transient, Permanent }

/// 工具调用结果(由执行层归类后交给控制器)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepResult {
    EvidenceSatisfied,          // CompletionEvidence 满足(派生自 audit,非模型自述)
    ValidButInsufficient,       // 有效但 required ⊄ loaded(需重检索)
    Error(ToolError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultTransition { Retry, ReconcileAndReretrieve, Reretrieve, Continue }

pub struct KernelController {
    control: TaskControl,
    trace: Vec<String>, // 控制历史(ledger 扣减 / resolve 丢弃 / 终止原因)。SP2 接审计链时换成结构化节点。
}

impl KernelController {
    pub fn new(control: TaskControl) -> Self { Self { control, trace: Vec::new() } }
    pub fn control(&self) -> &TaskControl { &self.control }
    pub fn trace(&self) -> &[String] { &self.trace }

    pub fn mark_loaded(&mut self, axes: &[CapabilityAxis]) {
        for a in axes { self.control.loaded_axes.insert(*a); }
    }

    /// 两段闸门(spec D.1):空=trivial;缺轴且有预算=检索;否则用已加载规划。
    pub fn retrieve_gate(&self, required: &[CapabilityAxis]) -> RetrieveGate {
        if required.is_empty() { return RetrieveGate::Trivial; }
        let missing = required.iter().any(|a| !self.control.loaded_axes.contains(a));
        if missing && self.control.ledger.retrieval_budget > 0 {
            RetrieveGate::Retrieve
        } else {
            RetrieveGate::PlanWithLoaded
        }
    }

    fn terminate(&mut self, reason: Termination) -> Termination {
        let label = match reason {
            Termination::Completed => "terminate: Completed".to_string(),
            Termination::StepExhausted => "terminate: StepExhausted".to_string(),
            Termination::BudgetExhausted(w) => format!("terminate: BudgetExhausted({w})"),
        };
        self.trace.push(label); // 修复 #3:终止原因必须可见
        reason
    }

    /// 工具结果 → 确定性转移。Ok(转移) 继续;Err(终止) 收束。
    pub fn on_tool_result(&mut self, result: StepResult) -> Result<ResultTransition, Termination> {
        match result {
            StepResult::EvidenceSatisfied => Err(self.terminate(Termination::Completed)),
            StepResult::ValidButInsufficient => match self.control.ledger.spend_retrieval() {
                Ok(()) => Ok(ResultTransition::Reretrieve),
                Err(t) => Err(self.terminate(t)),
            },
            // permanent(工具不存在/下线):不重试、不烧 retry → 对账 + 重检索(修复 #2)
            StepResult::Error(ToolError::Permanent) => Ok(ResultTransition::ReconcileAndReretrieve),
            // transient(超时/5xx):重试,烧 retry_budget;归零则终止
            StepResult::Error(ToolError::Transient) => match self.control.ledger.spend_retry() {
                Ok(()) => Ok(ResultTransition::Retry),
                Err(t) => Err(self.terminate(t)),
            },
        }
    }
}
```

- [ ] **Step 4: 接线 lib.rs**

加 `pub mod kernel;` + `pub use kernel::{KernelController, RetrieveGate, ResultTransition, StepResult, ToolError};`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime kernel::`
Expected: 5 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/kernel.rs crates/agent-runtime/src/lib.rs
git commit -m "feat(sp1): KernelController — gates + transient/permanent + termination-to-trace"
```

---

## Task 11: search_tools 元工具(检索器的 entry point,同一条过滤)

**Spec:** A.2 / C.8。`search_tools` 不是独立路径:调 `Retriever::retrieve_tools` + 同一 `effective_tools` 过滤,且自身标 `is_core`(降级时仍可用)。

**Files:**
- Create: `crates/agent-runtime/src/search_tools.rs`
- Modify: `crates/agent-runtime/src/lib.rs`

- [ ] **Step 1: 写失败测试**(`search_tools.rs` 末尾)

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_index::ToolIndex;
    use crate::catalog::CapabilityCatalog;
    use crate::embedding::ScriptedEmbedder;
    use agent_core::RiskLevel;

    #[tokio::test]
    async fn search_returns_filtered_candidates() {
        let mut idx = ToolIndex::open_in_memory().unwrap();
        idx.upsert_tool("mcp:pg/pg_query", "sql", &[1.0, 0.0]).unwrap();
        idx.upsert_tool("native/fs_write", "write", &[1.0, 0.0]).unwrap();
        let mut cat = CapabilityCatalog::new();
        cat.insert("mcp:pg/pg_query", RiskLevel::L1, false, &[]);
        cat.insert("native/fs_write", RiskLevel::L3, false, &[]);
        let emb = ScriptedEmbedder::new(vec![vec![1.0, 0.0]]); // query 向量
        // 旁路(via_skill=false)→ 高危 fs_write 被同一条过滤剔除
        let hits = search_tools(&emb, &idx, &cat, "需要查询数据", /*via_skill*/ false,
                                None, None, &|_| true, 5).await.unwrap();
        assert_eq!(hits, vec!["mcp:pg/pg_query".to_string()]);
    }
}
```

- [ ] **Step 2: 跑测试确认失败**

Run: `cargo test -p agent-runtime search_tools::`
Expected: 编译失败。

- [ ] **Step 3: 写最小实现**(`search_tools.rs`)

```rust
//! search_tools:模型中途请求更多工具的入口。复用同一检索器 + 同一条 effective_tools 过滤,
//! 杜绝"首轮严、中途松"的闸门漂移(spec C.8)。

use crate::catalog::{effective_tools, CapabilityCatalog};
use crate::embedding::Embedder;
use crate::tool_index::{Retriever, ToolIndex};

#[allow(clippy::too_many_arguments)]
pub async fn search_tools(
    embedder: &dyn Embedder,
    index: &ToolIndex,
    catalog: &CapabilityCatalog,
    query: &str,
    via_skill: bool,
    delegation: Option<&[String]>,
    requested: Option<&[String]>,
    is_live: &dyn Fn(&str) -> bool,
    k: usize,
) -> Result<Vec<String>, String> {
    let q = embedder.embed(query).await?; // 失败 → Err,调用方降级(D.7)
    let candidates = Retriever::new(index)
        .retrieve_tools(&q, requested, k)
        .map_err(|e| e.to_string())?;
    // 与首轮同一条过滤
    Ok(effective_tools(catalog, &candidates, via_skill, delegation, requested, is_live))
}
```

- [ ] **Step 4: 接线 lib.rs**

加 `pub mod search_tools;` + `pub use search_tools::search_tools;`

- [ ] **Step 5: 跑测试确认通过**

Run: `cargo test -p agent-runtime search_tools::`
Expected: 1 passed。

- [ ] **Step 6: 提交**

```bash
git add crates/agent-runtime/src/search_tools.rs crates/agent-runtime/src/lib.rs
git commit -m "feat(sp1): search_tools — retriever entry point sharing the effective_tools filter"
```

---

## Task 12: 集成接线 + 两条失败闭合集成测试

**Spec:** D.5 / D.6 / D.7 / E。把 adapter→catalog→index→KernelController 串进对话路径,并钉住两条红线测试。

**Files:**
- Modify: `crates/agent-ui/src/main.rs`(`build_chat_tools` 旁新增 `build_tool_index` + 起 embedder + 注册 `search_tools` 为 core)
- Create: `crates/agent-runtime/tests/sp1_fail_closed.rs`(集成测试)

- [ ] **Step 1: 写失败的集成测试**(`crates/agent-runtime/tests/sp1_fail_closed.rs`)

```rust
//! 两条失败闭合红线(spec E):embedding down 不崩、降级;budget 归零是 kernel 终止节点。
use agent_runtime::catalog::{effective_tools, CapabilityCatalog};
use agent_runtime::embedding::{Embedder, ScriptedEmbedder};
use agent_runtime::control::{BudgetLedger, TaskControl, Termination};
use agent_runtime::kernel::{KernelController, StepResult, ToolError};

#[tokio::test]
async fn embedding_down_degrades_to_core_plus_loaded_not_crash() {
    let emb = ScriptedEmbedder::failing();
    let result = emb.embed("query").await; // 失败闭合:返回 Err,绝不 panic
    assert!(result.is_err());
    // 降级目标 = core ∪ loaded。这里用 catalog 的 is_core 模拟"仍可用的 core"
    let mut cat = CapabilityCatalog::new();
    cat.insert("native/search_tools", agent_core::RiskLevel::L0, true, &[]);
    let core: Vec<String> = vec!["native/search_tools".into()];
    let still_usable = effective_tools(&cat, &core, false, None, None, &|_| true);
    assert_eq!(still_usable, vec!["native/search_tools".to_string()]); // 任务不崩,仍有 core 可用
}

#[tokio::test]
async fn budget_zero_yields_kernel_termination_node_not_model_claim() {
    let mut k = KernelController::new(TaskControl::new(
        BudgetLedger { step_budget: 5, retrieval_budget: 0, retry_budget: 0 },
    ));
    // 有效但不足 → 想重检索,但 retrieval_budget=0 → kernel 终止,原因可在 trace 验
    let term = k.on_tool_result(StepResult::ValidButInsufficient).unwrap_err();
    assert_eq!(term, Termination::BudgetExhausted("retrieval"));
    assert!(k.trace().iter().any(|n| n.contains("BudgetExhausted(retrieval)")));
    // 关键:终止是 kernel 记录的节点,不是模型说"我做完了"
}
```

- [ ] **Step 2: 跑测试确认失败/通过**

Run: `cargo test -p agent-runtime --test sp1_fail_closed`
Expected: 两条编译通过即应直接 PASS(它们只依赖 Task 2/3/8/10 已落地的 API);若 API 名对不上则修正接线。

- [ ] **Step 3: 接线对话路径**(`agent-ui/src/main.rs`)

在 app 启动处新增(伪代码骨架,按现有 `connect_mcp_servers`/`build_chat_tools` 风格落):
```rust
// 1) 起常驻 embedder(D.5):另一个 llama-server --embedding,失败则 LlamaEmbedder 调用返回 Err → 降级
let embedder = LlamaEmbedder::new(state.embedding_endpoint.clone());
// 2) 收集 adapters:McpToolAdapter(每个已连 server) + NativeToolAdapter(现 build_chat_registry 的工具)
let adapters: Vec<Box<dyn ToolAdapter>> = /* mcp + native */;
let discovered = discover_all(&adapters).await;
// 3) 建 catalog(本地赋 risk/core;search_tools 标 is_core)+ 对账索引
let catalog = build_catalog(&discovered); // native 低危、mcp 按 servers.json read_only/read_only_tools
let mut index = ToolIndex::open(&tool_index_path())?;
for t in &discovered { if let Ok(v) = embedder.embed(&t.description).await {
    index.upsert_tool(&t.function_name, &t.description, &v).ok(); } }
index.reconcile_tools(&discovered.iter().map(|t| t.function_name.clone()).collect::<Vec<_>>())?;
// 4) search_tools 注册为 core 元工具;对话循环用 KernelController 驱动两段闸门 + 转移表
```

- [ ] **Step 4: 编译 + 全量测试**

Run: `cargo build -p agent-ui --release` 然后 `cargo test -p agent-runtime`
Expected: 编译通过;全部测试绿。

- [ ] **Step 5: 提交**

```bash
git add crates/agent-ui/src/main.rs crates/agent-runtime/tests/sp1_fail_closed.rs
git commit -m "feat(sp1): wire adapters->catalog->index->kernel into chat; fail-closed integration tests"
```

---

## 自审(对照 spec)

**Spec 覆盖:** A 组件→Task 4/5/6;B 控制模型→Task 2/10;C.1/C.2→Task 1;C.3→Task 7;C.4 六项交集→Task 3;C.5→Task 4;C.6 含 resolve→Task 3;C.7/C.8 索引+检索→Task 9;D.1 闸门/via_skill→Task 10;D.3 对账→Task 9;D.4 resolve 丢弃→Task 3(返回 dropped,Task 10/12 接线时 push trace);D.5 embedder→Task 8;D.6 core→Task 3(`is_core`)/Task 11/12;D.7 失败闭合→Task 8/12;E 测试→各 Task 单测 + Task 12 两条集成;F 不变量→分散落各 Task 测试。

**已知收尾(执行时补,非占位):** ① D.4 的"resolve 丢弃 push trace"——`catalog.resolve` 已返回 `dropped`(Task 3),在 Task 10/12 接线选 Skill 处把 dropped 逐条 `trace.push`;② `retrieve_skills`/`skill_index`——Task 9 已说明同形,接线 Task 12 按需补 `upsert_skill`;③ `RiskLevel` 若缺 `Ord` 在 Task 3 顺带加。

**类型一致性:** `effective_tools` 签名(Task 3)↔ `search_tools` 调用(Task 11)↔ 集成测试(Task 12)一致;`Termination`(Task 2)↔ `KernelController`(Task 10)↔ 集成测试(Task 12)一致;`DiscoveredTool`(Task 4)↔ Mcp/Native adapter(Task 5/6)一致。
