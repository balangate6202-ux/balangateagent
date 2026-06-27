//! 两条失败闭合红线(spec E):embedding down 不崩、降级;budget 归零是 kernel 终止节点。
use agent_runtime::catalog::{effective_tools, CapabilityCatalog};
use agent_runtime::embedding::{Embedder, ScriptedEmbedder};
use agent_runtime::control::{BudgetLedger, TaskControl, Termination};
use agent_runtime::kernel::{KernelController, StepResult};

#[tokio::test]
async fn embedding_down_degrades_to_core_plus_loaded_not_crash() {
    let emb = ScriptedEmbedder::failing();
    let result = emb.embed("query").await; // 失败闭合:返回 Err,绝不 panic
    assert!(result.is_err());
    let mut cat = CapabilityCatalog::new();
    cat.insert("native/search_tools", agent_runtime::RiskLevel::L0, true, &[]);
    let core: Vec<String> = vec!["native/search_tools".into()];
    let still_usable = effective_tools(&cat, &core, false, None, None, &|_| true);
    assert_eq!(still_usable, vec!["native/search_tools".to_string()]);
}

#[tokio::test]
async fn budget_zero_yields_kernel_termination_node_not_model_claim() {
    let mut k = KernelController::new(TaskControl::new(
        BudgetLedger { step_budget: 5, retrieval_budget: 0, retry_budget: 0 },
    ));
    let term = k.on_tool_result(StepResult::ValidButInsufficient).unwrap_err();
    assert_eq!(term, Termination::BudgetExhausted("retrieval"));
    assert!(k.trace().iter().any(|n| n.contains("BudgetExhausted(retrieval)")));
}
