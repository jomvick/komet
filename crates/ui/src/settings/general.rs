//! Settings → General: device, security, files and accessibility controls on one
//! scrolling page. Embedded pages keep their own state under a shared header
//! and chip row.

use gpui::{
    AnyElement, Context, Entity, EventEmitter, ScrollHandle, SharedString, Window, div, prelude::*,
    px,
};

use super::devices::DevicesPage;
use super::files::FilesSettingsPage;
use super::security::SecurityPage;
use super::widgets;
use crate::icons;
use crate::shell::GeneralAnchor;
use crate::theme::Theme;

pub enum GeneralSettingsEvent {
    ReduceMotionChanged(bool),
    LanguageChanged(crate::settings::Language),
}

pub struct GeneralPage {
    devices: Entity<DevicesPage>,
    security: Entity<SecurityPage>,
    files: Entity<FilesSettingsPage>,
    reduce_motion: bool,
    language: crate::settings::Language,
    scroll: ScrollHandle,
    /// Anchor requested by a chip click or `Shell::open_general`, applied on
    /// the next frame once the scroll handle knows the children bounds.
    pending_anchor: Option<GeneralAnchor>,
    /// Chip rendered active — the last anchor the user jumped to.
    active_anchor: Option<GeneralAnchor>,
}

impl EventEmitter<GeneralSettingsEvent> for GeneralPage {}

impl GeneralPage {
    pub fn new(
        devices: Entity<DevicesPage>,
        security: Entity<SecurityPage>,
        files: Entity<FilesSettingsPage>,
        reduce_motion: bool,
        language: crate::settings::Language,
        _cx: &mut Context<Self>,
    ) -> Self {
        Self {
            devices,
            security,
            files,
            reduce_motion,
            language,
            scroll: ScrollHandle::new(),
            pending_anchor: None,
            active_anchor: None,
        }
    }

    /// Scroll so `anchor`'s section is visible and mark its chip active.
    pub fn scroll_to(&mut self, anchor: GeneralAnchor, cx: &mut Context<Self>) {
        self.pending_anchor = Some(anchor);
        self.active_anchor = Some(anchor);
        cx.notify();
    }

    fn section(
        &self,
        theme: &Theme,
        anchor: GeneralAnchor,
        subtitle: &'static str,
        page: AnyElement,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            // Same box as `widgets::page_column` minus its vertical padding:
            // aligns the section title with the cards the embedded page
            // renders inside its own column.
            .child(
                widgets::page_column()
                    .pt(px(0.0))
                    .pb(px(0.0))
                    .child(widgets::section_header(theme, anchor.label(), subtitle)),
            )
            .child(page)
    }
}

impl gpui::Render for GeneralPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        let theme = Theme::of(cx).clone();
        let reduce_motion = self.reduce_motion;
        let language = self.language;
        if let Some(anchor) = self.pending_anchor.take() {
            // Child 0 is the header block; sections follow in GeneralAnchor::ALL
            // order — see `GeneralAnchor::scroll_index`.
            self.scroll.scroll_to_top_of_item(anchor.scroll_index());
        }

        let chips = GeneralAnchor::ALL.iter().map(|anchor| {
            let anchor = *anchor;
            let label = match (language, anchor) {
                (crate::settings::Language::French, GeneralAnchor::Devices) => "Appareils",
                (crate::settings::Language::French, GeneralAnchor::Security) => "Sécurité",
                (crate::settings::Language::French, GeneralAnchor::Files) => "Fichiers",
                (crate::settings::Language::French, GeneralAnchor::Accessibility) => {
                    "Accessibilité"
                }
                _ => anchor.label(),
            };
            widgets::nav_chip(&theme, label, self.active_anchor == Some(anchor))
                .id(gpui::SharedString::from(format!("general-chip-{}", label)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.scroll_to(anchor, cx);
                }))
        });
        let language_chips = [
            crate::settings::Language::English,
            crate::settings::Language::French,
        ]
        .into_iter()
        .map(|choice| {
            widgets::nav_chip(&theme, choice.label(), language == choice)
                .id(format!("language-{}", choice.label()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.language = choice;
                    cx.emit(GeneralSettingsEvent::LanguageChanged(choice));
                    cx.notify();
                }))
        });

        div().id("general-page").size_full().child(
            div()
                .id("general-scroll")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.scroll)
                // Child 0 of the scroll container: header + chips. The
                // Four section wrappers below are children 1-4.
                .child(
                    widgets::page_column()
                        .pb(px(24.0))
                        .child(widgets::page_header(
                            &theme,
                            language.text("General", "Général"),
                            None,
                        ))
                        .child(widgets::page_subtitle(
                            &theme,
                            language.text(
                                "Devices, security, files and accessibility on this device.",
                                "Appareils, sécurité, fichiers et accessibilité de cet appareil.",
                            ),
                        ))
                        .child(
                            div()
                                .mt(px(12.0))
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(widgets::row_title(
                                    &theme,
                                    language.text("Language", "Langue"),
                                ))
                                .children(language_chips),
                        )
                        .child(
                            div()
                                .mt(px(16.0))
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .gap(px(8.0))
                                .children(chips),
                        ),
                )
                .child(self.section(
                    &theme,
                    GeneralAnchor::Devices,
                    language.text(
                        "This device, paired computers and app updates.",
                        "Cet appareil, les ordinateurs associés et les mises à jour.",
                    ),
                    self.devices.clone().into_any_element(),
                ))
                .child(self.section(
                    &theme,
                    GeneralAnchor::Security,
                    language.text(
                        "Default agent access for new chats.",
                        "Accès par défaut des agents pour les nouvelles discussions.",
                    ),
                    self.security.clone().into_any_element(),
                ))
                .child(self.section(
                    &theme,
                    GeneralAnchor::Files,
                    language.text(
                        "Autosave, editor text and file browsing.",
                        "Enregistrement automatique, éditeur et navigation des fichiers.",
                    ),
                    self.files.clone().into_any_element(),
                ))
                .child(
                    self.section(
                        &theme,
                        GeneralAnchor::Accessibility,
                        language.text(
                            "Animation preferences for this device.",
                            "Préférences d’animation de cet appareil.",
                        ),
                        widgets::section_card(&theme)
                            .child(
                                widgets::card_row(&theme, true)
                                    .child(widgets::row_tile(&theme, icons::SETTINGS_MINIMALISTIC))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .flex()
                                            .flex_col()
                                            .child(widgets::row_title(
                                                &theme,
                                                language.text("Reduce motion", "Réduire les animations"),
                                            ))
                                            .child(widgets::meta_line(
                                                &theme,
                                                vec![div()
                                                .child(SharedString::from(
                                                    language.text(
                                                        "Reduce interface animations. The operating system's accessibility setting is always respected.",
                                                        "Réduit les animations de l’interface. Le réglage d’accessibilité du système reste respecté.",
                                                    ),
                                                ))
                                                .into_any_element()],
                                            )),
                                    )
                                    .child(
                                        widgets::toggle_switch(&theme, reduce_motion)
                                            .id("general-reduce-motion")
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.reduce_motion = !this.reduce_motion;
                                                cx.emit(GeneralSettingsEvent::ReduceMotionChanged(
                                                    this.reduce_motion,
                                                ));
                                                cx.notify();
                                            })),
                                    ),
                            )
                            .into_any_element(),
                    ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anchors_cover_all_sections_in_order() {
        assert_eq!(
            GeneralAnchor::ALL,
            [
                GeneralAnchor::Devices,
                GeneralAnchor::Security,
                GeneralAnchor::Files,
                GeneralAnchor::Accessibility,
            ]
        );
    }

    #[test]
    fn scroll_index_skips_the_header_child() {
        assert_eq!(GeneralAnchor::Devices.scroll_index(), 1);
        assert_eq!(GeneralAnchor::Security.scroll_index(), 2);
        assert_eq!(GeneralAnchor::Files.scroll_index(), 3);
        assert_eq!(GeneralAnchor::Accessibility.scroll_index(), 4);
    }
}
