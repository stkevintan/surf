//! Library: the plugin browser. Picking a row puts that instrument on the
//! selected track; tracks that pick the same plugin share one instance.

use gpui::{Context, FontWeight, IntoElement, ParentElement, Styled, div, prelude::*, px, svg};

use crate::icons;
use crate::shell::{self, SurfApp, on_click, on_click_cx, pane_header};
use crate::theme::{color, font, radius, size};
use crate::widgets::button;

pub fn render(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let s = &app.session;
    let track = app
        .ui
        .edit
        .track
        .and_then(|t| s.project.track(t))
        .or_else(|| s.project.tracks.first());
    let loaded = track.and_then(|t| t.instrument.clone());
    let using_builtin = loaded.is_none();
    let default_piano_badge = if s.default_soundfont_name().is_some() {
        "SF2"
    } else if s.is_loading_default_soundfont() {
        "Loading…"
    } else {
        "Built-in"
    };

    let mut soundfonts = Vec::new();
    for (index, entry) in s.soundfont_scan.iter().enumerate() {
        let selected = loaded.as_ref() == Some(&entry.path);
        let row = item(("lib-sf2", index), entry.name.clone(), "SF2", selected);
        let row = on_click(row, cx, move |a| a.session.load_scanned_soundfont(index));
        soundfonts.push(row);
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
                        using_builtin,
                    ),
                    cx,
                    |a| a.session.unload_vst(),
                ))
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
