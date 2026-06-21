//! A read-only filesystem executor for the `fs` tool. It re-validates every path at
//! execution time by canonicalizing the resolved target and re-checking workspace
//! containment, rather than trusting the policy gate's earlier check. Reads only:
//! write tools require the TOCTOU-safe binding described in `SECURITY_EXECUTION_NOTES.md`
//! and are deliberately not implemented here.

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde_json::{Value, json};

use crate::dispatch::ToolExecutor;

const MAX_FILE_SIZE: u64 = 1024 * 1024;

pub struct WorkspaceExecutor {
    root: PathBuf,
}

impl WorkspaceExecutor {
    /// Bind to a workspace root, canonicalized once so later containment checks
    /// compare against a real absolute path.
    pub fn new(root: impl AsRef<Path>) -> std::io::Result<Self> {
        Ok(Self {
            root: fs::canonicalize(root)?,
        })
    }

    /// Resolve a repo-relative path and re-prove it stays inside the workspace at
    /// execution time. Canonicalize resolves symlinks, so an escape via a symlinked
    /// parent fails the containment check here, not just at the policy gate.
    fn resolve(&self, relative: &str) -> Result<PathBuf, String> {
        let relative = Path::new(relative);
        if relative.is_absolute()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err("path must be relative and contain only normal components".into());
        }
        let resolved =
            fs::canonicalize(self.root.join(relative)).map_err(|error| error.to_string())?;
        if !resolved.starts_with(&self.root) {
            return Err("path escapes the authorized workspace".into());
        }
        Ok(resolved)
    }

    fn list_files(&self) -> Result<Vec<String>, String> {
        let mut files = Vec::new();
        self.collect(&self.root, &mut files)?;
        files.sort();
        Ok(files)
    }

    fn collect(&self, dir: &Path, files: &mut Vec<String>) -> Result<(), String> {
        for entry in fs::read_dir(dir).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            let meta = fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                self.collect(&entry.path(), files)?;
            } else if meta.is_file() {
                let rel = entry
                    .path()
                    .strip_prefix(&self.root)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .replace('\\', "/");
                files.push(rel);
            }
        }
        Ok(())
    }

    fn read_file(&self, relative: &str) -> Result<String, String> {
        let path = self.resolve(relative)?;
        let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("path is not a file".into());
        }
        if meta.len() > MAX_FILE_SIZE {
            return Err("file exceeds 1 MiB read limit".into());
        }
        let bytes = fs::read(&path).map_err(|e| e.to_string())?;
        if bytes.contains(&0) {
            return Err("binary files are not supported".into());
        }
        String::from_utf8(bytes).map_err(|_| "file is not valid UTF-8".into())
    }

    fn search_text(&self, needle: &str) -> Result<Vec<String>, String> {
        if needle.is_empty() {
            return Err("search needle must not be empty".into());
        }
        let mut matches = Vec::new();
        for rel in self.list_files()? {
            if self
                .read_file(&rel)
                .is_ok_and(|content| content.contains(needle))
            {
                matches.push(rel);
            }
        }
        Ok(matches)
    }
}

fn required_str<'a>(parameters: &'a Value, key: &str) -> Result<&'a str, String> {
    parameters
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("argument {key:?} must be a string"))
}

impl ToolExecutor for WorkspaceExecutor {
    fn execute(&self, tool: &str, action: &str, parameters: &Value) -> Result<Value, String> {
        match (tool, action) {
            ("fs", "list") => Ok(json!({ "files": self.list_files()? })),
            ("fs", "read") => {
                Ok(json!({ "content": self.read_file(required_str(parameters, "path")?)? }))
            }
            ("fs", "search") => {
                Ok(json!({ "matches": self.search_text(required_str(parameters, "needle")?)? }))
            }
            _ => Err(format!("unsupported tool action {tool}.{action}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn sum() {}\n").unwrap();
        fs::create_dir(dir.path().join("nested")).unwrap();
        fs::write(dir.path().join("nested/b.rs"), "fn total() {}\n").unwrap();
        dir
    }

    #[test]
    fn lists_reads_and_searches() {
        let ws = workspace();
        let exec = WorkspaceExecutor::new(ws.path()).unwrap();

        let listed = exec.execute("fs", "list", &json!({})).unwrap();
        assert_eq!(listed["files"], json!(["a.rs", "nested/b.rs"]));

        let read = exec
            .execute("fs", "read", &json!({"path": "a.rs"}))
            .unwrap();
        assert_eq!(read["content"], "fn sum() {}\n");

        let found = exec
            .execute("fs", "search", &json!({"needle": "total"}))
            .unwrap();
        assert_eq!(found["matches"], json!(["nested/b.rs"]));
    }

    #[test]
    fn rejects_traversal_at_execution_time() {
        let ws = workspace();
        let exec = WorkspaceExecutor::new(ws.path()).unwrap();
        assert!(
            exec.execute("fs", "read", &json!({"path": "../escape"}))
                .is_err()
        );
    }

    #[test]
    fn rejects_unsupported_action() {
        let ws = workspace();
        let exec = WorkspaceExecutor::new(ws.path()).unwrap();
        assert!(
            exec.execute("fs", "write", &json!({"path": "a.rs"}))
                .is_err()
        );
    }
}
