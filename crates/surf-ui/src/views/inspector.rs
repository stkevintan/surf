//! Inspector: Region and Track parameters, then two channel strips (the
//! selected track and Stereo Out), as in Logic.

use gpui::{Context, FontWeight, IntoElement, ParentElement, Styled, div, prelude::*, px, svg};
use surf_audio::soundfont::is_soundfont_path;
use surf_core::gm;
use surf_core::song::DRUM_CHANNEL;
use surf_core::visual::VisualConfig;

use crate::icons;
use crate::shell::{MainView, SurfApp, on_click};
use crate::theme::{color, font, size};
use crate::views::{self, strip};
use crate::widgets::{field, segment, segmented};

pub fn render(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let s = &app.session;
    let ui = &app.ui;
    let p = &s.project;
    let region = ui.edit.edit_region(p).map(|(_, r)| r);
    let region_name = region.map_or("–".to_string(), |r| r.name.clone());
    let region_len = region.map_or("–".to_string(), |r| bars_beats(p, r.len));
    let track = ui
        .edit
        .track
        .and_then(|t| p.track(t))
        .or_else(|| p.tracks.first());
    let track_name = track.map_or("–".to_string(), |t| t.name.clone());
    let channel = track.map_or(0, |t| t.channel);
    let track_hand = track.and_then(|t| t.hand);
    let track_id = track.map(|t| t.id);
    let is_program_track =
        track.is_some_and(|t| t.instrument.as_ref().is_none_or(|p| is_soundfont_path(p)));
    let program_label = track.map(|t| {
        if let Some(name) = s.track_preset_name(t) {
            if t.channel == DRUM_CHANNEL {
                name
            } else {
                format!("#{:03} {name}", t.program + 1)
            }
        } else if let Some(bank) = s.active_soundfont_bank(t) {
            let fallback = &bank.default_preset().name;
            if t.channel == DRUM_CHANNEL {
                format!("{fallback} (no drums)")
            } else {
                format!("#{:03} — ({fallback})", t.program + 1)
            }
        } else {
            let name = gm::program_name(t.channel, t.program);
            if t.channel == DRUM_CHANNEL {
                name.to_string()
            } else {
                format!("#{:03} {name}", t.program + 1)
            }
        }
    });

    let region = section(
        "ins-region",
        format!("Region: {region_name}"),
        ui.region_open,
        cx,
        |a| a.ui.region_open = !a.ui.region_open,
    )
    .when(ui.region_open, |d| {
        d.child(
            params()
                .child(param("Mute", field("")))
                .child(param(
                    "Loop",
                    field(if s.loop_playback { "On" } else { "Off" }),
                ))
                .child(param("Quantize", field("Off")))
                .child(param("Transpose", field("0").font_family(font::MONO)))
                .child(param("Velocity", field("0").font_family(font::MONO)))
                .child(param("Length", field(region_len).font_family(font::MONO))),
        )
    });

    let track_section = section(
        "ins-track",
        format!("Track: {track_name}"),
        ui.track_open,
        cx,
        |a| a.ui.track_open = !a.ui.track_open,
    )
    .when(ui.track_open, |d| {
        d.child(
            params()
                .child(param(
                    "Instrument",
                    field(track.map_or("–".to_string(), |t| views::instrument_name(s, t))),
                ))
                .when(is_program_track, |d| {
                    d.child(param(
                        "Program",
                        program_stepper(
                            cx,
                            track_id,
                            program_label.clone().unwrap_or_else(|| "–".to_string()),
                        ),
                    ))
                })
                .child(param(
                    "MIDI Channel",
                    channel_stepper(cx, track_id, channel),
                ))
                .child(param("Hand", hand_picker(cx, track_id, track_hand)))
                .child(param("Freeze", field("Off")))
                .child(param("Transpose", field("0").font_family(font::MONO)))
                .child(param("Key Limit", field("C-2  G8").font_family(font::MONO))),
        )
    });

    let stage_section = (ui.main == MainView::Perform).then(|| stage_controls(app, cx));

    div()
        .id("inspector")
        .flex()
        .flex_col()
        .flex_none()
        .w(px(size::INSPECTOR_W))
        .bg(color::PANEL)
        .border_r_1()
        .border_color(color::LINE)
        .overflow_y_scroll()
        .when_some(stage_section, |d, sec| d.child(sec))
        .child(region)
        .child(instrument_actions(app, cx))
        .child(track_section)
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h(px(320.0))
                .gap(px(1.0))
                .bg(color::LINE)
                .when_some(
                    track.map(|t| (t, p.tracks.iter().position(|x| x.id == t.id).unwrap_or(0))),
                    |d, (t, i)| d.child(strip::render(views::track_strip(app, t, i), None, cx)),
                )
                .child(strip::render(views::master_strip(app), None, cx)),
        )
}

fn section(
    id: &'static str,
    title: String,
    open: bool,
    cx: &mut Context<SurfApp>,
    toggle: impl Fn(&mut SurfApp) + 'static,
) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .border_b_1()
        .border_color(color::LINE)
        .child(on_click(
            div()
                .id(id)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .h(px(size::INSPECTOR_SECTION_H))
                .px(px(8.0))
                .bg(color::CHROME)
                .hover(|d| d.bg(color::HOVER))
                .cursor_pointer()
                .child(
                    svg()
                        .path(icons::path("chevron"))
                        .size(px(10.0))
                        .text_color(color::TEXT_TERTIARY)
                        .when(!open, |s| {
                            s.with_transformation(gpui::Transformation::rotate(gpui::radians(
                                -std::f32::consts::FRAC_PI_2,
                            )))
                        }),
                )
                .child(
                    div()
                        .font_family(font::LABEL)
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(px(12.0))
                        .text_color(color::TEXT_PRIMARY)
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .child(title),
                ),
            cx,
            toggle,
        ))
}

fn params() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(5.0))
        .px(px(10.0))
        .pt(px(6.0))
        .pb(px(10.0))
}

fn param(name: &'static str, value: gpui::Div) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(
            div()
                .flex_none()
                .w(px(size::INSPECTOR_LABEL_W))
                .text_right()
                .text_size(px(font::SMALL))
                .text_color(color::TEXT_TERTIARY)
                .child(name),
        )
        .child(value.flex_1())
}

/// Plugin controls between the Region and Track sections: open the plugin's
/// own editor and save its state. Only shown when a plugin is loaded.
fn instrument_actions(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let s = &app.session;
    let loaded = app
        .ui
        .edit
        .track
        .and_then(|t| s.project.track(t))
        .or_else(|| s.project.tracks.first())
        .and_then(|t| t.instrument.as_ref())
        .is_some_and(|path| s.rack.host(path).is_some());
    div().when(loaded, |d| {
        d.flex()
            .flex_row()
            .gap(px(6.0))
            .p(px(8.0))
            .border_b_1()
            .border_color(color::LINE)
            .child(on_click(
                crate::widgets::button("Open Editor")
                    .id("ins-editor")
                    .flex_1(),
                cx,
                |a| a.session.open_vst_editor(),
            ))
            .child(on_click(
                crate::widgets::button("Save State")
                    .id("ins-save-state")
                    .flex_1(),
                cx,
                |a| a.session.save_vst_state(),
            ))
    })
}

/// A length as "bars beats", Logic style ("4 0" is four bars).
fn bars_beats(p: &surf_core::project::Project, ticks: u64) -> String {
    let beat = p.ticks_per_beat();
    let per_bar = p.time_signature.0.max(1) as u64;
    let beats = ticks / beat;
    format!("{} {} 0 0", beats / per_bar, beats % per_bar)
}

/// − channel + : the MIDI channel the track plays on (1–16).
fn channel_stepper(
    cx: &mut Context<SurfApp>,
    track: Option<surf_core::project::Id>,
    channel: u8,
) -> gpui::Div {
    let step = |cx: &mut Context<SurfApp>, text: &'static str, delta: i8| {
        on_click(
            crate::widgets::button(text)
                .id(gpui::SharedString::from(format!("ch{text}")))
                .px(px(6.0))
                .h(px(20.0)),
            cx,
            move |a| {
                let Some(t) = track else { return };
                let Some(cur) = a.session.project.track(t).map(|t| t.channel) else {
                    return;
                };
                let next = (cur as i8 + delta).clamp(0, 15) as u8;
                if next != cur {
                    crate::editing::set_track(
                        &mut a.session,
                        t,
                        surf_core::edit::TrackField::Channel(next),
                    );
                }
            },
        )
    };
    let ch_label = if channel == DRUM_CHANNEL {
        "10 (Drums)".to_string()
    } else {
        format!("{}", channel + 1)
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(step(cx, "−", -1))
        .child(field(ch_label).font_family(font::MONO).flex_1())
        .child(step(cx, "+", 1))
}

/// − program + : step through General MIDI programs / SoundFont presets.
fn program_stepper(
    cx: &mut Context<SurfApp>,
    track: Option<surf_core::project::Id>,
    label: String,
) -> gpui::Div {
    let step = |cx: &mut Context<SurfApp>, text: &'static str, delta: i8| {
        on_click(
            crate::widgets::button(text)
                .id(gpui::SharedString::from(format!("prog{text}")))
                .px(px(6.0))
                .h(px(20.0)),
            cx,
            move |a| {
                let Some(t) = track else { return };
                a.session.step_track_program(t, delta);
            },
        )
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(step(cx, "−", -1))
        .child(
            field(label)
                .flex_1()
                .min_w(px(0.0))
                .overflow_hidden()
                .whitespace_nowrap(),
        )
        .child(step(cx, "+", 1))
}

/// Auto | LH | RH : default hand for a track's notes.
fn hand_picker(
    cx: &mut Context<SurfApp>,
    track: Option<surf_core::project::Id>,
    current: Option<surf_core::song::Hand>,
) -> gpui::Div {
    use surf_core::song::Hand;
    let opts: [(&str, Option<Hand>, &str); 3] = [
        ("Auto", None, "th-hand-auto"),
        ("LH", Some(Hand::Left), "th-hand-lh"),
        ("RH", Some(Hand::Right), "th-hand-rh"),
    ];
    segmented().children(opts.into_iter().map(|(text, value, id)| {
        on_click(
            segment(text, current == value).id(id).flex_1(),
            cx,
            move |a| {
                let Some(t) = track else { return };
                crate::editing::set_track(
                    &mut a.session,
                    t,
                    surf_core::edit::TrackField::Hand(value),
                );
            },
        )
    }))
}

/// Collapsible concert stage & video FX controls shown in Perform view.
fn stage_controls(app: &SurfApp, cx: &mut Context<SurfApp>) -> gpui::Div {
    let ui = &app.ui;
    let v = &app.session.project.visual;
    let live_stage = ui.perform_live_stage;
    let look_ahead_label = format!("{:.1}s", v.look_ahead_secs);
    let glow_label = format!("{}%", (v.glow_intensity * 100.0).round() as i32);
    let particles_label = format!("{}%", (v.particle_density * 100.0).round() as i32);
    let bloom_label = format!("{}%", (v.bloom_strength * 100.0).round() as i32);
    let split_label = views::note_name(v.hand_split_key);
    let sustain_glow = v.show_sustain_glow;
    let beat_grid = v.show_beat_grid;
    let fps = v.fps;

    section("ins-stage", "Stage".to_string(), ui.stage_open, cx, |a| {
        a.ui.stage_open = !a.ui.stage_open
    })
    .when(ui.stage_open, |d| {
        d.child(
            params()
                .child(param(
                    "Preview",
                    segmented()
                        .child(on_click(
                            segment("Stage", live_stage).id("ins-stage-gpu").flex_1(),
                            cx,
                            |a| a.ui.perform_live_stage = true,
                        ))
                        .child(on_click(
                            segment("Flat", !live_stage).id("ins-stage-flat").flex_1(),
                            cx,
                            |a| a.ui.perform_live_stage = false,
                        )),
                ))
                .child(param(
                    "FPS",
                    segmented().children([24u32, 30, 60].into_iter().map(|val| {
                        on_click(
                            segment(format!("{val}"), fps == val)
                                .id(gpui::SharedString::from(format!("ins-fps-{val}")))
                                .flex_1(),
                            cx,
                            move |a| a.session.set_visual_config(|cfg| cfg.fps = val),
                        )
                    })),
                ))
                .child(param(
                    "Look-Ahead",
                    stage_stepper(cx, "ins-look", look_ahead_label, |a, dir| {
                        a.session.set_visual_config(|cfg| {
                            let next = (cfg.look_ahead_secs + dir as f32 * 0.5).clamp(1.0, 6.0);
                            cfg.look_ahead_secs = (next * 2.0).round() / 2.0;
                        });
                    }),
                ))
                .child(param(
                    "Glow",
                    stage_stepper(cx, "ins-glow", glow_label, |a, dir| {
                        a.session.set_visual_config(|cfg| {
                            let next = (cfg.glow_intensity + dir as f32 * 0.2).clamp(0.0, 2.0);
                            cfg.glow_intensity = (next * 10.0).round() / 10.0;
                        });
                    }),
                ))
                .child(param(
                    "Particles",
                    stage_stepper(cx, "ins-part", particles_label, |a, dir| {
                        a.session.set_visual_config(|cfg| {
                            let next = (cfg.particle_density + dir as f32 * 0.2).clamp(0.0, 2.0);
                            cfg.particle_density = (next * 10.0).round() / 10.0;
                        });
                    }),
                ))
                .child(param(
                    "Bloom",
                    stage_stepper(cx, "ins-bloom", bloom_label, |a, dir| {
                        a.session.set_visual_config(|cfg| {
                            let next = (cfg.bloom_strength + dir as f32 * 0.15).clamp(0.0, 1.5);
                            cfg.bloom_strength = (next * 20.0).round() / 20.0;
                        });
                    }),
                ))
                .child(param(
                    "Sustain Glow",
                    on_off_toggle(cx, "ins-sust", sustain_glow, |a, on| {
                        a.session
                            .set_visual_config(|cfg| cfg.show_sustain_glow = on);
                    }),
                ))
                .child(param(
                    "Beat Grid",
                    on_off_toggle(cx, "ins-grid", beat_grid, |a, on| {
                        a.session.set_visual_config(|cfg| cfg.show_beat_grid = on);
                    }),
                ))
                .child(param(
                    "Hand Split",
                    stage_stepper(cx, "ins-split", split_label, |a, dir| {
                        let cur = a.session.project.visual.hand_split_key as i16;
                        let next = (cur + dir as i16).clamp(21, 108) as u8;
                        a.set_hand_split_key(next);
                    }),
                ))
                .child(on_click(
                    crate::widgets::button("Reset Stage FX")
                        .id("ins-stage-reset")
                        .mt(px(2.0)),
                    cx,
                    |a| {
                        let def = VisualConfig::default();
                        a.session.set_visual_config(|cfg| {
                            cfg.look_ahead_secs = def.look_ahead_secs;
                            cfg.glow_intensity = def.glow_intensity;
                            cfg.particle_density = def.particle_density;
                            cfg.bloom_strength = def.bloom_strength;
                            cfg.show_sustain_glow = def.show_sustain_glow;
                            cfg.show_beat_grid = def.show_beat_grid;
                            cfg.hand_split_key = def.hand_split_key;
                        });
                        a.ui.edit.hand_split_key = def.hand_split_key;
                    },
                )),
        )
    })
}

fn stage_stepper(
    cx: &mut Context<SurfApp>,
    id_prefix: &'static str,
    value: String,
    step_fn: impl Fn(&mut SurfApp, i8) + Copy + 'static,
) -> gpui::Div {
    let mk = |cx: &mut Context<SurfApp>, text: &'static str, suffix: &'static str, dir: i8| {
        on_click(
            crate::widgets::button(text)
                .id(gpui::SharedString::from(format!("{id_prefix}-{suffix}")))
                .px(px(6.0))
                .h(px(20.0)),
            cx,
            move |a| step_fn(a, dir),
        )
    };
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(4.0))
        .child(mk(cx, "−", "dec", -1))
        .child(field(value).font_family(font::MONO).flex_1())
        .child(mk(cx, "+", "inc", 1))
}

fn on_off_toggle(
    cx: &mut Context<SurfApp>,
    id_prefix: &'static str,
    enabled: bool,
    set: impl Fn(&mut SurfApp, bool) + Copy + 'static,
) -> gpui::Div {
    segmented()
        .child(on_click(
            segment("Off", !enabled)
                .id(gpui::SharedString::from(format!("{id_prefix}-off")))
                .flex_1(),
            cx,
            move |a| set(a, false),
        ))
        .child(on_click(
            segment("On", enabled)
                .id(gpui::SharedString::from(format!("{id_prefix}-on")))
                .flex_1(),
            cx,
            move |a| set(a, true),
        ))
}
