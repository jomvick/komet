# Subagents Overview + arbre sidebar Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans (ou superpowers:subagent-driven-development) pour implémenter ce plan tâche par tâche. Les étapes utilisent des cases `- [ ]`.

**Goal:** Afficher les subagents du chat sélectionné dans le menu Overview et sous le chat parent dans la sidebar avec des lignes de branche, cliquables pour ouvrir leur transcript.

**Architecture:** Aucun nouveau document ni protocole. Le menu Overview (`overview.rs`) et la sidebar (`sidebar.rs` + `spaces/rows.rs`) lisent `Transcript::subagent_rows(cx)` et ouvrent le panneau droit via `open_subagent_tab`. La surbrillance de la ligne subagent est dérivée de la surface droite active (`RightSurface::Subagent`).

**Tech Stack:** Rust edition 2024, gpui, workspace Komet (`komet-ui`).

**Spec:** `docs/superpowers/specs/2026-12-29-overview-subagents-sidebar-tree-design.md`

## Global Constraints

- Pas de changement moteur/proto ; pas de création de `Chat` enfant.
- UI en anglais comme le reste du shell (libellés « Subagents », « No subagents in this session »).
- Vérification UI : `forge check -p komet-ui` ou `cargo check -p komet-ui`.
- Tests ciblés : `forge test -p komet-ui <testname>` (ou `cargo test -p komet-ui <testname>`).
- Utiliser `forge` en priorité, sans alterner avec `cargo` sur le même travail.

## Review Focus

- **Chat non sélectionné** : aucune ligne subagent ne doit apparaître sous un autre chat, même si le transcript a encore des lignes en cache. Testé par `branch_rows` (Task 1).
- **Dernier enfant** : le trait vertical du dernier subagent s'arrête au coude, pas en bas de ligne. Testé par le flag `is_last` (Task 1).
- **Liste vide / pas de chat** : la section Overview affiche un état vide seulement quand un chat est sélectionné ; aucun panneau vide sinon.
- **Clic sur un subagent déjà ouvert** : `open_subagent_tab` réutilise l'onglet existant (comportement existant de `add_subagent_surface`), pas de doublon.
- **Sidebar filtrée / groupée** : les lignes sous le parent doivent apparaître dans les trois listes (Threads, sessions actives, projets groupés) quand le parent y figure.
- **Statut live** : un sous-agent `Done` ne doit pas être présenté comme `Running` ; le libellé suit `spawn.status` prioritaire sur `live.status` via `subagent_status_label`.

---

### Task 1: Helper pur de lignes de branche + constante de hauteur

**Files:**
- Modify: `crates/ui/src/shell/sidebar.rs`
- Test: `crates/ui/src/shell/sidebar.rs` (module `tests` existant)

**Interfaces:**
- Produces:
  - `pub(super) const SUBAGENT_ROW_HEIGHT: f32 = 46.0;`
  - `pub(super) fn branch_rows<'a, T>(selected_chat: Option<&str>, chat_id: &str, rows: &'a [T]) -> Vec<(&'a T, bool)>`

- [ ] **Step 1: Écrire le test qui échoue**

Dans `#[cfg(test)] mod tests` de `crates/ui/src/shell/sidebar.rs`, ajouter :

```rust
#[test]
fn branch_rows_only_nest_under_the_selected_chat() {
    let rows = ["agent-a", "agent-b"];
    let selected = super::branch_rows(Some("chat-1"), "chat-1", &rows);
    assert_eq!(selected.len(), 2);
    assert_eq!(selected[0], (&"agent-a", false));
    assert_eq!(selected[1], (&"agent-b", true));

    assert!(super::branch_rows(Some("chat-2"), "chat-1", &rows).is_empty());
    assert!(super::branch_rows(None, "chat-1", &rows).is_empty());
    assert!(super::branch_rows(Some("chat-1"), "chat-1", &[]).is_empty());
}
```

- [ ] **Step 2: Lancer le test pour vérifier qu'il échoue**

Run: `forge test -p komet-ui branch_rows_only_nest_under_the_selected_chat`
Expected: FAIL (constante/fonction `branch_rows` absente).

- [ ] **Step 3: Implémenter le helper dans `sidebar.rs`**

Au-dessus de `impl Shell` (après `nest_session_rows`) :

```rust
/// Estimated height of one virtual subagent row (FLIP list + branch gutter).
pub(super) const SUBAGENT_ROW_HEIGHT: f32 = 46.0;
const SUBAGENT_GUTTER_CENTER_Y: f32 = SUBAGENT_ROW_HEIGHT / 2.0;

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
```

- [ ] **Step 4: Lancer le test pour vérifier qu'il passe**

Run: `forge test -p komet-ui branch_rows_only_nest_under_the_selected_chat`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ui/src/shell/sidebar.rs
git commit -m "feat(ui): add sidebar subagent branch row helper"
```

---

### Task 2: Ligne subagent dans la sidebar + accès à la surface active

**Files:**
- Modify: `crates/ui/src/shell/sidebar.rs`

**Interfaces:**
- Consumes: `branch_rows`, `SUBAGENT_ROW_HEIGHT`, `Transcript::subagent_rows`, `open_subagent_tab`, `resolved_right_active`, `right_pane_open`, `subagent_tabs`.
- Produces:
  - `pub(super) fn active_subagent(&self, cx: &App) -> Option<(String, SharedString)>`
  - `pub(super) fn render_subagent_sidebar_row(&self, row: &crate::transcript::SubagentRowData, selected: bool, is_last: bool, theme: &Theme, cx: &mut Context<Self>) -> AnyElement`

- [ ] **Step 1: Implémenter `active_subagent`**

Dans `impl Shell` de `sidebar.rs` (par exemple près de `render_chat_row`) :

```rust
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
```

- [ ] **Step 2: Implémenter le rendu de la ligne**

Dans `impl Shell` de `sidebar.rs`, ajouter (même style de carte que `render_chat_row`, deux lignes compactes + gouttière de branche) :

```rust
pub(super) fn render_subagent_sidebar_row(
    &self,
    row: &crate::transcript::SubagentRowData,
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
    let hover_bg = if selected { rest_bg } else { hover };
    let rest_text = if selected { text } else { text.opacity(0.8) };
    let vertical_h = if is_last {
        SUBAGENT_GUTTER_CENTER_Y
    } else {
        SUBAGENT_ROW_HEIGHT
    };

    div()
        .id(SharedString::from(format!(
            "sidebar-subagent-{}",
            spawn_id
        )))
        .h(px(SUBAGENT_ROW_HEIGHT))
        .flex()
        .flex_row()
        .items_center()
        .child(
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
                        .bg(branch_color),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(5.0))
                        .top(px(SUBAGENT_GUTTER_CENTER_Y))
                        .w(px(9.0))
                        .h(px(1.0))
                        .bg(branch_color),
                ),
        )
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
                .bg(if selected { rest_bg } else { hover_bg })
                .hover(|s| s.bg(hover_bg))
                .text_color(rest_text)
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.open_subagent_tab(&click_row, cx);
                }))
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(div().flex_none().size(px(6.0)).rounded_full().bg(tint))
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
```

Note : si `hover` sur un `Div` déjà `.bg(...)` pose problème avec les règles gpui du fichier, remplacer `.bg(...).hover(...)` par le même `motion::hover_blend` que `render_chat_row` ; garder le reste identique. Vérifier la compilation.

- [ ] **Step 3: Vérifier la compilation**

Run: `forge check -p komet-ui`
Expected: PASS (les méthodes ne sont pas encore appelées, pas de warning mort nouveau hors lint éventuel).

- [ ] **Step 4: Commit**

```bash
git add crates/ui/src/shell/sidebar.rs
git commit -m "feat(ui): render sidebar subagent rows with branch gutter"
```

---

### Task 3: Insérer les lignes subagents dans les trois listes sidebar

**Files:**
- Modify: `crates/ui/src/shell/spaces/rows.rs` (`render_threads_section`, `render_active_rows`, `render_grouped_rows`)

**Interfaces:**
- Consumes: `branch_rows`, `SUBAGENT_ROW_HEIGHT`, `render_subagent_sidebar_row`, `active_subagent`, `Transcript::subagent_rows`.
- Produces: lignes virtuelles rendues après la ligne du chat parent dans Threads, sessions actives et projets groupés.

- [ ] **Step 1: `render_threads_section`**

Avant la boucle `for (status, chat) in threads.into_iter().take(visible)` :

```rust
let subagents = self.transcript.read(cx).subagent_rows(cx);
let active_subagent = self.active_subagent(cx);
```

Dans la boucle, après `rows = rows.child(self.render_chat_row(...));` :

```rust
let chat_subagents = super::branch_rows(selected.as_deref(), &chat.id, &subagents);
for (subagent, is_last) in chat_subagents {
    let is_selected = active_subagent.as_ref().is_some_and(|(chat_id, spawn_id)| {
        chat_id == &chat.id && spawn_id == &subagent.spawn.parent_tool_use_id
    });
    rows = rows.child(self.render_subagent_sidebar_row(
        subagent,
        is_selected,
        is_last,
        theme,
        cx,
    ));
}
```

Attention : `chat` est utilisé après le `render_chat_row` ; vérifier que `chat.id` et `chat.id` dans la closure de comparaison ne créent pas de conflit d'emprunt (cloner `let chat_id = chat.id.clone();` avant si besoin).

- [ ] **Step 2: `render_active_rows`**

Au début, après les `let selected = ...` / `let total = ...` :

```rust
let subagents = self.transcript.read(cx).subagent_rows(cx);
let active_subagent = self.active_subagent(cx);
```

Remplacer le `.map(|row| { ... }).collect()` par une boucle qui pousse la ligne parent puis ses lignes subagents :

```rust
let mut out: Vec<(String, f32, AnyElement)> = Vec::new();
for row in rows.into_iter().take(visible_limit) {
    let time_ago: SharedString =
        format_time_ago(row.chat.last_message_at.unwrap_or(row.chat.created_at), now).into();
    let is_selected = selected.as_deref() == Some(row.chat.id.as_str());
    let harness = row.chat.config.as_ref().map(|c| c.harness);
    let element = self.render_chat_row(
        row.chat.id.clone(),
        transcript::single_line(&if row.chat.parent_chat_id.is_some() {
            format!(
                "↳ {}",
                row.chat
                    .title
                    .clone()
                    .unwrap_or_else(|| "New session".into())
            )
        } else {
            row.chat
                .title
                .clone()
                .unwrap_or_else(|| "New session".into())
        })
        .into(),
        time_ago,
        row.folder.into(),
        row.branch.map(SharedString::from),
        harness,
        row.status,
        is_selected,
        false,
        row.chat.pinned,
        theme,
        window,
        cx,
    );
    out.push((format!("c:{}", row.chat.id), super::CHAT_ROW_HEIGHT, element));
    for (subagent, is_last) in super::branch_rows(selected.as_deref(), &row.chat.id, &subagents) {
        let is_selected = active_subagent.as_ref().is_some_and(|(chat_id, spawn_id)| {
            chat_id == &row.chat.id && spawn_id == &subagent.spawn.parent_tool_use_id
        });
        let id = format!(
            "sa:{}:{}",
            row.chat.id, subagent.spawn.parent_tool_use_id
        );
        out.push((
            id,
            super::SUBAGENT_ROW_HEIGHT,
            self.render_subagent_sidebar_row(subagent, is_selected, is_last, theme, cx),
        ));
    }
}
```

- [ ] **Step 3: `render_grouped_rows`**

Après `let selected = self.state.read(cx).selected_chat.clone();` :

```rust
let subagents = self.transcript.read(cx).subagent_rows(cx);
let active_subagent = self.active_subagent(cx);
```

Dans le cas `!self.settings.project_tree_expanded`, après le `elements.push(...)` de la session sélectionnée, ajouter ses lignes subagents :

```rust
let selected_id = selected.as_deref().unwrap_or_default();
for (subagent, is_last) in super::branch_rows(selected.as_deref(), selected_id, &subagents) {
    let is_selected = active_subagent.as_ref().is_some_and(|(chat_id, spawn_id)| {
        chat_id == selected_id && spawn_id == &subagent.spawn.parent_tool_use_id
    });
    elements.push(self.render_subagent_sidebar_row(
        subagent,
        is_selected,
        is_last,
        theme,
        cx,
    ));
}
```

Dans la boucle `for (status, chat, folder, branch) in group.sessions.into_iter().take(visible)`, capturer `let chat_id = chat.id.clone();` avant `render_grouped_session_row`, puis après :

```rust
for (subagent, is_last) in super::branch_rows(selected.as_deref(), &chat_id, &subagents) {
    let is_selected = active_subagent.as_ref().is_some_and(|(active_chat, spawn_id)| {
        active_chat == &chat_id && spawn_id == &subagent.spawn.parent_tool_use_id
    });
    rows_div = rows_div.child(self.render_subagent_sidebar_row(
        subagent,
        is_selected,
        is_last,
        theme,
        cx,
    ));
}
```

- [ ] **Step 4: Vérifier la compilation**

Run: `forge check -p komet-ui`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/ui/src/shell/spaces/rows.rs
git commit -m "feat(ui): nest subagent rows under selected session in sidebar"
```

---

### Task 4: Section Subagents dans le menu Overview

**Files:**
- Modify: `crates/ui/src/shell/overview.rs` (`render_overview_menu`, nouveau `render_overview_subagents`)

**Interfaces:**
- Consumes: `Transcript::subagent_rows`, `open_subagent_tab`, `close_github_menu`, `popover::menu_row`, `popover::menu_heading`, `empty_note`, `subagent_status_label`.
- Produces: section Overview cliquable.

- [ ] **Step 1: Ajouter la section dans `render_overview_menu`**

Après le bloc `if let Some(error) = &self.github.open_project_error { ... }` et avant `if let Some(key) = target.clone() {` :

```rust
if self.state.read(cx).selected_chat.is_some() {
    let rows = self.transcript.read(cx).subagent_rows(cx);
    body = body
        .child(divider())
        .child(self.render_overview_subagents(&rows, theme, cx));
}
```

- [ ] **Step 2: Implémenter `render_overview_subagents`**

Dans `impl Shell` de `overview.rs`, ajouter :

```rust
fn render_overview_subagents(
    &mut self,
    rows: &[crate::transcript::SubagentRowData],
    theme: &Theme,
    cx: &mut Context<Self>,
) -> AnyElement {
    use komet_doc::SubagentStatus;

    let mut section = div()
        .id("overview-subagents")
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(popover::menu_heading(
            theme,
            &format!("Subagents · {}", rows.len()),
        ));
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
```

- [ ] **Step 3: Vérifier la compilation**

Run: `forge check -p komet-ui`
Expected: PASS.

- [ ] **Step 4: Commit**

```bash
git add crates/ui/src/shell/overview.rs
git commit -m "feat(ui): list selected session subagents in Overview menu"
```

---

### Task 5: Vérification finale et tests ciblés

**Files:** aucun nouveau fichier.

- [ ] **Step 1: Lancer les tests UI ciblés existants + nouveau**

Run: `forge test -p komet-ui branch_rows_only_nest_under_the_selected_chat`
Expected: PASS.

Run: `forge test -p komet-ui subagent_row_data`
Expected: PASS (tests existants `subagent_row_data_reads_spawn_chips_and_prefers_live`, `subagent_row_data_caps_at_five_with_running_first`).

- [ ] **Step 2: Vérification workspace minimale demandée par le projet**

Run: `forge check -p komet-ui`
Expected: PASS.

- [ ] **Step 3: Commit éventuel des corrections de revue**

Si des ajustements sont nécessaires après tests/revue, commit conventionnel avec scope `ui`.
