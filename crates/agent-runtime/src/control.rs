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
