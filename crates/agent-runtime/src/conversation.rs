//! 跨 session 的对话记忆。借鉴 claude-code-source-main 的两点设计:
//! - 持久化(src/history.ts):把每轮对话以 JSONL 落盘,重启后仍在(append 一行一条消息)。
//! - 压缩(services/compact/apiMicrocompact.ts):上下文超过触发阈值时,把最旧的若干轮汇总成
//!   一条摘要,保留最近若干 token 的原文。Claude Code 在 200k 窗口用 180k 触发 / 保留 40k;
//!   我们本地约 65k 窗口,按比例缩到下面的常量。
//!
//! 本模块只管"数据 + 落盘 + 该压缩哪些";真正的摘要文本由上层用模型生成(见 agent-ui)。

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

use crate::model::ChatMessage;

/// 压缩触发 / 保留预算(按 token 估算,缩放到本地 ~65k 上下文)。
pub const COMPACT_TRIGGER_TOKENS: usize = 16_000;
pub const COMPACT_KEEP_TOKENS: usize = 6_000;

/// 粗略 token 估算(~3 字符/token,刻意略偏高,确保在真实上下文上限前就压缩)。
pub fn estimate_tokens(messages: &[ChatMessage]) -> usize {
    let chars: usize = messages
        .iter()
        .filter_map(|m| m.content.as_ref())
        .map(|c| c.chars().count())
        .sum();
    chars / 3 + messages.len() * 4
}

/// 把一段对话持久化为 JSONL 文稿(每行一条 `ChatMessage`)。单对话;多对话以不同路径区分。
pub struct ConversationStore {
    path: PathBuf,
}

impl ConversationStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 读出全部已存轮次(文件缺失/损坏行都安全跳过,返回空)。
    pub fn load(&self) -> Vec<ChatMessage> {
        let Ok(file) = File::open(&self.path) else {
            return Vec::new();
        };
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter(|line| !line.trim().is_empty())
            .filter_map(|line| serde_json::from_str::<ChatMessage>(&line).ok())
            .collect()
    }

    /// 追加一轮(user + assistant 两行)。
    pub fn append_turn(&self, user: &ChatMessage, assistant: &ChatMessage) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        writeln!(file, "{}", serde_json::to_string(user)?)?;
        writeln!(file, "{}", serde_json::to_string(assistant)?)?;
        Ok(())
    }

    /// 整体重写(压缩后用新的消息序列替换文稿)。
    pub fn rewrite(&self, messages: &[ChatMessage]) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = File::create(&self.path)?;
        for message in messages {
            writeln!(file, "{}", serde_json::to_string(message)?)?;
        }
        Ok(())
    }
}

/// 当历史超过触发阈值时,切成(待摘要的旧轮次, 原样保留的近轮次),保留尾部约 `COMPACT_KEEP_TOKENS`。
/// 不需要压缩时返回 `None`。始终至少保留最后 2 条,避免把当前话题也摘要掉。
pub fn plan_compaction(history: &[ChatMessage]) -> Option<(Vec<ChatMessage>, Vec<ChatMessage>)> {
    if estimate_tokens(history) <= COMPACT_TRIGGER_TOKENS {
        return None;
    }
    let mut keep_start = history.len();
    let mut kept = 0usize;
    for (index, message) in history.iter().enumerate().rev() {
        let cost = estimate_tokens(std::slice::from_ref(message));
        let kept_count = history.len() - index;
        if kept + cost > COMPACT_KEEP_TOKENS && kept_count > 2 {
            break;
        }
        kept += cost;
        keep_start = index;
    }
    if keep_start == 0 {
        return None; // 没有足够旧的内容可摘要
    }
    Some((
        history[..keep_start].to_vec(),
        history[keep_start..].to_vec(),
    ))
}

/// Cap a tool result so a single oversized payload can't overflow the context window
/// (Claude Code microcompact idea). If the serialized value exceeds `max_chars`, replace
/// it with a truncated-text marker keeping the head of the content.
pub fn bound_tool_result(value: &serde_json::Value, max_chars: usize) -> serde_json::Value {
    let text = value.to_string();
    if text.chars().count() <= max_chars {
        return value.clone();
    }
    let head: String = text.chars().take(max_chars).collect();
    serde_json::json!({
        "truncated": true,
        "note": "工具结果过大,已截断;请缩小查询范围(如日期区间/数量上限)再试",
        "head": head,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: &str) -> ChatMessage {
        ChatMessage::new(role, content)
    }

    #[test]
    fn bounds_oversized_tool_result() {
        let big = serde_json::json!({"rows": "x".repeat(100_000)});
        let bounded = bound_tool_result(&big, 4_000);
        let text = serde_json::to_string(&bounded).unwrap();
        assert!(text.len() <= 4_400, "len was {}", text.len());
        assert!(text.contains("truncated"));
    }

    #[test]
    fn small_tool_result_passes_through() {
        let small = serde_json::json!({"ok": true});
        assert_eq!(bound_tool_result(&small, 4_000), small);
    }

    #[test]
    fn persists_and_reloads_across_sessions() {
        let dir = std::env::temp_dir().join(format!("conv-test-{}", std::process::id()));
        let path = dir.join("default.jsonl");
        let _ = fs::remove_file(&path);
        let store = ConversationStore::new(&path);
        store
            .append_turn(&msg("user", "你好"), &msg("assistant", "你好!"))
            .unwrap();
        store
            .append_turn(&msg("user", "今天几号"), &msg("assistant", "6月26日"))
            .unwrap();
        // A fresh store at the same path (simulating a restart) sees all turns.
        let reloaded = ConversationStore::new(&path).load();
        assert_eq!(reloaded.len(), 4);
        assert_eq!(reloaded[0].content.as_deref(), Some("你好"));
        assert_eq!(reloaded[3].content.as_deref(), Some("6月26日"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_compaction_under_threshold() {
        let history = vec![msg("user", "短"), msg("assistant", "也短")];
        assert!(plan_compaction(&history).is_none());
    }

    #[test]
    fn compaction_splits_old_from_recent() {
        // Build a history well over the trigger; each message ~ COMPACT_KEEP_TOKENS/2 tokens.
        let big = "字".repeat(COMPACT_KEEP_TOKENS * 3 / 2 * 3); // chars -> ~tokens*1
        let history: Vec<ChatMessage> = (0..20)
            .map(|i| msg(if i % 2 == 0 { "user" } else { "assistant" }, &big))
            .collect();
        let (older, recent) = plan_compaction(&history).expect("should compact");
        assert!(!older.is_empty(), "older turns to summarize");
        assert!(recent.len() >= 2, "keeps recent turns verbatim");
        assert_eq!(older.len() + recent.len(), history.len());
    }
}
