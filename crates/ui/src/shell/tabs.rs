//! Session navigation — the horizontal tab strip is gone (wing 2026-08-10):
//! the activity sidebar IS the session list, and the titlebar names the
//! selected session (harness brand icon + title). When the sidebar is
//! collapsed, a `+` new-session button fades into the titlebar's left end
//! (riding the sidebar width tween). `UiSettings.open_tabs` is legacy — no
//! longer read or written.

use super::*;
use crate::settings::RememberedNavigation;

impl Shell {
    /// Apply remembered/most-recent chat fallback only after chats and projects
    /// have both synced and no destination has already been chosen.
    pub(super) fn boot_select_chat(&mut self, cx: &mut Context<Self>) {
        let should_run = {
            let state = self.state.read(cx);
            state.chats_synced
                && state.spaces_synced
                && state.selected_chat.is_none()
                && !state.auto_selected
        };
        if !should_run {
            return;
        }

        // Try remembered navigation for the current device (pruned like open_tabs).
        let device_id = self.state.read(cx).local_device_id.clone();
        if let Some(device_id) = device_id
            && let Some(nav) = self
                .settings
                .last_session_by_device
                .get(&device_id)
                .cloned()
        {
            match nav {
                RememberedNavigation::Session { id } => {
                    let (exists, space_ok) = {
                        let state = self.state.read(cx);
                        let chat = state.chats.iter().find(|c| c.id == id);
                        let exists = chat.is_some_and(|c| !c.archived);
                        let space_ok = match chat.and_then(|c| c.space_id.as_deref()) {
                            Some(sid) => state.space_row(sid).is_some(),
                            None => true,
                        };
                        (exists, space_ok)
                    };
                    if exists && space_ok {
                        self.state
                            .update(cx, |s, cx| s.select_chat(Some(id.clone()), cx));
                        return;
                    }
                    // Stale session -> prune and fall through to recency.
                    self.settings.last_session_by_device.remove(&device_id);
                    self.schedule_save(cx);
                }
                RememberedNavigation::NewTask { project_id } => {
                    let valid = match &project_id {
                        None => true,
                        Some(pid) => self.state.read(cx).space_row(pid).is_some(),
                    };
                    if valid {
                        self.state.update(cx, |s, cx| {
                            s.select_space(project_id.clone(), cx);
                            // Ensure we stay on the new-task canvas.
                            if s.selected_chat.is_some() {
                                s.select_chat(None, cx);
                            } else {
                                // select_chat(None) is a no-op if already None (keeps auto_selected false),
                                // so set it explicitly to prevent recency fallback on next call.
                                s.auto_selected = true;
                            }
                            cx.notify();
                        });
                        return;
                    }
                    self.settings.last_session_by_device.remove(&device_id);
                    self.schedule_save(cx);
                }
            }
        }

        // Fallback: most recently active visible chat (recency).
        let first = {
            self.state
                .read(cx)
                .overview_chats(Utc::now())
                .first()
                .map(|(_, c)| c.id.clone())
        };
        if let Some(first) = first {
            self.state
                .update(cx, |s, cx| s.select_chat(Some(first), cx));
        }
    }

    /// Open a session from the sidebar: select it, the main area follows.
    pub(super) fn open_chat(&mut self, chat_id: String, cx: &mut Context<Self>) {
        self.route = Route::Chat;
        self.state
            .update(cx, |s, cx| s.select_chat(Some(chat_id), cx));
        cx.notify();
    }

    /// Double-click on a session row: hide its subagent rows in the sidebar,
    /// double-click again to bring them back. The choice is written through
    /// `UiSettings` so it survives closing the app.
    pub(super) fn toggle_subagents_collapsed(&mut self, chat_id: String, cx: &mut Context<Self>) {
        if !self.collapsed_subagents.remove(&chat_id) {
            self.collapsed_subagents.insert(chat_id);
        }
        self.settings.collapsed_subagents = self.collapsed_subagents.clone();
        self.schedule_save(cx);
        cx.notify();
    }

    /// `+` (sidebar header, or the titlebar while the sidebar is collapsed):
    /// open the new-session canvas. A set sidebar filter takes precedence;
    /// under "All", use the last selected project as the current pick.
    pub(super) fn open_new_session(&mut self, cx: &mut Context<Self>) {
        let target = {
            let state = self.state.read(cx);
            self.settings
                .space_filter
                .clone()
                .filter(|id| state.space_row(id).is_some())
                .or_else(|| state.selected_space_row().map(|space| space.id.clone()))
        };
        self.open_new_session_in(target, cx);
    }

    /// Open the new-session canvas hosted in `space` (or keep the current pick
    /// when `None`). A folder `+` in the grouped view passes the folder id and
    /// leaves `space_filter` alone, so the sidebar stays on "All projects".
    pub(super) fn open_new_session_in(&mut self, space: Option<String>, cx: &mut Context<Self>) {
        self.route = Route::Chat;
        self.state.update(cx, |s, cx| {
            if space.is_some() {
                s.select_space(space, cx);
            }
            s.select_chat(None, cx);
            s.auto_selected = true;
        });
        cx.notify();
    }

    /// Open a new project session from the Project header, preferring the
    /// current filter/selection and then the last project used.
    pub(super) fn open_new_project_session(&mut self, cx: &mut Context<Self>) {
        let project = {
            let state = self.state.read(cx);
            self.settings
                .space_filter
                .iter()
                .chain(state.selected_space.iter())
                .chain(self.settings.last_space_id.iter())
                .find(|id| state.space_row(id).is_some())
                .cloned()
        };
        self.open_new_session_in(project, cx);
    }

    /// Open a new session explicitly outside every project.
    pub(super) fn open_new_thread(&mut self, cx: &mut Context<Self>) {
        self.route = Route::Chat;
        self.state.update(cx, |s, cx| {
            s.select_space(None, cx);
            s.select_chat(None, cx);
            s.auto_selected = true;
        });
        cx.notify();
    }

    /// The unified titlebar in chat mode:
    /// `[fading +] [harness icon + session title] … [toggle-changes]`.
    /// Replaces the tab strip; inherits its titlebar duties (drag region,
    /// animated left inset, the toggle-changes button on git projects).
    pub(super) fn render_session_title_bar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (linux_left_controls, linux_right_controls) =
            self.linux_titlebar_controls_width(window, cx);
        let theme = Theme::of(cx).clone();
        // The canvas titles as NOTHING (user request — a "New session"
        // header over the empty canvas was noise); the bar keeps its height,
        // drag region, and buttons. A session reads as a breadcrumb
        // (Hoplite-style): muted "project /", status glyph, then the title.
        let (title, target, harness, status, on_canvas): (
            SharedString,
            Option<SharedString>,
            Option<komet_proto::HarnessId>,
            Option<komet_proto::ChatIndicator>,
            bool,
        ) = {
            let state = self.state.read(cx);
            match state.selected_chat_row() {
                Some(chat) => {
                    let folder = chat
                        .space_id
                        .as_deref()
                        .and_then(|id| state.space_row(id))
                        .map(|s| s.display_name().to_string())
                        .unwrap_or_else(|| "~".to_string());
                    // Opening a session marks it seen (Completed → Idle), so
                    // an Idle chat that already ran a turn still reads as done.
                    let status = match state.display_status_for(chat, Utc::now()) {
                        komet_proto::ChatIndicator::Idle if chat.last_message_at.is_some() => {
                            Some(komet_proto::ChatIndicator::Completed)
                        }
                        komet_proto::ChatIndicator::Idle => None,
                        other => Some(other),
                    };
                    (
                        SharedString::from(transcript::single_line(
                            &chat.title.clone().unwrap_or_else(|| "New session".into()),
                        )),
                        Some(SharedString::from(folder)),
                        chat.config.as_ref().map(|c| c.harness),
                        status,
                        false,
                    )
                }
                None => (SharedString::from(""), None, None, None, true),
            }
        };

        // The new-session `+` renders in the WINDOW-CONTROL CLUSTER while the
        // sidebar is collapsed (`render_titlebar_cluster`) — this row only
        // budgets for it: the title's left inset grows by one button slot as
        // the + fades in, so the text never sits under it.
        let sidebar_now = self.eval_tween(self.sidebar_tween, self.sidebar_target());
        let plus_inset = 26.0 * self.titlebar_plus_alpha();

        // Same glide as the old strip: content starts at the inset card's
        // left edge while the sidebar is open, and slides toward the control
        // cluster as it collapses.
        let content_left = (sidebar_now + Theme::SPACE_LG)
            .max(self.title_bar_content_start(linux_left_controls) + plus_inset);

        // Same glyph language as the sidebar rows: spinning dot ring while
        // working, a ringed check once done; no status falls back to the
        // harness mark.
        let title_glyph: AnyElement = match status {
            Some(komet_proto::ChatIndicator::Working) => crate::loaders::dot_ring_spinner(
                12.0,
                theme.busy.opacity(0.85),
                cx.entity_id(),
                window,
                cx,
            ),
            Some(komet_proto::ChatIndicator::Completed) => div()
                .size(px(12.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .border_1()
                .border_color(theme.success.opacity(0.8))
                .child(icon(icons::CHECK).size(px(8.0)).text_color(theme.success))
                .into_any_element(),
            Some(other) => div()
                .size(px(12.0))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .size(px(6.0))
                        .rounded_full()
                        .bg(super::spaces::status_dot_color(other, &theme)),
                )
                .into_any_element(),
            None => match harness.map(crate::pickers::harness_brand_icon) {
                Some((path, tint)) => icon(path)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(tint.unwrap_or(theme.text_muted))
                    .into_any_element(),
                None => div().into_any_element(),
            },
        };

        // Trailing titlebar section. With the changes pane open this is the
        // PANE'S HEADER — a strip exactly as wide as the pane carrying its
        // controls (scope dropdown, ref selector, fold-all from the Changes
        // entity; expand + close shell-side). It lives up here because the
        // titlebar overlay owns this band's hit-testing: controls mounted in
        // the pane itself would sit under the drag region and never see a
        // click. Closed, it is just the stable open/close toggle.
        let takeover = !on_canvas && self.right_pane_open(cx) && self.right_pane_expanded;
        // In takeover the title hides and the strip owns the whole band, so
        // the row's left inset pulls back to the sidebar seam — the title
        // inset would push the scope dropdown off the pane's own left gutter
        // (user report: misaligned dead space). With the sidebar COLLAPSED
        // the seam is the window edge, where the traffic lights + nav
        // cluster overlay lives — the strip must still clear it, but only
        // just: `title_bar_content_start` carries a 10px TEXT margin the
        // strip doesn't want (it brings its own 8px pad), and doubling up
        // read as a hole after the `+` (user report).
        let row_left = if takeover {
            // The surface tabs must LEFT-ALIGN with the pane's own rows (the
            // diff options and stats strip carry an 8px box gutter off the
            // seam — user report: rows started at different insets). The
            // strip's width is capped to `avail`, which subtracts the row's
            // 8px child gap — pulling row_left 8 LEFT of the seam cancels
            // that, so the uncapped strip starts exactly at the seam and its
            // own 8px pad lands the first chip on the pane gutter. The
            // window-control cluster still wins while the sidebar is
            // collapsed (the chips clear it instead of underlapping).
            let cluster_end =
                self.title_bar_content_start(linux_left_controls) - 10.0 + plus_inset - 14.0;
            (sidebar_now - 8.0).max(cluster_end)
        } else {
            content_left
        };
        // Overview (GitHub PR/worktree/open-in-Cursor) + Terminal controls
        // sit just to the LEFT of the right pane while it is open, on the
        // workspace side of its boundary.
        let terminal_toggle = header_icon_button(
            "toggle-terminal",
            icons::TERMINAL,
            &theme,
            cx.entity_id(),
            cx.listener(|this, _, window, cx| this.toggle_terminal(window, cx)),
        );
        let overview = div()
            .flex()
            .items_center()
            .gap(px(4.0))
            .child(self.render_overview_button(&theme, cx))
            .child(terminal_toggle)
            .into_any_element();
        let panel_toggle = header_icon_button(
            "toggle-changes",
            icons::SIDEBAR_MINIMALISTIC,
            &theme,
            cx.entity_id(),
            cx.listener(|this, _, _, cx| this.toggle_right_pane(cx)),
        );
        let pane_open = self.right_pane_open(cx);
        let (left_of_pane_actions, trailing_overview, pane_panel_toggle, trailing_panel_toggle) =
            if pane_open {
                (
                    Some(div().flex_none().child(overview).into_any_element()),
                    None,
                    Some(panel_toggle),
                    None,
                )
            } else {
                (None, Some(overview), None, Some(panel_toggle))
            };
        let trailing: Option<gpui::AnyElement> = if pane_open {
            let right_now = self.eval_tween(self.right_tween, self.right_target(cx));
            let pr = titlebar_right_padding(
                cfg!(target_os = "windows"),
                linux_right_controls,
                Theme::SPACE_LG,
            );
            // Reserve the space consumed before `trailing` inside `inner`
            // (row_left + overview/terminal buttons ~60px + gaps) so
            // `trailing` can never overflow past `viewport_width` into the OS
            // caption controls (`-`, `❐`, `×`) at top-right.
            let prefix_budget = if takeover { 60.0 + 8.0 } else { 60.0 + 24.0 };
            let avail = (self.viewport_width - row_left - prefix_budget).max(0.0);
            // Surface tabs stay inside the pane header; expand and close
            // controls sit beside them at the pane's right edge.
            let controls = self.render_right_tab_strip(cx);
            let zone = div()
                .h_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .overflow_hidden()
                // Window-control clearance lives inside the zone now.
                .pr(px(pr))
                // 8 + the trigger's own 8px pad = the pane's 16px text
                // gutter, so the scope label sits flush over the stats
                // strip below.
                .pl(px(8.0))
                // Clipped: a long base-ref name must truncate inside the
                // controls, never paint under the buttons to the right.
                // Tabs scroll in the space left of the trailing controls;
                // expand + pane toggle sit at the far right beside them.
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .overflow_hidden()
                        .child(controls),
                )
                .child(header_icon_button(
                    "expand-changes",
                    icons::EXPAND_ARROWS,
                    &theme,
                    cx.entity_id(),
                    cx.listener(|this, _, _, cx| this.toggle_right_pane_expand(cx)),
                ))
                .children(pane_panel_toggle);
            Some(if takeover {
                zone.flex_1().min_w_0().into_any_element()
            } else {
                zone.flex_none()
                    .w(px((right_now + 9.0).min(avail).max(0.0)))
                    .into_any_element()
            })
        } else {
            None
        };
        let inner = div()
            .size_full()
            .flex()
            .items_center()
            .pt(px(Theme::TITLEBAR_TOP_PAD))
            .gap(px(8.0))
            .pl(px(row_left))
            // Pane open: the zone owns the right padding (it must touch the
            // window edge so its width equals the pane's).
            .pr(px(if pane_open {
                0.0
            } else {
                titlebar_right_padding(
                    cfg!(target_os = "windows"),
                    linux_right_controls,
                    Theme::SPACE_LG,
                )
            }))
            // In panel takeover the header strip spans the whole band — the
            // title would sit UNDER it (both flex_none, the row overflows and
            // paint order stacks them), so it hides for the duration.
            .when(!takeover, |el| {
                el.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .when_some(target, |el, target| {
                            el.child(
                                div()
                                    .flex_none()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted.opacity(0.6))
                                    .child(target),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted.opacity(0.35))
                                    .child("/"),
                            )
                        })
                        .child(title_glyph)
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(12.0))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(if on_canvas {
                                    theme.text_muted.opacity(0.7)
                                } else {
                                    theme.text.opacity(0.85)
                                })
                                .child(title),
                        ),
                )
                .child(div().flex_1().min_w_0())
            })
            .children(left_of_pane_actions)
            .children(trailing)
            .children(trailing_overview)
            .children(trailing_panel_toggle)
            .children(self.render_overview_menu_layer(&theme, cx));

        // The unified window titlebar: full-width on the glass shell, ABOVE
        // the inset card. No bottom border — the card's own hairline is the
        // separation; the glass gutter shows between.
        let bar = div().h(px(Theme::TITLEBAR_HEIGHT)).flex_none().child(inner);
        self.titlebar_drag_region("chat-titlebar", bar, cx)
            .into_any_element()
    }
}
