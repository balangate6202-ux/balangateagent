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
