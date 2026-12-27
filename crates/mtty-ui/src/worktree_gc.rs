//! Background-safe Worktree storage maintenance & GC (mtty P1 track).
//!
//! Scans linked Git worktrees, measures disk footprint, checks active session
//! ownership, dirty working-tree state, and branch merge status, and produces
//! a preview-first cleanup plan that protects active, dirty, and unmerged
//! worktrees by default.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Maximum directory entries traversed per worktree when estimating disk usage
/// so gigantic `node_modules` / `target` trees never stall scanning.
const MAX_STAT_ENTRIES: usize = 25_000;

/// Why a worktree is protected from default cleanup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProtectionReason {
    MainCheckout,
    ActiveSession,
    DirtyWorkingTree,
    UnmergedBranch,
}

/// Inspection summary for one Git worktree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeAudit {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head_sha: Option<String>,
    pub is_main: bool,
    pub active_session: bool,
    pub dirty: bool,
    pub merged_into_base: bool,
    pub bytes: u64,
    pub size_truncated: bool,
    pub protections: Vec<ProtectionReason>,
}

impl WorktreeAudit {
    pub fn safe_to_prune(&self) -> bool {
        self.protections.is_empty()
    }
}

/// Result of a preview-first worktree GC scan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcPlan {
    pub repo_root: PathBuf,
    pub base_branch: String,
    pub worktrees: Vec<WorktreeAudit>,
    pub reclaimable_bytes: u64,
}

impl GcPlan {
    pub fn prunable(&self) -> Vec<&WorktreeAudit> {
        self.worktrees
            .iter()
            .filter(|w| w.safe_to_prune())
            .collect()
    }
}

/// Summary of one GC execution pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GcResult {
    pub removed: Vec<PathBuf>,
    pub skipped_protected: Vec<(PathBuf, Vec<ProtectionReason>)>,
    pub errors: Vec<String>,
    pub reclaimed_bytes: u64,
}

/// Scan all worktrees belonging to `repo_root` without modifying anything.
pub fn scan_worktrees(
    repo_root: &Path,
    active_session_dirs: &HashSet<PathBuf>,
    base_branch: Option<&str>,
) -> Result<GcPlan, String> {
    let top = git_stdout(repo_root, &["rev-parse", "--show-toplevel"])?;
    let top_path = canonical_or_self(Path::new(top.trim()));
    let base = base_branch
        .map(str::to_owned)
        .unwrap_or_else(|| detect_base_branch(&top_path));

    let porcelain = git_stdout(&top_path, &["worktree", "list", "--porcelain"])?;
    let raw = parse_worktree_porcelain(&porcelain);
    let active_canonical: HashSet<PathBuf> = active_session_dirs
        .iter()
        .map(|p| canonical_or_self(p))
        .collect();

    let mut worktrees = Vec::new();
    let mut reclaimable_bytes = 0u64;

    for (index, entry) in raw.into_iter().enumerate() {
        let canon = canonical_or_self(&entry.path);
        let is_main = index == 0 || canon == top_path;
        let active_session = active_canonical
            .iter()
            .any(|active| active == &canon || active.starts_with(&canon));
        let dirty = if entry.path.is_dir() {
            git_stdout(&entry.path, &["status", "--porcelain"])
                .map(|out| !out.trim().is_empty())
                .unwrap_or(true)
        } else {
            false
        };
        let merged_into_base = if is_main {
            true
        } else if let Some(sha) = entry.head_sha.as_deref() {
            is_ancestor(&top_path, sha, &base)
        } else {
            false
        };
        let (bytes, size_truncated) = if is_main || !entry.path.is_dir() {
            (0, false)
        } else {
            estimate_dir_bytes(&entry.path, MAX_STAT_ENTRIES)
        };

        let mut protections = Vec::new();
        if is_main {
            protections.push(ProtectionReason::MainCheckout);
        }
        if active_session {
            protections.push(ProtectionReason::ActiveSession);
        }
        if dirty {
            protections.push(ProtectionReason::DirtyWorkingTree);
        }
        if !merged_into_base {
            protections.push(ProtectionReason::UnmergedBranch);
        }

        if protections.is_empty() {
            reclaimable_bytes = reclaimable_bytes.saturating_add(bytes);
        }

        worktrees.push(WorktreeAudit {
            path: entry.path,
            branch: entry.branch,
            head_sha: entry.head_sha,
            is_main,
            active_session,
            dirty,
            merged_into_base,
            bytes,
            size_truncated,
            protections,
        });
    }

    Ok(GcPlan {
        repo_root: top_path,
        base_branch: base,
        worktrees,
        reclaimable_bytes,
    })
}

/// Prune selected worktrees (or all safe-to-prune worktrees when `targets` is
/// empty). Active sessions and the main checkout are NEVER removed; dirty and
/// unmerged worktrees are protected unless `force_unprotected` is explicitly true.
pub fn prune_worktrees(plan: &GcPlan, targets: &[PathBuf], force_unprotected: bool) -> GcResult {
    let target_set: HashSet<PathBuf> = targets.iter().map(|p| canonical_or_self(p)).collect();
    let mut removed = Vec::new();
    let mut skipped_protected = Vec::new();
    let mut errors = Vec::new();
    let mut reclaimed_bytes = 0u64;

    for wt in &plan.worktrees {
        let canon = canonical_or_self(&wt.path);
        if !target_set.is_empty() && !target_set.contains(&canon) {
            continue;
        }
        if wt.is_main || wt.active_session {
            if !target_set.is_empty() {
                skipped_protected.push((wt.path.clone(), wt.protections.clone()));
            }
            continue;
        }
        if !wt.safe_to_prune() && !force_unprotected {
            skipped_protected.push((wt.path.clone(), wt.protections.clone()));
            continue;
        }

        let path_str = wt.path.to_string_lossy().into_owned();
        let args: Vec<&str> = if force_unprotected {
            vec!["worktree", "remove", "--force", &path_str]
        } else {
            vec!["worktree", "remove", &path_str]
        };
        match git_stdout(&plan.repo_root, &args) {
            Ok(_) => {
                if let Some(branch) = &wt.branch {
                    let delete_flag = if force_unprotected { "-D" } else { "-d" };
                    let _ = git_stdout(&plan.repo_root, &["branch", delete_flag, branch]);
                }
                reclaimed_bytes = reclaimed_bytes.saturating_add(wt.bytes);
                removed.push(wt.path.clone());
            }
            Err(err) => {
                errors.push(format!("{}: {err}", wt.path.display()));
            }
        }
    }

    let _ = git_stdout(&plan.repo_root, &["worktree", "prune"]);

    GcResult {
        removed,
        skipped_protected,
        errors,
        reclaimed_bytes,
    }
}

struct RawWorktree {
    path: PathBuf,
    head_sha: Option<String>,
    branch: Option<String>,
}

fn parse_worktree_porcelain(output: &str) -> Vec<RawWorktree> {
    let mut entries = Vec::new();
    let mut current: Option<RawWorktree> = None;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            continue;
        }
        if let Some(path) = trimmed.strip_prefix("worktree ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some(RawWorktree {
                path: PathBuf::from(path),
                head_sha: None,
                branch: None,
            });
        } else if let Some(sha) = trimmed.strip_prefix("HEAD ") {
            if let Some(entry) = current.as_mut() {
                entry.head_sha = Some(sha.to_owned());
            }
        } else if let Some(branch_ref) = trimmed.strip_prefix("branch ") {
            if let Some(entry) = current.as_mut() {
                let short = branch_ref
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch_ref)
                    .to_owned();
                entry.branch = Some(short);
            }
        }
    }
    if let Some(entry) = current {
        entries.push(entry);
    }
    entries
}

fn detect_base_branch(repo_root: &Path) -> String {
    for candidate in ["main", "master"] {
        if git_stdout(repo_root, &["rev-parse", "--verify", candidate]).is_ok() {
            return candidate.to_owned();
        }
    }
    git_stdout(repo_root, &["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| "HEAD".to_owned())
}

fn is_ancestor(repo_root: &Path, commit: &str, base: &str) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["merge-base", "--is-ancestor", commit, base])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn git_stdout(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git failed to spawn: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn canonical_or_self(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn estimate_dir_bytes(root: &Path, max_entries: usize) -> (u64, bool) {
    let mut stack = vec![root.to_path_buf()];
    let mut bytes = 0u64;
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            visited += 1;
            if visited > max_entries {
                return (bytes, true);
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_file() {
                bytes = bytes.saturating_add(meta.len());
            } else if meta.is_dir() && !meta.file_type().is_symlink() {
                if entry.file_name() == ".git" {
                    continue;
                }
                stack.push(entry.path());
            }
        }
    }
    (bytes, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@local")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@local")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    struct TempGuard(PathBuf);
    impl TempGuard {
        fn new() -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let dir =
                std::env::temp_dir().join(format!("mtty-wt-gc-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn protects_active_dirty_and_unmerged_worktrees_and_prunes_clean_merged_ones() {
        let dir = TempGuard::new();
        let repo = dir.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["config", "core.autocrlf", "false"]);
        fs::write(repo.join("README.md"), "base\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "init"]);

        // 1. Merged & clean worktree (safe to prune).
        let wt_clean = dir.path().join("wt-clean");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/merged",
                wt_clean.to_str().unwrap(),
            ],
        );

        // 2. Dirty worktree (must be protected).
        let wt_dirty = dir.path().join("wt-dirty");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/dirty",
                wt_dirty.to_str().unwrap(),
            ],
        );
        fs::write(wt_dirty.join("uncommitted.txt"), "wip\n").unwrap();

        // 3. Unmerged branch worktree (must be protected).
        let wt_unmerged = dir.path().join("wt-unmerged");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/unmerged",
                wt_unmerged.to_str().unwrap(),
            ],
        );
        fs::write(wt_unmerged.join("feature.txt"), "new commit\n").unwrap();
        git(&wt_unmerged, &["add", "."]);
        git(&wt_unmerged, &["commit", "-m", "unmerged work"]);

        // 4. Active session worktree (must be protected even if merged & clean).
        let wt_active = dir.path().join("wt-active");
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-b",
                "feat/active",
                wt_active.to_str().unwrap(),
            ],
        );

        let mut active = HashSet::new();
        active.insert(wt_active.clone());

        let plan = scan_worktrees(&repo, &active, Some("main")).unwrap();
        assert_eq!(plan.prunable().len(), 1);
        assert_eq!(
            canonical_or_self(&plan.prunable()[0].path),
            canonical_or_self(&wt_clean)
        );

        let res = prune_worktrees(&plan, &[], false);
        assert_eq!(res.removed.len(), 1);
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
        assert!(!wt_clean.exists());
        assert!(wt_dirty.exists());
        assert!(wt_unmerged.exists());
        assert!(wt_active.exists());
    }
}
