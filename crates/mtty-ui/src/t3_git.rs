//! T3-style Git workflow actions, isolated worktree management, and
//! Git-backed workspace checkpoints (`refs/mtty/checkpoints/*`).
//!
//! Checkpoints are stored as ordinary local Git refs using a temporary
//! `GIT_INDEX_FILE` so they capture both tracked and untracked files without
//! ever modifying the user's real index, commit history, or working tree.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const CHECKPOINT_PREFIX: &str = "refs/mtty/checkpoints/";
const PRE_REVERT_REF: &str = "refs/mtty/checkpoints/pre-revert";
const MAX_CHECKPOINTS: usize = 24;
const DIFF_PREVIEW_LIMIT: usize = 128 * 1024;
static SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub status: String,
    pub staged: bool,
    pub unstaged: bool,
    pub untracked: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
    pub head: String,
    pub is_main: bool,
    pub is_current: bool,
    pub is_task: bool,
    pub task_name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checkpoint {
    pub ref_name: String,
    pub short_oid: String,
    pub created_unix: i64,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusSnapshot {
    pub repo_root: PathBuf,
    pub common_root: PathBuf,
    pub branch: String,
    pub upstream: Option<String>,
    pub ahead: usize,
    pub behind: usize,
    pub files: Vec<ChangedFile>,
    pub additions: usize,
    pub deletions: usize,
    pub branches: Vec<String>,
    pub worktrees: Vec<WorktreeInfo>,
    pub checkpoints: Vec<Checkpoint>,
    pub can_unrevert: bool,
    pub stash_count: usize,
}

fn git_raw(dir: &Path, args: &[&str], extra_env: &[(&str, &Path)]) -> Result<Vec<u8>, String> {
    let mut cmd = mtty_platform::background_command("git");
    cmd.arg("-C").arg(dir).args(args);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let out = cmd.output().map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        let msg = err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("git command failed")
            .trim();
        Err(msg.to_string())
    }
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let bytes = git_raw(dir, args, &[])?;
    Ok(String::from_utf8_lossy(&bytes)
        .trim_end_matches(['\r', '\n'])
        .to_string())
}

fn git_env(dir: &Path, args: &[&str], env: &[(&str, &Path)]) -> Result<String, String> {
    let bytes = git_raw(dir, args, env)?;
    Ok(String::from_utf8_lossy(&bytes)
        .trim_end_matches(['\r', '\n'])
        .to_string())
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Load a full T3 Git status, branch, worktree, and checkpoint snapshot for `cwd`.
pub fn load_snapshot(cwd: &Path) -> Result<StatusSnapshot, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let common_root = crate::tasks::repo_root(&top).unwrap_or_else(|_| top.clone());

    let branch = git(&top, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|b| !b.is_empty() && b != "HEAD")
        .or_else(|| {
            git(&top, &["rev-parse", "--short", "HEAD"])
                .ok()
                .map(|s| format!("detached@{s}"))
        })
        .unwrap_or_else(|| "HEAD".into());

    let upstream = git(
        &top,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .ok()
    .filter(|u| !u.is_empty());

    let (ahead, behind) = if upstream.is_some() {
        git(
            &top,
            &["rev-list", "--left-right", "--count", "@{u}...HEAD"],
        )
        .ok()
        .and_then(|s| {
            let mut parts = s.split_whitespace();
            let b = parts.next()?.parse::<usize>().ok()?;
            let a = parts.next()?.parse::<usize>().ok()?;
            Some((a, b))
        })
        .unwrap_or((0, 0))
    } else {
        (0, 0)
    };

    let porcelain = git(&top, &["status", "--porcelain=v1", "-uall"]).unwrap_or_default();
    let files = parse_porcelain(&porcelain);

    let (additions, deletions) = git(&top, &["diff", "--numstat", "HEAD"])
        .or_else(|_| git(&top, &["diff", "--numstat"]))
        .map(|s| parse_numstat(&s))
        .unwrap_or((0, 0));

    let mut branches: Vec<String> = git(
        &top,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .unwrap_or_default()
    .lines()
    .map(str::trim)
    .filter(|s| !s.is_empty())
    .map(str::to_string)
    .collect();
    branches.sort();
    if let Some(pos) = branches.iter().position(|b| b == &branch) {
        let cur = branches.remove(pos);
        branches.insert(0, cur);
    }

    let worktrees = list_worktrees(&top, &common_root);
    let (checkpoints, can_unrevert) = list_checkpoints(&top);
    let stash_count = git(&top, &["stash", "list"])
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);

    Ok(StatusSnapshot {
        repo_root: top,
        common_root,
        branch,
        upstream,
        ahead,
        behind,
        files,
        additions,
        deletions,
        branches,
        worktrees,
        checkpoints,
        can_unrevert,
        stash_count,
    })
}

fn parse_porcelain(text: &str) -> Vec<ChangedFile> {
    let mut out = Vec::new();
    for line in text.lines() {
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let mut path = line[3..].trim().to_string();
        if let Some((_, rhs)) = path.split_once(" -> ") {
            path = rhs.to_string();
        }
        let untracked = x == '?' && y == '?';
        let staged = !untracked && x != ' ';
        let unstaged = !untracked && y != ' ';
        let status = if untracked {
            "??".to_string()
        } else {
            format!("{x}{y}").trim().to_string()
        };
        out.push(ChangedFile {
            path,
            status,
            staged,
            unstaged,
            untracked,
        });
    }
    out
}

fn parse_numstat(text: &str) -> (usize, usize) {
    let mut add = 0usize;
    let mut del = 0usize;
    for line in text.lines() {
        let mut parts = line.split('\t');
        if let (Some(a), Some(d)) = (parts.next(), parts.next()) {
            if let Ok(n) = a.parse::<usize>() {
                add = add.saturating_add(n);
            }
            if let Ok(n) = d.parse::<usize>() {
                del = del.saturating_add(n);
            }
        }
    }
    (add, del)
}

fn list_worktrees(current_root: &Path, common_root: &Path) -> Vec<WorktreeInfo> {
    let Ok(porcelain) = git(common_root, &["worktree", "list", "--porcelain"]) else {
        return Vec::new();
    };
    let cur_canon = canonical(current_root);
    let main_canon = canonical(common_root);
    let mut out = Vec::new();
    let mut path: Option<PathBuf> = None;
    let mut head = String::new();
    let mut branch = String::new();
    for line in porcelain.lines().chain(std::iter::once("")) {
        if let Some(p) = line.strip_prefix("worktree ") {
            path = Some(PathBuf::from(p));
            head.clear();
            branch.clear();
        } else if let Some(h) = line.strip_prefix("HEAD ") {
            head = h.chars().take(7).collect();
        } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
            branch = b.to_string();
        } else if line == "detached" {
            branch = format!("detached@{head}");
        } else if line.is_empty() {
            if let Some(p) = path.take() {
                let p_canon = canonical(&p);
                let is_main = p_canon == main_canon;
                let is_current = p_canon == cur_canon;
                let task_name = branch
                    .strip_prefix(crate::tasks::BRANCH_PREFIX)
                    .map(str::to_string);
                let is_task = task_name.is_some();
                out.push(WorktreeInfo {
                    path: p,
                    branch: if branch.is_empty() {
                        head.clone()
                    } else {
                        branch.clone()
                    },
                    head: head.clone(),
                    is_main,
                    is_current,
                    is_task,
                    task_name,
                });
            }
        }
    }
    out
}

/// Preview unified diff for a single changed or untracked file.
pub fn file_diff(cwd: &Path, path: &str, untracked: bool) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    if untracked {
        let full = top.join(path);
        let bytes = std::fs::read(&full).map_err(|e| format!("read {path}: {e}"))?;
        let text = String::from_utf8_lossy(&bytes);
        let mut out = format!("--- /dev/null\n+++ b/{path}\n");
        for line in text.lines() {
            out.push('+');
            out.push_str(line);
            out.push('\n');
            if out.len() >= DIFF_PREVIEW_LIMIT {
                out.push_str("\n… (truncated)\n");
                break;
            }
        }
        return Ok(out);
    }
    let mut patch = git(&top, &["diff", "HEAD", "--", path]).unwrap_or_default();
    if patch.is_empty() {
        patch = git(&top, &["diff", "--", path]).unwrap_or_default();
    }
    if patch.is_empty() {
        patch = git(&top, &["diff", "--cached", "--", path]).unwrap_or_default();
    }
    Ok(truncate_diff(patch))
}

fn truncate_diff(mut text: String) -> String {
    if text.len() > DIFF_PREVIEW_LIMIT {
        let mut end = DIFF_PREVIEW_LIMIT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n… (truncated)\n");
    }
    text
}

pub fn stage_all(cwd: &Path) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["add", "-A"])?;
    Ok("Staged all changes".into())
}

pub fn stage_file(cwd: &Path, path: &str) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["add", "--", path])?;
    Ok(format!("Staged {path}"))
}

pub fn unstage_file(cwd: &Path, path: &str) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["reset", "HEAD", "--", path])?;
    Ok(format!("Unstaged {path}"))
}

pub fn commit(cwd: &Path, message: &str, stage_all_first: bool) -> Result<String, String> {
    let msg = message.trim();
    if msg.is_empty() {
        return Err("commit message cannot be empty".into());
    }
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    if stage_all_first {
        git(&top, &["add", "-A"])?;
    }
    git(&top, &["commit", "-m", msg])?;
    git(&top, &["log", "-1", "--format=%h %s"])
}

pub fn push(cwd: &Path) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let has_upstream = git(
        &top,
        &["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"],
    )
    .is_ok();
    if has_upstream {
        git(&top, &["push"])?;
        Ok("Pushed to upstream".into())
    } else {
        let branch = git(&top, &["rev-parse", "--abbrev-ref", "HEAD"])?;
        if branch == "HEAD" {
            return Err("cannot push detached HEAD".into());
        }
        git(&top, &["push", "-u", "origin", &branch])?;
        Ok(format!("Pushed branch {branch} to origin"))
    }
}

pub fn pull(cwd: &Path) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let out = git(&top, &["pull", "--rebase", "--autostash"])?;
    Ok(if out.is_empty() {
        "Pulled latest changes".into()
    } else {
        out.lines().last().unwrap_or("Pulled").to_string()
    })
}

pub fn commit_and_push(cwd: &Path, message: &str, stage_all_first: bool) -> Result<String, String> {
    let summary = commit(cwd, message, stage_all_first)?;
    push(cwd)?;
    Ok(format!("Committed & pushed: {summary}"))
}

pub fn create_pr(cwd: &Path, title: &str) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let mut cmd = mtty_platform::background_command("gh");
    cmd.current_dir(&top).args(["pr", "create", "--fill"]);
    let trimmed = title.trim();
    if !trimmed.is_empty() {
        cmd.args(["--title", trimmed]);
    }
    let out = cmd
        .output()
        .map_err(|e| format!("gh CLI unavailable ({e}); install GitHub CLI to create PRs"))?;
    if out.status.success() {
        let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok(if url.is_empty() {
            "Pull request created".into()
        } else {
            url
        })
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("gh pr create failed")
            .trim()
            .to_string())
    }
}

pub fn checkout_branch(cwd: &Path, branch: &str) -> Result<String, String> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err("branch name cannot be empty".into());
    }
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["checkout", branch])?;
    Ok(format!("Switched to {branch}"))
}

pub fn create_branch(cwd: &Path, name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("branch name cannot be empty".into());
    }
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["check-ref-format", "--branch", name])
        .map_err(|_| format!("invalid branch name: {name}"))?;
    git(&top, &["checkout", "-b", name])?;
    Ok(format!("Created & switched to {name}"))
}

pub fn stash_save(cwd: &Path, label: &str) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let trimmed = label.trim();
    if trimmed.is_empty() {
        git(&top, &["stash", "push", "-u"])?;
    } else {
        git(&top, &["stash", "push", "-u", "-m", trimmed])?;
    }
    Ok("Stashed working changes".into())
}

pub fn stash_pop(cwd: &Path) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["stash", "pop"])?;
    Ok("Restored latest stash".into())
}

pub fn remove_worktree(
    cwd: &Path,
    worktree_path: &Path,
    branch: Option<&str>,
) -> Result<String, String> {
    let root = crate::tasks::repo_root(cwd)?;
    if canonical(&root) == canonical(worktree_path) {
        return Err("cannot remove the main repository worktree".into());
    }
    git(
        &root,
        &[
            "worktree",
            "remove",
            "--force",
            &worktree_path.to_string_lossy(),
        ],
    )?;
    if let Some(b) = branch {
        if b.starts_with(crate::tasks::BRANCH_PREFIX) {
            let _ = git(&root, &["branch", "-D", b]);
            let _ = git(
                &root,
                &["config", "--unset", &format!("branch.{b}.mttyBase")],
            );
        }
    }
    Ok(format!(
        "Removed worktree {}",
        worktree_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("worktree")
    ))
}

/// Snapshot the entire working tree (tracked + non-ignored untracked files)
/// into a tree OID using an isolated temporary index file.
fn capture_working_tree(top: &Path) -> Result<String, String> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_index = std::env::temp_dir().join(format!("mtty-cp-idx-{}-{n}", std::process::id()));
    let _ = std::fs::remove_file(&tmp_index);

    // Seed from the real index if present so unchanged files reuse stat cache.
    if let Ok(real_idx) = git(top, &["rev-parse", "--git-path", "index"]) {
        let src = if Path::new(&real_idx).is_absolute() {
            PathBuf::from(real_idx)
        } else {
            top.join(real_idx)
        };
        if src.is_file() {
            let _ = std::fs::copy(&src, &tmp_index);
        }
    }

    let env = [("GIT_INDEX_FILE", tmp_index.as_path())];
    let result = (|| {
        git_env(top, &["add", "-A"], &env)?;
        git_env(top, &["write-tree"], &env)
    })();
    let _ = std::fs::remove_file(&tmp_index);
    result
}

fn save_checkpoint_ref(top: &Path, ref_name: &str, label: &str) -> Result<Checkpoint, String> {
    let tree = capture_working_tree(top)?;
    let head = git(top, &["rev-parse", "--verify", "HEAD"]).ok();
    let oid = if let Some(parent) = head.as_deref() {
        git(top, &["commit-tree", &tree, "-p", parent, "-m", label])?
    } else {
        git(top, &["commit-tree", &tree, "-m", label])?
    };
    git(top, &["update-ref", ref_name, &oid])?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    Ok(Checkpoint {
        ref_name: ref_name.to_string(),
        short_oid: oid.chars().take(7).collect(),
        created_unix: now,
        label: label.to_string(),
    })
}

/// Create a new workspace checkpoint in `refs/mtty/checkpoints/*`.
pub fn create_checkpoint(cwd: &Path, label: &str) -> Result<Checkpoint, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let ref_name = format!("{CHECKPOINT_PREFIX}{now_ms}-{seq}");
    let clean_label = if label.trim().is_empty() {
        "Workspace checkpoint"
    } else {
        label.trim()
    };
    let cp = save_checkpoint_ref(&top, &ref_name, clean_label)?;
    prune_checkpoints(&top);
    Ok(cp)
}

fn prune_checkpoints(top: &Path) {
    let (list, _) = list_checkpoints(top);
    if list.len() <= MAX_CHECKPOINTS {
        return;
    }
    for old in &list[MAX_CHECKPOINTS..] {
        let _ = git(top, &["update-ref", "-d", &old.ref_name]);
    }
}

/// List local checkpoints (newest first) and whether a `pre-revert` safety
/// snapshot is available for Unrevert.
pub fn list_checkpoints(top: &Path) -> (Vec<Checkpoint>, bool) {
    let Ok(raw) = git(
        top,
        &[
            "for-each-ref",
            "--sort=-creatordate",
            "--format=%(refname)\t%(objectname:short)\t%(creatordate:unix)\t%(subject)",
            CHECKPOINT_PREFIX,
        ],
    ) else {
        return (Vec::new(), false);
    };
    let mut out = Vec::new();
    let mut can_unrevert = false;
    for line in raw.lines() {
        let mut parts = line.splitn(4, '\t');
        let (Some(ref_name), Some(short_oid), Some(ts), Some(label)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if ref_name == PRE_REVERT_REF {
            can_unrevert = true;
            continue;
        }
        out.push(Checkpoint {
            ref_name: ref_name.to_string(),
            short_oid: short_oid.to_string(),
            created_unix: ts.parse::<i64>().unwrap_or(0),
            label: label.to_string(),
        });
    }
    (out, can_unrevert)
}

/// Diff between a saved checkpoint and the current working tree (including
/// untracked files).
pub fn checkpoint_diff(cwd: &Path, ref_name: &str) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    let current_tree = capture_working_tree(&top)?;
    let diff = git(&top, &["diff", ref_name, &current_tree])?;
    if diff.is_empty() {
        Ok("No differences from current working tree.".into())
    } else {
        Ok(truncate_diff(diff))
    }
}

fn tree_paths(top: &Path, rev: &str) -> Result<BTreeSet<String>, String> {
    let raw = git(top, &["ls-tree", "-r", "--name-only", rev])?;
    Ok(raw
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

fn apply_tree_to_worktree(top: &Path, target_ref: &str) -> Result<(), String> {
    let current_tree = capture_working_tree(top)?;
    let current_files = tree_paths(top, &current_tree)?;
    let target_files = tree_paths(top, target_ref)?;

    // Remove files that exist now but did not exist in the target checkpoint.
    for extra in current_files.difference(&target_files) {
        if extra.starts_with(".worktrees/") || extra == ".git" || extra.starts_with(".git/") {
            continue;
        }
        let full = top.join(extra);
        let _ = std::fs::remove_file(&full);
    }

    // Checkout every file from the checkpoint tree into the working tree.
    if !target_files.is_empty() {
        git(top, &["checkout", target_ref, "--", "."])?;
    }
    // Reset index back to HEAD so staged state is clean relative to HEAD while
    // the working tree holds the exact checkpoint files.
    let _ = git(top, &["reset", "--quiet", "HEAD"]);
    Ok(())
}

/// Revert the working tree to `ref_name`, saving a `pre-revert` safety
/// snapshot first so [`unrevert_checkpoint`] can restore the prior state.
pub fn revert_to_checkpoint(cwd: &Path, ref_name: &str) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    save_checkpoint_ref(&top, PRE_REVERT_REF, "Before revert")?;
    apply_tree_to_worktree(&top, ref_name)?;
    Ok("Reverted working tree to checkpoint (Unrevert available)".into())
}

/// Restore the working tree to the state saved right before the last revert.
pub fn unrevert_checkpoint(cwd: &Path) -> Result<String, String> {
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["rev-parse", "--verify", PRE_REVERT_REF])
        .map_err(|_| "no previous revert to undo".to_string())?;
    apply_tree_to_worktree(&top, PRE_REVERT_REF)?;
    let _ = git(&top, &["update-ref", "-d", PRE_REVERT_REF]);
    Ok("Restored working tree to pre-revert state".into())
}

pub fn delete_checkpoint(cwd: &Path, ref_name: &str) -> Result<String, String> {
    if !ref_name.starts_with(CHECKPOINT_PREFIX) {
        return Err("invalid checkpoint ref".into());
    }
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    git(&top, &["update-ref", "-d", ref_name])?;
    Ok("Deleted checkpoint".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_repo() -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mtty-t3-git-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.email", "t3@example.com"],
            &["config", "user.name", "t3"],
            &["config", "commit.gpgsign", "false"],
            &["config", "core.autocrlf", "false"],
        ] {
            git(&dir, args).unwrap();
        }
        std::fs::write(dir.join("hello.txt"), "v1\n").unwrap();
        git(&dir, &["add", "."]).unwrap();
        git(&dir, &["commit", "-q", "-m", "initial"]).unwrap();
        dir
    }

    #[test]
    fn snapshot_reports_branch_changes_and_branches() {
        let dir = temp_repo();
        std::fs::write(dir.join("hello.txt"), "v1\nv2\n").unwrap();
        std::fs::write(dir.join("new.txt"), "untracked\n").unwrap();

        let snap = load_snapshot(&dir).unwrap();
        assert_eq!(snap.branch, "main");
        assert_eq!(snap.files.len(), 2);
        assert!(snap
            .files
            .iter()
            .any(|f| f.path == "hello.txt" && f.unstaged));
        assert!(snap
            .files
            .iter()
            .any(|f| f.path == "new.txt" && f.untracked));
        assert!(snap.additions >= 1);
        assert!(snap.branches.contains(&"main".to_string()));
        assert!(!snap.worktrees.is_empty());

        let diff = file_diff(&dir, "new.txt", true).unwrap();
        assert!(diff.contains("+untracked"));

        create_branch(&dir, "feat/demo").unwrap();
        let snap2 = load_snapshot(&dir).unwrap();
        assert_eq!(snap2.branch, "feat/demo");
        assert!(snap2.branches.contains(&"feat/demo".to_string()));

        commit(&dir, "feat: update hello", true).unwrap();
        let snap3 = load_snapshot(&dir).unwrap();
        assert!(snap3.files.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoints_snapshot_preview_revert_and_unrevert() {
        let dir = temp_repo();
        std::fs::write(dir.join("hello.txt"), "checkpoint-1\n").unwrap();
        let cp = create_checkpoint(&dir, "Before agent edit").unwrap();

        // Simulate agent editing tracked file and creating a new untracked file.
        std::fs::write(dir.join("hello.txt"), "agent-edit\n").unwrap();
        std::fs::write(dir.join("extra.txt"), "added-later\n").unwrap();

        let preview = checkpoint_diff(&dir, &cp.ref_name).unwrap();
        assert!(preview.contains("-checkpoint-1"));
        assert!(preview.contains("+agent-edit"));
        assert!(preview.contains("+added-later"));

        revert_to_checkpoint(&dir, &cp.ref_name).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("hello.txt")).unwrap(),
            "checkpoint-1\n"
        );
        assert!(!dir.join("extra.txt").exists());

        let snap_after_revert = load_snapshot(&dir).unwrap();
        assert!(snap_after_revert.can_unrevert);
        assert_eq!(snap_after_revert.checkpoints.len(), 1);

        unrevert_checkpoint(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("hello.txt")).unwrap(),
            "agent-edit\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("extra.txt")).unwrap(),
            "added-later\n"
        );
        assert!(!load_snapshot(&dir).unwrap().can_unrevert);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
