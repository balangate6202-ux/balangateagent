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
    EvidenceSatisfied,
    ValidButInsufficient,
    Error(ToolError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultTransition { Retry, ReconcileAndReretrieve, Reretrieve, Continue }

pub struct KernelController {
    control: TaskControl,
    trace: Vec<String>,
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
        self.trace.push(label);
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
            StepResult::Error(ToolError::Permanent) => Ok(ResultTransition::ReconcileAndReretrieve),
            StepResult::Error(ToolError::Transient) => match self.control.ledger.spend_retry() {
                Ok(()) => Ok(ResultTransition::Retry),
                Err(t) => Err(self.terminate(t)),
            },
        }
    }
}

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
        let mut k = KernelController::new(ctl());
        assert_eq!(k.retrieve_gate(&[Read]), RetrieveGate::Retrieve);
        k.mark_loaded(&[Read]);
        assert_eq!(k.retrieve_gate(&[Read]), RetrieveGate::PlanWithLoaded);
    }

    #[test]
    fn permanent_error_reconciles_not_retries() {
        let mut k = KernelController::new(ctl());
        let t = k.on_tool_result(StepResult::Error(ToolError::Permanent)).unwrap();
        assert_eq!(t, ResultTransition::ReconcileAndReretrieve);
        assert_eq!(k.control().ledger.retry_budget, 1);
    }

    #[test]
    fn transient_error_retries_until_budget_then_terminates() {
        let mut k = KernelController::new(ctl());
        assert_eq!(k.on_tool_result(StepResult::Error(ToolError::Transient)).unwrap(),
                   ResultTransition::Retry);
        let term = k.on_tool_result(StepResult::Error(ToolError::Transient)).unwrap_err();
        assert_eq!(term, Termination::BudgetExhausted("retry"));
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
