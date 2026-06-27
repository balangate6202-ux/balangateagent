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

    /// 对账:删除不在 snapshot 里的工具(spec D.3)。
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
        assert_eq!(r.retrieve_tools(&q, Some(&["b".into()]), 1).unwrap(), vec!["b".to_string()]);
    }
}
