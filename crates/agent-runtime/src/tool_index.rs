//! 工具/技能向量索引(in-memory HashMap)+ 检索器(cosine)。对账保证索引不留 stale(spec D.3),
//! within 过滤让"Skill 声明的工具子集内再检索"(spec C.8)。
//!
//! # Storage note
//! The backing store is a plain `HashMap<String, (String, Vec<f32>)>`.  The spec (D.3) calls
//! for a sqlite persistence layer (`rusqlite`), but that crate requires a network download
//! that is currently unavailable.  The public API is **identical** to the intended rusqlite
//! version — same method signatures, same return type aliases — so swapping in the sqlite
//! backend later is a localised change to this file only.  The `Error` type and `Result`
//! alias mirror what `rusqlite` would export so call sites need no changes.

use std::collections::HashMap;

// ── Error / Result ───────────────────────────────────────────────────────────

/// Stand-in for `rusqlite::Error`.  Replaced wholesale when rusqlite is available.
#[derive(Debug)]
pub struct Error(String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "tool_index error: {}", self.0)
    }
}

impl std::error::Error for Error {}

/// Mirrors `rusqlite::Result<T>`.
pub type Result<T> = std::result::Result<T, Error>;

// ── Math helpers ─────────────────────────────────────────────────────────────

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na * nb) }
}

// ── ToolIndex ─────────────────────────────────────────────────────────────────

/// In-memory tool vector index.  Swap `HashMap` storage for `rusqlite::Connection` when
/// the crate is available (API stays identical).
pub struct ToolIndex {
    /// `function_name` → `(description, embedding)`
    store: HashMap<String, (String, Vec<f32>)>,
}

impl ToolIndex {
    /// Create an ephemeral in-memory index (mirrors `rusqlite::Connection::open_in_memory()`).
    pub fn open_in_memory() -> Result<Self> {
        Ok(Self { store: HashMap::new() })
    }

    /// Open (or create) a persistent index at `path`.
    /// NOTE: persistence is a no-op in the current in-memory implementation; the path
    /// argument is accepted so call sites compile unchanged once rusqlite is wired in.
    pub fn open(_path: &std::path::Path) -> Result<Self> {
        Ok(Self { store: HashMap::new() })
    }

    /// Insert or update a tool record.
    pub fn upsert_tool(&mut self, name: &str, desc: &str, emb: &[f32]) -> Result<()> {
        self.store.insert(name.to_string(), (desc.to_string(), emb.to_vec()));
        Ok(())
    }

    /// Return `true` when `name` exists in the index.
    pub fn contains(&self, name: &str) -> Result<bool> {
        Ok(self.store.contains_key(name))
    }

    /// Reconcile: delete every entry whose `function_name` is absent from `snapshot`
    /// (spec D.3 — no stale recall).
    pub fn reconcile_tools(&mut self, snapshot: &[String]) -> Result<()> {
        self.store.retain(|name, _| snapshot.iter().any(|s| s == name));
        Ok(())
    }

    /// Return all `(function_name, embedding)` pairs.
    fn all(&self) -> Result<Vec<(String, Vec<f32>)>> {
        Ok(self.store.iter().map(|(k, (_, v))| (k.clone(), v.clone())).collect())
    }
}

// ── Retriever ─────────────────────────────────────────────────────────────────

/// Cosine brute-force retriever over a `ToolIndex`.  The `search_tools` meta-tool uses
/// the same `within` filter path (spec C.8).
pub struct Retriever<'a> {
    index: &'a ToolIndex,
}

impl<'a> Retriever<'a> {
    pub fn new(index: &'a ToolIndex) -> Self { Self { index } }

    /// Return the top-`k` tool names ranked by cosine similarity to `query`.
    ///
    /// `within = Some(set)` restricts the search to the named subset (Skill-declared tools,
    /// spec C.8).  `within = None` searches the full index.
    pub fn retrieve_tools(
        &self,
        query: &[f32],
        within: Option<&[String]>,
        k: usize,
    ) -> Result<Vec<String>> {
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

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn vec3(a: f32, b: f32, c: f32) -> Vec<f32> { vec![a, b, c] }

    #[test]
    fn reconcile_inserts_new_and_deletes_vanished() {
        let mut idx = ToolIndex::open_in_memory().unwrap();
        idx.upsert_tool("mcp:pg/pg_query", "sql", &vec3(1.0, 0.0, 0.0)).unwrap();
        idx.upsert_tool("mcp:pg/old_tool", "old", &vec3(0.0, 1.0, 0.0)).unwrap();
        idx.reconcile_tools(&["mcp:pg/pg_query".to_string()]).unwrap();
        assert!(idx.contains("mcp:pg/pg_query").unwrap());
        assert!(!idx.contains("mcp:pg/old_tool").unwrap());
    }

    #[test]
    fn retrieve_ranks_by_cosine_and_respects_within() {
        let mut idx = ToolIndex::open_in_memory().unwrap();
        idx.upsert_tool("a", "x", &vec3(1.0, 0.0, 0.0)).unwrap();
        idx.upsert_tool("b", "y", &vec3(0.0, 1.0, 0.0)).unwrap();
        let q = vec3(0.9, 0.1, 0.0);
        let r = Retriever::new(&idx);
        assert_eq!(r.retrieve_tools(&q, None, 1).unwrap(), vec!["a".to_string()]);
        assert_eq!(
            r.retrieve_tools(&q, Some(&["b".into()]), 1).unwrap(),
            vec!["b".to_string()]
        );
    }
}
