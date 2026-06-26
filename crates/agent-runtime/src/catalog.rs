//! 本地 CapabilityCatalog(内核所有)+ effective_tools 六项交集。
//! 能力/风险/授权永不来自 adapter/Skill;描述层只能请求,这里裁决(spec C.4/C.6)。

use std::collections::HashMap;
use agent_core::RiskLevel;

struct Entry {
    risk: RiskLevel,
    is_core: bool,
    aliases: Vec<String>,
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

/// 実際授権 = 六項交集(spec C.4)。delegation=None → ALL(不是空集!)。
/// `is_live`:可用性,call 前剔 stale。`requested` 为逻辑名或全名列表,仅经 Skill 时传入。
pub fn effective_tools(
    catalog: &CapabilityCatalog,
    candidates: &[String],
    via_skill: bool,
    delegation: Option<&[String]>,
    requested: Option<&[String]>,
    is_live: &dyn Fn(&str) -> bool,
) -> Vec<String> {
    let cap = ceiling(via_skill);
    // Pre-resolve requested logical names to full names (aliases → namespaced full name).
    let resolved_requested: Option<Vec<String>> = requested.map(|r| {
        let (resolved, _) = catalog.resolve(r);
        // Also include any items in r that are already full names (in catalog).
        let mut all: Vec<String> = resolved;
        for name in r {
            if catalog.is_allowed(name) && !all.contains(name) {
                all.push(name.clone());
            }
        }
        all
    });
    candidates
        .iter()
        .filter(|t| catalog.is_allowed(t))
        .filter(|t| delegation.map_or(true, |g| g.iter().any(|x| x == *t)))
        .filter(|t| catalog.risk_of(t).map_or(false, |r| r <= cap))
        .filter(|t| is_live(t))
        .filter(|t| resolved_requested.as_deref().map_or(true, |r| r.iter().any(|x| x == *t)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_core::RiskLevel;

    fn fixture() -> CapabilityCatalog {
        let mut c = CapabilityCatalog::new();
        c.insert("mcp:pg/pg_query", RiskLevel::L1, false, &["pg_query"]);
        c.insert("native/fs_write", RiskLevel::L3, false, &["fs_write"]);
        c.insert("native/search_tools", RiskLevel::L0, true, &["search_tools"]);
        c
    }

    #[test]
    fn unknown_capability_is_excluded_fail_closed() {
        let c = fixture();
        assert!(!c.is_allowed("native/unlisted"));
        assert!(c.is_allowed("mcp:pg/pg_query"));
    }

    #[test]
    fn resolve_maps_logical_to_namespaced_and_drops_unknown() {
        let c = fixture();
        let (resolved, dropped) = c.resolve(&["pg_query".into(), "ghost_tool".into()]);
        assert_eq!(resolved, vec!["mcp:pg/pg_query".to_string()]);
        assert_eq!(dropped, vec!["ghost_tool".to_string()]);
    }

    #[test]
    fn effective_tools_intersects_all_six_terms() {
        let c = fixture();
        let candidates = vec!["mcp:pg/pg_query".into(), "native/fs_write".into(), "native/unlisted".into()];
        let live = |t: &str| t != "native/fs_write";
        let eff = effective_tools(&c, &candidates, true, None, Some(&["pg_query".into()]), &live);
        assert_eq!(eff, vec!["mcp:pg/pg_query".to_string()]);
    }

    #[test]
    fn none_delegation_means_all_not_empty() {
        let c = fixture();
        let candidates = vec!["mcp:pg/pg_query".into()];
        let live = |_: &str| true;
        let eff = effective_tools(&c, &candidates, true, None, None, &live);
        assert_eq!(eff, vec!["mcp:pg/pg_query".to_string()]);
    }

    #[test]
    fn delegation_envelope_narrows() {
        let c = fixture();
        let candidates = vec!["mcp:pg/pg_query".into(), "native/search_tools".into()];
        let live = |_: &str| true;
        let grant = vec!["native/search_tools".to_string()];
        let eff = effective_tools(&c, &candidates, true, Some(&grant), None, &live);
        assert_eq!(eff, vec!["native/search_tools".to_string()]);
    }

    #[test]
    fn bypass_ceiling_is_low_excludes_high_risk() {
        let c = fixture();
        let candidates = vec!["mcp:pg/pg_query".into(), "native/fs_write".into()];
        let live = |_: &str| true;
        let eff = effective_tools(&c, &candidates, false, None, None, &live);
        assert_eq!(eff, vec!["mcp:pg/pg_query".to_string()]);
    }
}
