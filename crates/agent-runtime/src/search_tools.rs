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
    Ok(effective_tools(catalog, &candidates, via_skill, delegation, requested, is_live))
}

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
        let emb = ScriptedEmbedder::new(vec![vec![1.0, 0.0]]);
        let hits = search_tools(&emb, &idx, &cat, "需要查询数据", false,
                                None, None, &|_| true, 5).await.unwrap();
        assert_eq!(hits, vec!["mcp:pg/pg_query".to_string()]);
    }
}
