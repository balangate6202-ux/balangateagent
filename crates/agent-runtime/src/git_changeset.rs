//! Git-aware change set for agent edits. Per the design spec, before modifying a Git
//! worktree the agent records the base revision; it can then present the diff, list
//! changed files, compare against the base, and discard the uncommitted change set.
//! Automatic commits are intentionally not performed here — committing stays opt-in.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};

/// A change set anchored to the worktree's revision at the moment edits began.
#[derive(Debug, Clone)]
pub struct GitChangeSet {
    workspace: PathBuf,
    base_revision: String,
}

impl GitChangeSet {
    /// Record the current `HEAD` of the worktree as the change set's base.
    pub fn record(workspace: impl AsRef<Path>) -> Result<Self> {
        let workspace = workspace.as_ref().to_path_buf();
        let base_revision = run_git(&workspace, &["rev-parse", "HEAD"])?
            .trim()
            .to_owned();
        Ok(Self {
            workspace,
            base_revision,
        })
    }

    pub fn base_revision(&self) -> &str {
        &self.base_revision
    }

    /// The diff of tracked, uncommitted edits in the worktree.
    pub fn diff(&self) -> Result<String> {
        run_git(&self.workspace, &["diff"])
    }

    /// Repo-relative paths of files changed since the base (any status).
    pub fn changed_files(&self) -> Result<Vec<String>> {
        let porcelain = run_git(&self.workspace, &["status", "--porcelain"])?;
        Ok(porcelain
            .lines()
            .filter_map(|line| line.get(3..).map(str::to_owned))
            .collect())
    }

    /// The diff from the recorded base revision to the current worktree, including
    /// changes that were committed after the base.
    pub fn diff_since_base(&self) -> Result<String> {
        run_git(&self.workspace, &["diff", &self.base_revision])
    }

    /// Discard the uncommitted change set, restoring tracked files to the base.
    pub fn discard(&self) -> Result<()> {
        run_git(&self.workspace, &["checkout", "--", "."])?;
        Ok(())
    }
}

fn run_git(workspace: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()?;
    if !output.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn git(workspace: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(workspace)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        git(path, &["init", "-q"]);
        git(path, &["config", "user.email", "test@example.test"]);
        git(path, &["config", "user.name", "test"]);
        // Keep LF on checkout so assertions are line-ending independent on Windows.
        git(path, &["config", "core.autocrlf", "false"]);
        fs::write(path.join("lib.rs"), "pub fn sum() {}\n").unwrap();
        git(path, &["add", "."]);
        git(path, &["commit", "-q", "-m", "base"]);
        dir
    }

    #[test]
    fn records_base_and_reports_a_tracked_edit() {
        let repo = repo();
        let changeset = GitChangeSet::record(repo.path()).unwrap();
        assert_eq!(changeset.base_revision().len(), 40);

        fs::write(repo.path().join("lib.rs"), "pub fn total() {}\n").unwrap();
        assert!(changeset.diff().unwrap().contains("total"));
        assert_eq!(
            changeset.changed_files().unwrap(),
            vec!["lib.rs".to_string()]
        );
    }

    #[test]
    fn discard_restores_the_worktree_to_base() {
        let repo = repo();
        let changeset = GitChangeSet::record(repo.path()).unwrap();
        fs::write(repo.path().join("lib.rs"), "pub fn total() {}\n").unwrap();

        changeset.discard().unwrap();

        assert_eq!(
            fs::read_to_string(repo.path().join("lib.rs")).unwrap(),
            "pub fn sum() {}\n"
        );
        assert!(changeset.diff().unwrap().is_empty());
    }

    #[test]
    fn diff_since_base_includes_a_post_base_commit() {
        let repo = repo();
        let changeset = GitChangeSet::record(repo.path()).unwrap();
        fs::write(repo.path().join("lib.rs"), "pub fn total() {}\n").unwrap();
        git(repo.path(), &["commit", "-aqm", "edit"]);

        // Working tree is clean (committed), but the change is visible from the base.
        assert!(changeset.diff().unwrap().is_empty());
        assert!(changeset.diff_since_base().unwrap().contains("total"));
    }
}
