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
