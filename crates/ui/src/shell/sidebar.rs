use gpui::{AnyElement, Context, IntoElement, MouseButton, SharedString, Window, div, px};
use komet_engine::environments::LOCAL_ENV_ID;
use komet_proto::{ChatIndicator, WorkspaceScope};

use super::*;
use crate::motion;
use crate::popover;
use crate::state::{WorkspaceEntry, WorkspaceStatus};
use crate::theme::Theme;

#[derive(Clone, Debug)]
pub struct SidebarSessionRow {
    pub status: ChatIndicator,
    pub chat: komet_proto::Chat,
    pub folder: String,
    pub branch: Option<String>,
}

pub(super) fn nest_session_rows_tree<T>(
    rows: Vec<T>,
    identity: impl Fn(&T) -> (String, Option<String>),
) -> Vec<(T, bool, bool)> {
    use std::collections::{HashMap, HashSet};

    let known: HashSet<String> = rows.iter().map(|row| identity(row).0).collect();
    let mut roots = Vec::new();
    let mut children: HashMap<String, Vec<T>> = HashMap::new();
    for row in rows {
        let (_, parent) = identity(&row);
        if let Some(parent) = parent.filter(|parent| known.contains(parent)) {
            children.entry(parent).or_default().push(row);
        } else {
            roots.push(row);
        }
    }

    fn append<T>(
        row: T,
        is_child: bool,
        is_last_child: bool,
        children: &mut HashMap<String, Vec<T>>,
        identity: &impl Fn(&T) -> (String, Option<String>),
        output: &mut Vec<(T, bool, bool)>,
    ) {
        let (id, _) = identity(&row);
        output.push((row, is_child, is_last_child));
        if let Some(nested) = children.remove(&id) {
            let total = nested.len();
            for (index, child) in nested.into_iter().enumerate() {
                append(child, true, index + 1 == total, children, identity, output);
            }
        }
    }

    let mut output = Vec::with_capacity(known.len());
    for row in roots {
        append(row, false, false, &mut children, &identity, &mut output);
    }
    // Malformed cycles are not expected from Komet-created chats; keep their
    // rows visible rather than making the sidebar lose them.
    for rows in children.into_values() {
        for row in rows {
            output.push((row, false, false));
        }
    }
    output
}

/// Hide nested child rows whose ancestor is in `collapsed`, preserving the
/// order and `is_last_child` flags of visible siblings. Reuses the same
/// double-click `collapsed_subagents` state as virtual subagent rows.
pub(super) fn hide_collapsed_children<T>(
    rows: Vec<(T, bool, bool)>,
    collapsed: &std::collections::HashSet<String>,
    identity: impl Fn(&T) -> (String, Option<String>),
) -> Vec<(T, bool, bool)> {
    if collapsed.is_empty() {
        return rows;
    }
    let mut hidden: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(rows.len());
    for (row, is_child, is_last_child) in rows {
        let (id, parent) = identity(&row);
        let parent_hidden = is_child
            && parent
                .as_deref()
                .is_some_and(|p| collapsed.contains(p) || hidden.contains(p));
        if parent_hidden {
            hidden.insert(id);
            continue;
        }
        out.push((row, is_child, is_last_child));
    }
    out
}

#[cfg(test)]
pub(super) fn nest_session_rows<T>(
    rows: Vec<T>,
    identity: impl Fn(&T) -> (String, Option<String>),
) -> Vec<T> {
    nest_session_rows_tree(rows, identity)
        .into_iter()
        .map(|(row, _, _)| row)
        .collect()
}

/// Human-readable session title for sidebar rows. Orchestrator and delegated
/// child chats keep an internal prefix (`orchestrator:<run_id>:<task_id> ...`
/// or `Delegated: ...`) in `chat.title` for deduplication; strip that prefix
/// and any leading `Task <id>` boilerplate so the row displays the session's
/// description.
pub(super) fn display_session_title(chat: &komet_proto::Chat) -> String {
    let raw = chat.title.as_deref().unwrap_or("New session").trim();
    if chat.parent_chat_id.is_none() {
        return if raw.is_empty() {
            "New session".to_string()
        } else {
            raw.to_string()
        };
    }
    let stripped = if let Some(rest) = raw.strip_prefix("orchestrator:") {
        rest.split_once(char::is_whitespace)
            .map(|(_, body)| body.trim_start())
            .unwrap_or(raw)
    } else if let Some(rest) = raw.strip_prefix("Delegated:") {
        rest.trim_start()
    } else {
        raw
    };
    let stripped = if let Some(rest) = stripped.strip_prefix("Task ") {
        rest.split_once(char::is_whitespace)
            .map(|(_, body)| body.trim_start())
            .filter(|body| !body.is_empty())
            .unwrap_or(stripped)
    } else {
        stripped
    };
    let cleaned = stripped.trim();
    if cleaned.is_empty() {
        "Delegated task".to_string()
    } else {
        cleaned.to_string()
    }
}

/// Drawn tree-branch gutter (`├─` / `└─`) shared by nested orchestrator child
/// sessions and virtual subagent rows.
fn branch_gutter(is_last: bool, row_height: f32, color: gpui::Hsla) -> AnyElement {
    let center_y = row_height / 2.0;
    let vertical_h = if is_last { center_y } else { row_height };
    div()
        .relative()
        .w(px(16.0))
        .h_full()
        .flex_none()
        .child(
            div()
                .absolute()
                .left(px(5.0))
                .top(px(0.0))
                .w(px(1.0))
                .h(px(vertical_h))
                .bg(color),
        )
        .child(
            div()
                .absolute()
                .left(px(5.0))
                .top(px(center_y))
                .w(px(9.0))
                .h(px(1.0))
                .bg(color),
        )
        .into_any_element()
}

/// Provider brand icon for nested tree rows, falling back to a status dot if
/// the harness is unknown.
fn provider_or_dot(
    harness: Option<komet_proto::HarnessId>,
    fallback_tint: gpui::Hsla,
) -> AnyElement {
    match harness.map(crate::pickers::harness_brand_icon) {
        Some((path, tint)) => icon(path)
            .size(px(12.0))
            .flex_none()
            .text_color(tint.unwrap_or(fallback_tint))
            .into_any_element(),
        None => div()
            .flex_none()
            .size(px(6.0))
            .rounded_full()
            .bg(fallback_tint)
            .into_any_element(),
    }
}

/// Estimated height of one virtual subagent row (FLIP list + branch gutter).
pub(super) const SUBAGENT_ROW_HEIGHT: f32 = 46.0;

/// Subagent rows to nest under `chat_id`: only the selected session owns the
/// loaded transcript, so every other chat gets none. Each entry carries
/// `is_last` so the branch gutter stops at the last elbow.
pub(super) fn branch_rows<'a, T>(
    selected_chat: Option<&str>,
    chat_id: &str,
    rows: &'a [T],
) -> Vec<(&'a T, bool)> {
    if selected_chat != Some(chat_id) {
        return Vec::new();
    }
    let total = rows.len();
    rows.iter()
        .enumerate()
        .map(|(index, row)| (row, index + 1 == total))
        .collect()
}

/// Whether the sidebar should show the selected chat's subagent rows: only
/// while the session still has work, or a child is still running. Settled
/// rows stay reachable from the transcript's spawn chips and composer popup.
pub(super) fn sidebar_subagents_visible(
    status: ChatIndicator,
    rows: &[crate::transcript::SubagentRowData],
) -> bool {
    matches!(
        status,
        ChatIndicator::Working | ChatIndicator::AwaitingInput
    ) || rows
        .iter()
        .any(crate::transcript::SubagentRowData::is_running)
}

/// Whether this session's subagent rows are shown: the sidebar visibility
/// rule, unless the user collapsed them with a double-click on the session row.
pub(super) fn sidebar_subagents_shown(
    status: ChatIndicator,
    rows: &[crate::transcript::SubagentRowData],
    collapsed: bool,
) -> bool {
    !collapsed && sidebar_subagents_visible(status, rows)
}

/// Rest and hover backgrounds for a virtual subagent row: unselected rows
/// rest transparent and only brighten on hover, like session rows.
pub(super) fn subagent_row_backgrounds(
    selected: bool,
    rest_bg: gpui::Hsla,
    hover_bg: gpui::Hsla,
) -> (gpui::Hsla, gpui::Hsla) {
    if selected {
        (rest_bg, rest_bg)
    } else {
        (rest_bg, hover_bg)
    }
}

#[cfg(test)]
mod tests {
    use super::nest_session_rows;

    #[derive(Debug, PartialEq, Eq)]
    struct Row {
        id: &'static str,
        parent: Option<&'static str>,
    }

    #[test]
    fn child_rows_follow_their_parent_without_hiding_orphans() {
        let rows = vec![
            Row {
                id: "child",
                parent: Some("parent"),
            },
            Row {
                id: "other",
                parent: None,
            },
            Row {
                id: "parent",
                parent: None,
            },
            Row {
                id: "orphan",
                parent: Some("deleted"),
            },
        ];
        let nested = nest_session_rows(rows, |row| {
            (row.id.to_string(), row.parent.map(str::to_string))
        });
        assert_eq!(
            nested.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec!["other", "parent", "child", "orphan"]
        );
    }

    #[test]
    fn branch_rows_only_nest_under_the_selected_chat() {
        let rows = ["agent-a", "agent-b"];
        let selected = super::branch_rows(Some("chat-1"), "chat-1", &rows);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0], (&"agent-a", false));
        assert_eq!(selected[1], (&"agent-b", true));

        assert!(super::branch_rows(Some("chat-2"), "chat-1", &rows).is_empty());
        assert!(super::branch_rows(None, "chat-1", &rows).is_empty());
        let empty: [&str; 0] = [];
        assert!(super::branch_rows(Some("chat-1"), "chat-1", &empty).is_empty());
    }

    #[test]
    fn sidebar_subagents_hide_once_the_session_is_done() {
        use komet_proto::ChatIndicator;
        let row = |status: Option<komet_doc::SubagentStatus>| crate::transcript::SubagentRowData {
            spawn: crate::subagent::SubagentSpawn {
                parent_tool_use_id: "s".into(),
                title: "scan".into(),
                model: None,
                status,
                duration_ms: None,
                tool_count: None,
            },
            live: None,
            target_device_id: None,
        };
        let done = vec![row(Some(komet_doc::SubagentStatus::Done))];
        assert!(!super::sidebar_subagents_visible(
            ChatIndicator::Completed,
            &done
        ));
        assert!(!super::sidebar_subagents_visible(
            ChatIndicator::Idle,
            &done
        ));
        assert!(!super::sidebar_subagents_visible(
            ChatIndicator::Errored,
            &done
        ));
        assert!(super::sidebar_subagents_visible(
            ChatIndicator::Working,
            &done
        ));
        assert!(super::sidebar_subagents_visible(
            ChatIndicator::AwaitingInput,
            &done
        ));

        let running = vec![row(Some(komet_doc::SubagentStatus::Running))];
        assert!(super::sidebar_subagents_visible(
            ChatIndicator::Completed,
            &running
        ));
        assert!(super::sidebar_subagents_visible(
            ChatIndicator::Idle,
            &running
        ));

        // The double-click collapse overrides the visibility rule, even while
        // a child is still running.
        assert!(super::sidebar_subagents_shown(
            ChatIndicator::Working,
            &done,
            false
        ));
        assert!(!super::sidebar_subagents_shown(
            ChatIndicator::Working,
            &done,
            true
        ));
        assert!(!super::sidebar_subagents_shown(
            ChatIndicator::Working,
            &running,
            true
        ));
        assert!(super::sidebar_subagents_shown(
            ChatIndicator::Completed,
            &running,
            false
        ));
    }

    #[test]
    fn subagent_row_backgrounds_are_restful_when_unselected() {
        let rest = gpui::hsla(0.0, 1.0, 0.5, 1.0);
        let hover = gpui::hsla(0.6, 1.0, 0.5, 1.0);
        let (bg, hover_bg) = super::subagent_row_backgrounds(false, rest, hover);
        assert_eq!(bg, rest);
        assert_eq!(hover_bg, hover);
        let (bg, hover_bg) = super::subagent_row_backgrounds(true, rest, hover);
        assert_eq!(bg, rest);
        assert_eq!(hover_bg, rest);
    }

    #[test]
    fn nest_session_rows_tree_marks_children_and_last_child() {
        let rows = vec![
            Row {
                id: "parent",
                parent: None,
            },
            Row {
                id: "child-1",
                parent: Some("parent"),
            },
            Row {
                id: "child-2",
                parent: Some("parent"),
            },
            Row {
                id: "orphan",
                parent: Some("missing"),
            },
        ];
        let nested = super::nest_session_rows_tree(rows, |row| {
            (row.id.to_string(), row.parent.map(str::to_string))
        });
        assert_eq!(
            nested
                .iter()
                .map(|(row, is_child, is_last)| (row.id, *is_child, *is_last))
                .collect::<Vec<_>>(),
            vec![
                ("parent", false, false),
                ("child-1", true, false),
                ("child-2", true, true),
                ("orphan", false, false),
            ]
        );
    }

    #[test]
    fn display_session_title_strips_orchestrator_and_delegated_prefixes() {
        let chat = |title: &str, parent: Option<&str>| komet_proto::Chat {
            id: "c1".into(),
            device_id: "d1".into(),
            title: Some(title.into()),
            archived: false,
            pinned: false,
            cwd: None,
            branch: None,
            checkout_id: None,
            config: None,
            last_message_preview: None,
            last_message_at: None,
            created_at: chrono::Utc::now(),
            harness_session_id: None,
            harness_session_cwd: None,
            space_id: None,
            last_seen_at: None,
            room_gen: None,
            parent_chat_id: parent.map(str::to_string),
        };
        assert_eq!(
            super::display_session_title(&chat(
                "orchestrator:ff4a8473-cdb5-4c00:t1 Task t1\nImplement sidebar tree view",
                Some("parent"),
            )),
            "Implement sidebar tree view"
        );
        assert_eq!(
            super::display_session_title(&chat(
                "orchestrator:ff4a8473-cdb5-4c00:t2 Fix auth timeout",
                Some("parent"),
            )),
            "Fix auth timeout"
        );
        assert_eq!(
            super::display_session_title(&chat("Delegated: Audit billing", Some("parent"))),
            "Audit billing"
        );
        assert_eq!(
            super::display_session_title(&chat("Push All Changes to PR", None)),
            "Push All Changes to PR"
        );
    }

    #[test]
    fn hide_collapsed_children_hides_collapsed_parent_descendants() {
        let rows = vec![
            Row {
                id: "parent",
                parent: None,
            },
            Row {
                id: "child-1",
                parent: Some("parent"),
            },
            Row {
                id: "grandchild",
                parent: Some("child-1"),
            },
            Row {
                id: "other",
                parent: None,
            },
        ];
        let nested = super::nest_session_rows_tree(rows, |row| {
            (row.id.to_string(), row.parent.map(str::to_string))
        });
        let collapsed = std::collections::HashSet::from(["parent".to_string()]);
        let visible = super::hide_collapsed_children(nested, &collapsed, |row| {
            (row.id.to_string(), row.parent.map(str::to_string))
        });
        assert_eq!(
            visible.iter().map(|(r, _, _)| r.id).collect::<Vec<_>>(),
            vec!["parent", "other"]
        );
    }
}

impl Shell {
    /// `(chat_id, spawn_id)` of the subagent currently shown by the right pane,
    /// if its active surface is a subagent transcript. Used to highlight the
    /// virtual tree row without a second selection state.
    pub(super) fn active_subagent(&self, cx: &App) -> Option<(String, SharedString)> {
        if !self.right_pane_open(cx) {
            return None;
        }
        let RightSurface::Subagent(id) = self.resolved_right_active(cx) else {
            return None;
        };
        let open = self.subagent_tabs.get(&id)?.read(cx).open();
        Some((
            open.chat_id.to_string(),
            open.spawn.parent_tool_use_id.clone(),
        ))
    }

    /// One virtual subagent row nested under its parent session: a drawn
    /// branch gutter, provider logo, title and live status line.
    pub(super) fn render_subagent_sidebar_row(
        &self,
        row: &crate::transcript::SubagentRowData,
        harness: Option<komet_proto::HarnessId>,
        selected: bool,
        is_last: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use komet_doc::SubagentStatus;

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
        let status_label = crate::subagent::subagent_status_label(
            row.spawn.status,
            row.live.as_ref(),
            row.spawn.duration_ms,
        )
        .unwrap_or_default();
        let title = row.spawn.title.clone();
        let spawn_id = row.spawn.parent_tool_use_id.clone();
        let click_row = row.clone();
        let branch_color = theme.accent.opacity(0.45);
        let (hover, text) = (theme.glass_hover(), theme.text);
        let rest_bg = if selected {
            crate::theme::wash(0.085)
        } else {
            crate::theme::wash(0.0)
        };
        let (row_bg, hover_bg) = subagent_row_backgrounds(selected, rest_bg, hover);
        let rest_text = if selected { text } else { text.opacity(0.8) };

        div()
            .id(SharedString::from(format!("sidebar-subagent-{spawn_id}")))
            .h(px(SUBAGENT_ROW_HEIGHT))
            .flex()
            .flex_row()
            .items_center()
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.open_subagent_tab(&click_row, cx);
            }))
            .child(branch_gutter(is_last, SUBAGENT_ROW_HEIGHT, branch_color))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(if selected {
                        crate::theme::hairline(0.16)
                    } else {
                        gpui::transparent_black()
                    })
                    .px(px(Theme::SPACE_SM))
                    .py(px(6.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .bg(row_bg)
                    .hover(|s| s.bg(hover_bg))
                    .text_color(rest_text)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(provider_or_dot(harness, theme.text_muted))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .line_height(px(16.0))
                                    .child(title),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .truncate()
                            .text_size(px(10.5))
                            .line_height(px(13.0))
                            .text_color(tint)
                            .child(SharedString::from(status_label)),
                    ),
            )
            .into_any_element()
    }

    /// One nested orchestrator / delegated child session row using the same
    /// tree-branch architecture as virtual subagent rows: drawn gutter,
    /// provider logo, session description, spinner-only Working indicator, and
    /// branch/status subline.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_child_chat_sidebar_row(
        &self,
        id: String,
        title: SharedString,
        time_ago: SharedString,
        branch: Option<SharedString>,
        harness: Option<komet_proto::HarnessId>,
        status: komet_proto::ChatIndicator,
        selected: bool,
        is_last: bool,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status_color = spaces::status_dot_color(status, theme);
        let branch_color = theme.accent.opacity(0.45);
        let (hover, text) = (theme.glass_hover(), theme.text);
        let subline = theme.text_muted.opacity(0.5);
        let rest_bg = if selected {
            crate::theme::wash(0.085)
        } else {
            crate::theme::wash(0.0)
        };
        let (row_bg, hover_bg) = subagent_row_backgrounds(selected, rest_bg, hover);
        let rest_text = if selected { text } else { text.opacity(0.8) };
        let select_id = id.clone();
        let menu_id = id.clone();

        let status_glyph: AnyElement = match status {
            komet_proto::ChatIndicator::Working => {
                crate::loaders::dot_ring_spinner(10.0, status_color, cx.entity_id(), window, cx)
            }
            komet_proto::ChatIndicator::Completed => icon(icons::CHECK)
                .size(px(11.0))
                .flex_none()
                .text_color(status_color)
                .into_any_element(),
            komet_proto::ChatIndicator::AwaitingInput | komet_proto::ChatIndicator::Errored => {
                div()
                    .size(px(6.0))
                    .flex_none()
                    .rounded_full()
                    .bg(status_color)
                    .into_any_element()
            }
            komet_proto::ChatIndicator::Idle => div()
                .flex_none()
                .text_size(px(10.0))
                .font_weight(gpui::FontWeight::MEDIUM)
                .text_color(subline)
                .child(time_ago.clone())
                .into_any_element(),
        };

        let status_subtext: Option<(&'static str, gpui::Hsla)> = match status {
            komet_proto::ChatIndicator::Completed => Some(("Done", status_color)),
            komet_proto::ChatIndicator::Errored => Some(("Failed", status_color)),
            komet_proto::ChatIndicator::AwaitingInput => Some(("Input", status_color)),
            komet_proto::ChatIndicator::Working | komet_proto::ChatIndicator::Idle => None,
        };

        div()
            .id(SharedString::from(format!("sidebar-child-chat-{id}")))
            .h(px(SUBAGENT_ROW_HEIGHT))
            .flex()
            .flex_row()
            .items_center()
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                cx.stop_propagation();
                if event.click_count() >= 2 {
                    this.toggle_subagents_collapsed(select_id.clone(), cx);
                } else {
                    this.open_chat(select_id.clone(), cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.chat_menu.open((menu_id.clone(), event.position));
                    cx.notify();
                }),
            )
            .child(branch_gutter(is_last, SUBAGENT_ROW_HEIGHT, branch_color))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .rounded(px(10.0))
                    .border_1()
                    .border_color(if selected {
                        crate::theme::hairline(0.16)
                    } else {
                        gpui::transparent_black()
                    })
                    .px(px(Theme::SPACE_SM))
                    .py(px(6.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .bg(row_bg)
                    .hover(|s| s.bg(hover_bg))
                    .text_color(rest_text)
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(provider_or_dot(harness, theme.text_muted))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_size(px(12.5))
                                    .line_height(px(16.0))
                                    .child(title),
                            )
                            .child(div().flex_none().flex().items_center().child(status_glyph)),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .when_some(branch, |el, branch| {
                                el.child(
                                    icon(icons::GIT_BRANCH)
                                        .size(px(10.5))
                                        .flex_none()
                                        .text_color(subline),
                                )
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .line_height(px(13.0))
                                        .text_color(subline)
                                        .child(branch),
                                )
                            })
                            .when_some(status_subtext, |el, (label, color)| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .text_size(px(10.5))
                                        .line_height(px(13.0))
                                        .text_color(color)
                                        .child(SharedString::from(label)),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_sidebar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::of(cx).clone();
        let inner: AnyElement = match self.route {
            Route::Settings(section) => self.render_settings_nav(section, &theme, cx),
            Route::Chat | Route::Extensions | Route::Automations => {
                self.render_chat_sidebar(&theme, window, cx)
            }
        };
        let target = self.sidebar_target();
        // Transparent — the sidebar sits directly on the shell surface; the
        // rounded workspace border provides the separation.
        self.pane_container(
            self.sidebar_tween,
            target,
            div().h_full().child(inner).into_any_element(),
        )
    }

    /// Settings-mode sidebar (komet settings-sidebar.tsx): window-control
    /// strip, "Settings" heading, icon section rows styled like session rows,
    /// and a Back row pinned to the bottom.
    pub(super) fn render_settings_nav(
        &mut self,
        section: SettingsSection,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Match the user's dragged sidebar width — the pane container clips to
        // it, so a hardcoded default here left hover washes stopping short of
        // the sidebar's right edge (user-reported). Device identity lives on
        // the Accounts page now — the one surface where the device matters.
        let language = self.settings.language;
        div()
            .w(px(self.settings.sidebar_width))
            .h_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("settings-nav-scroll")
                    .flex_1()
                    .min_h_0()
                    // Keep the navigation scrollable on compact windows while
                    // keeping the Back control reachable below.
                    .overflow_y_scroll()
                    .px(px(Theme::SPACE_SM))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(Theme::SPACE_SM))
                            .pt(px(12.0))
                            .pb(px(4.0))
                            .text_size(px(11.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(theme.text_muted.opacity(0.6))
                            .child(SharedString::from(match language {
                                crate::settings::Language::English => "Settings",
                                crate::settings::Language::French => "Paramètres",
                            })),
                    )
                    .child({
                        let mut items: Vec<AnyElement> = Vec::new();
                        let mut last_group: Option<&'static str> = None;
                        for item in SettingsSection::ALL.iter().copied() {
                            if let Some(group) = item.group_in(language)
                                && last_group != Some(group)
                            {
                                last_group = Some(group);
                                items.push(
                                    div()
                                        .px(px(Theme::SPACE_SM))
                                        .pt(px(10.0))
                                        .pb(px(2.0))
                                        .text_size(px(10.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(theme.text_muted.opacity(0.6))
                                        .child(SharedString::from(group))
                                        .into_any_element(),
                                );
                            }
                            let selected = item == section;
                            let icon_tint = if selected {
                                theme.on_accent
                            } else {
                                theme.text_muted
                            };
                            items.push(
                                div()
                                    .id(SharedString::from(format!(
                                        "settings-nav-{}",
                                        item.label_in(language)
                                    )))
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .rounded(px(10.0))
                                    .px(px(Theme::SPACE_SM))
                                    .py(px(6.0))
                                    .text_size(px(13.0))
                                    .border_1()
                                    .border_color(if selected {
                                        crate::theme::hairline(0.16)
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .when(selected, |el| {
                                        el.bg(crate::theme::wash(0.085))
                                            .font_weight(gpui::FontWeight::MEDIUM)
                                    })
                                    .when(selected && !theme.is_glass(), |el| el.shadow_xs())
                                    .text_color(if selected {
                                        theme.text
                                    } else {
                                        theme.text_muted
                                    })
                                    .cursor_pointer()
                                    .hover(|s| {
                                        s.bg(if selected {
                                            crate::theme::wash(0.085)
                                        } else {
                                            theme.glass_hover()
                                        })
                                        .text_color(theme.text)
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_settings(item, cx)
                                    }))
                                    .child(
                                        div()
                                            .size(px(24.0))
                                            .flex_none()
                                            .rounded(px(7.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(selected, |el| el.bg(theme.accent))
                                            .child(
                                                icon(item.nav_icon())
                                                    .size(px(15.0))
                                                    .text_color(icon_tint),
                                            ),
                                    )
                                    .child(SharedString::from(item.label_in(language)))
                                    .into_any_element(),
                            );
                        }
                        div().flex().flex_col().gap(px(2.0)).children(items)
                    }),
            )
            // Back pinned to the bottom (komet settings-sidebar.tsx).
            .child(
                div().px(px(Theme::SPACE_SM)).pb(px(12.0)).child(
                    div()
                        .id("settings-back")
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .rounded(px(8.0))
                        .px(px(Theme::SPACE_SM))
                        .py(px(6.0))
                        .text_size(px(13.0))
                        .text_color(theme.text_muted)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.glass_hover()).text_color(theme.text))
                        .on_click(cx.listener(|this, _, _, cx| this.close_settings(cx)))
                        .child(
                            // AltArrowLeft chevron (komet settings-sidebar.tsx),
                            // not the straight history arrow.
                            icon(icons::ALT_ARROW_LEFT)
                                .size(px(16.0))
                                .text_color(theme.text_muted),
                        )
                        .child(SharedString::from("Back")),
                ),
            )
            .into_any_element()
    }

    /// One session row (komet session-row.tsx): status rail on the left
    /// (a live 2×3 mini spinner while working, a dot otherwise), title +
    /// relative time on the first line, "folder · device" underneath aligned
    /// to the title. Click selects; double-click collapses/expands its subagent
    /// rows; right-click opens the context menu.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_chat_row(
        &self,
        id: String,
        title: SharedString,
        time_ago: SharedString,
        space_name: SharedString,
        branch: Option<SharedString>,
        harness: Option<komet_proto::HarnessId>,
        orchestrator_planner: Option<komet_proto::HarnessId>,
        status: komet_proto::ChatIndicator,
        selected: bool,
        archived: bool,
        pinned: bool,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Activity, not position: status is a small colored
        // word + glyph in the row's top-right corner — Working animates the
        // composer-strip spinner, Done wears a check; Idle rows show the
        // relative time instead. Hovering the ROW swaps the corner for the
        // ARCHIVE button (UNARCHIVE on rows in the sidebar's archived
        // accordion), settle-on-hover.
        let corner_hovered = self.chat_status_hover.as_deref() == Some(id.as_str());
        let status_color = spaces::status_dot_color(status, theme);
        let status_label: Option<&'static str> = match status {
            komet_proto::ChatIndicator::Working => None,
            komet_proto::ChatIndicator::AwaitingInput => Some("Input"),
            komet_proto::ChatIndicator::Errored => Some("Failed"),
            komet_proto::ChatIndicator::Completed => Some("Done"),
            komet_proto::ChatIndicator::Idle => None,
        };
        let corner_body: AnyElement = if corner_hovered {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .h(px(18.0))
                // The pill's padding bleeds right into the row's padding so
                // its TEXT right-aligns exactly where the status word/time
                // sits — the swap moves pixels around the label, not it.
                // 4px: what's left of the row's 8px padding then equals the
                // 4px of air above the pill (18px tall on the 14px line,
                // 6px row padding minus the 2px overflow).
                .px(px(4.0))
                .mr(px(-4.0))
                .rounded(px(5.0))
                .bg(crate::theme::wash(0.10))
                .hover(|s| s.bg(crate::theme::wash(0.18)))
                .child(
                    icon(if archived {
                        icons::ARCHIVE_UP_MINIMALISTIC
                    } else {
                        icons::ARCHIVE_MINIMALISTIC
                    })
                    .size(px(11.0))
                    .flex_none()
                    .text_color(theme.text_muted),
                )
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(if archived {
                            "Unarchive"
                        } else {
                            "Archive"
                        })),
                )
                .into_any_element()
        } else {
            if status == komet_proto::ChatIndicator::Working {
                // Working shows only the spinning dot-ring animation (no label).
                crate::loaders::dot_ring_spinner(10.0, status_color, cx.entity_id(), window, cx)
            } else {
                match status_label {
                    Some(label) => {
                        let glyph: AnyElement = if status == komet_proto::ChatIndicator::Completed {
                            icon(icons::CHECK)
                                .size(px(11.0))
                                .flex_none()
                                .text_color(status_color)
                                .into_any_element()
                        } else {
                            div()
                                .size(px(6.0))
                                .flex_none()
                                .rounded_full()
                                .bg(status_color)
                                .into_any_element()
                        };
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(glyph)
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(status_color)
                                    .child(SharedString::from(label)),
                            )
                            .into_any_element()
                    }
                    None => div()
                        .text_size(px(10.0))
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(time_ago.clone())
                        .into_any_element(),
                }
            }
        };
        // One stable wrapper across both states (identity keeps the hover
        // from flickering as the content swaps); the swap is driven by the
        // ROW's hover (user request — corner-only felt undiscoverable), but
        // archiving only clicks on the corner itself, so the row's own click
        // stays the selector.
        let corner: AnyElement = {
            let archive_id = id.clone();
            div()
                .id(SharedString::from(format!("chat-corner-{id}")))
                .flex_none()
                // Pin the corner to line 1's text height so the archive pill
                // (taller, padded) overflows vertically instead of growing the
                // row — the swap must not shift the card's content.
                // NO occlude: the ROW's hover drives the swap, and an
                // occluding corner un-hovered the row underneath it —
                // pill mounts, steals the pointer, row un-hovers, pill
                // unmounts, repeat (user-reported flicker). The pill's
                // stop_propagation click is separation enough.
                .h(px(14.0))
                .flex()
                .items_center()
                .cursor_pointer()
                .when(corner_hovered, |el| {
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.set_chat_archived(archive_id.clone(), !archived, cx);
                    }))
                })
                .child(corner_body)
                .into_any_element()
        };
        let (hover, text) = (theme.glass_hover(), theme.text);
        let subline = theme.text_muted.opacity(0.5);
        let select_id = id.clone();
        let menu_id = id.clone();
        // Hover fades over transition-colors (komet session-row.tsx) — both
        // the wash and the title brighten ride the same 150ms blend.
        let fade_key = format!("chat-row-{id}");
        let rest_bg = if selected {
            crate::theme::wash(0.085)
        } else {
            crate::theme::wash(0.0)
        };
        let hover_bg = if selected { rest_bg } else { hover };
        let rest_text = if selected { text } else { text.opacity(0.8) };
        div()
            .id(SharedString::from(format!("chat-{id}")))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .rounded(px(10.0))
            .border_1()
            .border_color(if selected {
                crate::theme::hairline(0.16)
            } else {
                gpui::transparent_black()
            })
            .px(px(Theme::SPACE_SM))
            .py(px(6.0))
            .text_color(motion::hover_blend(&fade_key, rest_text, text))
            .bg(motion::hover_blend(&fade_key, rest_bg, hover_bg))
            .when(selected && !theme.is_glass(), |el| el.shadow_xs())
            // No selection ring (user request) — the wash alone marks the
            // active row.
            // Row hover drives BOTH the wash blend and the corner's
            // status→Archive swap (one listener — gpui allows a single
            // hover listener per element).
            .on_hover({
                let fade_hover = motion::hover_listener(fade_key.clone(), cx.entity_id());
                let hover_id = id.clone();
                cx.listener(move |this, hovered: &bool, window, cx| {
                    fade_hover(hovered, window, cx);
                    if *hovered {
                        if this.chat_status_hover.as_deref() != Some(hover_id.as_str()) {
                            this.chat_status_hover = Some(hover_id.clone());
                            cx.notify();
                        }
                    } else if this.chat_status_hover.as_deref() == Some(hover_id.as_str()) {
                        this.chat_status_hover = None;
                        cx.notify();
                    }
                })
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
                if event.click_count() >= 2 {
                    this.toggle_subagents_collapsed(select_id.clone(), cx);
                } else {
                    this.open_chat(select_id.clone(), cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    this.chat_menu.open((menu_id.clone(), event.position));
                    cx.notify();
                }),
            )
            // Line 1: "project @ device", status word / time-ago right.
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::SPACE_SM))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(11.0))
                            .line_height(px(14.0))
                            .text_color(subline)
                            .child(space_name),
                    )
                    .when(pinned, |el| {
                        el.child(
                            icon(icons::PIN)
                                .size(px(11.0))
                                .flex_none()
                                .text_color(theme.text_muted.opacity(0.8)),
                        )
                    })
                    .child(div().text_color(subline).child(corner)),
            )
            // Line 2: the session title, flush left.
            .child(
                div()
                    .w_full()
                    .truncate()
                    .text_size(px(13.0))
                    .line_height(px(17.0))
                    .child(title),
            )
            // Line 3 (always): harness brand mark; worktree sessions append
            // the branch icon + name.
            .child(
                div()
                    .w_full()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(4.0))
                    .when_some(
                        orchestrator_planner
                            .map(crate::pickers::harness_brand_icon)
                            .or_else(|| harness.map(crate::pickers::harness_brand_icon)),
                        |el, (path, tint)| {
                            el.child(
                                icon(path)
                                    .size(px(11.0))
                                    .flex_none()
                                    .text_color(tint.unwrap_or(subline).opacity(0.8)),
                            )
                        },
                    )
                    .when_some(branch, |el, branch| {
                        el.child(
                            icon(icons::GIT_BRANCH)
                                .size(px(11.0))
                                .flex_none()
                                .text_color(subline),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_size(px(11.0))
                                .line_height(px(14.0))
                                .text_color(subline)
                                .child(branch),
                        )
                    }),
            )
            .into_any_element()
    }

    /// The workspace switcher: which machine the sidebar's lists below belong to,
    /// and the one click that moves the whole column onto another device. Rows
    /// carry their reachability dot; pairing a new device happens in Settings →
    /// Sync, which the menu's footer opens.
    #[allow(dead_code)]
    pub(super) fn render_workspace_switcher(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
        compact: bool,
    ) -> AnyElement {
        let (label, status, rows, active_id) = {
            let state = self.state.read(cx);
            (
                state.active_workspace_label(),
                state.active_workspace_status(),
                state.workspace_switcher(),
                state.active_workspace.clone(),
            )
        };
        let open = self.devices_menu.is_open();
        let trigger = div()
            .id("workspace-switcher")
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(10.0))
            .h(px(50.0))
            .px(px(10.0))
            .rounded(px(8.0))
            .cursor_pointer()
            .text_size(px(13.0))
            .font_weight(gpui::FontWeight::MEDIUM)
            .text_color(theme.text)
            .bg(motion::hover_blend(
                "workspace-switcher",
                gpui::transparent_black(),
                theme.glass_hover(),
            ))
            .when(open, |el| el.bg(theme.glass_hover()))
            .on_hover(motion::hover_listener("workspace-switcher", cx.entity_id()))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_devices_menu(cx)))
            .child(
                icon(if active_id == LOCAL_ENV_ID {
                    icons::MONITOR
                } else {
                    icons::CLOUD
                })
                .size(px(15.0))
                .flex_none()
                .text_color(theme.text_muted),
            )
            .child(
                div()
                    .when(compact, |el| el.flex_none())
                    .when(!compact, |el| el.flex_1())
                    .min_w_0()
                    .truncate()
                    .child(label),
            )
            .child(self.workspace_dot(status, theme));
        let strip = |inner: AnyElement| {
            let strip = div().w_full();
            let strip = if compact {
                strip.flex_1().min_w_0()
            } else {
                strip
                    .flex_none()
                    .px(px(Theme::SPACE_SM))
                    .pt(px(8.0))
                    .pb(px(2.0))
            };
            strip.child(inner).into_any_element()
        };
        if self.devices_menu.get().is_some() {
            let closing = self.devices_menu.closing_since();
            let menu = self.render_devices_menu(rows, active_id, theme, cx);
            return strip(
                trigger
                    .relative()
                    .child(popover::anchored_menu_above(
                        "workspace-switcher-menu",
                        menu,
                        closing,
                    ))
                    .into_any_element(),
            );
        }
        strip(trigger.into_any_element())
    }

    #[allow(dead_code)]
    pub(super) fn render_devices_menu(
        &mut self,
        rows: Vec<WorkspaceEntry>,
        active_id: String,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut menu = popover::popover_card(theme)
            .w(px(self.settings.sidebar_width - 2.0 * Theme::SPACE_SM))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_devices_menu(cx)))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(popover::menu_heading(theme, "Devices"));
        for row in rows {
            let active = row.id == active_id;
            let key: SharedString = format!("workspace-row-{}", row.id).into();
            let target = row.id.clone();
            let glyph = if row.id == LOCAL_ENV_ID {
                icons::MONITOR
            } else {
                icons::CLOUD
            };
            let mut subline = if row.host.is_empty() {
                format!(
                    "{} device{}",
                    row.device_count,
                    if row.device_count == 1 { "" } else { "s" }
                )
            } else {
                row.host.clone()
            };
            // Cross-workspace activity: a count, never merged rows.
            if let Some(activity) = self.state.read(cx).env_activity.get(&row.id)
                && activity.busy > 0
            {
                subline.push_str(&format!(" · {} running", activity.busy));
            }
            menu = menu.child(
                popover::menu_row(theme, active, key.clone(), cx.entity_id())
                    .id(key)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.select_workspace(&target, cx);
                    }))
                    .child(
                        icon(glyph)
                            .size(px(15.0))
                            .flex_none()
                            .text_color(theme.text_muted),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .truncate()
                                    .child(row.label.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(subline),
                            ),
                    )
                    .child(self.workspace_dot(row.status, theme)),
            );
        }
        menu = menu.child(popover::menu_separator()).child(
            popover::menu_row(theme, false, "workspace-pair-device", cx.entity_id())
                .id("workspace-pair-device")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.close_devices_menu(cx);
                    this.open_settings(SettingsSection::Sync, cx);
                }))
                .child(
                    icon(icons::PLUS)
                        .size(px(15.0))
                        .flex_none()
                        .text_color(theme.text_muted),
                )
                .child(SharedString::from("Pair a device…")),
        );
        menu.into_any_element()
    }

    /// Reachability of one workspace: emerald live, amber still dialing, faint gone.
    #[allow(dead_code)]
    pub(super) fn workspace_dot(&self, status: WorkspaceStatus, theme: &Theme) -> AnyElement {
        let color = match status {
            WorkspaceStatus::Online => theme.success,
            WorkspaceStatus::Connecting => theme.warning,
            WorkspaceStatus::Offline => theme.text_faint,
        };
        div()
            .size(px(7.0))
            .flex_none()
            .rounded_full()
            .bg(color)
            .into_any_element()
    }

    #[allow(dead_code)]
    pub(super) fn toggle_devices_menu(&mut self, cx: &mut Context<Self>) {
        if self.devices_menu.is_open() {
            self.close_devices_menu(cx);
            return;
        }
        self.devices_menu.open(());
        cx.notify();
    }

    pub(super) fn close_devices_menu(&mut self, cx: &mut Context<Self>) {
        if self.devices_menu.begin_close() {
            popover::reap_popup(cx, |shell: &mut Self| &mut shell.devices_menu);
            cx.notify();
        }
    }

    /// Show another device's workspace. The sidebar's lists, the composer's
    /// pickers and the transcript follow it; the project filter is a pick inside
    /// one workspace, so each workspace remembers its own and gets it back on
    /// return.
    pub(super) fn select_workspace(&mut self, env_id: &str, cx: &mut Context<Self>) {
        self.close_devices_menu(cx);
        if self.state.read(cx).active_workspace == env_id {
            return;
        }
        self.remember_space_filter(cx);
        // Apply the incoming workspace's own pick now if its rows are warm,
        // otherwise as soon as they land (see `space_filter_pending`).
        self.settings.space_filter = self.settings.space_filters.get(env_id).cloned();
        self.space_filter_pending = true;
        self.settings.active_workspace = Some(env_id.to_string());
        let env_id = env_id.to_string();
        let state = self.state.clone();
        state.update(cx, |state, cx| state.switch_workspace(env_id, cx));
        self.schedule_save(cx);
        cx.notify();
    }

    /// Chat-mode sidebar (spaces overhaul): window-control strip, the Spaces
    /// section (folder + device rows, add-space), separate Project and Threads
    /// lists, the notice strip, and the UserMenu (§1.6).
    pub(super) fn render_chat_sidebar(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let workspace_scope = self.state.read(cx).workspace_scope;

        // When "All projects" (filter = None) → grouped by project folder.
        // When a specific project is selected → flat list with FLIP resort.
        let list_items: Vec<AnyElement> = if self.settings.space_filter.is_none() {
            self.render_grouped_rows(theme, window, cx)
        } else {
            // Keyed rows: (stable key, estimated height, element) — the key + height
            // list drives the §1.6 resort FLIP diff below (attention-bucket
            // promotions glide; cleared rows just go).
            let keyed: Vec<(String, f32, AnyElement)> = self.render_active_rows(theme, window, cx);

            // Resort glide (§1.6 View Transitions parity): when the ORDER of a live
            // list changes (new activity resort, grouping flip), surviving rows
            // glide from their old y to the new one — layout is already at the new
            // position; the offset is a paint-only relative inset animated to 0
            // over 260ms cubic-bezier(0.22,1,0.36,1). New rows fade in; removals
            // just go (matching the original). First fill and chat switches (which
            // don't reorder) never animate.
            let order: Vec<(String, f32)> = keyed.iter().map(|(k, h, _)| (k.clone(), *h)).collect();
            if self.sidebar_prev_order != order {
                if !self.sidebar_prev_order.is_empty() {
                    let offsets =
                        resort_offsets(&self.sidebar_prev_order, &order, SIDEBAR_LIST_GAP);
                    let prev_keys: std::collections::HashSet<&str> = self
                        .sidebar_prev_order
                        .iter()
                        .map(|(k, _)| k.as_str())
                        .collect();
                    let new_keys: std::collections::HashSet<String> = order
                        .iter()
                        .filter(|(k, _)| !prev_keys.contains(k.as_str()))
                        .map(|(k, _)| k.clone())
                        .collect();
                    if !offsets.is_empty() || !new_keys.is_empty() {
                        self.resort_epoch += 1;
                        self.sidebar_resort = offsets;
                        self.sidebar_new_keys = new_keys;
                    }
                }
                self.sidebar_prev_order = order;
            }
            let epoch = self.resort_epoch;
            keyed
                .into_iter()
                .map(|(key, _, element)| {
                    if let Some(dy) = self.sidebar_resort.get(&key).copied() {
                        let id = SharedString::from(format!("resort-{epoch}-{key}"));
                        div()
                            .child(element)
                            .with_animation(id, RESORT.animation(), move |el, t| {
                                el.relative().top(px(dy * (1.0 - t)))
                            })
                            .into_any_element()
                    } else if self.sidebar_new_keys.contains(&key) {
                        let id = SharedString::from(format!("row-in-{epoch}-{key}"));
                        motion::fade_quick(id, div().child(element)).into_any_element()
                    } else {
                        element
                    }
                })
                .collect()
        };
        let threads_section = self.render_threads_section(theme, window, cx);

        // The archived accordion, below the active list.
        let archived_section = self.render_archived_section(theme, cx);

        // In Development mode (or before the engine attaches at startup, when
        // scope is still None) show Settings instead of the profile card —
        // there is no real account to display, and falling back to "Synced
        // workspace" flashes the wrong label on cold boot.
        let bottom_bar: AnyElement = match workspace_scope {
            Some(WorkspaceScope::Development) | None => {
                let open = matches!(self.route, Route::Settings(_));
                popover::menu_row(theme, open, "sidebar-settings-btn", cx.entity_id())
                    .id("sidebar-settings-btn")
                    .w_full()
                    .h(px(32.0))
                    .px(px(10.0))
                    .py(px(0.0))
                    .gap(px(8.0))
                    .justify_start()
                    .rounded(px(8.0))
                    .aria_label("Settings")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.open_settings(SettingsSection::General, cx);
                    }))
                    .child(
                        icon(icons::SETTINGS_MINIMALISTIC)
                            .size(px(15.0))
                            .flex_none()
                            .text_color(if open { theme.text } else { theme.text_muted }),
                    )
                    .child(
                        div()
                            .text_size(px(13.0))
                            .font_weight(gpui::FontWeight::MEDIUM)
                            .text_color(if open {
                                theme.text
                            } else {
                                theme.text.opacity(0.85)
                            })
                            .child(SharedString::from("Settings")),
                    )
                    .into_any_element()
            }
            Some(WorkspaceScope::Local) => {
                let line = if matches!(self.sync_flow, SyncFlow::RestartPending { .. }) {
                    "Sync ready after restart"
                } else {
                    "Local only"
                };
                self.render_user_menu(line.into(), None, "Stored on this device".into(), theme, cx)
            }
            Some(WorkspaceScope::Synced) => self.render_user_menu(
                "Synced workspace".into(),
                Some("Self-hosted sync".into()),
                "Stored in the configured workspace".into(),
                theme,
                cx,
            ),
        };
        let usage_rings = self.render_sidebar_usage_rings(theme, cx);
        let filter_row = self.render_spaces_filter(theme, cx);
        let footer = div()
            .w_full()
            .px(px(Theme::SPACE_SM))
            .pb(px(Theme::SPACE_SM))
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .child(bottom_bar)
            .into_any_element();

        div()
            .w(px(self.settings.sidebar_width))
            .h_full()
            .flex()
            .flex_col()
            // (No titlebar strip: the unified window titlebar spans the whole
            // window above this column.)
            .child(filter_row)
            // The (filtered) Sessions list scrolls inside an EdgeFade scope —
            // a true per-glyph gradient at active overflow edges. Glass-safe
            // (no painted overlay can fade content over see-through blur) and
            // equivalent on opaque themes: alpha→0 reveals the surface tone
            // underneath, same as the gradient overlays it replaced. Overflow
            // is read at PAINT time via the scroll handle — render-time gating
            // rode the previous frame's offset, so the last frame of a content
            // shrink (row archived while scrolled) left a phantom fade stuck
            // over an unscrollable list (user report).
            .child(
                crate::edge_fade::edge_faded(
                    SIDEBAR_GLASS_FADE_BAND,
                    true,
                    true,
                    div().relative().flex_1().min_h_0().child(
                        div()
                            .id("sidebar-lists")
                            .size_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.sidebar_scroll)
                            .px(px(Theme::SPACE_SM))
                            .flex()
                            .flex_col()
                            .when(!list_items.is_empty(), |el| {
                                el.pt(px(4.0)).child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.0))
                                        .pb(px(Theme::SPACE_SM))
                                        .children(list_items),
                                )
                            })
                            .child(threads_section)
                            .children(archived_section),
                    ),
                )
                .fade_overflow_y(&self.sidebar_scroll),
            )
            // Update strip (above the user menu; below the lists).
            .when_some(self.render_update_strip(theme, cx), |el, strip| {
                el.child(strip)
            })
            // Inline mutation-failure notice.
            .when_some(self.sidebar_notice.clone(), |el, notice| {
                el.child(
                    div()
                        .id("sidebar-notice")
                        .mx(px(Theme::SPACE_SM))
                        .mb(px(Theme::SPACE_SM))
                        .px(px(Theme::SPACE_SM))
                        .py(px(4.0))
                        .rounded(px(Theme::CONTROL_RADIUS))
                        .border_1()
                        .border_color(theme.danger)
                        .text_size(px(11.0))
                        .text_color(theme.danger)
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.sidebar_notice = None;
                            cx.notify();
                        }))
                        .child(notice),
                )
            })
            .child(usage_rings)
            .child(footer)
            .into_any_element()
    }
}
