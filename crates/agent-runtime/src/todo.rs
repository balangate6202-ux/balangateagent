//! Todo list model for Plan Mode (borrowed from Claude Code's TodoWrite). The model
//! rewrites the whole list each call; ids are assigned positionally. Pure data — carries
//! no capability/risk and never reaches an executor.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: String,
    pub content: String,
    pub status: TodoStatus,
}

pub type TodoList = Vec<TodoItem>;

/// Parse the model's `todo_write` arguments `{todos:[{content,status}]}` into a list,
/// assigning positional ids (`t0`, `t1`, …). Unknown/missing status defaults to pending.
pub fn parse_todo_write_args(args: &Value) -> Result<TodoList, String> {
    let items = args
        .get("todos")
        .and_then(Value::as_array)
        .ok_or("todo_write requires a \"todos\" array")?;
    Ok(items
        .iter()
        .enumerate()
        .map(|(index, item)| TodoItem {
            id: format!("t{index}"),
            content: item
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            status: match item.get("status").and_then(Value::as_str) {
                Some("in_progress") => TodoStatus::InProgress,
                Some("completed") => TodoStatus::Completed,
                _ => TodoStatus::Pending,
            },
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_todo_write_args_assigning_ids_and_status() {
        let args = json!({"todos": [
            {"content": "查 K 线", "status": "in_progress"},
            {"content": "算指标", "status": "pending"}
        ]});
        let todos = parse_todo_write_args(&args).expect("parses");
        assert_eq!(todos.len(), 2);
        assert_eq!(todos[0].id, "t0");
        assert_eq!(todos[0].status, TodoStatus::InProgress);
        assert_eq!(todos[1].content, "算指标");
        assert_eq!(todos[1].status, TodoStatus::Pending);
    }

    #[test]
    fn parse_rejects_missing_todos_array() {
        assert!(parse_todo_write_args(&json!({})).is_err());
    }

    #[test]
    fn unknown_status_defaults_to_pending() {
        let args = json!({"todos": [{"content": "x", "status": "weird"}]});
        let todos = parse_todo_write_args(&args).unwrap();
        assert_eq!(todos[0].status, TodoStatus::Pending);
    }
}
