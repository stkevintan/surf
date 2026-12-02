//! Library: the instrument browser (General MIDI banks, SoundFonts, and VST
//! plugins). Picking a row puts that instrument on the selected track; tracks
//! that pick the same plugin share one instance.

use gpui::{Context, FontWeight, IntoElement, ParentElement, Styled, div, prelude::*, px, svg};
use surf_audio::soundfont::DEFAULT_GM_SOUNDFONT;
use surf_core::gm;
use surf_core::song::DRUM_CHANNEL;

use crate::icons;
use crate::session::SoundFontDownloadState;
use crate::shell::{self, SurfApp, on_click, on_click_cx, pane_header};
use crate::theme::{color, font, radius, size};
use crate::widgets::button;

const DRUM_FAMILY_INDEX: usize = gm::GM_FAMILIES.len();

pub fn render(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let s = &app.session;
    let track = app
        .ui
        .edit
        .track
        .and_then(|t| s.project.track(t))
        .or_else(|| s.project.tracks.first());
    let loaded = track.and_then(|t| t.instrument.clone());
    let using_default = loaded.is_none();
    let track_channel = track.map_or(0, |t| t.channel);
    let track_bank = track.map_or(0, |t| t.bank);
    let track_program = track.map_or(0, |t| t.program);
    let is_drum = track_channel == DRUM_CHANNEL;
    let default_sf_name = s.default_soundfont_name().map(str::to_string);
    let default_piano_badge: &'static str = if s.has_gm_default_soundfont() {
        "GM SF2"
    } else if default_sf_name.is_some() {
        "SF2"
    } else if s.is_loading_default_soundfont() {
        "Loading…"
    } else {
        "Built-in"
    };

    let active_gm_family = if using_default {
        Some(if is_drum {
            DRUM_FAMILY_INDEX
        } else {
            gm::family_index(track_program)
        })
    } else {
        None
    };

    let mut gm_rows: Vec<gpui::AnyElement> = Vec::new();
    for (fam_idx, fam_name) in gm::GM_FAMILIES.iter().enumerate() {
        let open = app.ui.expanded_gm_family == Some(fam_idx);
        let contains_active = active_gm_family == Some(fam_idx);
        let header = group_header(
            ("lib-gm-fam", fam_idx),
            (*fam_name).to_string(),
            open,
            contains_active,
        );
        let header = on_click(header, cx, move |a| {
            a.ui.expanded_gm_family = if a.ui.expanded_gm_family == Some(fam_idx) {
                None
            } else {
                Some(fam_idx)
            };
        });
        gm_rows.push(header.into_any_element());
        if open {
            let start = (fam_idx * 8) as u8;
            for offset in 0..8u8 {
                let prog = start + offset;
                let selected =
                    using_default && !is_drum && track_bank == 0 && track_program == prog;
                let label = gm::instrument_name(prog).to_string();
                let badge = format!("{:03}", prog + 1);
                let row = sub_item(("lib-gm-prog", prog as usize), label, badge, selected);
                let row = on_click(row, cx, move |a| a.session.select_gm_instrument(prog));
                gm_rows.push(row.into_any_element());
            }
        }
    }

    // Drum Kits (MIDI Channel 10).
    let drums_open = app.ui.expanded_gm_family == Some(DRUM_FAMILY_INDEX);
    let drums_active = active_gm_family == Some(DRUM_FAMILY_INDEX);
    let drums_header = group_header(
        ("lib-gm-fam", DRUM_FAMILY_INDEX),
        "Drum Kits (Ch 10)".to_string(),
        drums_open,
        drums_active,
    );
    let drums_header = on_click(drums_header, cx, |a| {
        a.ui.expanded_gm_family = if a.ui.expanded_gm_family == Some(DRUM_FAMILY_INDEX) {
            None
        } else {
            Some(DRUM_FAMILY_INDEX)
        };
    });
    gm_rows.push(drums_header.into_any_element());
    if drums_open {
        let mut kits: Vec<(u8, String)> = s
            .default_soundfont()
            .map(|bank| {
                let mut list: Vec<(u8, String)> = bank
                    .presets()
                    .iter()
                    .filter(|p| p.bank == 128 && (0..=127).contains(&p.program))
                    .map(|p| (p.program as u8, p.name.clone()))
                    .collect();
                list.sort_by_key(|(prog, _)| *prog);
                list.dedup_by_key(|(prog, _)| *prog);
                list
            })
            .unwrap_or_default();
        if kits.is_empty() {
            kits = gm::GM_DRUM_KITS
                .iter()
                .map(|&(p, name)| (p, name.to_string()))
                .collect();
        }
        for (prog, name) in kits {
            let selected = using_default && is_drum && track_bank == 0 && track_program == prog;
            let badge = format!("D{:03}", prog + 1);
            let row = sub_item(("lib-gm-drum", prog as usize), name, badge, selected);
            let row = on_click(row, cx, move |a| a.session.select_gm_drum_kit(prog));
            gm_rows.push(row.into_any_element());
        }
    }

    let mut soundfonts: Vec<gpui::AnyElement> = Vec::new();
    for (index, entry) in s.soundfont_scan.iter().enumerate() {
        let selected = loaded.as_ref() == Some(&entry.path);
        let bank = s.soundfont_bank(&entry.path);
        let multi_preset = bank.is_some_and(|b| b.presets().len() > 1);
        let presets_open = app.ui.expanded_sf2_presets.as_ref() == Some(&entry.path);
        let badge = if multi_preset {
            if presets_open { "SF2 ▾" } else { "SF2 ▸" }
        } else {
            "SF2"
        };
        let path_for_toggle = entry.path.clone();
        let row = item(("lib-sf2", index), entry.name.clone(), badge, selected);
        let row = on_click(row, cx, move |a| {
            let already_selected =
                a.ui.edit
                    .track
                    .and_then(|id| a.session.project.track(id))
                    .or_else(|| a.session.project.tracks.first())
                    .and_then(|t| t.instrument.as_ref())
                    == Some(&path_for_toggle);
            if already_selected
                && a.session
                    .soundfont_bank(&path_for_toggle)
                    .is_some_and(|b| b.presets().len() > 1)
            {
                a.ui.expanded_sf2_presets =
                    if a.ui.expanded_sf2_presets.as_ref() == Some(&path_for_toggle) {
                        None
                    } else {
                        Some(path_for_toggle.clone())
                    };
            } else {
                a.session.load_scanned_soundfont(index);
                if a.session
                    .soundfont_bank(&path_for_toggle)
                    .is_some_and(|b| b.presets().len() > 1)
                {
                    a.ui.expanded_sf2_presets = Some(path_for_toggle.clone());
                }
            }
        });
        soundfonts.push(row.into_any_element());

        if presets_open && let Some(bank) = bank {
            let mut presets = bank.presets().to_vec();
            presets.sort_by_key(|p| (p.bank, p.program));
            for (p_idx, preset) in presets.into_iter().enumerate() {
                if !(0..=127).contains(&preset.program) {
                    continue;
                }
                let is_perc = preset.bank >= 128;
                let norm_bank_i32 = if is_perc {
                    preset.bank - 128
                } else {
                    preset.bank
                };
                if !(0..=127).contains(&norm_bank_i32) {
                    continue;
                }
                let norm_bank = norm_bank_i32 as u8;
                let preset_prog = preset.program as u8;
                let preset_selected = selected
                    && (is_perc == is_drum)
                    && track_bank == norm_bank
                    && track_program == preset_prog;
                let badge = if is_perc {
                    format!("D{:03}", preset_prog + 1)
                } else if norm_bank == 0 {
                    format!("{:03}", preset_prog + 1)
                } else {
                    format!("{norm_bank}:{:03}", preset_prog + 1)
                };
                let sf_path = entry.path.clone();
                let sf_bank = preset.bank;
                let sf_prog = preset.program;
                let prow = sub_item(
                    ("lib-sf2-preset", index * 1024 + p_idx),
                    preset.name,
                    badge,
                    preset_selected,
                );
                let prow = on_click(prow, cx, move |a| {
                    a.session
                        .select_soundfont_preset(&sf_path, sf_bank, sf_prog);
                });
                soundfonts.push(prow.into_any_element());
            }
        }
    }

    let mut vst3 = Vec::new();
    let mut vst2 = Vec::new();
    for (index, entry) in s.plugin_scan.iter().enumerate() {
        let selected = loaded.as_ref() == Some(&entry.path);
        let row = item(
            ("lib-plugin", index),
            entry.name.clone(),
            if entry.vst2 { "VST2" } else { "VST3" },
            selected,
        );
        let row = on_click(row, cx, move |a| a.session.load_scanned_plugin(index));
        if entry.vst2 {
            vst2.push(row)
        } else {
            vst3.push(row)
        }
    }

    let a320u_banner = soundfont_download_banner(s, cx);

    div()
        .flex()
        .flex_col()
        .flex_none()
        .w(px(size::LIBRARY_W))
        .bg(color::PANEL)
        .border_r_1()
        .border_color(color::LINE)
        .child(
            pane_header()
                .child(title("Library"))
                .child(div().flex_1())
                .child(
                    div()
                        .text_size(px(font::SMALL))
                        .text_color(color::TEXT_TERTIARY)
                        .child(track.map_or("Instrument".to_string(), |t| t.name.clone())),
                ),
        )
        .child(
            div()
                .id("library-list")
                .flex()
                .flex_col()
                .flex_1()
                .min_h(px(0.0))
                .overflow_y_scroll()
                .py(px(4.0))
                .child(category("Surf"))
                .child(on_click(
                    item(
                        "lib-builtin",
                        "Surf Piano".into(),
                        default_piano_badge,
                        using_default && !is_drum && track_bank == 0 && track_program == 0,
                    ),
                    cx,
                    |a| a.session.unload_vst(),
                ))
                .when_some(a320u_banner, |this, banner| this.child(banner))
                .child(category("General MIDI"))
                .children(gm_rows)
                .child(category("SoundFonts (SF2)"))
                .when(soundfonts.is_empty(), |this| {
                    this.child(
                        div()
                            .px(px(12.0))
                            .py(px(4.0))
                            .text_size(px(font::SMALL))
                            .text_color(color::TEXT_DISABLED)
                            .child("None found · Add SF2…"),
                    )
                })
                .children(soundfonts)
                .child(category("VST3 Instruments"))
                .children(vst3)
                .when(!vst2.is_empty(), |this| {
                    this.child(category("VST2 Instruments")).children(vst2)
                })
                .child(category("CLAP"))
                .child(
                    div()
                        .px(px(12.0))
                        .py(px(4.0))
                        .text_size(px(font::SMALL))
                        .text_color(color::TEXT_DISABLED)
                        .child("Planned"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(8.0))
                .border_t_1()
                .border_color(color::LINE)
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(6.0))
                        .child(on_click(
                            button("Rescan").id("lib-rescan").flex_1(),
                            cx,
                            |a| a.session.scan_plugins(),
                        ))
                        .child(on_click_cx(
                            button("Folder…").id("lib-folder").flex_1(),
                            cx,
                            |_, cx| shell::pick_plugin_folder(cx),
                        )),
                )
                .child(on_click_cx(
                    button("Add SoundFont (.sf2)…").id("lib-add-sf2").w_full(),
                    cx,
                    |_, cx| shell::pick_soundfont_file(cx),
                )),
        )
}

fn soundfont_download_banner(
    s: &crate::session::Session,
    cx: &mut Context<SurfApp>,
) -> Option<gpui::AnyElement> {
    if s.has_gm_default_soundfont() || s.is_loading_default_soundfont() {
        return None;
    }
    match &s.default_sf_download {
        SoundFontDownloadState::Downloading {
            downloaded_bytes,
            total_bytes,
        } => {
            let total = total_bytes
                .unwrap_or(DEFAULT_GM_SOUNDFONT.expected_bytes)
                .max(1);
            let frac = (*downloaded_bytes as f32 / total as f32).clamp(0.0, 1.0);
            let dl_mb = *downloaded_bytes as f64 / (1024.0 * 1024.0);
            let tot_mb = total as f64 / (1024.0 * 1024.0);
            Some(
                div()
                    .mx(px(8.0))
                    .my(px(4.0))
                    .p(px(6.0))
                    .rounded(px(radius::SM + 1.0))
                    .bg(color::CHROME)
                    .border_1()
                    .border_color(color::LINE)
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(font::SMALL))
                                    .text_color(color::TEXT_SECONDARY)
                                    .child(format!("A320U {dl_mb:.1}/{tot_mb:.1} MB")),
                            )
                            .child(on_click(
                                button("Cancel").id("lib-sf-cancel").px(px(6.0)).h(px(18.0)),
                                cx,
                                |a| a.session.cancel_default_soundfont_download(),
                            )),
                    )
                    .child(
                        div()
                            .h(px(3.0))
                            .w_full()
                            .rounded(px(2.0))
                            .bg(color::LINE)
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(frac))
                                    .rounded(px(2.0))
                                    .bg(color::ACCENT_LINE),
                            ),
                    )
                    .into_any_element(),
            )
        }
        SoundFontDownloadState::Failed(_) => Some(
            div()
                .mx(px(8.0))
                .my(px(4.0))
                .p(px(6.0))
                .rounded(px(radius::SM + 1.0))
                .bg(color::CHROME)
                .border_1()
                .border_color(color::LINE)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(font::SMALL))
                        .text_color(color::TEXT_TERTIARY)
                        .child("A320U download failed"),
                )
                .child(on_click(
                    button("Retry").id("lib-sf-retry").px(px(8.0)).h(px(20.0)),
                    cx,
                    |a| a.session.start_default_soundfont_download(),
                ))
                .into_any_element(),
        ),
        SoundFontDownloadState::Idle => {
            let label = if s.default_soundfont_name().is_some() {
                "Switch to A320U GM (9.3 MB)"
            } else {
                "Download A320U GM (9.3 MB)"
            };
            Some(
                div()
                    .mx(px(8.0))
                    .my(px(4.0))
                    .child(on_click(
                        button(label).id("lib-sf-download").w_full(),
                        cx,
                        |a| a.session.start_default_soundfont_download(),
                    ))
                    .into_any_element(),
            )
        }
    }
}

fn title(text: &'static str) -> impl IntoElement {
    div()
        .font_family(font::LABEL)
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(font::TITLE))
        .text_color(color::TEXT_PRIMARY)
        .child(text.to_uppercase())
}

fn category(text: &'static str) -> impl IntoElement {
    div()
        .px(px(10.0))
        .pt(px(10.0))
        .pb(px(4.0))
        .font_family(font::LABEL)
        .font_weight(FontWeight::SEMIBOLD)
        .text_size(px(font::LABEL_SIZE))
        .text_color(color::TEXT_TERTIARY)
        .child(text.to_uppercase())
}

fn group_header(
    id: impl Into<gpui::ElementId>,
    name: String,
    open: bool,
    contains_active: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .mx(px(4.0))
        .px(px(8.0))
        .py(px(4.0))
        .rounded(px(radius::SM))
        .text_size(px(font::SMALL))
        .text_color(if contains_active {
            color::ACCENT_FG
        } else {
            color::TEXT_SECONDARY
        })
        .hover(|d| d.bg(color::HOVER))
        .cursor_pointer()
        .child(
            svg()
                .path(icons::path("chevron"))
                .size(px(9.0))
                .text_color(if contains_active {
                    color::ACCENT_FG
                } else {
                    color::TEXT_TERTIARY
                })
                .when(!open, |s| {
                    s.with_transformation(gpui::Transformation::rotate(gpui::radians(
                        -std::f32::consts::FRAC_PI_2,
                    )))
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .child(name),
        )
}

fn sub_item(
    id: impl Into<gpui::ElementId>,
    name: String,
    badge: String,
    selected: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .ml(px(16.0))
        .mr(px(4.0))
        .px(px(7.0))
        .py(px(3.5))
        .rounded(px(radius::SM))
        .text_size(px(font::SMALL))
        .text_color(if selected {
            color::ACCENT_FG
        } else {
            color::TEXT_SECONDARY
        })
        .when(selected, |d| {
            d.bg(color::ACCENT_BG)
                .border_1()
                .border_color(color::ACCENT_LINE)
        })
        .hover(|d| d.bg(color::HOVER))
        .cursor_pointer()
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .child(name),
        )
        .child(
            div()
                .font_family(font::MONO)
                .text_size(px(9.0))
                .text_color(color::TEXT_TERTIARY)
                .child(badge),
        )
}

fn item(
    id: impl Into<gpui::ElementId>,
    name: String,
    format: &'static str,
    selected: bool,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .mx(px(4.0))
        .px(px(8.0))
        .py(px(5.0))
        .rounded(px(radius::SM + 1.0))
        .text_color(if selected {
            color::ACCENT_FG
        } else {
            color::TEXT_SECONDARY
        })
        .when(selected, |d| {
            d.bg(color::ACCENT_BG)
                .border_1()
                .border_color(color::ACCENT_LINE)
        })
        .hover(|d| d.bg(color::HOVER))
        .cursor_pointer()
        .child(
            svg()
                .path(icons::path("keys"))
                .size(px(13.0))
                .text_color(if selected {
                    color::ACCENT_FG
                } else {
                    color::TEXT_TERTIARY
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .child(name),
        )
        .child(
            div()
                .text_size(px(9.5))
                .text_color(color::TEXT_TERTIARY)
                .child(format),
        )
}
