//! Settings → Browser : import du profil, recherche, page d'accueil, historique
//! et effacement des données.
//!
//! La page travaille sur une copie des [`BrowserPrefs`] et émet
//! [`BrowserSettingsEvent::Changed`] à chaque retouche — le shell persiste
//! dans `ui-settings.json` (pattern `NotificationsPage`). Les actions
//! « Clear… » sont relayées au shell qui vide les fichiers de stockage.

use gpui::{Context, EventEmitter, SharedString, Subscription, Window, div, prelude::*, px};

use crate::composer::{ComposerInput, ComposerInputEvent};
use crate::icons;
use crate::settings::BrowserPrefs;
use crate::settings::widgets;
use crate::theme::{Theme, ink};

/// Événements de la page : `Changed` = une préférence a bougé (persistée par
/// le shell), `ClearHistory` / `ClearBrowsingData` = vider les fichiers
/// d'historique (+ données de navigation pour la PR Clear Storage).
#[derive(Debug)]
pub enum BrowserSettingsEvent {
    Changed(BrowserPrefs),
    ClearHistory,
    ClearBrowsingData,
    Import(String),
}

/// Moteurs proposés : Google par défaut, avec Bing comme solution de repli
/// si la vérification anti-robot de Google bloque une recherche.
const SEARCH_PRESETS: &[(&str, &str)] = &[
    ("Google", "https://www.google.com/search?q={q}"),
    ("Bing", "https://www.bing.com/search?q={q}"),
    ("Brave", "https://search.brave.com/search?q={q}"),
    ("DuckDuckGo", "https://duckduckgo.com/?q={q}"),
];

/// Nom du preset correspondant au modèle stocké ; `None` = « Custom ».
pub fn search_preset(template: &str) -> Option<&'static str> {
    SEARCH_PRESETS
        .iter()
        .find(|(_, t)| *t == template)
        .map(|(name, _)| *name)
}

pub struct BrowserPage {
    prefs: BrowserPrefs,
    sources: Vec<crate::browser::BrowserSource>,
    import_status: Option<String>,
    search_input: gpui::Entity<ComposerInput>,
    _subs: Vec<Subscription>,
}

impl EventEmitter<BrowserSettingsEvent> for BrowserPage {}

impl BrowserPage {
    pub fn new(prefs: BrowserPrefs, cx: &mut Context<Self>) -> Self {
        let sources = crate::browser::import::available_sources();
        let search_input = cx.new(|cx| ComposerInput::new("https://search.example/?q={q}", cx));
        // Le champ « Custom » n'affiche le modèle que s'il n'est pas un preset.
        let custom = search_preset(&prefs.search_url).is_none();
        search_input.update(cx, |input, cx| {
            input.set_single_line(true, cx);
            input.set_text(
                if custom {
                    prefs.search_url.clone()
                } else {
                    String::new()
                },
                cx,
            );
        });
        let mut subs = Vec::new();
        subs.push(cx.subscribe(
            &search_input,
            |this: &mut Self,
             input: gpui::Entity<ComposerInput>,
             event: &ComposerInputEvent,
             cx: &mut Context<Self>| {
                if matches!(event, ComposerInputEvent::Edited) {
                    let text = input.read(cx).text().trim().to_string();
                    // `set_search_preset` clears `search_input` with `set_text("")`,
                    // which emits `Edited` — ignore that empty echo when a preset
                    // is active so clicking Google/Bing/etc. does not revert to Custom.
                    if !text.is_empty() || search_preset(&this.prefs.search_url).is_none() {
                        this.prefs.search_url = text;
                        this.emit(cx);
                    }
                }
            },
        ));
        Self {
            prefs,
            sources,
            import_status: None,
            search_input,
            _subs: subs,
        }
    }

    pub fn set_import_status(&mut self, status: String, cx: &mut Context<Self>) {
        self.import_status = Some(status);
        self.sources = crate::browser::import::available_sources();
        cx.notify();
    }

    pub fn set_import_failure(&mut self, error: String, cx: &mut Context<Self>) {
        self.import_status = Some(format!("Échec de l'import : {error}"));
        cx.notify();
    }

    fn emit(&mut self, cx: &mut Context<Self>) {
        cx.emit(BrowserSettingsEvent::Changed(self.prefs.clone()));
        cx.notify();
    }

    fn set_search_preset(&mut self, name: &str, cx: &mut Context<Self>) {
        if name == "Custom" {
            // Modèle vide que l'utilisateur complète dans le champ.
            if search_preset(&self.prefs.search_url).is_some() {
                self.prefs.search_url = String::new();
                self.search_input
                    .update(cx, |input, cx| input.set_text("", cx));
            }
        } else if let Some((_, template)) = SEARCH_PRESETS.iter().find(|(n, _)| *n == name) {
            self.prefs.search_url = (*template).to_string();
            self.search_input
                .update(cx, |input, cx| input.set_text("", cx));
        }
        self.emit(cx);
    }

    /// Rangée de pastilles exclusives (moteur de recherche, rétention, zoom,
    /// émulation). `options` = (libellé, valeur persistée).
    fn chip_row<V: PartialEq + Clone + 'static>(
        &self,
        theme: &Theme,
        options: Vec<(SharedString, V)>,
        current: &V,
        row_id: &'static str,
        on_pick: impl Fn(&mut Self, V, &mut Context<Self>) + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let on_pick = std::rc::Rc::new(on_pick);
        let mut row = div().flex().flex_row().flex_wrap().gap(px(6.0));
        for (ix, (label, value)) in options.into_iter().enumerate() {
            let selected = *current == value;
            let on_pick = on_pick.clone();
            row = row.child(
                div()
                    .id((row_id, ix))
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded_full()
                    .border_1()
                    .border_color(if selected { theme.accent } else { theme.border })
                    .bg(if selected {
                        theme.accent.opacity(0.14)
                    } else {
                        ink(0.04)
                    })
                    .text_size(px(12.0))
                    .text_color(if selected {
                        theme.text
                    } else {
                        theme.text_muted
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(ink(0.08)))
                    .child(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        on_pick(this, value.clone(), cx);
                    })),
            );
        }
        row
    }

    /// Champ texte bordé contenant un `ComposerInput`.
    fn text_field(&self, theme: &Theme, input: gpui::Entity<ComposerInput>) -> gpui::Div {
        div()
            .h(px(30.0))
            .w_full()
            .overflow_hidden()
            .rounded(px(8.0))
            .border_1()
            .border_color(theme.border)
            .bg(ink(0.04))
            .px(px(8.0))
            .flex()
            .items_center()
            .child(input)
    }
}

impl Render for BrowserPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let prefs = self.prefs.clone();

        // --- Search & home -------------------------------------------------
        let preset_name = search_preset(&prefs.search_url).unwrap_or("Custom");
        let is_custom = preset_name == "Custom";
        let mut preset_options: Vec<(SharedString, String)> = SEARCH_PRESETS
            .iter()
            .map(|(name, _)| (SharedString::from(*name), (*name).to_string()))
            .collect();
        preset_options.push((SharedString::from("Custom"), "Custom".to_string()));

        let search_card = widgets::section_card(&theme).child(
            widgets::card_row(&theme, false)
                .child(widgets::row_tile(&theme, icons::SEARCH))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(widgets::row_title(&theme, "Search engine"))
                        .child(
                            self.chip_row(
                                &theme,
                                preset_options,
                                &preset_name.to_string(),
                                "browser-search-preset",
                                |this, value, cx| this.set_search_preset(&value, cx),
                                cx,
                            )
                            .mt(px(8.0)),
                        )
                        .when(is_custom, |el| {
                            el.child(
                                div()
                                    .mt(px(8.0))
                                    .child(self.text_field(&theme, self.search_input.clone())),
                            )
                        }),
                ),
        );

        // --- History -------------------------------------------------------
        let history_card = widgets::section_card(&theme)
            .child(
                widgets::card_row(&theme, true)
                    .child(widgets::row_tile(&theme, icons::ARCHIVE_MINIMALISTIC))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(widgets::row_title(&theme, "Browsing history"))
                            .child(widgets::meta_line(
                                &theme,
                                vec![div()
                                    .child(SharedString::from(
                                        "Record visited pages for the address bar, panel and empty state.",
                                    ))
                                    .into_any_element()],
                            )),
                    )
                    .child(
                        div()
                            .id("browser-history-toggle")
                            .cursor_pointer()
                            .child(widgets::toggle_switch(&theme, prefs.history_enabled))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.prefs.history_enabled = !this.prefs.history_enabled;
                                this.emit(cx);
                            })),
                    ),
            )
            .child(
                widgets::card_row(&theme, false)
                    .child(widgets::row_tile(&theme, icons::TRASH_BIN_MINIMALISTIC))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(widgets::row_title(&theme, "Clear history…"))
                            .child(widgets::meta_line(
                                &theme,
                                vec![div()
                                    .child(SharedString::from(
                                        "Removes history and favorites from this device.",
                                    ))
                                    .into_any_element()],
                            )),
                    )
                    .child(
                        widgets::ghost_action(&theme)
                            .id("browser-clear-history")
                            .hover(|s| widgets::ghost_hover(&theme, s))
                            .child(SharedString::from("Clear"))
                            .on_click(cx.listener(|_this, _, _, cx| {
                                cx.emit(BrowserSettingsEvent::ClearHistory);
                            })),
                    ),
            );

        // --- Zoom ----------------------------------------------------------
        // --- Captures + téléchargements -------------------------------------
        // --- Emulation -----------------------------------------------------
        // --- Clear browsing data -------------------------------------------
        let privacy_card = widgets::section_card(&theme).child(
            widgets::card_row(&theme, true)
                .child(widgets::row_tile(&theme, icons::TRASH_BIN_MINIMALISTIC))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(widgets::row_title(&theme, "Clear browsing data…"))
                        .child(widgets::meta_line(
                            &theme,
                            vec![div()
                                .child(SharedString::from(
                                    "Cookies, cache, site data and history — asks for confirmation first.",
                                ))
                                .into_any_element()],
                        )),
                )
                .child(
                    widgets::ghost_action(&theme)
                        .id("browser-clear-data")
                        .hover(|s| widgets::ghost_hover(&theme, s))
                        .child(SharedString::from("Clear…"))
                        .on_click(cx.listener(|_this, _, _, cx| {
                            cx.emit(BrowserSettingsEvent::ClearBrowsingData);
                        })),
                ),
        );

        let import_card = widgets::section_card(&theme)
            .child(
                widgets::card_row(&theme, true)
                    .child(widgets::row_tile(&theme, icons::GLOBAL))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(widgets::row_title(&theme, "Import from Chrome or Firefox"))
                            .child(widgets::meta_line(
                                &theme,
                                vec![div()
                                    .child(SharedString::from(
                                        "Adds history and readable cookies to Komet. Existing data is kept.",
                                    ))
                                    .into_any_element()],
                            )),
                    ),
            );
        let mut import_card = import_card;
        if self.sources.is_empty() {
            import_card = import_card.child(
                widgets::card_row(&theme, false).child(
                    div()
                        .flex_1()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child("No Chrome or Firefox profiles found on this device."),
                ),
            );
        } else {
            for source in self.sources.iter() {
                let id = source.id.clone();
                let label = SharedString::from(source.label.clone());
                import_card = import_card.child(
                    widgets::card_row(&theme, false)
                        .child(widgets::row_tile(&theme, icons::GLOBAL))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(13.0))
                                .text_color(theme.text)
                                .child(label),
                        )
                        .child(
                            widgets::ghost_action(&theme)
                                .id(SharedString::from(format!("browser-import-{id}")))
                                .hover(|style| widgets::ghost_hover(&theme, style))
                                .child("Import")
                                .on_click(cx.listener(move |_this, _, _, cx| {
                                    cx.emit(BrowserSettingsEvent::Import(id.clone()));
                                })),
                        ),
                );
            }
        }
        if let Some(status) = self.import_status.clone() {
            import_card = import_card.child(
                widgets::card_row(&theme, false).child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_muted)
                        .child(status),
                ),
            );
        }

        div()
            .id("browser-settings-page")
            .size_full()
            .overflow_y_scroll()
            .child(
                widgets::page_column()
                    .child(widgets::page_header(&theme, "Browser", None))
                    .child(
                        widgets::page_subtitle(
                            &theme,
                            "Search engine, history, zoom and capture settings for the \
                             built-in browser.",
                        )
                        .max_w(px(512.0))
                        .line_height(px(20.0)),
                    )
                    .child(import_card)
                    .child(search_card)
                    .child(history_card)
                    .child(privacy_card),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::EMULATION_PRESETS;

    #[test]
    fn search_preset_recognizes_known_templates() {
        assert_eq!(
            search_preset("https://duckduckgo.com/?q={q}"),
            Some("DuckDuckGo")
        );
        assert_eq!(
            search_preset("https://www.bing.com/search?q={q}"),
            Some("Bing")
        );
        assert_eq!(search_preset("https://searx.example/?q={q}"), None);
        assert_eq!(search_preset(""), None);
    }

    #[test]
    fn emulation_presets_have_unique_slugs_with_off_first() {
        assert_eq!(EMULATION_PRESETS[0].0, "off");
        let mut slugs: Vec<&str> = EMULATION_PRESETS.iter().map(|(s, _)| *s).collect();
        slugs.sort_unstable();
        slugs.dedup();
        assert_eq!(slugs.len(), EMULATION_PRESETS.len());
    }
}
