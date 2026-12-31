//! Settings → Vault: the encrypted credential store behind the built-in
//! browser's autofill and the agent `vault_*` tools.
//!
//! Everything on this page is device-local: the engine keeps an AES-256-GCM
//! file under `{data_dir}/vault/` whose master key lives in the OS keyring.
//! Replies carry login metadata only — a password leaves the store through
//! `VaultRevealLogin`, the explicit per-row reveal below.
//!
//! The wire types mirror `crates/engine/src/vault.rs` — the UI never links
//! the engine crate, it speaks RPC only.

use std::collections::HashMap;

use gpui::{Context, Entity, Render, SharedString, Task, Window, div, prelude::*, px};
use serde::Deserialize;

use komet_rpc::methods;

use crate::composer::ComposerInput;
use crate::icons;
use crate::settings::widgets;
use crate::state::AppState;
use crate::theme::{Theme, ink};

/// Autofill scope, wire values `"site" | "exact" | "never"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum VaultAutofill {
    /// Sub-domains included (`app.example.com` fills `example.com`).
    #[default]
    Site,
    /// Exact host only.
    Exact,
    /// Stored but never offered for autofill.
    Never,
}

impl VaultAutofill {
    const ALL: [VaultAutofill; 3] = [
        VaultAutofill::Site,
        VaultAutofill::Exact,
        VaultAutofill::Never,
    ];

    fn label(self) -> &'static str {
        match self {
            VaultAutofill::Site => "This site + subdomains",
            VaultAutofill::Exact => "This site only",
            VaultAutofill::Never => "Never autofill",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            VaultAutofill::Site => "site",
            VaultAutofill::Exact => "exact",
            VaultAutofill::Never => "never",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
enum VaultStatus {
    Ready,
    Unavailable,
    Unreadable,
}

/// Login metadata — never carries the password.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VaultLoginMeta {
    id: String,
    website: String,
    username: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    autofill: VaultAutofill,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VaultLoginSecret {
    #[allow(dead_code)]
    username: String,
    password: String,
}

pub struct VaultPage {
    state: Entity<AppState>,
    status: Option<VaultStatus>,
    logins: Vec<VaultLoginMeta>,
    loading: bool,
    error: Option<SharedString>,
    task: Option<Task<()>>,
    /// id → revealed password, cleared on every reload.
    revealed: HashMap<String, String>,
    // Add/edit form
    form_open: bool,
    editing: Option<String>,
    website_input: Entity<ComposerInput>,
    username_input: Entity<ComposerInput>,
    password_input: Entity<ComposerInput>,
    notes_input: Entity<ComposerInput>,
    autofill: VaultAutofill,
    /// Two-step delete: first click arms, second confirms.
    confirm_delete: Option<String>,
}

impl VaultPage {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let input = |placeholder: &'static str, cx: &mut Context<Self>| {
            cx.new(|cx| {
                let mut input = ComposerInput::new(placeholder, cx);
                input.set_single_line(true, cx);
                input
            })
        };
        let mut page = Self {
            state,
            status: None,
            logins: Vec::new(),
            loading: false,
            error: None,
            task: None,
            revealed: HashMap::new(),
            form_open: false,
            editing: None,
            website_input: input("example.com", cx),
            username_input: input("you@example.com", cx),
            password_input: input("Password", cx),
            notes_input: input("Notes (optional)", cx),
            autofill: VaultAutofill::Site,
            confirm_delete: None,
        };
        page.load(cx);
        page
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            self.error = Some(SharedString::from("The local engine is unavailable."));
            return;
        };
        self.loading = true;
        self.error = None;
        self.task = Some(cx.spawn(async move |this, cx| {
            let status_call = engine
                .client()
                .call(methods::VAULT_STATUS, serde_json::json!({}));
            let list_call = engine
                .client()
                .call(methods::VAULT_LIST_LOGINS, serde_json::json!({}));
            let (status, list) = futures::join!(status_call, list_call);
            this.update(cx, |page, cx| {
                page.loading = false;
                page.task = None;
                page.revealed.clear();
                page.confirm_delete = None;
                match status {
                    Ok(value) => {
                        page.status = value
                            .get("status")
                            .and_then(|status| serde_json::from_value(status.clone()).ok());
                    }
                    Err(err) => page.error = Some(SharedString::from(err.to_string())),
                }
                match list {
                    Ok(value) => {
                        page.logins = value
                            .get("logins")
                            .and_then(|logins| serde_json::from_value(logins.clone()).ok())
                            .unwrap_or_default();
                    }
                    Err(err) => {
                        if page.error.is_none() {
                            page.error = Some(SharedString::from(err.to_string()));
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Fire a vault mutation; on success the form resets and the list reloads.
    fn call(&mut self, method: &'static str, params: serde_json::Value, cx: &mut Context<Self>) {
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine.client().call(method, params).await;
            this.update(cx, |page, cx| match result {
                Ok(_) => {
                    page.error = None;
                    page.form_open = false;
                    page.editing = None;
                    page.autofill = VaultAutofill::Site;
                    for input in [
                        &page.website_input,
                        &page.username_input,
                        &page.password_input,
                        &page.notes_input,
                    ] {
                        input.update(cx, |input, cx| input.set_text("", cx));
                    }
                    page.load(cx);
                }
                Err(err) => {
                    page.error = Some(SharedString::from(err.to_string()));
                    cx.notify();
                }
            })
            .ok();
        }));
        cx.notify();
    }

    fn toggle_form(&mut self, cx: &mut Context<Self>) {
        self.form_open = !self.form_open;
        self.editing = None;
        self.autofill = VaultAutofill::Site;
        if !self.form_open {
            for input in [
                &self.website_input,
                &self.username_input,
                &self.password_input,
                &self.notes_input,
            ] {
                input.update(cx, |input, cx| input.set_text("", cx));
            }
        }
        cx.notify();
    }

    fn edit(&mut self, login: &VaultLoginMeta, cx: &mut Context<Self>) {
        self.editing = Some(login.id.clone());
        self.form_open = true;
        self.autofill = login.autofill;
        self.website_input
            .update(cx, |input, cx| input.set_text(login.website.clone(), cx));
        self.username_input
            .update(cx, |input, cx| input.set_text(login.username.clone(), cx));
        self.password_input
            .update(cx, |input, cx| input.set_text("", cx));
        self.notes_input
            .update(cx, |input, cx| input.set_text(login.notes.clone(), cx));
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        let website = self.website_input.read(cx).text().trim().to_owned();
        let username = self.username_input.read(cx).text().trim().to_owned();
        let password = self.password_input.read(cx).text().to_owned();
        let notes = self.notes_input.read(cx).text().trim().to_owned();
        if website.is_empty() || username.is_empty() {
            self.error = Some(SharedString::from("Website and username are required."));
            cx.notify();
            return;
        }
        if self.editing.is_none() && password.is_empty() {
            self.error = Some(SharedString::from("Password is required for a new login."));
            cx.notify();
            return;
        }
        let mut params = serde_json::json!({
            "website": website,
            "username": username,
            "notes": notes,
            "autofill": self.autofill.as_str(),
        });
        if let Some(id) = &self.editing {
            params["id"] = serde_json::Value::String(id.clone());
        }
        // Empty password on edit keeps the stored one (engine contract).
        if !password.is_empty() {
            params["password"] = serde_json::Value::String(password);
        }
        self.call(methods::VAULT_SAVE_LOGIN, params, cx);
    }

    fn remove(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.confirm_delete.as_deref() != Some(id) {
            self.confirm_delete = Some(id.to_owned());
            cx.notify();
            return;
        }
        self.call(
            methods::VAULT_DELETE_LOGIN,
            serde_json::json!({ "id": id }),
            cx,
        );
    }

    fn toggle_reveal(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.revealed.contains_key(id) {
            self.revealed.remove(id);
            cx.notify();
            return;
        }
        let Some(engine) = self.state.read(cx).engine().cloned() else {
            return;
        };
        let id = id.to_owned();
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = engine
                .client()
                .call(methods::VAULT_REVEAL_LOGIN, serde_json::json!({ "id": id }))
                .await;
            this.update(cx, |page, cx| {
                match result {
                    Ok(value) => {
                        if let Ok(secret) = serde_json::from_value::<VaultLoginSecret>(value) {
                            page.revealed.insert(id, secret.password);
                        } else {
                            page.error = Some(SharedString::from("Invalid vault reveal response."));
                        }
                    }
                    Err(err) => page.error = Some(SharedString::from(err.to_string())),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn field(&self, theme: &Theme, label: &str, input: Entity<ComposerInput>) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(widgets::field_label(theme, label))
            .child(
                div()
                    .w_full()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .border_1()
                    .border_color(theme.border)
                    .bg(ink(0.03))
                    .text_size(px(13.0))
                    .text_color(theme.text)
                    .child(input),
            )
    }

    fn ghost(&self, theme: &Theme, label: &'static str, icon_path: &'static str) -> gpui::Div {
        // `ghost_hover` has to be inlined: the hover closure is 'static and
        // cannot borrow `theme` — capture the one color it needs.
        let hover_text = theme.text;
        widgets::ghost_action(theme)
            .hover(move |s| s.bg(ink(0.06)).text_color(hover_text))
            .child(
                icons::icon(icon_path)
                    .size(px(13.0))
                    .text_color(theme.text_muted),
            )
            .child(SharedString::from(label))
    }

    fn login_row(
        &self,
        theme: &Theme,
        login: &VaultLoginMeta,
        first: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let id = login.id.clone();
        let revealed = self.revealed.get(&login.id).cloned();
        let confirming = self.confirm_delete.as_deref() == Some(login.id.as_str());
        let mut fragments = vec![
            div()
                .child(SharedString::from(login.username.clone()))
                .into_any_element(),
        ];
        if !login.notes.is_empty() {
            fragments.push(
                div()
                    .child(SharedString::from(format!("· {}", login.notes)))
                    .into_any_element(),
            );
        }
        widgets::card_row(theme, first)
            .child(widgets::row_tile(theme, icons::KEY_MINIMALISTIC))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(widgets::row_title(theme, login.website.clone()))
                    .child(widgets::meta_line(theme, fragments))
                    .when_some(revealed.clone(), |el, password| {
                        el.child(
                            div()
                                .mt(px(4.0))
                                .text_size(px(12.0))
                                .text_color(theme.text)
                                .child(SharedString::from(password)),
                        )
                    }),
            )
            .child(widgets::badge(theme, login.autofill.label()))
            .child(
                self.ghost(
                    theme,
                    if revealed.is_some() { "Hide" } else { "Reveal" },
                    if revealed.is_some() {
                        icons::EYE_CLOSED
                    } else {
                        icons::EYE
                    },
                )
                .id(SharedString::from(format!("vault-reveal-{id}")))
                .on_click(cx.listener({
                    let id = id.clone();
                    move |this, _, _, cx| this.toggle_reveal(&id, cx)
                })),
            )
            .child(
                self.ghost(theme, "Edit", icons::DOCUMENT)
                    .id(SharedString::from(format!("vault-edit-{id}")))
                    .on_click(cx.listener({
                        let login = login.clone();
                        move |this, _, _, cx| this.edit(&login, cx)
                    })),
            )
            .child(
                self.ghost(
                    theme,
                    if confirming { "Confirm?" } else { "Delete" },
                    icons::TRASH_BIN_MINIMALISTIC,
                )
                .text_color(if confirming {
                    theme.danger
                } else {
                    theme.text_muted
                })
                .id(SharedString::from(format!("vault-delete-{id}")))
                .on_click(cx.listener({
                    let id = id.clone();
                    move |this, _, _, cx| this.remove(&id, cx)
                })),
            )
            .into_any_element()
    }
}

impl Render for VaultPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let mut column = widgets::page_column()
            .child(widgets::page_header(&theme, "Vault", Some(self.logins.len())))
            .child(widgets::page_subtitle(
                &theme,
                "Encrypted logins for the built-in browser and agent sign-ins. Stored on this device only — the master key lives in your OS credential store.",
            ));

        match self.status {
            Some(VaultStatus::Unavailable) => {
                column = column.child(widgets::warning_strip(
                    &theme,
                    "The OS credential store did not answer — the vault is unavailable on this device.",
                ));
            }
            Some(VaultStatus::Unreadable) => {
                column = column.child(widgets::error_strip(
                    &theme,
                    "The vault file cannot be decrypted on this device (the key may have changed). Your logins are preserved but inaccessible.",
                ));
            }
            _ => {}
        }
        if let Some(error) = &self.error {
            column = column.child(widgets::error_strip(&theme, error.clone()));
        }

        // Add / edit form
        column = column.child(
            div()
                .mt(px(16.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(widgets::field_label(
                    &theme,
                    if self.editing.is_some() {
                        "Edit login"
                    } else {
                        "Logins"
                    },
                ))
                .child(
                    self.ghost(
                        &theme,
                        if self.form_open { "Close" } else { "Add login" },
                        if self.form_open {
                            icons::CLOSE
                        } else {
                            icons::PLUS
                        },
                    )
                    .id("vault-form-toggle")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_form(cx))),
                ),
        );

        if self.form_open {
            column = column.child(
                widgets::section_card(&theme).child(
                    div()
                        .p(px(16.0))
                        .flex()
                        .flex_col()
                        .gap(px(12.0))
                        .child(self.field(&theme, "Website", self.website_input.clone()))
                        .child(self.field(&theme, "Username", self.username_input.clone()))
                        .child(self.field(&theme, "Password", self.password_input.clone()))
                        .child(self.field(&theme, "Notes", self.notes_input.clone()))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(widgets::field_label(&theme, "Autofill"))
                                .child(div().flex().flex_row().gap(px(8.0)).children(
                                    VaultAutofill::ALL.iter().map(|scope| {
                                        let active = self.autofill == *scope;
                                        widgets::nav_chip(&theme, scope.label(), active)
                                            .id(SharedString::from(format!(
                                                "vault-autofill-{}",
                                                scope.as_str()
                                            )))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.autofill = *scope;
                                                cx.notify();
                                            }))
                                    }),
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .justify_end()
                                .gap(px(8.0))
                                .child(
                                    self.ghost(&theme, "Cancel", icons::CLOSE)
                                        .id("vault-form-cancel")
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toggle_form(cx);
                                            this.editing = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    self.ghost(&theme, "Save", icons::CHECK)
                                        .id("vault-form-save")
                                        .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                                ),
                        ),
                ),
            );
        }

        // Login list
        let mut card = widgets::section_card(&theme);
        if self.loading && self.logins.is_empty() {
            card = card.child(
                div()
                    .px(px(20.0))
                    .py(px(14.0))
                    .text_size(px(12.5))
                    .text_color(theme.text_muted)
                    .child("Loading…"),
            );
        } else if self.logins.is_empty() {
            card = card.child(
                div()
                    .px(px(20.0))
                    .py(px(14.0))
                    .text_size(px(12.5))
                    .text_color(theme.text_muted)
                    .child("No logins yet — add one above or let an agent save one with vault_save_login."),
            );
        } else {
            for (ix, login) in self.logins.iter().enumerate() {
                card = card.child(self.login_row(&theme, login, ix == 0, cx));
            }
        }
        column.child(card)
    }
}
