//! Native T3-style panels inside `mtty`'s right Details inspector:
//! - Tab 3 (`Git`): Git workflow actions (stage/commit/push/pull/PR/stash),
//!   branch & isolated worktree switcher, inline diff preview, and Git-backed
//!   workspace checkpoints (snapshot / preview diff / revert / unrevert).
//! - Tab 6 (`Queue`): Steer (send immediately) vs Queue (send when agent turns
//!   idle), quick-command chips, optional auto-checkpoint before dispatch, and
//!   multi-pane agent activity overview with one-click pane switching.

use super::*;
use mtty_ui::i18n::{t, Lang};
use mtty_ui::t3_git::{self as model, StatusSnapshot};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SubTab {
    Changes,
    Worktrees,
    Checkpoints,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PromptDelivery {
    Queue,
    Steer,
}

pub(super) struct View {
    pub subtab: SubTab,
    pub cwd: Option<PathBuf>,
    pub snapshot: Option<StatusSnapshot>,
    pub loading: bool,
    pub busy: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub commit_msg: String,
    pub stage_all_on_commit: bool,
    pub new_branch: String,
    pub new_worktree: String,
    pub checkpoint_label: String,
    pub auto_checkpoint: bool,
    pub delivery: PromptDelivery,
    pub diff_title: Option<String>,
    pub diff_text: Option<String>,
    pub diff_loading: bool,
    pub confirm_revert: Option<String>,
    pub confirm_remove_wt: Option<PathBuf>,
    pub last_refresh: Option<Instant>,
}

impl Default for View {
    fn default() -> Self {
        Self {
            subtab: SubTab::Changes,
            cwd: None,
            snapshot: None,
            loading: false,
            busy: false,
            error: None,
            notice: None,
            commit_msg: String::new(),
            stage_all_on_commit: true,
            new_branch: String::new(),
            new_worktree: String::new(),
            checkpoint_label: String::new(),
            auto_checkpoint: false,
            delivery: PromptDelivery::Queue,
            diff_title: None,
            diff_text: None,
            diff_loading: false,
            confirm_revert: None,
            confirm_remove_wt: None,
            last_refresh: None,
        }
    }
}

const QUICK_COMMANDS: &[(&str, &str, &str)] = &[
    ("/review", "Review", "审阅改动"),
    ("/test", "Test", "运行测试"),
    ("/fix", "Fix", "修复问题"),
    ("/commit", "Commit", "提交改动"),
    ("/diff", "Diff", "查看差异"),
    ("Continue", "Continue", "继续"),
];

impl State {
    pub(super) fn refresh_t3_git(&mut self, force: bool) {
        let Some(cwd) = self.cwd() else {
            self.t3_git.cwd = None;
            self.t3_git.snapshot = None;
            self.t3_git.loading = false;
            return;
        };
        if !force {
            let same_dir = self.t3_git.cwd.as_deref() == Some(cwd.as_path());
            let fresh = self
                .t3_git
                .last_refresh
                .is_some_and(|at| at.elapsed() < Duration::from_secs(4));
            if same_dir && (self.t3_git.loading || (fresh && self.t3_git.snapshot.is_some())) {
                return;
            }
        }
        self.t3_git.cwd = Some(cwd.clone());
        self.t3_git.loading = true;
        self.t3_git.last_refresh = Some(Instant::now());
        self.spawn_job(move || JobDone::T3GitLoaded {
            cwd: cwd.clone(),
            result: model::load_snapshot(&cwd),
        });
    }

    pub(super) fn run_t3_git_action<F>(&mut self, work: F)
    where
        F: FnOnce(PathBuf) -> Result<String, String> + Send + 'static,
    {
        if self.read_only {
            self.show_notice(t(self.lang, "Read-only mode is active", "当前处于只读模式").into());
            return;
        }
        let Some(cwd) = self.cwd() else {
            self.show_notice(t(self.lang, "No active workspace folder", "没有活动工作目录").into());
            return;
        };
        self.t3_git.busy = true;
        self.t3_git.error = None;
        self.t3_git.notice = None;
        self.spawn_job(move || {
            let result = work(cwd.clone());
            let snapshot = model::load_snapshot(&cwd).ok();
            JobDone::T3GitActionDone {
                cwd,
                result,
                snapshot,
            }
        });
    }

    pub(super) fn open_t3_panel(&mut self, tab: usize, subtab: Option<SubTab>) {
        self.show_details = true;
        self.details_tab = tab;
        if let Some(sub) = subtab {
            self.t3_git.subtab = sub;
        }
        if tab == 3 {
            self.refresh_t3_git(true);
        }
        self.save_window_state();
        self.window.request_redraw();
    }

    pub(super) fn save_t3_checkpoint(&mut self, label: String) {
        self.run_t3_git_action(move |cwd| {
            let cp = model::create_checkpoint(&cwd, &label)?;
            Ok(format!("Checkpoint {} saved ({})", cp.short_oid, cp.label))
        });
    }

    pub(super) fn revert_last_t3_checkpoint(&mut self) {
        self.run_t3_git_action(move |cwd| {
            let snap = model::load_snapshot(&cwd)?;
            let Some(cp) = snap.checkpoints.first() else {
                return Err("no checkpoints saved yet".into());
            };
            model::revert_to_checkpoint(&cwd, &cp.ref_name)
        });
    }

    pub(super) fn auto_checkpoint_before_prompt(&mut self, prompt: &str) {
        if !self.t3_git.auto_checkpoint || self.read_only {
            return;
        }
        let Some(cwd) = self.cwd() else {
            return;
        };
        let snippet: String = prompt.trim().chars().take(40).collect();
        let label = if snippet.is_empty() {
            "Before prompt".to_string()
        } else {
            format!("Before: {snippet}")
        };
        self.spawn_job(move || {
            let _ = model::create_checkpoint(&cwd, &label);
            JobDone::T3GitLoaded {
                cwd: cwd.clone(),
                result: model::load_snapshot(&cwd),
            }
        });
    }

    pub(super) fn t3_git_body(&mut self, ui: &mut egui::Ui, lang: Lang) {
        self.refresh_t3_git(false);
        let ch = self.theme.chrome();
        let accent = chrome_rgb(ch.accent);
        let muted = chrome_rgb(ch.muted);
        let ok_col = chrome_rgb(ch.positive);
        let warn_col = chrome_rgb(ch.warning);
        let err_col = chrome_rgb(ch.negative);
        let text_col = chrome_rgb(ch.text);
        ui.visuals_mut().override_text_color = Some(text_col);

        // Header row: Git branch + ahead/behind + refresh
        ui.horizontal(|ui| {
            if let Some(snap) = &self.t3_git.snapshot {
                ui.label(
                    egui::RichText::new(format!("\u{e0a0} {}", snap.branch))
                        .strong()
                        .size(12.5)
                        .color(accent),
                );
                if snap.ahead > 0 || snap.behind > 0 {
                    ui.label(
                        egui::RichText::new(format!(
                            "\u{2191}{} \u{2193}{}",
                            snap.ahead, snap.behind
                        ))
                        .size(11.0)
                        .color(muted),
                    );
                }
            } else {
                ui.label(
                    egui::RichText::new(t(lang, "Git & Worktrees", "Git 与工作树"))
                        .strong()
                        .size(12.5),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button("\u{21bb}")
                    .on_hover_text(t(lang, "Refresh Git status", "刷新 Git 状态"))
                    .clicked()
                {
                    self.refresh_t3_git(true);
                }
                if self.t3_git.loading || self.t3_git.busy {
                    ui.spinner();
                }
            });
        });

        // Sub-tabs: Changes | Worktrees | Checkpoints
        let changes_n = self.t3_git.snapshot.as_ref().map_or(0, |s| s.files.len());
        let wt_n = self
            .t3_git
            .snapshot
            .as_ref()
            .map_or(0, |s| s.worktrees.len());
        let cp_n = self
            .t3_git
            .snapshot
            .as_ref()
            .map_or(0, |s| s.checkpoints.len());
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(
                &mut self.t3_git.subtab,
                SubTab::Changes,
                format!("{} ({changes_n})", t(lang, "Changes", "改动")),
            );
            ui.selectable_value(
                &mut self.t3_git.subtab,
                SubTab::Worktrees,
                format!("{} ({wt_n})", t(lang, "Worktrees", "工作树")),
            );
            ui.selectable_value(
                &mut self.t3_git.subtab,
                SubTab::Checkpoints,
                format!("{} ({cp_n})", t(lang, "Checkpoints", "检查点")),
            );
        });
        ui.separator();

        if let Some(err) = &self.t3_git.error {
            ui.label(egui::RichText::new(err).size(11.0).color(err_col));
            ui.add_space(4.0);
        }
        if let Some(msg) = &self.t3_git.notice {
            ui.label(egui::RichText::new(msg).size(11.0).color(ok_col));
            ui.add_space(4.0);
        }

        let Some(snap) = self.t3_git.snapshot.clone() else {
            if self.t3_git.loading {
                ui.label(
                    egui::RichText::new(t(lang, "Loading Git workspace…", "正在读取 Git 工作区…"))
                        .size(11.5)
                        .color(muted),
                );
            } else {
                ui.label(
                    egui::RichText::new(t(
                        lang,
                        "Open a local Git repository pane to use Git actions, worktrees, and checkpoints.",
                        "在本地 Git 仓库窗格中可使用 Git 操作、独立工作树与检查点。",
                    ))
                    .size(11.5)
                    .color(muted),
                );
            }
            return;
        };

        let busy = self.t3_git.busy || self.read_only;

        match self.t3_git.subtab {
            SubTab::Changes => {
                // Summary metrics (+add / -del, stash count)
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(format!("+{}", snap.additions))
                            .monospace()
                            .size(11.0)
                            .color(ok_col),
                    );
                    ui.label(
                        egui::RichText::new(format!("-{}", snap.deletions))
                            .monospace()
                            .size(11.0)
                            .color(err_col),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "· {} {}",
                            snap.files.len(),
                            t(lang, "files", "个文件")
                        ))
                        .size(11.0)
                        .color(muted),
                    );
                    if snap.stash_count > 0 {
                        ui.label(
                            egui::RichText::new(format!(
                                "· {} {}",
                                snap.stash_count,
                                t(lang, "stash", "暂存栈")
                            ))
                            .size(11.0)
                            .color(warn_col),
                        );
                    }
                });
                ui.add_space(4.0);

                // Branch switcher + create branch
                let mut switch_branch: Option<String> = None;
                ui.horizontal(|ui| {
                    egui::ComboBox::from_id_salt("t3-branch-picker")
                        .width(150.0)
                        .selected_text(&snap.branch)
                        .show_ui(ui, |ui| {
                            for b in &snap.branches {
                                if ui.selectable_label(b == &snap.branch, b).clicked()
                                    && b != &snap.branch
                                {
                                    switch_branch = Some(b.clone());
                                }
                            }
                        });
                    if ui
                        .add_enabled(!busy, egui::Button::new(t(lang, "Pull", "拉取")).small())
                        .clicked()
                    {
                        self.run_t3_git_action(|cwd| model::pull(&cwd));
                    }
                    if ui
                        .add_enabled(!busy, egui::Button::new(t(lang, "Push", "推送")).small())
                        .clicked()
                    {
                        self.run_t3_git_action(|cwd| model::push(&cwd));
                    }
                });
                if let Some(b) = switch_branch {
                    self.run_t3_git_action(move |cwd| model::checkout_branch(&cwd, &b));
                }

                // New branch row
                ui.horizontal(|ui| {
                    let resp = ui.add_enabled(
                        !busy,
                        egui::TextEdit::singleline(&mut self.t3_git.new_branch)
                            .hint_text(t(lang, "New branch name…", "新建分支名…"))
                            .desired_width(165.0),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (enter
                        || ui
                            .add_enabled(
                                !busy && !self.t3_git.new_branch.trim().is_empty(),
                                egui::Button::new(t(lang, "Branch", "建分支")).small(),
                            )
                            .clicked())
                        && !self.t3_git.new_branch.trim().is_empty()
                    {
                        let name = std::mem::take(&mut self.t3_git.new_branch);
                        self.run_t3_git_action(move |cwd| model::create_branch(&cwd, &name));
                    }
                });
                ui.add_space(4.0);

                // Commit box + quick workflow actions
                ui.add_enabled(
                    !busy,
                    egui::TextEdit::singleline(&mut self.t3_git.commit_msg)
                        .hint_text(t(lang, "Commit message…", "提交说明…"))
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(
                        &mut self.t3_git.stage_all_on_commit,
                        t(lang, "Stage all", "全部暂存"),
                    );
                    let can_commit = !busy && !self.t3_git.commit_msg.trim().is_empty();
                    if ui
                        .add_enabled(
                            can_commit,
                            egui::Button::new(t(lang, "Commit", "提交")).small(),
                        )
                        .clicked()
                    {
                        let msg = std::mem::take(&mut self.t3_git.commit_msg);
                        let stage_all = self.t3_git.stage_all_on_commit;
                        self.run_t3_git_action(move |cwd| model::commit(&cwd, &msg, stage_all));
                    }
                    if ui
                        .add_enabled(
                            can_commit,
                            egui::Button::new(t(lang, "Commit & Push", "提交并推送")).small(),
                        )
                        .clicked()
                    {
                        let msg = std::mem::take(&mut self.t3_git.commit_msg);
                        let stage_all = self.t3_git.stage_all_on_commit;
                        self.run_t3_git_action(move |cwd| {
                            model::commit_and_push(&cwd, &msg, stage_all)
                        });
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(
                            !busy,
                            egui::Button::new(t(lang, "Stage All", "暂存全部")).small(),
                        )
                        .clicked()
                    {
                        self.run_t3_git_action(|cwd| model::stage_all(&cwd));
                    }
                    if ui
                        .add_enabled(
                            !busy,
                            egui::Button::new(t(lang, "Create PR", "创建 PR")).small(),
                        )
                        .clicked()
                    {
                        let title = self.t3_git.commit_msg.clone();
                        self.run_t3_git_action(move |cwd| model::create_pr(&cwd, &title));
                    }
                    if ui
                        .add_enabled(
                            !busy && !snap.files.is_empty(),
                            egui::Button::new(t(lang, "Stash", "贮藏")).small(),
                        )
                        .clicked()
                    {
                        self.run_t3_git_action(|cwd| model::stash_save(&cwd, ""));
                    }
                    if snap.stash_count > 0
                        && ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(t(lang, "Pop Stash", "恢复贮藏")).small(),
                            )
                            .clicked()
                    {
                        self.run_t3_git_action(|cwd| model::stash_pop(&cwd));
                    }
                });

                ui.separator();

                // Changed files list
                if snap.files.is_empty() {
                    ui.label(
                        egui::RichText::new(t(
                            lang,
                            "Working tree clean",
                            "工作区干净，无未提交改动",
                        ))
                        .size(11.5)
                        .color(muted),
                    );
                } else {
                    let mut preview_file: Option<(String, bool)> = None;
                    let mut stage_toggle: Option<(String, bool)> = None;
                    let mut open_path: Option<PathBuf> = None;
                    for f in &snap.files {
                        ui.horizontal(|ui| {
                            let badge_col = if f.untracked {
                                ok_col
                            } else if f.staged {
                                accent
                            } else {
                                warn_col
                            };
                            ui.label(
                                egui::RichText::new(&f.status)
                                    .monospace()
                                    .size(10.5)
                                    .color(badge_col),
                            );
                            let selected =
                                self.t3_git.diff_title.as_deref() == Some(f.path.as_str());
                            if ui
                                .selectable_label(
                                    selected,
                                    egui::RichText::new(&f.path).monospace().size(11.0),
                                )
                                .clicked()
                            {
                                preview_file = Some((f.path.clone(), f.untracked));
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .small_button("\u{2197}")
                                        .on_hover_text(t(lang, "Open in editor", "在编辑器打开"))
                                        .clicked()
                                    {
                                        open_path = Some(snap.repo_root.join(&f.path));
                                    }
                                    let label = if f.staged { "-" } else { "+" };
                                    let tip = if f.staged {
                                        t(lang, "Unstage", "取消暂存")
                                    } else {
                                        t(lang, "Stage", "暂存")
                                    };
                                    if ui
                                        .add_enabled(!busy, egui::Button::new(label).small())
                                        .on_hover_text(tip)
                                        .clicked()
                                    {
                                        stage_toggle = Some((f.path.clone(), !f.staged));
                                    }
                                },
                            );
                        });
                    }
                    if let Some((path, untracked)) = preview_file {
                        self.load_t3_file_diff(snap.repo_root.clone(), path, untracked);
                    }
                    if let Some((path, stage)) = stage_toggle {
                        self.run_t3_git_action(move |cwd| {
                            if stage {
                                model::stage_file(&cwd, &path)
                            } else {
                                model::unstage_file(&cwd, &path)
                            }
                        });
                    }
                    if let Some(p) = open_path {
                        self.open_editor(p);
                    }
                }

                self.render_t3_diff_preview(ui, ok_col, err_col, accent, muted);
            }

            SubTab::Worktrees => {
                // Create isolated worktree (reuses mtty_ui::tasks::create)
                ui.label(
                    egui::RichText::new(t(
                        lang,
                        "Isolate parallel agents in separate Git worktrees (.worktrees/<name>).",
                        "为并行 Agent 创建独立 Git 工作树（.worktrees/<名称>），互不干扰。",
                    ))
                    .size(11.0)
                    .color(muted),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let resp = ui.add_enabled(
                        !busy,
                        egui::TextEdit::singleline(&mut self.t3_git.new_worktree)
                            .hint_text(t(lang, "feat-name…", "工作树名称…"))
                            .desired_width(155.0),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if (enter
                        || ui
                            .add_enabled(
                                !busy && !self.t3_git.new_worktree.trim().is_empty(),
                                egui::Button::new(t(lang, "+ Worktree", "+ 新建")).small(),
                            )
                            .clicked())
                        && !self.t3_git.new_worktree.trim().is_empty()
                    {
                        let name = std::mem::take(&mut self.t3_git.new_worktree);
                        let cwd = snap.common_root.clone();
                        self.t3_git.busy = true;
                        self.t3_git.error = None;
                        self.spawn_job(move || JobDone::T3WorktreeCreated {
                            cwd: cwd.clone(),
                            result: mtty_ui::tasks::create(&cwd, &name),
                        });
                    }
                });
                ui.separator();

                let mut open_wt: Option<PathBuf> = None;
                let mut review_wt: Option<PathBuf> = None;
                let mut remove_wt: Option<(PathBuf, String)> = None;
                for wt in &snap.worktrees {
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            let badge = if wt.is_current {
                                "\u{25cf}"
                            } else {
                                "\u{25cb}"
                            };
                            ui.label(
                                egui::RichText::new(format!("{badge} {}", wt.branch))
                                    .strong()
                                    .size(12.0)
                                    .color(if wt.is_current { accent } else { text_col }),
                            );
                            if wt.is_main {
                                ui.label(
                                    egui::RichText::new(t(lang, "main", "主工作树"))
                                        .size(10.5)
                                        .color(muted),
                                );
                            }
                        });
                        ui.label(
                            egui::RichText::new(wt.path.display().to_string())
                                .monospace()
                                .size(10.5)
                                .color(muted),
                        );
                        ui.horizontal_wrapped(|ui| {
                            if ui.small_button(t(lang, "Open Tab", "新标签打开")).clicked() {
                                open_wt = Some(wt.path.clone());
                            }
                            if wt.is_task && ui.small_button(t(lang, "Review", "审阅")).clicked()
                            {
                                review_wt = Some(wt.path.clone());
                            }
                            if !wt.is_main {
                                if self.t3_git.confirm_remove_wt.as_ref() == Some(&wt.path) {
                                    if ui
                                        .add_enabled(
                                            !busy,
                                            egui::Button::new(
                                                egui::RichText::new(t(
                                                    lang,
                                                    "Confirm remove",
                                                    "确认删除",
                                                ))
                                                .color(err_col),
                                            )
                                            .small(),
                                        )
                                        .clicked()
                                    {
                                        self.t3_git.confirm_remove_wt = None;
                                        remove_wt = Some((wt.path.clone(), wt.branch.clone()));
                                    }
                                    if ui.small_button(t(lang, "Cancel", "取消")).clicked() {
                                        self.t3_git.confirm_remove_wt = None;
                                    }
                                } else if ui
                                    .add_enabled(
                                        !busy,
                                        egui::Button::new(t(lang, "Remove", "移除")).small(),
                                    )
                                    .clicked()
                                {
                                    self.t3_git.confirm_remove_wt = Some(wt.path.clone());
                                }
                            }
                        });
                    });
                    ui.add_space(4.0);
                }
                if let Some(path) = open_wt {
                    self.new_tab_in(Some(path));
                }
                if let Some(path) = review_wt {
                    self.spawn_job(move || {
                        JobDone::TaskReviewRequested(mtty_ui::task_review::task_at(&path))
                    });
                }
                if let Some((path, branch)) = remove_wt {
                    self.run_t3_git_action(move |cwd| {
                        model::remove_worktree(&cwd, &path, Some(&branch))
                    });
                }
            }

            SubTab::Checkpoints => {
                ui.label(
                    egui::RichText::new(t(
                        lang,
                        "Lightweight Git snapshots (tracked + untracked) with safe Revert & Unrevert.",
                        "轻量本地 Git 快照（含未跟踪文件），支持安全回退与一键恢复。",
                    ))
                    .size(11.0)
                    .color(muted),
                );
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let resp = ui.add_enabled(
                        !busy,
                        egui::TextEdit::singleline(&mut self.t3_git.checkpoint_label)
                            .hint_text(t(lang, "Checkpoint label…", "检查点备注…"))
                            .desired_width(150.0),
                    );
                    let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if enter
                        || ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(t(lang, "+ Save", "+ 保存")).small(),
                            )
                            .clicked()
                    {
                        let label = std::mem::take(&mut self.t3_git.checkpoint_label);
                        self.save_t3_checkpoint(label);
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(
                        &mut self.t3_git.auto_checkpoint,
                        t(lang, "Auto-save before prompt", "发提示前自动存检查点"),
                    );
                    if snap.can_unrevert
                        && ui
                            .add_enabled(
                                !busy,
                                egui::Button::new(
                                    egui::RichText::new(t(lang, "Unrevert", "撤销回退"))
                                        .color(accent),
                                )
                                .small(),
                            )
                            .clicked()
                    {
                        self.run_t3_git_action(|cwd| model::unrevert_checkpoint(&cwd));
                    }
                });
                ui.separator();

                if snap.checkpoints.is_empty() {
                    ui.label(
                        egui::RichText::new(t(
                            lang,
                            "No checkpoints yet. Click \"+ Save\" before risky edits.",
                            "暂无检查点。大改代码前点「+ 保存」即可随时无损回退。",
                        ))
                        .size(11.5)
                        .color(muted),
                    );
                } else {
                    let mut preview_ref: Option<(String, String)> = None;
                    let mut revert_ref: Option<String> = None;
                    let mut delete_ref: Option<String> = None;
                    for cp in &snap.checkpoints {
                        ui.group(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(&cp.label).strong().size(11.5));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(&cp.short_oid)
                                                .monospace()
                                                .size(10.5)
                                                .color(muted),
                                        );
                                    },
                                );
                            });
                            ui.horizontal_wrapped(|ui| {
                                if ui.small_button(t(lang, "Diff", "预览差异")).clicked() {
                                    preview_ref = Some((cp.ref_name.clone(), cp.label.clone()));
                                }
                                if self.t3_git.confirm_revert.as_deref()
                                    == Some(cp.ref_name.as_str())
                                {
                                    if ui
                                        .add_enabled(
                                            !busy,
                                            egui::Button::new(
                                                egui::RichText::new(t(
                                                    lang,
                                                    "Confirm revert",
                                                    "确认回退",
                                                ))
                                                .color(warn_col),
                                            )
                                            .small(),
                                        )
                                        .clicked()
                                    {
                                        self.t3_git.confirm_revert = None;
                                        revert_ref = Some(cp.ref_name.clone());
                                    }
                                    if ui.small_button(t(lang, "Cancel", "取消")).clicked() {
                                        self.t3_git.confirm_revert = None;
                                    }
                                } else if ui
                                    .add_enabled(
                                        !busy,
                                        egui::Button::new(t(lang, "Revert", "回退")).small(),
                                    )
                                    .clicked()
                                {
                                    self.t3_git.confirm_revert = Some(cp.ref_name.clone());
                                }
                                if ui
                                    .add_enabled(!busy, egui::Button::new("\u{00d7}").small())
                                    .on_hover_text(t(lang, "Delete checkpoint", "删除检查点"))
                                    .clicked()
                                {
                                    delete_ref = Some(cp.ref_name.clone());
                                }
                            });
                        });
                        ui.add_space(3.0);
                    }
                    if let Some((r, label)) = preview_ref {
                        self.load_t3_checkpoint_diff(snap.repo_root.clone(), r, label);
                    }
                    if let Some(r) = revert_ref {
                        self.run_t3_git_action(move |cwd| model::revert_to_checkpoint(&cwd, &r));
                    }
                    if let Some(r) = delete_ref {
                        self.run_t3_git_action(move |cwd| model::delete_checkpoint(&cwd, &r));
                    }
                }

                self.render_t3_diff_preview(ui, ok_col, err_col, accent, muted);
            }
        }
    }

    fn load_t3_file_diff(&mut self, cwd: PathBuf, path: String, untracked: bool) {
        self.t3_git.diff_title = Some(path.clone());
        self.t3_git.diff_loading = true;
        self.t3_git.diff_text = None;
        self.spawn_job(move || JobDone::T3GitDiffLoaded {
            title: path.clone(),
            result: model::file_diff(&cwd, &path, untracked),
        });
    }

    fn load_t3_checkpoint_diff(&mut self, cwd: PathBuf, ref_name: String, label: String) {
        let title = format!("Checkpoint: {label}");
        self.t3_git.diff_title = Some(title.clone());
        self.t3_git.diff_loading = true;
        self.t3_git.diff_text = None;
        self.spawn_job(move || JobDone::T3GitDiffLoaded {
            title,
            result: model::checkpoint_diff(&cwd, &ref_name),
        });
    }

    fn render_t3_diff_preview(
        &mut self,
        ui: &mut egui::Ui,
        ok_col: egui::Color32,
        err_col: egui::Color32,
        accent: egui::Color32,
        muted: egui::Color32,
    ) {
        let Some(title) = self.t3_git.diff_title.clone() else {
            return;
        };
        ui.add_space(6.0);
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(&title).strong().size(11.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("\u{00d7}").clicked() {
                    self.t3_git.diff_title = None;
                    self.t3_git.diff_text = None;
                    self.t3_git.diff_loading = false;
                }
            });
        });
        if self.t3_git.diff_loading {
            ui.spinner();
            return;
        }
        if let Some(patch) = &self.t3_git.diff_text {
            egui::ScrollArea::both()
                .id_salt("t3-diff-preview")
                .max_height(220.0)
                .show(ui, |ui| {
                    for line in patch.lines().take(400) {
                        let color = if line.starts_with("+++") || line.starts_with("---") {
                            muted
                        } else if line.starts_with("@@") {
                            accent
                        } else if line.starts_with('+') {
                            ok_col
                        } else if line.starts_with('-') {
                            err_col
                        } else {
                            chrome_rgb(self.theme.chrome().text)
                        };
                        ui.label(
                            egui::RichText::new(line)
                                .monospace()
                                .size(10.5)
                                .color(color),
                        );
                    }
                });
        }
    }

    /// Enhanced T3 Prompt Queue panel (Tab 6): Steer vs Queue delivery mode,
    /// quick command chips, auto-checkpoint toggle, and multi-pane activity.
    pub(super) fn t3_queue_body(&mut self, ui: &mut egui::Ui, lang: Lang) {
        let ch = self.theme.chrome();
        let accent = chrome_rgb(ch.accent);
        let muted = chrome_rgb(ch.muted);
        let ok_col = chrome_rgb(ch.positive);
        let warn_col = chrome_rgb(ch.warning);
        let text_col = chrome_rgb(ch.text);
        ui.visuals_mut().override_text_color = Some(text_col);

        // Multi-pane activity strip (T3 session activity overview)
        let mut focus_pane: Option<(usize, String)> = None;
        ui.label(
            egui::RichText::new(t(lang, "ACTIVE SESSIONS", "活跃会话"))
                .size(10.5)
                .strong()
                .color(muted),
        );
        for (ti, tab) in self.tabs.iter().enumerate() {
            for pane in &tab.panes {
                let state = self
                    .agent_states
                    .get(&pane.id)
                    .map(String::as_str)
                    .unwrap_or("idle");
                let (dot, dot_col, tag) = match state {
                    "processing" => ("\u{25cf}", accent, t(lang, "running", "运行中")),
                    "waiting" => ("\u{25cf}", warn_col, t(lang, "waiting", "待确认")),
                    "completed" => ("\u{25cf}", ok_col, t(lang, "done", "已完成")),
                    _ => ("\u{25cb}", muted, t(lang, "idle", "空闲")),
                };
                let is_active = ti == self.active_tab && tab.active == pane.id;
                let name = if tab.title.is_empty() {
                    pane.id.as_str()
                } else {
                    tab.title.as_str()
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(dot).size(10.5).color(dot_col));
                    if ui
                        .selectable_label(is_active, egui::RichText::new(name).size(11.5))
                        .clicked()
                    {
                        focus_pane = Some((ti, pane.id.clone()));
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(tag).size(10.5).color(dot_col));
                    });
                });
            }
        }
        if let Some((ti, pid)) = focus_pane {
            self.active_tab = ti;
            if let Some(tab) = self.tabs.get_mut(ti) {
                tab.active = pid;
            }
            self.window.request_redraw();
        }

        ui.separator();

        // Steer vs Queue mode selector + auto-checkpoint toggle
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(
                &mut self.t3_git.delivery,
                PromptDelivery::Queue,
                t(lang, "Queue (when idle)", "排队（空闲发送）"),
            );
            ui.selectable_value(
                &mut self.t3_git.delivery,
                PromptDelivery::Steer,
                t(lang, "Steer (send now)", "引导（立即发送）"),
            );
        });
        ui.checkbox(
            &mut self.t3_git.auto_checkpoint,
            t(
                lang,
                "Auto-checkpoint before sending",
                "发送前自动保存检查点",
            ),
        );

        // Quick command chips
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for (cmd, en, zh) in QUICK_COMMANDS {
                let chip = ui.small_button(t(lang, en, zh)).on_hover_text(format!(
                    "{cmd} ({})",
                    t(
                        lang,
                        "Click to fill, Shift+Click to send",
                        "点击填入，Shift+点击立即发送"
                    )
                ));
                if chip.clicked() {
                    if ui.input(|i| i.modifiers.shift) && !self.read_only {
                        self.deliver_prompt(mtty_ui::agentloop::QueuedPrompt {
                            text: (*cmd).to_string(),
                            pane: self.active_pane_id(),
                        });
                    } else {
                        self.prompt_input = (*cmd).to_string();
                    }
                }
            }
        });

        ui.add_space(4.0);
        let resp = ui.add(
            egui::TextEdit::multiline(&mut self.prompt_input)
                .desired_rows(2)
                .desired_width(f32::INFINITY)
                .hint_text(match self.t3_git.delivery {
                    PromptDelivery::Queue => t(
                        lang,
                        "Queue follow-up prompt (Ctrl+Enter)…",
                        "输入后续排队提示（Ctrl+Enter）…",
                    ),
                    PromptDelivery::Steer => t(
                        lang,
                        "Steer running agent immediately (Ctrl+Enter)…",
                        "立即引导当前运行中的 Agent（Ctrl+Enter）…",
                    ),
                }),
        );
        let submit_key = resp.has_focus()
            && ui.input(|i| {
                i.key_pressed(egui::Key::Enter) && (i.modifiers.ctrl || i.modifiers.command)
            });

        let primary_label = match self.t3_git.delivery {
            PromptDelivery::Queue => t(lang, "Queue", "加入队列"),
            PromptDelivery::Steer => t(lang, "Steer Now", "立即引导"),
        };
        let mut trigger_submit = submit_key;
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !self.prompt_input.trim().is_empty() && !self.read_only,
                    egui::Button::new(primary_label).small(),
                )
                .clicked()
            {
                trigger_submit = true;
            }
            if ui
                .add_enabled(
                    !self.prompt_queue.items.is_empty() && !self.read_only,
                    egui::Button::new(t(lang, "Send All", "全部发送")).small(),
                )
                .clicked()
            {
                for item in std::mem::take(&mut self.prompt_queue.items) {
                    self.deliver_prompt(item);
                }
                self.save_queue();
            }
            if ui
                .add_enabled(
                    !self.prompt_queue.items.is_empty(),
                    egui::Button::new(t(lang, "Clear", "清空")).small(),
                )
                .clicked()
            {
                self.prompt_queue.items.clear();
                self.save_queue();
            }
        });

        if trigger_submit && !self.prompt_input.trim().is_empty() && !self.read_only {
            let text = std::mem::take(&mut self.prompt_input);
            match self.t3_git.delivery {
                PromptDelivery::Queue => {
                    self.prompt_queue.push(text, self.active_pane_id());
                    self.save_queue();
                }
                PromptDelivery::Steer => {
                    self.deliver_prompt(mtty_ui::agentloop::QueuedPrompt {
                        text,
                        pane: self.active_pane_id(),
                    });
                }
            }
        }

        ui.separator();
        ui.label(
            egui::RichText::new(format!(
                "{} ({})",
                t(lang, "QUEUED PROMPTS", "排队提示"),
                self.prompt_queue.items.len()
            ))
            .size(10.5)
            .strong()
            .color(muted),
        );

        let mut send_idx = None;
        let mut remove_idx = None;
        for (i, item) in self.prompt_queue.items.iter().enumerate() {
            ui.horizontal_wrapped(|ui| {
                if ui
                    .small_button("\u{25b6}")
                    .on_hover_text(t(lang, "Send now (steer)", "立即发送"))
                    .clicked()
                {
                    send_idx = Some(i);
                }
                if ui
                    .small_button("\u{00d7}")
                    .on_hover_text(t(lang, "Remove", "删除"))
                    .clicked()
                {
                    remove_idx = Some(i);
                }
                ui.label(egui::RichText::new(&item.text).monospace().size(11.5));
            });
        }
        if let Some(i) = send_idx {
            if i < self.prompt_queue.items.len() {
                let item = self.prompt_queue.items.remove(i);
                self.deliver_prompt(item);
                self.save_queue();
            }
        }
        if let Some(i) = remove_idx {
            if i < self.prompt_queue.items.len() {
                self.prompt_queue.items.remove(i);
                self.save_queue();
            }
        }
    }
}
