//! Titlebar Overview control: a single document mark left of the right-pane
//! toggle, always visible in session views. Its dropdown combines the Terminal
//! toggle with project actions, the active checkout's GitHub card — branch,
//! pull request with checks, recent commits, and uncommitted/branch diff stats
//! — plus the current chat plan, routing clicks to the terminal dock, external
//! apps, GitHub (browser), or the right pane's Git surfaces.

use gpui::InteractiveElement;
use komet_proto::{GitHistoryCommit, GitHubPullRequest, GitHubStatus};

use super::*;

/// `(repo_path, target_device_id)` — the checkout the control describes.
type GitHubKey = (String, Option<String>);

#[derive(Clone)]
pub(super) struct PullRequestSurface {
    pub pr: GitHubPullRequest,
    pub branch: String,
    pub repo_url: String,
    pub insertions: u64,
    pub deletions: u64,
}

#[derive(Default)]
pub(super) struct GitHubHeader {
    key: Option<GitHubKey>,
    query_branch: Option<String>,
    view_branch: Option<String>,
    checkout_branch: Option<String>,
    status: Option<GitHubStatus>,
    status_checked: bool,
    status_error: Option<SharedString>,
    task: Option<Task<()>>,
    branches_key: Option<GitHubKey>,
    branches: Vec<String>,
    branches_error: Option<SharedString>,
    branches_task: Option<Task<()>>,
    branch_picker_open: bool,
    ide_picker_open: bool,
    git_actions_open: bool,
    pr_expanded: bool,
    commits_expanded: bool,
    open_project_error: Option<SharedString>,
}

impl Shell {
    /// Same checkout resolution as the composer footer: the chat's cwd (its
    /// worktree) else the space folder, relayed to the owning device.
    fn github_target(&self, cx: &App) -> Option<GitHubKey> {
        let state = self.state.read(cx);
        let space = state.selected_space_row().filter(|s| s.git_detected)?;
        let chat = state
            .selected_chat
            .as_ref()
            .and_then(|_| state.selected_chat_row());
        let repo_path = chat
            .and_then(|chat| chat.cwd.clone())
            .unwrap_or_else(|| space.path.clone());
        let device = chat
            .map(|chat| chat.device_id.as_str())
            .unwrap_or(space.device_id.as_str());
        let target = state.rpc_target_for_device(device);
        Some((repo_path, target))
    }

    /// Fetch the status when the checkout changes (or on `force`, e.g. each
    /// menu open so PR checks are fresh). A retarget clears the old status so
    /// another repo's PR never shows under the new one.
    fn ensure_github_status(&mut self, key: GitHubKey, force: bool, cx: &mut Context<Self>) {
        if self.github.key.as_ref() != Some(&key) {
            self.github.status = None;
            self.github.status_checked = false;
            self.github.status_error = None;
            self.github.view_branch = None;
            self.github.checkout_branch = None;
            self.github.query_branch = None;
            self.github.open_project_error = None;
            self.github.branches.clear();
            self.github.branches_key = None;
            self.github.branches_error = None;
            self.github.branch_picker_open = false;
            self.github.ide_picker_open = false;
            self.github.git_actions_open = false;
            self.github.pr_expanded = false;
            self.github.commits_expanded = false;
        }
        let branch = self.github.view_branch.clone();
        if !force
            && self.github.key.as_ref() == Some(&key)
            && self.github.query_branch == branch
            && (self.github.status.is_some()
                || self.github.task.is_some()
                || self.github.status_checked)
        {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.github.key = Some(key.clone());
        if self.github.query_branch != branch {
            self.github.status = None;
        }
        self.github.query_branch = branch.clone();
        self.github.status_error = None;
        self.github.status_checked = false;
        self.github.task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            params.insert("repoPath".into(), key.0.clone().into());
            if let Some(device_id) = key.1.clone() {
                params.insert("targetDeviceId".into(), device_id.into());
            }
            if let Some(branch) = branch.clone() {
                params.insert("branch".into(), branch.into());
            }
            let result = engine
                .client()
                .call(
                    methods::GET_GITHUB_STATUS,
                    serde_json::Value::Object(params),
                )
                .await;
            this.update(cx, |shell, cx| {
                if shell.github.key.as_ref() != Some(&key) || shell.github.query_branch != branch {
                    return;
                }
                shell.github.task = None;
                shell.github.status_checked = true;
                match result.map(serde_json::from_value::<Option<GitHubStatus>>) {
                    Ok(Ok(status)) => {
                        if branch.is_none() {
                            shell.github.checkout_branch =
                                status.as_ref().map(|status| status.branch.clone());
                        }
                        shell.github.status = status;
                        shell.github.status_error = None;
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(error = %err, "GitHub status response was invalid");
                        shell.github.status_error = Some("Could not read GitHub status".into());
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, "GitHub status lookup failed");
                        shell.github.status_error = Some("Could not load GitHub status".into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn ensure_github_branches(&mut self, key: GitHubKey, force: bool, cx: &mut Context<Self>) {
        if !force && self.github.branches_key.as_ref() == Some(&key) {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.github.branches_key = Some(key.clone());
        self.github.branches.clear();
        self.github.branches_error = None;
        self.github.branches_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            params.insert("repoPath".into(), key.0.clone().into());
            if let Some(device_id) = key.1.clone() {
                params.insert("targetDeviceId".into(), device_id.into());
            }
            let result = engine
                .client()
                .call(methods::LIST_BRANCHES, serde_json::Value::Object(params))
                .await;
            if let Err(err) = this.update(cx, |shell, cx| {
                if shell.github.branches_key.as_ref() != Some(&key) {
                    return;
                }
                shell.github.branches_task = None;
                match result {
                    Ok(value) => match serde_json::from_value::<Vec<String>>(value) {
                        Ok(branches) => shell.github.branches = branches,
                        Err(err) => {
                            tracing::warn!(error = %err, "GitHub branch list response was invalid");
                            shell.github.branches_error =
                                Some("Could not read repository branches".into());
                        }
                    },
                    Err(err) => {
                        tracing::warn!(error = %err, "GitHub branch list failed");
                        shell.github.branches_error =
                            Some("Could not load repository branches".into());
                    }
                }
                cx.notify();
            }) {
                tracing::debug!(error = %err, "GitHub menu closed while loading branches");
            }
        }));
    }

    fn toggle_github_branch_picker(&mut self, cx: &mut Context<Self>) {
        self.github.branch_picker_open = !self.github.branch_picker_open;
        if self.github.branch_picker_open
            && let Some(key) = self.github_target(cx)
        {
            self.ensure_github_branches(key, true, cx);
        }
        cx.notify();
    }

    fn select_github_view_branch(&mut self, branch: String, cx: &mut Context<Self>) {
        self.github.view_branch =
            (self.github.checkout_branch.as_deref() != Some(&branch)).then_some(branch);
        self.github.branch_picker_open = false;
        if let Some(key) = self.github_target(cx) {
            self.ensure_github_status(key, true, cx);
        }
        cx.notify();
    }

    fn close_github_menu(&mut self, cx: &mut Context<Self>) {
        self.github.ide_picker_open = false;
        self.github.branch_picker_open = false;
        self.github.git_actions_open = false;
        if self.github_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.github_menu);
        }
        cx.notify();
    }

    fn request_open_project(&mut self, target: &'static str, cx: &mut Context<Self>) {
        let Some(key) = self.github_target(cx) else {
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.github.open_project_error = Some("Engine is not available".into());
            self.github_menu.open(());
            cx.notify();
            return;
        };
        self.github.open_project_error = None;
        cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            params.insert("repoPath".into(), key.0.clone().into());
            if let Some(device_id) = key.1.clone() {
                params.insert("targetDeviceId".into(), device_id.into());
            }
            params.insert("target".into(), target.into());
            let result = engine
                .client()
                .call(
                    methods::OPEN_PROJECT,
                    serde_json::Value::Object(params),
                )
                .await;
            if let Err(error) = this.update(cx, |shell, cx| {
                if shell.github.key.as_ref() != Some(&key) {
                    return;
                }
                if let Err(error) = result {
                    tracing::warn!(%error, "could not open project in external app");
                    shell.github.open_project_error =
                        Some(format!("Could not open project: {error}").into());
                    shell.github_menu.open(());
                }
                cx.notify();
            }) {
                tracing::debug!(error = %error, "project-open response arrived after the shell closed");
            }
        })
        .detach();
    }

    fn submit_github_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        self.close_github_menu(cx);
        self.composer
            .update(cx, |composer, cx| composer.submit_text(prompt, cx));
    }

    fn toggle_github_menu(&mut self, cx: &mut Context<Self>) {
        if self.github_menu.take_press_was_open() || self.github_menu.is_open() {
            self.close_github_menu(cx);
            return;
        }
        self.github_menu.open(());
        if let Some(key) = self.github_target(cx) {
            self.ensure_github_status(key, true, cx);
        }
        cx.notify();
    }

    pub(super) fn open_right_pane(&mut self, cx: &mut Context<Self>) {
        if !self.right_pane_open(cx) {
            self.toggle_right_pane(cx);
        }
    }

    /// Changes row: focus the working-tree Git tab, opening one if needed.
    fn open_working_tree_diff(&mut self, cx: &mut Context<Self>) {
        self.open_right_pane(cx);
        let key = self.panel_key(cx);
        let existing = self.right_tabs.get(&key).and_then(|tabs| {
            tabs.iter().copied().find(|surface| match surface {
                RightSurface::Diff(id) => self
                    .diffs
                    .get(id)
                    .is_some_and(|changes| changes.read(cx).is_working_tree()),
                _ => false,
            })
        });
        match existing {
            Some(surface) => self.set_right_active(surface, cx),
            None => self.add_diff_surface(cx),
        }
    }

    fn open_commit_from_github_menu(&mut self, commit: GitHistoryCommit, cx: &mut Context<Self>) {
        self.open_right_pane(cx);
        self.add_commit_diff_surface(commit, cx);
    }

    /// The titlebar Overview trigger plus its dropdown, always visible in
    /// session views so Terminal and GitHub actions are accessible everywhere.
    pub(super) fn render_overview_button(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let target = self.github_target(cx);
        if let Some(key) = target.clone() {
            self.ensure_github_status(key, false, cx);
        } else {
            self.github.key = None;
            self.github.status = None;
            self.github.status_checked = false;
            self.github.status_error = None;
            self.github.task = None;
        }

        let fade = "overview-menu-trigger-fade";
        let open = self.github_menu.get().is_some();
        let mut trigger = div()
            .id("overview-menu-trigger")
            .size(px(28.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.0))
            .border_1()
            .border_color(if open {
                crate::theme::hairline(0.18)
            } else {
                crate::theme::hairline(0.10)
            })
            .cursor_pointer()
            .bg(if open {
                crate::theme::wash(0.12)
            } else {
                motion::hover_blend(fade, crate::theme::wash(0.03), crate::theme::wash(0.11))
            })
            .on_hover(motion::hover_listener(fade, cx.entity_id()))
            .tab_index(0)
            .aria_label("Overview: plan, terminal, pull request, commits and changes")
            // Inside the titlebar drag region: carve the rect out of it.
            .occlude()
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, window, _| {
                    window.prevent_default();
                    this.github_menu.note_trigger_press();
                }),
            )
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.toggle_github_menu(cx);
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                match event.keystroke.key.as_str() {
                    "enter" | "space" | " " => this.toggle_github_menu(cx),
                    "escape" => this.close_github_menu(cx),
                    _ => {}
                }
            }))
            .child(icon(icons::DOCUMENT).size(px(15.0)).text_color(if open {
                theme.text
            } else {
                theme.text.opacity(0.9)
            }));
        if open {
            let closing = self.github_menu.closing_since();
            let menu = self.render_overview_menu(target, theme, cx);
            // Right-aligned to the trigger: the card grows LEFT over the
            // conversation instead of covering the right pane.
            trigger = trigger.relative().child(popover::anchored_menu_below_end(
                "overview-menu",
                menu,
                closing,
                8.0,
            ));
        }
        trigger.into_any_element()
    }

    fn render_overview_menu(
        &mut self,
        target: Option<GitHubKey>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_target = target.is_some();
        let terminal_btn =
            popover::menu_row(theme, false, "overview-terminal-toggle", cx.entity_id())
                .id("overview-terminal-toggle")
                .mx(px(4.0))
                .mb(px(2.0))
                .on_click(cx.listener(|this, _, window, cx| {
                    cx.stop_propagation();
                    this.close_github_menu(cx);
                    this.toggle_terminal(window, cx);
                }))
                .child(
                    icon(icons::TERMINAL)
                        .size(px(15.0))
                        .text_color(theme.text_muted),
                )
                .child(SharedString::from("Terminal"));

        let mut body = div()
            .flex()
            .flex_col()
            .child(popover::menu_heading(theme, "Overview"))
            .child(terminal_btn);

        let machine = if has_target {
            let state = self.state.read(cx);
            state
                .selected_chat_row()
                .map(|chat| chat.device_id.as_str())
                .or_else(|| {
                    state
                        .selected_space_row()
                        .map(|space| space.device_id.as_str())
                })
                .and_then(|device_id| state.device_name(device_id))
                .map(|name| SharedString::from(name.to_string()))
        } else {
            None
        };

        if has_target {
            let open_vscode =
                popover::menu_row(theme, false, "overview-open-vscode", cx.entity_id())
                    .id("overview-open-vscode")
                    .flex_1()
                    .min_w_0()
                    .aria_label("Open project in Visual Studio Code")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_github_menu(cx);
                        this.request_open_project("vsCode", cx);
                    }))
                    .child(
                        icon(icons::VSCODE_MARK)
                            .size(px(14.0))
                            .text_color(theme.text),
                    )
                    .child(SharedString::from("Open in VS Code"));
            let ide_arrow = div()
                .id("overview-open-ide-arrow")
                .size(px(30.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(8.0))
                .cursor_pointer()
                .bg(motion::hover_blend(
                    "overview-open-ide-arrow",
                    crate::theme::wash(0.0),
                    crate::theme::wash(0.10),
                ))
                .on_hover(motion::hover_listener(
                    "overview-open-ide-arrow",
                    cx.entity_id(),
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.github.ide_picker_open = !this.github.ide_picker_open;
                    cx.notify();
                }))
                .aria_label("Choose application to open project")
                .aria_expanded(self.github.ide_picker_open)
                .child(chevron(self.github.ide_picker_open, theme));

            body = body.child(
                div()
                    .flex()
                    .items_center()
                    .w_full()
                    .mx(px(4.0))
                    .mb(px(2.0))
                    .child(open_vscode)
                    .child(
                        div()
                            .h(px(18.0))
                            .w(px(1.0))
                            .flex_none()
                            .bg(crate::theme::hairline(0.10)),
                    )
                    .child(ide_arrow),
            );
            if self.github.ide_picker_open {
                body = body.child(self.render_project_picker(theme, cx));
            }
        }

        if let Some(error) = &self.github.open_project_error {
            body = body.child(
                div()
                    .px(px(12.0))
                    .pb(px(4.0))
                    .text_size(px(11.0))
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
        }

        if let Some(key) = target {
            if let Some(status) = self.github.status.clone() {
                body = body
                    .child(divider())
                    .child(self.render_github_menu_sections(&status, theme, cx));
            } else if let Some(error) = self.github.status_error.clone() {
                body = body.child(divider()).child(
                    popover::menu_row(theme, false, "overview-github-retry", cx.entity_id())
                        .id("overview-github-retry")
                        .mx(px(4.0))
                        .mb(px(2.0))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.ensure_github_status(key.clone(), true, cx);
                            cx.notify();
                        }))
                        .child(
                            icon(icons::REFRESH)
                                .size(px(15.0))
                                .text_color(theme.warning),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child(error),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(px(11.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.warning)
                                .child(SharedString::from("Retry")),
                        ),
                );
            } else if self.github.task.is_some() {
                body = body
                    .child(divider())
                    .child(empty_note("Loading GitHub status…", theme));
            }
        }

        if let Some(plan) = self.render_plan_card(cx) {
            body = body.child(divider()).child(plan);
        }

        if let Some(machine) = machine {
            body = body.child(divider()).child(
                div()
                    .id("overview-machine-reference")
                    .mx(px(10.0))
                    .my(px(6.0))
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .aria_label("Current project machine")
                    .child(
                        icon(icons::LAPTOP)
                            .size(px(13.0))
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from("Working on")),
                    )
                    .child(
                        div()
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(crate::theme::wash(0.08))
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(machine),
                    ),
            );
        }

        popover::popover_card(theme)
            .w(px(MENU_WIDTH))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_github_menu(cx)))
            .child(body)
            .into_any_element()
    }

    fn render_project_picker(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let options = [
            ("cursor", "Cursor", icons::CURSOR_MARK, "cursor"),
            ("vscode", "VS Code", icons::VSCODE_MARK, "vsCode"),
            ("files", "Files", icons::FOLDER_WITH_FILES, "files"),
        ];
        let mut list = div()
            .id("overview-project-picker")
            .mx(px(8.0))
            .mb(px(6.0))
            .p(px(5.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(crate::theme::hairline(0.08))
            .bg(crate::theme::wash(0.035));

        for (id, label, glyph, target) in options {
            list = list.child(
                popover::menu_row(
                    theme,
                    id == "vscode",
                    format!("overview-open-{id}"),
                    cx.entity_id(),
                )
                .id(format!("overview-open-target-{id}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.close_github_menu(cx);
                    this.request_open_project(target, cx);
                }))
                .child(icon(glyph).size(px(14.0)).text_color(theme.text_muted))
                .child(SharedString::from(label)),
            );
        }
        list.into_any_element()
    }

    fn render_github_menu_sections(
        &mut self,
        status: &GitHubStatus,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detached = status.branch == "HEAD";
        // Diff surfaces resolve through the selected chat; on the new-session
        // canvas they would sit on "Preparing" forever, so rows stay info-only.
        let can_open_diffs = self.state.read(cx).selected_chat_row().is_some();
        let can_open_working_tree_diff = can_open_diffs
            && self.github.checkout_branch.as_deref() == Some(status.branch.as_str());
        let repo_name = status
            .repo_url
            .strip_prefix("https://github.com/")
            .unwrap_or(&status.repo_url)
            .to_string();

        // ── Header: repo, external-link to GitHub ──
        let repo_url = status.repo_url.clone();
        let header = div()
            .flex()
            .items_center()
            .gap(px(10.0))
            .px(px(10.0))
            .pt(px(8.0))
            .pb(px(10.0))
            .child(
                div()
                    .size(px(30.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(8.0))
                    .bg(crate::theme::wash(0.08))
                    .child(icon(icons::GITHUB).size(px(20.0)).text_color(theme.text)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(SharedString::from(repo_name)),
                    ),
            )
            .child(self.icon_link(
                "github-open-repo",
                icons::ARROW_UP_RIGHT,
                repo_url,
                theme,
                cx,
            ));

        let mut body = div().flex().flex_col().child(header).child(divider());

        body = body.child(
            popover::menu_row(
                theme,
                self.github.branch_picker_open,
                "github-branch-toggle",
                cx.entity_id(),
            )
            .id("github-branch-toggle")
            .mx(px(4.0))
            .mb(px(2.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_github_branch_picker(cx);
            }))
            .child(
                icon(icons::GIT_BRANCH)
                    .size(px(14.0))
                    .text_color(theme.text_muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(theme.font_mono.clone())
                    .text_size(px(12.0))
                    .child(SharedString::from(status.branch.clone())),
            )
            .child(chevron(self.github.branch_picker_open, theme)),
        );

        if self.github.branch_picker_open {
            body = body.child(self.github_branch_picker(status, theme, cx));
        }

        body = body.child(divider()).child(
            popover::menu_row(
                theme,
                self.github.git_actions_open,
                "github-git-actions-toggle",
                cx.entity_id(),
            )
            .id("github-git-actions-toggle")
            .mx(px(4.0))
            .mb(px(2.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.github.git_actions_open = !this.github.git_actions_open;
                cx.notify();
            }))
            .child(
                icon(icons::CLOUD)
                    .size(px(15.0))
                    .text_color(theme.text_muted),
            )
            .child(SharedString::from("Commit & push"))
            .child(div().flex_1())
            .child(chevron(self.github.git_actions_open, theme)),
        );

        if self.github.git_actions_open {
            let mut actions = div()
                .id("github-git-actions")
                .mx(px(8.0))
                .mb(px(6.0))
                .p(px(5.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .rounded(px(9.0))
                .border_1()
                .border_color(crate::theme::hairline(0.08))
                .bg(crate::theme::wash(0.035));

            for (id, label, glyph, prompt) in [
                (
                    "commit",
                    "Commit",
                    icons::GIT_COMMIT,
                    "Commit the current changes with an appropriate commit message.",
                ),
                (
                    "push",
                    "Push",
                    icons::CLOUD,
                    "Push the current branch to its upstream remote.",
                ),
            ] {
                let prompt = prompt.to_string();
                actions = actions.child(
                    popover::menu_row(
                        theme,
                        false,
                        format!("github-git-action-{id}"),
                        cx.entity_id(),
                    )
                    .id(format!("github-git-action-{id}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.submit_github_prompt(prompt.clone(), cx);
                    }))
                    .child(icon(glyph).size(px(14.0)).text_color(theme.text_muted))
                    .child(SharedString::from(label)),
                );
            }

            if let Some(pr) = status.pull_request.as_ref() {
                let url = pr.url.clone();
                actions = actions.child(
                    popover::menu_row(theme, false, "github-git-action-open-pr", cx.entity_id())
                        .id("github-git-action-open-pr")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            cx.open_url(&url);
                            this.close_github_menu(cx);
                        }))
                        .child(
                            icon(icons::PULL_REQUEST)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Open PR")),
                );
            } else if !detached {
                let branch = status.branch.clone();
                actions = actions.child(
                    popover::menu_row(theme, false, "github-git-action-create-pr", cx.entity_id())
                        .id("github-git-action-create-pr")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.submit_github_prompt(format!(
                            "Create a pull request for the current changes on branch `{branch}`."
                        ), cx);
                        }))
                        .child(
                            icon(icons::PULL_REQUEST)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Create PR")),
                );
            }
            body = body.child(actions);
        }

        // ── Pull request ──
        let pr_count = status
            .pull_request
            .as_ref()
            .map(|pr| format!("#{}", pr.number));
        body = body.child(divider()).child(
            popover::menu_row(
                theme,
                self.github.pr_expanded,
                "github-pr-section-toggle",
                cx.entity_id(),
            )
            .id("github-pr-section-toggle")
            .mx(px(4.0))
            .mb(px(2.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.github.pr_expanded = !this.github.pr_expanded;
                cx.notify();
            }))
            .child(
                icon(icons::PULL_REQUEST)
                    .size(px(14.0))
                    .text_color(theme.text_muted),
            )
            .child(SharedString::from("Pull request"))
            .child(div().flex_1())
            .when_some(pr_count, |el, count| {
                el.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(count)),
                )
            })
            .child(chevron(self.github.pr_expanded, theme)),
        );
        if self.github.pr_expanded {
            match &status.pull_request {
                Some(pr) => {
                    body = body.child(self.github_pr_card(
                        pr,
                        &status.branch,
                        &status.repo_url,
                        status.insertions,
                        status.deletions,
                        theme,
                        cx,
                    ))
                }
                None if !detached => {
                    body = body.child(empty_note("No pull request for this branch", theme));
                }
                None => {
                    body = body.child(empty_note(
                        "Detached HEAD — no branch to open a PR from",
                        theme,
                    ));
                }
            }
        }

        // ── Recent commits: click pins the commit's diff in the right pane ──
        body = body.child(divider()).child(
            popover::menu_row(
                theme,
                self.github.commits_expanded,
                "github-commits-section-toggle",
                cx.entity_id(),
            )
            .id("github-commits-section-toggle")
            .mx(px(4.0))
            .mb(px(2.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.github.commits_expanded = !this.github.commits_expanded;
                cx.notify();
            }))
            .child(
                icon(icons::GIT_COMMIT)
                    .size(px(14.0))
                    .text_color(theme.text_muted),
            )
            .child(SharedString::from("Recent commits"))
            .child(div().flex_1())
            .when(!status.recent_commits.is_empty(), |el| {
                el.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(status.recent_commits.len().to_string())),
                )
            })
            .child(chevron(self.github.commits_expanded, theme)),
        );
        if self.github.commits_expanded {
            if status.recent_commits.is_empty() {
                body = body.child(empty_note("No commits yet", theme));
            }
            let now = chrono::Utc::now();
            for (ix, commit) in status.recent_commits.iter().enumerate() {
                let short: String = commit.sha.chars().take(7).collect();
                let ago = chrono::DateTime::parse_from_rfc3339(&commit.authored_at)
                    .ok()
                    .map(|t| crate::state::format_time_ago(t.with_timezone(&chrono::Utc), now));
                let commit_for_click = commit.clone();
                body = body.child(
                    popover::menu_row(theme, false, format!("github-commit-{ix}"), cx.entity_id())
                        .id(("github-commit-row", ix))
                        .mx(px(4.0))
                        .py(px(5.0))
                        .gap(px(8.0))
                        .text_size(px(12.5))
                        .when(can_open_diffs, |el| {
                            el.on_click(cx.listener(move |this, _, _, cx| {
                                this.close_github_menu(cx);
                                this.open_commit_from_github_menu(commit_for_click.clone(), cx);
                            }))
                        })
                        .when(!can_open_diffs, |el| el.cursor_default())
                        .child(
                            div()
                                .flex_none()
                                .px(px(5.0))
                                .rounded(px(4.0))
                                .bg(crate::theme::wash(0.07))
                                .text_size(px(11.0))
                                .font_family(theme.font_mono.clone())
                                .text_color(theme.text_muted)
                                .child(SharedString::from(short)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(commit.subject.clone())),
                        )
                        .when_some(ago, |el, ago| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_faint)
                                    .child(SharedString::from(ago)),
                            )
                        }),
                );
            }
        }

        // ── Changes: stats + proportion bar; click focuses the Git diff tab ──
        let (ins, del) = (status.insertions, status.deletions);
        body = body.child(divider()).child(
            popover::menu_row(theme, false, "github-changes", cx.entity_id())
                .id("github-changes-row")
                .mx(px(4.0))
                .mb(px(2.0))
                .when(can_open_working_tree_diff, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| {
                        this.close_github_menu(cx);
                        this.open_working_tree_diff(cx);
                    }))
                })
                .when(!can_open_working_tree_diff, |el| el.cursor_default())
                .child(
                    icon(icons::FILE_DIFF)
                        .size(px(15.0))
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(5.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .child(SharedString::from("Changes"))
                                        .when(!can_open_working_tree_diff, |el| {
                                            el.child(
                                                div()
                                                    .text_size(px(10.5))
                                                    .text_color(theme.text_faint)
                                                    .child(SharedString::from(
                                                        "Read-only branch preview",
                                                    )),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .gap(px(6.0))
                                        .text_size(px(12.0))
                                        .font_family(theme.font_mono.clone())
                                        .child(
                                            div()
                                                .text_color(theme.success)
                                                .child(SharedString::from(format!("+{ins}"))),
                                        )
                                        .child(
                                            div()
                                                .text_color(theme.danger)
                                                .child(SharedString::from(format!("−{del}"))),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .h(px(4.0))
                                .w_full()
                                .flex()
                                .gap(px(2.0))
                                .rounded_full()
                                .overflow_hidden()
                                .bg(crate::theme::wash(0.08))
                                .when(ins > 0, |el| {
                                    el.child(
                                        div()
                                            .h_full()
                                            .flex_grow(ins as f32)
                                            .flex_basis(px(0.0))
                                            .bg(theme.success),
                                    )
                                })
                                .when(del > 0, |el| {
                                    el.child(
                                        div()
                                            .h_full()
                                            .flex_grow(del as f32)
                                            .flex_basis(px(0.0))
                                            .bg(theme.danger),
                                    )
                                }),
                        ),
                )
                .when(can_open_working_tree_diff, |el| {
                    el.child(
                        icon(icons::ALT_ARROW_RIGHT)
                            .size(px(12.0))
                            .text_color(theme.text_faint),
                    )
                }),
        );

        body.into_any_element()
    }

    fn github_branch_picker(
        &mut self,
        status: &GitHubStatus,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected_branch = status.branch.clone();
        let checkout_branch = self.github.checkout_branch.clone();
        let branches = self.github.branches.clone();
        let viewing_other = checkout_branch
            .as_deref()
            .is_some_and(|branch| branch != selected_branch);
        let mut list = div()
            .id("github-branch-picker-scroll")
            .mx(px(8.0))
            .mb(px(6.0))
            .p(px(5.0))
            .max_h(px(260.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .overflow_y_scroll()
            .rounded(px(9.0))
            .border_1()
            .border_color(crate::theme::hairline(0.08))
            .bg(crate::theme::wash(0.035));

        if viewing_other && let Some(branch) = checkout_branch.as_ref() {
            list = list.child(
                div()
                    .px(px(8.0))
                    .py(px(5.0))
                    .text_size(px(10.5))
                    .text_color(theme.text_faint)
                    .child(SharedString::from(format!(
                        "Browsing only · checkout stays on {branch}"
                    ))),
            );
        }
        if let Some(error) = self.github.branches_error.clone() {
            list = list.child(
                div()
                    .px(px(12.0))
                    .py(px(6.0))
                    .text_size(px(11.5))
                    .text_color(theme.danger)
                    .child(error),
            );
        } else if self.github.branches_key.is_none() || self.github.branches_task.is_some() {
            list = list.child(empty_note("Loading branches…", theme));
        } else if branches.is_empty() {
            list = list.child(empty_note("No branches found", theme));
        } else {
            for (ix, branch) in branches.into_iter().enumerate() {
                let selected = branch == selected_branch;
                let is_checkout = checkout_branch.as_deref() == Some(branch.as_str());
                let select = branch.clone();
                list = list.child(
                    popover::menu_row(
                        theme,
                        selected,
                        format!("github-branch-{ix}"),
                        cx.entity_id(),
                    )
                    .id(("github-branch-row", ix))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_github_view_branch(select.clone(), cx);
                    }))
                    .child(
                        icon(if selected {
                            icons::CHECK
                        } else {
                            icons::GIT_BRANCH
                        })
                        .size(px(13.0))
                        .text_color(if selected {
                            theme.success
                        } else {
                            theme.text_muted
                        }),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .font_family(theme.font_mono.clone())
                            .text_size(px(11.5))
                            .child(SharedString::from(branch)),
                    )
                    .when(is_checkout && !selected, |el| {
                        el.child(
                            div()
                                .text_size(px(10.0))
                                .text_color(theme.text_faint)
                                .child(SharedString::from("checkout")),
                        )
                    }),
                );
            }
        }
        list.into_any_element()
    }

    fn icon_link(
        &self,
        id: &'static str,
        glyph: &'static str,
        url: String,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(id)
            .size(px(26.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(motion::hover_blend(
                id,
                crate::theme::wash(0.0),
                crate::theme::wash(0.10),
            ))
            .on_hover(motion::hover_listener(id, cx.entity_id()))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.open_url(&url);
                this.close_github_menu(cx);
            }))
            .child(icon(glyph).size(px(13.0)).text_color(theme.text_muted))
    }

    #[allow(clippy::too_many_arguments)]
    fn github_pr_card(
        &self,
        pr: &GitHubPullRequest,
        branch: &str,
        repo_url: &str,
        insertions: u64,
        deletions: u64,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let color = pr_state_color(pr, theme);
        let state = pr_state_label(pr);
        let checks = pr.checks;
        let (checks_color, checks_label) = if checks.failed > 0 {
            (theme.danger, format!("{} failing", checks.failed))
        } else if checks.pending > 0 {
            (theme.warning, format!("{} running", checks.pending))
        } else {
            (theme.success, "All checks passed".to_string())
        };
        let pr_surface = PullRequestSurface {
            pr: pr.clone(),
            branch: branch.to_string(),
            repo_url: repo_url.to_string(),
            insertions,
            deletions,
        };
        let fade = "github-pr-card";
        div()
            .id("github-pr-card")
            .mx(px(6.0))
            .mb(px(4.0))
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(7.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(crate::theme::hairline(0.10))
            .cursor_pointer()
            .bg(motion::hover_blend(
                fade,
                crate::theme::wash(0.03),
                crate::theme::wash(0.08),
            ))
            .on_hover(motion::hover_listener(fade, cx.entity_id()))
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.close_github_menu(cx);
                this.open_pull_request_surface(pr_surface.clone(), cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .px(px(6.0))
                            .py(px(1.0))
                            .rounded_full()
                            .bg(color.opacity(0.16))
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(color)
                            .child(icon(icons::PULL_REQUEST).size(px(11.0)).text_color(color))
                            .child(SharedString::from(state)),
                    )
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(format!("#{}", pr.number))),
                    )
                    .child(div().flex_1())
                    .child(
                        icon(icons::ARROW_UP_RIGHT)
                            .size(px(12.0))
                            .text_color(theme.text_faint),
                    ),
            )
            .child(
                div()
                    .line_clamp(2)
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(SharedString::from(pr.title.clone())),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(11.5))
                    .text_color(theme.text_muted)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.font_mono.clone())
                            .child(SharedString::from(if pr.base_ref.is_empty() {
                                branch.to_string()
                            } else {
                                format!("{} ← {branch}", pr.base_ref)
                            })),
                    )
                    .when(checks.total() > 0, |el| {
                        el.child(div().flex_1()).child(
                            div()
                                .flex_none()
                                .flex()
                                .items_center()
                                .gap(px(5.0))
                                .child(check_dot(checks_color))
                                .child(SharedString::from(checks_label))
                                .child(div().text_color(theme.text_faint).child(
                                    SharedString::from(format!(
                                        "{}/{}",
                                        checks.passed,
                                        checks.total()
                                    )),
                                )),
                        )
                    }),
            )
    }

    pub(super) fn render_pull_request_surface(
        &self,
        surface: &PullRequestSurface,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let pr = &surface.pr;
        let color = pr_state_color(pr, theme);
        let state = pr_state_label(pr);
        let checks = pr.checks;
        let (checks_color, checks_label) = if checks.failed > 0 {
            (theme.danger, format!("{} failing", checks.failed))
        } else if checks.pending > 0 {
            (theme.warning, format!("{} running", checks.pending))
        } else {
            (theme.success, "All checks passed".to_string())
        };
        let repo_name = surface
            .repo_url
            .strip_prefix("https://github.com/")
            .unwrap_or(&surface.repo_url)
            .to_string();
        let can_open_working_tree_diff = self.state.read(cx).selected_chat_row().is_some()
            && self.github.checkout_branch.as_deref() == Some(surface.branch.as_str());
        let url = pr.url.clone();

        div()
            .size_full()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .px(px(8.0))
                            .py(px(2.0))
                            .rounded_full()
                            .bg(color.opacity(0.16))
                            .text_size(px(11.5))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(color)
                            .child(icon(icons::PULL_REQUEST).size(px(12.0)).text_color(color))
                            .child(SharedString::from(state)),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(format!("#{}", pr.number))),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("pr-surface-open-browser")
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .border_1()
                            .border_color(crate::theme::hairline(0.12))
                            .text_size(px(11.5))
                            .text_color(theme.text_muted)
                            .cursor_pointer()
                            .hover(|s| s.bg(crate::theme::wash(0.08)).text_color(theme.text))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.open_url(&url);
                            }))
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child("GitHub")
                            .child(
                                icon(icons::ARROW_UP_RIGHT)
                                    .size(px(11.0))
                                    .text_color(theme.text_muted),
                            ),
                    ),
            )
            .child(
                div()
                    .text_size(px(16.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child(SharedString::from(pr.title.clone())),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(crate::theme::hairline(0.10))
                    .bg(crate::theme::wash(0.03))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child("Repository"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(SharedString::from(repo_name)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child("Branches"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_family(theme.font_mono.clone())
                                    .text_color(theme.text)
                                    .child(SharedString::from(if pr.base_ref.is_empty() {
                                        surface.branch.clone()
                                    } else {
                                        format!("{} ← {}", pr.base_ref, surface.branch)
                                    })),
                            ),
                    )
                    .when(checks.total() > 0, |el| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.text_muted)
                                        .child("Checks"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .text_size(px(12.0))
                                        .child(check_dot(checks_color))
                                        .child(SharedString::from(checks_label))
                                        .child(div().text_color(theme.text_faint).child(
                                            SharedString::from(format!(
                                                "{}/{}",
                                                checks.passed,
                                                checks.total()
                                            )),
                                        )),
                                ),
                        )
                    })
                    .when_some(pr.review_decision.as_ref(), |el, decision| {
                        el.child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.text_muted)
                                        .child("Review"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.text)
                                        .child(SharedString::from(decision.replace('_', " "))),
                                ),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child("Changes"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(12.0))
                                    .child(div().text_color(theme.success).child(
                                        SharedString::from(format!("+{}", surface.insertions)),
                                    ))
                                    .child(div().text_color(theme.danger).child(
                                        SharedString::from(format!("−{}", surface.deletions)),
                                    )),
                            ),
                    ),
            )
            .when(can_open_working_tree_diff, |el| {
                el.child(
                    div()
                        .id("pr-surface-open-diff")
                        .px(px(12.0))
                        .py(px(8.0))
                        .rounded(px(8.0))
                        .border_1()
                        .border_color(crate::theme::hairline(0.12))
                        .bg(crate::theme::wash(0.05))
                        .cursor_pointer()
                        .hover(|s| s.bg(crate::theme::wash(0.10)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_working_tree_diff(cx);
                        }))
                        .flex()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .text_size(px(12.5))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(
                            icon(icons::FILE_DIFF)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        )
                        .child("View working tree diff"),
                )
            })
            .into_any_element()
    }
}

const MENU_WIDTH: f32 = 340.0;

fn pr_state_color(pr: &GitHubPullRequest, theme: &Theme) -> gpui::Hsla {
    match pr.state.as_str() {
        // GitHub's merged purple.
        "MERGED" => gpui::hsla(270.0 / 360.0, 0.6, 0.65, 1.0),
        "CLOSED" => theme.danger,
        _ if pr.checks.failed > 0 || pr.review_decision.as_deref() == Some("CHANGES_REQUESTED") => {
            theme.danger
        }
        _ if pr.is_draft
            || pr.checks.pending > 0
            || pr.review_decision.as_deref() == Some("REVIEW_REQUIRED") =>
        {
            theme.warning
        }
        _ => theme.success,
    }
}

fn pr_state_label(pr: &GitHubPullRequest) -> &'static str {
    match pr.state.as_str() {
        "MERGED" => "Merged",
        "CLOSED" => "Closed",
        _ if pr.review_decision.as_deref() == Some("CHANGES_REQUESTED") => "Changes requested",
        _ if pr.checks.failed > 0 => "Checks failing",
        _ if pr.review_decision.as_deref() == Some("REVIEW_REQUIRED") => "In review",
        _ if pr.checks.pending > 0 => "Checks running",
        _ if pr.is_draft => "Draft",
        _ => "Open",
    }
}

fn divider() -> impl IntoElement {
    div()
        .h(px(1.0))
        .mx(px(8.0))
        .my(px(4.0))
        .bg(crate::theme::hairline(0.08))
}

fn empty_note(text: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .px(px(12.0))
        .pb(px(6.0))
        .text_size(px(12.0))
        .text_color(theme.text_muted)
        .child(SharedString::from(text))
}

fn chevron(open: bool, theme: &Theme) -> impl IntoElement {
    let angle = if open { std::f32::consts::PI } else { 0.0 };
    icon(icons::ALT_ARROW_DOWN)
        .size(px(11.0))
        .text_color(theme.text_muted)
        .with_transformation(gpui::Transformation::rotate(gpui::radians(angle)))
}

/// Ring + center dot — t3code's checks-status glyph.
fn check_dot(color: gpui::Hsla) -> impl IntoElement {
    div()
        .size(px(11.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(color)
        .child(div().size(px(4.0)).rounded_full().bg(color))
}

/// Percent-encode the few characters that would break a GitHub ref URL.
#[cfg(test)]
fn encode_ref(branch: &str) -> String {
    let mut out = String::with_capacity(branch.len());
    for ch in branch.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '#' => out.push_str("%23"),
            '?' => out.push_str("%3F"),
            ' ' => out.push_str("%20"),
            _ => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{encode_ref, pr_state_label};
    use komet_proto::{GitHubChecks, GitHubPullRequest};

    fn pr(state: &str, checks: GitHubChecks, review_decision: Option<&str>) -> GitHubPullRequest {
        GitHubPullRequest {
            number: 1,
            title: String::new(),
            url: String::new(),
            state: state.into(),
            is_draft: false,
            base_ref: "main".into(),
            checks,
            review_decision: review_decision.map(str::to_string),
        }
    }

    #[test]
    fn pull_request_status_follows_checks_reviews_and_merge_state() {
        assert_eq!(
            pr_state_label(&pr("OPEN", GitHubChecks::default(), None)),
            "Open"
        );
        assert_eq!(
            pr_state_label(&pr(
                "OPEN",
                GitHubChecks::default(),
                Some("REVIEW_REQUIRED")
            )),
            "In review"
        );
        assert_eq!(
            pr_state_label(&pr(
                "OPEN",
                GitHubChecks {
                    failed: 1,
                    ..GitHubChecks::default()
                },
                None
            )),
            "Checks failing"
        );
        assert_eq!(
            pr_state_label(&pr(
                "OPEN",
                GitHubChecks::default(),
                Some("CHANGES_REQUESTED")
            )),
            "Changes requested"
        );
        assert_eq!(
            pr_state_label(&pr(
                "MERGED",
                GitHubChecks {
                    failed: 1,
                    ..GitHubChecks::default()
                },
                None
            )),
            "Merged"
        );
    }

    #[test]
    fn branch_refs_encode_url_breaking_characters() {
        assert_eq!(encode_ref("feat/github-link"), "feat/github-link");
        assert_eq!(encode_ref("fix#1 a?b%"), "fix%231%20a%3Fb%25");
    }
}
