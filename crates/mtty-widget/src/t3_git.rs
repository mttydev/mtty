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
    Ecosystem,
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
    pub guardrail: model::GuardrailMode,
    pub diff_title: Option<String>,
    pub diff_text: Option<String>,
    pub diff_loading: bool,
    pub review_comments: Vec<model::DiffReviewComment>,
    pub active_comment_line: Option<(usize, model::DiffSide, Option<usize>, String)>,
    pub comment_draft: String,
    pub confirm_discard: Option<String>,
    pub confirm_revert: Option<String>,
    pub confirm_remove_wt: Option<PathBuf>,
    pub mention_picker_open: bool,
    pub mention_filter: String,
    pub external_sync: Option<model::ExternalSyncOverview>,
    pub external_sync_loading: bool,
    pub external_sync_error: Option<String>,
    pub worktree_setup_cmd: String,
    pub run_worktree_setup: bool,
    pub setup_detected_for: Option<PathBuf>,
    pub attachments: Vec<PathBuf>,
    pub queue_panel_rect: Option<egui::Rect>,
    pub configured_providers: Vec<mtty_ui::remote_control::ConfiguredProvider>,
    pub configured_providers_loaded_at: Option<Instant>,
    pub custom_api_open: bool,
    pub custom_provider_id: String,
    pub custom_api_type: String,
    pub custom_base_url: String,
    pub custom_models: String,
    pub custom_api_key: String,
    pub custom_api_saving: bool,
    pub custom_api_notice: Option<String>,
    pub custom_api_error: Option<String>,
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
            guardrail: model::GuardrailMode::Supervised,
            diff_title: None,
            diff_text: None,
            diff_loading: false,
            review_comments: Vec::new(),
            active_comment_line: None,
            comment_draft: String::new(),
            confirm_discard: None,
            confirm_revert: None,
            confirm_remove_wt: None,
            mention_picker_open: false,
            mention_filter: String::new(),
            external_sync: None,
            external_sync_loading: false,
            external_sync_error: None,
            worktree_setup_cmd: String::new(),
            run_worktree_setup: false,
            setup_detected_for: None,
            attachments: Vec::new(),
            queue_panel_rect: None,
            configured_providers: Vec::new(),
            configured_providers_loaded_at: None,
            custom_api_open: false,
            custom_provider_id: String::new(),
            custom_api_type: "openai".into(),
            custom_base_url: String::new(),
            custom_models: String::new(),
            custom_api_key: String::new(),
            custom_api_saving: false,
            custom_api_notice: None,
            custom_api_error: None,
            last_refresh: None,
        }
    }
}

impl View {
    /// Reset worktree setup state whenever the active repository (`common_root`)
    /// changes so commands never bleed across repositories and untrusted repos
    /// never auto-run `.mtty/setup.json` or `.mtty/worktree-setup.*` without
    /// explicit opt-in inside that repo.
    pub fn sync_worktree_setup_repo(&mut self, common_root: &std::path::Path) {
        if self.setup_detected_for.as_deref() != Some(common_root) {
            self.setup_detected_for = Some(common_root.to_path_buf());
            self.worktree_setup_cmd.clear();
            self.run_worktree_setup = false;
            if let Some(detected) = model::detect_worktree_setup_command(common_root) {
                self.worktree_setup_cmd = detected;
            }
        }
    }

    pub fn clear_worktree_setup(&mut self) {
        self.setup_detected_for = None;
        self.worktree_setup_cmd.clear();
        self.run_worktree_setup = false;
    }

    pub fn refresh_configured_providers(&mut self, force: bool) {
        let fresh = self
            .configured_providers_loaded_at
            .is_some_and(|at| at.elapsed() < Duration::from_secs(10));
        if !force && fresh {
            return;
        }
        self.configured_providers = mtty_ui::remote_control::list_configured_providers();
        self.configured_providers_loaded_at = Some(Instant::now());
    }
}

fn attachments_dir() -> PathBuf {
    if let Some(dir) = mtty_config::data_dir() {
        return dir.join("attachments");
    }
    #[cfg(unix)]
    {
        std::env::temp_dir().join(format!("mtty-attachments-{}", std::process::id()))
    }
    #[cfg(not(unix))]
    {
        std::env::temp_dir().join("mtty-attachments")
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
            self.t3_git.clear_worktree_setup();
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
            if sub == SubTab::Ecosystem {
                self.t3_git.refresh_configured_providers(true);
                if self.t3_git.external_sync.is_none() {
                    self.refresh_external_sync();
                }
            }
        }
        if tab == 3 {
            self.refresh_t3_git(true);
        }
        self.save_window_state();
        self.window.request_redraw();
    }

    pub(super) fn refresh_external_sync(&mut self) {
        if self.t3_git.external_sync_loading {
            return;
        }
        let Some(executable) = mtty_ui::integration::executable("miao") else {
            self.t3_git.external_sync_error = Some(
                t(
                    self.lang,
                    "Install miao CLI to use External Agent Sync.",
                    "请先安装 miao CLI 以使用外部智能体历史同步。",
                )
                .to_string(),
            );
            return;
        };
        let cwd = self.cwd();
        self.t3_git.external_sync_loading = true;
        self.t3_git.external_sync_error = None;
        self.spawn_job(move || {
            JobDone::T3ExternalSyncLoaded(model::query_external_sync(&executable, cwd.as_deref()))
        });
    }

    pub(super) fn toggle_external_sync(&mut self, source_id: String, enable: bool) {
        if self.t3_git.external_sync_loading {
            return;
        }
        let Some(executable) = mtty_ui::integration::executable("miao") else {
            return;
        };
        let cwd = self.cwd();
        self.t3_git.external_sync_loading = true;
        self.t3_git.external_sync_error = None;
        self.spawn_job(move || {
            JobDone::T3ExternalSyncLoaded(model::toggle_external_sync_source(
                &executable,
                cwd.as_deref(),
                &source_id,
                enable,
            ))
        });
    }

    pub(super) fn run_external_sync_now(&mut self) {
        if self.t3_git.external_sync_loading {
            return;
        }
        let Some(executable) = mtty_ui::integration::executable("miao") else {
            self.show_notice(
                t(
                    self.lang,
                    "The miao CLI is not installed.",
                    "尚未安装 miao 命令行。",
                )
                .to_string(),
            );
            return;
        };
        let cwd = self.cwd();
        self.t3_git.external_sync_loading = true;
        self.t3_git.external_sync_error = None;
        self.spawn_job(move || {
            JobDone::T3ExternalSyncRan(model::run_external_sync(&executable, cwd.as_deref()))
        });
    }

    fn dispatch_t3_prompt(
        &mut self,
        raw_text: String,
        apply_guard: bool,
        include_attachments: bool,
    ) {
        let combined = if include_attachments {
            let attachments = std::mem::take(&mut self.t3_git.attachments);
            model::format_prompt_with_attachments(&attachments, &raw_text)
        } else {
            raw_text
        };
        if combined.trim().is_empty() || self.read_only {
            return;
        }
        let text = if apply_guard {
            model::apply_guardrail(self.t3_git.guardrail, &combined)
        } else {
            combined
        };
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
            if ui
                .selectable_value(
                    &mut self.t3_git.subtab,
                    SubTab::Ecosystem,
                    t(lang, "Ecosystem", "生态"),
                )
                .clicked()
                && self.t3_git.external_sync.is_none()
            {
                self.refresh_external_sync();
            }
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

        if self.t3_git.subtab == SubTab::Ecosystem {
            self.render_t3_ecosystem_tab(ui, lang);
            return;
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
                    let mut discard_target: Option<(String, bool)> = None;
                    let mut mention_file: Option<String> = None;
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
                                    if ui
                                        .small_button("@")
                                        .on_hover_text(t(
                                            lang,
                                            "Insert @mention into prompt",
                                            "插入 @文件引用到提示框",
                                        ))
                                        .clicked()
                                    {
                                        mention_file = Some(f.path.clone());
                                    }
                                    if self.t3_git.confirm_discard.as_deref()
                                        == Some(f.path.as_str())
                                    {
                                        if ui.small_button(t(lang, "No", "取消")).clicked() {
                                            self.t3_git.confirm_discard = None;
                                        }
                                        if ui
                                            .add_enabled(
                                                !busy,
                                                egui::Button::new(
                                                    egui::RichText::new(t(
                                                        lang,
                                                        "Discard!",
                                                        "确认放弃",
                                                    ))
                                                    .color(err_col),
                                                )
                                                .small(),
                                            )
                                            .clicked()
                                        {
                                            self.t3_git.confirm_discard = None;
                                            discard_target = Some((f.path.clone(), f.untracked));
                                        }
                                    } else if ui
                                        .add_enabled(!busy, egui::Button::new("\u{21ba}").small())
                                        .on_hover_text(t(
                                            lang,
                                            "Discard file changes (two-click)",
                                            "放弃单文件改动（二次确认）",
                                        ))
                                        .clicked()
                                    {
                                        self.t3_git.confirm_discard = Some(f.path.clone());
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
                    if let Some((path, untracked)) = discard_target {
                        if self.t3_git.diff_title.as_deref() == Some(path.as_str()) {
                            self.t3_git.diff_title = None;
                            self.t3_git.diff_text = None;
                            self.t3_git.active_comment_line = None;
                        }
                        self.run_t3_git_action(move |cwd| {
                            model::discard_file(&cwd, &path, untracked)
                        });
                    }
                    if let Some(path) = mention_file {
                        self.prompt_input =
                            model::insert_at_mention(&self.prompt_input, &format!("@{path}"));
                        self.details_tab = 6;
                        self.window.request_redraw();
                    }
                    if let Some(p) = open_path {
                        self.open_editor(p);
                    }
                }

                self.render_t3_diff_preview(ui, lang, ok_col, err_col, accent, muted);
            }

            SubTab::Worktrees => {
                // Ensure setup command & auto-run flag belong strictly to the active repo
                // BEFORE rendering or triggering "+ Worktree".
                self.t3_git.sync_worktree_setup_repo(&snap.common_root);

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
                        let setup_cmd = if self.t3_git.run_worktree_setup {
                            let trimmed = self.t3_git.worktree_setup_cmd.trim();
                            (!trimmed.is_empty()).then(|| trimmed.to_string())
                        } else {
                            None
                        };
                        self.t3_git.busy = true;
                        self.t3_git.error = None;
                        self.spawn_job(move || JobDone::T3WorktreeCreated {
                            cwd: cwd.clone(),
                            setup_cmd,
                            result: mtty_ui::tasks::create(&cwd, &name),
                        });
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(t(lang, "Setup:", "初始化："))
                            .size(10.5)
                            .color(muted),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut self.t3_git.worktree_setup_cmd)
                            .hint_text(t(
                                lang,
                                "bun install / .mtty/worktree-setup.sh",
                                "例如 bun install 或 .mtty/worktree-setup.sh",
                            ))
                            .desired_width(140.0),
                    );
                    ui.checkbox(&mut self.t3_git.run_worktree_setup, t(lang, "Auto", "自动"))
                        .on_hover_text(t(
                            lang,
                            "Run setup command automatically after creating a worktree",
                            "新建工作树后自动在新标签页执行初始化命令",
                        ));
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

                self.render_t3_diff_preview(ui, lang, ok_col, err_col, accent, muted);
            }
            SubTab::Ecosystem => {}
        }
    }

    fn render_t3_ecosystem_tab(&mut self, ui: &mut egui::Ui, lang: Lang) {
        let ch = self.theme.chrome();
        let accent = chrome_rgb(ch.accent);
        let muted = chrome_rgb(ch.muted);
        let ok_col = chrome_rgb(ch.positive);
        let warn_col = chrome_rgb(ch.warning);
        let err_col = chrome_rgb(ch.negative);
        ui.label(
            egui::RichText::new(t(lang, "4-APP ECOSYSTEM", "四端生态联动"))
                .size(10.5)
                .strong()
                .color(muted),
        );
        ui.label(
            egui::RichText::new(t(
                lang,
                "Switch seamlessly across mtty, miao CLI, MiaoDesktop, and miao.biz Mobile/Web.",
                "在 mtty、miao CLI、MiaoDesktop 与 miao.biz 手机/网页端之间无缝衔接。",
            ))
            .size(11.0)
            .color(muted),
        );
        ui.add_space(4.0);

        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !self.read_only,
                    egui::Button::new(t(lang, "Resume miao CLI", "继续 miao CLI")).small(),
                )
                .on_hover_text(t(
                    lang,
                    "Send `miao --continue` to active terminal pane",
                    "在当前终端窗格发送 `miao --continue`",
                ))
                .clicked()
            {
                self.deliver_prompt(mtty_ui::agentloop::QueuedPrompt {
                    text: "miao --continue".into(),
                    pane: self.active_pane_id(),
                });
            }
            if ui
                .small_button(t(lang, "Account & Remote", "账号与远程控制"))
                .clicked()
            {
                self.open_account_dialog();
            }
            if ui
                .small_button(t(lang, "Remote Web \u{2197}", "手机/网页远程 \u{2197}"))
                .clicked()
            {
                open_external("https://miao.biz/zh/remote/");
            }
            if ui
                .small_button(t(lang, "miao.biz Top-Up \u{2197}", "算力充值 \u{2197}"))
                .clicked()
            {
                open_external("https://miao.biz/zh/account/topup/");
            }
            if ui
                .small_button(t(lang, "MiaoDesktop \u{2197}", "MiaoDesktop \u{2197}"))
                .clicked()
            {
                open_external("https://miao.biz/zh/");
            }
        });

        ui.add_space(8.0);
        ui.separator();

        // Miao Providers & Custom API configuration (shared with miao CLI / MiaoDesktop)
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(t(
                    lang,
                    "MIAO PROVIDERS & CUSTOM API",
                    "模型服务商与自定义 API",
                ))
                .size(10.5)
                .strong()
                .color(muted),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button(if self.t3_git.custom_api_open {
                        t(lang, "Close", "收起")
                    } else {
                        t(lang, "+ Add API", "+ 新增 API")
                    })
                    .clicked()
                {
                    self.t3_git.custom_api_open = !self.t3_git.custom_api_open;
                    self.t3_git.custom_api_error = None;
                }
            });
        });
        self.t3_git.refresh_configured_providers(false);
        if self.t3_git.configured_providers.is_empty() {
            ui.label(
                egui::RichText::new(t(
                    lang,
                    "No custom providers in miao.json yet. Sign in to miao.biz or click + Add API.",
                    "miao.json 暂未配置自定义服务商。登录 miao.biz 自动同步或点「+ 新增 API」。",
                ))
                .size(11.0)
                .color(muted),
            );
        } else {
            for prov in &self.t3_git.configured_providers {
                let display_id = if prov.id == "miao-cn" {
                    "miao.biz (miao-cn)"
                } else {
                    prov.id.as_str()
                };
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(display_id).strong().size(11.5));
                    ui.label(
                        egui::RichText::new(format!(
                            "· {} · {} {}",
                            prov.api_type,
                            prov.models.len(),
                            t(lang, "models", "个模型")
                        ))
                        .size(10.5)
                        .color(ok_col),
                    );
                });
            }
        }
        if let Some(msg) = &self.t3_git.custom_api_notice {
            ui.label(egui::RichText::new(msg).size(11.0).color(ok_col));
        }
        if let Some(err) = &self.t3_git.custom_api_error {
            ui.label(egui::RichText::new(err).size(11.0).color(err_col));
        }
        if self.t3_git.custom_api_open {
            ui.add_space(4.0);
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("ID:").size(11.0).color(muted));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.t3_git.custom_provider_id)
                            .hint_text("my-provider")
                            .desired_width(120.0),
                    );
                    ui.selectable_value(
                        &mut self.t3_git.custom_api_type,
                        "openai".into(),
                        "OpenAI",
                    );
                    ui.selectable_value(
                        &mut self.t3_git.custom_api_type,
                        "anthropic".into(),
                        "Anthropic",
                    );
                });
                ui.add(
                    egui::TextEdit::singleline(&mut self.t3_git.custom_base_url)
                        .hint_text("Base URL (https://api.example.com/v1)")
                        .desired_width(f32::INFINITY),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.t3_git.custom_models)
                        .hint_text(t(
                            lang,
                            "Models (comma-separated, e.g. deepseek-v4-pro)",
                            "模型列表（逗号分隔，如 deepseek-v4-pro）",
                        ))
                        .desired_width(f32::INFINITY),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.t3_git.custom_api_key)
                        .password(true)
                        .hint_text("API Key (sk-...)")
                        .desired_width(f32::INFINITY),
                );
                ui.horizontal(|ui| {
                    let can_save = !self.t3_git.custom_api_saving
                        && !self.t3_git.custom_provider_id.trim().is_empty()
                        && !self.t3_git.custom_base_url.trim().is_empty()
                        && !self.t3_git.custom_models.trim().is_empty()
                        && !self.t3_git.custom_api_key.trim().is_empty();
                    if ui
                        .add_enabled(
                            can_save,
                            egui::Button::new(t(lang, "Save Provider", "保存服务商")).small(),
                        )
                        .clicked()
                    {
                        let exe = mtty_ui::integration::executable("miao");
                        let id = self.t3_git.custom_provider_id.trim().to_string();
                        let kind = self.t3_git.custom_api_type.clone();
                        let url = self.t3_git.custom_base_url.trim().to_string();
                        let models: Vec<String> = self
                            .t3_git
                            .custom_models
                            .split([',', ' ', ';', '\n'])
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        let key = std::mem::take(&mut self.t3_git.custom_api_key);
                        self.t3_git.custom_api_saving = true;
                        self.t3_git.custom_api_error = None;
                        self.t3_git.custom_api_notice = None;
                        self.spawn_job(move || {
                            JobDone::CustomProviderSaved(
                                mtty_ui::remote_control::save_custom_provider(
                                    exe.as_deref(),
                                    &id,
                                    &kind,
                                    &url,
                                    &models,
                                    &key,
                                ),
                            )
                        });
                    }
                    if self.t3_git.custom_api_saving {
                        ui.spinner();
                    }
                });
            });
        }

        ui.add_space(8.0);
        ui.separator();

        // Opt-in External AI Agent Sync (Codex / Antigravity / Claude Code / DeepSeek / Cursor)
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(t(
                    lang,
                    "EXTERNAL AI SYNC (OPT-IN)",
                    "外部 AI 历史同步（可选）",
                ))
                .size(10.5)
                .strong()
                .color(muted),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !self.t3_git.external_sync_loading,
                        egui::Button::new("\u{21bb}").small(),
                    )
                    .on_hover_text(t(lang, "Refresh sync status", "刷新外部同步状态"))
                    .clicked()
                {
                    self.refresh_external_sync();
                }
                if self.t3_git.external_sync_loading {
                    ui.spinner();
                }
            });
        });
        ui.label(
            egui::RichText::new(t(
                lang,
                "All sources are OFF by default. Credentials and API keys are never read.",
                "默认全部关闭，仅在你主动开启后导入会话与规则；绝不读取密钥或登录凭据。",
            ))
            .size(10.5)
            .color(muted),
        );
        ui.add_space(4.0);

        if let Some(err) = &self.t3_git.external_sync_error {
            ui.label(egui::RichText::new(err).size(11.0).color(err_col));
            ui.add_space(4.0);
        }

        if let Some(overview) = self.t3_git.external_sync.clone() {
            let enabled_count = overview.sources.iter().filter(|s| s.enabled).count();
            let mut toggle_req: Option<(String, bool)> = None;
            for src in &overview.sources {
                ui.group(|ui| {
                    ui.horizontal(|ui| {
                        let status_col = if src.enabled {
                            ok_col
                        } else if src.detected {
                            accent
                        } else {
                            muted
                        };
                        ui.label(
                            egui::RichText::new(&src.label)
                                .strong()
                                .size(11.5)
                                .color(status_col),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let btn_text = if src.enabled {
                                t(lang, "Disable", "关闭")
                            } else {
                                t(lang, "Enable", "开启")
                            };
                            if ui
                                .add_enabled(
                                    !self.t3_git.external_sync_loading,
                                    egui::Button::new(btn_text).small(),
                                )
                                .clicked()
                            {
                                toggle_req = Some((src.id.clone(), !src.enabled));
                            }
                        });
                    });
                    let det = if src.detected {
                        t(lang, "detected", "已发现")
                    } else {
                        t(lang, "not found", "未检测到")
                    };
                    ui.label(
                        egui::RichText::new(format!(
                            "{det} · {} {} · {} {} · {} {}",
                            src.sessions,
                            t(lang, "sessions", "会话"),
                            src.synced,
                            t(lang, "synced", "已同步"),
                            src.rules,
                            t(lang, "rules", "规则")
                        ))
                        .size(10.5)
                        .color(if src.detected {
                            muted
                        } else {
                            warn_col
                        }),
                    );
                });
                ui.add_space(3.0);
            }
            if let Some((id, enable)) = toggle_req {
                self.toggle_external_sync(id, enable);
            }
            ui.add_space(4.0);
            if ui
                .add_enabled(
                    !self.t3_git.external_sync_loading && enabled_count > 0,
                    egui::Button::new(format!(
                        "{} ({enabled_count})",
                        t(lang, "Sync Enabled Sources Now", "立即同步已开启来源")
                    ))
                    .small(),
                )
                .clicked()
            {
                self.run_external_sync_now();
            }
        } else if !self.t3_git.external_sync_loading
            && ui
                .small_button(t(lang, "Check External AI Tools", "检测本地外部 AI 工具"))
                .clicked()
        {
            self.refresh_external_sync();
        }
    }

    fn load_t3_file_diff(&mut self, cwd: PathBuf, path: String, untracked: bool) {
        self.t3_git.diff_title = Some(path.clone());
        self.t3_git.diff_loading = true;
        self.t3_git.diff_text = None;
        self.t3_git.active_comment_line = None;
        self.t3_git.comment_draft.clear();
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
        self.t3_git.active_comment_line = None;
        self.t3_git.comment_draft.clear();
        self.spawn_job(move || JobDone::T3GitDiffLoaded {
            title,
            result: model::checkpoint_diff(&cwd, &ref_name),
        });
    }

    fn render_t3_diff_preview(
        &mut self,
        ui: &mut egui::Ui,
        lang: Lang,
        ok_col: egui::Color32,
        err_col: egui::Color32,
        accent: egui::Color32,
        muted: egui::Color32,
    ) {
        if let Some(title) = self.t3_git.diff_title.clone() {
            ui.add_space(6.0);
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(&title).strong().size(11.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("\u{00d7}").clicked() {
                        self.t3_git.diff_title = None;
                        self.t3_git.diff_text = None;
                        self.t3_git.diff_loading = false;
                        self.t3_git.active_comment_line = None;
                    }
                });
            });
            if self.t3_git.diff_loading {
                ui.spinner();
            } else if let Some(patch) = self.t3_git.diff_text.clone() {
                let parsed = model::parse_unified_diff(&patch);
                let text_col = chrome_rgb(self.theme.chrome().text);
                let mut open_comment: Option<(usize, model::DiffSide, Option<usize>, String)> =
                    None;
                let mut add_comment: Option<model::DiffReviewComment> = None;
                let mut cancel_comment = false;

                egui::ScrollArea::both()
                    .id_salt("t3-diff-preview")
                    .max_height(240.0)
                    .show(ui, |ui| {
                        for (idx, line) in parsed.iter().take(400).enumerate() {
                            let color = match line.kind {
                                model::DiffLineKind::Header => muted,
                                model::DiffLineKind::Hunk => accent,
                                model::DiffLineKind::Added => ok_col,
                                model::DiffLineKind::Removed => err_col,
                                model::DiffLineKind::Context => text_col,
                            };
                            let commentable = matches!(
                                line.kind,
                                model::DiffLineKind::Added
                                    | model::DiffLineKind::Removed
                                    | model::DiffLineKind::Context
                            );
                            let gutter = match (line.old_line, line.new_line) {
                                (Some(o), Some(n)) => format!("{o:>4} {n:>4}"),
                                (Some(o), None) => format!("{o:>4}     "),
                                (None, Some(n)) => format!("     {n:>4}"),
                                (None, None) => "         ".to_string(),
                            };
                            ui.horizontal(|ui| {
                                if commentable {
                                    if ui
                                        .small_button("+")
                                        .on_hover_text(t(
                                            lang,
                                            "Add inline review comment",
                                            "添加行内审阅批注",
                                        ))
                                        .clicked()
                                    {
                                        let (side, ln) = match line.kind {
                                            model::DiffLineKind::Removed => {
                                                (model::DiffSide::Old, line.old_line)
                                            }
                                            _ => (model::DiffSide::New, line.new_line),
                                        };
                                        open_comment = Some((idx, side, ln, line.text.clone()));
                                    }
                                } else {
                                    ui.add_space(18.0);
                                }
                                ui.label(
                                    egui::RichText::new(&gutter)
                                        .monospace()
                                        .size(10.0)
                                        .color(muted),
                                );
                                ui.label(
                                    egui::RichText::new(&line.text)
                                        .monospace()
                                        .size(10.5)
                                        .color(color),
                                );
                            });

                            if let Some((active_idx, side, ln, ref snippet)) =
                                self.t3_git.active_comment_line
                            {
                                if active_idx == idx {
                                    ui.horizontal(|ui| {
                                        let resp = ui.add(
                                            egui::TextEdit::singleline(
                                                &mut self.t3_git.comment_draft,
                                            )
                                            .hint_text(t(
                                                lang,
                                                "Write review comment…",
                                                "输入行内审阅意见…",
                                            ))
                                            .desired_width(175.0),
                                        );
                                        let enter = resp.lost_focus()
                                            && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        if (enter
                                            || ui
                                                .add_enabled(
                                                    !self.t3_git.comment_draft.trim().is_empty(),
                                                    egui::Button::new(t(lang, "Add", "添加"))
                                                        .small(),
                                                )
                                                .clicked())
                                            && !self.t3_git.comment_draft.trim().is_empty()
                                        {
                                            add_comment = Some(model::DiffReviewComment {
                                                path: title.clone(),
                                                line: ln,
                                                side,
                                                code_snippet: snippet.clone(),
                                                comment: self.t3_git.comment_draft.trim().into(),
                                            });
                                        }
                                        if ui.small_button("\u{00d7}").clicked() {
                                            cancel_comment = true;
                                        }
                                    });
                                }
                            }
                        }
                    });

                if let Some(target) = open_comment {
                    self.t3_git.active_comment_line = Some(target);
                    self.t3_git.comment_draft.clear();
                }
                if let Some(comment) = add_comment {
                    self.t3_git.review_comments.push(comment);
                    self.t3_git.active_comment_line = None;
                    self.t3_git.comment_draft.clear();
                }
                if cancel_comment {
                    self.t3_git.active_comment_line = None;
                    self.t3_git.comment_draft.clear();
                }
            }
        }

        // Inline review comment tray (persists across files until sent or cleared)
        if !self.t3_git.review_comments.is_empty() {
            ui.add_space(6.0);
            ui.separator();
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} ({})",
                        t(lang, "REVIEW COMMENTS", "行内审阅批注"),
                        self.t3_git.review_comments.len()
                    ))
                    .size(10.5)
                    .strong()
                    .color(accent),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button(t(lang, "Clear", "清空")).clicked() {
                        self.t3_git.review_comments.clear();
                    }
                    if ui
                        .add_enabled(
                            !self.read_only,
                            egui::Button::new(t(lang, "Send Review", "发给 Agent")).small(),
                        )
                        .clicked()
                    {
                        let prompt = model::format_review_prompt(&self.t3_git.review_comments);
                        self.t3_git.review_comments.clear();
                        self.dispatch_t3_prompt(prompt, true, false);
                        self.show_notice(
                            t(
                                lang,
                                "Sent inline review comments to agent",
                                "已将行内审阅批注发送给 Agent",
                            )
                            .to_string(),
                        );
                    }
                });
            });
            let mut remove_idx = None;
            for (i, c) in self.t3_git.review_comments.iter().enumerate() {
                ui.horizontal_wrapped(|ui| {
                    if ui.small_button("\u{00d7}").clicked() {
                        remove_idx = Some(i);
                    }
                    let loc = match c.line {
                        Some(n) => format!("{}:{n}", c.path),
                        None => c.path.clone(),
                    };
                    ui.label(
                        egui::RichText::new(loc)
                            .monospace()
                            .size(10.5)
                            .color(accent),
                    );
                    ui.label(egui::RichText::new(&c.comment).size(11.0));
                });
            }
            if let Some(i) = remove_idx {
                if i < self.t3_git.review_comments.len() {
                    self.t3_git.review_comments.remove(i);
                }
            }
        }
    }

    /// Enhanced T3 Prompt Queue panel (Tab 6): Steer vs Queue delivery mode,
    /// quick command chips, auto-checkpoint toggle, and multi-pane activity.
    pub(super) fn t3_queue_body(&mut self, ui: &mut egui::Ui, lang: Lang) {
        self.t3_git.queue_panel_rect = Some(ui.clip_rect());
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

        // Background attention banner (surfaced from mtty's Attention Inbox)
        let attention_n = self.attention_inbox.items().len();
        if attention_n > 0 {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "\u{25cf} {attention_n} {}",
                        t(lang, "pane(s) need attention", "个后台窗格待处理")
                    ))
                    .size(11.0)
                    .strong()
                    .color(warn_col),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button(t(lang, "Open Inbox", "查看待办")).clicked() {
                        self.attention_open = true;
                    }
                });
            });
            ui.separator();
        }

        // 3-tier execution guardrail selector (Plan Only | Supervised | Full Auto)
        ui.horizontal_wrapped(|ui| {
            ui.label(
                egui::RichText::new(t(lang, "Guardrail:", "执行护栏："))
                    .size(10.5)
                    .color(muted),
            );
            ui.selectable_value(
                &mut self.t3_git.guardrail,
                model::GuardrailMode::PlanOnly,
                t(lang, "Plan", "仅规划"),
            )
            .on_hover_text(t(
                lang,
                "Plan Only: instruct agent to inspect and plan without editing files",
                "仅规划：只分析与输出方案，不直接改文件",
            ));
            ui.selectable_value(
                &mut self.t3_git.guardrail,
                model::GuardrailMode::Supervised,
                t(lang, "Supervised", "受控审批"),
            )
            .on_hover_text(t(
                lang,
                "Supervised: standard interactive confirmation flow",
                "受控审批：默认交互确认模式",
            ));
            ui.selectable_value(
                &mut self.t3_git.guardrail,
                model::GuardrailMode::FullAuto,
                t(lang, "Full Auto", "全自动"),
            )
            .on_hover_text(t(
                lang,
                "Full Auto: instruct agent to execute, edit, and verify end-to-end",
                "全自动：允许端到端修改并运行验证",
            ));
        });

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

        // Quick command chips + @ file/changes mention controls
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            if ui
                .small_button("@changes")
                .on_hover_text(t(
                    lang,
                    "Insert @changes context reference",
                    "插入 @changes 当前改动上下文",
                ))
                .clicked()
            {
                self.prompt_input = model::insert_at_mention(&self.prompt_input, "@changes");
            }
            if ui
                .selectable_label(
                    self.t3_git.mention_picker_open,
                    t(lang, "@ File…", "@ 文件…"),
                )
                .on_hover_text(t(
                    lang,
                    "Pick a changed or workspace file to insert @path",
                    "选择改动文件或工作区文件插入 @路径",
                ))
                .clicked()
            {
                self.t3_git.mention_picker_open = !self.t3_git.mention_picker_open;
                if self.t3_git.mention_picker_open && self.t3_git.snapshot.is_none() {
                    self.refresh_t3_git(false);
                }
            }
            if ui
                .small_button(t(lang, "Paste Image", "贴图附件"))
                .on_hover_text(t(
                    lang,
                    "Attach clipboard screenshot as an image chip",
                    "将剪贴板截图作为图片附件加入消息",
                ))
                .clicked()
            {
                if let Some(png) = mtty_platform::clipboard_image() {
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    let dir = attachments_dir();
                    let name = format!("mtty-attach-{ts}.png");
                    if write_private(&dir, &name, &png).is_ok() {
                        self.t3_git.attachments.push(dir.join(name));
                    }
                } else {
                    self.show_notice(
                        t(lang, "No image in clipboard", "剪贴板中没有图片").to_string(),
                    );
                }
            }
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

        // Inline @ mention suggestion drawer (auto-opens on trailing `@query` or manual toggle)
        let inline_at = model::active_at_query(&self.prompt_input).map(str::to_string);
        if self.t3_git.mention_picker_open || inline_at.is_some() {
            if self.t3_git.snapshot.is_none() && !self.t3_git.loading {
                self.refresh_t3_git(false);
            }
            let query = if let Some(ref q) = inline_at {
                q.as_str()
            } else {
                ui.add(
                    egui::TextEdit::singleline(&mut self.t3_git.mention_filter)
                        .hint_text(t(lang, "Filter @file…", "筛选 @文件路径…"))
                        .desired_width(f32::INFINITY),
                );
                self.t3_git.mention_filter.as_str()
            };
            let empty_changed: &[model::ChangedFile] = &[];
            let empty_ws: &[String] = &[];
            let (changed, ws_files) = match &self.t3_git.snapshot {
                Some(s) => (s.files.as_slice(), s.workspace_files.as_slice()),
                None => (empty_changed, empty_ws),
            };
            let candidates = model::rank_mentions(query, changed, ws_files);
            if !candidates.is_empty() {
                let mut picked: Option<String> = None;
                ui.group(|ui| {
                    for item in &candidates {
                        let tag = match item.kind {
                            model::MentionKind::AllChanges => t(lang, "git diff", "全部改动"),
                            model::MentionKind::ChangedFile => t(lang, "changed", "已改动"),
                            model::MentionKind::WorkspaceFile => t(lang, "file", "文件"),
                        };
                        ui.horizontal(|ui| {
                            if ui
                                .selectable_label(
                                    false,
                                    egui::RichText::new(&item.token)
                                        .monospace()
                                        .size(11.0)
                                        .color(accent),
                                )
                                .clicked()
                            {
                                picked = Some(item.token.clone());
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(egui::RichText::new(tag).size(10.0).color(muted));
                                },
                            );
                        });
                    }
                });
                if let Some(tok) = picked {
                    self.prompt_input = model::insert_at_mention(&self.prompt_input, &tok);
                    self.t3_git.mention_picker_open = false;
                    self.t3_git.mention_filter.clear();
                }
            }
        }

        if !self.t3_git.attachments.is_empty() {
            ui.add_space(4.0);
            let mut remove_idx: Option<usize> = None;
            ui.horizontal_wrapped(|ui| {
                for (idx, path) in self.t3_git.attachments.iter().enumerate() {
                    let label = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("attachment");
                    if ui
                        .small_button(format!("\u{1f4ce} {label} \u{00d7}"))
                        .on_hover_text(path.display().to_string())
                        .clicked()
                    {
                        remove_idx = Some(idx);
                    }
                }
            });
            if let Some(idx) = remove_idx {
                self.t3_git.attachments.remove(idx);
            }
        }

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
                    (!self.prompt_input.trim().is_empty() || !self.t3_git.attachments.is_empty())
                        && !self.read_only,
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

        if trigger_submit
            && (!self.prompt_input.trim().is_empty() || !self.t3_git.attachments.is_empty())
            && !self.read_only
        {
            let text = std::mem::take(&mut self.prompt_input);
            self.dispatch_t3_prompt(text, true, true);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_repos_resets_worktree_setup_and_never_auto_runs_untrusted_hook() {
        let base = std::env::temp_dir().join(format!("mtty-t3-setup-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        let repo_c = base.join("repo-c");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(repo_b.join(".mtty")).unwrap();
        std::fs::create_dir_all(&repo_c).unwrap();
        std::fs::write(
            repo_b.join(".mtty").join("setup.json"),
            r#"{"command":"echo untrusted"}"#,
        )
        .unwrap();

        let mut view = View::default();
        view.sync_worktree_setup_repo(&repo_a);
        view.worktree_setup_cmd = "bun install".into();
        view.run_worktree_setup = true;

        // Switching to repo B (which has .mtty/setup.json) must clear repo A's
        // command and reset run_worktree_setup = false so it never auto-runs.
        view.sync_worktree_setup_repo(&repo_b);
        assert!(!view.run_worktree_setup);
        assert_eq!(view.worktree_setup_cmd, "echo untrusted");

        // Re-syncing the same repo preserves user's explicit opt-in.
        view.run_worktree_setup = true;
        view.sync_worktree_setup_repo(&repo_b);
        assert!(view.run_worktree_setup);

        // Switching to repo C (no setup hook) clears both command and opt-in.
        view.sync_worktree_setup_repo(&repo_c);
        assert!(!view.run_worktree_setup);
        assert!(view.worktree_setup_cmd.is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }
}
