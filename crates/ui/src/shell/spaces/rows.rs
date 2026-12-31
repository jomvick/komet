//! Sessions sidebar rendering: filter header, threads, project rows, archive section.

use super::*;

/// Maximum number of active sessions shown per group/list before folding the
/// remainder behind a "Show N more" row.
const MAX_VISIBLE_SESSIONS: usize = 5;

impl Shell {
    /// Project-independent sessions. This section remains visible regardless
    /// of the selected project filter and creates sessions with no project.
    pub(crate) fn render_threads_section(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let now = Utc::now();
        let (threads, selected) = {
            let state = self.state.read(cx);
            let threads = state
                .overview_chats(now)
                .into_iter()
                .filter(|(_, chat)| chat.space_id.is_none())
                .map(|(status, chat)| (status, chat.clone()))
                .collect::<Vec<_>>();
            let threads = super::nest_session_rows_tree(threads, |(_, chat)| {
                (chat.id.clone(), chat.parent_chat_id.clone())
            });
            (threads, state.selected_chat.clone())
        };
        let total = threads.len();
        let threads =
            super::hide_collapsed_children(threads, &self.collapsed_subagents, |(_, chat)| {
                (chat.id.clone(), chat.parent_chat_id.clone())
            });
        let expanded = self.settings.threads_expanded;
        let show_all = self.show_all_sessions.contains("__threads__");
        let visible = if show_all {
            total
        } else {
            MAX_VISIBLE_SESSIONS
        };

        let header = div()
            .id("threads-section-toggle")
            .group("threads-section-toggle")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .mb(px(2.0))
            .px(px(10.0))
            .h(px(28.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(motion::hover_blend(
                "threads-section-toggle",
                crate::theme::wash(0.0),
                crate::theme::wash(0.14),
            ))
            .on_hover(motion::hover_listener(
                "threads-section-toggle",
                cx.entity_id(),
            ))
            .on_click(cx.listener(|this, _, _, cx| {
                this.settings.threads_expanded = !this.settings.threads_expanded;
                this.schedule_save(cx);
                cx.notify();
            }))
            .child(
                icon(icons::CHAT_ROUND_LINE)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(theme.text_muted.opacity(0.7)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text.opacity(0.85))
                    .child(SharedString::from("Threads")),
            )
            .child(
                div()
                    .flex_none()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted.opacity(0.5))
                    .child(SharedString::from(total.to_string())),
            )
            .child(
                div()
                    .id("sidebar-new-thread")
                    .size(px(24.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .opacity(0.0)
                    .group_hover("threads-section-toggle", |style| style.opacity(1.0))
                    .hover(|style| style.bg(theme.glass_hover()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_new_thread(cx);
                    }))
                    .child(
                        icon(icons::PEN_NEW_SQUARE)
                            .size(px(14.0))
                            .text_color(theme.text_muted.opacity(0.8)),
                    ),
            )
            .child(
                icon(if expanded {
                    icons::ALT_ARROW_DOWN
                } else {
                    icons::ALT_ARROW_RIGHT
                })
                .size(px(12.0))
                .flex_none()
                .text_color(theme.text_muted.opacity(0.65)),
            );

        let mut section = div().id("sidebar-threads").flex().flex_col().child(header);
        if expanded && total == 0 {
            section = section.child(
                div()
                    .px(px(Theme::SPACE_SM + 6.0))
                    .pb(px(Theme::SPACE_SM))
                    .text_size(px(12.0))
                    .text_color(theme.text_faint)
                    .child(SharedString::from("No threads yet")),
            );
            return section.into_any_element();
        }
        if !expanded {
            return section.into_any_element();
        }

        let mut rows = div().flex().flex_col().gap(px(2.0)).pb(px(Theme::SPACE_SM));
        let subagents = self.transcript.read(cx).subagent_rows_all(cx);
        let active_subagent = self.active_subagent(cx);
        for ((status, chat), is_child, is_last_child) in threads.into_iter().take(visible) {
            let time_ago: SharedString =
                format_time_ago(chat.last_message_at.unwrap_or(chat.created_at), now).into();
            let harness = chat.config.as_ref().map(|config| config.harness);
            let orchestrator_planner = chat
                .config
                .as_ref()
                .and_then(|config| config.orchestrator.as_ref())
                .map(|orchestrator| orchestrator.planner.harness);
            let title = super::display_session_title(&chat);
            let branch = chat
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|branch| !branch.is_empty())
                .map(SharedString::from);
            let is_selected = selected.as_deref() == Some(chat.id.as_str());
            if is_child {
                rows = rows.child(self.render_child_chat_sidebar_row(
                    chat.id.clone(),
                    transcript::single_line(&title).into(),
                    time_ago,
                    branch,
                    harness,
                    status,
                    is_selected,
                    is_last_child,
                    theme,
                    window,
                    cx,
                ));
            } else {
                rows = rows.child(self.render_chat_row(
                    chat.id.clone(),
                    transcript::single_line(&title).into(),
                    time_ago,
                    "Thread".into(),
                    branch,
                    harness,
                    orchestrator_planner,
                    status,
                    is_selected,
                    false,
                    chat.pinned,
                    theme,
                    window,
                    cx,
                ));
            }
            let chat_id = chat.id.clone();
            if super::sidebar_subagents_shown(
                status,
                &subagents,
                self.collapsed_subagents.contains(&chat_id),
            ) {
                for (subagent, is_last) in
                    super::branch_rows(selected.as_deref(), &chat_id, &subagents)
                {
                    let is_selected =
                        active_subagent
                            .as_ref()
                            .is_some_and(|(active_chat, spawn_id)| {
                                active_chat == &chat_id
                                    && spawn_id == &subagent.spawn.parent_tool_use_id
                            });
                    rows = rows.child(self.render_subagent_sidebar_row(
                        subagent,
                        harness,
                        is_selected,
                        is_last,
                        theme,
                        cx,
                    ));
                }
            }
        }
        if total > MAX_VISIBLE_SESSIONS {
            rows = rows.child(self.render_show_more_sessions_row(
                "__threads__".to_string(),
                total - MAX_VISIBLE_SESSIONS,
                show_all,
                true,
                theme,
                cx,
            ));
        }
        section.child(rows).into_any_element()
    }

    /// The sidebar's Project tree header, project filter, and new-session
    /// control. Sits outside the scroll region so the filter dropdown never clips.
    pub(crate) fn render_spaces_filter(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let filter = self.settings.space_filter.clone();
        // Name + the dropdown rows' "@ device" tag on the trigger itself, so
        // the filtered space's host reads without opening the picker.
        let (label, device_tag): (SharedString, Option<(SharedString, bool)>) = {
            let state = self.state.read(cx);
            match filter.as_deref().and_then(|id| state.space_row(id)) {
                Some(space) => {
                    let (tag, offline) = state.space_device_tag(space, Utc::now());
                    (
                        space.display_name().to_string().into(),
                        Some((tag.into(), offline)),
                    )
                }
                None => (SharedString::from("Project"), None),
            }
        };
        let open = self.spaces_menu.is_open();

        let trigger = div()
            .id("spaces-filter")
            .flex_1()
            .min_w_0()
            .h(px(29.0))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::SPACE_SM))
            .rounded(px(8.0))
            .px(px(Theme::SPACE_SM))
            .text_size(px(13.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(motion::hover_blend(
                "spaces-filter",
                theme.text.opacity(0.8),
                theme.text,
            ))
            .bg(if open {
                theme.glass_hover()
            } else {
                motion::hover_blend(
                    "spaces-filter",
                    theme.glass_hover().opacity(0.0),
                    theme.glass_hover(),
                )
            })
            .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                motion::set_hover(
                    "spaces-filter",
                    cx.entity_id(),
                    *hovered,
                    motion::reduced_motion(cx),
                );
                cx.notify();
                if *hovered && !this.spaces_menu.is_open() {
                    this.open_spaces_menu(window, cx);
                }
            }))
            .cursor_pointer()
            .on_click(cx.listener(|this, _, window, cx| {
                if !this.spaces_menu.is_open() {
                    this.open_spaces_menu(window, cx);
                }
            }))
            .child(
                icon(icons::FOLDER)
                    .size(px(16.0))
                    .flex_none()
                    .text_color(theme.text_muted),
            )
            // flex_1 pushes the caret to the trigger's right edge and gives
            // long space names a bound to truncate against; the "@ device"
            // tag hugs the name inside it rather than sitting by the caret.
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(div().min_w_0().truncate().child(label))
                    .when_some(device_tag, |el, (tag, offline)| {
                        el.child(
                            div()
                                .flex_none()
                                .text_size(px(10.0))
                                .font_weight(gpui::FontWeight::NORMAL)
                                .text_color(theme.text_muted.opacity(0.45))
                                .child(tag),
                        )
                        // Disconnected glyph, not the word (user request).
                        .when(offline, |el| {
                            el.child(
                                icon(icons::WIFI_OFF)
                                    .size(px(12.0))
                                    .flex_none()
                                    .text_color(theme.warning.opacity(0.8)),
                            )
                        })
                    }),
            )
            .child(
                icon(icons::ALT_ARROW_DOWN)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(theme.text_muted.opacity(0.6)),
            );
        let trigger = if filter.is_some() && self.spaces_menu.get().is_some() {
            let closing = self.spaces_menu.closing_since();
            let menu = self.render_spaces_menu(theme, cx);
            trigger
                .relative()
                .child(popover::anchored_menu_below_unfrosted(
                    "spaces-filter-menu",
                    menu,
                    closing,
                ))
        } else {
            trigger
        };
        // Same metrics as the Threads header's new-session control.
        let new_project_session = div()
            .id("sidebar-new-project-session")
            .aria_label("New project session")
            .size(px(24.0))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .opacity(0.0)
            .group_hover("project-tree-toggle", |style| style.opacity(1.0))
            .hover(|style| style.bg(theme.glass_hover()))
            .on_click(cx.listener(|this, _, _, cx| {
                cx.stop_propagation();
                this.open_new_project_session(cx);
            }))
            .child(
                icon(icons::PEN_NEW_SQUARE)
                    .size(px(14.0))
                    .text_color(theme.text_muted.opacity(0.8)),
            );

        let trigger = if filter.is_none() {
            let expanded = self.settings.project_tree_expanded;
            let project_count = self.state.read(cx).spaces.len();
            let project_header = div()
                .id("project-tree-toggle")
                .group("project-tree-toggle")
                .flex_1()
                .min_w_0()
                .h(px(29.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px(px(10.0))
                .rounded(px(8.0))
                .cursor_pointer()
                .bg(motion::hover_blend(
                    "project-tree-toggle",
                    crate::theme::wash(0.0),
                    theme.glass_hover(),
                ))
                .on_hover(motion::hover_listener(
                    "project-tree-toggle",
                    cx.entity_id(),
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.settings.project_tree_expanded = !this.settings.project_tree_expanded;
                    this.schedule_save(cx);
                    cx.notify();
                }))
                .child(
                    icon(icons::FOLDER_WITH_FILES)
                        .size(px(15.0))
                        .flex_none()
                        .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(theme.text.opacity(0.85))
                        .child(SharedString::from("Project")),
                )
                .when(!expanded && project_count > 0, |el| {
                    el.child(
                        div()
                            .flex_none()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted.opacity(0.5))
                            .child(SharedString::from(project_count.to_string())),
                    )
                })
                .child(new_project_session)
                .child(
                    icon(if expanded {
                        icons::ALT_ARROW_DOWN
                    } else {
                        icons::ALT_ARROW_RIGHT
                    })
                    .size(px(12.0))
                    .flex_none()
                    .text_color(theme.text_muted.opacity(0.65)),
                );

            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(project_header)
                .into_any_element()
        } else {
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .child(trigger)
                .child(new_project_session)
                .into_any_element()
        };

        let auto_active = matches!(self.route, Route::Automations);
        let automations_btn = div()
            .id("sidebar-automations")
            .w_full()
            .h(px(29.0))
            .flex()
            .items_center()
            .flex_row()
            .gap(px(Theme::SPACE_SM))
            .px(px(Theme::SPACE_SM))
            .rounded(px(10.0))
            .border_1()
            .border_color(if auto_active {
                crate::theme::hairline(0.16)
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .bg(if auto_active {
                crate::theme::wash(0.085)
            } else {
                motion::hover_blend(
                    "sidebar-automations",
                    crate::theme::wash(0.0),
                    theme.glass_hover(),
                )
            })
            .when(auto_active && !theme.is_glass(), |el| el.shadow_xs())
            .on_hover(motion::hover_listener(
                "sidebar-automations",
                cx.entity_id(),
            ))
            .on_click(cx.listener(|this, _, _, cx| this.open_automations(cx)))
            .child(
                icon(icons::AUTOMATION)
                    .size(px(14.0))
                    .text_color(if auto_active {
                        theme.text
                    } else {
                        theme.text_muted.opacity(0.7)
                    }),
            )
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(if auto_active {
                        theme.text
                    } else {
                        theme.text.opacity(0.8)
                    })
                    .child("Automations"),
            );

        let ext_active = matches!(self.route, Route::Extensions);
        let extensions_btn = div()
            .id("sidebar-extensions")
            .w_full()
            .h(px(29.0))
            .flex()
            .items_center()
            .flex_row()
            .gap(px(Theme::SPACE_SM))
            .px(px(Theme::SPACE_SM))
            .rounded(px(10.0))
            .border_1()
            .border_color(if ext_active {
                crate::theme::hairline(0.16)
            } else {
                gpui::transparent_black()
            })
            .cursor_pointer()
            .bg(if ext_active {
                crate::theme::wash(0.085)
            } else {
                motion::hover_blend(
                    "sidebar-extensions",
                    crate::theme::wash(0.0),
                    theme.glass_hover(),
                )
            })
            .when(ext_active && !theme.is_glass(), |el| el.shadow_xs())
            .on_hover(motion::hover_listener("sidebar-extensions", cx.entity_id()))
            .on_click(cx.listener(|this, _, _, cx| this.open_extensions(cx)))
            .child(icon(icons::PLUG).size(px(14.0)).text_color(if ext_active {
                theme.text
            } else {
                theme.text_muted.opacity(0.7)
            }))
            .child(
                div()
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(if ext_active {
                        theme.text
                    } else {
                        theme.text.opacity(0.8)
                    })
                    .child("Customize"),
            );

        let new_session_active =
            matches!(self.route, Route::Chat) && self.state.read(cx).selected_chat.is_none();
        let new_session_btn =
            div()
                .id("sidebar-new-session")
                .w_full()
                .h(px(29.0))
                .flex()
                .items_center()
                .flex_row()
                .gap(px(Theme::SPACE_SM))
                .px(px(Theme::SPACE_SM))
                .rounded(px(10.0))
                .border_1()
                .border_color(if new_session_active {
                    crate::theme::hairline(0.16)
                } else {
                    gpui::transparent_black()
                })
                .cursor_pointer()
                .bg(if new_session_active {
                    crate::theme::wash(0.085)
                } else {
                    motion::hover_blend(
                        "sidebar-new-session",
                        crate::theme::wash(0.0),
                        theme.glass_hover(),
                    )
                })
                .when(new_session_active && !theme.is_glass(), |el| el.shadow_xs())
                .on_hover(motion::hover_listener(
                    "sidebar-new-session",
                    cx.entity_id(),
                ))
                .on_click(cx.listener(|this, _, _, cx| this.open_new_session(cx)))
                .child(icon(icons::PEN_NEW_SQUARE).size(px(14.0)).text_color(
                    if new_session_active {
                        theme.text
                    } else {
                        theme.text_muted.opacity(0.7)
                    },
                ))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .text_color(if new_session_active {
                            theme.text
                        } else {
                            theme.text.opacity(0.8)
                        })
                        .child("New session"),
                );

        div()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .px(px(Theme::SPACE_SM))
            .pt(px(8.0))
            .pb(px(4.0))
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(new_session_btn)
                    .child(automations_btn)
                    .child(extensions_btn),
            )
            .child(trigger)
            .into_any_element()
    }

    /// The dropdown card: search on top, "All projects" + space rows (check on
    /// the active filter; right-click for rename/remove) + "New project…".
    pub(crate) fn render_spaces_menu(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (search, active, focus, list_scroll, page) = {
            let Some(menu) = self.spaces_menu.get() else {
                return div().into_any_element();
            };
            (
                menu.search.clone(),
                menu.active,
                menu.focus.clone(),
                menu.list_scroll.clone(),
                menu.page,
            )
        };
        let context_space = self.context_space(cx);
        let mut actions = popover::popover_card(theme).w(px(220.0)).flex().flex_col();

        let (worktrees_enabled, settings_enabled) = self.project_menu_action_availability(cx);
        actions = actions.when(worktrees_enabled, |menu| {
            menu.child(
                self.project_menu_action_row(
                    "project-menu-worktree",
                    icons::GIT_BRANCH,
                    "Switch worktree",
                    true,
                    active == 0,
                    theme,
                )
                .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    if *hovered {
                        this.open_project_menu_worktrees(window, cx);
                    }
                }))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_project_menu_worktrees(window, cx);
                })),
            )
        });
        actions = actions.when(settings_enabled, |menu| {
            menu.child(
                self.project_menu_action_row(
                    "project-menu-settings",
                    icons::SETTINGS_MINIMALISTIC,
                    "Project settings",
                    true,
                    active == usize::from(worktrees_enabled),
                    theme,
                )
                .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    if *hovered {
                        this.open_project_menu_page(SpacesMenuPage::Settings, window, cx);
                    }
                }))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.open_project_menu_page(SpacesMenuPage::Settings, window, cx);
                })),
            )
        });
        let actions = crate::frost::frosted(popover::CARD_RADIUS, crate::frost::MENU_BLUR, actions)
            .into_any_element();

        let submenu: Option<AnyElement> = match page {
            SpacesMenuPage::Actions => None,
            SpacesMenuPage::Projects => {
                let rows = self.spaces_menu_rows(cx);
                let filter = self.settings.space_filter.clone();
                let now = Utc::now();
                let details: Vec<(SpacesMenuRow, SharedString, Option<SharedString>, bool)> = {
                    let state = self.state.read(cx);
                    rows.iter()
                        .map(|row| match row {
                            SpacesMenuRow::All => (row.clone(), "All projects".into(), None, false),
                            SpacesMenuRow::Space(id) => match state.space_row(id) {
                                Some(space) => {
                                    let (tag, offline) = state.space_device_tag(space, now);
                                    (
                                        row.clone(),
                                        space.display_name().to_string().into(),
                                        Some(tag.into()),
                                        offline,
                                    )
                                }
                                None => (row.clone(), "?".into(), None, false),
                            },
                            SpacesMenuRow::AddSpace => {
                                (row.clone(), "New project…".into(), None, false)
                            }
                            SpacesMenuRow::ImportProject => (
                                row.clone(),
                                "Import project…".into(),
                                Some("copy from another workspace".into()),
                                false,
                            ),
                        })
                        .collect()
                };
                let list = div()
                    .id("spaces-menu-list")
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .max_h(px(224.0))
                    .overflow_y_scroll()
                    .track_scroll(&list_scroll)
                    .children(details.into_iter().enumerate().map(
                        |(ix, (row, label, tag, offline))| {
                            let is_selected = match &row {
                                SpacesMenuRow::All => filter.is_none(),
                                SpacesMenuRow::Space(id) => filter.as_deref() == Some(id.as_str()),
                                SpacesMenuRow::AddSpace | SpacesMenuRow::ImportProject => false,
                            };
                            let leading = match row {
                                SpacesMenuRow::AddSpace => icons::PLUS,
                                SpacesMenuRow::ImportProject => icons::ARCHIVE_MINIMALISTIC,
                                _ => icons::FOLDER,
                            };
                            let activate = row.clone();
                            popover::menu_row_nav(
                                theme,
                                is_selected,
                                ix == active,
                                format!("spaces-menu-row-{ix}"),
                                cx.entity_id(),
                            )
                            .id(("spaces-menu-row", ix))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.activate_spaces_menu_row(activate.clone(), cx);
                            }))
                            .child(
                                icon(leading)
                                    .size(px(15.0))
                                    .flex_none()
                                    .text_color(theme.text_muted.opacity(0.8)),
                            )
                            .child(div().flex_1().min_w_0().truncate().child(label))
                            .when_some(tag, |el, tag| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .text_size(px(10.0))
                                        .text_color(theme.text_muted.opacity(0.45))
                                        .child(tag),
                                )
                                .when(offline, |el| {
                                    el.child(
                                        icon(icons::WIFI_OFF)
                                            .size(px(12.0))
                                            .flex_none()
                                            .text_color(theme.warning.opacity(0.8)),
                                    )
                                })
                            })
                        },
                    ));
                Some(
                    crate::frost::frosted(
                        popover::CARD_RADIUS,
                        crate::frost::MENU_BLUR,
                        popover::popover_card(theme)
                            .w(px(248.0))
                            .flex()
                            .flex_col()
                            .child(popover::search_input_frame(
                                theme,
                                search.clone().into_any_element(),
                            ))
                            .child(list)
                            .into_any_element(),
                    )
                    .into_any_element(),
                )
            }
            SpacesMenuPage::Settings => {
                let body = if let Some(space) = context_space {
                    let rename_id = space.id.clone();
                    let delete_id = space.id.clone();
                    // A file manager exists only where the files are: the row
                    // is hidden on a paired (headless) workspace instead of
                    // opening a folder on another machine. `local_device_id`
                    // follows the displayed workspace, so the predicate uses
                    // `home_device_id` — and matches the keyboard mapping.
                    let space_is_local = self.project_is_local(cx);
                    let reveal_path = space.path.clone();
                    div()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .px(px(12.0))
                                .py(px(10.0))
                                .text_size(px(12.5))
                                .font_weight(gpui::FontWeight::MEDIUM)
                                .text_color(theme.text)
                                .child(SharedString::from(space.display_name().to_owned())),
                        )
                        .child(popover::menu_separator())
                        .child(
                            popover::menu_row(
                                theme,
                                false,
                                "project-settings-rename",
                                cx.entity_id(),
                            )
                            .id("project-settings-rename")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.close_spaces_menu(cx);
                                this.open_rename_space(rename_id.clone(), cx);
                            }))
                            .child(icon(icons::PEN).size(px(15.0)).text_color(theme.text_muted))
                            .child(SharedString::from("Rename…")),
                        )
                        .when(space_is_local, |el| {
                            el.child(
                                popover::menu_row(
                                    theme,
                                    false,
                                    "project-settings-reveal",
                                    cx.entity_id(),
                                )
                                .id("project-settings-reveal")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.reveal_project_in_file_manager(reveal_path.clone(), cx);
                                    this.close_spaces_menu(cx);
                                }))
                                .child(
                                    icon(icons::FOLDER)
                                        .size(px(15.0))
                                        .text_color(theme.text_muted),
                                )
                                .child(SharedString::from("Open in file manager")),
                            )
                        })
                        .child(
                            popover::menu_row(
                                theme,
                                false,
                                "project-settings-delete",
                                cx.entity_id(),
                            )
                            .id("project-settings-delete")
                            .text_color(theme.danger)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.close_spaces_menu(cx);
                                this.delete_space_confirm = Some(delete_id.clone());
                                this.space_delete_focus_pending = true;
                                cx.notify();
                            }))
                            .child(
                                icon(icons::TRASH_BIN_MINIMALISTIC)
                                    .size(px(15.0))
                                    .text_color(theme.danger),
                            )
                            .child(SharedString::from("Remove…")),
                        )
                } else {
                    div()
                        .p(px(12.0))
                        .text_size(px(12.0))
                        .text_color(theme.text_faint)
                        .child("Select a project first")
                };
                Some(
                    crate::frost::frosted(
                        popover::CARD_RADIUS,
                        crate::frost::MENU_BLUR,
                        popover::popover_card(theme)
                            .w(px(220.0))
                            .flex()
                            .flex_col()
                            .child(body)
                            .into_any_element(),
                    )
                    .into_any_element(),
                )
            }
            SpacesMenuPage::Worktrees => {
                let Some(space) = context_space else {
                    return actions;
                };
                let pickers = self.composer.read(cx).pickers().clone();
                let refs = pickers.read(cx).worktree_menu_refs(&space.id);
                let query = search.read(cx).text().to_string();
                let rows = refs
                    .ready()
                    .map(|refs| {
                        let names: Vec<String> = refs.iter().map(|row| row.name.clone()).collect();
                        popover::filter_indices(&query, &names)
                            .into_iter()
                            .map(|ix| refs[ix].clone())
                            .collect::<Vec<RepoRef>>()
                    })
                    .unwrap_or_default();
                let selected = pickers.read(cx).draft().branch.clone();
                let body: AnyElement = match refs {
                    popover::Loadable::Idle | popover::Loadable::Loading => div()
                        .px(px(12.0))
                        .py(px(10.0))
                        .text_size(px(12.0))
                        .text_color(theme.text_faint)
                        .child("Loading worktrees…")
                        .into_any_element(),
                    popover::Loadable::Error(message) => {
                        let retry_space = space.clone();
                        div()
                            .p(px(10.0))
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.danger)
                                    .child(SharedString::from(message)),
                            )
                            .child(
                                popover::menu_row(theme, false, "worktrees-retry", cx.entity_id())
                                    .id("worktrees-retry")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.composer.update(cx, |composer, cx| {
                                            composer.pickers().update(cx, |pickers, cx| {
                                                pickers
                                                    .retry_worktree_menu(retry_space.clone(), cx);
                                            });
                                        });
                                    }))
                                    .child(SharedString::from("Retry")),
                            )
                            .into_any_element()
                    }
                    popover::Loadable::Ready(_) if rows.is_empty() => div()
                        .px(px(12.0))
                        .py(px(10.0))
                        .text_size(px(12.0))
                        .text_color(theme.text_faint)
                        .child(if query.is_empty() {
                            "No worktrees found."
                        } else {
                            "No matching worktrees."
                        })
                        .into_any_element(),
                    popover::Loadable::Ready(_) => div()
                        .id("project-worktree-list")
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .max_h(px(224.0))
                        .overflow_y_scroll()
                        .children(rows.into_iter().enumerate().map(|(ix, row)| {
                            let branch = row.name.clone();
                            let space_id = space.id.clone();
                            let is_selected = selected.as_deref() == Some(row.name.as_str());
                            popover::menu_row_nav(
                                theme,
                                is_selected,
                                ix == active,
                                format!("project-worktree-{ix}"),
                                cx.entity_id(),
                            )
                            .id(("project-worktree", ix))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select_project_worktree(space_id.clone(), branch.clone(), cx);
                            }))
                            .child(
                                icon(icons::GIT_BRANCH)
                                    .size(px(15.0))
                                    .flex_none()
                                    .text_color(theme.text_muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(row.name.clone())),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_size(px(10.0))
                                    .text_color(theme.text_muted.opacity(0.45))
                                    .child("worktree"),
                            )
                        }))
                        .into_any_element(),
                };
                Some(
                    crate::frost::frosted(
                        popover::CARD_RADIUS,
                        crate::frost::MENU_BLUR,
                        popover::popover_card(theme)
                            .w(px(280.0))
                            .flex()
                            .flex_col()
                            .child(popover::search_input_frame(
                                theme,
                                search.clone().into_any_element(),
                            ))
                            .child(body)
                            .into_any_element(),
                    )
                    .into_any_element(),
                )
            }
        };

        let mut menu = div()
            .id("spaces-filter-menu-surface")
            .track_focus(&focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                this.spaces_menu_key(event, window, cx)
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_spaces_menu(cx);
            }))
            .flex()
            .flex_row()
            .items_start()
            .gap(px(2.0))
            .child(actions);
        if let Some(submenu) = submenu {
            menu = menu.child(submenu);
        }
        menu.into_any_element()
    }

    /// The sidebar's Sessions list: every session (idle included) of the
    /// filter space — or all spaces under "All" — attention-sorted. Rows are
    /// keyed for the FLIP resort glide.
    pub(crate) fn render_active_rows(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<(String, f32, AnyElement)> {
        let now = Utc::now();
        let filter = self.settings.space_filter.clone();
        let revision = self.sidebar_cache_revision(cx);
        let rows: Vec<super::SidebarSessionRow> = match &self.sidebar_active_cache {
            Some((cached_revision, cached_rows)) if *cached_revision == revision => {
                cached_rows.clone()
            }
            _ => {
                let state = self.state.read(cx);
                let rows: Vec<super::SidebarSessionRow> = state
                    .overview_chats(now)
                    .into_iter()
                    .filter(|(_, chat)| match &filter {
                        Some(space_id) => chat.space_id.as_deref() == Some(space_id.as_str()),
                        None => chat.space_id.is_some(),
                    })
                    .map(|(status, chat)| {
                        let space = state.space_for_chat(chat);
                        let mut folder = match (space, chat.space_id.as_deref()) {
                            (Some(space), _) => space.display_name().to_string(),
                            (None, None) => "~".to_string(),
                            (None, Some(_)) => "?".to_string(),
                        };
                        if let Some(device) = state.device_name(&chat.device_id) {
                            folder = format!("{folder} @ {device}");
                        }
                        let branch = chat
                            .branch
                            .as_deref()
                            .map(str::trim)
                            .filter(|b| !b.is_empty())
                            .map(str::to_string);
                        super::SidebarSessionRow {
                            status,
                            chat: chat.clone(),
                            folder,
                            branch,
                        }
                    })
                    .collect();
                self.sidebar_active_cache = Some((revision, rows.clone()));
                rows
            }
        };
        let rows = super::nest_session_rows_tree(rows, |row| {
            (row.chat.id.clone(), row.chat.parent_chat_id.clone())
        });
        let selected = self.state.read(cx).selected_chat.clone();
        let total = rows.len();
        let rows = super::hide_collapsed_children(rows, &self.collapsed_subagents, |row| {
            (row.chat.id.clone(), row.chat.parent_chat_id.clone())
        });
        let flat_key = filter.unwrap_or_else(|| "__flat__".to_string());
        let expanded = self.show_all_sessions.contains(&flat_key);
        let visible_limit = if expanded {
            total
        } else {
            MAX_VISIBLE_SESSIONS
        };
        let subagents = self.transcript.read(cx).subagent_rows_all(cx);
        let active_subagent = self.active_subagent(cx);
        let mut out: Vec<(String, f32, AnyElement)> = Vec::new();
        for (row, is_child, is_last_child) in rows.into_iter().take(visible_limit) {
            let time_ago: SharedString =
                format_time_ago(row.chat.last_message_at.unwrap_or(row.chat.created_at), now)
                    .into();
            let is_selected = selected.as_deref() == Some(row.chat.id.as_str());
            let harness = row.chat.config.as_ref().map(|c| c.harness);
            let orchestrator_planner = row
                .chat
                .config
                .as_ref()
                .and_then(|c| c.orchestrator.as_ref())
                .map(|orchestrator| orchestrator.planner.harness);
            let title: SharedString =
                transcript::single_line(&super::display_session_title(&row.chat)).into();
            let (height, element) = if is_child {
                (
                    super::SUBAGENT_ROW_HEIGHT,
                    self.render_child_chat_sidebar_row(
                        row.chat.id.clone(),
                        title,
                        time_ago,
                        row.branch.map(SharedString::from),
                        harness,
                        row.status,
                        is_selected,
                        is_last_child,
                        theme,
                        window,
                        cx,
                    ),
                )
            } else {
                (
                    super::CHAT_ROW_HEIGHT,
                    self.render_chat_row(
                        row.chat.id.clone(),
                        title,
                        time_ago,
                        row.folder.into(),
                        row.branch.map(SharedString::from),
                        harness,
                        orchestrator_planner,
                        row.status,
                        is_selected,
                        false,
                        row.chat.pinned,
                        theme,
                        window,
                        cx,
                    ),
                )
            };
            out.push((format!("c:{}", row.chat.id), height, element));
            if super::sidebar_subagents_shown(
                row.status,
                &subagents,
                self.collapsed_subagents.contains(&row.chat.id),
            ) {
                for (subagent, is_last) in
                    super::branch_rows(selected.as_deref(), &row.chat.id, &subagents)
                {
                    let is_selected =
                        active_subagent.as_ref().is_some_and(|(chat_id, spawn_id)| {
                            chat_id == &row.chat.id
                                && spawn_id == &subagent.spawn.parent_tool_use_id
                        });
                    let id = format!("sa:{}:{}", row.chat.id, subagent.spawn.parent_tool_use_id);
                    out.push((
                        id,
                        super::SUBAGENT_ROW_HEIGHT,
                        self.render_subagent_sidebar_row(
                            subagent,
                            harness,
                            is_selected,
                            is_last,
                            theme,
                            cx,
                        ),
                    ));
                }
            }
        }
        if total > MAX_VISIBLE_SESSIONS {
            let hidden = total - MAX_VISIBLE_SESSIONS;
            out.push((
                format!("more:{flat_key}"),
                26.0,
                self.render_show_more_sessions_row(flat_key, hidden, expanded, false, theme, cx),
            ));
        }
        out
    }

    fn render_show_more_sessions_row(
        &self,
        key: String,
        hidden_count: usize,
        expanded: bool,
        indented: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = if expanded {
            SharedString::from("Show less")
        } else {
            SharedString::from(format!("Show {hidden_count} more"))
        };
        let glyph = if expanded {
            icons::ARROW_UP
        } else {
            icons::ALT_ARROW_DOWN
        };
        div()
            .id(SharedString::from(format!("sessions-more-{key}")))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(if indented {
                Theme::SPACE_SM + 6.0
            } else {
                Theme::SPACE_SM
            }))
            .py(px(4.0))
            .rounded(px(6.0))
            .text_size(px(12.0))
            .text_color(theme.text_muted)
            .cursor_pointer()
            .hover(|s| s.bg(theme.glass_hover()).text_color(theme.text))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.show_all_sessions.remove(&key) {
                    this.show_all_sessions.insert(key.clone());
                }
                cx.notify();
            }))
            .child(icon(glyph).size(px(12.0)).text_color(theme.text_muted))
            .child(label)
            .into_any_element()
    }

    /// Builds one collapsible project header for the "All projects" grouped
    /// view: `[📁 icon] [Project name] ── [N]`.
    /// Clicking toggles `expanded_spaces`; the hover action starts a session
    /// in this specific project.
    pub(crate) fn render_space_folder_header(
        &mut self,
        folder_id: String,
        name: SharedString,
        session_count: usize,
        is_collapsed: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = folder_id.clone();
        let toggle_id = key.clone();
        let hover_key = format!("folder-header-{key}");
        let click_hover = hover_key.clone();
        let hover_text = hover_key.clone();
        let action_hover = hover_key.clone();
        let menu_space = folder_id.clone();
        let new_session_space = folder_id.clone();
        let project_logo = {
            self.state
                .read(cx)
                .space_row(&folder_id)
                .and_then(|space| space.logo.clone())
        };
        div()
            .id(SharedString::from(format!("folder-header-{key}")))
            .group(hover_key.clone())
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .mb(px(2.0))
            .px(px(10.0))
            .h(px(28.0))
            .rounded(px(6.0))
            .cursor_pointer()
            .bg(motion::hover_blend(
                &click_hover,
                crate::theme::wash(0.0),
                crate::theme::wash(0.14),
            ))
            .on_hover(motion::hover_listener(hover_key, cx.entity_id()))
            .on_click(cx.listener(move |this, _, _, cx| {
                if this.expanded_spaces.contains(&toggle_id) {
                    this.expanded_spaces.remove(&toggle_id);
                } else {
                    this.expanded_spaces.insert(toggle_id.clone());
                }
                this.settings.expanded_spaces = this.expanded_spaces.clone();
                this.schedule_save(cx);
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                    this.space_menu.open((menu_space.clone(), event.position));
                    cx.notify();
                }),
            )
            // User-selected project logo, falling back to the folder mark.
            .child(if let Some(logo) = project_logo {
                div()
                    .size(px(16.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(project_logo_element(&logo, px(14.0), theme.text_muted))
                    .into_any_element()
            } else {
                crate::icons::icon(crate::icons::FOLDER)
                    .size(px(14.0))
                    .flex_none()
                    .text_color(theme.text_muted.opacity(0.7))
                    .into_any_element()
            })
            // Project name (truncated)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(motion::hover_blend(
                        &hover_text,
                        theme.text.opacity(0.85),
                        theme.text,
                    ))
                    .child(name),
            )
            // Session count badge (shown when collapsed and has sessions)
            .when(is_collapsed && session_count > 0, |el| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted.opacity(0.5))
                        .child(SharedString::from(format!("{session_count}"))),
                )
            })
            .child(
                crate::icons::icon(if is_collapsed {
                    crate::icons::ALT_ARROW_RIGHT
                } else {
                    crate::icons::ALT_ARROW_DOWN
                })
                .size(px(12.0))
                .flex_none()
                .text_color(theme.text_muted.opacity(0.65)),
            )
            .child(
                div()
                    .id(SharedString::from(format!("folder-new-session-{key}")))
                    .aria_label("New project session")
                    .size(px(24.0))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .opacity(0.0)
                    .group_hover(action_hover, |style| style.opacity(1.0))
                    .hover(|style| style.bg(theme.glass_hover()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_new_session_in(Some(new_session_space.clone()), cx);
                    }))
                    .child(
                        icon(icons::PEN_NEW_SQUARE)
                            .size(px(14.0))
                            .text_color(theme.text_muted.opacity(0.8)),
                    ),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)] // row render seam: call sites pass what they have
    pub(crate) fn render_grouped_session_row(
        &mut self,
        status: ChatIndicator,
        chat: komet_proto::Chat,
        folder: String,
        branch: Option<String>,
        selected: Option<&str>,
        now: chrono::DateTime<Utc>,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let is_selected = selected == Some(chat.id.as_str());
        let time_ago: SharedString =
            format_time_ago(chat.last_message_at.unwrap_or(chat.created_at), now).into();
        let harness = chat.config.as_ref().map(|config| config.harness);
        let orchestrator_planner = chat
            .config
            .as_ref()
            .and_then(|config| config.orchestrator.as_ref())
            .map(|orchestrator| orchestrator.planner.harness);
        let title = super::display_session_title(&chat);
        self.render_chat_row(
            chat.id.clone(),
            transcript::single_line(&title).into(),
            time_ago,
            folder.into(),
            branch.map(SharedString::from),
            harness,
            orchestrator_planner,
            status,
            is_selected,
            false,
            chat.pinned,
            theme,
            window,
            cx,
        )
    }

    /// "All projects" sidebar view: project sessions grouped by folder.
    /// Each `Space` becomes a collapsible folder header; clicking toggles it.
    /// Projects with no sessions show a "No conversations yet" placeholder.
    pub(crate) fn render_grouped_rows(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let now = Utc::now();

        // Collect all needed data from state while holding read lock.
        type SessionEntry = (
            (
                komet_proto::ChatIndicator,
                komet_proto::Chat,
                String,
                Option<String>,
            ),
            bool,
            bool,
        );
        struct SpaceGroup {
            id: String,
            name: String,
            sessions: Vec<SessionEntry>,
        }
        let groups: Vec<SpaceGroup> = {
            let state = self.state.read(cx);
            let spaces = state.spaces_sorted();

            // Bucket chats by space in one pass (this runs on every Shell frame),
            // most recent first; only the rows that are rendered get cloned.
            let mut by_space: std::collections::HashMap<&str, Vec<&komet_proto::Chat>> =
                std::collections::HashMap::new();
            for chat in state.chats.iter().filter(|c| !c.archived) {
                if let Some(space_id) = chat.space_id.as_deref() {
                    by_space.entry(space_id).or_default().push(chat);
                }
            }
            for chats in by_space.values_mut() {
                chats.sort_by_key(|c| std::cmp::Reverse(c.last_message_at.unwrap_or(c.created_at)));
            }

            // Build groups: one per space in alphabetical order.
            let space_groups: Vec<SpaceGroup> = spaces
                .iter()
                .map(|space| {
                    let chats: Vec<komet_proto::Chat> = by_space
                        .get(space.id.as_str())
                        .map(|chats| chats.iter().map(|c| (*c).clone()).collect())
                        .unwrap_or_default();
                    let sessions = chats
                        .into_iter()
                        .map(|chat| {
                            let status = state.display_status_for(&chat, now);
                            let mut folder = space.display_name().to_string();
                            if let Some(device) = state.device_name(&chat.device_id) {
                                folder = format!("{folder} @ {device}");
                            }
                            let branch = chat
                                .branch
                                .as_deref()
                                .map(str::trim)
                                .filter(|b| !b.is_empty())
                                .map(str::to_string);
                            (status, chat, folder, branch)
                        })
                        .collect();
                    let sessions = super::nest_session_rows_tree(sessions, |(_, chat, _, _)| {
                        (chat.id.clone(), chat.parent_chat_id.clone())
                    });
                    SpaceGroup {
                        id: space.id.clone(),
                        name: space.display_name().to_string(),
                        sessions,
                    }
                })
                .collect();

            space_groups
        };

        let selected = self.state.read(cx).selected_chat.clone();
        let subagents = self.transcript.read(cx).subagent_rows_all(cx);
        let active_subagent = self.active_subagent(cx);
        let mut elements: Vec<AnyElement> = Vec::new();

        if !self.settings.project_tree_expanded {
            let selected_session = groups
                .into_iter()
                .flat_map(|group| group.sessions)
                .find(|((_, chat, _, _), _, _)| selected.as_deref() == Some(chat.id.as_str()));
            if let Some(((status, chat, folder, branch), is_child, is_last_child)) =
                selected_session
            {
                let selected_id = selected.as_deref().unwrap_or_default();
                let harness = chat.config.as_ref().map(|c| c.harness);
                if is_child {
                    let time_ago: SharedString =
                        format_time_ago(chat.last_message_at.unwrap_or(chat.created_at), now)
                            .into();
                    let title: SharedString =
                        transcript::single_line(&super::display_session_title(&chat)).into();
                    elements.push(self.render_child_chat_sidebar_row(
                        chat.id.clone(),
                        title,
                        time_ago,
                        branch.map(SharedString::from),
                        harness,
                        status,
                        true,
                        is_last_child,
                        theme,
                        window,
                        cx,
                    ));
                } else {
                    elements.push(self.render_grouped_session_row(
                        status,
                        chat,
                        folder,
                        branch,
                        selected.as_deref(),
                        now,
                        theme,
                        window,
                        cx,
                    ));
                }
                if super::sidebar_subagents_shown(
                    status,
                    &subagents,
                    self.collapsed_subagents.contains(selected_id),
                ) {
                    for (subagent, is_last) in
                        super::branch_rows(selected.as_deref(), selected_id, &subagents)
                    {
                        let is_selected =
                            active_subagent.as_ref().is_some_and(|(chat_id, spawn_id)| {
                                chat_id == selected_id
                                    && spawn_id == &subagent.spawn.parent_tool_use_id
                            });
                        elements.push(self.render_subagent_sidebar_row(
                            subagent,
                            harness,
                            is_selected,
                            is_last,
                            theme,
                            cx,
                        ));
                    }
                }
            }
            return elements;
        }

        for group in groups {
            let is_collapsed = !self.expanded_spaces.contains(&group.id);
            let count = group.sessions.len();
            let header = self.render_space_folder_header(
                group.id.clone(),
                SharedString::from(group.name),
                count,
                is_collapsed,
                theme,
                cx,
            );
            elements.push(header);

            if is_collapsed {
                // A collapsed project shows its header only: no session rows,
                // not even the selected one. Pinning the active session here
                // made the collapse look like it did nothing.
                continue;
            }
            if group.sessions.is_empty() {
                // Placeholder: "No conversations yet"
                elements.push(
                    div()
                        .px(px(Theme::SPACE_SM + 6.0))
                        .pb(px(4.0))
                        .text_size(px(12.0))
                        .text_color(theme.text_faint)
                        .child(SharedString::from("No conversations yet"))
                        .into_any_element(),
                );
            } else {
                let group_id = group.id.clone();
                let total = group.sessions.len();
                let expanded = self.show_all_sessions.contains(&group_id);
                let visible = if expanded {
                    total
                } else {
                    MAX_VISIBLE_SESSIONS
                };
                let mut rows_div = div().flex().flex_col().gap(px(2.0)).pb(px(4.0));
                let visible_sessions = super::hide_collapsed_children(
                    group.sessions,
                    &self.collapsed_subagents,
                    |(_, chat, _, _)| (chat.id.clone(), chat.parent_chat_id.clone()),
                );
                for ((status, chat, folder, branch), is_child, is_last_child) in
                    visible_sessions.into_iter().take(visible)
                {
                    let chat_id = chat.id.clone();
                    let harness = chat.config.as_ref().map(|c| c.harness);
                    let element = if is_child {
                        let time_ago: SharedString =
                            format_time_ago(chat.last_message_at.unwrap_or(chat.created_at), now)
                                .into();
                        let title: SharedString =
                            transcript::single_line(&super::display_session_title(&chat)).into();
                        let is_selected = selected.as_deref() == Some(chat_id.as_str());
                        self.render_child_chat_sidebar_row(
                            chat.id.clone(),
                            title,
                            time_ago,
                            branch.map(SharedString::from),
                            harness,
                            status,
                            is_selected,
                            is_last_child,
                            theme,
                            window,
                            cx,
                        )
                    } else {
                        self.render_grouped_session_row(
                            status,
                            chat,
                            folder,
                            branch,
                            selected.as_deref(),
                            now,
                            theme,
                            window,
                            cx,
                        )
                    };
                    rows_div = rows_div.child(element);
                    if super::sidebar_subagents_shown(
                        status,
                        &subagents,
                        self.collapsed_subagents.contains(&chat_id),
                    ) {
                        for (subagent, is_last) in
                            super::branch_rows(selected.as_deref(), &chat_id, &subagents)
                        {
                            let is_selected =
                                active_subagent
                                    .as_ref()
                                    .is_some_and(|(active_chat, spawn_id)| {
                                        active_chat == &chat_id
                                            && spawn_id == &subagent.spawn.parent_tool_use_id
                                    });
                            rows_div = rows_div.child(self.render_subagent_sidebar_row(
                                subagent,
                                harness,
                                is_selected,
                                is_last,
                                theme,
                                cx,
                            ));
                        }
                    }
                }
                if total > MAX_VISIBLE_SESSIONS {
                    rows_div = rows_div.child(self.render_show_more_sessions_row(
                        group_id,
                        total - MAX_VISIBLE_SESSIONS,
                        expanded,
                        true,
                        theme,
                        cx,
                    ));
                }
                elements.push(rows_div.into_any_element());
            }
        }

        elements
    }

    /// The sidebar's archived shelf: header is label + hairline + chevron ("Archived (N)" closed,
    /// "Archived" open), rows are 36px SLIM one-liners (dimmed harness mark,
    /// title, time-ago right — the time yields to Unarchive on row hover),
    /// and the tail pages behind an explicit "Show N more" row (initial 10,
    /// +25 a click). `None` when nothing is archived under the current
    /// project filter, with Threads kept independent of the selected project.
    pub(crate) fn render_archived_section(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        const INITIAL: usize = 10;
        const PAGE: usize = 25;
        let now = Utc::now();
        let filter = self.settings.space_filter.clone();
        let rows: Vec<komet_proto::Chat> = {
            let state = self.state.read(cx);
            state
                .chats
                .iter()
                .filter(|c| c.archived)
                .filter(|chat| match &filter {
                    Some(space_id) => {
                        chat.space_id.as_deref() == Some(space_id.as_str())
                            || chat.space_id.is_none()
                    }
                    None => true,
                })
                .cloned()
                .collect()
        };
        if rows.is_empty() {
            return None;
        }
        let total = rows.len();
        let open = self.archived_open;
        let shown = self.archived_shown.max(INITIAL);
        // Header (settled-shelf toggle): muted 12px label, a hairline
        // filling the middle, chevron flipping open/closed. The count only
        // shows while collapsed — expanded, the rows speak for themselves.
        let label: SharedString = if open {
            "Archived".into()
        } else {
            format!("Archived ({total})").into()
        };
        let header = div()
            .id("archived-toggle")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .mt(px(12.0))
            .mb(px(4.0))
            .px(px(10.0))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.archived_open = !this.archived_open;
                this.archived_shown = INITIAL;
                cx.notify();
            }))
            .child(
                div()
                    .flex_none()
                    .text_size(px(12.0))
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .text_color(theme.text_muted.opacity(0.5))
                    .child(label),
            )
            .child(div().h(px(1.0)).flex_1().bg(theme.border.opacity(0.6)))
            .child(
                crate::icons::icon(if open {
                    crate::icons::ALT_ARROW_DOWN
                } else {
                    crate::icons::ALT_ARROW_RIGHT
                })
                .size(px(12.0))
                .flex_none()
                .text_color(theme.text_muted.opacity(0.5)),
            );
        let mut section = div().flex().flex_col().child(header);
        if open {
            let selected = self.state.read(cx).selected_chat.clone();
            let selected_wash = crate::theme::glass_selected_bg();
            let mut list = div().flex().flex_col().gap(px(2.0));
            for chat in rows.into_iter().take(shown) {
                let id = chat.id.clone();
                let hovered = self.archived_hover.as_deref() == Some(id.as_str());
                let is_selected = selected.as_deref() == Some(id.as_str());
                let title: SharedString = transcript::single_line(
                    &chat.title.clone().unwrap_or_else(|| "New session".into()),
                )
                .into();
                let time_ago: SharedString =
                    format_time_ago(chat.last_message_at.unwrap_or(chat.created_at), now).into();
                let (mark, tint) = chat
                    .config
                    .as_ref()
                    .map(|c| crate::pickers::harness_brand_icon(c.harness))
                    .unwrap_or((crate::icons::CHAT_ROUND_LINE, None));
                // Right slot: time at rest; the Unarchive affordance takes
                // its place on row hover ("only the time/jump label
                // yields to the settle affordance").
                let right: AnyElement = if hovered {
                    let restore_id = id.clone();
                    // Metrics match the active rows' Archive pill exactly
                    // (18px pill, 11px icon, 10px label, padding bled right)
                    // — two sizes of the same affordance read as a mistake.
                    div()
                        .id(SharedString::from(format!("archived-restore-{id}")))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .h(px(18.0))
                        .px(px(4.0))
                        .mr(px(-4.0))
                        .rounded(px(5.0))
                        .bg(crate::theme::wash(0.10))
                        .hover(|s| s.bg(crate::theme::wash(0.18)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_chat_archived(restore_id.clone(), false, cx);
                        }))
                        .child(
                            crate::icons::icon(crate::icons::ARCHIVE_UP_MINIMALISTIC)
                                .size(px(11.0))
                                .flex_none()
                                .text_color(theme.text_muted),
                        )
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(theme.text_muted)
                                .child(SharedString::from("Unarchive")),
                        )
                        .into_any_element()
                } else {
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted.opacity(0.55))
                        .child(time_ago)
                        .into_any_element()
                };
                let hover_id = id.clone();
                let open_id = id.clone();
                let menu_id = id.clone();
                list = list.child(
                    div()
                        .id(SharedString::from(format!("archived-{id}")))
                        .h(px(36.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(10.0))
                        .rounded(px(6.0))
                        .cursor_pointer()
                        .when(is_selected, |el| el.bg(selected_wash))
                        .when(!is_selected, |el| el.hover(|s| s.bg(theme.glass_hover())))
                        .on_hover(cx.listener(move |this, entered: &bool, _, cx| {
                            if *entered {
                                if this.archived_hover.as_deref() != Some(hover_id.as_str()) {
                                    this.archived_hover = Some(hover_id.clone());
                                    cx.notify();
                                }
                            } else if this.archived_hover.as_deref() == Some(hover_id.as_str()) {
                                this.archived_hover = None;
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_chat(open_id.clone(), cx);
                        }))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                                this.chat_menu.open((menu_id.clone(), event.position));
                                cx.notify();
                            }),
                        )
                        // Archived history recedes: dimmed mark at rest,
                        // restored on hover (grayscale favicon).
                        .child(
                            crate::icons::icon(mark)
                                .size(px(14.0))
                                .flex_none()
                                .text_color(if hovered || is_selected {
                                    tint.unwrap_or(theme.text_muted)
                                } else {
                                    tint.unwrap_or(theme.text_muted).opacity(0.4)
                                }),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_size(px(13.0))
                                .text_color(if hovered || is_selected {
                                    theme.text
                                } else {
                                    theme.text.opacity(0.55)
                                })
                                .child(title),
                        )
                        .child(right),
                );
            }
            // Mount fade: the shelf popping in whole read as jank — a quick
            // fade on the expanded list softens the accordion.
            section = section.child(motion::fade_quick("archived-list", list));
            if total > shown {
                let remaining = (total - shown).min(PAGE);
                section = section.child(
                    div()
                        .id("archived-more")
                        // Sits outside the rows' gapped column — match the
                        // list's 2px row gap or it fuses with the last row.
                        .mt(px(2.0))
                        .h(px(36.0))
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(10.0))
                        .px(px(10.0))
                        .rounded(px(6.0))
                        .text_size(px(13.0))
                        .text_color(theme.text_muted.opacity(0.55))
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.glass_hover()).text_color(theme.text))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.archived_shown = this.archived_shown.max(INITIAL) + PAGE;
                            cx.notify();
                        }))
                        .child(
                            crate::icons::icon(crate::icons::PLUS)
                                .size(px(14.0))
                                .flex_none(),
                        )
                        .child(SharedString::from(format!("Show {remaining} more"))),
                );
            }
        }
        Some(section.pb(px(Theme::SPACE_SM)).into_any_element())
    }
}
