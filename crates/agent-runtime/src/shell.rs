//! Shell command tool. Per the design spec, shell defaults to `ask`: it is registered
//! so the policy gate requires approval, commands are risk-ranked, and each runs with a
//! deadline and is killed on timeout. The working directory is confined to the
//! workspace. Stronger OS isolation (process-group/job-object resource limits) is a
//! later hardening milestone, not claimed here.

use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use agent_core::RiskLevel;
use serde_json::{Value, json};
use tokio::process::Command;

use crate::dispatch::ToolExecutor;

/// Rank a command for display/audit. The policy gate still requires approval; this is
/// extra signal about how dangerous the specific command is.
pub fn rank_command(command: &str) -> RiskLevel {
    let lower = command.to_lowercase();
    const DESTRUCTIVE: &[&str] = &[
        "rm ",
        "rmdir",
        "del ",
        "format ",
        "mkfs",
        " dd ",
        "shutdown",
        "reg delete",
        "git push",
        "git reset --hard",
        "git clean",
        ":(){",
        "> /dev/",
        "diskpart",
    ];
    const ELEVATED: &[&str] = &[
        "curl ",
        "wget ",
        "invoke-webrequest",
        "pip install",
        "npm install",
        "cargo install",
        "powershell",
        "iwr ",
        "iex ",
    ];
    if DESTRUCTIVE.iter().any(|needle| lower.contains(needle)) {
        RiskLevel::L3
    } else if ELEVATED.iter().any(|needle| lower.contains(needle)) {
        RiskLevel::L2
    } else {
        RiskLevel::L1
    }
}

/// Runs approved shell commands with a deadline, confined to a workspace.
pub struct ShellExecutor {
    workspace: PathBuf,
    deadline: Duration,
}

impl ShellExecutor {
    pub fn new(workspace: impl Into<PathBuf>, deadline: Duration) -> Self {
        Self {
            workspace: workspace.into(),
            deadline,
        }
    }

    /// Resolve an optional relative working directory inside the workspace.
    fn resolve_cwd(&self, cwd: Option<&str>) -> Result<PathBuf, String> {
        let Some(cwd) = cwd else {
            return Ok(self.workspace.clone());
        };
        let relative = Path::new(cwd);
        if relative.is_absolute()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err("cwd must be relative and contain only normal components".into());
        }
        let root = std::fs::canonicalize(&self.workspace).map_err(|e| e.to_string())?;
        let resolved = std::fs::canonicalize(root.join(relative)).map_err(|e| e.to_string())?;
        if !resolved.starts_with(&root) {
            return Err("cwd escapes the authorized workspace".into());
        }
        Ok(resolved)
    }
}

fn shell_command(command: &str) -> Command {
    #[cfg(windows)]
    {
        let mut cmd = Command::new("cmd");
        cmd.arg("/C").arg(command);
        cmd
    }
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        cmd
    }
}

impl ToolExecutor for ShellExecutor {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        let known = tool == "shell" && action == "run";
        let command = parameters
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let cwd = self.resolve_cwd(parameters.get("cwd").and_then(Value::as_str));
        let deadline = self.deadline;
        async move {
            if !known {
                return Err(format!("unsupported tool action {tool}.{action}"));
            }
            let command = command.ok_or("missing string parameter \"command\"")?;
            let cwd = cwd?;

            let mut process = shell_command(&command);
            process.current_dir(&cwd).kill_on_drop(true);

            match tokio::time::timeout(deadline, process.output()).await {
                Err(_) => Err(format!("command timed out after {deadline:?}")),
                Ok(Err(error)) => Err(format!("failed to start command: {error}")),
                Ok(Ok(output)) => Ok(json!({
                    "exit_code": output.status.code(),
                    "stdout": String::from_utf8_lossy(&output.stdout),
                    "stderr": String::from_utf8_lossy(&output.stderr),
                    "risk": rank_command(&command),
                })),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dispatch::{ToolRegistry, ToolSpec};
    use crate::model::AssistantTurn;
    use crate::{AgentOutcome, AgentSession, ScriptedModel};
    use agent_core::ConnectorCapability;

    #[test]
    fn ranks_destructive_elevated_and_benign_commands() {
        assert_eq!(rank_command("rm -rf /"), RiskLevel::L3);
        assert_eq!(rank_command("git push --force"), RiskLevel::L3);
        assert_eq!(rank_command("pip install requests"), RiskLevel::L2);
        assert_eq!(rank_command("cargo build"), RiskLevel::L1);
    }

    #[tokio::test]
    async fn runs_a_command_and_captures_output() {
        let ws = tempfile::tempdir().unwrap();
        let exec = ShellExecutor::new(ws.path(), Duration::from_secs(30));
        let out = exec
            .execute("shell", "run", &json!({"command": "echo hello"}))
            .await
            .unwrap();
        assert!(out["stdout"].as_str().unwrap().contains("hello"));
        assert_eq!(out["exit_code"], 0);
    }

    #[tokio::test]
    async fn enforces_the_deadline() {
        let ws = tempfile::tempdir().unwrap();
        let exec = ShellExecutor::new(ws.path(), Duration::from_millis(200));
        // ~4s of pings against a 200ms deadline.
        let result = exec
            .execute("shell", "run", &json!({"command": "ping -n 5 127.0.0.1"}))
            .await;
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("timed out"));
    }

    #[tokio::test]
    async fn rejects_a_cwd_outside_the_workspace() {
        let ws = tempfile::tempdir().unwrap();
        let exec = ShellExecutor::new(ws.path(), Duration::from_secs(30));
        let result = exec
            .execute("shell", "run", &json!({"command": "echo x", "cwd": "../"}))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn shell_runs_only_after_approval() {
        let ws = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::with_workspace(ws.path());
        registry.register(ToolSpec {
            function_name: "run_shell".into(),
            tool: "shell".into(),
            action: "run".into(),
            description: "Run a shell command.".into(),
            // Local side effect, not external: the gate requires approval.
            capability: Some(ConnectorCapability {
                declared_read_only: false,
                has_external_side_effect: false,
            }),
            uses_workspace: false,
            parameters_schema: json!({"type":"object"}),
        });
        let model = ScriptedModel::new(vec![
            AssistantTurn::tool_call("c1", "run_shell", r#"{"command":"echo gated"}"#),
            AssistantTurn::message("Command run."),
        ]);
        let executor = ShellExecutor::new(ws.path(), Duration::from_secs(30));
        let mut session = AgentSession::new(model, registry, executor);

        assert!(matches!(
            session.start("run echo").await.unwrap(),
            AgentOutcome::AwaitingApproval { .. }
        ));
        match session.approve().await.unwrap() {
            AgentOutcome::Responded { audit, .. } => {
                assert!(
                    audit
                        .iter()
                        .any(|r| r.tool == "shell" && r.decision == "executed_after_approval")
                );
            }
            other => panic!("expected Responded, got {other:?}"),
        }
    }
}
