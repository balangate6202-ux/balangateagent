//! Shell command tool. Per the design spec, shell defaults to `ask`: it is registered
//! so the policy gate requires approval, commands are risk-ranked, and each runs with a
//! deadline. The working directory is confined to the workspace.
//!
//! On timeout the whole **process tree** is killed, not just the immediate child: on
//! Windows the spawned process is placed in a kill-on-close Job Object, so a command
//! that spawns background grandchildren cannot outlive its deadline. (`kill_on_drop`
//! alone reaches only the direct child.)

use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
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
            process.current_dir(&cwd);
            let output = run_confined(process, deadline).await?;
            Ok(json!({
                "exit_code": output.status.code(),
                "stdout": String::from_utf8_lossy(&output.stdout),
                "stderr": String::from_utf8_lossy(&output.stderr),
                "risk": rank_command(&command),
            }))
        }
    }
}

/// Spawn `process`, run it to completion under the deadline, and capture its output. On
/// timeout the entire process tree is killed: on Windows via a kill-on-close Job Object
/// (so background grandchildren die too); `kill_on_drop` covers the direct child on every
/// platform.
async fn run_confined(
    mut process: Command,
    deadline: Duration,
) -> Result<std::process::Output, String> {
    process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = process
        .spawn()
        .map_err(|error| format!("failed to start command: {error}"))?;

    // Confine the child (and anything it spawns) to a kill-on-close job before it has a
    // chance to spawn long-lived grandchildren.
    #[cfg(windows)]
    let job = job_object::JobObject::confine(&child).ok();

    match tokio::time::timeout(deadline, child.wait_with_output()).await {
        Err(_) => {
            #[cfg(windows)]
            if let Some(job) = &job {
                job.terminate();
            }
            Err(format!("command timed out after {deadline:?}"))
        }
        Ok(Err(error)) => Err(format!("command failed while running: {error}")),
        Ok(Ok(output)) => Ok(output),
    }
}

/// Windows Job Object FFI: place a process (and its descendants) in a kill-on-close job
/// so the whole tree can be terminated at once. Raw `kernel32` calls, no dependencies.
#[cfg(windows)]
mod job_object {
    use std::ffi::c_void;
    use std::io;
    use std::ptr;

    type Handle = *mut c_void;

    // JobObjectExtendedLimitInformation; JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, len: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CloseHandle(object: Handle) -> i32;
    }

    /// A kill-on-close job object holding one process tree. Dropping it closes the handle,
    /// which (per the limit flag) terminates any process still in the job.
    pub struct JobObject(Handle);

    // The handle is an owned kernel object; moving it across threads is sound.
    unsafe impl Send for JobObject {}
    unsafe impl Sync for JobObject {}

    impl JobObject {
        /// Create a kill-on-close job and assign `child`'s process to it. Children the
        /// process later spawns join the job automatically, so terminating the job ends
        /// the whole tree.
        pub fn confine(child: &tokio::process::Child) -> io::Result<Self> {
            let process = child
                .raw_handle()
                .ok_or_else(|| io::Error::other("child has already exited"))?;
            // SAFETY: null attributes/name request an anonymous job object.
            let job = unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) };
            if job.is_null() {
                return Err(io::Error::last_os_error());
            }
            let info = ExtendedLimitInformation {
                basic_limit_information: BasicLimitInformation {
                    limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: `info` is a valid, correctly sized JOBOBJECT_EXTENDED_LIMIT_INFORMATION.
            let set = unsafe {
                SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                )
            };
            // SAFETY: both handles are valid; `process` is our just-spawned child.
            let assigned =
                set != 0 && unsafe { AssignProcessToJobObject(job, process as Handle) } != 0;
            if !assigned {
                let error = io::Error::last_os_error();
                // SAFETY: `job` is a valid handle we created above.
                unsafe { CloseHandle(job) };
                return Err(error);
            }
            Ok(Self(job))
        }

        /// Kill every process currently in the job.
        pub fn terminate(&self) {
            // SAFETY: `self.0` is a valid job handle owned by this object.
            unsafe { TerminateJobObject(self.0, 1) };
        }
    }

    impl Drop for JobObject {
        fn drop(&mut self) {
            // KILL_ON_JOB_CLOSE: closing the last handle terminates any survivors.
            // SAFETY: `self.0` is a valid handle owned by this object.
            unsafe { CloseHandle(self.0) };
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

    #[cfg(windows)]
    #[tokio::test]
    async fn kills_the_whole_process_tree_on_timeout() {
        let ws = tempfile::tempdir().unwrap();
        // A grandchild script: wait ~3s, then write a marker next to itself.
        let script = ws.path().join("gc.cmd");
        std::fs::write(
            &script,
            "ping -n 4 127.0.0.1 >nul\r\necho done> \"%~dp0marker.txt\"\r\n",
        )
        .unwrap();
        let marker = ws.path().join("marker.txt");

        // Positive control: run the script synchronously with a generous deadline so it
        // completes and writes the marker — proving the marker mechanism actually works.
        // (Temp paths have no spaces, so no command-line quoting is needed — and adding it
        // would be mangled by the mismatch between Rust's arg-escaping and cmd's parser.)
        let control = ShellExecutor::new(ws.path(), Duration::from_secs(20));
        control
            .execute(
                "shell",
                "run",
                &json!({ "command": script.display().to_string() }),
            )
            .await
            .unwrap();
        assert!(
            marker.exists(),
            "control run should have written the marker"
        );
        std::fs::remove_file(&marker).unwrap();

        // Real test: launch the grandchild detached (`start /b`) AND keep the parent alive
        // (a long ping) so the command runs until the deadline. `kill_on_drop` would reach
        // only the parent `cmd.exe`, leaving the detached grandchild to write the marker;
        // only the Job Object's tree-kill stops it.
        let command = format!("start /b {} & ping -n 30 127.0.0.1 >nul", script.display());
        let exec = ShellExecutor::new(ws.path(), Duration::from_millis(700));
        let result = exec
            .execute("shell", "run", &json!({ "command": command }))
            .await;
        assert!(result.unwrap_err().contains("timed out"));
        // Wait past when the grandchild would otherwise have written the marker.
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(
            !marker.exists(),
            "the Job Object should have killed the detached grandchild before it wrote"
        );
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
