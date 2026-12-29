//! Titlebar Overview control: a single document mark left of the right-pane
//! toggle, always visible in session views. Its dropdown combines the Terminal
//! toggle with project actions, the active checkout's GitHub card — branch,
//! pull request with checks, recent commits, and uncommitted/branch diff stats
//! — plus the current chat plan, routing clicks to the terminal dock, external
//! apps, GitHub (browser), or the right pane's Git surfaces.

use gpui::InteractiveElement;
use komet_proto::{
    GitCommitResult, GitFileChange, GitHistoryCommit, GitHubCheck, GitHubPullRequest,
    GitHubReviewComment, GitHubStatus, GitWorkingTreeStatus,
};

use super::*;

/// `(repo_path, target_device_id)` — the checkout the control describes.
type GitHubKey = (String, Option<String>);

fn pull_request_form(status: &GitHubStatus) -> String {
    let base = status
        .pull_request
        .as_ref()
        .map(|pr| pr.base_ref.as_str())
        .filter(|base| !base.is_empty())
        .unwrap_or("main");
    let title = status
        .recent_commits
        .first()
        .map(|commit| commit.subject.trim())
        .filter(|subject| !subject.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Changes on {}", status.branch));
    let description = format!(
        "Summarize the changes on `{}`.\n\nDiff summary: +{} / -{} lines.",
        status.branch, status.insertions, status.deletions
    );
    format!(
        "Create a pull request for `{}`. Edit the values below before sending. \
         Sending this form is explicit confirmation to create the PR with these exact values; \
         do not create it before then.\n\n\
         Base: {base}\n\
         Title: {title}\n\
         Description:\n{description}\n\
         Draft: no",
        status.branch
    )
}

fn failing_check_prompt(check: &GitHubCheck, pr: &GitHubPullRequest) -> String {
    let link = check
        .details_url
        .as_deref()
        .unwrap_or("(no details URL available)");
    format!(
        "Investigate the failing check `{}` ({}) for PR #{}: {}. \
         Read the check logs if available and report the relevant failure before proposing a fix.",
        check.name, check.conclusion, pr.number, link
    )
}

fn review_comment_prompt(comment: &GitHubReviewComment, pr: &GitHubPullRequest) -> String {
    let line = comment
        .line
        .map(|line| line.to_string())
        .unwrap_or_else(|| "outdated line".to_string());
    format!(
        "Review this comment on PR #{} and propose a response or fix; do not make unrelated \
         changes.\n\n\
         Author: {}\n\
         File: {}:{line}\n\
         Comment: {}\n\
         Diff context:\n{}\n\
         Link: {}",
        pr.number, comment.author, comment.path, comment.body, comment.diff_hunk, comment.url
    )
}

fn commit_failure_prompt(repo: &str, branch: &str, files: &[String], output: &str) -> String {
    format!(
        "A confirmed Git commit failed in `{repo}` on `{branch}`. Diagnose the failure from the \
         hook/commit output and propose the smallest fix. Do not retry the commit or change the \
         staged index without asking me.\n\n\
         Staged files:\n{}\n\n\
         Commit output:\n```text\n{}\n```",
        files
            .iter()
            .map(|path| format!("- {path}"))
            .collect::<Vec<_>>()
            .join("\n"),
        output
    )
}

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
    device_picker_open: bool,
    git_actions_open: bool,
    pr_expanded: bool,
    commits_expanded: bool,
    subagents_collapsed: bool,
    open_project_error: Option<SharedString>,
    source_control_open: bool,
    working_tree_key: Option<GitHubKey>,
    working_tree: Option<GitWorkingTreeStatus>,
    working_tree_loading: bool,
    working_tree_error: Option<SharedString>,
    working_tree_task: Option<Task<()>>,
    working_tree_revision: u64,
    mutation_task: Option<Task<()>>,
    commit_message: Option<Entity<ComposerInput>>,
    commit_confirmation_open: bool,
    commit_task: Option<Task<()>>,
    commit_error: Option<SharedString>,
    commit_success: Option<SharedString>,
}

impl Shell {
    /// Resolve the selected chat's working directory (its worktree) or fall
    /// back to the selected project folder, relayed to the owning device.
    fn project_target(&self, cx: &App, require_git: bool) -> Option<GitHubKey> {
        let state = self.state.read(cx);
        let space = state.selected_space_row()?;
        if require_git && !space.git_detected {
            return None;
        }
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

    fn github_target(&self, cx: &App) -> Option<GitHubKey> {
        self.project_target(cx, true)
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
            self.github.source_control_open = false;
            self.github.pr_expanded = false;
            self.github.commits_expanded = false;
            self.github.working_tree_key = None;
            self.github.working_tree = None;
            self.github.working_tree_loading = false;
            self.github.working_tree_error = None;
            self.github.working_tree_task = None;
            self.github.working_tree_revision = self.github.working_tree_revision.saturating_add(1);
            self.github.commit_confirmation_open = false;
            self.github.commit_message = None;
            self.github.commit_error = None;
            self.github.commit_success = None;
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
        let open = !self.github.branch_picker_open;
        self.close_github_sections();
        self.github.branch_picker_open = open;
        if self.github.branch_picker_open
            && let Some(key) = self.github_target(cx)
        {
            self.ensure_github_branches(key, true, cx);
        }
        cx.notify();
    }

    fn close_github_sections(&mut self) {
        self.github.device_picker_open = false;
        self.github.branch_picker_open = false;
        self.github.git_actions_open = false;
        self.github.source_control_open = false;
        self.github.pr_expanded = false;
        self.github.commits_expanded = false;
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
        self.close_github_sections();
        if self.github_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.github_menu);
        }
        cx.notify();
    }

    fn request_open_project(&mut self, target: &'static str, cx: &mut Context<Self>) {
        let Some(key) = self.project_target(cx, false) else {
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
                if shell.project_target(cx, false).as_ref() != Some(&key) {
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

    fn stage_github_prompt(&mut self, prompt: String, cx: &mut Context<Self>) {
        self.close_github_menu(cx);
        self.composer
            .update(cx, |composer, cx| composer.stage_action_prompt(prompt, cx));
    }

    fn ensure_git_working_tree(&mut self, key: GitHubKey, force: bool, cx: &mut Context<Self>) {
        if !force
            && self.github.working_tree_key.as_ref() == Some(&key)
            && (self.github.working_tree.is_some() || self.github.working_tree_loading)
        {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.github.working_tree_revision = self.github.working_tree_revision.saturating_add(1);
        let revision = self.github.working_tree_revision;
        self.github.working_tree_key = Some(key.clone());
        self.github.working_tree = None;
        self.github.working_tree_loading = true;
        self.github.working_tree_error = None;
        self.github.working_tree_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            params.insert("repoPath".into(), key.0.clone().into());
            if let Some(device_id) = key.1.clone() {
                params.insert("targetDeviceId".into(), device_id.into());
            }
            let result = engine
                .client()
                .call(
                    methods::GET_GIT_WORKING_TREE,
                    serde_json::Value::Object(params),
                )
                .await;
            this.update(cx, |shell, cx| {
                if shell.github.working_tree_key.as_ref() != Some(&key) {
                    return;
                }
                if shell.github.working_tree_revision != revision {
                    return;
                }
                shell.github.working_tree_task = None;
                shell.github.working_tree_loading = false;
                match result.map(serde_json::from_value::<GitWorkingTreeStatus>) {
                    Ok(Ok(status)) => {
                        shell.github.working_tree = Some(status);
                        shell.github.working_tree_error = None;
                    }
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "Git working-tree response was invalid");
                        shell.github.working_tree_error =
                            Some("Could not read the Git working tree".into());
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Git working-tree lookup failed");
                        shell.github.working_tree_error = Some(error.to_string().into());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn change_git_stage(&mut self, file: GitFileChange, stage: bool, cx: &mut Context<Self>) {
        let Some(key) = self.github.working_tree_key.clone() else {
            return;
        };
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let mut paths = vec![file.path];
        if let Some(old_path) = file.old_path {
            paths.push(old_path);
        }
        let method = if stage {
            methods::GIT_STAGE_PATHS
        } else {
            methods::GIT_UNSTAGE_PATHS
        };
        self.github.mutation_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            params.insert("repoPath".into(), key.0.clone().into());
            params.insert("paths".into(), serde_json::json!(paths));
            if let Some(device_id) = key.1.clone() {
                params.insert("targetDeviceId".into(), device_id.into());
            }
            let result = engine
                .client()
                .call(method, serde_json::Value::Object(params))
                .await;
            this.update(cx, |shell, cx| {
                shell.github.mutation_task = None;
                if shell.github.working_tree_key.as_ref() != Some(&key) {
                    cx.notify();
                    return;
                }
                if let Err(error) = result {
                    tracing::warn!(%error, stage, "Git stage operation failed");
                    shell.github.working_tree_error = Some(error.to_string().into());
                } else {
                    shell.github.working_tree_error = None;
                    shell.github.commit_error = None;
                    shell.github.commit_success = None;
                    shell.ensure_git_working_tree(key.clone(), true, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn confirm_git_commit(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.github.working_tree_key.clone() else {
            return;
        };
        let Some(status) = self.github.working_tree.clone() else {
            return;
        };
        let Some(index_tree) = status.index_tree else {
            self.github.working_tree_error =
                Some("Resolve staged conflicts before committing.".into());
            return;
        };
        let Some(input) = self.github.commit_message.clone() else {
            return;
        };
        let message = input.read(cx).text().trim().to_owned();
        let expected_paths: Vec<String> = status
            .files
            .iter()
            .filter(|file| file.staged)
            .map(|file| file.path.clone())
            .collect();
        if message.is_empty() || expected_paths.is_empty() {
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.github.commit_confirmation_open = false;
        self.github.commit_error = None;
        self.github.commit_success = None;
        self.github.commit_task = Some(cx.spawn(async move |this, cx| {
            let mut params = serde_json::Map::new();
            params.insert("repoPath".into(), key.0.clone().into());
            params.insert("message".into(), message.into());
            params.insert("expectedPaths".into(), serde_json::json!(expected_paths));
            params.insert("expectedIndexTree".into(), index_tree.into());
            if let Some(device_id) = key.1.clone() {
                params.insert("targetDeviceId".into(), device_id.into());
            }
            let result = engine
                .client()
                .call(methods::GIT_COMMIT, serde_json::Value::Object(params))
                .await
                .map_err(|error| error.to_string())
                .and_then(|value| {
                    serde_json::from_value::<GitCommitResult>(value)
                        .map_err(|error| format!("Invalid Git commit response: {error}"))
                });
            this.update(cx, |shell, cx| {
                shell.github.commit_task = None;
                if shell.github.working_tree_key.as_ref() != Some(&key) {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(commit) => {
                        shell.github.commit_success = Some(
                            format!(
                                "Committed {} — {}",
                                commit.sha.chars().take(7).collect::<String>(),
                                commit.summary
                            )
                            .into(),
                        );
                        shell.github.commit_error = None;
                        if let Some(input) = shell.github.commit_message.as_ref() {
                            input.update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "native Git commit failed");
                        shell.github.commit_error = Some(error.into());
                    }
                }
                shell.ensure_git_working_tree(key.clone(), true, cx);
                cx.notify();
            })
            .ok();
        }));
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

    /// The titlebar Overview trigger, always visible in session views so
    /// Terminal and GitHub actions are accessible everywhere.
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
        let trigger = div()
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
        trigger.into_any_element()
    }

    pub(super) fn render_overview_menu_layer(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if self.github_menu.get().is_none() {
            return None;
        }

        let target = self.github_target(cx);
        let closing = self.github_menu.closing_since();
        let menu = self.render_overview_menu(target, theme, cx);
        Some(popover::anchored_menu_below_window_end(
            "overview-menu",
            menu,
            closing,
            px(Theme::TITLEBAR_HEIGHT + 8.0),
        ))
    }

    fn render_overview_menu(
        &mut self,
        target: Option<GitHubKey>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let has_project = self.project_target(cx, false).is_some();
        let (machine, active_workspace, active_workspace_label, workspaces) = {
            let state = self.state.read(cx);
            let machine = if has_project {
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
            (
                machine,
                state.active_workspace.clone(),
                SharedString::from(state.active_workspace_label()),
                state.workspace_switcher(),
            )
        };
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
            .child(popover::menu_heading(theme, "Overview"));

        if let Some(machine) = machine {
            body = body.child(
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

        let device_picker_open = self.github.device_picker_open;
        let mut device_switcher = popover::menu_row(
            theme,
            device_picker_open,
            "overview-device-switcher",
            cx.entity_id(),
        )
        .id("overview-device-switcher")
        .flex_1()
        .on_click(cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            let open = !this.github.device_picker_open;
            this.close_github_sections();
            this.github.device_picker_open = open;
            cx.notify();
        }))
        .child(
            icon(
                if active_workspace == komet_engine::environments::LOCAL_ENV_ID {
                    icons::MONITOR
                } else {
                    icons::CLOUD
                },
            )
            .size(px(15.0))
            .text_color(theme.text_muted),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(active_workspace_label),
        )
        .child(chevron(device_picker_open, theme));
        let add_device = popover::menu_row(theme, false, "overview-add-device", cx.entity_id())
            .id("overview-add-device")
            .size(px(30.0))
            .flex_none()
            .justify_center()
            .aria_label("Add a device")
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.close_github_menu(cx);
                this.open_settings(SettingsSection::Sync, cx);
            }))
            .child(
                icon(icons::PLUS)
                    .size(px(15.0))
                    .text_color(theme.text_muted),
            );
        if device_picker_open {
            let mut device_list = div()
                .id("overview-device-list")
                .mx(px(4.0))
                .mb(px(6.0))
                .p(px(4.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .max_h(px(180.0))
                .overflow_y_scroll()
                .child(popover::menu_heading(theme, "Devices"));
            for row in workspaces {
                let is_local = row.id == komet_engine::environments::LOCAL_ENV_ID;
                let active = row.id == active_workspace;
                let label: SharedString = if is_local {
                    "This Computer".into()
                } else if row.label.trim().is_empty() {
                    "Remote device".into()
                } else {
                    row.label.clone().into()
                };
                let secondary = if is_local {
                    Some(row.label.clone())
                } else if row.host.is_empty() {
                    None
                } else {
                    Some(row.host.clone())
                };
                let env_id = row.id.clone();
                let row_key: SharedString = format!("overview-device-{}", row.id).into();
                device_list = device_list.child(
                    popover::menu_row(theme, active, row_key.clone(), cx.entity_id())
                        .id(row_key)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.close_github_menu(cx);
                            this.select_workspace(&env_id, cx);
                        }))
                        .child(
                            icon(if is_local {
                                icons::MONITOR
                            } else {
                                icons::CLOUD
                            })
                            .size(px(14.0))
                            .flex_none()
                            .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(div().text_size(px(12.0)).truncate().child(label))
                                .when_some(secondary, |el, text| {
                                    el.child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(theme.text_muted)
                                            .truncate()
                                            .child(SharedString::from(text)),
                                    )
                                }),
                        )
                        .child(self.workspace_dot(row.status, theme)),
                );
            }
            let device_list = popover::opaque_popover_card(theme)
                .w(px(MENU_WIDTH))
                .child(device_list);
            device_switcher =
                device_switcher
                    .relative()
                    .child(popover::anchored_menu_above_unfrosted(
                        "overview-device-list",
                        device_list.into_any_element(),
                        None,
                    ));
        }
        body = body.child(
            div()
                .flex()
                .items_center()
                .mx(px(4.0))
                .mb(px(2.0))
                .child(device_switcher)
                .child(add_device),
        );
        body = body.child(terminal_btn);

        let open_project = cx.listener(|this, _, _, cx| {
            cx.stop_propagation();
            this.close_github_menu(cx);
            this.request_open_project("vsCode", cx);
        });
        let mut open_vscode =
            popover::menu_row(theme, false, "overview-open-vscode", cx.entity_id())
                .id("overview-open-vscode")
                .flex_1()
                .min_w_0()
                .aria_label("Open project in Visual Studio Code")
                .child(
                    icon(icons::VSCODE_MARK)
                        .size(px(14.0))
                        .text_color(if has_project {
                            theme.text
                        } else {
                            theme.text_muted
                        }),
                )
                .child(SharedString::from("Open in VS Code"));
        if has_project {
            open_vscode = open_vscode.on_click(open_project);
        } else {
            open_vscode = open_vscode.opacity(0.5);
        }
        let mut ide_arrow = div()
            .id("overview-open-ide-arrow")
            .size(px(30.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.0))
            .bg(motion::hover_blend(
                "overview-open-ide-arrow",
                crate::theme::wash(0.0),
                crate::theme::wash(0.10),
            ))
            .aria_label("Choose application to open project")
            .aria_expanded(self.github.ide_picker_open)
            .child(chevron(self.github.ide_picker_open, theme));
        if has_project {
            ide_arrow = ide_arrow
                .cursor_pointer()
                .on_hover(motion::hover_listener(
                    "overview-open-ide-arrow",
                    cx.entity_id(),
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.github.ide_picker_open = !this.github.ide_picker_open;
                    cx.notify();
                }));
        } else {
            ide_arrow = ide_arrow.opacity(0.5);
        }
        if has_project && self.github.ide_picker_open {
            ide_arrow = ide_arrow
                .relative()
                .child(popover::anchored_menu_above_unfrosted(
                    "overview-project-picker-popover",
                    self.render_project_picker(theme, cx),
                    None,
                ));
        }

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

        if self.state.read(cx).selected_chat.is_some() {
            let rows = self.transcript.read(cx).subagent_rows_all(cx);
            body = body
                .child(divider())
                .child(self.render_overview_subagents(&rows, theme, cx));
        }

        if let Some(key) = target.clone() {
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
            } else {
                body = body
                    .child(divider())
                    .child(empty_note("GitHub status will appear here.", theme));
            }
        } else {
            body = body.child(divider()).child(empty_note(
                "Branch, pull requests and changes appear when this project has a Git checkout.",
                theme,
            ));
        }

        if target.is_some() {
            body = body
                .child(divider())
                .child(self.render_source_control(theme, cx));
        }

        if let Some(plan) = self.render_plan_card(cx) {
            body = body.child(divider()).child(plan);
        }

        popover::opaque_popover_card(theme)
            .w(px(MENU_WIDTH))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_github_menu(cx)))
            .child(body)
            .into_any_element()
    }

    fn render_overview_subagents(
        &mut self,
        rows: &[crate::transcript::SubagentRowData],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use komet_doc::SubagentStatus;

        let open = !self.github.subagents_collapsed;
        let mut section = div()
            .id("overview-subagents")
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                popover::menu_row(
                    theme,
                    false,
                    "overview-subagents-toggle",
                    cx.entity_id(),
                )
                .id("overview-subagents-toggle")
                .mx(px(4.0))
                .mb(px(2.0))
                .aria_expanded(open)
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.github.subagents_collapsed = !this.github.subagents_collapsed;
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(10.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text_muted.opacity(0.6))
                        .child(SharedString::from(popover::tracked_upper(&format!(
                            "Subagents · {}",
                            rows.len()
                        )))),
                )
                .child(chevron(open, theme)),
            );
        if self.github.subagents_collapsed {
            return section.into_any_element();
        }
        if rows.is_empty() {
            return section
                .child(empty_note("No subagents in this session", theme))
                .into_any_element();
        }
        for row in rows {
            let status = row
                .spawn
                .status
                .or(row.live.as_ref().map(|live| live.status));
            let tint = match status {
                Some(SubagentStatus::Running) => theme.busy,
                Some(SubagentStatus::Done) => theme.success,
                Some(SubagentStatus::Failed) => theme.danger,
                None => theme.text_muted,
            };
            let label = crate::subagent::subagent_status_label(
                row.spawn.status,
                row.live.as_ref(),
                row.spawn.duration_ms,
            )
            .unwrap_or_default();
            let key = SharedString::from(format!(
                "overview-subagent-{}",
                row.spawn.parent_tool_use_id
            ));
            let click_row = row.clone();
            section = section.child(
                popover::menu_row(theme, false, key.clone(), cx.entity_id())
                    .id(key)
                    .mx(px(4.0))
                    .mb(px(2.0))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.close_github_menu(cx);
                        this.open_subagent_tab(&click_row, cx);
                    }))
                    .child(div().flex_none().size(px(6.0)).rounded_full().bg(tint))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(12.0))
                                    .text_color(theme.text)
                                    .child(row.spawn.title.clone()),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(px(10.5))
                                    .text_color(tint)
                                    .child(SharedString::from(label)),
                            ),
                    ),
            );
        }
        section.into_any_element()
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
            .bg(theme.surface_dialog.opacity(1.0));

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

    fn render_source_control(&mut self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let open = self.github.source_control_open;
        let toggle = popover::menu_row(
            theme,
            open,
            "overview-source-control-toggle",
            cx.entity_id(),
        )
        .id("overview-source-control-toggle")
        .mx(px(4.0))
        .mb(px(2.0))
        .on_click(cx.listener(|this, _, _, cx| {
            let open = !this.github.source_control_open;
            this.close_github_sections();
            this.github.source_control_open = open;
            if open {
                if this.github.commit_message.is_none() {
                    this.github.commit_message =
                        Some(cx.new(|cx| ComposerInput::new("Commit message (required)", cx)));
                }
                if let Some(key) = this.github_target(cx) {
                    this.ensure_git_working_tree(key, false, cx);
                }
            }
            cx.notify();
        }))
        .child(
            icon(icons::GIT_COMMIT)
                .size(px(15.0))
                .text_color(theme.text_muted),
        )
        .child(SharedString::from("Source Control"))
        .child(div().flex_1())
        .child(chevron(open, theme));

        if !open {
            return toggle.into_any_element();
        }

        let status = self.github.working_tree.clone();
        let busy = self.github.mutation_task.is_some() || self.github.commit_task.is_some();
        let staged: Vec<GitFileChange> = status
            .as_ref()
            .into_iter()
            .flat_map(|status| status.files.iter())
            .filter(|file| file.staged)
            .cloned()
            .collect();
        let input = self.github.commit_message.clone().unwrap_or_else(|| {
            let input = cx.new(|cx| ComposerInput::new("Commit message (required)", cx));
            self.github.commit_message = Some(input.clone());
            input
        });
        let message = input.read(cx).text().trim().to_owned();
        let can_commit = !staged.is_empty()
            && status
                .as_ref()
                .is_some_and(|status| status.index_tree.is_some())
            && !message.is_empty()
            && !busy;

        let mut panel = div()
            .id("overview-source-control")
            .mx(px(8.0))
            .mb(px(6.0))
            .p(px(8.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .rounded(px(9.0))
            .border_1()
            .border_color(crate::theme::hairline(0.08))
            .bg(crate::theme::wash(0.035));

        if self.github.working_tree_loading {
            panel = panel.child(empty_note("Loading changed files…", theme));
        } else if let Some(error) = &self.github.working_tree_error {
            panel = panel.child(
                div()
                    .text_size(px(11.0))
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
        } else if let Some(status) = &status {
            panel = panel.child(
                div()
                    .flex()
                    .items_center()
                    .child(popover::menu_heading(theme, "Changes")),
            );
            if status.files.is_empty() {
                panel = panel.child(empty_note("No modified files", theme));
            } else {
                let mut files = div()
                    .id("overview-source-control-files")
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .max_h(px(150.0))
                    .overflow_y_scroll();
                for (file_index, file) in status.files.iter().enumerate() {
                    let code = format!("{}{}", file.index_status, file.worktree_status);
                    let mut actions = div().flex().items_center().gap(px(3.0));
                    if file.staged {
                        let file_for_action = file.clone();
                        actions = actions.child(
                            div()
                                .id(("source-control-unstage", file_index))
                                .px(px(5.0))
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .text_size(px(10.0))
                                .text_color(if busy { theme.text_faint } else { theme.accent })
                                .when(!busy, |el| {
                                    el.hover(|style| style.bg(crate::theme::wash(0.07)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.change_git_stage(
                                                file_for_action.clone(),
                                                false,
                                                cx,
                                            );
                                        }))
                                })
                                .child("Unstage"),
                        );
                    }
                    if file.unstaged {
                        let file_for_action = file.clone();
                        actions = actions.child(
                            div()
                                .id(("source-control-stage", file_index))
                                .px(px(5.0))
                                .py(px(3.0))
                                .rounded(px(5.0))
                                .cursor_pointer()
                                .text_size(px(10.0))
                                .text_color(if busy { theme.text_faint } else { theme.accent })
                                .when(!busy, |el| {
                                    el.hover(|style| style.bg(crate::theme::wash(0.07)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.change_git_stage(
                                                file_for_action.clone(),
                                                true,
                                                cx,
                                            );
                                        }))
                                })
                                .child("Stage"),
                        );
                    }
                    files = files.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .px(px(4.0))
                            .py(px(2.0))
                            .child(
                                div()
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(10.0))
                                    .text_color(theme.text_faint)
                                    .child(code),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_family(theme.font_mono.clone())
                                    .text_size(px(10.5))
                                    .text_color(theme.text)
                                    .child(SharedString::from(file.path.clone())),
                            )
                            .child(actions),
                    );
                }
                panel = panel.child(files);
            }

            if status.index_tree.is_none() {
                panel = panel.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme.warning)
                        .child("Resolve staged conflicts before committing."),
                );
            }

            panel = panel
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme.text_muted)
                        .child(format!("Staged files: {}", staged.len())),
                )
                .child(
                    div()
                        .min_h(px(50.0))
                        .max_h(px(110.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(theme.border)
                        .px(px(6.0))
                        .py(px(4.0))
                        .child(input.clone()),
                );

            if self.github.commit_confirmation_open {
                let mut confirmation = div()
                    .id("overview-commit-confirmation")
                    .p(px(7.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .rounded(px(7.0))
                    .border_1()
                    .border_color(theme.warning.opacity(0.5))
                    .bg(crate::theme::wash(0.05))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("Confirm this commit"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(theme.text_muted)
                            .child(format!("Message: {message}")),
                    );
                for file in &staged {
                    confirmation = confirmation.child(
                        div()
                            .font_family(theme.font_mono.clone())
                            .text_size(px(10.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(file.path.clone())),
                    );
                }
                panel = panel.child(confirmation);
                let cancel = cx.entity().clone();
                panel = panel.child(
                    div()
                        .flex()
                        .justify_end()
                        .gap(px(6.0))
                        .child(
                            div()
                                .id("overview-commit-cancel")
                                .px(px(8.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .text_size(px(10.5))
                                .text_color(theme.text_muted)
                                .hover(|style| style.bg(crate::theme::wash(0.07)))
                                .on_click(move |_, _, cx| {
                                    cancel.update(cx, |this, cx| {
                                        this.github.commit_confirmation_open = false;
                                        cx.notify();
                                    });
                                })
                                .child("Cancel"),
                        )
                        .child(
                            div()
                                .id("overview-commit-confirm")
                                .px(px(9.0))
                                .py(px(5.0))
                                .rounded(px(6.0))
                                .cursor_pointer()
                                .bg(theme.accent)
                                .text_size(px(10.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.on_accent)
                                .when(can_commit, |el| {
                                    el.on_click(cx.listener(|this, _, _, cx| {
                                        this.confirm_git_commit(cx);
                                    }))
                                })
                                .when(!can_commit, |el| el.opacity(0.5))
                                .child("Confirm commit"),
                        ),
                );
            } else {
                let surface = cx.entity().clone();
                panel = panel.child(
                    div()
                        .id("overview-commit-prepare")
                        .px(px(9.0))
                        .py(px(6.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .bg(if can_commit {
                            theme.accent
                        } else {
                            theme.surface_raised
                        })
                        .text_size(px(11.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if can_commit {
                            theme.on_accent
                        } else {
                            theme.text_faint
                        })
                        .when(can_commit, |el| {
                            el.on_click(move |_, _, cx| {
                                surface.update(cx, |this, cx| {
                                    this.github.commit_confirmation_open = true;
                                    cx.notify();
                                });
                            })
                        })
                        .child(if busy {
                            "Committing…"
                        } else {
                            "Review and commit…"
                        }),
                );
            }
        }

        if let Some(error) = &self.github.commit_error {
            panel = panel.child(
                div()
                    .id("overview-commit-hook-output")
                    .max_h(px(100.0))
                    .overflow_y_scroll()
                    .rounded(px(6.0))
                    .bg(crate::theme::wash(0.06))
                    .p(px(6.0))
                    .font_family(theme.font_mono.clone())
                    .text_size(px(10.0))
                    .text_color(theme.danger)
                    .child(error.clone()),
            );
            let prompt = commit_failure_prompt(
                self.github
                    .working_tree_key
                    .as_ref()
                    .map(|key| key.0.as_str())
                    .unwrap_or("the current checkout"),
                status
                    .as_ref()
                    .map_or("HEAD", |status| status.branch.as_str()),
                &staged
                    .iter()
                    .map(|file| file.path.clone())
                    .collect::<Vec<_>>(),
                error,
            );
            let send = cx.entity().clone();
            panel = panel.child(
                popover::menu_row(theme, false, "overview-commit-send-error", cx.entity_id())
                    .id("overview-commit-send-error")
                    .on_click(move |_, _, cx| {
                        send.update(cx, |this, cx| {
                            this.stage_github_prompt(prompt.clone(), cx);
                        });
                    })
                    .child(
                        icon(icons::CHAT_ROUND_LINE)
                            .size(px(13.0))
                            .text_color(theme.text_muted),
                    )
                    .child("Send hook output to agent"),
            );
        }
        if let Some(success) = &self.github.commit_success {
            panel = panel.child(
                div()
                    .text_size(px(10.5))
                    .text_color(theme.success)
                    .child(success.clone()),
            );
        }
        if busy {
            panel = panel.child(empty_note("Updating Git index…", theme));
        }

        let panel = popover::opaque_popover_card(theme)
            .w(px(MENU_WIDTH))
            .child(panel)
            .into_any_element();
        toggle
            .relative()
            .child(popover::anchored_menu_above_unfrosted(
                "overview-source-control-popover",
                panel,
                None,
            ))
            .into_any_element()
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
        let mut body = div().flex().flex_col();

        let mut branch_row = popover::menu_row(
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
        .child(chevron(self.github.branch_picker_open, theme));

        if self.github.branch_picker_open {
            let picker = self.github_branch_picker(status, theme, cx);
            branch_row = branch_row
                .relative()
                .child(popover::anchored_menu_above_unfrosted(
                    "github-branch-picker-popover",
                    picker,
                    None,
                ));
        }
        body = body.child(branch_row);

        let mut git_actions_row = popover::menu_row(
            theme,
            self.github.git_actions_open,
            "github-git-actions-toggle",
            cx.entity_id(),
        )
        .id("github-git-actions-toggle")
        .mx(px(4.0))
        .mb(px(2.0))
        .on_click(cx.listener(|this, _, _, cx| {
            let open = !this.github.git_actions_open;
            this.close_github_sections();
            this.github.git_actions_open = open;
            cx.notify();
        }))
        .child(
            icon(icons::CLOUD)
                .size(px(15.0))
                .text_color(theme.text_muted),
        )
        .child(SharedString::from("GitHub actions"))
        .child(div().flex_1())
        .child(chevron(self.github.git_actions_open, theme));

        if self.github.git_actions_open {
            let mut actions = div()
                .id("github-git-actions")
                .mx(px(8.0))
                .mb(px(6.0))
                .w(px(MENU_WIDTH - 16.0))
                .p(px(5.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .rounded(px(9.0))
                .border_1()
                .border_color(crate::theme::hairline(0.08))
                .bg(theme.surface_dialog.opacity(1.0));

            for (id, label, glyph, prompt) in [(
                "push",
                "Push",
                icons::CLOUD,
                "Push the current branch to its upstream remote. Never use --force or \
                 --force-with-lease unless I explicitly ask."
                    .to_string(),
            )] {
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
                        this.stage_github_prompt(prompt.clone(), cx);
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
                let prompt = pull_request_form(status);
                actions = actions.child(
                    popover::menu_row(theme, false, "github-git-action-create-pr", cx.entity_id())
                        .id("github-git-action-create-pr")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.stage_github_prompt(prompt.clone(), cx);
                        }))
                        .child(
                            icon(icons::PULL_REQUEST)
                                .size(px(14.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Create PR")),
                );
            }
            git_actions_row =
                git_actions_row
                    .relative()
                    .child(popover::anchored_menu_above_unfrosted(
                        "github-git-actions-popover",
                        actions.into_any_element(),
                        None,
                    ));
        }
        body = body.child(divider()).child(git_actions_row);

        // ── Pull request ──
        let pr_count = status
            .pull_request
            .as_ref()
            .map(|pr| format!("#{}", pr.number));
        let mut pr_row = popover::menu_row(
            theme,
            self.github.pr_expanded,
            "github-pr-section-toggle",
            cx.entity_id(),
        )
        .id("github-pr-section-toggle")
        .mx(px(4.0))
        .mb(px(2.0))
        .on_click(cx.listener(|this, _, _, cx| {
            let open = !this.github.pr_expanded;
            this.close_github_sections();
            this.github.pr_expanded = open;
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
        .child(chevron(self.github.pr_expanded, theme));
        if self.github.pr_expanded {
            let details = match &status.pull_request {
                Some(pr) => self
                    .github_pr_card(
                        pr,
                        &status.branch,
                        &status.repo_url,
                        status.insertions,
                        status.deletions,
                        theme,
                        cx,
                    )
                    .into_any_element(),
                None if !detached => {
                    empty_note("No pull request for this branch", theme).into_any_element()
                }
                None => empty_note("Detached HEAD — no branch to open a PR from", theme)
                    .into_any_element(),
            };
            let details = popover::opaque_popover_card(theme)
                .w(px(MENU_WIDTH))
                .child(details)
                .into_any_element();
            pr_row = pr_row
                .relative()
                .child(popover::anchored_menu_above_unfrosted(
                    "github-pr-details-popover",
                    details,
                    None,
                ));
        }
        body = body.child(divider()).child(pr_row);

        // ── Recent commits: click pins the commit's diff in the right pane ──
        let mut commits_row = popover::menu_row(
            theme,
            self.github.commits_expanded,
            "github-commits-section-toggle",
            cx.entity_id(),
        )
        .id("github-commits-section-toggle")
        .mx(px(4.0))
        .mb(px(2.0))
        .on_click(cx.listener(|this, _, _, cx| {
            let open = !this.github.commits_expanded;
            this.close_github_sections();
            this.github.commits_expanded = open;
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
        .child(chevron(self.github.commits_expanded, theme));
        if self.github.commits_expanded {
            let mut commits = div()
                .id("github-commits-list")
                .max_h(px(280.0))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .overflow_y_scroll();
            if status.recent_commits.is_empty() {
                commits = commits.child(empty_note("No commits yet", theme));
            }
            let now = chrono::Utc::now();
            for (ix, commit) in status.recent_commits.iter().enumerate() {
                let short: String = commit.sha.chars().take(7).collect();
                let ago = chrono::DateTime::parse_from_rfc3339(&commit.authored_at)
                    .ok()
                    .map(|t| crate::state::format_time_ago(t.with_timezone(&chrono::Utc), now));
                let commit_for_click = commit.clone();
                commits = commits.child(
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
            let commits = popover::opaque_popover_card(theme)
                .w(px(MENU_WIDTH))
                .child(commits)
                .into_any_element();
            commits_row = commits_row
                .relative()
                .child(popover::anchored_menu_above_unfrosted(
                    "github-commits-popover",
                    commits,
                    None,
                ));
        }
        body = body.child(divider()).child(commits_row);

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
            .w(px(MENU_WIDTH - 16.0))
            .p(px(5.0))
            .max_h(px(260.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .overflow_y_scroll()
            .rounded(px(9.0))
            .border_1()
            .border_color(crate::theme::hairline(0.08))
            .bg(theme.surface_dialog.opacity(1.0));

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
        &mut self,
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
        let feedback = self.github_feedback_actions(pr, theme, cx);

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
            .child(feedback)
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

    fn github_feedback_actions(
        &mut self,
        pr: &GitHubPullRequest,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut section =
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .when(!pr.failing_checks.is_empty(), |el| {
                    el.child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme.text)
                            .child("Failing checks"),
                    )
                });

        for (index, check) in pr.failing_checks.iter().cloned().enumerate() {
            let prompt = failing_check_prompt(&check, pr);
            section = section.child(
                popover::menu_row(
                    theme,
                    false,
                    format!("pr-failing-check-{index}"),
                    cx.entity_id(),
                )
                .id(("pr-failing-check", index))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.stage_github_prompt(prompt.clone(), cx);
                }))
                .child(
                    icon(icons::DANGER_TRIANGLE)
                        .size(px(13.0))
                        .text_color(theme.danger),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(check.name)),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme.text_faint)
                        .child(SharedString::from(check.conclusion)),
                ),
            );
        }

        if !pr.review_comments.is_empty() {
            section = section.child(
                div()
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme.text)
                    .child("Review comments"),
            );
        }
        for (index, comment) in pr.review_comments.iter().cloned().enumerate() {
            let prompt = review_comment_prompt(&comment, pr);
            let location = comment
                .line
                .map(|line| format!("{}:{line}", comment.path))
                .unwrap_or_else(|| comment.path.clone());
            section = section.child(
                popover::menu_row(
                    theme,
                    false,
                    format!("pr-review-comment-{index}"),
                    cx.entity_id(),
                )
                .id(("pr-review-comment", index))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.stage_github_prompt(prompt.clone(), cx);
                }))
                .child(
                    icon(icons::CHAT_ROUND_LINE)
                        .size(px(13.0))
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(SharedString::from(location)),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme.text_faint)
                        .child(SharedString::from(comment.author)),
                ),
            );
        }

        section.into_any_element()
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

/// Ring + center dot — the checks-status glyph.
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
    use super::{
        commit_failure_prompt, encode_ref, failing_check_prompt, pr_state_label, pull_request_form,
        review_comment_prompt,
    };
    use komet_proto::{
        GitHistoryCommit, GitHubCheck, GitHubChecks, GitHubPullRequest, GitHubReviewComment,
        GitHubStatus,
    };

    fn pr(state: &str, checks: GitHubChecks, review_decision: Option<&str>) -> GitHubPullRequest {
        GitHubPullRequest {
            number: 1,
            title: String::new(),
            url: String::new(),
            state: state.into(),
            is_draft: false,
            base_ref: "main".into(),
            checks,
            failing_checks: Vec::new(),
            review_comments: Vec::new(),
            review_decision: review_decision.map(str::to_string),
        }
    }

    #[test]
    fn subagents_section_starts_expanded() {
        assert!(!super::GitHubHeader::default().subagents_collapsed);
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
    fn commit_failure_prompt_includes_hook_output_and_never_retries() {
        let prompt = commit_failure_prompt(
            "/repo",
            "feature/login",
            &["src/auth.rs".into()],
            "pre-commit exited 1",
        );
        assert!(prompt.contains("src/auth.rs"));
        assert!(prompt.contains("pre-commit exited 1"));
        assert!(prompt.contains("Do not retry the commit"));
    }

    #[test]
    fn pull_request_form_has_editable_defaults_and_send_confirmation() {
        let status = GitHubStatus {
            repo_url: "https://github.com/acme/app".into(),
            branch: "feature/login".into(),
            pull_request: None,
            recent_commits: vec![GitHistoryCommit {
                sha: "abc123".into(),
                parent_shas: Vec::new(),
                subject: "feat(auth): add login".into(),
                author_name: "A".into(),
                author_email: String::new(),
                authored_at: String::new(),
                refs: Vec::new(),
            }],
            insertions: 4,
            deletions: 1,
        };
        let form = pull_request_form(&status);
        assert!(form.contains("Base: main"));
        assert!(form.contains("Title: feat(auth): add login"));
        assert!(form.contains("Diff summary: +4 / -1 lines."));
        assert!(form.contains("Draft: no"));
        assert!(form.contains("Sending this form is explicit confirmation"));
    }

    #[test]
    fn selected_check_and_review_comment_prompts_keep_target_context() {
        let pr = pr("OPEN", GitHubChecks::default(), None);
        let check = GitHubCheck {
            name: "test-linux".into(),
            conclusion: "FAILURE".into(),
            details_url: Some("https://github.com/acme/app/actions/runs/42".into()),
        };
        let check_prompt = failing_check_prompt(&check, &pr);
        assert!(check_prompt.contains("test-linux"));
        assert!(check_prompt.contains("PR #1"));
        assert!(check_prompt.contains("actions/runs/42"));
        assert!(check_prompt.contains("Read the check logs"));

        let comment = GitHubReviewComment {
            id: 8,
            author: "reviewer".into(),
            body: "Handle the empty response.".into(),
            path: "src/api.rs".into(),
            line: Some(27),
            diff_hunk: "@@ -24,2 +24,3 @@".into(),
            url: "https://github.com/acme/app/pull/1#discussion_r8".into(),
        };
        let comment_prompt = review_comment_prompt(&comment, &pr);
        assert!(comment_prompt.contains("src/api.rs:27"));
        assert!(comment_prompt.contains("Handle the empty response."));
        assert!(comment_prompt.contains("discussion_r8"));
        assert!(comment_prompt.contains("Diff context"));
    }

    #[test]
    fn branch_refs_encode_url_breaking_characters() {
        assert_eq!(encode_ref("feat/github-link"), "feat/github-link");
        assert_eq!(encode_ref("fix#1 a?b%"), "fix%231%20a%3Fb%25");
    }
}
