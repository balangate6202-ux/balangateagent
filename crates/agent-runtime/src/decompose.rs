//! Model-driven task decomposition for chunked execution: split one big task into ordered
//! sub-tasks (each later run in its own bounded session), then assemble the parts. Keeping
//! each sub-task's context small is what prevents the whole-task-in-one-prompt overflow.

use anyhow::{Result, anyhow};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::model::{ChatMessage, Model};

/// One unit of work: a short title (for UI) + the instruction handed to a sub-session.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct SubTask {
    pub title: String,
    pub instruction: String,
}

/// Split a large, already-structured task into sub-tasks by its OWN section markers — `【…】`
/// blocks or markdown `##`/`###` headers — WITHOUT feeding the whole thing to the model (a huge
/// pasted template would overflow the context just to be decomposed). Each section becomes one
/// sub-task carrying that section's text. Returns empty if fewer than 2 sections are found
/// (then the caller falls back to model decomposition for small/unstructured inputs).
pub fn structural_split(task: &str) -> Vec<SubTask> {
    let lines: Vec<&str> = task.lines().collect();
    let is_header = |line: &str| {
        let t = line.trim();
        (t.starts_with('【') && t.contains('】')) || t.starts_with("## ") || t.starts_with("### ")
    };
    let headers: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| is_header(l))
        .map(|(i, _)| i)
        .collect();
    if headers.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (k, &start) in headers.iter().enumerate() {
        let end = headers.get(k + 1).copied().unwrap_or(lines.len());
        let body = lines[start..end].join("\n");
        let title: String = lines[start]
            .trim()
            .trim_matches(|c| c == '【' || c == '】' || c == '#' || c == ' ')
            .chars()
            .take(24)
            .collect();
        out.push(SubTask {
            title,
            instruction: format!(
                "这是一份完整报告中的一段。请**只完成这一段**,严格按下面的小标题与要求输出,不要写其它段。\
                 **主动取数**:本段需要数据时必须真正用工具去取——先用列表/描述 schema 的工具探索可用数据源,\
                 再查询取数,换表/换条件多试几次,绝不一上来就说没有。\
                 **反幻觉铁律**:数据必须来自工具的真实返回;只有在确实尝试过工具仍取不到时,\
                 才写「数据缺失:无此数据」,**严禁编造任何数字、日期、点位、指标值或结论**。\n{body}"
            ),
        });
    }
    out
}

/// Ask the model to break `task` into at most `max_steps` ordered sub-tasks as strict JSON.
pub async fn decompose_task(
    model: &mut impl Model,
    task: &str,
    max_steps: usize,
) -> Result<Vec<SubTask>> {
    let system = format!(
        "把用户的大任务拆成有序、互相独立的子任务(最多 {max_steps} 个),每个子任务能在一个\
         独立步骤里完成。只输出 JSON 数组,元素为 {{\"title\":\"短标题\",\"instruction\":\"该步要做什么\"}},\
         不要任何额外文字。"
    );
    let messages = vec![
        ChatMessage::new("system", system),
        ChatMessage::new("user", task),
    ];
    let turn = model.complete(&messages, &json!([])).await?;
    let text = turn.content.unwrap_or_default();
    let json =
        extract_json_array(&text).ok_or_else(|| anyhow!("decomposition was not a JSON array"))?;
    let steps: Vec<SubTask> = serde_json::from_str(&json)?;
    if steps.is_empty() {
        return Err(anyhow!("decomposition produced no steps"));
    }
    Ok(steps.into_iter().take(max_steps).collect())
}

/// Ask the model to assemble the finished part texts into the final answer for `task`.
pub async fn assemble_report(
    model: &mut impl Model,
    task: &str,
    parts: &[String],
) -> Result<String> {
    let joined = parts
        .iter()
        .enumerate()
        .map(|(i, p)| format!("## 部分 {}\n{}", i + 1, p))
        .collect::<Vec<_>>()
        .join("\n\n");
    let messages = vec![
        ChatMessage::new(
            "system",
            "把以下各部分整合成一份连贯、完整的最终报告,保留数据与结论,去掉重复,按用户原任务的结构组织。",
        ),
        ChatMessage::new("user", format!("原任务:{task}\n\n各部分内容:\n{joined}")),
    ];
    let turn = model.complete(&messages, &json!([])).await?;
    Ok(turn.content.unwrap_or_default())
}

/// Pull the first top-level JSON array out of a model reply (tolerates code fences / prose).
fn extract_json_array(text: &str) -> Option<String> {
    let start = text.find('[')?;
    let end = text.rfind(']')?;
    if end <= start {
        return None;
    }
    let candidate = &text[start..=end];
    serde_json::from_str::<Value>(candidate).ok()?;
    Some(candidate.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AssistantTurn, ScriptedModel};

    fn turn(text: &str) -> AssistantTurn {
        AssistantTurn {
            content: Some(text.to_owned()),
            tool_calls: vec![],
        }
    }

    #[tokio::test]
    async fn decomposes_into_ordered_subtasks() {
        let json = r#"[{"title":"行业板块","instruction":"查并写行业板块结构"},
                       {"title":"资金流向","instruction":"查并写资金流向"}]"#;
        let mut model = ScriptedModel::new(vec![turn(json)]);
        let steps = decompose_task(&mut model, "盘后复盘", 8).await.unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].title, "行业板块");
        assert_eq!(steps[1].instruction, "查并写资金流向");
    }

    #[tokio::test]
    async fn decompose_errors_on_non_json() {
        let mut model = ScriptedModel::new(vec![turn("not json")]);
        assert!(decompose_task(&mut model, "x", 8).await.is_err());
    }

    #[tokio::test]
    async fn assemble_returns_model_text() {
        let mut model = ScriptedModel::new(vec![turn("# 报告\n…")]);
        let out = assemble_report(&mut model, "盘后复盘", &["A".into(), "B".into()])
            .await
            .unwrap();
        assert!(out.contains("报告"));
    }
}
