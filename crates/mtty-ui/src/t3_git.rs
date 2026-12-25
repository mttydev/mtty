//! T3-style Git workflow actions, isolated worktree management, and
//! Git-backed workspace checkpoints (`refs/worktree/mtty/checkpoints/*`).
//!
//! Checkpoints are stored as ordinary local Git refs using a temporary
//! `GIT_INDEX_FILE` so they capture both tracked and untracked files without
//! ever modifying the user's real index, commit history, or working tree.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const CHECKPOINT_PREFIX: &str = "refs/worktree/mtty/checkpoints/";
const PRE_REVERT_REF: &str = "refs/worktree/mtty/checkpoints/pre-revert";
const MAX_CHECKPOINTS: usize = 24;
const DIFF_PREVIEW_LIMIT: usize = 128 * 1024;
const MAX_WORKSPACE_FILES: usize = 500;
const MAX_MENTION_RESULTS: usize = 12;
static SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffSide {
    New,
    Old,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Header,
    Hunk,
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffReviewComment {
    pub path: String,
    pub line: Option<usize>,
    pub side: DiffSide,
    pub code_snippet: String,
    pub comment: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MentionKind {
    AllChanges,
    ChangedFile,
    WorkspaceFile,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MentionCandidate {
    pub token: String,
    pub label: String,
    pub kind: MentionKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum GuardrailMode {
    PlanOnly,
    #[default]
    Supervised,
    FullAuto,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalSyncSource {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub detected: bool,
    pub sessions: usize,
    pub synced: usize,
    pub rules: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct ExternalSyncOverview {
    pub auto_startup: bool,
    pub sync_memories: bool,
    pub sources: Vec<ExternalSyncSource>,
}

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
    pub workspace_files: Vec<String>,
}

fn git_raw(dir: &Path, args: &[&str], extra_env: &[(&str, &Path)]) -> Result<Vec<u8>, String> {
    let mut cmd = mtty_platform::background_command("git");
    cmd.args(["-c", "core.quotePath=false"])
        .arg("-C")
        .arg(dir)
        .args(args);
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
    let workspace_files = list_workspace_files(&top);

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
        workspace_files,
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
        use std::io::Read as _;
        let full = top.join(path);
        let file = std::fs::File::open(&full).map_err(|e| format!("read {path}: {e}"))?;
        let mut bytes = Vec::new();
        file.take((DIFF_PREVIEW_LIMIT + 4096) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read {path}: {e}"))?;
        let text = String::from_utf8_lossy(&bytes);
        let total_lines = text.lines().count();
        let mut out = format!("--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{total_lines} @@\n");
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

fn validate_repo_relative_path(path: &str) -> Result<&str, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("file path cannot be empty".into());
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        return Err("refusing to operate on absolute path".into());
    }
    for comp in p.components() {
        match comp {
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(format!("invalid path: {trimmed}"));
            }
            std::path::Component::Normal(seg) if seg == ".git" => {
                return Err("refusing to touch .git directory".into());
            }
            _ => {}
        }
    }
    Ok(trimmed)
}

/// Safely discard unstaged/staged changes for a single file, or remove an
/// untracked file inside the repository root.
pub fn discard_file(cwd: &Path, path: &str, untracked: bool) -> Result<String, String> {
    let rel = validate_repo_relative_path(path)?;
    let top = PathBuf::from(git(cwd, &["rev-parse", "--show-toplevel"])?);
    if untracked {
        if git(&top, &["clean", "-f", "--", rel]).is_err() {
            let full = top.join(rel);
            if full.is_file() {
                std::fs::remove_file(&full).map_err(|e| format!("remove {rel}: {e}"))?;
            }
        }
        return Ok(format!("Discarded untracked file {rel}"));
    }
    let in_head = git(&top, &["cat-file", "-e", &format!("HEAD:{rel}")]).is_ok();
    let _ = git(&top, &["reset", "HEAD", "--", rel]);
    if in_head {
        git(&top, &["checkout", "HEAD", "--", rel])?;
        Ok(format!("Discarded changes in {rel}"))
    } else {
        let full = top.join(rel);
        if full.is_file() {
            std::fs::remove_file(&full).map_err(|e| format!("remove {rel}: {e}"))?;
        }
        Ok(format!("Removed newly added file {rel}"))
    }
}

/// Parse a unified diff into line-numbered rows for inline diff review.
pub fn parse_unified_diff(patch: &str) -> Vec<DiffLine> {
    let mut out = Vec::new();
    let mut old_line: usize = 0;
    let mut new_line: usize = 0;
    let mut in_hunk = false;

    for raw in patch.lines() {
        if raw.starts_with("@@") {
            if let Some((o, n)) = parse_hunk_header(raw) {
                old_line = o;
                new_line = n;
                in_hunk = true;
            }
            out.push(DiffLine {
                kind: DiffLineKind::Hunk,
                old_line: None,
                new_line: None,
                text: raw.to_string(),
            });
        } else if raw.starts_with("diff --git ")
            || raw.starts_with("index ")
            || raw.starts_with("--- ")
            || raw.starts_with("+++ ")
            || raw.starts_with("new file mode")
            || raw.starts_with("deleted file mode")
        {
            in_hunk = false;
            out.push(DiffLine {
                kind: DiffLineKind::Header,
                old_line: None,
                new_line: None,
                text: raw.to_string(),
            });
        } else if in_hunk && raw.starts_with('+') {
            out.push(DiffLine {
                kind: DiffLineKind::Added,
                old_line: None,
                new_line: Some(new_line),
                text: raw.to_string(),
            });
            new_line = new_line.saturating_add(1);
        } else if in_hunk && raw.starts_with('-') {
            out.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_line: Some(old_line),
                new_line: None,
                text: raw.to_string(),
            });
            old_line = old_line.saturating_add(1);
        } else if in_hunk {
            if raw.starts_with("\\ No newline") {
                out.push(DiffLine {
                    kind: DiffLineKind::Header,
                    old_line: None,
                    new_line: None,
                    text: raw.to_string(),
                });
            } else {
                out.push(DiffLine {
                    kind: DiffLineKind::Context,
                    old_line: Some(old_line),
                    new_line: Some(new_line),
                    text: raw.to_string(),
                });
                old_line = old_line.saturating_add(1);
                new_line = new_line.saturating_add(1);
            }
        } else {
            out.push(DiffLine {
                kind: DiffLineKind::Header,
                old_line: None,
                new_line: None,
                text: raw.to_string(),
            });
        }
    }
    out
}

fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let body = line.strip_prefix("@@")?.split("@@").next()?.trim();
    let mut parts = body.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let old_start = old_part.split(',').next()?.parse::<usize>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<usize>().ok()?;
    Some((old_start, new_start))
}

/// Format inline diff review comments into a structured agent prompt.
pub fn format_review_prompt(comments: &[DiffReviewComment]) -> String {
    if comments.is_empty() {
        return String::new();
    }
    let mut out = String::from("Please review and address the following inline diff comments:\n");
    for item in comments {
        let loc = match (item.line, item.side) {
            (Some(n), DiffSide::Old) => format!("{}:{n} (old)", item.path),
            (Some(n), DiffSide::New) => format!("{}:{n}", item.path),
            (None, _) => item.path.clone(),
        };
        out.push_str(&format!("\n- `{loc}`: {}", item.comment.trim()));
        let snippet = item.code_snippet.trim();
        if !snippet.is_empty() {
            let short: String = snippet.chars().take(120).collect();
            out.push_str(&format!("\n  > `{short}`"));
        }
    }
    out
}

fn list_workspace_files(top: &Path) -> Vec<String> {
    git(
        top,
        &["ls-files", "--cached", "--others", "--exclude-standard"],
    )
    .unwrap_or_default()
    .lines()
    .map(str::trim)
    .filter(|l| !l.is_empty())
    .take(MAX_WORKSPACE_FILES)
    .map(str::to_string)
    .collect()
}

/// Detect an active trailing `@<query>` token at the end of a prompt draft.
pub fn active_at_query(input: &str) -> Option<&str> {
    let last_token = input.rsplit(|c: char| c.is_whitespace()).next()?;
    let query = last_token.strip_prefix('@')?;
    if query.contains('@') {
        return None;
    }
    Some(query)
}

/// Rank `@changes`, changed files, and workspace files for quick `@` mention insertion.
pub fn rank_mentions(
    query: &str,
    changed: &[ChangedFile],
    workspace_files: &[String],
) -> Vec<MentionCandidate> {
    let q = query.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();

    if q.is_empty() || "changes".contains(&q) {
        out.push(MentionCandidate {
            token: "@changes".into(),
            label: "changes".into(),
            kind: MentionKind::AllChanges,
        });
    }

    for f in changed {
        if q.is_empty() || f.path.to_ascii_lowercase().contains(&q) {
            if seen.insert(f.path.clone()) {
                out.push(MentionCandidate {
                    token: format!("@{}", f.path),
                    label: f.path.clone(),
                    kind: MentionKind::ChangedFile,
                });
            }
            if out.len() >= MAX_MENTION_RESULTS {
                return out;
            }
        }
    }

    for path in workspace_files {
        if q.is_empty() || path.to_ascii_lowercase().contains(&q) {
            if seen.insert(path.clone()) {
                out.push(MentionCandidate {
                    token: format!("@{path}"),
                    label: path.clone(),
                    kind: MentionKind::WorkspaceFile,
                });
            }
            if out.len() >= MAX_MENTION_RESULTS {
                return out;
            }
        }
    }

    out
}

/// Insert an `@...` mention into a prompt draft, replacing any trailing `@query`.
pub fn insert_at_mention(input: &str, token: &str) -> String {
    let token = token.trim();
    if token.is_empty() {
        return input.to_string();
    }
    if let Some(query) = active_at_query(input) {
        let strip_len = 1 + query.len();
        let prefix = &input[..input.len().saturating_sub(strip_len)];
        return format!("{prefix}{token} ");
    }
    if input.is_empty() || input.ends_with(char::is_whitespace) {
        format!("{input}{token} ")
    } else {
        format!("{input} {token} ")
    }
}

/// Decorate an outgoing prompt according to the selected 3-tier guardrail mode.
pub fn apply_guardrail(mode: GuardrailMode, prompt: &str) -> String {
    let trimmed = prompt.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') {
        return prompt.to_string();
    }
    match mode {
        GuardrailMode::Supervised => prompt.to_string(),
        GuardrailMode::PlanOnly => format!(
            "[Plan Only: inspect and propose a concrete plan without modifying files or running mutating commands] {trimmed}"
        ),
        GuardrailMode::FullAuto => format!(
            "[Full Auto: execute end-to-end, apply needed edits, verify with tests, and report results] {trimmed}"
        ),
    }
}

/// Parse the plain-text output of `miao sync status` (opt-in external AI agent sync).
pub fn parse_external_sync_status(output: &str) -> ExternalSyncOverview {
    let mut overview = ExternalSyncOverview::default();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("external-sync") {
            for part in trimmed.split_whitespace().skip(1) {
                if let Some(val) = part.strip_prefix("auto_startup=") {
                    overview.auto_startup = val == "true";
                } else if let Some(val) = part.strip_prefix("sync_memories=") {
                    overview.sync_memories = val == "true";
                }
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("note") {
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 6 {
            continue;
        }
        let id = tokens[0];
        let mut enabled = false;
        let mut detected = false;
        let mut sessions = 0usize;
        let mut synced = 0usize;
        let mut rules = 0usize;
        let mut label_start = 1usize;
        for (idx, tok) in tokens.iter().enumerate().skip(1) {
            if let Some(v) = tok.strip_prefix("enabled=") {
                enabled = v == "true";
                label_start = idx + 1;
            } else if let Some(v) = tok.strip_prefix("detected=") {
                detected = v == "true";
                label_start = idx + 1;
            } else if let Some(v) = tok.strip_prefix("sessions=") {
                sessions = v.parse().unwrap_or(0);
                label_start = idx + 1;
            } else if let Some(v) = tok.strip_prefix("synced=") {
                synced = v.parse().unwrap_or(0);
                label_start = idx + 1;
            } else if let Some(v) = tok.strip_prefix("rules=") {
                rules = v.parse().unwrap_or(0);
                label_start = idx + 1;
            } else if tok.chars().all(|c| c.is_ascii_digit()) && idx > 1 {
                // Handle space-padded values like `sessions= 12`
                let prev = tokens[idx - 1];
                if prev == "sessions=" {
                    sessions = tok.parse().unwrap_or(0);
                    label_start = idx + 1;
                } else if prev == "synced=" {
                    synced = tok.parse().unwrap_or(0);
                    label_start = idx + 1;
                } else if prev == "rules=" {
                    rules = tok.parse().unwrap_or(0);
                    label_start = idx + 1;
                }
            }
        }
        let label = if label_start < tokens.len() {
            tokens[label_start..].join(" ")
        } else {
            id.to_string()
        };
        overview.sources.push(ExternalSyncSource {
            id: id.to_string(),
            label,
            enabled,
            detected,
            sessions,
            synced,
            rules,
        });
    }
    overview
}

/// Query `miao sync status` without enabling or mutating any source.
pub fn query_external_sync(
    executable: &Path,
    cwd: Option<&Path>,
) -> Result<ExternalSyncOverview, String> {
    let mut cmd = mtty_platform::background_command(executable.to_string_lossy().as_ref());
    cmd.args(["sync", "status"]);
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    let out = cmd.output().map_err(|e| format!("miao sync status: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("miao sync status failed (upgrade miao CLI)")
            .trim()
            .to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(parse_external_sync_status(&text))
}

/// Toggle an opt-in external sync source (`miao sync enable|disable <id>`) and reload status.
pub fn toggle_external_sync_source(
    executable: &Path,
    cwd: Option<&Path>,
    source_id: &str,
    enable: bool,
) -> Result<ExternalSyncOverview, String> {
    let sub = if enable { "enable" } else { "disable" };
    let mut cmd = mtty_platform::background_command(executable.to_string_lossy().as_ref());
    cmd.args(["sync", sub, source_id]);
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    let out = cmd.output().map_err(|e| format!("miao sync {sub}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("miao sync toggle failed")
            .trim()
            .to_string());
    }
    query_external_sync(executable, cwd)
}

/// Execute `miao sync run` for explicitly enabled opt-in sources and reload status.
pub fn run_external_sync(
    executable: &Path,
    cwd: Option<&Path>,
) -> Result<(String, ExternalSyncOverview), String> {
    let mut cmd = mtty_platform::background_command(executable.to_string_lossy().as_ref());
    cmd.args(["sync", "run"]);
    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    }
    let out = cmd.output().map_err(|e| format!("miao sync run: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("miao sync run failed")
            .trim()
            .to_string());
    }
    let summary = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("External sync completed")
        .to_string();
    let overview = query_external_sync(executable, cwd)?;
    Ok((summary, overview))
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

/// Create a new workspace checkpoint in `refs/worktree/mtty/checkpoints/*`.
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
        // Prune empty parent directories up to `top` so a directory that is
        // replaced by a file in `target_ref` does not fail `git checkout`.
        let mut dir = full.parent();
        while let Some(p) = dir {
            if p == top || !p.starts_with(top) {
                break;
            }
            if std::fs::remove_dir(p).is_err() {
                break;
            }
            dir = p.parent();
        }
    }

    // Checkout every file from the checkpoint tree into the working tree.
    if !target_files.is_empty() {
        git(top, &["checkout", target_ref, "--", "."])?;
    }
    // Reset index back to HEAD so staged state is clean relative to HEAD while
    // the working tree holds the exact checkpoint files. On an unborn HEAD,
    // clear the index with `git read-tree --empty` instead.
    if git(top, &["rev-parse", "--verify", "HEAD"]).is_ok() {
        let _ = git(top, &["reset", "--quiet", "HEAD"]);
    } else {
        let _ = git(top, &["read-tree", "--empty"]);
    }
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

/// Detect a repository-level worktree setup hook under `.mtty/`.
/// Supports `.mtty/setup.json` (`{"command": "..."}`) and `.mtty/worktree-setup.{ps1,sh}`.
pub fn detect_worktree_setup_command(repo_root: &Path) -> Option<String> {
    let mtty_dir = repo_root.join(".mtty");
    let setup_json = mtty_dir.join("setup.json");
    if let Ok(raw) = std::fs::read_to_string(&setup_json) {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw.trim()) {
            if let Some(cmd) = val
                .get("command")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.contains(['\r', '\n', '\0']))
            {
                return Some(cmd.to_string());
            }
        }
    }
    #[cfg(windows)]
    {
        if mtty_dir.join("worktree-setup.ps1").is_file() {
            return Some(
                "powershell -ExecutionPolicy Bypass -File .mtty\\worktree-setup.ps1".into(),
            );
        }
    }
    if mtty_dir.join("worktree-setup.sh").is_file() {
        return Some("sh .mtty/worktree-setup.sh".into());
    }
    None
}

/// Format a prompt with attached image/file paths prefixed as `@<path>` tokens.
pub fn format_prompt_with_attachments(attachments: &[PathBuf], prompt: &str) -> String {
    if attachments.is_empty() {
        return prompt.to_string();
    }
    let mut parts: Vec<String> = Vec::with_capacity(attachments.len() + 1);
    for path in attachments {
        let rendered = path.display().to_string();
        if rendered.contains(' ') {
            parts.push(format!("@\"{rendered}\""));
        } else {
            parts.push(format!("@{rendered}"));
        }
    }
    let trimmed = prompt.trim();
    if !trimmed.is_empty() {
        parts.push(trimmed.to_string());
    }
    parts.join(" ")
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

    #[test]
    fn parse_unified_diff_tracks_old_and_new_line_numbers() {
        let patch = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,3 +10,4 @@
 fn a() {}
-let x = 1;
+let x = 2;
+let y = 3;
 fn b() {}
";
        let lines = parse_unified_diff(patch);
        let added: Vec<_> = lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Added)
            .collect();
        assert_eq!(added.len(), 2);
        assert_eq!(added[0].new_line, Some(11));
        assert_eq!(added[1].new_line, Some(12));
        let removed: Vec<_> = lines
            .iter()
            .filter(|l| l.kind == DiffLineKind::Removed)
            .collect();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].old_line, Some(11));
    }

    #[test]
    fn format_review_prompt_builds_line_numbered_feedback() {
        let prompt = format_review_prompt(&[
            DiffReviewComment {
                path: "src/app.rs".into(),
                line: Some(42),
                side: DiffSide::New,
                code_snippet: "+let timeout = 0;".into(),
                comment: "Use a non-zero default timeout".into(),
            },
            DiffReviewComment {
                path: "src/app.rs".into(),
                line: Some(12),
                side: DiffSide::Old,
                code_snippet: "-cleanup();".into(),
                comment: "Keep cleanup on drop".into(),
            },
        ]);
        assert!(prompt.contains("`src/app.rs:42`: Use a non-zero default timeout"));
        assert!(prompt.contains("`src/app.rs:12 (old)`: Keep cleanup on drop"));
        assert!(prompt.contains("> `+let timeout = 0;`"));
    }

    #[test]
    fn discard_file_reverts_tracked_and_removes_untracked_and_rejects_traversal() {
        let dir = temp_repo();
        std::fs::write(dir.join("hello.txt"), "dirty\n").unwrap();
        std::fs::write(dir.join("scratch.txt"), "temp\n").unwrap();

        assert!(discard_file(&dir, "../escape.txt", false).is_err());
        assert!(discard_file(&dir, ".git/config", false).is_err());

        discard_file(&dir, "hello.txt", false).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("hello.txt")).unwrap(),
            "v1\n"
        );

        discard_file(&dir, "scratch.txt", true).unwrap();
        assert!(!dir.join("scratch.txt").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rank_and_insert_at_mentions_prioritize_changes() {
        let changed = vec![ChangedFile {
            path: "src/main.rs".into(),
            status: "M".into(),
            staged: false,
            unstaged: true,
            untracked: false,
        }];
        let workspace = vec![
            "README.md".into(),
            "src/main.rs".into(),
            "src/lib.rs".into(),
        ];

        let list = rank_mentions("", &changed, &workspace);
        assert_eq!(list[0].token, "@changes");
        assert_eq!(list[1].token, "@src/main.rs");
        assert_eq!(list[1].kind, MentionKind::ChangedFile);

        let filtered = rank_mentions("lib", &changed, &workspace);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].token, "@src/lib.rs");

        assert_eq!(active_at_query("check @src/l"), Some("src/l"));
        assert_eq!(
            insert_at_mention("check @src/l", "@src/lib.rs"),
            "check @src/lib.rs "
        );
        assert_eq!(
            insert_at_mention("please inspect", "@changes"),
            "please inspect @changes "
        );
    }

    #[test]
    fn guardrail_mode_formats_prompts_cleanly() {
        assert_eq!(
            apply_guardrail(GuardrailMode::Supervised, "fix tests"),
            "fix tests"
        );
        assert!(
            apply_guardrail(GuardrailMode::PlanOnly, "refactor router").starts_with("[Plan Only:")
        );
        assert!(apply_guardrail(GuardrailMode::FullAuto, "fix build").starts_with("[Full Auto:"));
        assert_eq!(
            apply_guardrail(GuardrailMode::PlanOnly, "/review"),
            "/review"
        );
    }

    #[test]
    fn parse_external_sync_status_reads_cli_table() {
        let sample = "\
external-sync  auto_startup=true  sync_memories=true
  codex        enabled=false detected=true  sessions= 12 synced=  0 rules= 1  Codex
  antigravity  enabled=true  detected=true  sessions=  4 synced=  4 rules= 2  Antigravity / Gemini CLI
note  credentials are never read; enable with `miao sync enable <id>`
";
        let overview = parse_external_sync_status(sample);
        assert!(overview.auto_startup);
        assert!(overview.sync_memories);
        assert_eq!(overview.sources.len(), 2);
        assert_eq!(overview.sources[0].id, "codex");
        assert!(!overview.sources[0].enabled);
        assert!(overview.sources[0].detected);
        assert_eq!(overview.sources[0].sessions, 12);
        assert_eq!(overview.sources[1].id, "antigravity");
        assert!(overview.sources[1].enabled);
        assert_eq!(overview.sources[1].synced, 4);
        assert_eq!(overview.sources[1].label, "Antigravity / Gemini CLI");
    }

    #[test]
    fn formats_prompt_with_image_attachments() {
        let single =
            format_prompt_with_attachments(&[PathBuf::from("/tmp/shot.png")], "explain this error");
        assert_eq!(single, "@/tmp/shot.png explain this error");
        let spaced = format_prompt_with_attachments(&[PathBuf::from("/tmp/my shot.png")], "");
        assert_eq!(spaced, "@\"/tmp/my shot.png\"");
    }

    #[test]
    fn detects_worktree_setup_from_setup_json_and_script() {
        let dir = std::env::temp_dir().join(format!("mtty-wt-setup-{}", std::process::id()));
        let mtty_dir = dir.join(".mtty");
        let _ = std::fs::create_dir_all(&mtty_dir);
        std::fs::write(mtty_dir.join("worktree-setup.sh"), "#!/bin/sh\necho ok\n").unwrap();
        assert_eq!(
            detect_worktree_setup_command(&dir).as_deref(),
            Some("sh .mtty/worktree-setup.sh")
        );
        std::fs::write(mtty_dir.join("setup.json"), r#"{"command":"bun install"}"#).unwrap();
        assert_eq!(
            detect_worktree_setup_command(&dir).as_deref(),
            Some("bun install")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoints_are_isolated_per_worktree_and_handle_file_dir_swap() {
        let dir = temp_repo();
        let wt = dir.join(".worktrees").join("wt-iso");
        git(
            &dir,
            &["worktree", "add", "-b", "wt-iso", wt.to_str().unwrap()],
        )
        .unwrap();

        // Create a checkpoint in the secondary worktree with `swap` as a regular file.
        std::fs::write(wt.join("swap"), "file-body\n").unwrap();
        let cp = create_checkpoint(&wt, "wt-only").unwrap();
        assert!(cp.ref_name.starts_with("refs/worktree/mtty/checkpoints/"));

        // Main worktree must not see the secondary worktree's checkpoints.
        let (main_cps, _) = list_checkpoints(&dir);
        assert!(
            main_cps.is_empty(),
            "main worktree must not see secondary worktree checkpoints: {main_cps:?}"
        );
        let (wt_cps, _) = list_checkpoints(&wt);
        assert_eq!(wt_cps.len(), 1);

        // Replace file `swap` with a directory `swap/nested.txt`, then revert to checkpoint.
        std::fs::remove_file(wt.join("swap")).unwrap();
        std::fs::create_dir_all(wt.join("swap")).unwrap();
        std::fs::write(wt.join("swap").join("nested.txt"), "dir-body\n").unwrap();

        revert_to_checkpoint(&wt, &cp.ref_name).unwrap();
        assert!(wt.join("swap").is_file());
        assert_eq!(
            std::fs::read_to_string(wt.join("swap")).unwrap(),
            "file-body\n"
        );

        // Unrevert swaps back to the directory form.
        unrevert_checkpoint(&wt).unwrap();
        assert!(wt.join("swap").join("nested.txt").is_file());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn checkpoint_revert_clears_index_on_unborn_head() {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mtty-unborn-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init"]).unwrap();
        git(&dir, &["config", "user.email", "test@mtty.dev"]).unwrap();
        git(&dir, &["config", "user.name", "mtty test"]).unwrap();
        git(&dir, &["config", "commit.gpgsign", "false"]).unwrap();
        git(&dir, &["config", "core.autocrlf", "false"]).unwrap();

        std::fs::write(dir.join("draft.txt"), "v1\n").unwrap();
        let cp = create_checkpoint(&dir, "initial draft").unwrap();
        std::fs::write(dir.join("draft.txt"), "v2\n").unwrap();
        revert_to_checkpoint(&dir, &cp.ref_name).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("draft.txt")).unwrap(),
            "v1\n"
        );
        let staged = git(&dir, &["diff", "--cached", "--name-only"]).unwrap_or_default();
        assert!(staged.is_empty(), "index should be empty on unborn HEAD");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
