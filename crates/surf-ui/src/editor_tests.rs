//! Headless tests of the editors' pointer handling.
//!
//! They drive the same `pointer_down` / `pointer_move` / `pointer_up` the
//! views wire to GPUI, with real mouse events at computed positions, and
//! check the project and the undo stack. The canvases' painted bounds are set
//! by hand, since nothing is painted.

use gpui::{
    Bounds, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, TestAppContext,
    point, px, size,
};

use surf_core::project::Project;
use surf_core::song::Song;

use crate::editing::{self, Focus, Tool};
use crate::session::Session;
use crate::shell::SurfApp;
use crate::theme::size as sz;
use crate::views::{piano_roll, tracks};

const ROLL_ORIGIN: (f32, f32) = (300.0, 500.0);
const TRACKS_ORIGIN: (f32, f32) = (300.0, 100.0);

fn app(cx: &mut TestAppContext) -> SurfApp {
    let focus = cx.update(|cx| cx.focus_handle());
    let mut song = Song::demo();
    // Two tracks: bass on channel 2.
    for n in song.notes.iter_mut().filter(|n| n.key < 55) {
        n.channel = 1;
    }
    let mut session = Session::new();
    session.set_project(Project::from_song(&song));
    let mut app = SurfApp::with_session(session, focus);
    app.ui.edit.reconcile(&app.session.project);
    app.ui.roll_scroll_x = 0.0;
    app.ui.roll_top_key = 80;
    app.ui.roll_bounds.set(Bounds::new(
        point(px(ROLL_ORIGIN.0), px(ROLL_ORIGIN.1)),
        size(px(1000.0), px(300.0)),
    ));
    app.ui.tracks_bounds.set(Bounds::new(
        point(px(TRACKS_ORIGIN.0), px(TRACKS_ORIGIN.1)),
        size(px(1000.0), px(300.0)),
    ));
    app
}

/// Window position of a note's body in the piano roll (region at tick 0).
fn roll_pos(app: &SurfApp, tick: u64, key: u8, dx: f32) -> Point<Pixels> {
    let tick_w = app.ui.roll_beat_w / app.session.project.ticks_per_beat() as f32;
    let x = sz::ROLL_KEYS_W + tick as f32 * tick_w + dx;
    let y = sz::RULER_EDITOR_H
        + (app.ui.roll_top_key as f32 - key as f32) * sz::ROLL_ROW_H
        + sz::ROLL_ROW_H / 2.0;
    point(px(ROLL_ORIGIN.0 + x), px(ROLL_ORIGIN.1 + y))
}

/// Put the playhead at `secs` without a running engine.
fn set_playhead(app: &mut SurfApp, secs: f64) {
    app.session.engine.position = secs;
    app.session.engine.duration = app.session.engine.duration.max(secs + 1.0);
}

fn down(at: Point<Pixels>, modifiers: Modifiers, clicks: usize) -> MouseDownEvent {
    MouseDownEvent {
        button: MouseButton::Left,
        position: at,
        modifiers,
        click_count: clicks,
        first_mouse: false,
    }
}

fn drag(at: Point<Pixels>) -> MouseMoveEvent {
    MouseMoveEvent {
        position: at,
        pressed_button: Some(MouseButton::Left),
        modifiers: Modifiers::default(),
    }
}

/// The first note whose row is inside the test viewport (top key 80, a
/// 300 px tall roll shows about 15 rows), with no other note on its row
/// within a beat, so clicks hit it unambiguously.
fn first_note(app: &SurfApp) -> surf_core::project::Note {
    let grid_h = 300.0 - sz::RULER_EDITOR_H - sz::ROLL_VELOCITY_H;
    let rows = (grid_h / sz::ROLL_ROW_H) as i32;
    let top = app.ui.roll_top_key as i32;
    let notes = &app.session.project.tracks[0].regions[0].notes;
    notes
        .iter()
        .find(|n| {
            let row = top - n.key as i32;
            (1..rows - 2).contains(&row)
                && !notes
                    .iter()
                    .any(|m| m.id != n.id && m.key == n.key && m.start.abs_diff(n.start) < 960)
        })
        .expect("a note in view")
        .clone()
}

#[gpui::test]
fn dragging_a_note_moves_it_on_the_grid_as_one_undo_step(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let before = app.session.project.clone();
    let n = first_note(&app);
    let beat_w = app.ui.roll_beat_w;
    let start = roll_pos(&app, n.start, n.key, 6.0);
    piano_roll::pointer_down(&mut app, &down(start, Modifiers::default(), 1));
    assert_eq!(app.ui.edit.focus, Focus::Roll);
    assert!(app.ui.edit.notes.contains(&n.id), "click selects the note");
    // Several moves, ending one beat right and two rows up.
    for step in 1..=5 {
        let t = step as f32 / 5.0;
        piano_roll::pointer_move(
            &mut app,
            &drag(point(
                start.x + px(beat_w * t),
                start.y - px(2.0 * sz::ROLL_ROW_H * t),
            )),
        );
    }
    piano_roll::pointer_up(&mut app);

    let moved = app.session.project.tracks[0].regions[0]
        .note(n.id)
        .unwrap()
        .clone();
    let beat = app.session.project.ticks_per_beat();
    let grid = app.ui.edit.roll_snap.ticks(&app.session.project);
    assert_eq!(moved.key, n.key + 2);
    assert_eq!(moved.start % grid, 0, "lands on the grid");
    assert!((moved.start as i64 - (n.start + beat) as i64).abs() <= grid as i64);
    assert_eq!(app.session.history.undo_label(), Some("Move Notes"));
    app.session.undo();
    assert_eq!(app.session.project, before, "one ⌘Z undoes the whole drag");
}

#[gpui::test]
fn dragging_a_note_edge_resizes_it(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let n = first_note(&app);
    let tick_w = app.ui.roll_beat_w / app.session.project.ticks_per_beat() as f32;
    let edge = roll_pos(&app, n.end(), n.key, -2.0);
    piano_roll::pointer_down(&mut app, &down(edge, Modifiers::default(), 1));
    piano_roll::pointer_move(&mut app, &drag(point(edge.x + px(480.0 * tick_w), edge.y)));
    piano_roll::pointer_up(&mut app);
    let after = app.session.project.tracks[0].regions[0]
        .note(n.id)
        .unwrap()
        .len;
    assert_eq!(after, n.len + 480, "one beat longer");
    assert_eq!(app.session.history.undo_label(), Some("Resize Notes"));
}

/// Review M22: grabbing a short note's edge and moving a pixel or two leaves it
/// as it was, instead of snapping it up to a whole grid step, and records no
/// edit.
#[gpui::test]
fn a_tiny_resize_leaves_a_short_note_alone(cx: &mut TestAppContext) {
    let mut app = app(cx);
    // Zoomed in, so a half-grid note is wide enough to grab by its edge.
    app.ui.roll_beat_w = sz::ROLL_BEAT_W_MAX;
    let n = first_note(&app);
    let grid = app.ui.edit.roll_snap.ticks(&app.session.project);
    let short = (grid / 2).max(1);
    let r = &mut app.session.project.tracks[0].regions[0];
    r.notes.iter_mut().find(|m| m.id == n.id).unwrap().len = short;
    let n = r.note(n.id).unwrap().clone();
    let label = app.session.history.undo_label().map(str::to_owned);
    let edge = roll_pos(&app, n.end(), n.key, -1.0);
    piano_roll::pointer_down(&mut app, &down(edge, Modifiers::default(), 1));
    assert!(
        matches!(app.ui.drag, Some(crate::shell::Drag::ResizeNotes { .. })),
        "grabbed by its edge"
    );
    // Out past the threshold (a preview is applied), then back within it.
    for dx in [1.0, 1.5, 40.0, 1.0] {
        piano_roll::pointer_move(&mut app, &drag(point(edge.x + px(dx), edge.y)));
    }
    piano_roll::pointer_up(&mut app);
    let after = app.session.project.tracks[0].regions[0]
        .note(n.id)
        .unwrap()
        .len;
    assert_eq!(after, short, "still {short} ticks");
    assert_eq!(
        app.session.history.undo_label().map(str::to_owned),
        label,
        "jitter is not an edit"
    );
}

#[gpui::test]
fn pencil_adds_a_note_and_double_click_removes_it(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let count = app.session.project.tracks[0].regions[0].notes.len();
    app.ui.edit.roll_tool = Tool::Pencil;
    // An empty cell: key 79 at beat 3 (the demo has nothing there).
    let at = roll_pos(&app, 3 * 480 + 10, 79, 0.0);
    piano_roll::pointer_down(&mut app, &down(at, Modifiers::default(), 1));
    piano_roll::pointer_up(&mut app);
    let notes = &app.session.project.tracks[0].regions[0].notes;
    assert_eq!(notes.len(), count + 1);
    let added = notes
        .iter()
        .find(|n| n.key == 79 && n.start == 3 * 480)
        .expect("note on the grid cell");
    assert_eq!(added.len, app.ui.edit.roll_snap.ticks(&app.session.project));

    app.ui.edit.roll_tool = Tool::Pointer;
    piano_roll::pointer_down(&mut app, &down(at, Modifiers::default(), 2));
    assert_eq!(app.session.project.tracks[0].regions[0].notes.len(), count);
}

#[gpui::test]
fn velocity_lane_drag_changes_selected_notes(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let n = first_note(&app);
    app.ui.edit.notes = [n.id].into();
    let tick_w = app.ui.roll_beat_w / app.session.project.ticks_per_beat() as f32;
    let x = ROLL_ORIGIN.0 + sz::ROLL_KEYS_W + n.start as f32 * tick_w + 1.0;
    let y = ROLL_ORIGIN.1 + 300.0 - 20.0;
    piano_roll::pointer_down(
        &mut app,
        &down(point(px(x), px(y)), Modifiers::default(), 1),
    );
    piano_roll::pointer_move(&mut app, &drag(point(px(x), px(y - 30.0))));
    piano_roll::pointer_up(&mut app);
    let v = app.session.project.tracks[0].regions[0]
        .note(n.id)
        .unwrap()
        .velocity;
    assert!(
        v > n.velocity,
        "dragging up raises velocity ({} -> {v})",
        n.velocity
    );
    assert_eq!(app.session.history.undo_label(), Some("Change Velocity"));
}

#[gpui::test]
fn marquee_selects_notes_under_it(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let a = roll_pos(&app, 0, 80, 1.0);
    let b = roll_pos(&app, 4 * 480, 60, 0.0);
    piano_roll::pointer_down(
        &mut app,
        &down(point(a.x, a.y - px(4.0)), Modifiers::default(), 1),
    );
    piano_roll::pointer_move(&mut app, &drag(b));
    piano_roll::pointer_up(&mut app);
    let p = &app.session.project;
    let want: Vec<_> = p.tracks[0].regions[0]
        .notes
        .iter()
        .filter(|n| n.start < 4 * 480 && (60..=80).contains(&n.key))
        .map(|n| n.id)
        .collect();
    assert!(!want.is_empty());
    for id in &want {
        assert!(app.ui.edit.notes.contains(id));
    }
}

/// Review M19: with the lanes scrolled, a click lands on the lane and the time
/// drawn under the pointer, not on the unscrolled one.
#[gpui::test]
fn clicks_follow_the_tracks_scroll(cx: &mut TestAppContext) {
    let mut app = app(cx);
    // Enough tracks to scroll past the 300 px view.
    for _ in 0..8 {
        editing::new_track(&mut app.session, &mut app.ui.edit);
    }
    let n = app.session.project.tracks.len();
    assert!(n as f32 * sz::LANE_H > 300.0 - sz::RULER_TRACKS_H);
    // Scroll down one lane with the wheel; it stops at the last lane.
    tracks::scroll_by(&mut app, 0.0, -sz::LANE_H, false, false);
    assert_eq!(app.ui.tracks_scroll_y, sz::LANE_H);
    tracks::scroll_by(&mut app, 0.0, -100_000.0, false, false);
    let max = n as f32 * sz::LANE_H - (300.0 - sz::RULER_TRACKS_H);
    assert_eq!(app.ui.tracks_scroll_y, max, "stops at the last lane");
    tracks::scroll_by(&mut app, 0.0, 100_000.0, false, false);
    assert_eq!(app.ui.tracks_scroll_y, 0.0);

    // Three lanes down: the top visible lane is track 4, a new empty one.
    tracks::scroll_by(&mut app, 0.0, -3.0 * sz::LANE_H, false, false);
    let at = point(
        px(TRACKS_ORIGIN.0 + 20.0),
        px(TRACKS_ORIGIN.1 + sz::RULER_TRACKS_H + 10.0),
    );
    tracks::pointer_down(&mut app, &down(at, Modifiers::default(), 1));
    tracks::pointer_up(&mut app, at);
    let fourth = app.session.project.tracks[3].id;
    assert_eq!(app.ui.edit.track, Some(fourth), "the lane drawn there");

    // Scrolled a bar to the right, the Pencil draws in bar 2, not bar 1.
    let bar = app.session.project.ticks_per_bar();
    let beats = bar as f32 / app.session.project.ticks_per_beat() as f32;
    let one_bar = beats * app.ui.tracks_beat_w;
    tracks::scroll_by(&mut app, 0.0, -one_bar, false, true);
    app.ui.edit.tracks_tool = Tool::Pencil;
    let at = point(px(TRACKS_ORIGIN.0 + 2.0), at.y);
    tracks::pointer_down(&mut app, &down(at, Modifiers::default(), 1));
    tracks::pointer_up(&mut app, at);
    let made = app.session.project.track(fourth).unwrap().regions.clone();
    assert_eq!(made.len(), 1, "drawn on the fourth track");
    assert_eq!(made[0].start, bar, "in bar 2");
}

/// Review: the wheel does not scroll the lanes under a region being dragged,
/// which would drop it on another track than the one under the pointer.
#[gpui::test]
fn the_wheel_waits_for_a_region_drag(cx: &mut TestAppContext) {
    let mut app = app(cx);
    for _ in 0..8 {
        editing::new_track(&mut app.session, &mut app.ui.edit);
    }
    let start = point(
        px(TRACKS_ORIGIN.0 + 20.0),
        px(TRACKS_ORIGIN.1 + sz::RULER_TRACKS_H + 20.0),
    );
    tracks::pointer_down(&mut app, &down(start, Modifiers::default(), 1));
    assert!(matches!(
        app.ui.drag,
        Some(crate::shell::Drag::MoveRegions { .. })
    ));
    tracks::scroll_by(&mut app, 0.0, -sz::LANE_H, false, false);
    tracks::scroll_by(&mut app, 0.0, -100.0, false, true);
    assert_eq!((app.ui.tracks_scroll_x, app.ui.tracks_scroll_y), (0.0, 0.0));
    tracks::pointer_up(&mut app, start);
    tracks::scroll_by(&mut app, 0.0, -sz::LANE_H, false, false);
    assert_eq!(app.ui.tracks_scroll_y, sz::LANE_H, "scrolls again after");
}

/// A replaced project starts at bar 1 and its first track, wherever the last
/// one was scrolled to.
#[gpui::test]
fn a_new_project_resets_the_tracks_scroll(cx: &mut TestAppContext) {
    let mut app = app(cx);
    app.ui.tracks_scroll_x = 5_000.0;
    app.ui.tracks_scroll_y = 200.0;
    app.after_project_replaced();
    assert_eq!((app.ui.tracks_scroll_x, app.ui.tracks_scroll_y), (0.0, 0.0));
}

#[gpui::test]
fn dragging_a_region_to_the_next_track_moves_it(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let r = app.session.project.tracks[0].regions[0].clone();
    let bar = app.session.project.ticks_per_bar();
    let tick_w = app.ui.tracks_beat_w / app.session.project.ticks_per_beat() as f32;
    let start = point(
        px(TRACKS_ORIGIN.0 + 20.0),
        px(TRACKS_ORIGIN.1 + sz::RULER_TRACKS_H + 20.0),
    );
    tracks::pointer_down(&mut app, &down(start, Modifiers::default(), 1));
    assert!(app.ui.edit.regions.contains(&r.id));
    tracks::pointer_move(
        &mut app,
        &drag(point(
            start.x + px(bar as f32 * tick_w),
            start.y + px(sz::LANE_H),
        )),
    );
    tracks::pointer_up(&mut app, start);
    let p = &app.session.project;
    assert!(p.tracks[0].region(r.id).is_none(), "left track 1");
    let moved = p.tracks[1].region(r.id).expect("now on track 2");
    assert_eq!(moved.start, bar, "one bar later, snapped");
    assert_eq!(moved.notes, r.notes, "notes travel with the region");
    app.session.undo();
    assert!(app.session.project.tracks[0].region(r.id).is_some());
}

#[gpui::test]
fn option_drag_copies_a_region(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let bar = app.session.project.ticks_per_bar();
    let len = app.session.project.tracks[0].regions[0].len;
    let tick_w = app.ui.tracks_beat_w / app.session.project.ticks_per_beat() as f32;
    let start = point(
        px(TRACKS_ORIGIN.0 + 20.0),
        px(TRACKS_ORIGIN.1 + sz::RULER_TRACKS_H + 20.0),
    );
    let alt = Modifiers {
        alt: true,
        ..Default::default()
    };
    tracks::pointer_down(&mut app, &down(start, alt, 1));
    tracks::pointer_move(
        &mut app,
        &drag(point(start.x + px(len as f32 * tick_w), start.y)),
    );
    tracks::pointer_up(&mut app, start);
    let regions = &app.session.project.tracks[0].regions;
    assert_eq!(regions.len(), 2, "original stays, copy added");
    assert_eq!(regions[1].start, len.div_ceil(bar) * bar);
    assert_ne!(
        regions[0].notes[0].id, regions[1].notes[0].id,
        "copies get fresh ids"
    );
    assert_eq!(app.session.history.undo_label(), Some("Copy Region"));
}

#[gpui::test]
fn scissors_split_and_join_put_it_back(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let r = app.session.project.tracks[0].regions[0].clone();
    let tick_w = app.ui.tracks_beat_w / app.session.project.ticks_per_beat() as f32;
    app.ui.edit.tracks_tool = Tool::Scissors;
    let at = point(
        px(TRACKS_ORIGIN.0 + 2.0 * 1920.0 * tick_w),
        px(TRACKS_ORIGIN.1 + sz::RULER_TRACKS_H + 20.0),
    );
    tracks::pointer_down(&mut app, &down(at, Modifiers::default(), 1));
    tracks::pointer_up(&mut app, at);
    assert_eq!(app.session.project.tracks[0].regions.len(), 2);
    assert_eq!(app.session.project.tracks[0].regions[1].start, 2 * 1920);
    crate::editing::join(&mut app.session, &mut app.ui.edit);
    let joined = &app.session.project.tracks[0].regions;
    assert_eq!(joined.len(), 1);
    let keys = |r: &surf_core::project::Region| {
        r.notes.iter().map(|n| (n.start, n.key)).collect::<Vec<_>>()
    };
    assert_eq!(keys(&joined[0]), keys(&r));
}

#[gpui::test]
fn pasted_notes_land_one_grid_step_after_the_copied_ones(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let region = &app.session.project.tracks[0].regions[0];
    let picked: Vec<_> = region.notes.iter().skip(4).take(3).cloned().collect();
    let count = region.notes.len();
    app.ui.edit.focus = Focus::Roll;
    app.ui.edit.notes = picked.iter().map(|n| n.id).collect();
    editing::copy(&mut app.session, &mut app.ui.edit);
    // The playhead doesn't matter for notes.
    let far = app.session.project.tick_to_sec(5000);
    set_playhead(&mut app, far);
    let grid = app.ui.edit.roll_snap.ticks(&app.session.project);

    for step in 1..=2 {
        editing::paste(&mut app.session, &mut app.ui.edit);
        let notes = &app.session.project.tracks[0].regions[0].notes;
        assert_eq!(notes.len(), count + 3 * step as usize);
        assert_eq!(app.ui.edit.notes.len(), 3, "the pasted notes are selected");
        for n in &picked {
            let pasted = notes
                .iter()
                .find(|m| {
                    app.ui.edit.notes.contains(&m.id)
                        && m.key == n.key
                        && m.start == n.start + step * grid
                })
                .expect("a copy one step further on per paste");
            assert_ne!(pasted.id, n.id, "copies get fresh ids");
        }
    }
    assert_eq!(app.session.history.undo_label(), Some("Paste"));
    app.session.undo();
    app.session.undo();
    assert_eq!(app.session.project.tracks[0].regions[0].notes.len(), count);
}

#[gpui::test]
fn cut_notes_paste_back_where_they_were(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let before = app.session.project.clone();
    let n = first_note(&app);
    app.ui.edit.focus = Focus::Roll;
    app.ui.edit.notes = [n.id].into();
    editing::cut(&mut app.session, &mut app.ui.edit);
    let region = &app.session.project.tracks[0].regions[0];
    assert!(region.note(n.id).is_none());
    assert_eq!(app.session.history.undo_label(), Some("Cut"));

    editing::paste(&mut app.session, &mut app.ui.edit);
    let region = &app.session.project.tracks[0].regions[0];
    let back: Vec<_> = region
        .notes
        .iter()
        .map(|m| (m.key, m.start, m.len, m.velocity))
        .collect();
    let orig: Vec<_> = before.tracks[0].regions[0]
        .notes
        .iter()
        .map(|m| (m.key, m.start, m.len, m.velocity))
        .collect();
    assert_eq!(back, orig, "cut then paste puts the note back");
    app.session.undo();
    app.session.undo();
    assert_eq!(app.session.project.tracks, before.tracks);
}

#[gpui::test]
fn pasting_regions_keeps_their_track_layout(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let p = &app.session.project;
    let (a, b) = (
        p.tracks[0].regions[0].clone(),
        p.tracks[1].regions[0].clone(),
    );
    app.ui.edit.focus = Focus::Tracks;
    app.ui.edit.regions = [a.id, b.id].into();
    editing::copy(&mut app.session, &mut app.ui.edit);

    let end = app.session.project.end();
    app.ui.edit.track = Some(app.session.project.tracks[0].id);
    let at = app.session.project.tick_to_sec(end);
    set_playhead(&mut app, at);
    editing::paste(&mut app.session, &mut app.ui.edit);

    let p = &app.session.project;
    let bar = p.ticks_per_bar();
    let at = end / bar * bar;
    let first = a.start.min(b.start);
    let copy_a = p.tracks[0]
        .regions
        .iter()
        .find(|r| r.start == at + a.start - first);
    let copy_b = p.tracks[1]
        .regions
        .iter()
        .find(|r| r.start == at + b.start - first);
    let (copy_a, copy_b) = (
        copy_a.expect("copy on track 1"),
        copy_b.expect("copy on track 2"),
    );
    assert_ne!(copy_a.id, a.id);
    assert_eq!(copy_a.notes.len(), a.notes.len());
    assert_eq!(copy_b.notes.len(), b.notes.len());
    assert_eq!(app.ui.edit.regions, [copy_a.id, copy_b.id].into());
}

/// A real window with the menu bindings, focused, with two tracks.
fn window(cx: &mut TestAppContext) -> (gpui::Entity<SurfApp>, &mut gpui::VisualTestContext) {
    cx.update(crate::menu::init);
    let (view, vcx) = cx.add_window_view(|window, cx| {
        let focus = cx.focus_handle();
        window.focus(&focus);
        let mut song = Song::demo();
        for n in song.notes.iter_mut().filter(|n| n.key < 55) {
            n.channel = 1;
        }
        let mut session = Session::new();
        session.set_project(Project::from_song(&song));
        let mut app = SurfApp::with_session(session, focus);
        app.ui.edit.reconcile(&app.session.project);
        app
    });
    vcx.run_until_parked();
    (view, vcx)
}

/// A shortcut runs its menu action once: ⌘N-style chords and bare letters
/// alike go through the action, not also through the old key handler.
#[gpui::test]
fn shortcuts_run_their_menu_action_once(cx: &mut TestAppContext) {
    let (view, vcx) = window(cx);
    let tracks = |vcx: &mut gpui::VisualTestContext| {
        view.read_with(vcx, |a, _| a.session.project.tracks.len())
    };
    let n = tracks(vcx);
    vcx.simulate_keystrokes("secondary-alt-n");
    assert_eq!(tracks(vcx), n + 1, "New Track once");
    vcx.simulate_keystrokes("secondary-z");
    assert_eq!(tracks(vcx), n, "one undo undoes it");
    vcx.simulate_keystrokes("secondary-shift-z");
    assert_eq!(tracks(vcx), n + 1);

    let shown = view.read_with(vcx, |a, _| a.ui.show_inspector);
    vcx.simulate_keystrokes("i");
    assert_eq!(view.read_with(vcx, |a, _| a.ui.show_inspector), !shown);
}

/// With Musical Typing on, letters that are shortcuts play notes instead.
#[gpui::test]
fn musical_typing_letters_are_notes_not_shortcuts(cx: &mut TestAppContext) {
    let (view, vcx) = window(cx);
    vcx.simulate_keystrokes("secondary-k");
    assert!(view.read_with(vcx, |a, _| a.ui.musical_typing));
    let editor = view.read_with(vcx, |a, _| a.ui.show_editor);
    // E is D#3 in Musical Typing, and Toggle Editor otherwise.
    vcx.simulate_keystrokes("e");
    view.read_with(vcx, |a, _| {
        assert_eq!(a.ui.show_editor, editor, "E did not toggle the editor");
        assert!(a.ui.typing_keys.contains_key("e"), "E is a held note");
    });
    // ⌘ chords still work while typing.
    vcx.simulate_keystrokes("secondary-k");
    assert!(!view.read_with(vcx, |a, _| a.ui.musical_typing));
    vcx.simulate_keystrokes("e");
    assert_eq!(view.read_with(vcx, |a, _| a.ui.show_editor), !editor);
}

fn key(key: &str, shift: bool) -> gpui::Keystroke {
    gpui::Keystroke {
        modifiers: Modifiers {
            shift,
            ..Default::default()
        },
        key: key.into(),
        key_char: None,
    }
}

fn press(vcx: &mut gpui::VisualTestContext, k: &str, shift: bool) {
    vcx.simulate_event(gpui::KeyDownEvent {
        keystroke: key(k, shift),
        is_held: false,
    });
}

fn release(vcx: &mut gpui::VisualTestContext, k: &str) {
    vcx.simulate_event(gpui::KeyUpEvent {
        keystroke: key(k, false),
    });
}

/// Review M20: Shift is a modifier (Shift-click, ⇧⌘S), never the sustain pedal.
#[gpui::test]
fn shift_is_not_the_sustain_pedal(cx: &mut TestAppContext) {
    let (view, vcx) = window(cx);
    press(vcx, "shift", true);
    assert!(!view.read_with(vcx, |a, _| a.session.sustain), "Shift down");
    // A pedal held on a keyboard is not lifted by letting go of Shift.
    view.update(vcx, |a, _| {
        a.session.handle_live(
            surf_midi::LiveEvent::Sustain(127),
            std::time::Instant::now(),
            true,
        )
    });
    release(vcx, "shift");
    assert!(
        view.read_with(vcx, |a, _| a.session.sustain),
        "hardware pedal kept"
    );
}

/// Musical Typing's pedal is Tab: down while held, and lifting it lifts only the
/// pedal it put down.
#[gpui::test]
fn tab_is_the_musical_typing_pedal(cx: &mut TestAppContext) {
    let (view, vcx) = window(cx);
    vcx.simulate_keystrokes("secondary-k");
    press(vcx, "tab", false);
    assert!(view.read_with(vcx, |a, _| a.session.sustain), "Tab down");
    release(vcx, "tab");
    assert!(!view.read_with(vcx, |a, _| a.session.sustain), "Tab up");
    // A hardware pedal already down: Tab neither takes it over nor lifts it.
    view.update(vcx, |a, _| {
        a.session.handle_live(
            surf_midi::LiveEvent::Sustain(127),
            std::time::Instant::now(),
            true,
        )
    });
    press(vcx, "tab", false);
    release(vcx, "tab");
    assert!(
        view.read_with(vcx, |a, _| a.session.sustain),
        "hardware pedal kept"
    );
    // Tab first, then the hardware pedal: letting go of Tab keeps the pedal.
    let hw = |vcx: &mut gpui::VisualTestContext, down: bool| {
        view.update(vcx, |a, _| {
            a.session.handle_live(
                surf_midi::LiveEvent::Sustain(if down { 127 } else { 0 }),
                std::time::Instant::now(),
                true,
            )
        })
    };
    hw(vcx, false);
    press(vcx, "tab", false);
    hw(vcx, true);
    release(vcx, "tab");
    assert!(
        view.read_with(vcx, |a, _| a.session.sustain),
        "pedal still held"
    );
    hw(vcx, false);
    assert!(!view.read_with(vcx, |a, _| a.session.sustain), "both up");
}

/// Review M21: with Musical Typing on (recording turns it on), R still stops
/// recording and the transport keys still work.
#[gpui::test]
fn transport_keys_work_while_typing(cx: &mut TestAppContext) {
    let (view, vcx) = window(cx);
    vcx.simulate_keystrokes("secondary-k");
    assert!(view.read_with(vcx, |a, _| a.ui.musical_typing));
    vcx.simulate_keystrokes("r");
    assert!(
        view.read_with(vcx, |a, _| a.session.is_recording()),
        "R starts"
    );
    vcx.simulate_keystrokes("r");
    assert!(
        !view.read_with(vcx, |a, _| a.session.is_recording()),
        "R stops"
    );
    // Other letters stay notes: M plays nothing, mutes nothing.
    let muted = view.read_with(vcx, |a, _| a.session.project.tracks[0].mute);
    vcx.simulate_keystrokes("m");
    assert_eq!(
        view.read_with(vcx, |a, _| a.session.project.tracks[0].mute),
        muted
    );
}

/// The in-window menu bar is built from the same menus macOS gets, and its
/// items carry the shortcut from the keymap.
#[gpui::test]
fn the_in_window_menu_bar_mirrors_the_native_one(cx: &mut TestAppContext) {
    let (view, vcx) = window(cx);
    let menus = view.read_with(vcx, |a, _| a.ui.menus.clone());
    let names: Vec<String> = menus.iter().map(|m| m.name.to_string()).collect();
    assert_eq!(
        names,
        vec![
            "Surf", "File", "Edit", "Track", "Navigate", "View", "Window"
        ]
    );

    // Every command in the menus has a handler, so none of them is dead.
    let actions: Vec<Box<dyn gpui::Action>> = menus
        .iter()
        .flat_map(|m| &m.items)
        .filter_map(|item| match item {
            gpui::OwnedMenuItem::Action { action, .. } => Some(action.boxed_clone()),
            _ => None,
        })
        .collect();
    assert!(actions.len() > 30);
    for action in &actions {
        assert!(
            vcx.update(|window, cx| window.is_action_available(action.as_ref(), cx)),
            "{} has no handler",
            action.name()
        );
    }

    // Items show the shortcut the keymap holds, and nothing when an item
    // has none (not the action's name, which GPUI falls back to).
    let mut shortcut = |action: &dyn gpui::Action| {
        vcx.update(|window, _| crate::views::menu_bar::shortcut(action, window))
    };
    let save = shortcut(&crate::menu::SaveProject);
    assert!(
        save.to_lowercase().ends_with('s'),
        "Save shortcut: {save:?}"
    );
    assert_eq!(shortcut(&crate::menu::OpenEventList), "");

    // The bar draws, with a menu open, and Escape closes it.
    view.update(vcx, |app, cx| {
        app.ui.menu_open = Some(1);
        cx.notify();
    });
    vcx.run_until_parked();
    vcx.simulate_keystrokes("escape");
    assert_eq!(view.read_with(vcx, |a, _| a.ui.menu_open), None);
}

/// View items are checked for what's on screen; non-toggles have no check.
#[gpui::test]
fn view_menu_checks_follow_what_is_shown(cx: &mut TestAppContext) {
    use crate::menu::{self, checked};
    use crate::shell::{EditorTab, MainView};
    let (view, vcx) = window(cx);
    let state = |vcx: &mut gpui::VisualTestContext, action: &dyn gpui::Action| {
        view.read_with(vcx, |a, _| checked(action, &a.ui, a.session.engine.playing))
    };
    // Defaults from the design: Inspector open, Library closed, Piano Roll.
    assert_eq!(state(vcx, &menu::ToggleInspector), Some(true));
    assert_eq!(state(vcx, &menu::ToggleLibrary), Some(false));
    assert_eq!(state(vcx, &menu::OpenPianoRoll), Some(true));
    assert_eq!(state(vcx, &menu::OpenMixer), Some(false));
    assert_eq!(state(vcx, &menu::ViewTracks), Some(true));
    assert_eq!(state(vcx, &menu::SaveProject), None, "not a toggle");

    // Toggling through the shortcut flips the check.
    vcx.simulate_keystrokes("y");
    assert_eq!(state(vcx, &menu::ToggleLibrary), Some(true));
    // Opening the Mixer moves the tab check off Piano Roll.
    view.update(vcx, |a, _| a.open_tab(EditorTab::Mixer, false));
    assert_eq!(state(vcx, &menu::OpenMixer), Some(true));
    assert_eq!(state(vcx, &menu::OpenPianoRoll), Some(false));
    // A closed editor checks no tab.
    view.update(vcx, |a, _| a.ui.show_editor = false);
    assert_eq!(state(vcx, &menu::OpenMixer), Some(false));
    view.update(vcx, |a, _| a.ui.main = MainView::Perform);
    assert_eq!(state(vcx, &menu::ViewPerform), Some(true));
    assert_eq!(state(vcx, &menu::ViewTracks), Some(false));
}

/// Review: dragging a note during playback must not audition it. The
/// audition shares the playing note's voice, so its note-off on release
/// would cut that note. Stopped, the drag still auditions.
#[gpui::test]
fn dragging_a_note_auditions_only_when_stopped(cx: &mut TestAppContext) {
    let drag_once = |app: &mut SurfApp| {
        let n = first_note(app);
        let start = roll_pos(app, n.start, n.key, 6.0);
        piano_roll::pointer_down(app, &down(start, Modifiers::default(), 1));
        let heard = app.ui.mouse_key;
        piano_roll::pointer_move(
            app,
            &drag(point(start.x, start.y - px(2.0 * sz::ROLL_ROW_H))),
        );
        let heard_moving = app.ui.mouse_key;
        piano_roll::pointer_up(app);
        (heard, heard_moving)
    };

    let mut stopped = app(cx);
    let (down_key, move_key) = drag_once(&mut stopped);
    assert!(
        down_key.is_some() && move_key.is_some(),
        "stopped: auditioned"
    );

    let mut playing = app(cx);
    playing.session.engine.playing = true;
    let (down_key, move_key) = drag_once(&mut playing);
    assert_eq!((down_key, move_key), (None, None), "playing: no audition");
    assert_eq!(playing.session.history.undo_label(), Some("Move Notes"));
}

#[gpui::test]
fn sustain_lane_draw_drag_delete_and_undo(cx: &mut TestAppContext) {
    use crate::editing::RollLane;
    use surf_core::song::CC_SUSTAIN;

    let mut app = app(cx);
    assert_eq!(app.ui.edit.roll_lane, RollLane::Velocity);

    // Clicking the bottom-lane header flips between Velocity and Sustain.
    let header_pt = point(
        px(ROLL_ORIGIN.0 + sz::ROLL_KEYS_W * 0.5),
        px(ROLL_ORIGIN.1 + 300.0 - sz::ROLL_VELOCITY_H * 0.5),
    );
    piano_roll::pointer_down(&mut app, &down(header_pt, Modifiers::default(), 1));
    piano_roll::pointer_up(&mut app);
    assert_eq!(app.ui.edit.roll_lane, RollLane::Sustain);

    let tick_w = app.ui.roll_beat_w / app.session.project.ticks_per_beat() as f32;
    let lane_top = ROLL_ORIGIN.1 + 300.0 - sz::ROLL_VELOCITY_H + 8.0;
    let lane_bot = ROLL_ORIGIN.1 + 300.0 - 4.0;
    let lane_mid = (lane_top + lane_bot) * 0.5;
    let x_for = |tick: u64| ROLL_ORIGIN.0 + sz::ROLL_KEYS_W + tick as f32 * tick_w;

    // Pencil click near the top adds a full sustain-down point at beat 1 (tick 480).
    app.ui.edit.roll_tool = Tool::Pencil;
    let p_down = point(px(x_for(480)), px(lane_top));
    piano_roll::pointer_down(&mut app, &down(p_down, Modifiers::default(), 1));
    piano_roll::pointer_up(&mut app);

    let controls = &app.session.project.tracks[0].regions[0].controls;
    assert_eq!(controls.len(), 1);
    assert_eq!(controls[0].controller, CC_SUSTAIN);
    assert_eq!(controls[0].tick, 480);
    assert_eq!(controls[0].value, 127);
    let first_id = controls[0].id;

    // Double-click near the bottom adds a sustain-up (0) point at beat 2 (tick 960).
    app.ui.edit.roll_tool = Tool::Pointer;
    let p_up = point(px(x_for(960)), px(lane_bot));
    piano_roll::pointer_down(&mut app, &down(p_up, Modifiers::default(), 2));
    piano_roll::pointer_up(&mut app);
    assert_eq!(app.session.project.tracks[0].regions[0].controls.len(), 2);

    // Drag the first point right by one beat (480 -> 960) and down to half-pedal (~64).
    piano_roll::pointer_down(&mut app, &down(p_down, Modifiers::default(), 1));
    piano_roll::pointer_move(&mut app, &drag(point(px(x_for(960)), px(lane_mid))));
    piano_roll::pointer_up(&mut app);
    assert_eq!(app.session.history.undo_label(), Some("Edit Sustain"));
    let moved = app.session.project.tracks[0].regions[0]
        .control(first_id)
        .expect("moved control still exists");
    assert_eq!(moved.tick, 960);
    assert!(
        (55..=72).contains(&moved.value),
        "expected half-pedal value, got {}",
        moved.value
    );

    // One undo restores both tick and value atomically.
    app.session.undo();
    let restored = app.session.project.tracks[0].regions[0]
        .control(first_id)
        .expect("restored control");
    assert_eq!((restored.tick, restored.value), (480, 127));

    // Delete removes the selected sustain point, and undo brings it back.
    app.ui.edit.focus = Focus::Roll;
    app.ui.edit.notes.clear();
    app.ui.edit.controls = [first_id].into();
    editing::delete(&mut app.session, &mut app.ui.edit);
    assert!(
        app.session.project.tracks[0].regions[0]
            .control(first_id)
            .is_none()
    );
    app.session.undo();
    assert!(
        app.session.project.tracks[0].regions[0]
            .control(first_id)
            .is_some()
    );
}

#[gpui::test]
fn pencil_drag_sustain_is_single_undo_step_and_cancel_removes_it(cx: &mut TestAppContext) {
    use crate::editing::RollLane;

    let mut app = app(cx);
    app.ui.edit.roll_lane = RollLane::Sustain;
    app.ui.edit.roll_tool = Tool::Pencil;

    let tick_w = app.ui.roll_beat_w / app.session.project.ticks_per_beat() as f32;
    let lane_top = ROLL_ORIGIN.1 + 300.0 - sz::ROLL_VELOCITY_H + 8.0;
    let lane_bot = ROLL_ORIGIN.1 + 300.0 - 4.0;
    let lane_mid = (lane_top + lane_bot) * 0.5;
    let x_for = |tick: u64| ROLL_ORIGIN.0 + sz::ROLL_KEYS_W + tick as f32 * tick_w;

    // Pencil down at beat 1 (127), drag to beat 2 (half-pedal), release.
    let p_start = point(px(x_for(480)), px(lane_top));
    let p_end = point(px(x_for(960)), px(lane_mid));
    piano_roll::pointer_down(&mut app, &down(p_start, Modifiers::default(), 1));
    piano_roll::pointer_move(&mut app, &drag(p_end));
    piano_roll::pointer_up(&mut app);

    let controls = &app.session.project.tracks[0].regions[0].controls;
    assert_eq!(controls.len(), 1);
    assert_eq!(controls[0].tick, 960);
    assert!((55..=72).contains(&controls[0].value));
    assert_eq!(app.session.history.undo_label(), Some("Add Sustain"));

    // A single undo removes the pencil-added-and-dragged point completely.
    app.session.undo();
    assert!(
        app.session.project.tracks[0].regions[0].controls.is_empty(),
        "one undo should remove a pencil-dragged sustain point"
    );

    // Cancelling a pencil add+drag restores the pre-drag state (no point left behind).
    piano_roll::pointer_down(&mut app, &down(p_start, Modifiers::default(), 1));
    piano_roll::pointer_move(&mut app, &drag(p_end));
    assert_eq!(app.session.project.tracks[0].regions[0].controls.len(), 1);
    app.ui.drag = None;
    app.session.history.cancel(&mut app.session.project);
    app.ui.edit.reconcile(&app.session.project);
    assert!(
        app.session.project.tracks[0].regions[0].controls.is_empty(),
        "cancelling a pencil drag must discard the newly added sustain point"
    );
    assert!(app.ui.edit.controls.is_empty());
}

#[gpui::test]
fn delete_never_removes_hidden_sustain_points(cx: &mut TestAppContext) {
    use crate::editing::RollLane;
    use surf_core::project::ControlEvent;
    use surf_core::song::CC_SUSTAIN;

    let mut app = app(cx);
    let region = app.session.project.tracks[0].regions[0].id;
    let cid = app.session.project.alloc();
    app.session.apply(
        "Add Sustain",
        surf_core::edit::Edit::AddControls {
            region,
            controls: vec![ControlEvent {
                id: cid,
                controller: CC_SUSTAIN,
                value: 127,
                tick: 480,
            }],
        },
    );

    // Select the sustain point while on the Sustain lane, then switch back to
    // Velocity via the lane header: control selection must be cleared and
    // Delete must not touch the hidden sustain point.
    app.ui.edit.focus = Focus::Roll;
    app.ui.edit.roll_lane = RollLane::Sustain;
    app.ui.edit.controls = [cid].into();
    let header_pt = point(
        px(ROLL_ORIGIN.0 + sz::ROLL_KEYS_W * 0.5),
        px(ROLL_ORIGIN.1 + 300.0 - sz::ROLL_VELOCITY_H * 0.5),
    );
    piano_roll::pointer_down(&mut app, &down(header_pt, Modifiers::default(), 1));
    piano_roll::pointer_up(&mut app);
    assert_eq!(app.ui.edit.roll_lane, RollLane::Velocity);
    assert!(app.ui.edit.controls.is_empty());

    // Even if controls were populated while on Velocity, Delete refuses to
    // delete hidden sustain points.
    app.ui.edit.controls = [cid].into();
    editing::delete(&mut app.session, &mut app.ui.edit);
    assert!(
        app.session.project.tracks[0].regions[0]
            .control(cid)
            .is_some(),
        "hidden sustain point must not be deleted while on Velocity lane"
    );

    // Selecting notes in the grid or via select_all also clears sustain selection.
    app.ui.edit.roll_lane = RollLane::Sustain;
    app.ui.edit.controls = [cid].into();
    editing::select_all(&app.session, &mut app.ui.edit);
    assert!(app.ui.edit.controls.is_empty());

    app.ui.edit.controls = [cid].into();
    let n = first_note(&app);
    let note_pt = roll_pos(&app, n.start, n.key, 6.0);
    piano_roll::pointer_down(&mut app, &down(note_pt, Modifiers::default(), 1));
    piano_roll::pointer_up(&mut app);
    assert!(app.ui.edit.controls.is_empty());
    // Pressing Delete removes the note, and pressing Delete a second time does
    // not touch the sustain point.
    editing::delete(&mut app.session, &mut app.ui.edit);
    editing::delete(&mut app.session, &mut app.ui.edit);
    assert!(
        app.session.project.tracks[0].regions[0]
            .control(cid)
            .is_some()
    );
}

#[gpui::test]
fn sustain_drag_off_center_keeps_value_and_slop_reverts(cx: &mut TestAppContext) {
    use crate::editing::RollLane;
    use surf_core::project::ControlEvent;
    use surf_core::song::CC_SUSTAIN;

    let mut app = app(cx);
    let region = app.session.project.tracks[0].regions[0].id;
    let cid = app.session.project.alloc();
    app.session.apply(
        "Add Sustain",
        surf_core::edit::Edit::AddControls {
            region,
            controls: vec![ControlEvent {
                id: cid,
                controller: CC_SUSTAIN,
                value: 64,
                tick: 480,
            }],
        },
    );
    app.ui.edit.roll_lane = RollLane::Sustain;
    app.ui.edit.roll_tool = Tool::Pointer;

    // Exact center of handle at (480, 64), then grab 8 px above it (still within
    // the 12 px hit radius) and drag horizontally by 1 beat: value must stay 64.
    let tick_w = app.ui.roll_beat_w / app.session.project.ticks_per_beat() as f32;
    let lane_top = ROLL_ORIGIN.1 + 300.0 - sz::ROLL_VELOCITY_H + 8.0;
    let lane_bot = ROLL_ORIGIN.1 + 300.0 - 4.0;
    let y_64 = lane_bot - (64.0 / 127.0) * (lane_bot - lane_top);
    let x_480 = ROLL_ORIGIN.0 + sz::ROLL_KEYS_W + 480.0 * tick_w;
    let x_960 = ROLL_ORIGIN.0 + sz::ROLL_KEYS_W + 960.0 * tick_w;
    let grab = point(px(x_480), px(y_64 - 8.0));
    let moved = point(px(x_960), px(y_64 - 8.0));

    piano_roll::pointer_down(&mut app, &down(grab, Modifiers::default(), 1));
    piano_roll::pointer_move(&mut app, &drag(moved));
    let c = app.session.project.tracks[0].regions[0]
        .control(cid)
        .unwrap();
    assert_eq!(c.tick, 960);
    assert_eq!(
        c.value, 64,
        "dragging horizontally from an off-center grab must not jump the sustain value"
    );

    // Drag back within DRAG_SLOP and release: position reverts and no extra undo
    // step is committed.
    piano_roll::pointer_move(&mut app, &drag(point(px(x_480 + 1.0), px(y_64 - 8.0))));
    piano_roll::pointer_up(&mut app);
    let c = app.session.project.tracks[0].regions[0]
        .control(cid)
        .unwrap();
    assert_eq!((c.tick, c.value), (480, 64));
    assert_eq!(
        app.session.history.undo_label(),
        Some("Add Sustain"),
        "returning within slop must cancel the drag preview without adding an undo entry"
    );
}

#[gpui::test]
fn global_tempo_lane_add_drag_ramp_delete_and_undo(cx: &mut TestAppContext) {
    use surf_core::song::{MAX_BPM, MIN_BPM, TempoCurve};

    let mut app = app(cx);
    app.ui.show_global_tracks = true;
    app.ui.edit.tracks_tool = Tool::Pointer;
    app.ui.tracks_beat_w = 24.0; // 480 ticks = 24 px, 1920 ticks = 96 px

    let tick_w = app.ui.tracks_beat_w / app.session.project.ticks_per_beat() as f32;
    let lane_top = TRACKS_ORIGIN.1 + sz::RULER_TRACKS_H;
    let tempo_y = |bpm: f64| {
        let pad = 8.0;
        let inner = (sz::TEMPO_LANE_H - pad * 2.0).max(1.0);
        let frac = ((bpm - MIN_BPM) / (MAX_BPM - MIN_BPM)).clamp(0.0, 1.0) as f32;
        lane_top + pad + (1.0 - frac) * inner
    };
    let tempo_x = |tick: u64| TRACKS_ORIGIN.0 + tick as f32 * tick_w;

    // 1. Click empty tempo lane at bar 2 (tick 1920) and drag up to ~160 BPM:
    //    inserts a new point and dragging commits as a single undo step.
    let p0 = point(px(tempo_x(1920)), px(tempo_y(100.0)));
    let p1 = point(px(tempo_x(1920)), px(tempo_y(160.0)));
    tracks::pointer_down(&mut app, &down(p0, Modifiers::default(), 1));
    tracks::pointer_move(&mut app, &drag(p1));
    tracks::pointer_up(&mut app, p1);

    assert_eq!(app.session.project.tempos.len(), 2);
    let added = app.session.project.tempos[1];
    assert_eq!(added.tick, 1920);
    assert!((added.bpm - 160.0).abs() <= 2.0, "got {}", added.bpm);
    assert_eq!(app.ui.selected_tempo, Some(1920));
    assert_eq!(app.session.history.undo_label(), Some("Add Tempo Point"));

    // A single undo removes the added-and-dragged point completely.
    app.session.undo();
    assert_eq!(app.session.project.tempos.len(), 1);
    app.session.redo();
    assert_eq!(app.session.project.tempos.len(), 2);

    // 2. Clicking slightly off-center and jiggling within DRAG_SLOP must not
    //    jump the point's BPM or push an undo entry.
    let before_bpm = app.session.project.tempos[1].bpm;
    let off = point(px(tempo_x(1920) + 2.0), px(tempo_y(before_bpm) + 4.0));
    let jiggle = point(px(tempo_x(1920) + 3.0), px(tempo_y(before_bpm) + 5.0));
    tracks::pointer_down(&mut app, &down(off, Modifiers::default(), 1));
    tracks::pointer_move(&mut app, &drag(jiggle));
    tracks::pointer_up(&mut app, jiggle);
    assert_eq!(app.session.project.tempos[1].bpm, before_bpm);
    assert_eq!(app.session.history.undo_label(), Some("Add Tempo Point"));

    // 2b. Dragging an existing point horizontally from an off-center vertical
    //     grab preserves its exact BPM (no grab-offset jump); dragging purely
    //     vertically preserves an off-grid tick without snapping it.
    use surf_core::song::Tempo;
    editing::set_tempos(
        &mut app.session,
        "Off-Grid Point",
        vec![Tempo::step(0, 120.0), Tempo::step(1957, 132.0)],
    );
    let grab_off = point(px(tempo_x(1957)), px(tempo_y(132.0) + 4.0));
    let horiz_end = point(px(tempo_x(1957) + 480.0 * tick_w), px(tempo_y(132.0) + 4.0));
    tracks::pointer_down(&mut app, &down(grab_off, Modifiers::default(), 1));
    tracks::pointer_move(&mut app, &drag(horiz_end));
    tracks::pointer_up(&mut app, horiz_end);
    assert_eq!(app.session.project.tempos[1].bpm, 132.0);
    assert_eq!(app.session.project.tempos[1].tick, 1957 + 480);
    app.session.undo();

    let vert_start = point(px(tempo_x(1957) + 3.0), px(tempo_y(132.0)));
    let vert_end = point(px(tempo_x(1957) + 3.0), px(tempo_y(132.0) - 10.0));
    tracks::pointer_down(&mut app, &down(vert_start, Modifiers::default(), 1));
    tracks::pointer_move(&mut app, &drag(vert_end));
    tracks::pointer_up(&mut app, vert_end);
    assert_eq!(app.session.project.tempos[1].tick, 1957);
    assert!(app.session.project.tempos[1].bpm > 132.0);
    app.session.undo();
    app.session.undo();

    // 2c. ±5 BPM nudges on imported out-of-range tempos (e.g. 320 or 12 BPM)
    //     clamp only in the direction pressed and never jump backward.
    editing::set_tempos(
        &mut app.session,
        "Extreme Tempos",
        vec![Tempo::step(0, 320.0), Tempo::step(1920, 12.0)],
    );
    tracks::nudge_tempo_bpm(&mut app, 0, 5.0);
    assert_eq!(app.session.project.tempos[0].bpm, 320.0);
    assert_eq!(app.session.history.undo_label(), Some("Extreme Tempos"));
    tracks::nudge_tempo_bpm(&mut app, 0, -5.0);
    assert_eq!(app.session.project.tempos[0].bpm, 315.0);
    tracks::nudge_tempo_bpm(&mut app, 1920, -5.0);
    assert_eq!(app.session.project.tempos[1].bpm, 12.0);
    tracks::nudge_tempo_bpm(&mut app, 1920, 5.0);
    assert_eq!(app.session.project.tempos[1].bpm, 17.0);
    app.session.undo();
    app.session.undo();
    app.session.undo();

    // 2d. Inserting a point inside an active ramp via +Pt inherits the Ramp
    //     curve so endpoint timing is preserved, and switches focus to Tracks
    //     while clearing stale region selection so Delete removes the point.
    editing::set_tempos(
        &mut app.session,
        "Ramp Segment",
        vec![Tempo::ramp(0, 60.0), Tempo::step(1920, 120.0)],
    );
    let end_before = app.session.project.tick_to_sec(1920);
    let first_region = app.session.project.tracks[0].regions[0].id;
    app.ui
        .edit
        .select_region(&app.session.project, first_region, false);
    app.ui.edit.focus = editing::Focus::Roll;
    app.session.seek(app.session.project.tick_to_sec(960));
    tracks::add_tempo_at_playhead(&mut app);
    assert_eq!(app.ui.edit.focus, editing::Focus::Tracks);
    assert!(app.ui.edit.regions.is_empty());
    assert_eq!(app.ui.selected_tempo, Some(960));
    assert_eq!(app.session.project.tempos[1].curve, TempoCurve::Ramp);
    let end_after = app.session.project.tick_to_sec(1920);
    assert!(
        (end_after - end_before).abs() < 1e-6,
        "inserting on ramp changed end time: before={end_before} after={end_after}"
    );

    // 2e. Delete must not remove a tempo point when the Global Tempo lane is
    //     hidden (Perform view or maximized editor), only when it is visible.
    app.ui.main = crate::shell::MainView::Perform;
    app.handle_delete();
    assert_eq!(app.session.project.tempos.len(), 3);
    app.ui.main = crate::shell::MainView::Tracks;
    app.ui.show_editor = true;
    app.ui.editor_max = true;
    app.handle_delete();
    assert_eq!(app.session.project.tempos.len(), 3);
    app.ui.editor_max = false;
    app.handle_delete();
    assert_eq!(app.session.project.tempos.len(), 2);
    assert_eq!(app.session.project.tracks[0].regions.len(), 1);
    app.session.undo();
    app.session.undo();
    app.session.undo();

    // 3. Double-clicking a tempo point toggles Step <-> Ramp.
    let hit_pt = point(px(tempo_x(1920)), px(tempo_y(before_bpm)));
    tracks::pointer_down(&mut app, &down(hit_pt, Modifiers::default(), 2));
    tracks::pointer_up(&mut app, hit_pt);
    assert_eq!(app.session.project.tempos[1].curve, TempoCurve::Ramp);
    app.session.undo();
    assert_eq!(app.session.project.tempos[1].curve, TempoCurve::Step);

    // 4. Dragging tick 0 horizontally keeps it anchored at tick 0 while
    //    updating its BPM.
    let bpm0 = app.session.project.tempos[0].bpm;
    let t0_start = point(px(tempo_x(0)), px(tempo_y(bpm0)));
    let t0_end = point(px(tempo_x(960)), px(tempo_y(90.0)));
    tracks::pointer_down(&mut app, &down(t0_start, Modifiers::default(), 1));
    tracks::pointer_move(&mut app, &drag(t0_end));
    tracks::pointer_up(&mut app, t0_end);
    assert_eq!(app.session.project.tempos[0].tick, 0);
    assert!((app.session.project.tempos[0].bpm - 90.0).abs() <= 2.0);

    // 5. Dragging the second point left past tick 0 clamps strictly at >= 1 so
    //    it never collides with or overwrites tick 0.
    let p2_start = point(px(tempo_x(1920)), px(tempo_y(before_bpm)));
    let p2_left = point(px(tempo_x(0)), px(tempo_y(before_bpm)));
    tracks::pointer_down(&mut app, &down(p2_start, Modifiers::default(), 1));
    tracks::pointer_move(&mut app, &drag(p2_left));
    tracks::pointer_up(&mut app, p2_left);
    assert_eq!(app.session.project.tempos.len(), 2);
    assert_eq!(app.session.project.tempos[0].tick, 0);
    assert!(app.session.project.tempos[1].tick >= 1);
    app.session.undo();

    // 6. Eraser deletes the non-zero tempo point, refuses to delete tick 0,
    //    and undo restores it.
    app.ui.edit.tracks_tool = Tool::Eraser;
    let erase_pt = point(px(tempo_x(1920)), px(tempo_y(before_bpm)));
    tracks::pointer_down(&mut app, &down(erase_pt, Modifiers::default(), 1));
    tracks::pointer_up(&mut app, erase_pt);
    assert_eq!(app.session.project.tempos.len(), 1);
    let erase_zero = point(
        px(tempo_x(0)),
        px(tempo_y(app.session.project.tempos[0].bpm)),
    );
    tracks::pointer_down(&mut app, &down(erase_zero, Modifiers::default(), 1));
    tracks::pointer_up(&mut app, erase_zero);
    assert_eq!(app.session.project.tempos.len(), 1);
    app.session.undo();
    assert_eq!(app.session.project.tempos.len(), 2);

    // 7. Clicking a region below the expanded Global Tempo lane still hits it
    //    at the shifted lane offset (RULER_TRACKS_H + TEMPO_LANE_H).
    app.ui.edit.tracks_tool = Tool::Pointer;
    let r = app.session.project.tracks[0].regions[0].clone();
    let region_pt = point(
        px(TRACKS_ORIGIN.0 + (r.start + 100) as f32 * tick_w),
        px(TRACKS_ORIGIN.1 + sz::RULER_TRACKS_H + sz::TEMPO_LANE_H + sz::LANE_H * 0.5),
    );
    tracks::pointer_down(&mut app, &down(region_pt, Modifiers::default(), 1));
    tracks::pointer_up(&mut app, region_pt);
    assert!(app.ui.edit.regions.contains(&r.id));
    assert_eq!(app.ui.selected_tempo, None);

    // 8. Clicking the empty background below the last track (Hit::Nothing)
    //    clears `selected_tempo` so Delete cannot remove a stale tempo point.
    app.ui.selected_tempo = Some(1920);
    app.ui.edit.regions.clear();
    let bg_y = TRACKS_ORIGIN.1
        + sz::RULER_TRACKS_H
        + sz::TEMPO_LANE_H
        + (app.session.project.tracks.len() as f32 + 1.0) * sz::LANE_H;
    let bg_pt = point(px(TRACKS_ORIGIN.0 + 40.0), px(bg_y));
    tracks::pointer_down(&mut app, &down(bg_pt, Modifiers::default(), 1));
    tracks::pointer_up(&mut app, bg_pt);
    assert_eq!(app.ui.selected_tempo, None);
    app.handle_delete();
    assert_eq!(app.session.project.tempos.len(), 2);

    // 9. With no selected point, `active_tempo_point` never rounds forward
    //    past a tick boundary: just before tick 24 at PPQ 24 (0.494792 s),
    //    the header targets tick 0 (120 BPM), not tick 24 (180 BPM).
    app.session.project.ppq = 24;
    editing::set_tempos(
        &mut app.session,
        "Boundary Tempos",
        vec![Tempo::step(0, 120.0), Tempo::step(24, 180.0)],
    );
    app.ui.selected_tempo = None;
    set_playhead(&mut app, 0.494792);
    let active = tracks::active_tempo_point(&app).expect("active tempo");
    assert_eq!(active.tick, 0);
    tracks::nudge_tempo_bpm(&mut app, active.tick, 5.0);
    assert!((app.session.project.tempos[0].bpm - 125.0).abs() < 1e-6);
    assert!((app.session.project.tempos[1].bpm - 180.0).abs() < 1e-6);
    app.ui.selected_tempo = None;
    let at_24 = app.session.project.tick_to_sec(24);
    set_playhead(&mut app, at_24);
    assert_eq!(tracks::active_tempo_point(&app).map(|t| t.tick), Some(24));

    // Multi-segment boundary at PPQ 480: exact `tick_to_sec(3840)` targets
    // tick 3840 (60 BPM), not the previous segment at tick 1920 (88 BPM).
    app.session.project.ppq = 480;
    editing::set_tempos(
        &mut app.session,
        "Multi-Segment Boundary Tempos",
        vec![
            Tempo::step(0, 60.0),
            Tempo::step(1920, 88.0),
            Tempo::step(3840, 60.0),
        ],
    );
    app.ui.selected_tempo = None;
    let at_3840 = app.session.project.tick_to_sec(3840);
    set_playhead(&mut app, at_3840);
    assert_eq!(tracks::active_tempo_point(&app).map(|t| t.tick), Some(3840));
}

#[gpui::test]
fn roll_inspector_hand_and_voice_switch_focus_to_roll(cx: &mut TestAppContext) {
    use surf_core::song::Hand;

    let mut app = app(cx);
    let rid = app.session.project.tracks[0].regions[0].id;
    let first_note = app.session.project.tracks[0].regions[0].notes[0].id;
    let initial_notes = app.session.project.tracks[0].regions[0].notes.len();
    app.ui.edit.select_region(&app.session.project, rid, false);
    app.ui.edit.notes.clear();
    app.ui.edit.notes.insert(first_note);

    // Hand button switches focus from Tracks -> Roll.
    app.ui.edit.focus = Focus::Tracks;
    crate::views::piano_roll::apply_inspector_hand(&mut app, Some(Hand::Left));
    assert_eq!(app.ui.edit.focus, Focus::Roll);

    // Split button switches focus from Tracks -> Roll.
    app.ui.edit.focus = Focus::Tracks;
    crate::views::piano_roll::apply_inspector_split_hand(&mut app);
    assert_eq!(app.ui.edit.focus, Focus::Roll);

    // Voice button switches focus from Tracks -> Roll, so Delete removes only
    // the selected note rather than the whole selected region.
    app.ui.edit.focus = Focus::Tracks;
    crate::views::piano_roll::apply_inspector_voice(&mut app, 2);
    assert_eq!(app.ui.edit.focus, Focus::Roll);

    app.handle_delete();
    assert_eq!(
        app.session.project.tracks[0].regions.len(),
        1,
        "Delete after Piano Roll inspector edit must not remove the region"
    );
    assert_eq!(
        app.session.project.tracks[0].regions[0].notes.len(),
        initial_notes - 1
    );
}

#[gpui::test]
fn delete_key_never_removes_hidden_tempo_point(cx: &mut TestAppContext) {
    use surf_core::song::Tempo;

    let (view, vcx) = window(cx);
    view.update(vcx, |a, _| {
        editing::set_tempos(
            &mut a.session,
            "Add Tempo Point",
            vec![Tempo::step(0, 120.0), Tempo::step(1920, 96.0)],
        );
        a.ui.edit.focus = Focus::Tracks;
        a.ui.edit.regions.clear();
        a.ui.selected_tempo = Some(1920);
        a.ui.show_global_tracks = false;
    });
    vcx.simulate_keystrokes("backspace");
    assert_eq!(
        view.read_with(vcx, |a, _| a.session.project.tempos.len()),
        2,
        "collapsed Global Tempo lane must not delete hidden tempo points"
    );

    // Once expanded, Delete removes the selected non-zero tempo point.
    view.update(vcx, |a, _| a.ui.show_global_tracks = true);
    vcx.simulate_keystrokes("backspace");
    assert_eq!(
        view.read_with(vcx, |a, _| a.session.project.tempos.len()),
        1
    );
}

#[gpui::test]
fn variable_tempo_seek_bars_follows_steps_and_ramps(cx: &mut TestAppContext) {
    use surf_core::song::Tempo;

    let mut app = app(cx);
    // Bar 1 (0..1920): 60 -> 120 BPM Ramp; Bar 2+ (1920..): 120 BPM Step.
    editing::set_tempos(
        &mut app.session,
        "Set Ramp",
        vec![Tempo::ramp(0, 60.0), Tempo::step(1920, 120.0)],
    );
    let bar2 = app.session.project.tick_to_sec(1920);
    let bar3 = app.session.project.tick_to_sec(3840);
    // Analytic integral for 4 beats ramping 60 -> 120 BPM is 4 * ln(2) ~= 2.7726 s.
    assert!((bar2 - 4.0 * 2.0f64.ln()).abs() < 1e-4, "bar2={bar2}");
    assert!((bar3 - (bar2 + 2.0)).abs() < 1e-4, "bar3={bar3}");

    set_playhead(&mut app, 0.0);
    app.seek_bars(1.0);
    assert!((app.session.position() - bar2).abs() < 1e-4);

    app.seek_bars(1.0);
    assert!((app.session.position() - bar3).abs() < 1e-4);

    // Rewind within 50 ms of bar 2 jumps back to bar 1; past 50 ms snaps to bar 2.
    set_playhead(&mut app, bar2 + 0.02);
    app.seek_bars(-1.0);
    assert!(app.session.position().abs() < 1e-4);

    set_playhead(&mut app, bar2 + 0.25);
    app.seek_bars(-1.0);
    assert!((app.session.position() - bar2).abs() < 1e-4);
}

#[gpui::test]
fn hand_voice_and_tempo_views_render_without_panicking(cx: &mut TestAppContext) {
    use crate::editing::RollColorMode;
    use crate::shell::{EditorTab, MainView};
    use surf_core::edit::TrackField;
    use surf_core::song::{DEFAULT_HAND_SPLIT_KEY, Hand, Tempo};

    let (view, vcx) = window(cx);
    view.update(vcx, |a, cx| {
        let tid = a.session.project.tracks[0].id;
        editing::set_track(&mut a.session, tid, TrackField::Hand(Some(Hand::Right)));
        editing::split_notes_by_hand(&mut a.session, &a.ui.edit, DEFAULT_HAND_SPLIT_KEY);
        editing::set_note_voice(&mut a.session, &a.ui.edit, 2);
        editing::set_tempos(
            &mut a.session,
            "Set Ramp",
            vec![
                Tempo::ramp(0, 88.0),
                Tempo::step(1920, 128.0),
                Tempo::ramp(3840, 128.0),
                Tempo::step(5760, 76.0),
            ],
        );
        a.ui.show_global_tracks = true;
        a.ui.selected_tempo = Some(1920);
        a.ui.edit.roll_color = RollColorMode::Hand;
        a.ui.track_open = true;
        cx.notify();
    });
    vcx.run_until_parked();

    // Verify track hand, note split hands, and voices were applied cleanly.
    view.read_with(vcx, |a, _| {
        assert_eq!(a.session.project.tracks[0].hand, Some(Hand::Right));
        let r = &a.session.project.tracks[0].regions[0];
        assert!(r.notes.iter().all(|n| n.voice == 2));
        assert!(
            r.notes
                .iter()
                .all(|n| { n.hand == Some(Hand::for_key_at(n.key, DEFAULT_HAND_SPLIT_KEY)) })
        );
    });

    // Event List tab with Hand + V columns renders cleanly.
    view.update(vcx, |a, cx| {
        a.open_tab(EditorTab::EventList, false);
        cx.notify();
    });
    vcx.run_until_parked();

    // Perform view with Hand / Velocity color modes and stage presets renders cleanly.
    view.update(vcx, |a, cx| {
        a.ui.main = MainView::Perform;
        a.session.set_visual_config(|v| {
            v.color_mode = surf_core::visual::VisualColorMode::ByHand;
            v.aspect = surf_core::visual::AspectPreset::Landscape16x9;
            v.theme = surf_core::visual::VisualTheme::Obsidian;
        });
        cx.notify();
    });
    vcx.run_until_parked();

    view.update(vcx, |a, cx| {
        a.session.set_visual_config(|v| {
            v.color_mode = surf_core::visual::VisualColorMode::ByVelocity;
            v.aspect = surf_core::visual::AspectPreset::Portrait9x16;
            v.theme = surf_core::visual::VisualTheme::Aurora;
            v.resolution = surf_core::visual::VideoResolution::Fhd1080;
        });
        cx.notify();
    });
    vcx.run_until_parked();
}

#[gpui::test]
fn perform_stage_and_flat_keyboard_click_and_glissando(cx: &mut TestAppContext) {
    use crate::shell::MainView;
    use crate::stage_preview::fit_aspect_rect;
    use crate::views::perform;
    use surf_visual::{AspectPreset, keyboard_layout, stage_metrics};

    let (view, vcx) = window(cx);
    view.update(vcx, |a, cx| {
        a.ui.main = MainView::Perform;
        a.ui.perform_live_stage = true;
        a.ui.show_editor = false;
        a.session
            .set_visual_config(|v| v.aspect = AspectPreset::Landscape16x9);
        cx.notify();
    });
    vcx.run_until_parked();

    let stage_bounds = view.read_with(vcx, |a, _| a.ui.perform_stage_bounds.get());
    assert!(
        f32::from(stage_bounds.size.width) > 100.0 && f32::from(stage_bounds.size.height) > 100.0,
        "Perform stage bounds should be populated on render: {stage_bounds:?}"
    );

    // Pick C4 (60) and D4 (62) inside the aspect-fitted stage keyboard band.
    let fit = fit_aspect_rect(stage_bounds, AspectPreset::Landscape16x9);
    let fw = f32::from(fit.size.width);
    let fh = f32::from(fit.size.height);
    let (hit_y, key_h) = stage_metrics(
        fw.round() as u32,
        fh.round() as u32,
        AspectPreset::Landscape16x9,
    );
    let keys = keyboard_layout(fw);
    let c4 = &keys[60 - 21];
    let d4 = &keys[62 - 21];
    let y_lower = f32::from(fit.origin.y) + hit_y + key_h * 0.85;
    let p_c4 = point(px(f32::from(fit.origin.x) + c4.x + c4.w * 0.5), px(y_lower));
    let p_d4 = point(px(f32::from(fit.origin.x) + d4.x + d4.w * 0.5), px(y_lower));

    view.update(vcx, |a, _| {
        assert_eq!(perform::key_at(a, p_c4), Some(60));
        assert_eq!(perform::key_at(a, p_d4), Some(62));

        perform::pointer_down(a, p_c4);
        assert_eq!(a.ui.mouse_key, Some(60));
        assert!(
            a.session
                .live_notes
                .iter()
                .any(|n| n.key == 60 && n.end.is_none())
        );

        // Dragging to D4 stops C4 and triggers D4 (glissando).
        assert!(perform::pointer_drag(a, p_d4));
        assert_eq!(a.ui.mouse_key, Some(62));
        assert!(
            !a.session
                .live_notes
                .iter()
                .any(|n| n.key == 60 && n.end.is_none())
        );
        assert!(
            a.session
                .live_notes
                .iter()
                .any(|n| n.key == 62 && n.end.is_none())
        );

        assert!(perform::pointer_up(a));
        assert_eq!(a.ui.mouse_key, None);
        assert!(!a.session.live_notes.iter().any(|n| n.end.is_none()));
    });

    // Switch to Flat mode: stage atlas presentation clears and Flat keyboard click/drag works.
    view.update(vcx, |a, cx| {
        a.ui.perform_live_stage = false;
        cx.notify();
    });
    vcx.run_until_parked();

    view.update(vcx, |a, _| {
        assert!(
            a.ui.stage_preview.current().is_none(),
            "switching to Flat mode must release live stage presentation"
        );
        let bounds = a.ui.perform_stage_bounds.get();
        let flat_y = f32::from(bounds.origin.y) + f32::from(bounds.size.height) - 18.0;
        let flat_keys = keyboard_layout(f32::from(bounds.size.width));
        let fc4 = &flat_keys[60 - 21];
        let fe4 = &flat_keys[64 - 21];
        let fp_c4 = point(
            px(f32::from(bounds.origin.x) + fc4.x + fc4.w * 0.5),
            px(flat_y),
        );
        let fp_e4 = point(
            px(f32::from(bounds.origin.x) + fe4.x + fe4.w * 0.5),
            px(flat_y),
        );

        perform::pointer_down(a, fp_c4);
        assert_eq!(a.ui.mouse_key, Some(60));
        assert!(perform::pointer_drag(a, fp_e4));
        assert_eq!(a.ui.mouse_key, Some(64));
        assert!(perform::pointer_up(a));
        assert_eq!(a.ui.mouse_key, None);
    });
}

#[gpui::test]
fn perform_inspector_stage_fx_and_synced_hand_split(cx: &mut TestAppContext) {
    use crate::shell::MainView;
    use surf_core::project::Note;
    use surf_core::song::Hand;

    let (view, vcx) = window(cx);
    view.update(vcx, |a, cx| {
        a.ui.main = MainView::Perform;
        a.ui.show_inspector = true;
        a.ui.stage_open = true;
        // Put two notes straddling key 64: D4 (62) and E4 (64).
        let tid = a.session.project.tracks[0].id;
        let rid = a.session.project.tracks[0].regions[0].id;
        a.session.project.tracks[0].regions[0].notes.clear();
        a.session.project.tracks[0].regions[0].notes.push(Note {
            id: surf_core::project::Id(1),
            key: 62,
            velocity: 100,
            start: 0,
            len: 480,
            hand: None,
            voice: 0,
        });
        a.session.project.tracks[0].regions[0].notes.push(Note {
            id: surf_core::project::Id(2),
            key: 64,
            velocity: 100,
            start: 480,
            len: 480,
            hand: None,
            voice: 0,
        });
        a.session.project_changed();
        a.ui.edit.select_region(&a.session.project, rid, false);
        a.ui.edit.track = Some(tid);
        cx.notify();
    });
    vcx.run_until_parked();

    view.update(vcx, |a, cx| {
        a.set_hand_split_key(64);
        assert_eq!(a.ui.edit.hand_split_key, 64);
        assert_eq!(a.session.project.visual.hand_split_key, 64);

        // Piano Roll Split honors the synced hand_split_key (64), placing D4 (62) in LH.
        crate::views::piano_roll::apply_inspector_split_hand(a);
        let notes = &a.session.project.tracks[0].regions[0].notes;
        assert_eq!(notes[0].hand, Some(Hand::Left));
        assert_eq!(notes[1].hand, Some(Hand::Right));

        // Undo Split, then Undo Hand Split key change; render re-syncs ui.edit.hand_split_key.
        a.session.undo();
        a.session.undo();
        cx.notify();
    });
    vcx.run_until_parked();

    view.read_with(vcx, |a, _| {
        assert_eq!(a.session.project.visual.hand_split_key, 60);
        assert_eq!(a.ui.edit.hand_split_key, 60);
    });
}

#[gpui::test]
fn ui_settings_apply_and_snapshot_round_trip(cx: &mut TestAppContext) {
    use crate::settings::UiSettings;

    let mut app = app(cx);
    let custom = UiSettings {
        show_library: true,
        show_inspector: false,
        show_toolbar: true,
        show_editor: false,
        editor_h: 340.0,
        show_global_tracks: true,
        perform_live_stage: false,
        metronome: true,
        count_in: true,
        typing_octave: -1,
        hand_split_key: 65,
        ..UiSettings::default()
    };

    app.apply_ui_settings(custom.clone());
    assert_eq!(app.session.project.visual.hand_split_key, 65);
    assert_eq!(app.ui_settings(), custom);

    // Replacing the project with another file's split key updates the editor
    // without clobbering the user's persisted default in settings.json.
    let mut opened = Project::empty();
    opened.visual.hand_split_key = 52;
    app.session.set_project(opened);
    app.after_project_replaced();
    assert_eq!(app.ui.edit.hand_split_key, 52);
    assert_eq!(app.ui_settings().hand_split_key, 65);

    // Explicitly changing the split key updates both current project and default.
    app.set_hand_split_key(67);
    assert_eq!(app.session.project.visual.hand_split_key, 67);
    assert_eq!(app.ui_settings().hand_split_key, 67);

    // Importing a MIDI file inherits the user's saved default hand split key.
    let dir = std::env::temp_dir().join(format!("surf-midi-split-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let midi_path = dir.join("song.mid");
    surf_midi::smf::save(&Song::demo(), &midi_path).unwrap();
    app.open_path_with_defaults(&midi_path);
    assert_eq!(app.session.project.visual.hand_split_key, 67);
    assert_eq!(app.ui.edit.hand_split_key, 67);
    let _ = std::fs::remove_dir_all(&dir);
}

#[gpui::test]
fn perform_keyboard_glissando_allows_reentry_after_dragging_off_keys(cx: &mut TestAppContext) {
    use crate::views::perform;

    let mut app = app(cx);
    app.ui.perform_live_stage = true;
    app.ui.perform_stage_bounds.set(Bounds::new(
        point(px(0.0), px(0.0)),
        size(px(960.0), px(540.0)),
    ));

    // Press a key near the bottom of the stage, drag above the keyboard, then re-enter.
    let on_key_1 = point(px(300.0), px(500.0));
    let above_keys = point(px(300.0), px(120.0));
    let on_key_2 = point(px(520.0), px(500.0));

    perform::pointer_down(&mut app, on_key_1);
    let k1 = app.ui.mouse_key.expect("initial press should hit a key");
    assert!(app.ui.mouse_keyboard_active);

    assert!(perform::pointer_drag(&mut app, above_keys));
    assert_eq!(app.ui.mouse_key, None);
    assert!(app.ui.mouse_keyboard_active);

    assert!(perform::pointer_drag(&mut app, on_key_2));
    let k2 = app
        .ui
        .mouse_key
        .expect("re-entering keyboard while held should play a note");
    assert_ne!(k1, k2);

    assert!(perform::pointer_up(&mut app));
    assert!(!app.ui.mouse_keyboard_active);
    assert_eq!(app.ui.mouse_key, None);
}

#[gpui::test]
fn session_preview_bumps_project_rev_and_live_notes_honor_look_ahead(cx: &mut TestAppContext) {
    let mut app = app(cx);
    let rev0 = app.session.project_rev;
    let rid = app.session.project.tracks[0].regions[0].id;
    let nid = app.session.project.tracks[0].regions[0].notes[0].id;
    app.session.preview(
        "Move Note",
        surf_core::edit::Edit::MoveNotes {
            region: rid,
            notes: vec![nid],
            ticks: 120,
            keys: 0,
        },
    );
    assert!(app.session.project_rev > rev0);

    // Released live notes survive beyond 4s when look_ahead_secs is larger.
    app.session.set_visual_config(|v| v.look_ahead_secs = 6.0);
    let now = std::time::Instant::now();
    app.session.live_notes.push(crate::session::LiveNote {
        id: 1,
        key: 60,
        velocity: 100,
        start: now - std::time::Duration::from_secs(6),
        end: Some(now - std::time::Duration::from_secs(5)),
    });
    app.session.tick();
    assert_eq!(app.session.live_notes.len(), 1);
    assert_eq!(app.session.live_notes[0].key, 60);
}
