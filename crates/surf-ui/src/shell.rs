//! The Logic-style window, as specified in `docs/design/README.md`:
//!
//! ```text
//! control bar   (area toggles · transport · LCD · count-in/metronome · MIDI · CPU)
//! toolbar       (edit commands · planned features · export)
//! [library] [inspector] │ Tracks / Perform
//!                       │ ═══ splitter ═══
//!                       │ editor tabs: Mixer · Piano Roll · Event List · …
//! status bar
//! ```
//!
//! The song is still the old single note list, so it is shown as one track
//! with one region; the multi-track model comes with `surf-core` in a later
//! step. Everything that does not exist yet is drawn in place and dimmed, so
//! later work fills in slots instead of moving the layout.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    AnyElement, Bounds, ClickEvent, Context, FocusHandle, KeyDownEvent, KeyUpEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, Window, div, prelude::*,
    px,
};

use surf_midi::LiveEvent;

use surf_core::project::Id;

use crate::dialogs::Unsaved;
use crate::editing::{self, Editing, Focus};
use crate::menu;
use crate::session::{SaveOutcome, Saved, Session};
use crate::settings::UiSettings;
use crate::stage_preview::{StagePreview, preview_render_size};
use crate::theme::{color, font, size};
use crate::views;

/// The big area above the editor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MainView {
    Tracks,
    Perform,
}

/// How Perform colors falling notes and active keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PerformColorMode {
    #[default]
    Track,
    Hand,
    Velocity,
}

impl PerformColorMode {
    pub const ALL: [Self; 3] = [Self::Track, Self::Hand, Self::Velocity];

    pub fn label(self) -> &'static str {
        match self {
            Self::Track => "Track",
            Self::Hand => "Hand",
            Self::Velocity => "Vel",
        }
    }

    pub fn to_visual(self) -> surf_core::visual::VisualColorMode {
        match self {
            Self::Track => surf_core::visual::VisualColorMode::ByTrack,
            Self::Hand => surf_core::visual::VisualColorMode::ByHand,
            Self::Velocity => surf_core::visual::VisualColorMode::ByVelocity,
        }
    }

    pub fn from_visual(mode: surf_core::visual::VisualColorMode) -> Self {
        match mode {
            surf_core::visual::VisualColorMode::ByTrack => Self::Track,
            surf_core::visual::VisualColorMode::ByHand => Self::Hand,
            surf_core::visual::VisualColorMode::ByVelocity => Self::Velocity,
        }
    }
}

/// Tabs of the bottom editor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EditorTab {
    Mixer,
    PianoRoll,
    EventList,
}

type AfterSave = Box<dyn FnOnce(&mut SurfApp, &mut Context<SurfApp>)>;

/// UI-only state: what is shown and how. Not part of the project file.
pub struct Ui {
    /// What the in-window menu bar draws; see [`menu::owned_menus`].
    pub menus: Vec<gpui::OwnedMenu>,
    /// Open menu in that bar, by index.
    pub menu_open: Option<usize>,
    /// The close was confirmed; let the window go.
    pub closing: bool,
    /// Action waiting for an in-flight async project save to succeed (close,
    /// quit, new/open after "Save" in the unsaved-changes prompt).
    after_save: Option<AfterSave>,
    /// What was last sent to the window, so it is only set on change.
    pub window_title: String,
    pub window_edited: bool,
    pub show_library: bool,
    pub show_inspector: bool,
    pub show_toolbar: bool,
    pub show_editor: bool,
    pub editor_max: bool,
    pub editor_h: f32,
    pub main: MainView,
    pub show_global_tracks: bool,
    /// Selected tempo point in the Global Tempo track, identified by its tick.
    pub selected_tempo: Option<u64>,
    pub tab: EditorTab,
    pub stage_open: bool,
    pub region_open: bool,
    pub track_open: bool,
    /// When true, the Perform view renders the live `surf-visual` GPU concert
    /// stage; when false, it draws the lightweight 2D flat preview.
    pub perform_live_stage: bool,
    /// Off-UI-thread live `surf-visual` stage preview renderer and GPUI atlas
    /// lifecycle manager.
    pub stage_preview: StagePreview,
    /// Tracks-area zoom: pixels per beat.
    pub tracks_beat_w: f32,
    /// Tracks-area scroll, in pixels: right of bar 1, and below the first lane.
    /// The headers follow the vertical one.
    pub tracks_scroll_x: f32,
    pub tracks_scroll_y: f32,
    /// Piano-roll zoom and scroll.
    pub roll_beat_w: f32,
    pub roll_top_key: u8,
    pub roll_scroll_x: f32,
    pub library_query: String,
    /// Expanded General MIDI family in the Library (`0..16` for GM melodic
    /// families, `16` for Drum Kits).
    pub expanded_gm_family: Option<usize>,
    /// Custom SoundFont path whose preset list is expanded in the Library.
    pub expanded_sf2_presets: Option<std::path::PathBuf>,
    pub musical_typing: bool,
    pub typing_octave: i8,
    pub metronome: bool,
    pub count_in: bool,
    /// Computer keys currently held for Musical Typing, and the note each plays.
    pub typing_keys: HashMap<String, u8>,
    /// Splitter drag in progress: (pointer y at start, editor height at start).
    pub splitter_drag: Option<(f32, f32)>,
    /// Which channel-strip fader is being dragged.
    pub fader_drag: Option<&'static str>,
    /// Where each fader was painted last frame, for pointer mapping.
    pub fader_bounds: Rc<RefCell<HashMap<&'static str, Bounds<Pixels>>>>,
    /// Painted bounds of the canvases that handle pointer input.
    pub tracks_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub roll_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub perform_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Aspect-fitted stage rectangle inside Perform when `perform_live_stage`
    /// is active (used for hit-testing the 3D keyboard and sizing previews).
    pub perform_stage_bounds: Rc<Cell<Bounds<Pixels>>>,
    /// Key held down with the mouse on an on-screen keyboard.
    pub mouse_key: Option<u8>,
    /// True while a left-button pointer gesture started on the Perform keyboard
    /// is still held, allowing glissando re-entry after sliding off the keys.
    pub mouse_keyboard_active: bool,
    /// Selection, focus, tools and snap for the editors.
    pub edit: Editing,
    /// Pointer drag in the Tracks area or Piano Roll.
    pub drag: Option<Drag>,
    /// Rubber-band selection rectangle in window coordinates.
    pub marquee: Option<(Point<Pixels>, Point<Pixels>)>,
    /// Pencil hover cell in the piano roll: (tick, key).
    pub pencil_hover: Option<(u64, u8)>,
    /// Whether UI preference changes should be persisted to `settings.json`.
    pub persist_settings: bool,
    /// User-level default LH/RH split key persisted to `settings.json`.
    /// Applied to newly created or demo projects; opening an existing `.surf`
    /// file keeps that file's own `visual.hand_split_key` without overwriting
    /// this preference.
    pub default_hand_split_key: u8,
    last_saved_settings: Option<UiSettings>,
    settings_dirty_since: Option<Instant>,
}

/// What a pointer drag is doing, with the state it started from.
#[derive(Clone, Debug)]
pub enum Drag {
    /// Moving notes (or copying, with ⌥). The lead note's start tick and key
    /// anchor snapping, so the dragged note lands on the grid.
    MoveNotes {
        x0: f32,
        y0: f32,
        lead_tick: u64,
        lead_key: u8,
        copy: bool,
        notes: Vec<Id>,
    },
    ResizeNotes {
        x0: f32,
        notes: Vec<Id>,
    },
    Velocity {
        y0: f32,
        base: Vec<(Id, u8)>,
    },
    Control {
        x0: f32,
        y0: f32,
        base: Vec<(Id, u64, u8)>,
        /// True when dragging a newly pencil-added sustain point so the add
        /// and drag stay a single previewed undo step.
        adding: bool,
    },
    MoveRegions {
        x0: f32,
        y0: f32,
        lead_tick: u64,
        copy: bool,
        regions: Vec<Id>,
    },
    ResizeRegion {
        x0: f32,
        region: Id,
        len0: u64,
    },
    /// Dragging a point in the Global Tempo track.
    TempoPoint {
        /// Index of the dragged point in `base`.
        index: usize,
        /// Original tempo list when the drag started (sorted, unique ticks).
        base: Vec<surf_core::song::Tempo>,
        /// True when dragging a point newly inserted on pointer-down so add +
        /// drag remain one undo step.
        adding: bool,
        /// Pointer origin in tracks-local coordinates for drag-slop detection.
        x0: f32,
        y0: f32,
        /// Whether the drag has crossed `DRAG_SLOP` (always true when `adding`).
        active: bool,
    },
    Marquee {
        tracks: bool,
    },
    Scrub {
        tracks: bool,
    },
}

impl Default for Ui {
    fn default() -> Self {
        Self {
            // Design defaults: Inspector open, Library closed, editor on Piano Roll.
            show_library: false,
            show_inspector: true,
            show_toolbar: true,
            show_editor: true,
            editor_max: false,
            editor_h: size::EDITOR_H,
            main: MainView::Tracks,
            show_global_tracks: false,
            selected_tempo: None,
            tab: EditorTab::PianoRoll,
            stage_open: true,
            region_open: true,
            track_open: false,
            perform_live_stage: true,
            stage_preview: StagePreview::new(),
            tracks_beat_w: size::TRACKS_BEAT_W,
            tracks_scroll_x: 0.0,
            tracks_scroll_y: 0.0,
            roll_beat_w: size::ROLL_BEAT_W,
            roll_top_key: 86,
            roll_scroll_x: 0.0,
            library_query: String::new(),
            expanded_gm_family: Some(0),
            expanded_sf2_presets: None,
            musical_typing: false,
            typing_octave: 0,
            metronome: false,
            count_in: false,
            typing_keys: HashMap::new(),
            splitter_drag: None,
            fader_drag: None,
            fader_bounds: Rc::default(),
            tracks_bounds: Rc::default(),
            roll_bounds: Rc::default(),
            perform_bounds: Rc::default(),
            perform_stage_bounds: Rc::default(),
            mouse_key: None,
            mouse_keyboard_active: false,
            edit: Editing::default(),
            menus: menu::owned_menus(),
            menu_open: None,
            closing: false,
            after_save: None,
            window_title: String::new(),
            window_edited: false,
            drag: None,
            marquee: None,
            pencil_hover: None,
            persist_settings: false,
            default_hand_split_key: surf_core::song::DEFAULT_HAND_SPLIT_KEY,
            last_saved_settings: None,
            settings_dirty_since: None,
        }
    }
}

pub struct SurfApp {
    pub session: Session,
    pub ui: Ui,
    focus: FocusHandle,
    started: Instant,
}

impl SurfApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        if std::env::var_os("SURF_UI").is_none() {
            window.focus(&focus);
        }
        // Closing with unsaved changes asks first. The close is refused and
        // redone once the user has answered.
        let entity = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            let Some(entity) = entity.upgrade() else {
                return true;
            };
            let (dirty, saving, closing) = entity.read_with(cx, |app, _| {
                (
                    app.session.is_dirty(),
                    app.session.is_saving(),
                    app.ui.closing,
                )
            });
            if closing {
                entity.update(cx, |app, _| app.flush_settings(true));
                return true;
            }
            if saving {
                entity.update(cx, |app, _| {
                    app.session.status = "Saving in progress — wait for it to finish".to_string();
                });
                return false;
            }
            if !dirty {
                entity.update(cx, |app, _| app.flush_settings(true));
                return true;
            }
            entity.update(cx, |app, cx| app.confirm_close(window, cx));
            false
        });
        let mut app = Self::with_session(Session::new(), focus);
        if UiSettings::persistence_enabled() {
            app.ui.persist_settings = true;
            if let Some(saved) = UiSettings::load_default() {
                app.apply_ui_settings(saved);
            }
            app.ui.last_saved_settings = Some(app.ui_settings());
        }
        app
    }

    /// Snapshot current user-level UI preferences for `settings.json`.
    pub fn ui_settings(&self) -> UiSettings {
        let mut s = UiSettings {
            version: crate::settings::SETTINGS_VERSION,
            show_library: self.ui.show_library,
            show_inspector: self.ui.show_inspector,
            show_toolbar: self.ui.show_toolbar,
            show_editor: self.ui.show_editor,
            editor_h: self.ui.editor_h,
            show_global_tracks: self.ui.show_global_tracks,
            perform_live_stage: self.ui.perform_live_stage,
            metronome: self.ui.metronome,
            count_in: self.ui.count_in,
            typing_octave: self.ui.typing_octave,
            hand_split_key: self.ui.default_hand_split_key,
        };
        s.repair();
        s
    }

    /// Apply persisted user preferences to this window and audio session.
    pub fn apply_ui_settings(&mut self, mut settings: UiSettings) {
        settings.repair();
        self.ui.show_library = settings.show_library;
        self.ui.show_inspector = settings.show_inspector;
        self.ui.show_toolbar = settings.show_toolbar;
        self.ui.show_editor = settings.show_editor;
        self.ui.editor_h = settings.editor_h;
        self.ui.show_global_tracks = settings.show_global_tracks;
        self.ui.perform_live_stage = settings.perform_live_stage;
        self.ui.metronome = settings.metronome;
        self.ui.count_in = settings.count_in;
        self.ui.typing_octave = settings.typing_octave;
        self.ui.default_hand_split_key = settings.hand_split_key;
        self.ui.edit.hand_split_key = settings.hand_split_key;
        self.session.project.visual.hand_split_key = settings.hand_split_key;
    }

    /// Persist `settings.json` when user preferences have changed (debounced
    /// during interactive drags, immediate when `force` is true on exit).
    pub fn flush_settings(&mut self, force: bool) {
        if !self.ui.persist_settings {
            return;
        }
        let current = self.ui_settings();
        if self.ui.last_saved_settings.as_ref() == Some(&current) {
            self.ui.settings_dirty_since = None;
            return;
        }
        let now = Instant::now();
        let dirty_since = *self.ui.settings_dirty_since.get_or_insert(now);
        if force || now.saturating_duration_since(dirty_since) >= Duration::from_millis(400) {
            current.save_default();
            self.ui.last_saved_settings = Some(current);
            self.ui.settings_dirty_since = None;
        }
    }

    /// Update the LH/RH split key across the user default, Piano Roll editor,
    /// and the current project's persisted `VisualConfig`.
    pub fn set_hand_split_key(&mut self, key: u8) {
        let key = key.clamp(21, 108);
        self.ui.default_hand_split_key = key;
        self.ui.edit.hand_split_key = key;
        self.session.set_visual_config(|v| v.hand_split_key = key);
    }

    /// Open a `.surf` project or MIDI file, applying the user's saved hand-split
    /// default when importing a MIDI file (which has no persisted split key).
    pub fn open_path_with_defaults(&mut self, path: &std::path::Path) {
        let prev_rev = self.session.project_rev;
        self.session.open_path(path);
        if self.session.project_rev != prev_rev {
            let is_project = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case(surf_core::document::EXTENSION));
            if !is_project {
                self.session.project.visual.hand_split_key = self.ui.default_hand_split_key;
            }
            self.after_project_replaced();
        }
    }

    /// The project's name for titles and prompts.
    pub fn project_title(&self) -> String {
        if self.session.project_path.is_none() && self.session.project.name.is_empty() {
            "Untitled".to_string()
        } else if let Some(stem) = self
            .session
            .project_path
            .as_ref()
            .and_then(|p| p.file_stem())
        {
            stem.to_string_lossy().into_owned()
        } else {
            self.session.project.name.clone()
        }
    }

    fn confirm_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let handle = window.window_handle();
        self.leave(window, cx, move |app, cx| {
            app.flush_settings(true);
            app.ui.closing = true;
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        });
    }

    /// File ▸ Close: through the same unsaved-changes check as the close
    /// button.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.is_saving() {
            self.session.status = "Saving in progress — wait for it to finish".to_string();
            return;
        }
        if self.session.is_dirty() {
            self.confirm_close(window, cx);
        } else {
            self.flush_settings(true);
            self.ui.closing = true;
            window.remove_window();
        }
    }

    fn quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.session.is_saving() {
            self.session.status = "Saving in progress — wait for it to finish".to_string();
            return;
        }
        if self.session.is_dirty() {
            self.leave(window, cx, |app, cx| {
                app.flush_settings(true);
                cx.quit();
            });
        } else {
            self.flush_settings(true);
            cx.quit();
        }
    }

    /// Run `then` once unsaved changes are dealt with: right away if there
    /// are none, else after Save / Don't Save (not after Cancel). An
    /// untitled project opens a Save panel first; `then` waits for the next
    /// try, so two panels never stack.
    fn leave(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut SurfApp, &mut Context<SurfApp>) + 'static,
    ) {
        if self.session.is_saving() {
            self.session.status = "Saving in progress — wait for it to finish".to_string();
            return;
        }
        if !self.session.is_dirty() {
            return then(self, cx);
        }
        crate::dialogs::confirm_unsaved(
            window,
            cx,
            &self.project_title(),
            move |app, answer, cx| {
                match answer {
                    Unsaved::Cancel => {}
                    Unsaved::Discard => then(app, cx),
                    Unsaved::Save => match app.session.save_project() {
                        Saved::Yes => then(app, cx),
                        Saved::Pending => {
                            app.ui.after_save = Some(Box::new(then));
                        }
                        // Stay put: the status says why, and the changes are still here.
                        Saved::Failed => {}
                        Saved::NoFile => save_project(app, cx, true),
                    },
                }
            },
        );
    }

    /// Reset the editors after the whole project was replaced.
    pub fn after_project_replaced(&mut self) {
        self.ui.edit = Editing::default();
        self.ui.edit.hand_split_key = self.session.project.visual.hand_split_key;
        self.ui.selected_tempo = None;
        // A new project starts at bar 1 and its first track.
        self.ui.tracks_scroll_x = 0.0;
        self.ui.tracks_scroll_y = 0.0;
        self.ui.edit.reconcile(&self.session.project);
        self.center_roll_on_song();
    }

    /// Build the app around a session, without touching a window. Used by
    /// [`SurfApp::new`] and by headless tests of the editors.
    pub fn with_session(session: Session, focus: FocusHandle) -> Self {
        let mut app = Self {
            session,
            ui: Ui::default(),
            focus,
            started: Instant::now(),
        };
        app.center_roll_on_song();
        // `SURF_UI=perform,mixer,library,...` opens specific views at startup,
        // for screenshots and smoke tests.
        if let Ok(spec) = std::env::var("SURF_UI") {
            for part in spec.split(',').map(str::trim) {
                match part {
                    "perform" => app.ui.main = MainView::Perform,
                    "stage" => {
                        app.ui.main = MainView::Perform;
                        app.ui.perform_live_stage = true;
                    }
                    "flat" => {
                        app.ui.main = MainView::Perform;
                        app.ui.perform_live_stage = false;
                    }
                    "mixer" => app.ui.tab = EditorTab::Mixer,
                    "events" => app.ui.tab = EditorTab::EventList,
                    "library" => app.ui.show_library = true,
                    "no-editor" => app.ui.show_editor = false,
                    "no-inspector" => app.ui.show_inspector = false,
                    "track" => app.ui.track_open = true,
                    // Opens the File menu of the in-window bar.
                    "menu" => app.ui.menu_open = Some(1),
                    "play" => app.session.toggle_play(),
                    // Two tracks from the demo (bass notes on channel 2) and a
                    // note selection, so editing state shows in screenshots.
                    "duet" => {
                        let mut song = surf_core::song::Song::demo();
                        for n in song.notes.iter_mut().filter(|n| n.key < 55) {
                            n.channel = 1;
                        }
                        app.session
                            .set_project(surf_core::project::Project::from_song(&song));
                        app.ui.edit.reconcile(&app.session.project);
                        let ids: Vec<_> = app.session.project.tracks[0].regions[0]
                            .notes
                            .iter()
                            .take(4)
                            .map(|n| n.id)
                            .collect();
                        app.ui.edit.notes = ids.into_iter().collect();
                        app.ui
                            .edit
                            .regions
                            .insert(app.session.project.tracks[0].regions[0].id);
                        app.center_roll_on_song();
                    }
                    _ => {}
                }
            }
        }
        app
    }

    /// Scroll the piano roll so the song's notes are in view.
    pub fn center_roll_on_song(&mut self) {
        self.ui.edit.reconcile(&self.session.project);
        let region = self
            .ui
            .edit
            .edit_region(&self.session.project)
            .map(|(_, r)| r);
        let keys = region
            .into_iter()
            .flat_map(|r| r.notes.iter().map(|n| n.key));
        let (lo, hi) = keys.fold((127u8, 0u8), |(lo, hi), k| (lo.min(k), hi.max(k)));
        if lo <= hi {
            // Rows that fit in the default editor height.
            let grid_h =
                size::EDITOR_H - size::EDITOR_BAR_H - size::RULER_EDITOR_H - size::ROLL_VELOCITY_H;
            let rows = (grid_h / size::ROLL_ROW_H).floor() as u16;
            let span = (hi - lo) as u16 + 1;
            // Fit the whole range if it fits; otherwise start just above the top note.
            let top = if span + 2 <= rows {
                hi as u16 + (rows - span) / 2
            } else {
                hi as u16 + 2
            };
            self.ui.roll_top_key = top.min(127) as u8;
        }
        self.ui.roll_scroll_x = 0.0;
    }

    // ---- shortcuts (Logic defaults; see docs/design/README.md §5) ----

    fn key_down(&mut self, event: &KeyDownEvent) {
        let ks = &event.keystroke;
        let key = ks.key.to_lowercase();
        let cmd = ks.modifiers.secondary();

        if self.ui.musical_typing && !cmd {
            // Tab is the sustain pedal, as in Logic's Musical Typing.
            if key == TYPING_PEDAL_KEY {
                // A pedal of its own: held with the hardware pedal, the pedal
                // stays down until both are up.
                if !event.is_held && !self.session.typing_pedal() {
                    self.session.typing_sustain(true);
                }
                return;
            }
            if let Some(note) = typing_note(&key, self.ui.typing_octave) {
                if !event.is_held && self.ui.typing_keys.insert(key, note).is_none() {
                    self.session.handle_live(
                        LiveEvent::NoteOn {
                            key: note,
                            velocity: 100,
                        },
                        Instant::now(),
                        true,
                    );
                }
                return;
            }
            match key.as_str() {
                "z" => {
                    self.ui.typing_octave =
                        (self.ui.typing_octave - 1).max(crate::settings::TYPING_OCTAVE_MIN);
                    self.session.status =
                        format!("Musical Typing octave C{}", 3 + self.ui.typing_octave);
                    return;
                }
                "x" => {
                    self.ui.typing_octave =
                        (self.ui.typing_octave + 1).min(crate::settings::TYPING_OCTAVE_MAX);
                    self.session.status =
                        format!("Musical Typing octave C{}", 3 + self.ui.typing_octave);
                    return;
                }
                _ => {}
            }
        }
        if event.is_held {
            return;
        }
        let alt = ks.modifiers.alt;
        let shift = ks.modifiers.shift;
        let tracks_focus = self.ui.edit.focus == Focus::Tracks;
        // Everything else is a menu action; see `menu.rs` and `actions`.
        match (cmd, key.as_str()) {
            (false, "up") if alt => {
                editing::transpose(&mut self.session, &self.ui.edit, if shift { 12 } else { 1 })
            }
            (false, "down") if alt => editing::transpose(
                &mut self.session,
                &self.ui.edit,
                if shift { -12 } else { -1 },
            ),
            (false, "up") if tracks_focus => self.select_adjacent_track(-1),
            (false, "down") if tracks_focus => self.select_adjacent_track(1),
            (false, "escape") => {
                self.ui.menu_open = None;
                if self.ui.drag.take().is_some() {
                    self.session.history.cancel(&mut self.session.project);
                    self.ui.edit.reconcile(&self.session.project);
                    if let Some(tick) = self.ui.selected_tempo
                        && !self.session.project.tempos.iter().any(|t| t.tick == tick)
                    {
                        self.ui.selected_tempo = None;
                    }
                    self.session.project_changed();
                }
                self.ui.marquee = None;
            }
            _ => {}
        }
    }

    fn key_up(&mut self, event: &KeyUpEvent) {
        let key = event.keystroke.key.to_lowercase();
        if key == TYPING_PEDAL_KEY {
            self.release_typing_pedal();
            return;
        }
        if let Some(note) = self.ui.typing_keys.remove(&key) {
            self.session
                .handle_live(LiveEvent::NoteOff { key: note }, Instant::now(), true);
        }
    }

    fn select_adjacent_track(&mut self, step: i32) {
        let p = &self.session.project;
        if p.tracks.is_empty() {
            return;
        }
        let i = self
            .ui
            .edit
            .track
            .and_then(|t| p.tracks.iter().position(|x| x.id == t))
            .unwrap_or(0) as i32;
        let next = (i + step).clamp(0, p.tracks.len() as i32 - 1) as usize;
        self.ui.edit.track = Some(p.tracks[next].id);
    }

    /// M / S on the selected track.
    fn toggle_selected_track(&mut self, mute: bool) {
        let Some(id) = self.ui.edit.track else { return };
        let Some(t) = self.session.project.track(id) else {
            return;
        };
        let field = if mute {
            surf_core::edit::TrackField::Mute(!t.mute)
        } else {
            surf_core::edit::TrackField::Solo(!t.solo)
        };
        editing::set_track(&mut self.session, id, field);
    }

    pub fn toggle_typing(&mut self) {
        self.ui.musical_typing = !self.ui.musical_typing;
        self.session.status = if self.ui.musical_typing {
            "Musical Typing on · A W S E D F T G Y H U J K O L P ; play C3–E4, Z/X change octave, Tab is the pedal"
                .to_string()
        } else {
            for (_, note) in self.ui.typing_keys.drain() {
                self.session
                    .handle_live(LiveEvent::NoteOff { key: note }, Instant::now(), true);
            }
            self.release_typing_pedal();
            "Musical Typing off · letters are shortcuts again".to_string()
        };
    }

    /// Lift Musical Typing's pedal, if it is down. A hardware pedal stays down.
    fn release_typing_pedal(&mut self) {
        if self.session.typing_pedal() {
            self.session.typing_sustain(false);
        }
    }

    pub fn toggle_metronome(&mut self) {
        self.ui.metronome = !self.ui.metronome;
        self.session.status = "Metronome is planned · the button shows where it goes".to_string();
    }

    /// Open an editor tab; `toggle` closes the editor if that tab is already showing.
    pub fn open_tab(&mut self, tab: EditorTab, toggle: bool) {
        if toggle && self.ui.show_editor && self.ui.tab == tab {
            self.ui.show_editor = false;
        } else {
            self.ui.tab = tab;
            self.ui.show_editor = true;
        }
    }

    pub fn seek_bars(&mut self, bars: f64) {
        let p = &self.session.project;
        let bar_ticks = p.ticks_per_bar().max(1) as f64;
        let now_sec = self.session.position();
        let now_tick = p.sec_to_tick_f64(now_sec);
        let current_bar = (now_tick / bar_ticks + 1e-6).floor();
        let current_bar_sec = p.tick_to_sec((current_bar.max(0.0) * bar_ticks).round() as u64);
        let target_bar = if bars < 0.0 && now_sec - current_bar_sec > 0.05 {
            current_bar
        } else {
            current_bar + bars
        };
        let target_tick = (target_bar.max(0.0) * bar_ticks).round() as u64;
        self.session.seek(p.tick_to_sec(target_tick));
    }

    pub fn planned(&mut self, what: &str) {
        self.session.status =
            format!("{what} · planned. The control is here so the layout won't change later.");
    }

    pub fn elapsed(&self) -> f32 {
        self.started.elapsed().as_secs_f32()
    }
}

/// Musical Typing's sustain pedal key (Logic's).
const TYPING_PEDAL_KEY: &str = "tab";

/// Musical Typing: letters to notes, Logic layout. C3 = MIDI 60.
fn typing_note(key: &str, octave: i8) -> Option<u8> {
    let offset = match key {
        "a" => 0,
        "w" => 1,
        "s" => 2,
        "e" => 3,
        "d" => 4,
        "f" => 5,
        "t" => 6,
        "g" => 7,
        "y" => 8,
        "h" => 9,
        "u" => 10,
        "j" => 11,
        "k" => 12,
        "o" => 13,
        "l" => 14,
        "p" => 15,
        ";" => 16,
        _ => return None,
    };
    let note = 60 + octave as i16 * 12 + offset;
    (0..=127).contains(&note).then_some(note as u8)
}

impl Render for SurfApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Pause the frame loop while a file picker is up; see `dialogs`.
        // Closing the picker notifies, which restarts it.
        if !crate::dialogs::is_open() {
            window.request_animation_frame();
        }
        let title = format!("{} — Surf", self.project_title());
        if self.ui.window_title != title {
            window.set_window_title(&title);
            self.ui.window_title = title;
        }
        if menu::native_menu_bar() {
            let playing = self.session.engine.playing;
            menu::sync_native_checks(|action| menu::checked(action, &self.ui, playing));
        }
        let dirty = self.session.is_dirty();
        if self.ui.window_edited != dirty {
            window.set_window_edited(dirty);
            self.ui.window_edited = dirty;
        }
        self.session.tick();
        if let Some(outcome) = self.session.take_save_outcome()
            && let Some(then) = self.ui.after_save.take()
            && outcome == SaveOutcome::Saved
        {
            cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |app, cx| {
                    then(app, cx);
                    cx.notify();
                });
            })
            .detach();
        }
        self.ui.edit.reconcile(&self.session.project);
        self.ui.edit.hand_split_key = self.session.project.visual.hand_split_key;
        // Live input and the instrument commands follow the selected track.
        self.session.set_input_track(self.ui.edit.track);
        if let Some(region) = self.session.record_region.take() {
            self.ui
                .edit
                .select_region(&self.session.project, region, false);
        }

        let live_stage_visible = self.ui.main == MainView::Perform
            && !(self.ui.show_editor && self.ui.editor_max)
            && self.ui.perform_live_stage;
        if live_stage_visible {
            self.ui.stage_preview.poll(window);
            let aspect = self.session.project.visual.aspect;
            let stage_bounds = self.ui.perform_stage_bounds.get();
            let sw = f32::from(stage_bounds.size.width);
            let sh = f32::from(stage_bounds.size.height);
            let (base_w, base_h) = if sw >= 32.0 && sh >= 32.0 {
                (sw, sh)
            } else {
                match aspect {
                    surf_core::visual::AspectPreset::Landscape16x9 => (960.0, 540.0),
                    surf_core::visual::AspectPreset::Portrait9x16 => (540.0, 960.0),
                }
            };
            let (rw, rh) = preview_render_size(
                base_w,
                base_h,
                window.scale_factor(),
                aspect,
                self.ui.stage_preview.max_long_edge(),
            );
            let live = views::perform::build_live_overlay(self);
            let time_secs = self.session.position();
            let playing = self.session.engine.playing;
            let project_rev = self.session.project_rev;
            let config = self.session.project.visual.clone();
            self.ui.stage_preview.submit(
                &self.session.project,
                project_rev,
                time_secs,
                playing,
                &config,
                live,
                rw,
                rh,
            );
        } else {
            self.ui.stage_preview.clear_presentation(window);
        }
        self.flush_settings(false);

        let main_view: AnyElement = match self.ui.main {
            MainView::Tracks => views::tracks::render(self, cx).into_any_element(),
            MainView::Perform => views::perform::render(self, cx).into_any_element(),
        };

        div()
            .id("surf-root")
            .flex()
            .flex_col()
            .size_full()
            .bg(color::CHROME)
            .text_color(color::TEXT_PRIMARY)
            .font_family(font::UI)
            .text_size(px(font::BODY))
            .track_focus(&self.focus)
            .key_context("Surf")
            .map(|d| actions(d, cx))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, _| {
                    this.ui.menu_open = None;
                    window.focus(&this.focus)
                }),
            )
            .when(self.ui.musical_typing, |d| {
                d.key_context(menu::TYPING_CONTEXT)
            })
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _, cx| {
                this.key_down(e);
                cx.notify();
            }))
            .on_key_up(cx.listener(|this, e: &KeyUpEvent, _, cx| {
                this.key_up(e);
                cx.notify();
            }))
            // Splitter drag is tracked on the root so the pointer may leave the bar.
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, window, cx| {
                if let Some((y0, h0)) = this.ui.splitter_drag {
                    let total = f32::from(window.viewport_size().height);
                    let y = f32::from(e.position.y);
                    let max = (total - 260.0).max(size::EDITOR_MIN_H);
                    this.ui.editor_h = (h0 + (y0 - y)).clamp(size::EDITOR_MIN_H, max);
                    cx.notify();
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, _| {
                    this.ui.splitter_drag = None;
                    // A fader released outside its strip still ends its drag.
                    if this.ui.fader_drag.take().is_some() {
                        this.session.commit();
                    }
                    // An on-screen keyboard press released outside the Perform
                    // canvas still ends the gesture and stops sounding.
                    let _ = views::perform::pointer_up(this);
                }),
            )
            .when(!menu::native_menu_bar(), |this| {
                this.child(views::menu_bar::render(self, window, cx))
            })
            .child(views::control_bar::render(self, cx))
            .when(self.ui.show_toolbar, |this| {
                this.child(views::toolbar::render(self, cx))
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h(px(0.0))
                    .border_t_1()
                    .border_color(color::LINE)
                    .when(self.ui.show_library, |this| {
                        this.child(views::library::render(self, cx))
                    })
                    .when(self.ui.show_inspector, |this| {
                        this.child(views::inspector::render(self, cx))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .bg(color::PANEL)
                            .when(!(self.ui.show_editor && self.ui.editor_max), |this| {
                                this.child(main_view)
                            })
                            .when(self.ui.show_editor, |this| {
                                this.when(!self.ui.editor_max, |this| this.child(splitter(cx)))
                                    .child(views::editor::render(self, cx))
                            }),
                    ),
            )
            .child(views::status_bar::render(self, cx))
    }
}

impl SurfApp {
    /// Handle the Delete action, routing to the selected tempo point only when
    /// the Global Tempo lane is actually visible.
    pub(crate) fn handle_delete(&mut self) {
        let tempo_lane_visible = self.ui.main == MainView::Tracks
            && !(self.ui.show_editor && self.ui.editor_max)
            && self.ui.show_global_tracks;
        if tempo_lane_visible
            && self.ui.edit.focus == editing::Focus::Tracks
            && self.ui.edit.regions.is_empty()
            && let Some(tick) = self.ui.selected_tempo
            && tick > 0
            && views::tracks::delete_tempo_point(self, tick)
        {
            return;
        }
        editing::delete(&mut self.session, &mut self.ui.edit);
    }
}

/// The menu commands, handled on the window root. A shortcut and a menu
/// click land here alike.
fn actions(d: gpui::Stateful<gpui::Div>, cx: &mut Context<SurfApp>) -> gpui::Stateful<gpui::Div> {
    use editing as ed;
    /// An action that only needs the app.
    fn on<A: gpui::Action>(
        d: gpui::Stateful<gpui::Div>,
        cx: &mut Context<SurfApp>,
        f: impl Fn(&mut SurfApp) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        d.on_action(cx.listener(move |this, _: &A, _, cx| {
            f(this);
            cx.notify();
        }))
    }
    /// An action that opens a dialog, so it needs the window.
    fn on_w<A: gpui::Action>(
        d: gpui::Stateful<gpui::Div>,
        cx: &mut Context<SurfApp>,
        f: impl Fn(&mut SurfApp, &mut Window, &mut Context<SurfApp>) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        d.on_action(cx.listener(move |this, _: &A, window, cx| {
            f(this, window, cx);
            cx.notify();
        }))
    }
    let d = on_w::<menu::Quit>(d, cx, |a, w, cx| a.quit(w, cx));
    let d = on::<menu::About>(d, cx, |a| {
        a.session.status = format!(
            "Surf {} · a desktop MIDI studio · github.com/stkevintan/surf",
            env!("CARGO_PKG_VERSION")
        )
    });
    let d = on_w::<menu::NewProject>(d, cx, new_project);
    let d = on_w::<menu::OpenFile>(d, cx, open_file);
    let d = on_w::<menu::LoadDemo>(d, cx, load_demo);
    let d = on_w::<menu::CloseWindow>(d, cx, |a, w, cx| a.close(w, cx));
    let d = on_w::<menu::SaveProject>(d, cx, |a, _, cx| save_project(a, cx, false));
    let d = on_w::<menu::SaveProjectAs>(d, cx, |a, _, cx| save_project(a, cx, true));
    let d = on_w::<menu::ExportWav>(d, cx, |a, _, cx| export_wav(a, cx));
    let d = on_w::<menu::ExportMidi>(d, cx, |a, _, cx| export_midi(a, cx));
    let d = on_w::<menu::ExportVideo>(d, cx, |a, _, cx| export_video(a, cx));
    let d = on_w::<menu::ExportStagePng>(d, cx, |a, _, cx| export_stage_png(a, cx));
    let d = on::<menu::Undo>(d, cx, |a| a.session.undo());
    let d = on::<menu::Redo>(d, cx, |a| a.session.redo());
    let d = on::<menu::Cut>(d, cx, |a| ed::cut(&mut a.session, &mut a.ui.edit));
    let d = on::<menu::Copy>(d, cx, |a| {
        ed::copy(&mut a.session, &mut a.ui.edit);
    });
    let d = on::<menu::Paste>(d, cx, |a| ed::paste(&mut a.session, &mut a.ui.edit));
    let d = on::<menu::Delete>(d, cx, |a| a.handle_delete());
    let d = on::<menu::SelectAll>(d, cx, |a| ed::select_all(&a.session, &mut a.ui.edit));
    let d = on::<menu::Quantize>(d, cx, |a| ed::quantize(&mut a.session, &a.ui.edit));
    let d = on::<menu::SplitAtPlayhead>(d, cx, |a| {
        ed::split_at_playhead(&mut a.session, &mut a.ui.edit)
    });
    let d = on::<menu::JoinRegions>(d, cx, |a| ed::join(&mut a.session, &mut a.ui.edit));
    let d = on::<menu::NewTrack>(d, cx, |a| ed::new_track(&mut a.session, &mut a.ui.edit));
    let d = on::<menu::DeleteTrack>(d, cx, |a| ed::delete_track(&mut a.session, &mut a.ui.edit));
    let d = on::<menu::ToggleMute>(d, cx, |a| a.toggle_selected_track(true));
    let d = on::<menu::ToggleSolo>(d, cx, |a| a.toggle_selected_track(false));
    let d = on::<menu::TogglePlay>(d, cx, |a| a.session.toggle_play());
    // Logic: Stop stops in place; Stop again returns to the start.
    let d = on::<menu::Stop>(d, cx, |a| a.session.stop_playback());
    let d = on::<menu::RewindBar>(d, cx, |a| a.seek_bars(-1.0));
    let d = on::<menu::ForwardBar>(d, cx, |a| a.seek_bars(1.0));
    let d = on::<menu::ToggleRecord>(d, cx, |a| a.session.toggle_record());
    let d = on::<menu::ToggleLoop>(d, cx, |a| a.session.toggle_loop());
    let d = on::<menu::ToggleMetronome>(d, cx, |a| a.toggle_metronome());
    let d = on::<menu::ToggleMusicalTyping>(d, cx, |a| a.toggle_typing());
    let d = on::<menu::ToggleLibrary>(d, cx, |a| a.ui.show_library = !a.ui.show_library);
    let d = on::<menu::ToggleInspector>(d, cx, |a| a.ui.show_inspector = !a.ui.show_inspector);
    let d = on::<menu::ToggleToolbar>(d, cx, |a| a.ui.show_toolbar = !a.ui.show_toolbar);
    let d = on::<menu::ToggleEditor>(d, cx, |a| a.ui.show_editor = !a.ui.show_editor);
    let d = on::<menu::OpenPianoRoll>(d, cx, |a| a.open_tab(EditorTab::PianoRoll, true));
    let d = on::<menu::OpenMixer>(d, cx, |a| a.open_tab(EditorTab::Mixer, true));
    let d = on::<menu::OpenEventList>(d, cx, |a| a.open_tab(EditorTab::EventList, true));
    let d = on::<menu::ViewTracks>(d, cx, |a| a.ui.main = MainView::Tracks);
    let d = on::<menu::ViewPerform>(d, cx, |a| a.ui.main = MainView::Perform);
    let d = on_w::<menu::Minimize>(d, cx, |_, w, _| w.minimize_window());
    on_w::<menu::Zoom>(d, cx, |_, w, _| w.zoom_window())
}

fn splitter(cx: &mut Context<SurfApp>) -> impl IntoElement {
    div()
        .id("splitter")
        .flex_none()
        .h(px(size::SPLITTER))
        .w_full()
        .bg(color::LINE)
        .cursor_row_resize()
        .flex()
        .justify_center()
        .items_center()
        .child(
            div()
                .w(px(34.0))
                .h(px(3.0))
                .rounded_full()
                .bg(color::TEXT_DISABLED),
        )
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, e: &MouseDownEvent, _, _| {
                this.ui.splitter_drag = Some((f32::from(e.position.y), this.ui.editor_h));
            }),
        )
}

/// A pane header: dark bar, 30 px.
pub fn pane_header() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(px(8.0))
        .h(px(size::PANE_HEADER_H))
        .px(px(8.0))
        .bg(color::CHROME)
        .border_b_1()
        .border_color(color::LINE)
        .text_color(color::TEXT_SECONDARY)
}

/// File ▸ New: an empty project with one track, after unsaved changes.
pub fn new_project(app: &mut SurfApp, window: &mut Window, cx: &mut Context<SurfApp>) {
    app.leave(window, cx, |app, _| {
        let mut project = surf_core::project::Project::empty();
        project.visual.hand_split_key = app.ui.default_hand_split_key;
        app.session.set_project(project);
        app.after_project_replaced();
        app.session.status = "New project".to_string();
    });
}

/// File ▸ Open Demo Song, after unsaved changes. It replaces the project
/// and its undo history like New does.
pub fn load_demo(app: &mut SurfApp, window: &mut Window, cx: &mut Context<SurfApp>) {
    app.leave(window, cx, |app, _| {
        app.session.load_demo();
        app.session.project.visual.hand_split_key = app.ui.default_hand_split_key;
        app.after_project_replaced();
    });
}

/// Open a `.surf` project or a MIDI file through the platform picker,
/// after unsaved changes.
pub fn open_file(app: &mut SurfApp, window: &mut Window, cx: &mut Context<SurfApp>) {
    app.leave(window, cx, |_, cx| {
        crate::dialogs::open(cx, "Open", false, |app, path| {
            app.open_path_with_defaults(&path);
        });
    });
}

/// ⌘S: save to the project's file, or ask where the first time.
/// ⇧⌘S (`save_as`) always asks.
pub fn save_project(app: &mut SurfApp, cx: &mut Context<SurfApp>, save_as: bool) {
    if app.session.is_saving() {
        app.session.status = "Already saving · wait for it to finish".to_string();
        return;
    }
    if !save_as && app.session.project_path.is_some() {
        app.session.save_project();
        return;
    }
    let stem = app
        .session
        .project_path
        .as_ref()
        .and_then(|p| p.file_stem())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| app.session.export_stem());
    crate::dialogs::save(cx, stem, surf_core::document::EXTENSION, |app, path| {
        app.session.save_project_to(path);
    });
}

pub fn export_midi(app: &mut SurfApp, cx: &mut Context<SurfApp>) {
    if app.session.can_export_midi() {
        crate::dialogs::save(cx, app.session.export_stem(), "mid", |app, path| {
            app.session.export_midi_to(&path)
        });
    }
}

pub fn export_wav(app: &mut SurfApp, cx: &mut Context<SurfApp>) {
    if app.session.can_export_wav() {
        crate::dialogs::save(cx, app.session.export_stem(), "wav", |app, path| {
            app.session.export_wav_to(path)
        });
    }
}

pub fn export_video(app: &mut SurfApp, cx: &mut Context<SurfApp>) {
    if app.session.can_export_video() {
        crate::dialogs::save(cx, app.session.export_stem(), "mp4", |app, path| {
            app.session.export_video_to(path)
        });
    }
}

pub fn export_stage_png(app: &mut SurfApp, cx: &mut Context<SurfApp>) {
    if app.session.can_export_stage_png() {
        let time_secs = app.session.position();
        crate::dialogs::save(cx, app.session.export_stem(), "png", move |app, path| {
            app.session.export_stage_png_to(path, time_secs)
        });
    }
}

pub fn pick_plugin_folder(cx: &mut Context<SurfApp>) {
    crate::dialogs::open(cx, "Choose", true, |app, path| {
        app.session.load_vst_folder(&path)
    });
}

pub fn pick_soundfont_file(cx: &mut Context<SurfApp>) {
    crate::dialogs::open(cx, "Load SoundFont", false, |app, path| {
        if surf_audio::is_soundfont_path(&path) {
            app.session.load_soundfont_path(path);
        } else {
            app.session.status = format!(
                "{} is not a SoundFont (.sf2) file",
                path.file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string())
            );
        }
    });
}

/// Like [`on_click`], for actions that also need the context (dialogs).
pub fn on_click_cx<E: InteractiveElement + StatefulInteractiveElement>(
    el: E,
    cx: &mut Context<SurfApp>,
    f: impl Fn(&mut SurfApp, &mut Context<SurfApp>) + 'static,
) -> E {
    el.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
        f(this, cx);
        cx.notify();
    }))
}

/// Wire a click on `el` to a closure on the app, then repaint.
pub fn on_click<E: InteractiveElement + StatefulInteractiveElement>(
    el: E,
    cx: &mut Context<SurfApp>,
    f: impl Fn(&mut SurfApp) + 'static,
) -> E {
    el.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
        f(this);
        cx.notify();
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn musical_typing_follows_logic_octaves() {
        assert_eq!(typing_note("a", 0), Some(60)); // C3
        assert_eq!(typing_note(";", 0), Some(76)); // E4
        assert_eq!(typing_note("a", -1), Some(48));
        assert_eq!(typing_note("a", 6), None);
        assert_eq!(typing_note("q", 0), None);
    }
}
