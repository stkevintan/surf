//! Perform: live `surf-visual` wgpu concert stage (glowing falling/rising notes,
//! sparks, sustain wash, 3D 88-key keyboard, bloom, 16:9 / 9:16 WYSIWYG framing)
//! plus an optional lightweight 2D Flat preview (`docs/architecture.md §2.8`).

use std::time::Instant;

use gpui::{
    Bounds, Context, Corners, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Styled, Window, canvas, div, fill, point, prelude::*, px,
    size as gsize,
};

use surf_core::song::Hand;
use surf_core::visual::{AspectPreset, VideoResolution, VisualColorMode, VisualTheme};
use surf_midi::LiveEvent;
use surf_visual::palette::{
    StagePalette, note_color as stage_note_color, palette as stage_palette,
};
use surf_visual::{ActiveBackend, LiveOverlay, LiveStageNote, hit_test_key};

use crate::shell::{
    PerformColorMode, SurfApp, export_stage_png, export_video, on_click, on_click_cx, pane_header,
};
use crate::stage_preview::fit_aspect_rect;
use crate::theme::{color, font, radius};
use crate::views::{self, is_black, mix, tracks};
use crate::widgets::{button, label, segment, segmented, separator};

/// Minimum seconds a released live note keeps rising before it is dropped.
const MIN_LIVE_TRAIL: f32 = 4.0;

#[derive(Clone, Copy, Default)]
struct KeyGeom {
    x: f32,
    w: f32,
    black: bool,
}

fn layout(width: f32) -> [KeyGeom; 128] {
    let mut keys = [KeyGeom::default(); 128];
    let whites = (21u8..=108).filter(|k| !is_black(*k)).count() as f32;
    let ww = width / whites;
    let bw = ww * 0.6;
    let mut x = 0.0;
    for key in 21u8..=108 {
        keys[key as usize] = if is_black(key) {
            KeyGeom {
                x: x - bw * 0.5,
                w: bw,
                black: true,
            }
        } else {
            let g = KeyGeom {
                x,
                w: ww,
                black: false,
            };
            x += ww;
            g
        };
    }
    keys
}

/// Snapshot active live MIDI / mouse notes and pedal state for the off-UI-thread
/// `surf-visual` concert stage renderer.
pub(crate) fn build_live_overlay(app: &SurfApp) -> LiveOverlay {
    let s = &app.session;
    let p = &s.project;
    let split_key = p.visual.hand_split_key;
    let live_trail = p.visual.look_ahead_secs.max(MIN_LIVE_TRAIL);
    let track = app
        .ui
        .edit
        .track
        .and_then(|id| p.track(id))
        .or_else(|| p.tracks.first());
    let track_hand = track.and_then(|t| t.hand);
    let track_color = track.map_or(0, |t| t.color);
    let now = Instant::now();
    let notes = s
        .live_notes
        .iter()
        .filter_map(|n| {
            let released = n.end.map(|e| now.duration_since(e).as_secs_f32());
            if released.is_some_and(|r| r >= live_trail) {
                return None;
            }
            Some(LiveStageNote {
                id: n.id,
                key: n.key,
                velocity: n.velocity,
                age_secs: now.duration_since(n.start).as_secs_f32(),
                released_age_secs: released,
                hand: track_hand.unwrap_or_else(|| Hand::for_key_at(n.key, split_key)),
                track_color,
            })
        })
        .collect();
    let mut sustained_keys: Vec<u8> = s.sustained_keys.iter().copied().collect();
    sustained_keys.sort_unstable();
    LiveOverlay {
        notes,
        sustained_keys,
        sustain_pedal: s.sustain,
        track_color,
    }
}

pub fn render(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let s = &app.session;
    let position = s.position();
    let (per_bar, _) = s.time_signature();
    let active = s.active_keys();
    let p = &s.project;
    let visual = p.visual.clone();
    let split_key = visual.hand_split_key;
    let look_ahead = f64::from(visual.look_ahead_secs).clamp(1.0, 6.0);
    let live_trail = visual.look_ahead_secs.max(MIN_LIVE_TRAIL);
    let live_stage = app.ui.perform_live_stage;
    let color_mode = PerformColorMode::from_visual(visual.color_mode);
    let palette = stage_palette(visual.theme);
    let stage_bg = lin_to_rgba(palette.bg_top);
    let hit_col = lin_to_rgba(palette.hit_line);
    let show_beat_grid = visual.show_beat_grid;
    let per_bar = per_bar.max(1) as u64;
    let ticks_per_bar = p.ticks_per_bar().max(1);
    let beat_ticks_f = (ticks_per_bar as f64 / per_bar as f64).max(1.0);
    let first_beat = (p.sec_to_tick_f64(position) / beat_ticks_f).ceil().max(0.0) as u64;
    let last_beat = (p.sec_to_tick_f64(position + look_ahead) / beat_ticks_f)
        .floor()
        .max(0.0) as u64;
    let beat_lines: Vec<(f64, bool)> = if !live_stage && show_beat_grid {
        (first_beat..=last_beat)
            .map(|b| {
                let tick = (b / per_bar) * ticks_per_bar + (b % per_bar) * ticks_per_bar / per_bar;
                (p.tick_to_sec(tick), b.is_multiple_of(per_bar))
            })
            .collect()
    } else {
        Vec::new()
    };
    let track_color_indices: std::collections::HashMap<_, _> = p
        .tracks
        .iter()
        .filter(|t| p.audible(t))
        .map(|t| (t.id, t.color))
        .collect();
    let track_color_by_id: std::collections::HashMap<u64, usize> = p
        .tracks
        .iter()
        .filter(|t| p.audible(t))
        .map(|t| (t.id.0, t.color))
        .collect();
    let active_hands = if !live_stage {
        active_hands_at(&s.timeline, position, split_key)
    } else {
        std::collections::HashMap::new()
    };
    let active_vels = if !live_stage {
        active_velocities_at(&s.timeline, position)
    } else {
        std::collections::HashMap::new()
    };
    let active_tracks = if !live_stage {
        active_tracks_at(&s.timeline, position, &track_color_by_id)
    } else {
        std::collections::HashMap::new()
    };
    let song: Vec<(f64, f64, u8, gpui::Rgba)> = if !live_stage {
        p.timed_notes()
            .into_iter()
            .filter(|(_, n)| n.end > position && n.start < position + look_ahead)
            .filter_map(|(t, n)| {
                let &track_color_idx = track_color_indices.get(&t)?;
                let hand = n.hand.unwrap_or_else(|| Hand::for_key_at(n.key, split_key));
                let c = preview_note_color(
                    hand,
                    track_color_idx,
                    n.velocity,
                    visual.color_mode,
                    &palette,
                );
                Some((n.start, n.end, n.key, c))
            })
            .collect()
    } else {
        Vec::new()
    };
    let now = Instant::now();
    let live: Vec<(f32, Option<f32>, u8)> = if !live_stage {
        s.live_notes
            .iter()
            .map(|n| {
                (
                    now.duration_since(n.start).as_secs_f32(),
                    n.end.map(|e| now.duration_since(e).as_secs_f32()),
                    n.key,
                )
            })
            .filter(|(_, released, _)| released.is_none_or(|r| r < live_trail))
            .collect()
    } else {
        Vec::new()
    };
    let bounds_cell = app.ui.perform_bounds.clone();
    let stage_bounds_cell = app.ui.perform_stage_bounds.clone();
    let presented = app.ui.stage_preview.current().cloned();
    let stage_aspect = visual.aspect;
    let backend_badge = app.ui.stage_preview.backend().map(|b| match b {
        ActiveBackend::Gpu { .. } => ("GPU", true),
        ActiveBackend::Cpu => ("CPU", false),
    });

    let paint = move |bounds: Bounds<Pixels>, _: (), window: &mut Window, cx: &mut gpui::App| {
        bounds_cell.set(bounds);
        if live_stage {
            // Deep letterbox/pillarbox surround so 16:9 and 9:16 WYSIWYG frames
            // match the exact video export framing.
            window.paint_quad(fill(
                bounds,
                gpui::Rgba {
                    r: 0.025,
                    g: 0.028,
                    b: 0.042,
                    a: 1.0,
                },
            ));
            let stage_rect = fit_aspect_rect(bounds, stage_aspect);
            stage_bounds_cell.set(stage_rect);

            // Crisp 1 px stage border.
            let frame_rect = Bounds::new(
                point(stage_rect.origin.x - px(1.0), stage_rect.origin.y - px(1.0)),
                gsize(
                    stage_rect.size.width + px(2.0),
                    stage_rect.size.height + px(2.0),
                ),
            );
            window.paint_quad(fill(frame_rect, color::LINE));

            if let Some(frame) = presented.as_ref() {
                let _ = window.paint_image(
                    stage_rect,
                    Corners::default(),
                    frame.image.clone(),
                    0,
                    false,
                );
            } else {
                window.paint_quad(fill(stage_rect, stage_bg));
                let cx_pos =
                    stage_rect.origin.x + px(f32::from(stage_rect.size.width) * 0.5 - 66.0);
                let cy_pos =
                    stage_rect.origin.y + px(f32::from(stage_rect.size.height) * 0.5 - 7.0);
                tracks::text(
                    window,
                    cx,
                    "Initializing stage…",
                    cx_pos,
                    cy_pos,
                    12.0,
                    color::TEXT_TERTIARY,
                    font::UI,
                    false,
                );
            }
            return;
        }

        stage_bounds_cell.set(bounds);
        let o = bounds.origin;
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        let kb_h = (h * 0.18).clamp(56.0, 110.0);
        let hit = h - kb_h;
        let px_per_sec = hit / look_ahead as f32;
        let keys = layout(w);

        window.paint_quad(fill(Bounds::new(o, gsize(px(w), px(hit))), stage_bg));
        // Beat lines fall with the music (variable-tempo aware); bars brighter.
        for &(beat_sec, bar) in &beat_lines {
            let y = hit - ((beat_sec - position) as f32) * px_per_sec;
            window.paint_quad(fill(
                Bounds::new(point(o.x, o.y + px(y)), gsize(px(w), px(1.0))),
                if bar {
                    color::GRID_BAR
                } else {
                    color::GRID_SUB
                },
            ));
        }
        // Song notes falling onto the keys.
        for (start, end, key, track) in &song {
            let track = *track;
            let g = keys[*key as usize];
            let bottom = (hit - (*start - position) as f32 * px_per_sec).min(hit);
            let top = hit - (*end - position) as f32 * px_per_sec;
            let on = *start <= position;
            let c = if on {
                mix(
                    track,
                    gpui::Rgba {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                    0.25,
                )
            } else {
                track
            };
            window.paint_quad(
                fill(
                    Bounds::new(
                        point(o.x + px(g.x + 1.0), o.y + px(top.max(0.0))),
                        gsize(px(g.w - 2.0), px((bottom - top.max(0.0)).max(3.0))),
                    ),
                    c,
                )
                .corner_radii(px(radius::SM - 1.0)),
            );
        }
        // Live notes rising from the keys.
        for (age, released, key) in &live {
            let g = keys[*key as usize];
            let top = hit - age * px_per_sec;
            let bottom = released.map_or(hit, |r| hit - r * px_per_sec);
            if bottom <= 0.0 {
                continue;
            }
            window.paint_quad(
                fill(
                    Bounds::new(
                        point(o.x + px(g.x + 1.0), o.y + px(top.max(0.0))),
                        gsize(px(g.w - 2.0), px((bottom - top.max(0.0)).max(3.0))),
                    ),
                    color::ACCENT_FG,
                )
                .corner_radii(px(radius::SM - 1.0)),
            );
        }
        // Hit line
        window.paint_quad(fill(
            Bounds::new(point(o.x, o.y + px(hit - 1.0)), gsize(px(w), px(1.5))),
            hit_col,
        ));
        // Keyboard: whites, then blacks on top.
        window.paint_quad(fill(
            Bounds::new(point(o.x, o.y + px(hit)), gsize(px(w), px(kb_h))),
            color::FIELD,
        ));
        for key in 21u8..=108 {
            let g = keys[key as usize];
            if g.black {
                continue;
            }
            let on = active.contains(&key);
            let active_col = match color_mode {
                PerformColorMode::Track => {
                    let track_idx = active_tracks.get(&key).copied().unwrap_or(0);
                    preview_note_color(
                        Hand::Right,
                        track_idx,
                        96,
                        VisualColorMode::ByTrack,
                        &palette,
                    )
                }
                PerformColorMode::Hand => {
                    let hand = active_hands
                        .get(&key)
                        .copied()
                        .unwrap_or_else(|| Hand::for_key_at(key, split_key));
                    preview_note_color(hand, 0, 96, VisualColorMode::ByHand, &palette)
                }
                PerformColorMode::Velocity => {
                    let vel = active_vels.get(&key).copied().unwrap_or(96);
                    preview_note_color(Hand::Right, 0, vel, VisualColorMode::ByVelocity, &palette)
                }
            };
            window.paint_quad(fill(
                Bounds::new(
                    point(o.x + px(g.x + 0.5), o.y + px(hit + 1.0)),
                    gsize(px(g.w - 1.0), px(kb_h - 2.0)),
                ),
                if on { active_col } else { color::KEY_WHITE },
            ));
            if key % 12 == 0 && g.w > 9.0 {
                tracks::text(
                    window,
                    cx,
                    &views::note_name(key),
                    o.x + px(g.x + 2.0),
                    o.y + px(h - 14.0),
                    9.0,
                    color::TEXT_DISABLED,
                    crate::theme::font::MONO,
                    false,
                );
            }
        }
        for key in 21u8..=108 {
            let g = keys[key as usize];
            if !g.black {
                continue;
            }
            let on = active.contains(&key);
            let active_col = match color_mode {
                PerformColorMode::Track => {
                    let track_idx = active_tracks.get(&key).copied().unwrap_or(0);
                    mix(
                        preview_note_color(
                            Hand::Right,
                            track_idx,
                            96,
                            VisualColorMode::ByTrack,
                            &palette,
                        ),
                        gpui::Rgba {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 1.0,
                        },
                        0.25,
                    )
                }
                PerformColorMode::Hand => {
                    let hand = active_hands
                        .get(&key)
                        .copied()
                        .unwrap_or_else(|| Hand::for_key_at(key, split_key));
                    mix(
                        preview_note_color(hand, 0, 96, VisualColorMode::ByHand, &palette),
                        gpui::Rgba {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 1.0,
                        },
                        0.25,
                    )
                }
                PerformColorMode::Velocity => {
                    let vel = active_vels.get(&key).copied().unwrap_or(96);
                    mix(
                        preview_note_color(
                            Hand::Right,
                            0,
                            vel,
                            VisualColorMode::ByVelocity,
                            &palette,
                        ),
                        gpui::Rgba {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 1.0,
                        },
                        0.2,
                    )
                }
            };
            window.paint_quad(fill(
                Bounds::new(
                    point(o.x + px(g.x), o.y + px(hit + 1.0)),
                    gsize(px(g.w), px(kb_h * 0.62)),
                ),
                if on { active_col } else { color::KEY_BLACK },
            ));
        }
    };

    let can_cancel = s.can_cancel_render();
    let export_btn = if can_cancel {
        on_click(button("Cancel").id("perform-cancel-export"), cx, |a| {
            a.session.cancel_render()
        })
    } else {
        on_click_cx(
            button("Export MP4").id("perform-export-mp4"),
            cx,
            export_video,
        )
    };

    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .child(
            pane_header()
                .child(
                    segmented()
                        .child(on_click(
                            segment("Stage", live_stage).id("perform-mode-stage"),
                            cx,
                            |a| a.ui.perform_live_stage = true,
                        ))
                        .child(on_click(
                            segment("Flat", !live_stage).id("perform-mode-flat"),
                            cx,
                            |a| a.ui.perform_live_stage = false,
                        )),
                )
                .when(live_stage, |d| {
                    d.when_some(backend_badge, |d, (tag, is_gpu)| {
                        d.child(
                            div()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(radius::SM))
                                .bg(if is_gpu {
                                    color::ACCENT_BG
                                } else {
                                    color::FIELD
                                })
                                .text_size(px(10.0))
                                .font_family(font::MONO)
                                .text_color(if is_gpu {
                                    color::ACCENT_FG
                                } else {
                                    color::TEXT_TERTIARY
                                })
                                .child(tag),
                        )
                    })
                })
                .child(separator())
                .child(label("Color"))
                .child(segmented().children(PerformColorMode::ALL.iter().map(|m| {
                    let m = *m;
                    on_click(
                        segment(m.label(), color_mode == m)
                            .id(gpui::SharedString::from(format!("pc-{}", m.label()))),
                        cx,
                        move |a| {
                            a.session
                                .set_visual_config(|v| v.color_mode = m.to_visual());
                        },
                    )
                })))
                .child(separator())
                .child(segmented().children(AspectPreset::ALL.iter().map(|a| {
                    let a = *a;
                    on_click(
                        segment(a.label(), visual.aspect == a)
                            .id(gpui::SharedString::from(format!("va-{}", a.label()))),
                        cx,
                        move |app| app.session.set_visual_config(|v| v.aspect = a),
                    )
                })))
                .child(separator())
                .child(segmented().children(VisualTheme::ALL.iter().map(|t| {
                    let t = *t;
                    on_click(
                        segment(t.label(), visual.theme == t)
                            .id(gpui::SharedString::from(format!("vt-{}", t.label()))),
                        cx,
                        move |app| app.session.set_visual_config(|v| v.theme = t),
                    )
                })))
                .child(separator())
                .child(segmented().children(VideoResolution::ALL.iter().map(|r| {
                    let r = *r;
                    on_click(
                        segment(r.label(), visual.resolution == r)
                            .id(gpui::SharedString::from(format!("vr-{}", r.label()))),
                        cx,
                        move |app| app.session.set_visual_config(|v| v.resolution = r),
                    )
                })))
                .child(separator())
                .child(segmented().children([30u32, 60u32].into_iter().map(|fps| {
                    on_click(
                        segment(format!("{fps}"), visual.fps == fps)
                            .id(gpui::SharedString::from(format!("vf-{fps}"))),
                        cx,
                        move |app| app.session.set_visual_config(|v| v.fps = fps),
                    )
                })))
                .child(div().flex_1())
                .child(on_click_cx(
                    button("PNG").id("perform-export-png"),
                    cx,
                    export_stage_png,
                ))
                .child(export_btn)
                .child(separator())
                .child(tracks::view_switch(app.ui.main, cx)),
        )
        .child(
            div()
                .id("perform")
                .flex_1()
                .min_h(px(0.0))
                .child(canvas(|_, _, _| {}, paint).size_full())
                // Click or drag across the on-screen 88-key keyboard to play.
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, e: &MouseDownEvent, _, cx| {
                        pointer_down(this, e.position);
                        cx.notify();
                    }),
                )
                .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                    if e.pressed_button == Some(MouseButton::Left) && pointer_drag(this, e.position)
                    {
                        cx.notify();
                    }
                }))
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseUpEvent, _, cx| {
                        if pointer_up(this) {
                            cx.notify();
                        }
                    }),
                ),
        )
}

pub(crate) fn pointer_down(app: &mut SurfApp, p: gpui::Point<Pixels>) {
    if let Some(prev) = app.ui.mouse_key.take() {
        app.session
            .handle_live(LiveEvent::NoteOff { key: prev }, Instant::now(), true);
    }
    if let Some(key) = key_at(app, p) {
        app.ui.mouse_keyboard_active = true;
        app.ui.mouse_key = Some(key);
        app.session.handle_live(
            LiveEvent::NoteOn { key, velocity: 96 },
            Instant::now(),
            true,
        );
    } else {
        app.ui.mouse_keyboard_active = false;
    }
}

/// Glissando across keys while holding the left mouse button.
pub(crate) fn pointer_drag(app: &mut SurfApp, p: gpui::Point<Pixels>) -> bool {
    if !app.ui.mouse_keyboard_active {
        return false;
    }
    let next = key_at(app, p);
    if next == app.ui.mouse_key {
        return false;
    }
    let now = Instant::now();
    if let Some(prev) = app.ui.mouse_key.take() {
        app.session
            .handle_live(LiveEvent::NoteOff { key: prev }, now, true);
    }
    if let Some(key) = next {
        app.ui.mouse_key = Some(key);
        app.session
            .handle_live(LiveEvent::NoteOn { key, velocity: 96 }, now, true);
    }
    true
}

pub(crate) fn pointer_up(app: &mut SurfApp) -> bool {
    let was_active = std::mem::take(&mut app.ui.mouse_keyboard_active);
    if let Some(key) = app.ui.mouse_key.take() {
        app.session
            .handle_live(LiveEvent::NoteOff { key }, Instant::now(), true);
        true
    } else {
        was_active
    }
}

/// Which key of the on-screen keyboard is under a window point.
pub(crate) fn key_at(app: &SurfApp, p: gpui::Point<Pixels>) -> Option<u8> {
    if app.ui.perform_live_stage {
        let b = app.ui.perform_stage_bounds.get();
        let w = f32::from(b.size.width);
        let h = f32::from(b.size.height);
        if w < 1.0 || h < 1.0 {
            return None;
        }
        let x = f32::from(p.x - b.origin.x);
        let y = f32::from(p.y - b.origin.y);
        if let Some(frame) = app.ui.stage_preview.current() {
            let fw = frame.width as f32;
            let fh = frame.height as f32;
            let px = x * (fw / w);
            let py = y * (fh / h);
            return hit_test_key(fw, fh, frame.aspect, px, py);
        }
        return hit_test_key(w, h, app.session.project.visual.aspect, x, y);
    }
    let b = app.ui.perform_bounds.get();
    let w = f32::from(b.size.width);
    let h = f32::from(b.size.height);
    if w < 1.0 || h < 1.0 {
        return None;
    }
    let kb_h = (h * 0.18).clamp(56.0, 110.0);
    let x = f32::from(p.x - b.origin.x);
    let y = f32::from(p.y - b.origin.y);
    if y < h - kb_h || y > h || x < 0.0 || x > w {
        return None;
    }
    let keys = layout(w);
    let in_black_zone = y < h - kb_h + kb_h * 0.62;
    let hit = |k: u8| {
        let g = keys[k as usize];
        x >= g.x && x <= g.x + g.w
    };
    if in_black_zone && let Some(k) = (21u8..=108).filter(|k| is_black(*k)).find(|k| hit(*k)) {
        return Some(k);
    }
    (21u8..=108).filter(|k| !is_black(*k)).find(|k| hit(*k))
}

fn active_hands_at(
    timeline: &surf_core::song::Timeline,
    position: f64,
    split_key: u8,
) -> std::collections::HashMap<u8, Hand> {
    let mut active_hands = std::collections::HashMap::new();
    for n in timeline.sounding_at(position) {
        let hand = n.hand.unwrap_or_else(|| Hand::for_key_at(n.key, split_key));
        active_hands.insert(n.key, hand);
    }
    active_hands
}

fn active_velocities_at(
    timeline: &surf_core::song::Timeline,
    position: f64,
) -> std::collections::HashMap<u8, u8> {
    let mut active_vels = std::collections::HashMap::new();
    for n in timeline.sounding_at(position) {
        active_vels
            .entry(n.key)
            .and_modify(|v: &mut u8| *v = (*v).max(n.velocity))
            .or_insert(n.velocity);
    }
    active_vels
}

fn active_tracks_at(
    timeline: &surf_core::song::Timeline,
    position: f64,
    track_color_by_id: &std::collections::HashMap<u64, usize>,
) -> std::collections::HashMap<u8, usize> {
    let mut active_tracks = std::collections::HashMap::new();
    for n in timeline.sounding_at(position) {
        if let Some(&color_idx) = track_color_by_id.get(&n.track_id) {
            active_tracks.insert(n.key, color_idx);
        }
    }
    active_tracks
}

fn preview_note_color(
    hand: Hand,
    track_color: usize,
    velocity: u8,
    mode: VisualColorMode,
    pal: &StagePalette,
) -> gpui::Rgba {
    lin_to_rgba(stage_note_color(hand, track_color, velocity, mode, pal))
}

fn lin_to_rgba(rgb: [f32; 3]) -> gpui::Rgba {
    let srgb = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.0031308 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    };
    gpui::Rgba {
        r: srgb(rgb[0]),
        g: srgb(rgb[1]),
        b: srgb(rgb[2]),
        a: 1.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use surf_core::song::{CC_SUSTAIN, DEFAULT_HAND_SPLIT_KEY, TimedControl, TimedNote, Timeline};

    #[test]
    fn keyboard_spans_88_keys_edge_to_edge() {
        let keys = layout(1040.0);
        assert!(keys[21].x.abs() < 1e-3, "A0 starts at the left edge");
        let c8 = keys[108];
        assert!(
            (c8.x + c8.w - 1040.0).abs() < 1e-2,
            "C8 ends at the right edge"
        );
        assert!(keys[22].black && keys[22].x > keys[21].x);
    }

    #[test]
    fn sustained_notes_retain_assigned_hand_after_key_release() {
        // High key (E5 = 76) explicitly tagged Left Hand, released at 0.5s while
        // CC 64 sustain pedal holds it until 2.0s.
        let tl = Timeline {
            duration: 2.5,
            notes: vec![TimedNote {
                start: 0.0,
                end: 0.5,
                key: 76,
                velocity: 90,
                channel: 0,
                track: 0,
                track_id: 1,
                hand: Some(Hand::Left),
                voice: 0,
            }],
            controls: vec![
                TimedControl {
                    time: 0.1,
                    controller: CC_SUSTAIN,
                    value: 127,
                    channel: 0,
                    track: 0,
                    track_id: 1,
                },
                TimedControl {
                    time: 2.0,
                    controller: CC_SUSTAIN,
                    value: 0,
                    channel: 0,
                    track: 0,
                    track_id: 1,
                },
            ],
        };
        let hands = active_hands_at(&tl, 1.0, DEFAULT_HAND_SPLIT_KEY);
        assert_eq!(
            hands.get(&76),
            Some(&Hand::Left),
            "released key still sustained by CC 64 must keep its LH tag"
        );
        assert!(
            active_hands_at(&tl, 2.1, DEFAULT_HAND_SPLIT_KEY).is_empty(),
            "key stops sounding after sustain release"
        );
    }

    #[test]
    fn preview_note_colors_follow_selected_stage_palette() {
        let obsidian = stage_palette(VisualTheme::Obsidian);
        let aurora = stage_palette(VisualTheme::Aurora);

        let obs_lh = preview_note_color(Hand::Left, 0, 96, VisualColorMode::ByHand, &obsidian);
        let aur_lh = preview_note_color(Hand::Left, 0, 96, VisualColorMode::ByHand, &aurora);
        assert_ne!(
            (obs_lh.r, obs_lh.g, obs_lh.b),
            (aur_lh.r, aur_lh.g, aur_lh.b),
            "ByHand preview color must reflect the selected stage theme"
        );

        let obs_t0 = preview_note_color(Hand::Right, 0, 96, VisualColorMode::ByTrack, &obsidian);
        let aur_t0 = preview_note_color(Hand::Right, 0, 96, VisualColorMode::ByTrack, &aurora);
        assert_ne!(
            (obs_t0.r, obs_t0.g, obs_t0.b),
            (aur_t0.r, aur_t0.g, aur_t0.b),
            "ByTrack preview color must reflect the selected stage theme"
        );
        assert_eq!(
            aur_t0,
            lin_to_rgba(stage_note_color(
                Hand::Right,
                0,
                96,
                VisualColorMode::ByTrack,
                &aurora
            ))
        );
    }
}
