//! Tracks area: track headers + timeline of regions.
//!
//! Pointer tool: click selects a region (shift adds), drag moves it (across
//! tracks too, ⌥ copies), drag its right edge to resize, drag empty space for
//! a marquee. Pencil draws an empty one-bar region, Scissors cuts at the
//! snap grid, Eraser deletes. The ruler seeks; double-click opens a region in
//! the Piano Roll; ⌘ + wheel zooms.

use gpui::{
    Bounds, Context, FontWeight, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, ScrollWheelEvent, SharedString, Styled, TextRun,
    Window, canvas, div, fill, font as gfont, point, prelude::*, px, size as gsize, svg,
};

use surf_core::edit::{Edit, TrackField};
use surf_core::project::{Id, Project};
use surf_core::song::{MAX_BPM, MIN_BPM, Tempo, TempoCurve, normalize_tempos};

use crate::editing::{self, Focus, Snap, Tool};
use crate::icons;
use crate::shell::{Drag, EditorTab, MainView, SurfApp, on_click, pane_header};
use crate::theme::{color, font, radius, size};
use crate::views::{self, mix, with_alpha};
use crate::widgets::{
    Tone, Tooltip, button as text_button, header_icon, label, msr, segment, segmented,
};

/// Width of the region edge that resizes instead of moving.
const EDGE: f32 = 6.0;
/// Pixels the pointer must travel before a click becomes a drag.
const DRAG_SLOP: f32 = 3.0;

pub fn render(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let ui = &app.ui;
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h(px(0.0))
        .child(
            pane_header()
                .child(tool_picker(app, cx))
                .child(label("Snap"))
                .child(snap_picker(app, cx))
                .child(region_commands(cx))
                .child(div().flex_1())
                .child(view_switch(ui.main, cx))
                .child(label("Zoom"))
                .child(zoom_buttons(cx)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .flex_1()
                .min_h(px(0.0))
                .child(headers(app, cx))
                .child(timeline(app, cx)),
        )
}

fn tool_picker(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let current = app.ui.edit.tracks_tool;
    segmented().children(Tool::TRACKS.iter().map(|t| {
        let t = *t;
        on_click(
            segment(t.label(), current == t).id(SharedString::from(format!("tt-{}", t.label()))),
            cx,
            move |a| a.ui.edit.tracks_tool = t,
        )
    }))
}

/// Quantize, Split at Playhead and Join, as icons. They act on the area
/// that was clicked last, like their shortcuts.
fn region_commands(cx: &mut Context<SurfApp>) -> impl IntoElement {
    let cmd = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl+"
    };
    let button = |id: &'static str,
                  icon: &'static str,
                  name: &'static str,
                  keys: String,
                  cx: &mut Context<SurfApp>,
                  f: fn(&mut SurfApp)| {
        let keys: &'static str = Box::leak(keys.into_boxed_str());
        on_click(
            header_icon(icon)
                .id(id)
                .tooltip(move |_, cx| Tooltip::view(name, Some(keys), cx)),
            cx,
            f,
        )
    };
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(1.0))
        .child(button(
            "rc-quantize",
            "quantize",
            "Quantize",
            "Q".into(),
            cx,
            |a| editing::quantize(&mut a.session, &a.ui.edit),
        ))
        .child(button(
            "rc-split",
            "split",
            "Split at Playhead",
            format!("{cmd}T"),
            cx,
            |a| editing::split_at_playhead(&mut a.session, &mut a.ui.edit),
        ))
        .child(button(
            "rc-join",
            "join",
            "Join Regions",
            format!("{cmd}J"),
            cx,
            |a| editing::join(&mut a.session, &mut a.ui.edit),
        ))
}

fn snap_picker(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let current = app.ui.edit.tracks_snap;
    segmented().children(Snap::TRACKS.iter().map(|sn| {
        let sn = *sn;
        on_click(
            segment(sn.label(), current == sn).id(SharedString::from(format!("ts-{}", sn.label()))),
            cx,
            move |a| a.ui.edit.tracks_snap = sn,
        )
    }))
}

pub fn view_switch(main: MainView, cx: &mut Context<SurfApp>) -> impl IntoElement {
    segmented()
        .child(on_click(
            segment("Tracks", main == MainView::Tracks).id("view-tracks"),
            cx,
            |a| a.ui.main = MainView::Tracks,
        ))
        .child(on_click(
            segment("Perform", main == MainView::Perform).id("view-perform"),
            cx,
            |a| a.ui.main = MainView::Perform,
        ))
}

fn zoom_buttons(cx: &mut Context<SurfApp>) -> impl IntoElement {
    segmented()
        .child(on_click(segment("−", false).id("zoom-out"), cx, |a| {
            a.ui.tracks_beat_w = (a.ui.tracks_beat_w / 1.25).max(size::TRACKS_BEAT_W_MIN)
        }))
        .child(on_click(segment("+", false).id("zoom-in"), cx, |a| {
            a.ui.tracks_beat_w = (a.ui.tracks_beat_w * 1.25).min(size::TRACKS_BEAT_W_MAX)
        }))
}

fn headers(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let p = &app.session.project;
    let scroll_y = Geom::of(app).scroll_y;
    let selected = app.ui.edit.track;
    let armed = app.session.record_track();
    let recording = app.session.is_recording();
    let rows: Vec<gpui::AnyElement> = p
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let id = t.id;
            let tc = views::track_color(t);
            let on = selected == Some(id);
            let audible = p.audible(t);
            div()
                .id(SharedString::from(format!("th-{}", id.0)))
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(6.0))
                .h(px(size::LANE_H))
                .pr(px(8.0))
                .bg(if on { color::HEAD_SEL } else { color::HEAD })
                .hover(|d| d.bg(color::HOVER))
                .border_b_1()
                .border_l_3()
                .border_color(tc)
                .opacity(if audible { 1.0 } else { 0.55 })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
                    this.ui.selected_tempo = None;
                    this.ui.edit.select_track(id);
                    this.ui.edit.focus = Focus::Tracks;
                    cx.notify();
                }))
                .child(
                    div()
                        .w(px(17.0))
                        .text_right()
                        .font_family(font::MONO)
                        .text_size(px(10.0))
                        .text_color(color::TEXT_TERTIARY)
                        .child((i + 1).to_string()),
                )
                .child(
                    div()
                        .size(px(24.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(radius::SM + 1.0))
                        .border_1()
                        .border_color(tc)
                        .child(
                            svg()
                                .path(icons::path("piano"))
                                .size(px(14.0))
                                .text_color(tc),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .text_size(px(12.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .child(t.name.clone()),
                                )
                                .when_some(t.hand, |d, h| {
                                    let hc = views::hand_color(h);
                                    d.child(
                                        div()
                                            .flex_none()
                                            .px(px(4.0))
                                            .py(px(1.0))
                                            .rounded(px(radius::XS))
                                            .bg(with_alpha(hc, 0.18))
                                            .border_1()
                                            .border_color(with_alpha(hc, 0.55))
                                            .font_family(font::LABEL)
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_size(px(9.0))
                                            .text_color(hc)
                                            .child(h.label()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(9.5))
                                .text_color(color::TEXT_TERTIARY)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(format!(
                                    "{} · Ch {}",
                                    views::instrument_name(&app.session, t),
                                    t.channel + 1
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(2.0))
                        .child(track_toggle(cx, id, "M", Tone::Mute, t.mute, |t| {
                            TrackField::Mute(!t.mute)
                        }))
                        .child(track_toggle(cx, id, "S", Tone::Solo, t.solo, |t| {
                            TrackField::Solo(!t.solo)
                        }))
                        .child(
                            msr(
                                "R",
                                Tone::Record,
                                armed == Some(id)
                                    && (recording || app.session.record_arm == Some(id)),
                            )
                            .id(SharedString::from(format!("arm-{}", id.0)))
                            .on_click(cx.listener(
                                move |this, _: &gpui::ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    let s = &mut this.session;
                                    s.set_record_arm(if s.record_arm == Some(id) {
                                        None
                                    } else {
                                        Some(id)
                                    });
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .into_any_element()
        })
        .collect();

    div()
        .id("track-headers")
        .flex()
        .flex_col()
        .flex_none()
        .w(px(size::TRACK_HEADER_W))
        .bg(color::HEAD)
        .border_r_1()
        .border_color(color::LINE)
        .overflow_hidden()
        .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, window, cx| {
            wheel(this, e, window);
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .flex_none()
                .items_center()
                .gap(px(6.0))
                .h(px(size::RULER_TRACKS_H))
                .px(px(6.0))
                .bg(color::CHROME)
                .border_b_1()
                .border_color(color::LINE)
                .child(on_click(
                    div()
                        .id("new-track")
                        .size(px(20.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(radius::SM))
                        .border_1()
                        .border_color(color::LINE_STRONG)
                        .hover(|d| d.bg(color::HOVER))
                        .cursor_pointer()
                        .child(
                            svg()
                                .path(icons::path("plus"))
                                .size(px(12.0))
                                .text_color(color::TEXT_SECONDARY),
                        ),
                    cx,
                    |a| editing::new_track(&mut a.session, &mut a.ui.edit),
                ))
                .child(label("Tracks"))
                .child(div().flex_1())
                .child(on_click(
                    div()
                        .id("global-tracks-toggle")
                        .px(px(5.0))
                        .py(px(2.0))
                        .rounded(px(radius::SM))
                        .hover(|d| d.bg(color::HOVER))
                        .cursor_pointer()
                        .child(
                            label(if app.ui.show_global_tracks {
                                "Global ▾"
                            } else {
                                "Global ▸"
                            })
                            .text_color(
                                if app.ui.show_global_tracks {
                                    color::ACCENT_FG
                                } else {
                                    color::TEXT_TERTIARY
                                },
                            ),
                        ),
                    cx,
                    |a| a.ui.show_global_tracks = !a.ui.show_global_tracks,
                )),
        )
        .when(app.ui.show_global_tracks, |d| {
            d.child(tempo_header(app, cx))
        })
        // Rows scroll with the lanes beside them.
        .child(
            div().flex_1().min_h(px(0.0)).overflow_hidden().child(
                div()
                    .relative()
                    .top(px(-scroll_y))
                    .flex()
                    .flex_col()
                    .children(rows),
            ),
        )
}

/// The tempo point targeted by the Global Tempo header controls: either the
/// explicitly selected point or the latest point at or before the playhead's
/// fractional tick (never rounding forward into a future tempo change).
pub(crate) fn active_tempo_point(app: &SurfApp) -> Option<Tempo> {
    let p = &app.session.project;
    if let Some(tick) = app.ui.selected_tempo
        && let Some(pt) = p.tempos.iter().find(|t| t.tick == tick)
    {
        return Some(*pt);
    }
    let now_tick = p.sec_to_tick_f64(app.session.position());
    p.tempos
        .iter()
        .rev()
        .find(|t| (t.tick as f64) <= now_tick)
        .or_else(|| p.tempos.first())
        .copied()
}

/// Header for the Global Tempo track when expanded.
fn tempo_header(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let p = &app.session.project;
    let selected_pt = app
        .ui
        .selected_tempo
        .and_then(|tick| p.tempos.iter().find(|t| t.tick == tick))
        .copied();
    let active_pt = active_tempo_point(app);
    let display_bpm = selected_pt
        .map(|t| t.bpm)
        .unwrap_or_else(|| p.bpm_at_sec(app.session.position()));
    let active_curve = active_pt.map_or(TempoCurve::Step, |t| t.curve);
    let can_delete = selected_pt.is_some_and(|t| t.tick > 0);
    let target_tick = active_pt.map_or(0, |t| t.tick);

    div()
        .id("tempo-header")
        .flex()
        .flex_row()
        .flex_none()
        .h(px(size::TEMPO_LANE_H))
        .bg(color::PANEL)
        .border_b_1()
        .border_color(color::LINE_STRONG)
        .child(div().flex_none().w(px(3.0)).bg(color::TEMPO_LINE))
        .child(
            div()
                .flex()
                .flex_col()
                .justify_between()
                .flex_1()
                .min_w(px(0.0))
                .px(px(8.0))
                .py(px(6.0))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(label("Tempo").text_color(color::TEMPO_LINE))
                        .child(
                            div()
                                .font_family(font::MONO)
                                .text_size(px(11.0))
                                .text_color(color::TEXT_PRIMARY)
                                .child(format!("{} BPM", views::bpm_label(display_bpm))),
                        )
                        .child(div().flex_1())
                        .child(
                            segmented()
                                .child(on_click(
                                    segment("Step", active_curve == TempoCurve::Step)
                                        .id("tempo-curve-step")
                                        .px(px(6.0)),
                                    cx,
                                    move |a| set_tempo_curve(a, target_tick, TempoCurve::Step),
                                ))
                                .child(on_click(
                                    segment("Ramp", active_curve == TempoCurve::Ramp)
                                        .id("tempo-curve-ramp")
                                        .px(px(6.0)),
                                    cx,
                                    move |a| set_tempo_curve(a, target_tick, TempoCurve::Ramp),
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.0))
                        .child(on_click(
                            text_button("−5")
                                .id("tempo-bpm-down")
                                .h(px(20.0))
                                .px(px(6.0)),
                            cx,
                            move |a| nudge_tempo_bpm(a, target_tick, -5.0),
                        ))
                        .child(on_click(
                            text_button("+5").id("tempo-bpm-up").h(px(20.0)).px(px(6.0)),
                            cx,
                            move |a| nudge_tempo_bpm(a, target_tick, 5.0),
                        ))
                        .child(on_click(
                            text_button("+Pt")
                                .id("tempo-add-point")
                                .h(px(20.0))
                                .px(px(6.0)),
                            cx,
                            add_tempo_at_playhead,
                        ))
                        .child(div().flex_1())
                        .child(on_click(
                            text_button("Del")
                                .id("tempo-del-point")
                                .h(px(20.0))
                                .px(px(6.0))
                                .opacity(if can_delete { 1.0 } else { 0.4 }),
                            cx,
                            move |a| {
                                focus_tempo_lane(a);
                                if let Some(tick) = a.ui.selected_tempo
                                    && tick > 0
                                {
                                    delete_tempo_point(a, tick);
                                }
                            },
                        )),
                ),
        )
}

fn focus_tempo_lane(app: &mut SurfApp) {
    app.ui.edit.focus = Focus::Tracks;
    app.ui.edit.regions.clear();
}

/// Curve to assign to a newly inserted point at `tick` so inserting inside an
/// active ramp preserves the ramp trajectory rather than flattening its tail.
fn inherited_curve_at(tempos: &[Tempo], tick: u64) -> TempoCurve {
    let mut prev_curve = TempoCurve::Step;
    for t in tempos {
        if t.tick > tick {
            return prev_curve;
        }
        prev_curve = t.curve;
    }
    TempoCurve::Step
}

fn set_tempo_curve(app: &mut SurfApp, tick: u64, curve: TempoCurve) {
    focus_tempo_lane(app);
    let mut tempos = app.session.project.tempos.clone();
    normalize_tempos(&mut tempos);
    if let Some(pt) = tempos.iter_mut().find(|t| t.tick == tick) {
        app.ui.selected_tempo = Some(tick);
        if pt.curve == curve {
            return;
        }
        pt.curve = curve;
        editing::set_tempos(&mut app.session, "Edit Tempo Curve", tempos);
    }
}

pub(crate) fn nudge_tempo_bpm(app: &mut SurfApp, tick: u64, delta: f64) {
    focus_tempo_lane(app);
    let mut tempos = app.session.project.tempos.clone();
    normalize_tempos(&mut tempos);
    if let Some(pt) = tempos.iter_mut().find(|t| t.tick == tick) {
        app.ui.selected_tempo = Some(tick);
        let next = if delta > 0.0 {
            (pt.bpm + delta).min(MAX_BPM.max(pt.bpm))
        } else {
            (pt.bpm + delta).max(MIN_BPM.min(pt.bpm))
        };
        if (next - pt.bpm).abs() < 1e-9 {
            return;
        }
        pt.bpm = next;
        editing::set_tempos(&mut app.session, "Edit Tempo", tempos);
    }
}

pub(crate) fn add_tempo_at_playhead(app: &mut SurfApp) {
    focus_tempo_lane(app);
    let p = &app.session.project;
    let tick = p.sec_to_tick(app.session.position());
    let bpm = p.bpm_at_tick(tick);
    let mut tempos = p.tempos.clone();
    normalize_tempos(&mut tempos);
    if tempos.iter().any(|t| t.tick == tick) {
        app.ui.selected_tempo = Some(tick);
        return;
    }
    let curve = inherited_curve_at(&tempos, tick);
    tempos.push(Tempo { tick, bpm, curve });
    normalize_tempos(&mut tempos);
    editing::set_tempos(&mut app.session, "Add Tempo Point", tempos);
    app.ui.selected_tempo = Some(tick);
}

/// Remove a non-zero tempo point by its tick. Returns whether a point was removed.
pub(crate) fn delete_tempo_point(app: &mut SurfApp, tick: u64) -> bool {
    if tick == 0 {
        return false;
    }
    let mut tempos = app.session.project.tempos.clone();
    let before = tempos.len();
    tempos.retain(|t| t.tick != tick);
    if tempos.len() == before {
        return false;
    }
    normalize_tempos(&mut tempos);
    editing::set_tempos(&mut app.session, "Delete Tempo Point", tempos);
    if app.ui.selected_tempo == Some(tick) {
        app.ui.selected_tempo = None;
    }
    true
}

fn track_toggle(
    cx: &mut Context<SurfApp>,
    id: Id,
    letter: &'static str,
    tone: Tone,
    on: bool,
    field: fn(&surf_core::project::Track) -> TrackField,
) -> impl IntoElement {
    msr(letter, tone, on)
        .id(SharedString::from(format!("{letter}-{}", id.0)))
        .on_click(cx.listener(move |this, _: &gpui::ClickEvent, _, cx| {
            cx.stop_propagation();
            if let Some(t) = this.session.project.track(id) {
                let f = field(t);
                editing::set_track(&mut this.session, id, f);
            }
            cx.notify();
        }))
}

// ---- timeline geometry ----------------------------------------------------

/// Mapping between pointer positions and ticks / tracks.
#[derive(Clone, Copy)]
struct Geom {
    origin: Point<Pixels>,
    tick_w: f32,
    scroll_x: f32,
    scroll_y: f32,
    tempo_h: f32,
}

/// How far the lanes can scroll down: until the last lane's bottom reaches the
/// bottom of a view `view_h` tall.
fn max_scroll_y(tracks: usize, view_h: f32, tempo_h: f32) -> f32 {
    (tracks as f32 * size::LANE_H - (view_h - size::RULER_TRACKS_H - tempo_h)).max(0.0)
}

fn tempo_y(bpm: f64, top: f32, h: f32) -> f32 {
    let pad = 8.0;
    let inner = (h - pad * 2.0).max(1.0);
    let frac = ((bpm - MIN_BPM) / (MAX_BPM - MIN_BPM)).clamp(0.0, 1.0) as f32;
    top + pad + (1.0 - frac) * inner
}

fn bpm_at_y(y: f32, top: f32, h: f32, fine: bool) -> f64 {
    let pad = 8.0;
    let inner = (h - pad * 2.0).max(1.0);
    let frac = (1.0 - (y - (top + pad)) / inner).clamp(0.0, 1.0) as f64;
    let raw = MIN_BPM + frac * (MAX_BPM - MIN_BPM);
    let step = if fine { 0.5 } else { 1.0 };
    ((raw / step).round() * step).clamp(MIN_BPM, MAX_BPM)
}

impl Geom {
    fn of(app: &SurfApp) -> Self {
        let p = &app.session.project;
        let b = app.ui.tracks_bounds.get();
        let tempo_h = if app.ui.show_global_tracks {
            size::TEMPO_LANE_H
        } else {
            0.0
        };
        // Clamped here, so painting and hit testing agree after tracks go away.
        let max_y = max_scroll_y(p.tracks.len(), f32::from(b.size.height), tempo_h);
        Self {
            origin: b.origin,
            tick_w: app.ui.tracks_beat_w / p.ticks_per_beat() as f32,
            scroll_x: app.ui.tracks_scroll_x.max(0.0),
            scroll_y: app.ui.tracks_scroll_y.clamp(0.0, max_y),
            tempo_h,
        }
    }
    fn lanes_top(&self) -> f32 {
        size::RULER_TRACKS_H + self.tempo_h
    }
    fn in_tempo(&self, y: f32) -> bool {
        self.tempo_h > 0.0 && y >= size::RULER_TRACKS_H && y < self.lanes_top()
    }
    fn x_of_tick(&self, tick: u64) -> f32 {
        tick as f32 * self.tick_w - self.scroll_x
    }
    /// Ticks (fractional) under local x.
    fn tick_f(&self, x: f32) -> f32 {
        (x + self.scroll_x) / self.tick_w
    }
    /// Local y of the top of lane `i`.
    fn lane_y(&self, i: usize) -> f32 {
        self.lanes_top() + i as f32 * size::LANE_H - self.scroll_y
    }
    fn local(&self, pos: Point<Pixels>) -> (f32, f32) {
        (
            f32::from(pos.x - self.origin.x),
            f32::from(pos.y - self.origin.y),
        )
    }
    fn tick_at(&self, x: f32) -> u64 {
        self.tick_f(x).max(0.0) as u64
    }
    fn track_at(&self, y: f32) -> Option<usize> {
        if y < self.lanes_top() {
            return None;
        }
        Some(((y - self.lanes_top() + self.scroll_y) / size::LANE_H) as usize)
    }
}

enum Hit {
    Ruler,
    TempoPoint(usize),
    TempoLane,
    Region { id: Id, edge: bool },
    Lane(Id),
    Nothing,
}

fn hit(p: &Project, g: &Geom, x: f32, y: f32) -> Hit {
    if y < size::RULER_TRACKS_H {
        return Hit::Ruler;
    }
    if g.in_tempo(y) {
        if let Some((idx, _)) = p
            .tempos
            .iter()
            .enumerate()
            .filter_map(|(i, t)| {
                let dx = x - g.x_of_tick(t.tick);
                let dy = y - tempo_y(t.bpm, size::RULER_TRACKS_H, g.tempo_h);
                let dist = dx.hypot(dy);
                (dist <= 9.0).then_some((i, dist))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
        {
            return Hit::TempoPoint(idx);
        }
        return Hit::TempoLane;
    }
    let Some(ti) = g.track_at(y) else {
        return Hit::Nothing;
    };
    let Some(t) = p.tracks.get(ti) else {
        return Hit::Nothing;
    };
    let tick = g.tick_f(x);
    for r in t.regions.iter().rev() {
        let (a, b) = (r.start as f32, r.end() as f32);
        if tick >= a && tick <= b {
            let edge = (b - tick) * g.tick_w < EDGE && (b - a) * g.tick_w > EDGE * 3.0;
            return Hit::Region { id: r.id, edge };
        }
    }
    Hit::Lane(t.id)
}

fn snap(tick: f64, grid: u64) -> i64 {
    ((tick / grid as f64).round() * grid as f64) as i64
}

// ---- timeline -------------------------------------------------------------

fn timeline(app: &SurfApp, cx: &mut Context<SurfApp>) -> impl IntoElement {
    let s = &app.session;
    let p = s.project.clone();
    let tick_w = app.ui.tracks_beat_w / p.ticks_per_beat() as f32;
    let per_bar = p.time_signature.0.max(1) as f64;
    let beat_w = app.ui.tracks_beat_w;
    let playhead = p.sec_to_tick(s.position()) as f32;
    let looping = s.loop_playback;
    let recording = s.is_recording();
    let record_track = s.record_track();
    let selected_regions = app.ui.edit.regions.clone();
    let edit_region = app.ui.edit.edit_region;
    let selected_track = app.ui.edit.track;
    let selected_tempo = app.ui.selected_tempo;
    let marquee = app.ui.marquee;
    let bounds_cell = app.ui.tracks_bounds.clone();
    let g = Geom::of(app);
    let (scroll_x, scroll_y, tempo_h) = (g.scroll_x, g.scroll_y, g.tempo_h);

    let paint = move |bounds: Bounds<Pixels>, _: (), window: &mut Window, cx: &mut gpui::App| {
        bounds_cell.set(bounds);
        let o = bounds.origin;
        let w = f32::from(bounds.size.width);
        let h = f32::from(bounds.size.height);
        let ruler = size::RULER_TRACKS_H;
        let lanes_top = ruler + tempo_h;
        let x_of = |tick: f32| o.x + px(tick * tick_w - scroll_x);
        let lane_top = |i: usize| lanes_top + i as f32 * size::LANE_H - scroll_y;

        window.paint_quad(fill(bounds, color::LANE));
        window.with_content_mask(
            Some(gpui::ContentMask {
                bounds: Bounds::new(
                    point(o.x, o.y + px(lanes_top)),
                    gsize(px(w), px((h - lanes_top).max(0.0))),
                ),
            }),
            |window| {
                for (i, t) in p.tracks.iter().enumerate() {
                    let y = o.y + px(lane_top(i));
                    if selected_track == Some(t.id) {
                        window.paint_quad(fill(
                            Bounds::new(point(o.x, y), gsize(px(w), px(size::LANE_H))),
                            color::LANE_SEL,
                        ));
                    }
                    window.paint_quad(fill(
                        Bounds::new(
                            point(o.x, y + px(size::LANE_H - 1.0)),
                            gsize(px(w), px(1.0)),
                        ),
                        color::LINE_ROW,
                    ));
                }
                // Grid: bars brighter than beats; beats hidden when zoomed far out.
                let step = if beat_w < 8.0 { per_bar as i64 } else { 1 };
                // Start at the first visible line, on the step's own grid.
                let first = (scroll_x / beat_w).floor() as i64;
                let mut b = first - first.rem_euclid(step);
                let last = ((scroll_x + w) / beat_w).ceil() as i64 + 1;
                while b <= last {
                    let bar = b as f64 % per_bar == 0.0;
                    window.paint_quad(fill(
                        Bounds::new(
                            point(o.x + px(b as f32 * beat_w - scroll_x), o.y + px(lanes_top)),
                            gsize(px(1.0), px((h - lanes_top).max(0.0))),
                        ),
                        if bar {
                            color::GRID_BAR
                        } else {
                            color::GRID_BEAT
                        },
                    ));
                    b += step;
                }
                let end_x = x_of(p.end() as f32);
                if end_x < o.x + px(w) {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(end_x, o.y + px(lanes_top)),
                            gsize(o.x + px(w) - end_x, px((h - lanes_top).max(0.0))),
                        ),
                        color::GRID_OUTSIDE,
                    ));
                }
                // Regions
                for (i, t) in p.tracks.iter().enumerate() {
                    let tc = views::track_color(t);
                    let audible = p.audible(t);
                    let ry = o.y + px(lane_top(i) + 2.0);
                    let rh = size::LANE_H - 5.0;
                    for r in &t.regions {
                        let x = x_of(r.start as f32);
                        let rw = (r.len as f32 * tick_w - 1.0).max(4.0);
                        let sel = selected_regions.contains(&r.id);
                        let alpha = if audible { 1.0 } else { 0.45 };
                        window.paint_quad(
                            fill(
                                Bounds::new(point(x + px(0.5), ry), gsize(px(rw), px(rh))),
                                with_alpha(tc, if sel { 0.3 } else { 0.15 } * alpha),
                            )
                            .corner_radii(px(radius::SM))
                            .border_widths(px(if sel { 1.5 } else { 1.0 }))
                            .border_color(with_alpha(tc, if sel { 1.0 } else { 0.5 } * alpha)),
                        );
                        window.with_content_mask(
                            Some(gpui::ContentMask {
                                bounds: Bounds::new(point(x, ry), gsize(px(rw), px(rh))),
                            }),
                            |window| {
                                let marker = if edit_region == Some(r.id) {
                                    " ●"
                                } else {
                                    ""
                                };
                                text(
                                    window,
                                    cx,
                                    &format!("{}{marker}", r.name.to_uppercase()),
                                    x + px(6.0),
                                    ry + px(2.0),
                                    10.5,
                                    with_alpha(tc, alpha),
                                    font::LABEL,
                                    true,
                                );
                                let (lo, hi) = r.notes.iter().fold((127u8, 0u8), |(lo, hi), n| {
                                    (lo.min(n.key), hi.max(n.key))
                                });
                                let span = (hi.saturating_sub(lo) as f32 + 2.0).max(1.0);
                                let nh = ((rh - 20.0) / span).clamp(1.5, 3.0);
                                for n in r.notes.iter().filter(|n| n.start < r.len) {
                                    let nx = x_of((r.start + n.start) as f32);
                                    let ny = ry
                                        + px(16.0
                                            + (hi as f32 + 1.0 - n.key as f32) / span
                                                * (rh - 20.0));
                                    window.paint_quad(fill(
                                        Bounds::new(
                                            point(nx, ny),
                                            gsize(
                                                px((n.len as f32 * tick_w - 1.0).max(1.5)),
                                                px(nh),
                                            ),
                                        ),
                                        with_alpha(tc, if sel { 1.0 } else { 0.8 } * alpha),
                                    ));
                                }
                            },
                        );
                    }
                    if recording && record_track == Some(t.id) {
                        let rw = (playhead * tick_w).max(2.0);
                        window.paint_quad(
                            fill(
                                Bounds::new(point(x_of(0.0), ry), gsize(px(rw), px(rh))),
                                with_alpha(color::RECORD, 0.4),
                            )
                            .corner_radii(px(radius::SM))
                            .border_widths(px(1.0))
                            .border_color(color::RECORD),
                        );
                    }
                }
                if let Some((a, b)) = marquee {
                    let tl = point(a.x.min(b.x), a.y.min(b.y));
                    let br = point(a.x.max(b.x), a.y.max(b.y));
                    window.paint_quad(
                        fill(Bounds::from_corners(tl, br), color::GRID_MARQUEE)
                            .border_widths(px(1.0))
                            .border_color(with_alpha(color::ACCENT_FG, 0.7)),
                    );
                }
            },
        );
        // Global Tempo track lane directly beneath the ruler when expanded.
        if tempo_h > 0.0 {
            let tempo_bounds = Bounds::new(point(o.x, o.y + px(ruler)), gsize(px(w), px(tempo_h)));
            window.with_content_mask(
                Some(gpui::ContentMask {
                    bounds: tempo_bounds,
                }),
                |window| {
                    window.paint_quad(fill(tempo_bounds, color::PANEL));
                    let step = if beat_w < 8.0 { per_bar as i64 } else { 1 };
                    let first = (scroll_x / beat_w).floor() as i64;
                    let mut b = first - first.rem_euclid(step);
                    let last = ((scroll_x + w) / beat_w).ceil() as i64 + 1;
                    while b <= last {
                        let bar = b as f64 % per_bar == 0.0;
                        window.paint_quad(fill(
                            Bounds::new(
                                point(o.x + px(b as f32 * beat_w - scroll_x), o.y + px(ruler)),
                                gsize(px(1.0), px(tempo_h)),
                            ),
                            if bar {
                                color::GRID_BAR
                            } else {
                                color::GRID_SUB
                            },
                        ));
                        b += step;
                    }
                    for ref_bpm in [60.0, 120.0, 180.0, 240.0] {
                        let ry = o.y + px(tempo_y(ref_bpm, ruler, tempo_h));
                        window.paint_quad(fill(
                            Bounds::new(point(o.x, ry), gsize(px(w), px(1.0))),
                            color::GRID_SUB,
                        ));
                    }
                    let bottom = o.y + px(ruler + tempo_h - 1.0);
                    for (i, t0) in p.tempos.iter().enumerate() {
                        let next = p.tempos.get(i + 1);
                        let x0 = x_of(t0.tick as f32);
                        let x1 = next.map_or(o.x + px(w), |n| x_of(n.tick as f32));
                        if x1 < o.x || x0 > o.x + px(w) {
                            continue;
                        }
                        let y0 = o.y + px(tempo_y(t0.bpm, ruler, tempo_h));
                        if t0.curve == TempoCurve::Ramp
                            && let Some(t1) = next
                            && x1 > x0
                        {
                            let vx0 = f32::from(x0.max(o.x));
                            let vx1 = f32::from(x1.min(o.x + px(w)));
                            let span = f32::from(x1 - x0).max(1.0);
                            let mut sx = vx0;
                            while sx < vx1 {
                                let sw = (vx1 - sx).min(2.0);
                                let frac = ((sx - f32::from(x0)) / span).clamp(0.0, 1.0) as f64;
                                let bpm = t0.bpm + (t1.bpm - t0.bpm) * frac;
                                let sy = o.y + px(tempo_y(bpm, ruler, tempo_h));
                                window.paint_quad(fill(
                                    Bounds::new(point(px(sx), sy), gsize(px(sw), bottom - sy)),
                                    color::TEMPO_FILL,
                                ));
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(px(sx), sy - px(1.0)),
                                        gsize(px(sw), px(2.0)),
                                    ),
                                    color::TEMPO_LINE,
                                ));
                                sx += 2.0;
                            }
                        } else {
                            let vx0 = x0.max(o.x);
                            let vx1 = x1.min(o.x + px(w));
                            if vx1 > vx0 {
                                window.paint_quad(fill(
                                    Bounds::new(point(vx0, y0), gsize(vx1 - vx0, bottom - y0)),
                                    color::TEMPO_FILL,
                                ));
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(vx0, y0 - px(0.75)),
                                        gsize(vx1 - vx0, px(1.5)),
                                    ),
                                    color::TEMPO_LINE,
                                ));
                            }
                            if let Some(t1) = next
                                && x1 >= o.x
                                && x1 <= o.x + px(w)
                            {
                                let y1 = o.y + px(tempo_y(t1.bpm, ruler, tempo_h));
                                let top = y0.min(y1);
                                let bot = y0.max(y1);
                                window.paint_quad(fill(
                                    Bounds::new(
                                        point(x1, top),
                                        gsize(px(1.0), (bot - top).max(px(1.0))),
                                    ),
                                    with_alpha(color::TEMPO_LINE, 0.55),
                                ));
                            }
                        }
                    }
                    for (i, t) in p.tempos.iter().enumerate() {
                        let nx = x_of(t.tick as f32);
                        if nx < o.x - px(8.0) || nx > o.x + px(w) + px(8.0) {
                            continue;
                        }
                        let ny = o.y + px(tempo_y(t.bpm, ruler, tempo_h));
                        let sel = selected_tempo == Some(t.tick);
                        let sz = if sel { 9.0 } else { 7.0 };
                        let fill_col = if sel || t.curve == TempoCurve::Ramp {
                            color::TEMPO_NODE
                        } else {
                            color::TEMPO_LINE
                        };
                        window.paint_quad(
                            fill(
                                Bounds::new(
                                    point(nx - px(sz / 2.0), ny - px(sz / 2.0)),
                                    gsize(px(sz), px(sz)),
                                ),
                                fill_col,
                            )
                            .corner_radii(px(sz / 2.0))
                            .border_widths(px(if sel { 1.5 } else { 1.0 }))
                            .border_color(if sel {
                                gpui::Rgba {
                                    r: 1.0,
                                    g: 1.0,
                                    b: 1.0,
                                    a: 1.0,
                                }
                            } else {
                                color::VOID
                            }),
                        );
                        let suffix = if t.curve == TempoCurve::Ramp && p.tempos.get(i + 1).is_some()
                        {
                            "~"
                        } else {
                            ""
                        };
                        let ly = if f32::from(ny - (o.y + px(ruler))) > 16.0 {
                            ny - px(13.0)
                        } else {
                            ny + px(5.0)
                        };
                        text(
                            window,
                            cx,
                            &format!("{}{suffix}", views::bpm_label(t.bpm)),
                            nx + px(5.0),
                            ly,
                            9.0,
                            if sel {
                                color::TEXT_PRIMARY
                            } else {
                                color::TEXT_SECONDARY
                            },
                            font::MONO,
                            false,
                        );
                    }
                    window.paint_quad(fill(
                        Bounds::new(point(o.x, bottom), gsize(px(w), px(1.0))),
                        color::LINE_STRONG,
                    ));
                },
            );
        }
        // The ruler scrolls in time with the lanes; clip it to the view.
        window.with_content_mask(
            Some(gpui::ContentMask {
                bounds: Bounds::new(o, gsize(px(w), px(ruler))),
            }),
            |window| {
                ruler_paint(
                    window,
                    cx,
                    o,
                    w,
                    ruler,
                    beat_w,
                    per_bar,
                    looping.then(|| p.end() as f64 / p.ticks_per_beat() as f64),
                    scroll_x,
                );
            },
        );
        let phx = x_of(playhead);
        window.paint_quad(fill(
            Bounds::new(point(phx, o.y), gsize(px(1.0), px(h))),
            color::ACCENT_FG,
        ));
    };

    div()
        .id("tracks-timeline")
        .relative()
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .overflow_hidden()
        .cursor(cursor_for(app))
        .child(canvas(|_, _, _| {}, paint).size_full())
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, e: &MouseDownEvent, _, cx| {
                pointer_down(this, e);
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
            if pointer_move(this, e) {
                cx.notify();
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, e: &MouseUpEvent, _, cx| {
                pointer_up(this, e.position);
                cx.notify();
            }),
        )
        .on_scroll_wheel(cx.listener(|this, e: &ScrollWheelEvent, window, cx| {
            wheel(this, e, window);
            cx.notify();
        }))
}

/// The wheel over the tracks area: ⌘ zooms, Shift (or a sideways swipe)
/// scrolls in time, otherwise it scrolls the lanes and headers together.
fn wheel(app: &mut SurfApp, e: &ScrollWheelEvent, window: &Window) {
    let d = e.delta.pixel_delta(window.line_height());
    let (dx, dy) = (f32::from(d.x), f32::from(d.y));
    scroll_by(app, dx, dy, e.modifiers.secondary(), e.modifiers.shift);
}

pub(crate) fn scroll_by(app: &mut SurfApp, dx: f32, dy: f32, zoom: bool, sideways: bool) {
    // A move, resize or marquee is anchored to where the drag began on screen:
    // scrolling or zooming under it would drop it on the wrong track or time.
    if matches!(
        app.ui.drag,
        Some(
            Drag::MoveRegions { .. }
                | Drag::ResizeRegion { .. }
                | Drag::TempoPoint { .. }
                | Drag::Marquee { tracks: true }
        )
    ) {
        return;
    }
    if zoom {
        let factor = if dy > 0.0 { 1.1 } else { 1.0 / 1.1 };
        app.ui.tracks_beat_w =
            (app.ui.tracks_beat_w * factor).clamp(size::TRACKS_BEAT_W_MIN, size::TRACKS_BEAT_W_MAX);
    } else if sideways || dx.abs() > dy.abs() {
        let delta = if dx.abs() > dy.abs() { dx } else { dy };
        app.ui.tracks_scroll_x = (app.ui.tracks_scroll_x - delta).max(0.0);
    } else {
        let g = Geom::of(app);
        let h = f32::from(app.ui.tracks_bounds.get().size.height);
        let max_y = max_scroll_y(app.session.project.tracks.len(), h, g.tempo_h);
        app.ui.tracks_scroll_y = (g.scroll_y - dy).clamp(0.0, max_y);
    }
}

fn cursor_for(app: &SurfApp) -> gpui::CursorStyle {
    use gpui::CursorStyle;
    match (&app.ui.drag, app.ui.edit.tracks_tool) {
        (Some(Drag::ResizeRegion { .. }), _) => CursorStyle::ResizeLeftRight,
        (Some(Drag::MoveRegions { .. } | Drag::TempoPoint { .. }), _) => CursorStyle::ClosedHand,
        (_, Tool::Pencil | Tool::Scissors) => CursorStyle::Crosshair,
        (_, Tool::Eraser) => CursorStyle::OperationNotAllowed,
        _ => CursorStyle::Arrow,
    }
}

pub(crate) fn pointer_down(app: &mut SurfApp, e: &MouseDownEvent) {
    app.ui.edit.focus = Focus::Tracks;
    let g = Geom::of(app);
    let (x, y) = g.local(e.position);
    let p = &app.session.project;
    let grid = app.ui.edit.tracks_snap.ticks(p);
    match hit(p, &g, x, y) {
        Hit::Ruler => {
            app.session.seek(p.tick_to_sec(g.tick_at(x)));
            app.ui.drag = Some(Drag::Scrub { tracks: true });
        }
        Hit::TempoPoint(idx) => {
            app.ui.edit.regions.clear();
            let Some(pt) = p.tempos.get(idx).copied() else {
                return;
            };
            match app.ui.edit.tracks_tool {
                Tool::Eraser => {
                    delete_tempo_point(app, pt.tick);
                }
                Tool::Scissors => {}
                Tool::Pointer | Tool::Pencil => {
                    if e.click_count == 2 {
                        let next_curve = match pt.curve {
                            TempoCurve::Step => TempoCurve::Ramp,
                            TempoCurve::Ramp => TempoCurve::Step,
                        };
                        set_tempo_curve(app, pt.tick, next_curve);
                        return;
                    }
                    let mut base = p.tempos.clone();
                    normalize_tempos(&mut base);
                    let index = base.iter().position(|t| t.tick == pt.tick).unwrap_or(0);
                    app.ui.selected_tempo = Some(base[index].tick);
                    app.ui.drag = Some(Drag::TempoPoint {
                        index,
                        base,
                        adding: false,
                        x0: x,
                        y0: y,
                        active: false,
                    });
                }
            }
        }
        Hit::TempoLane => {
            app.ui.edit.regions.clear();
            if matches!(app.ui.edit.tracks_tool, Tool::Pointer | Tool::Pencil) {
                let tick = snap(g.tick_at(x) as f64, grid).max(0) as u64;
                let bpm = bpm_at_y(y, size::RULER_TRACKS_H, g.tempo_h, e.modifiers.shift);
                let mut next = p.tempos.clone();
                normalize_tempos(&mut next);
                if let Some(existing) = next.iter_mut().find(|t| t.tick == tick) {
                    existing.bpm = bpm;
                } else {
                    let curve = inherited_curve_at(&next, tick);
                    next.push(Tempo { tick, bpm, curve });
                }
                normalize_tempos(&mut next);
                let index = next.iter().position(|t| t.tick == tick).unwrap_or(0);
                app.ui.selected_tempo = Some(tick);
                app.session.preview(
                    "Add Tempo Point",
                    Edit::SetTempos {
                        tempos: next.clone(),
                    },
                );
                app.ui.drag = Some(Drag::TempoPoint {
                    index,
                    base: next,
                    adding: true,
                    x0: x,
                    y0: y,
                    active: true,
                });
            }
        }
        Hit::Region { id, edge } => {
            app.ui.selected_tempo = None;
            let tool = app.ui.edit.tracks_tool;
            match tool {
                Tool::Eraser => {
                    app.session
                        .apply("Delete Region", Edit::RemoveRegion { region: id });
                    app.ui.edit.regions.remove(&id);
                }
                Tool::Scissors => {
                    let at = snap(g.tick_at(x) as f64, grid).max(0) as u64;
                    editing::split_region_at(&mut app.session, &mut app.ui.edit, id, at);
                }
                Tool::Pointer | Tool::Pencil => {
                    if e.click_count == 2 {
                        app.ui.edit.select_region(p, id, false);
                        app.open_tab(EditorTab::PianoRoll, false);
                        app.center_roll_on_song();
                        return;
                    }
                    let add = e.modifiers.shift;
                    if add || !app.ui.edit.regions.contains(&id) {
                        app.ui.edit.select_region(p, id, add);
                    } else {
                        app.ui.edit.edit_region = Some(id);
                    }
                    let lead_tick = p.find_region(id).map_or(0, |(_, r)| r.start);
                    app.ui.drag = Some(if edge {
                        Drag::ResizeRegion {
                            x0: x,
                            region: id,
                            len0: p.find_region(id).map_or(0, |(_, r)| r.len),
                        }
                    } else {
                        Drag::MoveRegions {
                            x0: x,
                            y0: y,
                            lead_tick,
                            copy: e.modifiers.alt,
                            regions: app.ui.edit.regions.iter().copied().collect(),
                        }
                    });
                }
            }
        }
        Hit::Lane(track) => {
            app.ui.selected_tempo = None;
            app.ui.edit.select_track(track);
            if app.ui.edit.tracks_tool == Tool::Pencil {
                editing::create_region(&mut app.session, &mut app.ui.edit, track, g.tick_at(x));
            } else {
                if !e.modifiers.shift {
                    app.ui.edit.regions.clear();
                }
                app.ui.marquee = Some((e.position, e.position));
                app.ui.drag = Some(Drag::Marquee { tracks: true });
            }
        }
        Hit::Nothing => {
            app.ui.selected_tempo = None;
            app.ui.edit.regions.clear();
            app.ui.marquee = Some((e.position, e.position));
            app.ui.drag = Some(Drag::Marquee { tracks: true });
        }
    }
}

/// Returns whether anything changed.
pub(crate) fn pointer_move(app: &mut SurfApp, e: &MouseMoveEvent) -> bool {
    if e.pressed_button != Some(MouseButton::Left) {
        if app.ui.drag.is_some() {
            pointer_up(app, e.position);
            return true;
        }
        return false;
    }
    let g = Geom::of(app);
    let (x, y) = g.local(e.position);
    let grid = app.ui.edit.tracks_snap.ticks(&app.session.project);
    let Some(drag) = app.ui.drag.clone() else {
        return false;
    };
    match drag {
        Drag::Scrub { tracks: true } => {
            let t = app.session.project.tick_to_sec(g.tick_at(x));
            app.session.seek(t);
        }
        Drag::Marquee { tracks: true } => {
            let Some((a, _)) = app.ui.marquee else {
                return false;
            };
            app.ui.marquee = Some((a, e.position));
            let (ax, ay) = g.local(a);
            let (t0, t1) = (g.tick_at(ax.min(x)), g.tick_at(ax.max(x)));
            let (y0, y1) = (ay.min(y), ay.max(y));
            let p = &app.session.project;
            let mut picked = Vec::new();
            for (i, t) in p.tracks.iter().enumerate() {
                let top = g.lane_y(i);
                if top + size::LANE_H < y0 || top > y1 {
                    continue;
                }
                picked.extend(
                    t.regions
                        .iter()
                        .filter(|r| r.end() > t0 && r.start < t1)
                        .map(|r| r.id),
                );
            }
            app.ui.edit.regions = picked.into_iter().collect();
        }
        Drag::MoveRegions {
            x0,
            y0,
            lead_tick,
            copy,
            regions,
        } => {
            if (x - x0).abs() < DRAG_SLOP && (y - y0).abs() < DRAG_SLOP {
                return false;
            }
            let target = snap(lead_tick as f64 + ((x - x0) / g.tick_w) as f64, grid);
            let ticks = target - lead_tick as i64;
            let tracks = ((y - y0) / size::LANE_H).round() as i32;
            let edit = if copy {
                copy_regions(&mut app.session.project, &regions, ticks, tracks)
            } else {
                Edit::MoveRegions {
                    regions,
                    ticks,
                    tracks,
                }
            };
            app.session
                .preview(if copy { "Copy Region" } else { "Move Region" }, edit);
        }
        Drag::ResizeRegion { x0, region, len0 } => {
            let delta = ((x - x0) / g.tick_w) as f64;
            let len = snap(len0 as f64 + delta, grid).max(grid as i64) as u64;
            app.session
                .preview("Resize Region", Edit::ResizeRegion { region, len });
        }
        Drag::TempoPoint {
            index,
            base,
            adding,
            x0,
            y0,
            active,
        } => {
            if !active {
                if (x - x0).abs() < DRAG_SLOP && (y - y0).abs() < DRAG_SLOP {
                    return false;
                }
                if let Some(Drag::TempoPoint { active, .. }) = &mut app.ui.drag {
                    *active = true;
                }
            }
            let Some(orig) = base.get(index) else {
                return false;
            };
            let bpm = if adding {
                bpm_at_y(y, size::RULER_TRACKS_H, g.tempo_h, e.modifiers.shift)
            } else {
                let pad = 8.0;
                let inner = (g.tempo_h - pad * 2.0).max(1.0);
                let delta_bpm = -((y - y0) as f64 / inner as f64) * (MAX_BPM - MIN_BPM);
                let step = if e.modifiers.shift { 0.5 } else { 1.0 };
                let q_delta = (delta_bpm / step).round() * step;
                let lo_bpm = MIN_BPM.min(orig.bpm);
                let hi_bpm = MAX_BPM.max(orig.bpm);
                (orig.bpm + q_delta).clamp(lo_bpm, hi_bpm)
            };
            let tick = if orig.tick == 0 {
                0
            } else {
                let lo = base
                    .get(index.saturating_sub(1))
                    .map_or(1, |t| t.tick.saturating_add(1));
                let hi = base
                    .get(index + 1)
                    .map_or(u64::MAX, |t| t.tick.saturating_sub(1));
                if lo <= hi {
                    let raw = if adding {
                        snap(g.tick_at(x) as f64, grid).max(1) as u64
                    } else {
                        let d_ticks = (x - x0) as f64 / (g.tick_w as f64).max(1e-6);
                        let delta = snap(d_ticks, grid);
                        orig.tick.saturating_add_signed(delta).max(1)
                    };
                    raw.clamp(lo, hi)
                } else {
                    orig.tick
                }
            };
            let mut tempos = base;
            tempos[index].tick = tick;
            tempos[index].bpm = bpm;
            app.ui.selected_tempo = Some(tick);
            app.session.preview(
                if adding {
                    "Add Tempo Point"
                } else {
                    "Edit Tempo"
                },
                Edit::SetTempos { tempos },
            );
        }
        _ => return false,
    }
    true
}

pub(crate) fn pointer_up(app: &mut SurfApp, _pos: Point<Pixels>) {
    match app.ui.drag.take() {
        Some(Drag::MoveRegions { .. } | Drag::ResizeRegion { .. } | Drag::TempoPoint { .. }) => {
            app.session.commit();
            if let Some(label) = app.session.history.undo_label() {
                app.session.status = format!("{label} · ⌘Z to undo");
            }
        }
        Some(Drag::Marquee { tracks: true }) => {
            let n = app.ui.edit.regions.len();
            if n > 0 {
                app.session.status =
                    format!("{n} region{} selected", if n == 1 { "" } else { "s" });
            }
        }
        _ => {}
    }
    app.ui.marquee = None;
}

/// ⌥-drag: duplicates of `regions` placed at the offset, with fresh ids.
/// Allocating ids on each preview is fine: only the committed preview's
/// regions end up in the project.
fn copy_regions(p: &mut Project, regions: &[Id], ticks: i64, tracks: i32) -> Edit {
    let mut edits = Vec::new();
    let n_tracks = p.tracks.len() as i32;
    for id in regions {
        let Some((ti, ri)) = p.tracks.iter().enumerate().find_map(|(ti, t)| {
            t.regions
                .iter()
                .position(|r| r.id == *id)
                .map(|ri| (ti, ri))
        }) else {
            continue;
        };
        let src = p.tracks[ti].regions[ri].clone();
        let target = (ti as i32 + tracks).clamp(0, n_tracks - 1) as usize;
        let mut copy = src.clone();
        copy.id = p.alloc();
        copy.start = (src.start as i64 + ticks).max(0) as u64;
        for n in &mut copy.notes {
            n.id = p.alloc();
        }
        for c in &mut copy.controls {
            c.id = p.alloc();
        }
        let track = p.tracks[target].id;
        let index = p.tracks[target].regions.len();
        edits.push(Edit::InsertRegion {
            track,
            index,
            region: copy,
        });
    }
    Edit::Batch(edits)
}

/// Ruler shared by the tracks area and the piano roll: `w` wide at `o`,
/// scrolled `scroll` pixels right of bar 1. Only the bars in view are drawn,
/// so the cost follows the view's width.
#[allow(clippy::too_many_arguments)]
pub fn ruler_paint(
    window: &mut Window,
    cx: &mut gpui::App,
    o: gpui::Point<Pixels>,
    w: f32,
    h: f32,
    beat_w: f32,
    per_bar: f64,
    cycle_beats: Option<f64>,
    scroll: f32,
) {
    window.paint_quad(fill(Bounds::new(o, gsize(px(w), px(h))), color::CHROME));
    window.paint_quad(fill(
        Bounds::new(point(o.x, o.y + px(h - 1.0)), gsize(px(w), px(1.0))),
        color::LINE,
    ));
    if let Some(end) = cycle_beats {
        window.paint_quad(
            fill(
                Bounds::new(
                    point(o.x - px(scroll), o.y + px(3.0)),
                    gsize(px(end as f32 * beat_w), px(9.0)),
                ),
                color::CYCLE,
            )
            .corner_radii(px(2.0)),
        );
    }
    let bar_w = beat_w * per_bar as f32;
    let label_every = if bar_w < 30.0 {
        4
    } else if bar_w < 50.0 {
        2
    } else {
        1
    };
    let first = (scroll / bar_w).floor().max(0.0) as i64;
    let last = ((scroll + w) / bar_w).ceil() as i64 + 1;
    for bar in first..=last {
        let x = o.x + px(bar as f32 * bar_w - scroll);
        window.paint_quad(fill(
            Bounds::new(point(x, o.y + px(h - 12.0)), gsize(px(1.0), px(11.0))),
            color::TEXT_DISABLED,
        ));
        if bar % label_every == 0 {
            text(
                window,
                cx,
                &(bar + 1).to_string(),
                x + px(3.0),
                o.y + px(h - 15.0),
                10.0,
                color::TEXT_SECONDARY,
                font::MONO,
                false,
            );
        }
        if beat_w >= 10.0 {
            for q in 1..per_bar as i64 {
                let qx = x + px(q as f32 * beat_w);
                window.paint_quad(fill(
                    Bounds::new(point(qx, o.y + px(h - 5.0)), gsize(px(1.0), px(4.0))),
                    color::LINE_STRONG,
                ));
            }
        }
    }
}

/// Draw one line of text inside a canvas.
#[allow(clippy::too_many_arguments)]
pub fn text(
    window: &mut Window,
    cx: &mut gpui::App,
    s: &str,
    x: Pixels,
    y: Pixels,
    size_px: f32,
    c: gpui::Rgba,
    family: &'static str,
    bold: bool,
) {
    if s.is_empty() {
        return;
    }
    let mut f = gfont(family);
    if bold {
        f.weight = FontWeight::SEMIBOLD;
    }
    let run = TextRun {
        len: s.len(),
        font: f,
        color: c.into(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window.text_system().shape_line(
        SharedString::from(s.to_string()),
        px(size_px),
        &[run],
        None,
    );
    let _ = line.paint(point(x, y), px(size_px * 1.2), window, cx);
}

#[allow(dead_code)]
fn darker(c: gpui::Rgba) -> gpui::Rgba {
    mix(
        c,
        gpui::Rgba {
            r: 0.0,
            g: 0.0,
            b: 0.0,
            a: 1.0,
        },
        0.45,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapping_rounds_to_the_nearest_grid_line() {
        assert_eq!(snap(0.0, 480), 0);
        assert_eq!(snap(239.0, 480), 0);
        assert_eq!(snap(241.0, 480), 480);
        assert_eq!(snap(-250.0, 480), -480);
    }
}
