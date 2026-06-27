//! Shared leaf crate holding the canonical contract types used across the agent
//! subsystems. Lives at the bottom of the dependency graph so that both
//! `agent-runtime`/`agent-core` (SP1) and `interpreter-protocol` (SP-A) can
//! depend on it without creating a cycle (see plan: "Crate/dependency structure").

use serde::{Deserialize, Serialize};

/// 暴露给模型声明意图的粗能力轴。受控枚举:序列化名固定,模型不能自造标签。
///
/// Canonical home for `CapabilityAxis`; `agent-runtime::intent` re-exports this so
/// existing SP1 code keeps compiling unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CapabilityAxis {
    Read,
    Write,
    Network,
    Compute,
}

/// 处置风险等级。L0 最低、L3 最高;数值序由 `PartialOrd`/`Ord` 保证。
///
/// Canonical home for `RiskLevel`; `agent-core` re-exports this. The inherent
/// `as_u8` impl must live here with the type (orphan rule for inherent impls).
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
