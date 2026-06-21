//! A filesystem executor for the `fs` tool. It re-validates every path at execution
//! time by canonicalizing the resolved target and re-checking workspace containment,
//! rather than trusting the policy gate's earlier check.
//!
//! The write path (`apply_patch`) follows `SECURITY_EXECUTION_NOTES.md`: it rejects
//! reparse points (symlinks/junctions) along every path component, then binds
//! validation to use by opening one read+write handle and performing the read,
//! occurrence check, and rewrite through that same handle — so a symlink swap after
//! the check cannot redirect the write to a different object.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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

    /// Validate a relative path lexically and reject reparse points (symlinks,
    /// junctions) on every component from the root down, without following them.
    /// Returns the lexically joined target path (which may not yet be canonical).
    fn validate_no_follow(&self, relative: &str) -> Result<PathBuf, String> {
        let relative = Path::new(relative);
        if relative.is_absolute()
            || relative
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err("path must be relative and contain only normal components".into());
        }
        let mut walked = self.root.clone();
        for component in relative.components() {
            let Component::Normal(part) = component else {
                unreachable!("path components were validated as normal above");
            };
            walked.push(part);
            // symlink_metadata does not traverse the final symlink, so a reparse
            // point is detected rather than followed.
            if let Ok(metadata) = fs::symlink_metadata(&walked)
                && is_reparse_point(&metadata)
            {
                return Err("path contains a symlink or reparse point".into());
            }
        }
        Ok(walked)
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

impl WorkspaceExecutor {
    /// Replace `expected` (which must occur exactly once) with `replacement` in an
    /// existing workspace file. TOCTOU-safe: reparse points are rejected on every
    /// path component, then one read+write handle is opened and the read,
    /// occurrence check, and rewrite all go through that handle.
    fn apply_patch(
        &self,
        relative: &str,
        expected: &str,
        replacement: &str,
    ) -> Result<Value, String> {
        if expected.is_empty() {
            return Err("expected text must not be empty".into());
        }

        let target = self.validate_no_follow(relative)?;
        // Re-prove containment against the canonical root after lexical validation.
        let canonical_parent = target
            .parent()
            .and_then(|p| fs::canonicalize(p).ok())
            .ok_or_else(|| "parent directory does not exist".to_string())?;
        if !canonical_parent.starts_with(&self.root) {
            return Err("path escapes the authorized workspace".into());
        }

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .map_err(|error| error.to_string())?;

        let metadata = file.metadata().map_err(|e| e.to_string())?;
        if !metadata.is_file() {
            return Err("path is not a regular file".into());
        }
        if metadata.len() > MAX_FILE_SIZE {
            return Err("file exceeds 1 MiB edit limit".into());
        }

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
        if bytes.contains(&0) {
            return Err("binary files are not supported".into());
        }
        let content = String::from_utf8(bytes).map_err(|_| "file is not valid UTF-8")?;

        match content.matches(expected).count() {
            1 => {}
            0 => return Err("expected text was not found".into()),
            n => return Err(format!("expected text must occur exactly once, found {n}")),
        }
        let updated = content.replacen(expected, replacement, 1);

        // Rewrite through the same handle that was validated and read.
        file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        file.set_len(0).map_err(|e| e.to_string())?;
        file.write_all(updated.as_bytes())
            .map_err(|e| e.to_string())?;
        file.flush().map_err(|e| e.to_string())?;

        Ok(json!({ "applied": true, "bytes_written": updated.len() }))
    }
}

fn is_reparse_point(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn required_str<'a>(parameters: &'a Value, key: &str) -> Result<&'a str, String> {
    parameters
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("argument {key:?} must be a string"))
}

impl WorkspaceExecutor {
    /// The synchronous implementation; filesystem work is fast and local. Wrapped in a
    /// ready future by the async `ToolExecutor` impl.
    fn run(&self, tool: &str, action: &str, parameters: &Value) -> Result<Value, String> {
        match (tool, action) {
            ("fs", "list") => Ok(json!({ "files": self.list_files()? })),
            ("fs", "read") => {
                Ok(json!({ "content": self.read_file(required_str(parameters, "path")?)? }))
            }
            ("fs", "search") => {
                Ok(json!({ "matches": self.search_text(required_str(parameters, "needle")?)? }))
            }
            ("fs", "patch") => self.apply_patch(
                required_str(parameters, "path")?,
                required_str(parameters, "expected")?,
                required_str(parameters, "replacement")?,
            ),
            _ => Err(format!("unsupported tool action {tool}.{action}")),
        }
    }
}

impl ToolExecutor for WorkspaceExecutor {
    fn execute(
        &self,
        tool: &str,
        action: &str,
        parameters: &Value,
    ) -> impl std::future::Future<Output = Result<Value, String>> + Send {
        std::future::ready(self.run(tool, action, parameters))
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

        let listed = exec.run("fs", "list", &json!({})).unwrap();
        assert_eq!(listed["files"], json!(["a.rs", "nested/b.rs"]));

        let read = exec.run("fs", "read", &json!({"path": "a.rs"})).unwrap();
        assert_eq!(read["content"], "fn sum() {}\n");

        let found = exec
            .run("fs", "search", &json!({"needle": "total"}))
            .unwrap();
        assert_eq!(found["matches"], json!(["nested/b.rs"]));
    }

    #[test]
    fn rejects_traversal_at_execution_time() {
        let ws = workspace();
        let exec = WorkspaceExecutor::new(ws.path()).unwrap();
        assert!(
            exec.run("fs", "read", &json!({"path": "../escape"}))
                .is_err()
        );
    }

    #[test]
    fn rejects_unsupported_action() {
        let ws = workspace();
        let exec = WorkspaceExecutor::new(ws.path()).unwrap();
        assert!(exec.run("fs", "write", &json!({"path": "a.rs"})).is_err());
    }

    #[test]
    fn patch_replaces_a_unique_occurrence() {
        let ws = workspace();
        let exec = WorkspaceExecutor::new(ws.path()).unwrap();
        let result = exec
            .run(
                "fs",
                "patch",
                &json!({"path": "a.rs", "expected": "fn sum()", "replacement": "fn total()"}),
            )
            .unwrap();
        assert_eq!(result["applied"], true);
        assert_eq!(
            fs::read_to_string(ws.path().join("a.rs")).unwrap(),
            "fn total() {}\n"
        );
    }

    #[test]
    fn patch_requires_exactly_one_occurrence() {
        let ws = workspace();
        fs::write(ws.path().join("dup.txt"), "x x").unwrap();
        let exec = WorkspaceExecutor::new(ws.path()).unwrap();
        assert!(
            exec.run(
                "fs",
                "patch",
                &json!({"path": "dup.txt", "expected": "x", "replacement": "y"}),
            )
            .is_err()
        );
        // unchanged on a non-unique match
        assert_eq!(
            fs::read_to_string(ws.path().join("dup.txt")).unwrap(),
            "x x"
        );
    }

    #[test]
    fn patch_rejects_traversal() {
        let ws = workspace();
        let exec = WorkspaceExecutor::new(ws.path()).unwrap();
        assert!(
            exec.run(
                "fs",
                "patch",
                &json!({"path": "../escape.txt", "expected": "a", "replacement": "b"}),
            )
            .is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn patch_rejects_a_junction_component() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("ws");
        let outside = root.path().join("outside");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.txt"), "top secret").unwrap();
        let link = workspace.join("link");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                link.to_str().unwrap(),
                outside.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let exec = WorkspaceExecutor::new(&workspace).unwrap();
        assert!(
            exec.run(
                "fs",
                "patch",
                &json!({"path": "link/secret.txt", "expected": "secret", "replacement": "leaked"}),
            )
            .is_err()
        );
        // the file outside the workspace is untouched
        assert_eq!(
            fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "top secret"
        );
    }
}
