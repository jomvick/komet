use std::path::PathBuf;

use gpui::{Context, EventEmitter, SharedString, Window, div, prelude::*, px};

use crate::icons;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::voice::{VoiceInstallProgress, VoiceModel};

#[derive(Debug, Clone)]
pub enum VoiceSettingsEvent {
    ModelChanged(VoiceModel),
    Install(VoiceModel),
    CancelInstall,
    Remove(VoiceModel),
}

pub struct VoiceSettingsPage {
    data_dir: PathBuf,
    selected: VoiceModel,
    installing: Option<VoiceModel>,
    cancelling: bool,
    removing: Option<VoiceModel>,
    progress: Option<VoiceInstallProgress>,
    error: Option<String>,
}

impl EventEmitter<VoiceSettingsEvent> for VoiceSettingsPage {}

impl VoiceSettingsPage {
    pub fn new(data_dir: PathBuf, selected: VoiceModel, _cx: &mut Context<Self>) -> Self {
        Self {
            data_dir,
            selected,
            installing: None,
            cancelling: false,
            removing: None,
            progress: None,
            error: None,
        }
    }

    pub fn update_progress(&mut self, progress: VoiceInstallProgress, cx: &mut Context<Self>) {
        self.progress = Some(progress);
        cx.notify();
    }

    pub fn finish_install(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        self.installing = None;
        self.cancelling = false;
        self.progress = None;
        self.error = error;
        cx.notify();
    }

    pub fn finish_remove(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        self.removing = None;
        self.error = error;
        cx.notify();
    }

    fn select(&mut self, model: VoiceModel, cx: &mut Context<Self>) {
        if self.selected != model {
            self.selected = model;
            cx.emit(VoiceSettingsEvent::ModelChanged(model));
            cx.notify();
        }
    }

    fn start_install(&mut self, model: VoiceModel, cx: &mut Context<Self>) {
        if self.installing.is_some()
            || self.removing.is_some()
            || model.is_installed(&self.data_dir)
        {
            return;
        }
        self.installing = Some(model);
        self.cancelling = false;
        self.progress = Some(VoiceInstallProgress::Downloading {
            downloaded_bytes: 0,
            total_bytes: None,
        });
        self.error = None;
        cx.emit(VoiceSettingsEvent::Install(model));
        cx.notify();
    }

    fn cancel_install(&mut self, cx: &mut Context<Self>) {
        if self.installing.is_some() && !self.cancelling {
            self.cancelling = true;
            cx.emit(VoiceSettingsEvent::CancelInstall);
            cx.notify();
        }
    }

    fn request_remove(&mut self, model: VoiceModel, cx: &mut Context<Self>) {
        if self.installing.is_some()
            || self.removing.is_some()
            || !model.is_installed(&self.data_dir)
        {
            return;
        }
        self.removing = Some(model);
        self.error = None;
        cx.emit(VoiceSettingsEvent::Remove(model));
        cx.notify();
    }

    fn format_bytes(bytes: u64) -> String {
        if bytes >= 1_000_000_000 {
            format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
        } else {
            format!("{:.0} MB", bytes as f64 / 1_000_000.0)
        }
    }
}

impl Render for VoiceSettingsPage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(cx).clone();
        let selected = self.selected;
        let installing = self.installing;
        let cancelling = self.cancelling;
        let removing = self.removing;
        let busy = installing.is_some() || removing.is_some();
        let progress = self.progress;
        let error = self.error.clone();

        let profiles =
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .children(VoiceModel::ALL.into_iter().map(|model| {
                    let active = selected == model;
                    let installed = model.is_installed(&self.data_dir);
                    let downloading = installing == Some(model);
                    let is_removing = removing == Some(model);
                    let progress_text = if downloading {
                        match progress {
                            Some(VoiceInstallProgress::Downloading {
                                downloaded_bytes,
                                total_bytes: Some(total),
                            }) if total > 0 => format!(
                                "Downloading {:.0}% · {} / {}",
                                downloaded_bytes as f64 * 100.0 / total as f64,
                                Self::format_bytes(downloaded_bytes),
                                Self::format_bytes(total)
                            ),
                            Some(VoiceInstallProgress::Downloading {
                                downloaded_bytes, ..
                            }) => format!("Downloading · {}", Self::format_bytes(downloaded_bytes)),
                            Some(VoiceInstallProgress::Verifying) => {
                                "Verifying download…".to_owned()
                            }
                            Some(VoiceInstallProgress::Extracting) => {
                                "Extracting model…".to_owned()
                            }
                            Some(VoiceInstallProgress::Installing) => {
                                "Installing model…".to_owned()
                            }
                            None => "Preparing download…".to_owned(),
                        }
                    } else if installed {
                        "Installed on this device".to_owned()
                    } else {
                        match model {
                            VoiceModel::ParakeetInt8 => "Recommended · about 465 MB".to_owned(),
                            VoiceModel::ParakeetFp32 => "Optional · about 2.55 GB".to_owned(),
                        }
                    };
                    let select_model = cx.listener(move |this, _, _, cx| this.select(model, cx));
                    let install_model = cx.listener(move |this, _, _, cx| {
                        this.start_install(model, cx);
                    });
                    let cancel_install = cx.listener(|this, _, _, cx| this.cancel_install(cx));
                    let remove_model = cx.listener(move |this, _, _, cx| {
                        this.request_remove(model, cx);
                    });
                    widgets::section_card(&theme).child(
                        widgets::card_row(&theme, false)
                            .child(widgets::row_tile(
                                &theme,
                                if installed {
                                    icons::CHECK
                                } else {
                                    icons::MICROPHONE
                                },
                            ))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .child(widgets::row_title(&theme, model.label()))
                                    .child(widgets::meta_line(
                                        &theme,
                                        vec![
                                            div()
                                                .child(SharedString::from(progress_text))
                                                .into_any_element(),
                                        ],
                                    )),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "voice-select-{}",
                                        model.slug()
                                    )))
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .rounded(px(7.0))
                                    .text_size(px(11.0))
                                    .text_color(if active {
                                        theme.on_accent
                                    } else {
                                        theme.text_muted
                                    })
                                    .when(active, |el| el.bg(theme.accent))
                                    .when(!active, |el| el.bg(theme.surface_raised))
                                    .cursor_pointer()
                                    .on_click(select_model)
                                    .child(if active { "Selected" } else { "Select" }),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "voice-install-{}",
                                        model.slug()
                                    )))
                                    .min_w(px(112.0))
                                    .px(px(10.0))
                                    .py(px(6.0))
                                    .rounded(px(7.0))
                                    .text_size(px(11.0))
                                    .text_color(theme.text)
                                    .when(!installed && !downloading && !busy, |el| {
                                        el.cursor_pointer()
                                            .bg(theme.surface_raised)
                                            .on_click(install_model)
                                    })
                                    .when(downloading && !cancelling, |el| {
                                        el.cursor_pointer()
                                            .bg(theme.surface_raised)
                                            .on_click(cancel_install)
                                    })
                                    .when(installed && !is_removing && !busy, |el| {
                                        el.cursor_pointer()
                                            .bg(theme.surface_raised)
                                            .on_click(remove_model)
                                    })
                                    .when(installed || downloading || is_removing, |el| {
                                        el.opacity(0.65)
                                    })
                                    .child(if installed {
                                        if is_removing { "Removing…" } else { "Remove" }
                                    } else if downloading {
                                        if cancelling { "Canceling…" } else { "Cancel" }
                                    } else if busy {
                                        "Unavailable"
                                    } else {
                                        "Download"
                                    }),
                            ),
                    )
                }));

        let mut page = div()
            .id("voice-settings-page")
            .size_full()
            .overflow_y_scroll()
            .child(
                widgets::page_column()
                    .child(widgets::page_header(&theme, "Voice", None))
                    .child(
                        widgets::page_subtitle(
                            &theme,
                            "Dictation runs entirely on this device. Audio is never sent or saved.",
                        )
                        .max_w(px(560.0))
                        .line_height(px(20.0)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .rounded(px(8.0))
                            .px(px(9.0))
                            .py(px(5.0))
                            .bg(theme.surface_raised)
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child(crate::icons::icon(icons::SHIELD).size(px(13.0)))
                            .child("100% local"),
                    )
                    .child(widgets::section_header(
                        &theme,
                        "Dictation model",
                        "Choose which offline Parakeet profile the composer will use.",
                    ))
                    .child(profiles)
                    .child(
                        widgets::section_card(&theme).child(
                            widgets::card_row(&theme, false)
                                .child(widgets::row_tile(&theme, icons::INFO_CIRCLE))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(widgets::row_title(&theme, "Model licenses"))
                                        .child(widgets::meta_line(
                                            &theme,
                                            vec![div()
                                                .child(SharedString::from(
                                                    "Parakeet weights by NVIDIA · CC BY 4.0 (attribution required). \
                                                     sherpa-onnx runtime · Apache-2.0.",
                                                ))
                                                .into_any_element()],
                                        )),
                                ),
                        ),
                    ),
            );
        if let Some(error) = error {
            page = page.child(
                widgets::section_card(&theme).child(
                    widgets::card_row(&theme, false)
                        .child(widgets::row_tile(&theme, icons::DANGER_TRIANGLE))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(12.0))
                                .text_color(theme.danger)
                                .child(SharedString::from(error)),
                        ),
                ),
            );
        }
        page
    }
}
