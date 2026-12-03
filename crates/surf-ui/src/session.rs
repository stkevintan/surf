//! Everything behind the interface: audio engine, MIDI input, recording,
//! the loaded song, plugin instruments and file import/export.
//!
//! [`Session`] owns no pixels. The views in [`crate::shell`] read it to draw
//! and call its methods when the user acts; the status bar shows
//! [`Session::status`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Instant;

use surf_audio::render::{
    RenderOptions, RenderStats, mix_stems, render_timeline_to_wav, render_with_instrument,
};
use surf_audio::soundfont::{
    self, DEFAULT_GM_SOUNDFONT, DownloadProgress, SoundFontBank, SoundFontEntry, is_soundfont_path,
};
use surf_audio::{AudioEngine, Command, EngineStatus, Instrument, OutputEvent, Synth};
use surf_core::document::{self, Document};
use surf_core::edit::{Edit, History, TrackField};
use surf_core::gm;
use surf_core::project::{ControlEvent, Id, Project, Track};
use surf_core::recorder::Recorder;
use surf_core::song::{CC_SUSTAIN, DRUM_CHANNEL, RecordedNote, RecordedTake, Song, Timeline};
use surf_core::visual::VisualConfig;
use surf_midi::{LiveEvent, MidiHub, NoteSink, PortChange};
use surf_plugin::client::{RenderNote, helper_log_path};
use surf_plugin::protocol::RenderControl;
use surf_plugin::scan::{self as vst_scan, PluginEntry};
use surf_visual::export::{
    ExportProgress, VideoExportOptions, VideoExportStats, export_video_mp4, find_ffmpeg,
};
use surf_visual::{ActiveBackend, RendererBackend, export_snapshot_png};

use crate::plugin_host::{DoneSignal, HostHandle, PluginBackend, VstBackend};
use crate::rack::{self, Host, Rack, Source};

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_SAVE_TMP: AtomicU64 = AtomicU64::new(1);

/// A note the user is playing (or just played), for the rising-note view.
pub struct LiveNote {
    /// Monotonic onset identifier for live stage particle bursts.
    pub id: u64,
    pub key: u8,
    pub velocity: u8,
    pub start: Instant,
    pub end: Option<Instant>,
}

/// What [`Session::save_project`] or [`Session::save_project_to`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Saved {
    Yes,
    /// Saving plugin state and writing the file in the background; `tick`
    /// reports completion through [`Session::take_save_outcome`].
    Pending,
    /// The file could not be written; `status` says why.
    Failed,
    /// The project has no file yet; ask where to save it.
    NoFile,
}

/// Result of an asynchronous project save, consumed by the shell to resume a
/// deferred close/quit/open action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    /// Saved cleanly with no new edits arriving while the save ran.
    Saved,
    /// Saved the snapshot, but newer edits or plugin editor opens arrived while
    /// the save was in flight.
    SavedWithPendingEdits,
    Failed,
}

/// Progress/status of the optional on-demand download of Surf's default GM
/// SoundFont (`A320U.sf2`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SoundFontDownloadState {
    #[default]
    Idle,
    Downloading {
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    },
    Failed(String),
}

enum SoundFontDownloadEvent {
    Progress(DownloadProgress),
    Done(anyhow::Result<PathBuf>),
}

/// A transport command whose result the status bar reports.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Transport {
    Play,
    Stop,
}

struct PendingLoad {
    project_gen: u64,
    /// Tracks that asked to be switched to this plugin once it loads
    /// (from `load_vst_path`), so a failed load leaves them untouched.
    assign_tracks: Vec<Id>,
    /// Clear undo history after applying `assign_tracks` if the project was
    /// still clean (used by `SURF_VST` startup loading).
    clear_history_if_clean: bool,
    /// Signaled when the background load thread finishes touching any parked
    /// state files and loading (or tearing down an orphaned host).
    done: DoneSignal,
}

struct SignalOnDrop(DoneSignal);

impl Drop for SignalOnDrop {
    fn drop(&mut self) {
        self.0.signal();
    }
}

struct PluginLoadDone {
    path: PathBuf,
    project_gen: u64,
    state_used: Option<PathBuf>,
    used_project_state: bool,
    result: anyhow::Result<(HostHandle, String, Box<dyn Instrument>)>,
}

/// Maximum number of `.sf2` SoundFont files parsed concurrently off-thread.
/// Keeps peak memory bounded during rapid Library auditioning or opening
/// multi-bank projects while allowing superseded queued requests to be dropped
/// before parsing begins.
const MAX_CONCURRENT_SOUNDFONT_LOADS: usize = 1;

fn run_soundfont_load_caught(
    f: impl FnOnce() -> anyhow::Result<SoundFontBank>,
) -> anyhow::Result<SoundFontBank> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(payload) => {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("unknown panic");
            Err(anyhow::anyhow!("SoundFont parser panicked: {msg}"))
        }
    }
}

struct PendingSoundFontLoad {
    assign_tracks: Vec<Id>,
    clear_history_if_clean: bool,
    set_as_default: bool,
    started: bool,
    seq: u64,
}

struct SoundFontLoadDone {
    path: PathBuf,
    result: anyhow::Result<SoundFontBank>,
}

struct PendingOpen {
    project_gen: u64,
    project_name: String,
    track_count: usize,
    remaining: HashSet<PathBuf>,
    failed: BTreeSet<String>,
}

enum PendingHostOp {
    OpenEditor {
        project_gen: u64,
        name: String,
        rx: Receiver<anyhow::Result<()>>,
    },
    SaveState {
        path: PathBuf,
        rx: Receiver<anyhow::Result<usize>>,
    },
}

struct ProjectSaveDone {
    save_gen: u64,
    path: PathBuf,
    history_serial: Option<u64>,
    touch_gen: u64,
    editors_open_at_capture: HashSet<PathBuf>,
    failed: Vec<String>,
    result: anyhow::Result<()>,
}

enum RenderEvent {
    Status(String),
    WavDone(anyhow::Result<RenderStats>),
    VideoDone(anyhow::Result<VideoExportStats>),
    PngDone(anyhow::Result<(String, u32, u32, ActiveBackend)>),
}

struct PluginStemJob {
    name: String,
    rx: Receiver<anyhow::Result<(String, f64, f32)>>,
    stem: PathBuf,
    gain: f32,
}

type PianoStemJob = (
    PathBuf,
    Timeline,
    f32,
    Option<SoundFontBank>,
    Vec<(u8, u8, u8)>,
);

struct AudioBouncePlan {
    stem_dir: PathBuf,
    sample_rate: u32,
    master: f32,
    options: RenderOptions,
    plugin_jobs: Vec<PluginStemJob>,
    pianos: Vec<PianoStemJob>,
}

pub struct Session {
    session_id: u64,
    plugin_backend: Arc<dyn PluginBackend>,
    /// Incremented whenever `open_project` replaces all plugin hosts.
    project_gen: u64,
    /// Incremented whenever the whole project is replaced (`set_project` or
    /// `open_project`) so a late async save cannot mark the new project clean.
    save_gen: u64,
    /// Monotonic counter incremented inside [`Session::project_changed`] so
    /// asynchronous consumers (such as the live Perform stage preview) only
    /// re-snapshot the project when it actually changes.
    pub project_rev: u64,
    next_live_note_id: u64,
    pub audio: AudioEngine,
    pub midi: MidiHub,
    recorder: Recorder,
    /// The tracks, regions and notes being edited.
    pub project: Project,
    pub history: History,
    /// What the engine plays: the project's audible tracks, flattened.
    /// Rebuilt after every edit by [`Session::project_changed`].
    pub timeline: Timeline,
    pub live_notes: Vec<LiveNote>,
    /// The instruments the tracks play: built-in pianos, SoundFonts, and plugin hosts.
    pub rack: Rack,
    /// In-flight background plugin host loads, keyed by plugin path.
    loading_plugins: BTreeMap<PathBuf, PendingLoad>,
    load_tx: Sender<PluginLoadDone>,
    load_rx: Receiver<PluginLoadDone>,
    /// Loaded SoundFont banks keyed by absolute `.sf2` path, shared across all
    /// tracks that reference the same file.
    soundfonts: HashMap<PathBuf, SoundFontBank>,
    /// Optional default sampled piano SoundFont backing tracks with
    /// `instrument == None` (and slot 0).
    default_soundfont: Option<SoundFontBank>,
    /// Newly loaded default SoundFont waiting for playback/live piano notes
    /// to become idle before swapping active piano slots (avoids cutting off
    /// sounding notes).
    pending_default_soundfont: Option<SoundFontBank>,
    /// Whether startup and `SCAN` automatically upgrade the default piano when
    /// a SoundFont is discovered (disabled in isolated test sessions).
    auto_discover_soundfonts: bool,
    /// Queued and in-flight background `.sf2` loads (both per-track and
    /// default piano), keyed by absolute path so the same file is never parsed
    /// twice and concurrency stays bounded by `MAX_CONCURRENT_SOUNDFONT_LOADS`.
    loading_soundfonts: BTreeMap<PathBuf, PendingSoundFontLoad>,
    sf_load_seq: u64,
    sf_load_tx: Sender<SoundFontLoadDone>,
    sf_load_rx: Receiver<SoundFontLoadDone>,
    /// On-demand download state for the default GM SoundFont (`A320U.sf2`).
    pub default_sf_download: SoundFontDownloadState,
    sf_download_rx: Option<Receiver<SoundFontDownloadEvent>>,
    sf_download_cancel: Option<Arc<AtomicBool>>,
    /// Hosts currently parking state / shutting down on their worker threads,
    /// keyed by plugin path so a reload (e.g. Undo) or save waits for every
    /// pending retirement barrier on that path without newer retirements
    /// clobbering an earlier park in progress.
    retiring_hosts: BTreeMap<PathBuf, Vec<DoneSignal>>,
    /// Parked state temp files created by this session, mapped to any in-flight
    /// writers (`ParkAndShutdown` or project-state load) that may still write
    /// each file. Files with no active writers are deleted synchronously on
    /// drop; only files with pending writers are reaped off-thread.
    parked_files: BTreeMap<PathBuf, Vec<DoneSignal>>,
    /// Tracks async plugin loads kicked off by `open_project` so the final
    /// "Opened …" summary lands once they finish.
    pending_open: Option<PendingOpen>,
    pending_host_ops: Vec<PendingHostOp>,
    save_rx: Option<Receiver<ProjectSaveDone>>,
    saving: bool,
    last_save_outcome: Option<SaveOutcome>,
    render_rx: Option<Receiver<RenderEvent>>,
    render_cancel: Option<Arc<AtomicBool>>,
    pub rendering: bool,
    pending_vst: Option<PathBuf>,
    /// Results of the last `SCAN`, shown in the plugin picker.
    pub plugin_scan: Vec<PluginEntry>,
    /// Discovered `.sf2` SoundFont files, shown in the Library.
    pub soundfont_scan: Vec<SoundFontEntry>,
    pub loop_playback: bool,
    pub volume: f32,
    pub status: String,
    /// Engine state sampled once per frame by [`Session::tick`].
    pub engine: EngineStatus,
    /// Sustain pedal state, for the UI indicator and the held-note highlight:
    /// down while the hardware pedal or Musical Typing's pedal key is.
    pub sustain: bool,
    /// The two pedals behind `sustain`. Hardware keeps its raw CC 64 value
    /// (`0..=127`) for half-pedal depth; each lifts only itself.
    hw_pedal: u8,
    typing_pedal: bool,
    /// Keys whose note-off arrived while the pedal was down. They sound until the
    /// pedal lifts, so the keyboard should keep showing them as ringing.
    pub sustained_keys: HashSet<u8>,
    /// Track armed for recording (the R button); None means the first track.
    pub record_arm: Option<Id>,
    /// Track whose instrument live input plays: the selected track.
    input_track: Option<Id>,
    /// The `.surf` file the project was opened from or last saved to.
    pub project_path: Option<PathBuf>,
    /// The last Play or Stop sent and not yet reported: its ticket from the
    /// engine, which it was, and the status shown meanwhile. The report only
    /// replaces that status: one set since (Recording…, an error) stays.
    pending_transport: Option<(u64, Transport, String)>,
    /// A plugin's editor was opened since the last save or open. What happens
    /// inside it (a new Kontakt instrument) is not an undoable edit, and Surf
    /// cannot see it, so it counts as an unsaved change.
    plugins_touched: bool,
    /// Monotonic counter bumped whenever `plugins_touched` is set, so an async
    /// save that started earlier does not clear a newer touch.
    plugins_touch_gen: u64,
    /// Plugin hosts whose editor was observed open while the current async
    /// save was in flight, tracked per host so closing one editor while
    /// another stays open still marks the save as having pending edits.
    editors_open_during_save: HashSet<PathBuf>,
    /// Plugin states from the opened project, used when each plugin's host
    /// first starts.
    project_states: BTreeMap<PathBuf, Vec<u8>>,
    /// The last recorded region, so the editor can open it.
    pub record_region: Option<Id>,
}

impl Session {
    pub fn new() -> Self {
        Self::with_plugin_backend_inner(Arc::new(VstBackend::production()), true)
    }

    /// Create a session backed by real `surf-vst-host` child processes with the
    /// opt-in `.surf-test` backend enabled on spawned helpers. Intended for
    /// out-of-process acceptance tests.
    pub fn new_with_test_plugin_host() -> Self {
        Self::with_plugin_backend_inner(Arc::new(VstBackend::with_test_plugins()), false)
    }

    #[cfg(test)]
    pub(crate) fn with_plugin_backend(plugin_backend: Arc<dyn PluginBackend>) -> Self {
        Self::with_plugin_backend_inner(plugin_backend, false)
    }

    fn with_plugin_backend_inner(
        plugin_backend: Arc<dyn PluginBackend>,
        auto_discover_soundfonts: bool,
    ) -> Self {
        let mut audio = AudioEngine::new();
        // The spare piano, for tracks that find no slot of their own.
        audio.set_slot(0, Some(Box::new(piano(audio.sample_rate()))));
        // Live notes go straight from the MIDI driver thread to the audio
        // thread, so they sound without waiting for a UI frame.
        let audio_tx = audio.sender();
        let sink: NoteSink = Arc::new(move |event| {
            let command = match event {
                LiveEvent::NoteOn { key, velocity } => Command::NoteOn { key, velocity },
                LiveEvent::NoteOff { key } => Command::NoteOff { key },
                LiveEvent::Sustain(val) => Command::Sustain(val),
            };
            // Never blocks the driver's thread, and never drops a note-off.
            let _ = audio_tx.send(command);
        });
        let midi = MidiHub::new(sink);
        // Start with a short demo loaded (paused) so the piano roll has
        // something to show before the user opens their own file.
        let project = Project::from_song(&Song::demo());
        let timeline = project.timeline();
        // The status bar already shows the output device and MIDI port.
        let status = if midi.ports().is_empty() {
            "No MIDI input · press ⌘K for Musical Typing, or open a MIDI file".to_string()
        } else {
            "Ready · play your keyboard, or press Space to play the demo".to_string()
        };
        // The Library lists installed plugins and SoundFonts from the start.
        // Scanning only walks the file system, so it is cheap and cannot crash.
        let plugin_scan = vst_scan::scan_plugin_paths();
        let soundfont_scan = if auto_discover_soundfonts {
            soundfont::scan_soundfonts()
        } else {
            Vec::new()
        };
        let engine = audio.status();
        let (load_tx, load_rx) = mpsc::channel();
        let (sf_load_tx, sf_load_rx) = mpsc::channel();
        let mut session = Self {
            session_id: NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed),
            plugin_backend,
            project_gen: 0,
            save_gen: 0,
            project_rev: 1,
            next_live_note_id: 1,
            audio,
            midi,
            recorder: Recorder::new(),
            project,
            history: History::new(),
            timeline,
            live_notes: Vec::new(),
            rack: Rack::new(),
            loading_plugins: BTreeMap::new(),
            load_tx,
            load_rx,
            soundfonts: HashMap::new(),
            default_soundfont: None,
            pending_default_soundfont: None,
            auto_discover_soundfonts,
            loading_soundfonts: BTreeMap::new(),
            sf_load_seq: 0,
            sf_load_tx,
            sf_load_rx,
            default_sf_download: SoundFontDownloadState::Idle,
            sf_download_rx: None,
            sf_download_cancel: None,
            retiring_hosts: BTreeMap::new(),
            parked_files: BTreeMap::new(),
            pending_open: None,
            pending_host_ops: Vec::new(),
            save_rx: None,
            saving: false,
            last_save_outcome: None,
            render_rx: None,
            render_cancel: None,
            rendering: false,
            plugins_touched: false,
            plugins_touch_gen: 0,
            editors_open_during_save: HashSet::new(),
            pending_transport: None,
            pending_vst: std::env::var_os("SURF_VST").map(PathBuf::from),
            plugin_scan,
            soundfont_scan,
            sustain: false,
            hw_pedal: 0,
            typing_pedal: false,
            sustained_keys: HashSet::new(),
            record_arm: None,
            input_track: None,
            project_path: None,
            project_states: Default::default(),
            record_region: None,
            loop_playback: false,
            volume: 0.9,
            status,
            engine,
        };
        session.sync_instruments();
        if auto_discover_soundfonts {
            if let Some(default_sf2) = soundfont::default_soundfont_path(&session.soundfont_scan) {
                session.spawn_default_soundfont_load(default_sf2);
            } else if soundfont::auto_download_enabled() {
                session.start_default_soundfont_download();
            }
        }
        session
    }

    pub fn toggle_play(&mut self) {
        if self.timeline.notes.is_empty() && self.timeline.duration <= 0.0 {
            self.status = "Nothing to play yet · open a MIDI file or record a take".to_string();
            return;
        }
        // The audio thread decides, in order with what is still queued for it;
        // `tick` says what it did once it has (the status sampled here can be a
        // command or two behind).
        let ticket = self.audio.toggle_play(self.timeline.clone());
        self.await_transport(ticket, Transport::Play);
    }

    /// Stop, as in Logic (design §4): while playing, stop where the playhead
    /// is; when already stopped, go back to the start. There is no cycle start
    /// other than bar 1 yet, so "the start" is 0.
    pub fn stop_playback(&mut self) {
        // Decided on the audio thread, in order with commands still queued for
        // it, so Stop, Stop (or Stop, Play) sent quickly still work; `tick`
        // says what it did once it has.
        let ticket = self.audio.stop_or_rewind();
        self.await_transport(ticket, Transport::Stop);
    }

    fn await_transport(&mut self, ticket: u64, kind: Transport) {
        let shown = match kind {
            Transport::Play => "Play / Pause",
            Transport::Stop => "Stop",
        }
        .to_string();
        self.status = shown.clone();
        self.pending_transport = Some((ticket, kind, shown));
    }

    /// Once the last Play or Stop sent has been applied, say what it did, from
    /// the engine's state after it.
    fn report_transport(&mut self) {
        let Some((ticket, kind, shown)) = self.pending_transport.take() else {
            return;
        };
        if !self.audio.transport_applied(ticket) {
            self.pending_transport = Some((ticket, kind, shown));
            return;
        }
        if self.status != shown {
            // Something else spoke since (a take started, a file opened): its
            // message is newer than this one.
            return;
        }
        let e = self.audio.status();
        self.status = if e.playing {
            "Playing"
        } else if e.position <= 0.0 {
            "Stopped at the start"
        } else if kind == Transport::Stop {
            "Stopped · Stop again to go back to the start"
        } else {
            "Paused"
        }
        .to_string();
    }

    pub fn seek_relative(&mut self, delta: f64) {
        let status = self.audio.status();
        let target = (status.position + delta).clamp(0.0, self.timeline.duration.max(0.0));
        self.audio.seek(target);
        self.status = format!("Seek {:.1}s", target);
    }

    pub fn toggle_loop(&mut self) {
        self.loop_playback = !self.loop_playback;
        self.audio.set_loop(self.loop_playback);
        self.status = if self.loop_playback {
            "Loop enabled".to_string()
        } else {
            "Loop disabled".to_string()
        };
    }

    pub fn toggle_record(&mut self) {
        if self.recorder.is_recording() {
            let take = self.recorder.finish(Instant::now());
            self.stop_audio_keeping_pedals();
            if take.notes.is_empty() && take.controls.is_empty() {
                self.status = "Recording stopped: no notes or pedal events captured".to_string();
                return;
            }
            self.add_take(&take);
        } else {
            let now = Instant::now();
            self.recorder.start(now);
            // A pedal already held when the take starts holds its notes too,
            // without creating an empty take if nothing is played or moved.
            let sustain_val = self.live_sustain_value();
            if sustain_val > 0 {
                self.recorder.seed_sustain(sustain_val);
            }
            self.live_notes.clear();
            self.stop_audio_keeping_pedals();
            self.status = "Recording… play your MIDI keyboard or use Musical Typing".to_string();
        }
    }

    /// Stop the engine without letting go of pedals that are still held. Every
    /// stop goes through here (Stop, a take, a new project), so the engine's
    /// pedals always match the session's, which a take starts from. The engine
    /// keeps its own pedal state, which the MIDI thread updates directly, so
    /// this does not resend the UI's (possibly older) one.
    fn stop_audio_keeping_pedals(&mut self) {
        self.audio.stop_keeping_pedals();
    }

    /// Put a recorded take on the record track as a new region, starting at
    /// bar 1 (the transport always records from the start for now).
    ///
    /// The take is in seconds; it becomes ticks through the project's own
    /// tempo map, so it plays back as long as it was played.
    fn add_take(&mut self, take: &RecordedTake) {
        let Some(track) = self.record_track() else {
            return;
        };
        let bar = self.project.ticks_per_bar().max(1);
        let mut recorded: Vec<&RecordedNote> =
            take.notes.iter().filter(|r| r.end > r.start).collect();
        recorded.sort_by(|a, b| a.start.total_cmp(&b.start));
        let mut notes = Vec::new();
        for r in recorded {
            let start = self.project.sec_to_tick(r.start);
            let end = self.project.sec_to_tick(r.end);
            notes.push(surf_core::project::Note {
                id: self.project.alloc(),
                key: r.key,
                velocity: r.velocity,
                start,
                len: end.saturating_sub(start).max(1),
                hand: None,
                voice: 0,
            });
        }
        let mut controls: Vec<ControlEvent> = take
            .controls
            .iter()
            .map(|c| ControlEvent {
                id: self.project.alloc(),
                controller: c.controller,
                value: c.value,
                tick: self.project.sec_to_tick(c.time),
            })
            .collect();
        if notes.is_empty() && controls.is_empty() {
            self.status = "Recording stopped: no notes or pedal events captured".to_string();
            return;
        }
        controls.sort_by_key(|c| c.tick);
        let note_end = notes.iter().map(|n| n.end()).max().unwrap_or(0);
        let ctrl_end = controls
            .iter()
            .map(|c| {
                if c.controller == CC_SUSTAIN && c.value > 0 {
                    c.tick + 1
                } else {
                    c.tick
                }
            })
            .max()
            .unwrap_or(0);
        let end = note_end.max(ctrl_end).max(bar);
        let index = self.project.track(track).map_or(0, |t| t.regions.len());
        let takes = self
            .project
            .tracks
            .iter()
            .flat_map(|t| &t.regions)
            .filter(|r| r.name.starts_with("Take"))
            .count();
        let region = surf_core::project::Region {
            id: self.project.alloc(),
            name: format!("Take {}", takes + 1),
            start: 0,
            len: end.div_ceil(bar) * bar,
            notes,
            controls,
        };
        let count = region.notes.len();
        let id = region.id;
        self.history.apply(
            &mut self.project,
            "Record",
            Edit::InsertRegion {
                track,
                index,
                region,
            },
        );
        self.project_changed();
        self.record_region = Some(id);
        self.status = format!("Recorded {count} notes into a new take");
    }

    /// Track that recording goes to: the armed one, else the first.
    pub fn record_track(&self) -> Option<Id> {
        self.armed_track()
            .or_else(|| self.project.tracks.first().map(|t| t.id))
    }

    /// The armed track, if it still exists. Deleting the armed track leaves
    /// `record_arm` pointing at it (undo brings it back armed), so every
    /// reader goes through this.
    fn armed_track(&self) -> Option<Id> {
        self.record_arm
            .filter(|id| self.project.track(*id).is_some())
    }

    pub fn load_demo(&mut self) {
        self.set_project(Project::from_song(&Song::demo()));
        self.audio.play(self.timeline.clone(), 0.0);
        self.status = "Demo loaded — 4 bars of Am–F–C–G".to_string();
    }

    /// Replace the whole project (a new file). Clears undo history.
    ///
    /// The new tracks keep the instruments already loaded: a track takes
    /// the plugin of the old track on its MIDI channel, else the first old
    /// track's. Opening a file doesn't unload Kontakt.
    pub fn set_project(&mut self, mut project: Project) {
        self.stop_audio_keeping_pedals();
        let fallback = self
            .project
            .tracks
            .first()
            .and_then(|t| t.instrument.clone());
        for t in &mut project.tracks {
            if t.instrument.is_none() {
                t.instrument = self
                    .project
                    .tracks
                    .iter()
                    .find(|old| old.channel == t.channel)
                    .map_or(fallback.clone(), |old| old.instrument.clone());
            }
        }
        self.project = project;
        self.save_gen += 1;
        self.rack.sent_program.clear();
        self.editors_open_during_save.clear();
        self.pending_open = None;
        for pending in self.loading_plugins.values_mut() {
            pending.assign_tracks.clear();
            pending.clear_history_if_clean = false;
        }
        for pending in self.loading_soundfonts.values_mut() {
            pending.assign_tracks.clear();
            pending.clear_history_if_clean = false;
        }
        self.pump_soundfont_loads();
        self.history.clear();
        self.plugins_touched = false;
        self.record_arm = None;
        self.record_region = None;
        self.project_path = None;
        self.project_changed();
    }

    /// Call after every change to the project, so playback hears it.
    /// Routes, live-input track, and any changed timeline are sent in a single
    /// audio-thread command so track deletions/reorders never chase an old
    /// timeline through reindexed routes.
    pub fn project_changed(&mut self) {
        self.project_rev = self.project_rev.wrapping_add(1).max(1);
        let timeline = self.project.timeline();
        let next = (timeline != self.timeline).then(|| timeline.clone());
        self.sync_instruments_inner(next);
        self.timeline = timeline;
    }

    fn parked_state_path(&self, plugin: &Path) -> PathBuf {
        rack::parked_state_path(self.session_id, self.project_gen, plugin)
    }

    fn mark_plugins_touched(&mut self) {
        self.plugins_touched = true;
        self.plugins_touch_gen += 1;
    }

    /// Whether any plugin host is currently loading for the active project.
    pub fn is_loading_plugins(&self) -> bool {
        self.loading_plugin_count() > 0
    }

    /// Whether `path` is currently loading in the background as a plugin host.
    pub fn is_loading_plugin(&self, path: &Path) -> bool {
        self.loading_plugins.get(path).is_some_and(|pending| {
            pending.project_gen == self.project_gen && self.is_load_wanted(path, pending)
        })
    }

    /// Whether any SoundFont file is currently loading (per-track or default piano).
    pub fn is_loading_soundfonts(&self) -> bool {
        self.loading_soundfont_count() > 0
    }

    /// Whether any track-assigned or track-referenced SoundFont is currently loading.
    fn is_loading_track_soundfonts(&self) -> bool {
        self.loading_soundfonts
            .iter()
            .any(|(path, pending)| self.is_track_sf_load_wanted(path, pending))
    }

    /// Whether `path` is currently loading in the background as a SoundFont.
    pub fn is_loading_soundfont(&self, path: &Path) -> bool {
        self.loading_soundfonts
            .get(path)
            .is_some_and(|pending| self.is_sf_load_wanted(path, pending))
    }

    /// Whether `path` (plugin or SoundFont) is currently loading in the background.
    pub fn is_loading_instrument(&self, path: &Path) -> bool {
        self.is_loading_plugin(path) || self.is_loading_soundfont(path)
    }

    /// Display name of the default sampled piano SoundFont, if loaded.
    pub fn default_soundfont_name(&self) -> Option<&str> {
        self.default_soundfont.as_ref().map(SoundFontBank::name)
    }

    /// Whether a default sampled piano SoundFont is currently loading.
    pub fn is_loading_default_soundfont(&self) -> bool {
        self.loading_soundfonts
            .values()
            .any(|pending| pending.set_as_default)
    }

    /// Display name of a loaded SoundFont bank by path, if cached.
    pub fn soundfont_name(&self, path: &Path) -> Option<&str> {
        self.soundfonts.get(path).map(SoundFontBank::name)
    }

    /// Loaded SoundFont bank backing Surf's default GM instrument, if any.
    pub fn default_soundfont(&self) -> Option<&SoundFontBank> {
        self.default_soundfont.as_ref()
    }

    /// Whether the active (or pending) default SoundFont provides a full
    /// General MIDI instrument set rather than a solo instrument (e.g. a
    /// piano-only SoundFont).
    pub fn has_gm_default_soundfont(&self) -> bool {
        self.default_soundfont
            .as_ref()
            .is_some_and(SoundFontBank::is_gm_bank)
            || self
                .pending_default_soundfont
                .as_ref()
                .is_some_and(SoundFontBank::is_gm_bank)
    }

    /// Loaded SoundFont bank for an explicit `.sf2` path, if cached.
    pub fn soundfont_bank(&self, path: &Path) -> Option<&SoundFontBank> {
        self.soundfonts.get(path)
    }

    /// Loaded SoundFont bank backing `track` (either its explicit `.sf2` or
    /// Surf's default GM SoundFont when `track.instrument` is `None`).
    pub fn active_soundfont_bank(&self, track: &Track) -> Option<&SoundFontBank> {
        match &track.instrument {
            Some(path) if is_soundfont_path(path) => self.soundfonts.get(path),
            None => self.default_soundfont.as_ref(),
            Some(_) => None,
        }
    }

    /// Resolved preset/program label for a SoundFont or default GM track.
    ///
    /// When a SoundFont bank is loaded, returns `Some` only if that bank
    /// actually defines a preset for `(track.channel, track.bank, track.program)`
    /// (avoiding misleading GM labels on single-instrument banks such as a
    /// solo piano SoundFont). Returns `None` for VST plugins or for the
    /// built-in synth on default piano `(channel != 9, bank == 0, program == 0)`.
    pub fn track_preset_name(&self, track: &Track) -> Option<String> {
        if let Some(path) = &track.instrument
            && !is_soundfont_path(path)
        {
            return None;
        }
        if let Some(bank) = self.active_soundfont_bank(track) {
            return bank
                .preset_name(track.channel, track.bank, track.program)
                .map(str::to_string);
        }
        if track.channel == DRUM_CHANNEL || track.program != 0 || track.bank != 0 {
            return Some(gm::program_name(track.channel, track.program).to_string());
        }
        None
    }

    /// Start downloading Surf's default GM SoundFont (`A320U.sf2`) on a
    /// background worker thread with SHA-256 verification and progress updates.
    pub fn start_default_soundfont_download(&mut self) {
        if self.sf_download_rx.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.sf_download_rx = Some(rx);
        self.sf_download_cancel = Some(cancel);
        self.default_sf_download = SoundFontDownloadState::Downloading {
            downloaded_bytes: 0,
            total_bytes: Some(DEFAULT_GM_SOUNDFONT.expected_bytes),
        };
        self.status = format!(
            "Downloading {} ({:.1} MB)…",
            DEFAULT_GM_SOUNDFONT.display_name,
            DEFAULT_GM_SOUNDFONT.expected_bytes as f64 / (1024.0 * 1024.0)
        );
        std::thread::spawn(move || {
            let tx_progress = tx.clone();
            let result = soundfont::download_default_soundfont(Some(&cancel_worker), |progress| {
                let _ = tx_progress.send(SoundFontDownloadEvent::Progress(progress));
            });
            let _ = tx.send(SoundFontDownloadEvent::Done(result));
        });
    }

    /// Cancel an in-flight default SoundFont download.
    pub fn cancel_default_soundfont_download(&mut self) {
        if let Some(cancel) = self.sf_download_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.sf_download_rx = None;
        self.default_sf_download = SoundFontDownloadState::Idle;
        let fallback = self
            .default_soundfont_name()
            .unwrap_or("built-in piano")
            .to_string();
        self.status = format!("A320U SoundFont download cancelled · using {fallback}");
    }

    fn poll_soundfont_download(&mut self) {
        let Some(rx) = self.sf_download_rx.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(SoundFontDownloadEvent::Progress(p)) => {
                    self.default_sf_download = SoundFontDownloadState::Downloading {
                        downloaded_bytes: p.downloaded_bytes,
                        total_bytes: p.total_bytes,
                    };
                }
                Ok(SoundFontDownloadEvent::Done(Ok(path))) => {
                    self.sf_download_cancel = None;
                    self.default_sf_download = SoundFontDownloadState::Idle;
                    self.soundfont_scan = soundfont::scan_soundfonts();
                    self.spawn_default_soundfont_load(path);
                    self.status = format!("Loading {}…", DEFAULT_GM_SOUNDFONT.display_name);
                    return;
                }
                Ok(SoundFontDownloadEvent::Done(Err(err))) => {
                    self.sf_download_cancel = None;
                    let msg = format!("{err:#}");
                    self.default_sf_download = SoundFontDownloadState::Failed(msg.clone());
                    let fallback = self
                        .default_soundfont_name()
                        .unwrap_or("built-in piano")
                        .to_string();
                    self.status = format!("A320U download failed ({msg}) · using {fallback}");
                    return;
                }
                Err(TryRecvError::Empty) => {
                    self.sf_download_rx = Some(rx);
                    return;
                }
                Err(TryRecvError::Disconnected) => {
                    self.sf_download_cancel = None;
                    if matches!(
                        self.default_sf_download,
                        SoundFontDownloadState::Downloading { .. }
                    ) {
                        self.default_sf_download = SoundFontDownloadState::Failed(
                            "download worker stopped unexpectedly".to_string(),
                        );
                    }
                    return;
                }
            }
        }
    }

    /// Set or clear the default sampled piano SoundFont and immediately update
    /// slot 0 plus every active built-in piano slot to match.
    pub fn set_default_soundfont(&mut self, bank: Option<SoundFontBank>) {
        self.pending_default_soundfont = None;
        self.default_soundfont = bank;
        self.refresh_piano_slots();
        self.evict_unused_soundfonts();
    }

    fn is_piano_sounding(&self) -> bool {
        self.engine.playing
            || self.audio.status().playing
            || !self.live_notes.is_empty()
            || self.sustain
            || !self.sustained_keys.is_empty()
    }

    fn apply_default_soundfont_when_idle(&mut self, bank: SoundFontBank) {
        if self.is_piano_sounding() {
            self.pending_default_soundfont = Some(bank);
        } else {
            self.set_default_soundfont(Some(bank));
        }
    }

    fn apply_pending_default_soundfont_if_idle(&mut self) {
        if !self.is_piano_sounding()
            && let Some(bank) = self.pending_default_soundfont.take()
        {
            self.set_default_soundfont(Some(bank));
        }
    }

    fn build_piano_instrument(&self, sample_rate: u32) -> Box<dyn Instrument> {
        if let Some(bank) = &self.default_soundfont
            && let Ok(inst) = bank.instantiate(sample_rate)
        {
            return Box::new(inst);
        }
        Box::new(piano(sample_rate))
    }

    fn refresh_piano_slots(&mut self) {
        let sample_rate = self.audio.sample_rate();
        self.audio
            .set_slot(0, Some(self.build_piano_instrument(sample_rate)));
        self.rack.sent_program.retain(|(s, _), _| *s != 0);
        for slot in 1..self.rack.slots.len() {
            if matches!(self.rack.slots[slot], Some(Source::Piano(_))) {
                self.audio
                    .set_slot(slot as u8, Some(self.build_piano_instrument(sample_rate)));
                self.rack
                    .sent_program
                    .retain(|(s, _), _| *s as usize != slot);
            }
        }
        self.send_plan();
    }

    /// Number of wanted plugins currently loading in the background.
    pub fn loading_plugin_count(&self) -> usize {
        self.loading_plugins
            .iter()
            .filter(|(path, pending)| {
                pending.project_gen == self.project_gen && self.is_load_wanted(path, pending)
            })
            .count()
    }

    /// Number of wanted SoundFonts currently loading in the background.
    pub fn loading_soundfont_count(&self) -> usize {
        self.loading_soundfonts
            .iter()
            .filter(|(path, pending)| self.is_sf_load_wanted(path, pending))
            .count()
    }

    fn is_load_wanted(&self, path: &Path, pending: &PendingLoad) -> bool {
        pending
            .assign_tracks
            .iter()
            .any(|&id| self.project.track(id).is_some())
            || self
                .project
                .tracks
                .iter()
                .any(|t| t.instrument.as_deref() == Some(path) && !self.rack.failed.contains(path))
    }

    fn is_track_sf_load_wanted(&self, path: &Path, pending: &PendingSoundFontLoad) -> bool {
        pending
            .assign_tracks
            .iter()
            .any(|&id| self.project.track(id).is_some())
            || self
                .project
                .tracks
                .iter()
                .any(|t| t.instrument.as_deref() == Some(path) && !self.rack.failed.contains(path))
    }

    fn is_sf_load_wanted(&self, path: &Path, pending: &PendingSoundFontLoad) -> bool {
        pending.set_as_default || self.is_track_sf_load_wanted(path, pending)
    }

    fn max_plugin_hosts(&self) -> usize {
        self.rack.slots.len().saturating_sub(1)
    }

    /// Whether another plugin host load can be spawned right now: there must
    /// be a free instrument slot beyond wanted loads AND total live + in-flight
    /// helpers (including obsolete ones still finishing) must stay bounded.
    fn has_plugin_load_capacity(&self) -> bool {
        self.rack.free_slot_count() > self.loading_plugin_count()
            && self.rack.hosts.len() + self.loading_plugins.len() < self.max_plugin_hosts()
    }

    fn snapshot_track_instruments(&self) -> Vec<(Id, Option<PathBuf>)> {
        self.project
            .tracks
            .iter()
            .map(|t| (t.id, t.instrument.clone()))
            .collect()
    }

    /// Drop pending `load_vst_path` / `load_soundfont_path` assignments for any
    /// track that was deleted or whose instrument was changed by an edit, Undo,
    /// or Redo.
    fn invalidate_pending_assignments_after_edit(&mut self, before: &[(Id, Option<PathBuf>)]) {
        for pending in self.loading_plugins.values_mut() {
            pending.assign_tracks.retain(|&id| {
                self.project.track(id).is_some_and(|after| {
                    before
                        .iter()
                        .find(|(bid, _)| *bid == id)
                        .is_some_and(|(_, prev)| *prev == after.instrument)
                })
            });
        }
        for pending in self.loading_soundfonts.values_mut() {
            pending.assign_tracks.retain(|&id| {
                self.project.track(id).is_some_and(|after| {
                    before
                        .iter()
                        .find(|(bid, _)| *bid == id)
                        .is_some_and(|(_, prev)| *prev == after.instrument)
                })
            });
        }
        self.pump_soundfont_loads();
    }

    /// Whether an asynchronous project save is currently running.
    pub fn is_saving(&self) -> bool {
        self.saving
    }

    /// Take the outcome of the most recently finished asynchronous save.
    pub fn take_save_outcome(&mut self) -> Option<SaveOutcome> {
        self.last_save_outcome.take()
    }

    /// Give every track the instrument it names: start plugin hosts that are
    /// new in the background, stop ones no track uses off-thread, add or drop
    /// built-in pianos, then send the engine each track's route and gain.
    pub fn sync_instruments(&mut self) {
        self.sync_instruments_inner(None);
    }

    fn sync_instruments_inner(&mut self, timeline: Option<Timeline>) {
        let sample_rate = self.audio.sample_rate();
        self.retiring_hosts.retain(|_, sigs| {
            sigs.retain(|s| !s.is_done());
            !sigs.is_empty()
        });
        for writers in self.parked_files.values_mut() {
            writers.retain(|s| !s.is_done());
        }
        let wanted: Vec<Source> = self
            .project
            .tracks
            .iter()
            .map(|t| rack::wanted(t, &self.rack.failed))
            .collect();

        // Drop what no track wants any more.
        for slot in 1..self.rack.slots.len() {
            let Some(source) = self.rack.slots[slot].clone() else {
                continue;
            };
            if wanted.contains(&source) {
                continue;
            }
            self.audio.set_slot(slot as u8, None);
            self.rack.slots[slot] = None;
            if let Source::Plugin(path) = source
                && let Some(i) = self.rack.hosts.iter().position(|h| h.path == path)
            {
                let host = self.rack.hosts.remove(i);
                // Park its state and shut down off the UI thread so undo can
                // bring it back as it was without stalling the UI.
                let parked = self.parked_state_path(&path);
                let done = host.handle.park_and_shutdown_async(parked.clone());
                self.record_parked_writer(parked, done.clone());
                self.record_retiring(path, done);
            }
            self.rack.sent_cc7.retain(|(s, _), _| *s as usize != slot);
            self.rack
                .sent_program
                .retain(|(s, _), _| *s as usize != slot);
        }

        // Kick off background loads for any wanted plugins or SoundFonts first
        // so we know how many slots to keep reserved when assigning in-process
        // instruments.
        let mut seen: Vec<Source> = Vec::new();
        for source in &wanted {
            if seen.contains(source) || self.rack.slots.contains(&Some(source.clone())) {
                continue;
            }
            seen.push(source.clone());
            match source {
                Source::Plugin(path) => {
                    if self.loading_plugins.contains_key(path) {
                        continue;
                    }
                    if !self.has_plugin_load_capacity() {
                        continue;
                    }
                    self.spawn_plugin_load(path.clone(), None, false);
                }
                Source::SoundFont(_, path) => {
                    if self.soundfonts.contains_key(path)
                        || self.loading_soundfonts.contains_key(path)
                    {
                        continue;
                    }
                    self.spawn_soundfont_load(path.clone(), None, false, false);
                }
                Source::Piano(_) => {}
            }
        }

        // Assign slots to cached SoundFonts and built-in pianos while preserving
        // room for in-flight plugin loads; tracks waiting on a loading plugin or
        // SoundFont fall back to the spare piano (slot 0) until ready.
        let reserved = self.loading_plugin_count();
        let mut seen_in_process: Vec<Source> = Vec::new();
        for source in wanted {
            if seen_in_process.contains(&source) || self.rack.slots.contains(&Some(source.clone()))
            {
                continue;
            }
            match &source {
                Source::SoundFont(_, path) => {
                    seen_in_process.push(source.clone());
                    let Some(bank) = self.soundfonts.get(path) else {
                        continue;
                    };
                    let Some(slot) = self.rack.free_slot_reserving(reserved) else {
                        continue;
                    };
                    match bank.instantiate(sample_rate) {
                        Ok(inst) => {
                            self.audio.set_slot(slot, Some(Box::new(inst)));
                            self.rack.slots[slot as usize] = Some(source);
                            self.rack.sent_program.retain(|(s, _), _| *s != slot);
                        }
                        Err(err) => {
                            self.rack.failed.insert(path.clone());
                            self.status = format!("Could not initialize {}: {err:#}", bank.name());
                        }
                    }
                }
                Source::Piano(_) => {
                    seen_in_process.push(source.clone());
                    let Some(slot) = self.rack.free_slot_reserving(reserved) else {
                        // The spare piano plays it.
                        continue;
                    };
                    self.audio
                        .set_slot(slot, Some(self.build_piano_instrument(sample_rate)));
                    self.rack.slots[slot as usize] = Some(source);
                    self.rack.sent_program.retain(|(s, _), _| *s != slot);
                }
                Source::Plugin(_) => {}
            }
        }
        self.evict_unused_soundfonts();
        self.send_plan_with_timeline(timeline);
    }

    /// Routes, slot gains and channel volumes for the current project.
    fn send_plan(&mut self) {
        self.send_plan_with_timeline(None);
    }

    fn send_plan_with_timeline(&mut self, timeline: Option<Timeline>) {
        let plan = rack::plan(&self.project, &self.rack.slots, &self.rack.failed);
        // Live input plays the record-armed track, else the selected one.
        let input = self
            .armed_track()
            .or(self.input_track)
            .and_then(|id| self.project.tracks.iter().position(|t| t.id == id))
            .unwrap_or(0);
        // Routes, input, and any updated timeline go in one command so neither
        // live nor playback sustain passes through an intermediate mismatch.
        match timeline {
            Some(timeline) => self.audio.send(Command::SetRoutesAndTimeline {
                routes: plan.routes,
                input: input as u16,
                timeline,
            }),
            None => self.audio.send(Command::SetRoutesAndInput {
                routes: plan.routes,
                input: input as u16,
            }),
        }
        for (slot, gain) in plan.gains {
            self.audio.send(Command::SetSlotGain { slot, gain });
        }
        for (slot, channel, value) in plan.cc7 {
            if self.rack.sent_cc7.insert((slot, channel), value) != Some(value) {
                self.audio.send(Command::ControlChange {
                    slot,
                    channel,
                    controller: 7,
                    value,
                });
            }
        }
        for (slot, channel, bank, program) in plan.programs {
            if self
                .rack
                .sent_program
                .insert((slot, channel), (bank, program))
                != Some((bank, program))
            {
                self.audio.send(Command::ProgramChange {
                    slot,
                    channel,
                    bank,
                    program,
                });
            }
        }
    }

    fn record_retiring(&mut self, path: PathBuf, done: DoneSignal) {
        let entry = self.retiring_hosts.entry(path).or_default();
        entry.retain(|s| !s.is_done());
        if !done.is_done() {
            entry.push(done);
        }
    }

    fn retiring_signals(&self, path: &Path) -> Vec<DoneSignal> {
        self.retiring_hosts
            .get(path)
            .map(|sigs| sigs.iter().filter(|s| !s.is_done()).cloned().collect())
            .unwrap_or_default()
    }

    fn record_parked_writer(&mut self, parked: PathBuf, writer: DoneSignal) {
        let writers = self.parked_files.entry(parked).or_default();
        writers.retain(|s| !s.is_done());
        if !writer.is_done() {
            writers.push(writer);
        }
    }

    /// Spawn a background plugin host load, restoring the project's state,
    /// parked state (after waiting for any in-flight unload/park of the same
    /// plugin), or saved plugin state.
    fn spawn_plugin_load(
        &mut self,
        path: PathBuf,
        assign_track: Option<Id>,
        clear_history_if_clean: bool,
    ) {
        let project_gen = self.project_gen;
        let sample_rate = self.audio.sample_rate();
        let backend = Arc::clone(&self.plugin_backend);
        let load_tx = self.load_tx.clone();
        let parked = self.parked_state_path(&path);
        let saved = vst_state_path_for(&path);
        let project_state = self.project_states.get(&path).cloned();
        let wait_for_retire = self.retiring_signals(&path);
        let load_done = DoneSignal::new();
        let load_done_bg = load_done.clone();
        if project_state.is_some() {
            self.record_parked_writer(parked.clone(), load_done.clone());
        }

        let mut assign_tracks = Vec::new();
        if let Some(track) = assign_track {
            assign_tracks.push(track);
        }
        self.loading_plugins.insert(
            path.clone(),
            PendingLoad {
                project_gen,
                assign_tracks,
                clear_history_if_clean,
                done: load_done,
            },
        );

        std::thread::spawn(move || {
            let _done_guard = SignalOnDrop(load_done_bg);
            for done in wait_for_retire {
                done.wait();
            }
            let used_project_state = if let Some(blob) = project_state {
                let _ = surf_core::document::write_atomic(&parked, &blob);
                true
            } else {
                false
            };
            let state = if parked.exists() {
                Some(parked)
            } else if std::env::var_os("SURF_NO_STATE").is_none() && saved.exists() {
                Some(saved)
            } else {
                None
            };
            let result = backend
                .load(&path, sample_rate, state.as_deref())
                .map(HostHandle::spawn);
            if let Err(mpsc::SendError(done)) = load_tx.send(PluginLoadDone {
                path,
                project_gen,
                state_used: state,
                used_project_state,
                result,
            }) && let Ok((handle, _, _)) = done.result
            {
                // Session was dropped while this load was in flight: tear the
                // orphaned host down before signaling completion.
                handle.shutdown_async().wait();
            }
        });
    }

    fn spawn_default_soundfont_load(&mut self, path: PathBuf) {
        let path = std::path::absolute(&path).unwrap_or(path);
        if let Some(bank) = self.soundfonts.get(&path).cloned() {
            self.apply_default_soundfont_when_idle(bank);
            return;
        }
        if let Some(pending) = self.loading_soundfonts.get_mut(&path) {
            pending.set_as_default = true;
            self.pump_soundfont_loads();
            return;
        }
        self.spawn_soundfont_load(path, None, false, true);
    }

    fn spawn_soundfont_load(
        &mut self,
        path: PathBuf,
        assign_track: Option<Id>,
        clear_history_if_clean: bool,
        set_as_default: bool,
    ) {
        let mut assign_tracks = Vec::new();
        if let Some(track) = assign_track {
            assign_tracks.push(track);
        }
        let seq = self.sf_load_seq;
        self.sf_load_seq += 1;
        self.loading_soundfonts.insert(
            path,
            PendingSoundFontLoad {
                assign_tracks,
                clear_history_if_clean,
                set_as_default,
                started: false,
                seq,
            },
        );
        self.pump_soundfont_loads();
    }

    /// Drop queued (not-yet-started) SoundFont loads that are no longer wanted
    /// and start queued loads up to `MAX_CONCURRENT_SOUNDFONT_LOADS`.
    fn pump_soundfont_loads(&mut self) {
        let obsolete: Vec<PathBuf> = self
            .loading_soundfonts
            .iter()
            .filter(|(path, pending)| !pending.started && !self.is_sf_load_wanted(path, pending))
            .map(|(path, _)| path.clone())
            .collect();
        for path in obsolete {
            self.loading_soundfonts.remove(&path);
            self.finish_pending_open_for(&path, None);
        }

        let mut running = self
            .loading_soundfonts
            .values()
            .filter(|p| p.started)
            .count();
        while running < MAX_CONCURRENT_SOUNDFONT_LOADS {
            let next = self
                .loading_soundfonts
                .iter()
                .filter(|(_, p)| !p.started)
                .min_by_key(|(_, p)| (!p.set_as_default, p.seq))
                .map(|(path, _)| path.clone());
            let Some(path) = next else {
                break;
            };
            if let Some(pending) = self.loading_soundfonts.get_mut(&path) {
                pending.started = true;
            }
            running += 1;
            let tx = self.sf_load_tx.clone();
            std::thread::spawn(move || {
                // Guard against panics inside rustysynth on corrupt `.sf2`
                // files so the single-worker queue slot is always released.
                let result = run_soundfont_load_caught(|| SoundFontBank::load(&path));
                let _ = tx.send(SoundFontLoadDone { path, result });
            });
        }
    }

    /// Drop cached SoundFont banks not referenced by any current track, the
    /// active/deferred default piano, or any pending load so auditioning large
    /// `.sf2` files or switching projects does not accumulate unbounded memory.
    fn evict_unused_soundfonts(&mut self) {
        let default_path = self
            .default_soundfont
            .as_ref()
            .and_then(|b| b.path().map(Path::to_path_buf));
        let pending_default_path = self
            .pending_default_soundfont
            .as_ref()
            .and_then(|b| b.path().map(Path::to_path_buf));
        let tracks = &self.project.tracks;
        let loading = &self.loading_soundfonts;
        self.soundfonts.retain(|path, _| {
            default_path.as_deref() == Some(path.as_path())
                || pending_default_path.as_deref() == Some(path.as_path())
                || loading.contains_key(path)
                || tracks
                    .iter()
                    .any(|t| t.instrument.as_deref() == Some(path.as_path()))
        });
    }

    fn register_soundfont_scan_entry(&mut self, path: &Path, name: &str) {
        if self.soundfont_scan.iter().any(|e| e.path == path) {
            return;
        }
        let size_bytes = std::fs::metadata(path).map_or(0, |m| m.len());
        self.soundfont_scan.push(SoundFontEntry {
            name: name.to_string(),
            path: path.to_path_buf(),
            size_bytes,
        });
        self.soundfont_scan.sort_by_key(|a| a.name.to_lowercase());
    }

    fn poll_soundfont_loads(&mut self) {
        while let Ok(done) = self.sf_load_rx.try_recv() {
            let Some(pending) = self.loading_soundfonts.remove(&done.path) else {
                continue;
            };
            let wanted_by_track = self.is_track_sf_load_wanted(&done.path, &pending);
            match done.result {
                Err(err) => {
                    if wanted_by_track {
                        self.rack.failed.insert(done.path.clone());
                        let handled_by_open = self
                            .finish_pending_open_for(&done.path, Some(plugin_label(&done.path)));
                        if !handled_by_open {
                            self.status =
                                format!("Could not load {}: {err:#}", plugin_label(&done.path));
                        }
                        self.sync_instruments();
                    } else {
                        self.finish_pending_open_for(&done.path, None);
                        if pending.set_as_default {
                            self.status = format!(
                                "Could not load default piano SoundFont {}: {err:#} — using built-in piano",
                                plugin_label(&done.path)
                            );
                        }
                    }
                }
                Ok(bank) => {
                    let name = bank.name().to_string();
                    self.register_soundfont_scan_entry(&done.path, &name);
                    if !pending.set_as_default && !wanted_by_track {
                        // Superseded while parsing (e.g. user picked another
                        // instrument or opened a different project): drop
                        // without caching the unused bank.
                        self.finish_pending_open_for(&done.path, None);
                        continue;
                    }
                    self.soundfonts.insert(done.path.clone(), bank.clone());

                    if pending.set_as_default {
                        // Do not auto-download A320U.sf2 when the user already
                        // has a dedicated piano SoundFont installed; keep their
                        // bank intact and let them opt in via the Library
                        // upgrade banner if they want full GM instruments.
                        self.apply_default_soundfont_when_idle(bank);
                    }

                    let assign_tracks: Vec<Id> = pending
                        .assign_tracks
                        .into_iter()
                        .filter(|id| self.project.track(*id).is_some())
                        .collect();
                    let was_clean = !self.history.is_dirty();
                    for track in &assign_tracks {
                        self.set_instrument(*track, Some(done.path.clone()));
                    }
                    if pending.clear_history_if_clean && was_clean && !assign_tracks.is_empty() {
                        self.history.clear();
                    }
                    // If tracks already referenced this SoundFont (e.g. from
                    // open_project or Undo), bind their slots now.
                    if wanted_by_track {
                        self.sync_instruments();
                    }
                    let handled_by_open = self.finish_pending_open_for(&done.path, None);
                    if !handled_by_open && !assign_tracks.is_empty() {
                        self.status = format!("Loaded SoundFont {name}");
                    }
                }
            }
        }
        self.pump_soundfont_loads();
    }

    fn finish_pending_open_for(&mut self, path: &Path, failed_name: Option<String>) -> bool {
        let Some(open) = self.pending_open.as_mut() else {
            return false;
        };
        if open.project_gen != self.project_gen || !open.remaining.remove(path) {
            return false;
        }
        if let Some(name) = failed_name {
            open.failed.insert(name);
        }
        if open.remaining.is_empty() {
            let open = self.pending_open.take().unwrap();
            self.status = if open.failed.is_empty() {
                format!(
                    "Opened {} · {} track{}",
                    open.project_name,
                    open.track_count,
                    if open.track_count == 1 { "" } else { "s" }
                )
            } else {
                let missing: Vec<String> = open.failed.into_iter().collect();
                format!(
                    "Opened {} · {} not available here, playing the piano instead",
                    open.project_name,
                    missing.join(", ")
                )
            };
        }
        true
    }

    fn poll_plugin_loads(&mut self) {
        while let Ok(done) = self.load_rx.try_recv() {
            if done.project_gen != self.project_gen {
                if let Ok((handle, _, _)) = done.result {
                    let _ = handle.shutdown_async();
                }
                continue;
            }
            let Some(pending) = self.loading_plugins.remove(&done.path) else {
                if let Ok((handle, _, _)) = done.result {
                    let _ = handle.shutdown_async();
                }
                continue;
            };
            match done.result {
                Err(err) => {
                    self.rack.failed.insert(done.path.clone());
                    let handled_by_open =
                        self.finish_pending_open_for(&done.path, Some(plugin_label(&done.path)));
                    if !handled_by_open {
                        self.status = load_failure(&done.path, &err);
                    }
                    // Tracks referencing this failed plugin now want dedicated
                    // piano slots instead of the spare piano.
                    self.sync_instruments();
                }
                Ok((handle, name, instrument)) => {
                    let assign_tracks: Vec<Id> = pending
                        .assign_tracks
                        .into_iter()
                        .filter(|id| self.project.track(*id).is_some())
                        .collect();
                    let still_wanted = !assign_tracks.is_empty()
                        || self
                            .project
                            .tracks
                            .iter()
                            .any(|t| t.instrument.as_ref() == Some(&done.path));
                    if !still_wanted {
                        let _ = handle.shutdown_async();
                        self.finish_pending_open_for(&done.path, None);
                        // Removing this obsolete load freed concurrency capacity
                        // for any deferred wanted plugins.
                        self.sync_instruments();
                        continue;
                    }
                    if self.rack.host(&done.path).is_some() {
                        let _ = handle.shutdown_async();
                        self.finish_pending_open_for(&done.path, None);
                        continue;
                    }
                    let Some(slot) = self.rack.free_slot() else {
                        let _ = handle.shutdown_async();
                        self.status = "Every instrument slot is in use".to_string();
                        self.finish_pending_open_for(&done.path, None);
                        continue;
                    };
                    if done.used_project_state {
                        self.project_states.remove(&done.path);
                    }
                    self.audio.set_slot(slot, Some(instrument));
                    self.rack.hosts.push(Host {
                        path: done.path.clone(),
                        name: name.clone(),
                        handle,
                        slot,
                    });
                    self.rack.slots[slot as usize] = Some(Source::Plugin(done.path.clone()));

                    let mut loaded_status = match &done.state_used {
                        Some(state) => format!("Loaded {name} (state from {})", state.display()),
                        None => format!("Loaded {name}"),
                    };
                    let has_editor = surf_plugin::format::detect(&done.path)
                        .is_none_or(surf_plugin::format::Format::has_editor);
                    if !has_editor {
                        loaded_status.push_str(" · no editor on this platform yet");
                    }

                    let was_clean = !self.history.is_dirty();
                    let mut assigned_any = false;
                    for track in assign_tracks {
                        if self.project.track(track).is_some() {
                            self.set_instrument(track, Some(done.path.clone()));
                            assigned_any = true;
                        }
                    }
                    if assigned_any && pending.clear_history_if_clean && was_clean {
                        self.history.clear();
                    }
                    // Always refresh routing after attaching a host, even when
                    // `assign_tracks` only re-selected an instrument already set
                    // on its track (whose `set_instrument` is a no-op).
                    self.sync_instruments();

                    let handled_by_open = self.finish_pending_open_for(&done.path, None);
                    if !handled_by_open {
                        let shared = self
                            .project
                            .tracks
                            .iter()
                            .filter(|t| t.instrument.as_ref() == Some(&done.path))
                            .count();
                        if assigned_any && shared > 1 {
                            loaded_status.push_str(&format!(
                                " · shared by {shared} tracks, each on its own MIDI channel"
                            ));
                        }
                        self.status = loaded_status;
                        if assigned_any
                            && has_editor
                            && shared == 1
                            && std::env::var_os("SURF_NO_EDITOR").is_none()
                        {
                            self.open_vst_editor_for(&done.path);
                        }
                    }
                }
            }
        }
    }

    /// Arm a track for recording; live input then plays its instrument.
    pub fn set_record_arm(&mut self, track: Option<Id>) {
        self.record_arm = track;
        self.send_plan();
    }

    /// The track live input plays: the one selected in the editor.
    pub fn set_input_track(&mut self, track: Option<Id>) {
        if self.input_track != track {
            self.input_track = track;
            self.send_plan();
        }
    }

    /// Apply an edit as one undo step and refresh playback.
    pub fn apply(&mut self, label: &str, edit: Edit) {
        let before = self.snapshot_track_instruments();
        self.history.apply(&mut self.project, label, edit);
        self.invalidate_pending_assignments_after_edit(&before);
        self.project_changed();
    }

    /// Apply a drag's current state; see [`History::preview`].
    pub fn preview(&mut self, label: &str, edit: Edit) {
        self.history.preview(&mut self.project, label, edit);
        self.project_rev = self.project_rev.wrapping_add(1).max(1);
        // Drags are heard while they move: notes and regions where they are
        // now, and a fader at its current level.
        let timeline = self.project.timeline();
        let next = (timeline != self.timeline).then(|| timeline.clone());
        self.send_plan_with_timeline(next);
        self.timeline = timeline;
    }

    /// End a drag started with [`Session::preview`].
    pub fn commit(&mut self) {
        self.history.commit();
        self.project_changed();
    }

    pub fn undo(&mut self) {
        let before = self.snapshot_track_instruments();
        self.status = match self.history.undo(&mut self.project) {
            Some(label) => format!("Undo {label}"),
            None => "Nothing to undo".to_string(),
        };
        self.invalidate_pending_assignments_after_edit(&before);
        self.project_changed();
    }

    pub fn redo(&mut self) {
        let before = self.snapshot_track_instruments();
        self.status = match self.history.redo(&mut self.project) {
            Some(label) => format!("Redo {label}"),
            None => "Nothing to redo".to_string(),
        };
        self.invalidate_pending_assignments_after_edit(&before);
        self.project_changed();
    }

    /// Open a MIDI file and start playing it.
    ///
    /// File pickers live in the shell: GPUI's prompts are asynchronous, and a
    /// blocking native dialog run from an event handler re-enters GPUI and
    /// panics ("RefCell already borrowed").
    pub fn load_midi_path(&mut self, path: &Path) {
        let is_midi = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("mid") || e.eq_ignore_ascii_case("midi"));
        if !is_midi {
            self.status = format!("{} is not a .surf, .mid or .midi file", path.display());
            return;
        }
        match surf_midi::smf::load(path) {
            Ok(song) => {
                let notes = song.note_count();
                self.set_project(Project::from_song(&song));
                self.audio.play(self.timeline.clone(), 0.0);
                self.status = format!(
                    "Loaded {} · {} notes on {} track{} · {:.1}s",
                    self.project.name,
                    notes,
                    self.project.tracks.len(),
                    if self.project.tracks.len() == 1 {
                        ""
                    } else {
                        "s"
                    },
                    self.timeline.duration
                );
            }
            Err(err) => self.status = format!("Could not load MIDI: {err:#}"),
        }
    }

    /// Save the project and every plugin's state to `path` (a `.surf` file).
    ///
    /// When no plugin hosts need to be queried, this writes immediately and
    /// returns [`Saved::Yes`] or [`Saved::Failed`]. When plugin hosts are
    /// active (or parking), state capture and writing run on a background
    /// thread and this returns [`Saved::Pending`].
    pub fn save_project_to(&mut self, path: PathBuf) -> Saved {
        if self.saving {
            self.status = "Already saving · wait for it to finish".to_string();
            return Saved::Failed;
        }
        if self.is_loading_plugins() || self.is_loading_track_soundfonts() {
            self.status = "Wait for instruments to finish loading before saving".to_string();
            return Saved::Failed;
        }
        // Seal any open drag before snapshotting project & history serial.
        self.history.commit();
        let history_serial = self.history.current_serial();
        let touch_gen = self.plugins_touch_gen;
        let save_gen = self.save_gen;

        let mut fallback_states: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
        let mut parked_fallbacks: Vec<(PathBuf, PathBuf, Vec<DoneSignal>)> = Vec::new();
        let mut seen_fallback = HashSet::new();
        for t in &self.project.tracks {
            if let Some(p) = &t.instrument
                && !is_soundfont_path(p)
                && seen_fallback.insert(p.clone())
            {
                if let Some(blob) = self.project_states.get(p) {
                    fallback_states.insert(p.clone(), blob.clone());
                } else {
                    let parked = self.parked_state_path(p);
                    let wait = self.retiring_signals(p);
                    parked_fallbacks.push((p.clone(), parked, wait));
                }
            }
        }

        let needs_async = !self.rack.hosts.is_empty()
            || parked_fallbacks.iter().any(|(_, _, wait)| !wait.is_empty());

        if !needs_async {
            let mut plugin_states = fallback_states;
            for (p, parked, _) in parked_fallbacks {
                if !plugin_states.contains_key(&p)
                    && let Ok(blob) = std::fs::read(&parked)
                {
                    plugin_states.insert(p, blob);
                }
            }
            let doc = Document {
                project: self.project.clone(),
                plugin_states,
            };
            return match doc.save(&path) {
                Ok(()) => {
                    self.history.mark_saved_at(history_serial);
                    self.project_path = Some(path.clone());
                    self.plugins_touched = false;
                    self.status = format!("Saved {}", path.display());
                    Saved::Yes
                }
                Err(err) => {
                    self.status = format!("Could not save: {err:#}");
                    Saved::Failed
                }
            };
        }

        // Enqueue every active host's state capture on the UI thread BEFORE
        // returning so a subsequent unload queues `ParkAndShutdown` behind the
        // capture in each host's FIFO worker channel.
        let hosts: Vec<_> = self
            .rack
            .hosts
            .iter()
            .map(|h| {
                let n = NEXT_SAVE_TMP.fetch_add(1, Ordering::Relaxed);
                let tmp = self
                    .parked_state_path(&h.path)
                    .with_extension(format!("save-{n}"));
                let rx = h.handle.sender().queue_capture_state(tmp);
                (h.path.clone(), h.name.clone(), rx)
            })
            .collect();
        let project = self.project.clone();
        let (tx, rx) = mpsc::channel();
        self.save_rx = Some(rx);
        self.saving = true;
        self.editors_open_during_save = self
            .rack
            .hosts
            .iter()
            .filter(|h| h.handle.editor_open())
            .map(|h| h.path.clone())
            .collect();
        self.last_save_outcome = None;
        self.status = format!("Saving {}…", path.display());

        std::thread::spawn(move || {
            let mut plugin_states = BTreeMap::new();
            let mut failed = Vec::new();
            let mut editors_open_at_capture = HashSet::new();
            for (host_path, name, capture_rx) in hosts {
                let res = capture_rx
                    .recv()
                    .map_err(|_| anyhow::anyhow!("plugin host stopped before capturing state"))
                    .and_then(|r| r);
                match res {
                    Ok((blob, editor_open)) => {
                        if editor_open {
                            editors_open_at_capture.insert(host_path.clone());
                        }
                        plugin_states.insert(host_path, blob);
                    }
                    Err(err) => failed.push(format!("{name}: {err:#}")),
                }
            }
            // Plugins no track plays right now, or that failed to load or save,
            // keep the state they were opened or parked with.
            for (p, blob) in fallback_states {
                plugin_states.entry(p).or_insert(blob);
            }
            for (p, parked, wait) in parked_fallbacks {
                if let std::collections::btree_map::Entry::Vacant(e) = plugin_states.entry(p) {
                    for sig in wait {
                        sig.wait();
                    }
                    if let Ok(blob) = std::fs::read(&parked) {
                        e.insert(blob);
                    }
                }
            }
            let doc = Document {
                project,
                plugin_states,
            };
            let result = doc.save(&path);
            let _ = tx.send(ProjectSaveDone {
                save_gen,
                path,
                history_serial,
                touch_gen,
                editors_open_at_capture,
                failed,
                result,
            });
        });
        Saved::Pending
    }

    fn poll_project_save(&mut self) {
        let Some(rx) = self.save_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(done) => {
                self.saving = false;
                let mut editors_was_open = std::mem::take(&mut self.editors_open_during_save);
                if done.save_gen != self.save_gen {
                    return;
                }
                match done.result {
                    Ok(()) => {
                        self.history.mark_saved_at(done.history_serial);
                        self.project_path = Some(done.path.clone());
                        if done.failed.is_empty() {
                            editors_was_open.extend(done.editors_open_at_capture);
                            let currently_open: HashSet<PathBuf> = self
                                .rack
                                .hosts
                                .iter()
                                .filter(|h| h.handle.editor_open())
                                .map(|h| h.path.clone())
                                .collect();
                            let touched_mid_save = self.plugins_touch_gen != done.touch_gen;
                            let editor_was_open =
                                !editors_was_open.is_empty() || !currently_open.is_empty();
                            let editor_closed_mid_save =
                                editors_was_open.iter().any(|p| !currently_open.contains(p));
                            if !touched_mid_save && !editor_was_open {
                                self.plugins_touched = false;
                            }
                            self.status = format!("Saved {}", done.path.display());
                            self.last_save_outcome = if self.history.is_dirty()
                                || touched_mid_save
                                || editor_closed_mid_save
                            {
                                Some(SaveOutcome::SavedWithPendingEdits)
                            } else {
                                Some(SaveOutcome::Saved)
                            };
                        } else {
                            // The file holds an older state for these plugins:
                            // their changes are not saved, so the project stays
                            // unsaved and closing it asks again.
                            self.mark_plugins_touched();
                            self.status = format!(
                                "Saved {} without the current plugin state for {}",
                                done.path.display(),
                                done.failed.join(", ")
                            );
                            self.last_save_outcome = Some(SaveOutcome::Failed);
                        }
                    }
                    Err(err) => {
                        self.status = format!("Could not save: {err:#}");
                        self.last_save_outcome = Some(SaveOutcome::Failed);
                    }
                }
            }
            Err(TryRecvError::Empty) => self.save_rx = Some(rx),
            Err(TryRecvError::Disconnected) => {
                self.saving = false;
                self.editors_open_during_save.clear();
                self.status = "Could not save: save thread stopped unexpectedly".to_string();
                self.last_save_outcome = Some(SaveOutcome::Failed);
            }
        }
    }

    /// Save to the file the project came from.
    pub fn save_project(&mut self) -> Saved {
        match self.project_path.clone() {
            Some(path) => self.save_project_to(path),
            None => Saved::NoFile,
        }
    }

    /// Open a `.surf` project: its tracks, their instruments, and each
    /// plugin's saved sound. Plugin hosts load asynchronously off the UI
    /// thread while their tracks fall back to the built-in piano.
    pub fn open_project(&mut self, path: &Path) {
        let doc = match Document::load(path) {
            Ok(doc) => doc,
            Err(err) => {
                self.status = format!("Could not open {}: {err:#}", path.display());
                return;
            }
        };
        self.stop_audio_keeping_pedals();
        // Every plugin restarts from the project's state; tear down old hosts
        // off the UI thread so opening never blocks.
        self.project_gen += 1;
        self.save_gen += 1;
        self.editors_open_during_save.clear();
        for (path, pending) in std::mem::take(&mut self.loading_plugins) {
            self.record_retiring(path, pending.done);
        }
        for pending in self.loading_soundfonts.values_mut() {
            pending.assign_tracks.clear();
            pending.clear_history_if_clean = false;
        }
        self.pending_open = None;
        for host in std::mem::take(&mut self.rack.hosts) {
            self.audio.set_slot(host.slot, None);
            self.rack.slots[host.slot as usize] = None;
            let sig = host.handle.shutdown_async();
            self.record_retiring(host.path, sig);
        }
        self.rack.sent_cc7.clear();
        self.rack.sent_program.clear();
        self.rack.failed.clear();
        self.project_states = doc.plugin_states;
        self.project = doc.project;
        self.history.clear();
        self.plugins_touched = false;
        self.record_arm = None;
        self.record_region = None;
        self.project_path = Some(path.to_path_buf());
        self.status = format!("Opening {}…", path.display());
        self.pump_soundfont_loads();
        self.project_changed();

        let mut loading: HashSet<PathBuf> = self
            .loading_plugins
            .iter()
            .filter(|(p, pending)| {
                pending.project_gen == self.project_gen && self.is_load_wanted(p, pending)
            })
            .map(|(p, _)| p.clone())
            .collect();
        loading.extend(
            self.loading_soundfonts
                .iter()
                .filter(|(p, pending)| self.is_track_sf_load_wanted(p, pending))
                .map(|(p, _)| p.clone()),
        );
        if loading.is_empty() {
            self.status = format!(
                "Opened {} · {} track{}",
                self.project.name,
                self.project.tracks.len(),
                if self.project.tracks.len() == 1 {
                    ""
                } else {
                    "s"
                }
            );
        } else {
            let names: Vec<String> = loading
                .iter()
                .map(|p| plugin_label(p))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            self.status = format!(
                "Opened {} · loading {}…",
                self.project.name,
                names.join(", ")
            );
            self.pending_open = Some(PendingOpen {
                project_gen: self.project_gen,
                project_name: self.project.name.clone(),
                track_count: self.project.tracks.len(),
                remaining: loading,
                failed: BTreeSet::new(),
            });
        }
    }

    /// Open either kind of file the Open dialog offers.
    pub fn open_path(&mut self, path: &Path) {
        let is_project = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case(document::EXTENSION));
        if is_project {
            self.open_project(path);
        } else {
            self.load_midi_path(path);
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.history.is_dirty() || self.plugins_touched
    }

    /// Suggested file name for an export, without extension.
    pub fn export_stem(&self) -> String {
        let name = if self.project.name.is_empty() {
            "surf-export"
        } else {
            self.project.name.as_str()
        };
        let clean: String = name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || " -_".contains(c) {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if clean.trim().is_empty() {
            "surf-export".to_string()
        } else {
            clean
        }
    }

    pub fn can_export_midi(&mut self) -> bool {
        let any = self.project.tracks.iter().any(|t| {
            t.regions
                .iter()
                .any(|r| !r.notes.is_empty() || !r.controls.is_empty())
        });
        if !any {
            self.status = "Nothing to export yet".to_string();
        }
        any
    }

    pub fn export_midi_to(&mut self, path: &Path) {
        let (song, warnings) = self.project.to_song_with_warnings();
        match surf_midi::smf::save(&song, path) {
            Ok(()) if warnings.is_empty() => {
                self.status = format!("MIDI exported to {}", path.display());
            }
            Ok(()) => {
                self.status = format!(
                    "MIDI exported to {} (patch conflict: {})",
                    path.display(),
                    warnings.join("; ")
                );
            }
            Err(err) => self.status = format!("MIDI export failed: {err:#}"),
        }
    }

    /// Update the project's persisted visual stage / video export settings as
    /// one undoable edit (no-op if unchanged after repair).
    pub fn set_visual_config(&mut self, f: impl FnOnce(&mut VisualConfig)) {
        let mut next = self.project.visual.clone();
        f(&mut next);
        next.repair();
        if next != self.project.visual {
            self.apply("Visual settings", Edit::SetVisual { config: next });
        }
    }

    pub fn can_cancel_render(&self) -> bool {
        self.rendering && self.render_cancel.is_some()
    }

    pub fn cancel_render(&mut self) {
        if let Some(cancel) = &self.render_cancel {
            cancel.store(true, Ordering::Relaxed);
            self.status = "Cancelling export…".to_string();
        }
    }

    pub fn can_export_wav(&mut self) -> bool {
        if self.rendering {
            self.status = "An export is already running · wait for it to finish".to_string();
            return false;
        }
        if self.is_loading_plugins() || self.is_loading_soundfonts() {
            self.status = "Wait for instruments to finish loading before rendering WAV".to_string();
            return false;
        }
        if self.timeline.notes.is_empty() {
            self.status = "Nothing to render yet".to_string();
            return false;
        }
        true
    }

    pub fn can_export_video(&mut self) -> bool {
        if self.rendering {
            self.status = "An export is already running · wait for it to finish".to_string();
            return false;
        }
        if self.is_loading_plugins() || self.is_loading_soundfonts() {
            self.status =
                "Wait for instruments to finish loading before exporting video".to_string();
            return false;
        }
        if self.timeline.notes.is_empty() {
            self.status = "Nothing to export yet".to_string();
            return false;
        }
        if find_ffmpeg().is_none() {
            self.status =
                "ffmpeg not found · install ffmpeg or set SURF_FFMPEG to export MP4".to_string();
            return false;
        }
        true
    }

    pub fn can_export_stage_png(&mut self) -> bool {
        if self.rendering {
            self.status = "An export is already running · wait for it to finish".to_string();
            return false;
        }
        true
    }

    fn prepare_audio_bounce(&mut self, tail_secs: f64) -> anyhow::Result<AudioBouncePlan> {
        let sample_rate = self.audio.sample_rate();
        let options = RenderOptions {
            sample_rate,
            tail_secs,
            gain: 1.0,
        };
        let plan = rack::plan(&self.project, &self.rack.slots, &self.rack.failed);
        let gain_of = |slot: u8| {
            plan.gains
                .iter()
                .find(|(s, _)| *s == slot)
                .map_or(1.0, |(_, g)| *g)
        };

        // One stem per slot, from the notes and timed controls routed to it.
        let mut by_slot: BTreeMap<u8, Timeline> = Default::default();
        for n in &self.timeline.notes {
            let slot = plan.routes.get(n.track as usize).map_or(0, |r| r.slot);
            let mut n = *n;
            if let Some(r) = plan.routes.get(n.track as usize) {
                n.channel = r.channel;
            }
            by_slot
                .entry(slot)
                .or_insert_with(|| Timeline {
                    notes: Vec::new(),
                    controls: Vec::new(),
                    duration: self.timeline.duration,
                })
                .notes
                .push(n);
        }
        for c in &self.timeline.controls {
            let slot = plan.routes.get(c.track as usize).map_or(0, |r| r.slot);
            let Some(slot_tl) = by_slot.get_mut(&slot) else {
                continue;
            };
            let mut c = *c;
            if let Some(r) = plan.routes.get(c.track as usize) {
                c.channel = r.channel;
            }
            slot_tl.controls.push(c);
        }
        // A directory per bounce, so one finishing never deletes another's stems.
        static NEXT_BOUNCE: AtomicU64 = AtomicU64::new(0);
        let n = NEXT_BOUNCE.fetch_add(1, Ordering::Relaxed);
        let stem_dir = std::env::temp_dir().join(format!("surf-stems-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&stem_dir)?;

        // Enqueue every plugin stem render on the UI thread BEFORE returning so
        // unloading a host mid-export queues `ParkAndShutdown` behind its render
        // job rather than ahead of it.
        let mut plugin_jobs = Vec::new();
        let mut pianos = Vec::new();
        for (slot, timeline) in by_slot {
            let stem = stem_dir.join(format!("slot-{slot}.wav"));
            match self.rack.hosts.iter().find(|h| h.slot == slot) {
                Some(host) => {
                    let notes = timeline
                        .notes
                        .iter()
                        .map(|n| RenderNote {
                            key: n.key,
                            velocity: n.velocity,
                            channel: n.channel,
                            start: n.start,
                            end: n.end,
                        })
                        .collect();
                    let timed_controls = timeline
                        .controls
                        .iter()
                        .map(|c| RenderControl {
                            controller: c.controller,
                            value: c.value,
                            channel: c.channel,
                            time: c.time,
                        })
                        .collect();
                    let controls = plan
                        .cc7
                        .iter()
                        .filter(|(s, _, _)| *s == slot)
                        .map(|&(_, channel, value)| (channel, 7, value))
                        .collect();
                    let rx = host.handle.sender().queue_render(
                        stem.clone(),
                        notes,
                        timed_controls,
                        timeline.duration,
                        sample_rate,
                        options.tail_secs,
                        controls,
                    );
                    plugin_jobs.push(PluginStemJob {
                        name: host.name.clone(),
                        rx,
                        stem,
                        gain: gain_of(slot),
                    });
                }
                None => {
                    let bank = match self.rack.slots.get(slot as usize).and_then(|s| s.as_ref()) {
                        Some(Source::SoundFont(_, sf_path)) => {
                            self.soundfonts.get(sf_path).cloned()
                        }
                        Some(Source::Piano(_)) | None => self
                            .default_soundfont
                            .as_ref()
                            .or(self.pending_default_soundfont.as_ref())
                            .filter(|_| soundfont::is_supported_sample_rate(sample_rate))
                            .cloned(),
                        Some(Source::Plugin(_)) => None,
                    };
                    let programs: Vec<(u8, u8, u8)> = plan
                        .programs
                        .iter()
                        .filter(|(s, _, _, _)| *s == slot)
                        .map(|&(_, ch, bk, prog)| (ch, bk, prog))
                        .collect();
                    pianos.push((stem, timeline, gain_of(slot), bank, programs));
                }
            }
        }

        Ok(AudioBouncePlan {
            stem_dir,
            sample_rate,
            master: self.volume,
            options,
            plugin_jobs,
            pianos,
        })
    }

    pub fn export_wav_to(&mut self, path: PathBuf) {
        if !self.can_export_wav() {
            return;
        }
        let bounce = match self.prepare_audio_bounce(3.0) {
            Ok(b) => b,
            Err(err) => {
                self.status = format!("WAV render failed: {err:#}");
                return;
            }
        };

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.render_rx = Some(rx);
        self.render_cancel = Some(cancel.clone());
        self.rendering = true;
        self.status = if let Some(first) = bounce.plugin_jobs.first() {
            format!("Rendering {} in its plugin host…", first.name)
        } else {
            "Rendering WAV…".to_string()
        };
        std::thread::spawn(move || {
            let stem_dir = bounce.stem_dir.clone();
            let result = run_audio_bounce(bounce, &path, &tx, &cancel);
            let _ = std::fs::remove_dir_all(&stem_dir);
            let _ = tx.send(RenderEvent::WavDone(result));
        });
    }

    pub fn export_video_to(&mut self, path: PathBuf) {
        if !self.can_export_video() {
            return;
        }
        let Some(ffmpeg_path) = find_ffmpeg() else {
            self.status =
                "ffmpeg not found · install ffmpeg or set SURF_FFMPEG to export MP4".to_string();
            return;
        };
        let bounce = match self.prepare_audio_bounce(3.0) {
            Ok(b) => b,
            Err(err) => {
                self.status = format!("Video export failed: {err:#}");
                return;
            }
        };

        let project_snapshot = self.project.clone();
        let visual = self.project.visual.clone();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.render_rx = Some(rx);
        self.render_cancel = Some(cancel.clone());
        self.rendering = true;
        self.status = if let Some(first) = bounce.plugin_jobs.first() {
            format!("Rendering audio ({}) for video…", first.name)
        } else {
            "Rendering audio track for video…".to_string()
        };

        std::thread::spawn(move || {
            let stem_dir = bounce.stem_dir.clone();
            let audio_wav = stem_dir.join("mix.wav");
            let result = run_audio_bounce(bounce, &audio_wav, &tx, &cancel).and_then(|_| {
                let (w, h) = visual.dimensions();
                let _ = tx.send(RenderEvent::Status(format!(
                    "Rendering video {w}×{h} @ {}fps…",
                    visual.fps
                )));
                let opts = VideoExportOptions {
                    visual,
                    audio_wav,
                    output_mp4: path,
                    tail_secs: 3.0,
                    backend: RendererBackend::Auto,
                    ffmpeg_path: Some(ffmpeg_path),
                };
                export_video_mp4(&project_snapshot, &opts, &cancel, |p| {
                    send_video_export_progress(&tx, &p);
                })
            });
            let _ = std::fs::remove_dir_all(&stem_dir);
            let _ = tx.send(RenderEvent::VideoDone(result));
        });
    }

    pub fn export_stage_png_to(&mut self, path: PathBuf, time_secs: f64) {
        if !self.can_export_stage_png() {
            return;
        }
        let project_snapshot = self.project.clone();
        let visual = self.project.visual.clone();
        let (w, h) = visual.dimensions();
        let (tx, rx) = mpsc::channel();
        self.render_rx = Some(rx);
        self.render_cancel = None;
        self.rendering = true;
        self.status = format!("Rendering stage PNG {w}×{h}…");

        std::thread::spawn(move || {
            let result = export_snapshot_png(
                &project_snapshot,
                time_secs,
                visual,
                RendererBackend::Auto,
                &path,
            )
            .map(|backend| (path.display().to_string(), w, h, backend));
            let _ = tx.send(RenderEvent::PngDone(result));
        });
    }

    fn poll_render(&mut self) {
        let Some(rx) = self.render_rx.take() else {
            return;
        };
        loop {
            match rx.try_recv() {
                Ok(RenderEvent::Status(status)) => {
                    self.status = status;
                }
                Ok(RenderEvent::WavDone(Ok(stats))) => {
                    self.rendering = false;
                    self.render_cancel = None;
                    self.status = format!(
                        "WAV ready: {} · {:.1}s · peak {:.0}%",
                        stats.path,
                        stats.duration,
                        stats.peak * 100.0
                    );
                    return;
                }
                Ok(RenderEvent::WavDone(Err(err))) => {
                    self.rendering = false;
                    self.render_cancel = None;
                    self.status = format!("WAV render failed: {err:#}");
                    return;
                }
                Ok(RenderEvent::VideoDone(Ok(stats))) => {
                    self.rendering = false;
                    self.render_cancel = None;
                    self.status = format!(
                        "Video ready: {} · {}×{} @ {}fps ({}) · {:.1}s",
                        stats.output_path,
                        stats.width,
                        stats.height,
                        stats.fps,
                        stats.backend.short_label(),
                        stats.duration_secs
                    );
                    return;
                }
                Ok(RenderEvent::VideoDone(Err(err))) => {
                    self.rendering = false;
                    self.render_cancel = None;
                    self.status = format!("Video export failed: {err:#}");
                    return;
                }
                Ok(RenderEvent::PngDone(Ok((path, w, h, backend)))) => {
                    self.rendering = false;
                    self.render_cancel = None;
                    self.status = format!(
                        "Stage PNG saved: {path} · {w}×{h} ({})",
                        backend.short_label()
                    );
                    return;
                }
                Ok(RenderEvent::PngDone(Err(err))) => {
                    self.rendering = false;
                    self.render_cancel = None;
                    self.status = format!("Stage PNG failed: {err:#}");
                    return;
                }
                Err(TryRecvError::Empty) => {
                    self.render_rx = Some(rx);
                    return;
                }
                Err(TryRecvError::Disconnected) => {
                    self.rendering = false;
                    self.render_cancel = None;
                    self.status = "Export thread stopped unexpectedly".to_string();
                    return;
                }
            }
        }
    }

    /// Load the plugin or SoundFont in `folder`, or list its contents if there
    /// are several.
    pub fn load_vst_folder(&mut self, folder: &Path) {
        let vst2 = surf_plugin::format::VST2_EXTENSION;
        let mut found = vst_scan::scan_folder(folder);
        let mut found_sf2 = soundfont::scan_folder(folder);
        for entry in &found_sf2 {
            self.register_soundfont_scan_entry(&entry.path, &entry.name);
        }
        match (found.len(), found_sf2.len()) {
            (0, 0) => {
                self.status = format!(
                    "No .vst3, .{vst2}, or .sf2 instrument in {} — press Rescan to search standard folders",
                    folder.display()
                );
            }
            (1, 0) => {
                let entry = found.remove(0);
                self.load_vst_path(entry.path);
            }
            (0, 1) => {
                let entry = found_sf2.remove(0);
                self.load_soundfont_path(entry.path);
            }
            (0, n) => {
                self.status = format!(
                    "{n} SoundFonts in {} — pick one in the Library",
                    folder.display()
                );
            }
            (n, 0) => {
                self.plugin_scan = found;
                self.status = format!(
                    "{n} plugins in {} — pick one in the Library",
                    folder.display()
                );
            }
            (n, m) => {
                self.plugin_scan = found;
                self.status = format!(
                    "{n} plugin(s) and {m} SoundFont(s) in {} — pick one in the Library",
                    folder.display()
                );
            }
        }
    }

    /// Walk the standard VST and SoundFont folders and show what is installed.
    ///
    /// Only the filesystem is touched on the UI thread; if no default sampled
    /// piano is loaded yet and auto-discovery is enabled, a newly installed
    /// default SoundFont is queued to load in the background.
    pub fn scan_plugins(&mut self) {
        self.plugin_scan = vst_scan::scan_plugin_paths();
        self.soundfont_scan = soundfont::scan_soundfonts();
        let upgrading_default = self.maybe_load_default_soundfont_from_scan();
        self.status = match (self.plugin_scan.len(), self.soundfont_scan.len()) {
            (0, 0) => format!(
                "No plugins or SoundFonts found — add folders with {} or {}",
                vst_scan::EXTRA_ROOTS_ENV,
                soundfont::EXTRA_DIRS_ENV
            ),
            (p, 0) => format!("Found {p} plugin(s) — click one in the Library to load it"),
            (0, s) if upgrading_default => {
                format!("Found {s} SoundFont(s) · loading default piano…")
            }
            (0, s) => format!("Found {s} SoundFont(s) — click one in the Library to load it"),
            (p, s) if upgrading_default => {
                format!("Found {p} plugin(s) and {s} SoundFont(s) · loading default piano…")
            }
            (p, s) => format!(
                "Found {p} plugin(s) and {s} SoundFont(s) — click one in the Library to load it"
            ),
        };
    }

    fn maybe_load_default_soundfont_from_scan(&mut self) -> bool {
        if !self.auto_discover_soundfonts
            || self.has_gm_default_soundfont()
            || self.pending_default_soundfont.is_some()
            || self.is_loading_default_soundfont()
        {
            return false;
        }
        let Some(default_path) = soundfont::default_soundfont_path(&self.soundfont_scan) else {
            return false;
        };
        let default_abs = std::path::absolute(&default_path).unwrap_or(default_path);
        if self
            .default_soundfont
            .as_ref()
            .and_then(SoundFontBank::path)
            == Some(default_abs.as_path())
        {
            return false;
        }
        self.spawn_default_soundfont_load(default_abs);
        self.is_loading_default_soundfont()
            || self.default_soundfont.is_some()
            || self.pending_default_soundfont.is_some()
    }

    pub fn load_scanned_plugin(&mut self, index: usize) {
        let Some(entry) = self.plugin_scan.get(index) else {
            return;
        };
        let path = entry.path.clone();
        self.load_vst_path(path);
    }

    pub fn load_scanned_soundfont(&mut self, index: usize) {
        let Some(entry) = self.soundfont_scan.get(index) else {
            return;
        };
        let path = entry.path.clone();
        self.load_soundfont_path(path);
    }

    /// Put a SoundFont (`.sf2`) on the selected track (undoable). Multiple
    /// tracks on the same `.sf2` share its parsed sample bank in memory while
    /// keeping independent engine slots and fader gains.
    pub fn load_soundfont_path(&mut self, path: PathBuf) {
        self.load_soundfont_path_inner(path, false);
    }

    fn load_soundfont_path_inner(&mut self, path: PathBuf, clear_history_if_clean: bool) {
        let path = std::path::absolute(&path).unwrap_or(path);
        let Some(track) = self.instrument_track() else {
            self.status = "Add a track first".to_string();
            return;
        };
        self.rack.failed.remove(&path);

        // Cancel any competing pending plugin or SoundFont assignment for this track.
        for pending in self.loading_plugins.values_mut() {
            pending.assign_tracks.retain(|&id| id != track);
        }
        for (p, pending) in &mut self.loading_soundfonts {
            if p != &path {
                pending.assign_tracks.retain(|&id| id != track);
            }
        }
        self.pump_soundfont_loads();

        if let Some(name) = self.soundfonts.get(&path).map(|b| b.name().to_string()) {
            self.register_soundfont_scan_entry(&path, &name);
            let was_clean = !self.history.is_dirty();
            self.set_instrument(track, Some(path));
            if clear_history_if_clean && was_clean {
                self.history.clear();
            }
            self.status = format!("Loaded SoundFont {name}");
            return;
        }

        if let Some(pending) = self.loading_soundfonts.get_mut(&path) {
            if !pending.assign_tracks.contains(&track) {
                pending.assign_tracks.push(track);
            }
            pending.clear_history_if_clean |= clear_history_if_clean;
            self.pump_soundfont_loads();
            self.status = format!("Loading {}…", plugin_label(&path));
            return;
        }

        self.spawn_soundfont_load(path.clone(), Some(track), clear_history_if_clean, false);
        self.status = format!("Loading {}…", plugin_label(&path));
    }

    /// The track the instrument commands act on: the selected one, else the
    /// first.
    fn instrument_track(&self) -> Option<Id> {
        self.input_track
            .filter(|id| self.project.track(*id).is_some())
            .or_else(|| self.project.tracks.first().map(|t| t.id))
    }

    /// Put a plugin on the selected track (undoable). Another track already
    /// on the same plugin shares its host; otherwise the host loads off the UI
    /// thread and assigns the track once ready.
    pub fn load_vst_path(&mut self, path: PathBuf) {
        self.load_vst_path_inner(path, false);
    }

    fn load_vst_path_inner(&mut self, path: PathBuf, clear_history_if_clean: bool) {
        if is_soundfont_path(&path) {
            self.load_soundfont_path_inner(path, clear_history_if_clean);
            return;
        }
        let path = std::path::absolute(&path).unwrap_or(path);
        let Some(track) = self.instrument_track() else {
            self.status = "Add a track first".to_string();
            return;
        };
        // Picking a plugin again is how to retry one that failed.
        self.rack.failed.remove(&path);

        // If the host is already running, assign immediately and share it.
        if let Some(host_name) = self.rack.host(&path).map(|h| h.name.clone()) {
            for (p, pending) in &mut self.loading_plugins {
                if p != &path {
                    pending.assign_tracks.retain(|&id| id != track);
                }
            }
            for pending in self.loading_soundfonts.values_mut() {
                pending.assign_tracks.retain(|&id| id != track);
            }
            self.pump_soundfont_loads();
            let was_clean = !self.history.is_dirty();
            self.set_instrument(track, Some(path.clone()));
            if clear_history_if_clean && was_clean {
                self.history.clear();
            }
            let shared = self
                .project
                .tracks
                .iter()
                .filter(|t| t.instrument.as_ref() == Some(&path))
                .count();
            self.status = if shared > 1 {
                format!(
                    "Loaded {host_name} · shared by {shared} tracks, each on its own MIDI channel"
                )
            } else {
                format!("Loaded {host_name}")
            };
            let editor = surf_plugin::format::detect(&path)
                .is_none_or(surf_plugin::format::Format::has_editor);
            if editor && shared == 1 && std::env::var_os("SURF_NO_EDITOR").is_none() {
                self.open_vst_editor_for(&path);
            }
            return;
        }

        // Deduplicate if the same plugin is already loading in the background.
        if self.loading_plugins.contains_key(&path) {
            for (p, pending) in &mut self.loading_plugins {
                if p != &path {
                    pending.assign_tracks.retain(|&id| id != track);
                }
            }
            for pending in self.loading_soundfonts.values_mut() {
                pending.assign_tracks.retain(|&id| id != track);
            }
            self.pump_soundfont_loads();
            if let Some(pending) = self.loading_plugins.get_mut(&path) {
                if !pending.assign_tracks.contains(&track) {
                    pending.assign_tracks.push(track);
                }
                pending.clear_history_if_clean |= clear_history_if_clean;
            }
            self.status = format!("Loading {}…", plugin_label(&path));
            return;
        }

        // Bound both wanted slot reservations and total concurrent in-flight
        // helpers (including obsolete loads still winding down).
        if self.rack.free_slot_count() <= self.loading_plugin_count() {
            self.status = "Every instrument slot is in use".to_string();
            return;
        }
        if self.rack.hosts.len() + self.loading_plugins.len() >= self.max_plugin_hosts() {
            self.status =
                "Too many plugins are still loading · wait for them to finish".to_string();
            return;
        }
        // Cancel any earlier pending load assignment for this track so a slower
        // plugin cannot overwrite a newer pick.
        for (p, pending) in &mut self.loading_plugins {
            if p != &path {
                pending.assign_tracks.retain(|&id| id != track);
            }
        }
        for pending in self.loading_soundfonts.values_mut() {
            pending.assign_tracks.retain(|&id| id != track);
        }
        self.pump_soundfont_loads();
        // Start the host off-thread first: if it fails, the track keeps its
        // instrument and nothing lands on the undo stack.
        self.spawn_plugin_load(path.clone(), Some(track), clear_history_if_clean);
        self.status = format!("Loading {}…", plugin_label(&path));
    }

    fn clear_pending_instrument_assignments(&mut self, track: Id) {
        // Explicit instrument changes supersede any in-flight `load_vst_path`
        // or `load_soundfont_path` assignment targeting this track.
        for pending in self.loading_plugins.values_mut() {
            pending.assign_tracks.retain(|&id| id != track);
        }
        for pending in self.loading_soundfonts.values_mut() {
            pending.assign_tracks.retain(|&id| id != track);
        }
        self.pump_soundfont_loads();
    }

    pub fn set_instrument(&mut self, track: Id, instrument: Option<PathBuf>) {
        self.clear_pending_instrument_assignments(track);
        let same = self
            .project
            .track(track)
            .is_some_and(|t| t.instrument == instrument);
        if !same {
            self.apply(
                "Change Instrument",
                Edit::SetTrack {
                    track,
                    field: TrackField::Instrument(instrument),
                },
            );
        }
    }

    /// The selected track's plugin host, if it plays one.
    fn track_host(&self) -> Option<&Host> {
        let track = self.instrument_track()?;
        let path = self.project.track(track)?.instrument.as_ref()?;
        self.rack.host(path)
    }

    pub fn open_vst_editor(&mut self) {
        let Some(path) = self.track_host().map(|h| h.path.clone()) else {
            let is_sf2 = self
                .instrument_track()
                .and_then(|id| self.project.track(id))
                .and_then(|t| t.instrument.as_deref())
                .is_some_and(is_soundfont_path);
            self.status = if is_sf2 {
                "SoundFont instruments have no plugin editor".to_string()
            } else {
                "This track plays Surf Piano".to_string()
            };
            return;
        };
        self.open_vst_editor_for(&path);
    }

    fn open_vst_editor_for(&mut self, path: &Path) {
        let Some(host) = self.rack.host(path) else {
            return;
        };
        let name = host.name.clone();
        let (tx, rx) = mpsc::channel();
        host.handle.sender().request_open_editor(tx);
        self.pending_host_ops.push(PendingHostOp::OpenEditor {
            project_gen: self.project_gen,
            name: name.clone(),
            rx,
        });
        self.status = format!("Opening {name} editor…");
    }

    pub fn save_vst_state(&mut self) {
        let Some(host) = self.track_host() else {
            let is_sf2 = self
                .instrument_track()
                .and_then(|id| self.project.track(id))
                .and_then(|t| t.instrument.as_deref())
                .is_some_and(is_soundfont_path);
            self.status = if is_sf2 {
                "SoundFont instruments need no plugin state file".to_string()
            } else {
                "This track plays Surf Piano".to_string()
            };
            return;
        };
        let path = vst_state_path_for(&host.path);
        let name = host.name.clone();
        let (tx, rx) = mpsc::channel();
        host.handle.sender().request_save_state(path.clone(), tx);
        self.pending_host_ops
            .push(PendingHostOp::SaveState { path, rx });
        self.status = format!("Saving {name} state…");
    }

    fn poll_host_ops(&mut self) {
        let ops = std::mem::take(&mut self.pending_host_ops);
        for op in ops {
            match op {
                PendingHostOp::OpenEditor {
                    project_gen,
                    name,
                    rx,
                } => match rx.try_recv() {
                    Ok(Ok(())) => {
                        if project_gen == self.project_gen {
                            // Whatever the user changes in there is not an undo step.
                            self.mark_plugins_touched();
                            self.status = format!(
                                "{name} editor opened — tracks sharing it play on their own MIDI channels"
                            );
                        }
                    }
                    Ok(Err(err)) => {
                        if project_gen == self.project_gen {
                            self.status = format!("Could not open plugin editor: {err:#}");
                        }
                    }
                    Err(TryRecvError::Empty) => {
                        self.pending_host_ops.push(PendingHostOp::OpenEditor {
                            project_gen,
                            name,
                            rx,
                        });
                    }
                    Err(TryRecvError::Disconnected) => {
                        if project_gen == self.project_gen {
                            self.status =
                                format!("Could not open plugin editor: {name} host stopped");
                        }
                    }
                },
                PendingHostOp::SaveState { path, rx } => match rx.try_recv() {
                    Ok(Ok(bytes)) => {
                        self.status = format!(
                            "VST state saved in helper ({bytes} bytes) to {}",
                            path.display()
                        );
                    }
                    Ok(Err(err)) => {
                        self.status = format!("Could not save VST state: {err:#}");
                    }
                    Err(TryRecvError::Empty) => {
                        self.pending_host_ops
                            .push(PendingHostOp::SaveState { path, rx });
                    }
                    Err(TryRecvError::Disconnected) => {
                        self.status = "Could not save VST state: plugin host stopped".to_string();
                    }
                },
            }
        }
    }

    /// Put the selected track back on the default piano (GM SoundFont if
    /// installed, else the built-in synth) on program 0.
    pub fn unload_vst(&mut self) {
        if let Some(track) = self.instrument_track() {
            self.clear_pending_instrument_assignments(track);
            let Some(t) = self.project.track(track) else {
                return;
            };
            let mut edits = Vec::new();
            if t.instrument.is_some() {
                edits.push(Edit::SetTrack {
                    track,
                    field: TrackField::Instrument(None),
                });
            }
            if t.channel == DRUM_CHANNEL {
                edits.push(Edit::SetTrack {
                    track,
                    field: TrackField::Channel(0),
                });
            }
            if t.bank != 0 || t.program != 0 {
                edits.push(Edit::SetTrack {
                    track,
                    field: TrackField::Program {
                        bank: 0,
                        program: 0,
                    },
                });
            }
            if !edits.is_empty() {
                let edit = if edits.len() == 1 {
                    edits.remove(0)
                } else {
                    Edit::Batch(edits)
                };
                self.apply("Change Instrument", edit);
            }
            self.status = match self.default_soundfont_name() {
                Some(name) => format!("Using Acoustic Grand Piano ({name})"),
                None => "Using built-in piano".to_string(),
            };
        }
    }

    /// Assign a melodic General MIDI instrument (`0..=127`) to the active
    /// track, using Surf's default GM SoundFont (`A320U.sf2`).
    pub fn select_gm_instrument(&mut self, program: u8) {
        let Some(track) = self.instrument_track() else {
            return;
        };
        self.clear_pending_instrument_assignments(track);
        let Some(t) = self.project.track(track) else {
            return;
        };
        let program = program & 0x7f;
        let mut edits = Vec::new();
        if t.instrument.is_some() {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Instrument(None),
            });
        }
        if t.channel == DRUM_CHANNEL {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Channel(0),
            });
        }
        if t.bank != 0 || t.program != program {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Program { bank: 0, program },
            });
        }
        if !edits.is_empty() {
            let edit = if edits.len() == 1 {
                edits.remove(0)
            } else {
                Edit::Batch(edits)
            };
            self.apply("Change Instrument", edit);
        }
        self.status = match self.default_soundfont.as_ref() {
            Some(bank) => match bank.preset_name(0, 0, program) {
                Some(name) => format!("GM #{:03} {name} ({})", program + 1, bank.name()),
                None => format!(
                    "{} has no GM #{:03} ({}) · download A320U for GM instruments",
                    bank.name(),
                    program + 1,
                    gm::instrument_name(program)
                ),
            },
            None => format!(
                "GM #{:03} {} · download A320U for sampled GM sound",
                program + 1,
                gm::instrument_name(program)
            ),
        };
    }

    /// Assign a General MIDI drum kit to the active track on MIDI channel 10
    /// (`DRUM_CHANNEL = 9`).
    pub fn select_gm_drum_kit(&mut self, program: u8) {
        let Some(track) = self.instrument_track() else {
            return;
        };
        self.clear_pending_instrument_assignments(track);
        let Some(t) = self.project.track(track) else {
            return;
        };
        let program = program & 0x7f;
        let mut edits = Vec::new();
        if t.instrument.is_some() {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Instrument(None),
            });
        }
        if t.channel != DRUM_CHANNEL {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Channel(DRUM_CHANNEL),
            });
        }
        if t.bank != 0 || t.program != program {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Program { bank: 0, program },
            });
        }
        if !edits.is_empty() {
            let edit = if edits.len() == 1 {
                edits.remove(0)
            } else {
                Edit::Batch(edits)
            };
            self.apply("Change Drum Kit", edit);
        }
        self.status = match self.default_soundfont.as_ref() {
            Some(bank) => match bank.preset_name(DRUM_CHANNEL, 0, program) {
                Some(name) => format!("Drums: {name} ({})", bank.name()),
                None => format!(
                    "{} has no drum kits · download A320U for sampled drums",
                    bank.name()
                ),
            },
            None => format!(
                "Drums: {} · download A320U for sampled drums",
                gm::drum_kit_name(program)
            ),
        };
    }

    /// Assign a specific `(sf_bank, program)` preset from a custom `.sf2` file
    /// to the active track. Percussion presets (`sf_bank >= 128`) switch the
    /// track to MIDI channel 10 (`DRUM_CHANNEL`); melodic presets leave channel
    /// 10 for channel 1 (`0`).
    pub fn select_soundfont_preset(&mut self, path: &Path, sf_bank: i32, program: i32) {
        let Some(track) = self.instrument_track() else {
            return;
        };
        self.clear_pending_instrument_assignments(track);
        let Some(t) = self.project.track(track) else {
            return;
        };
        let is_percussion = sf_bank >= 128;
        let bank = if is_percussion {
            (sf_bank - 128).clamp(0, 127) as u8
        } else {
            sf_bank.clamp(0, 127) as u8
        };
        let program = program.clamp(0, 127) as u8;

        let mut edits = Vec::new();
        if t.instrument.as_deref() != Some(path) {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Instrument(Some(path.to_path_buf())),
            });
        }
        if is_percussion && t.channel != DRUM_CHANNEL {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Channel(DRUM_CHANNEL),
            });
        } else if !is_percussion && t.channel == DRUM_CHANNEL {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Channel(0),
            });
        }
        if t.bank != bank || t.program != program {
            edits.push(Edit::SetTrack {
                track,
                field: TrackField::Program { bank, program },
            });
        }
        if !edits.is_empty() {
            let edit = if edits.len() == 1 {
                edits.remove(0)
            } else {
                Edit::Batch(edits)
            };
            self.apply("Change Preset", edit);
        }
        if let Some(sf) = self.soundfonts.get(path) {
            let ch = if is_percussion { DRUM_CHANNEL } else { 0 };
            let preset_name = sf
                .preset_name(ch, bank, program)
                .unwrap_or_else(|| gm::program_name(ch, program));
            self.status = format!("{} · {preset_name}", sf.name());
        } else {
            self.status = format!("Loading {}…", plugin_label(path));
        }
    }

    /// Step a track's GM or SoundFont program forward (`delta > 0`) or backward
    /// (`delta < 0`). No-op on VST plugin tracks.
    pub fn step_track_program(&mut self, track: Id, delta: i8) {
        if delta == 0 {
            return;
        }
        let Some(t) = self.project.track(track) else {
            return;
        };
        if let Some(path) = &t.instrument
            && !is_soundfont_path(path)
        {
            return;
        }
        let step_melodic = |cur: u8, d: i8| (cur as i16 + d as i16).rem_euclid(128) as u8;
        let is_drum = t.channel == DRUM_CHANNEL;
        let (next_bank, next_program) = if let Some(path) = &t.instrument
            && let Some(bank) = self.soundfonts.get(path)
        {
            let mut presets: Vec<(u8, u8)> = bank
                .presets()
                .iter()
                .filter(|p| (p.bank >= 128) == is_drum && (0..=127).contains(&p.program))
                .filter_map(|p| {
                    let b = if p.bank >= 128 { p.bank - 128 } else { p.bank };
                    if !(0..=127).contains(&b) {
                        return None;
                    }
                    Some((b as u8, p.program as u8))
                })
                .collect();
            presets.sort_unstable();
            presets.dedup();
            if presets.is_empty() {
                if is_drum {
                    (0, gm::step_drum_kit(t.program, delta as i32))
                } else {
                    (0, step_melodic(t.program, delta))
                }
            } else {
                let idx = presets
                    .iter()
                    .position(|&(b, p)| b == t.bank && p == t.program)
                    .unwrap_or(0);
                let len = presets.len();
                let next_idx = if delta > 0 {
                    (idx + 1) % len
                } else {
                    (idx + len - 1) % len
                };
                presets[next_idx]
            }
        } else if is_drum {
            let mut kits: Vec<u8> = self
                .default_soundfont
                .as_ref()
                .map(|b| {
                    b.presets()
                        .iter()
                        .filter(|p| p.bank == 128 && (0..=127).contains(&p.program))
                        .map(|p| p.program as u8)
                        .collect()
                })
                .unwrap_or_default();
            kits.sort_unstable();
            kits.dedup();
            if kits.is_empty() {
                (0, gm::step_drum_kit(t.program, delta as i32))
            } else {
                let idx = kits.iter().position(|&p| p == t.program).unwrap_or(0);
                let len = kits.len();
                let next_idx = if delta > 0 {
                    (idx + 1) % len
                } else {
                    (idx + len - 1) % len
                };
                (0, kits[next_idx])
            }
        } else {
            (0, step_melodic(t.program, delta))
        };

        if next_bank == t.bank && next_program == t.program {
            return;
        }
        self.apply(
            "Change Program",
            Edit::SetTrack {
                track,
                field: TrackField::Program {
                    bank: next_bank,
                    program: next_program,
                },
            },
        );
        if let Some(updated) = self.project.track(track) {
            if let Some(label) = self.track_preset_name(updated) {
                self.status = if is_drum {
                    format!("Drums: {label}")
                } else {
                    format!("#{:03} {label}", next_program + 1)
                };
            } else if let Some(bank) = self.active_soundfont_bank(updated) {
                self.status = if is_drum {
                    format!(
                        "{} has no drum kits · download A320U for sampled drums",
                        bank.name()
                    )
                } else {
                    format!(
                        "{} has no GM #{:03} ({}) · download A320U for GM instruments",
                        bank.name(),
                        next_program + 1,
                        gm::instrument_name(next_program)
                    )
                };
            }
        }
    }

    /// If a helper aborts (Kontakt is native code), the UI keeps running and
    /// the tracks on that plugin fall back to the built-in piano.
    fn poll_vst_health(&mut self) {
        let dead: Vec<PathBuf> = self
            .rack
            .hosts
            .iter()
            .filter(|h| !h.handle.is_alive())
            .map(|h| h.path.clone())
            .collect();
        if dead.is_empty() {
            return;
        }
        for path in &dead {
            if let Some(i) = self.rack.hosts.iter().position(|h| &h.path == path) {
                let host = self.rack.hosts.remove(i);
                self.audio.set_slot(host.slot, None);
                self.rack.slots[host.slot as usize] = None;
                let sig = host.handle.shutdown_async();
                self.record_retiring(path.clone(), sig);
            }
            self.rack.failed.insert(path.clone());
        }
        self.sync_instruments();
        self.status = format!(
            "{} crashed; its tracks play the built-in piano · pick it again to retry",
            plugin_label(&dead[0])
        );
    }

    /// React to MIDI keyboards and audio outputs that come and go while the
    /// app runs.
    fn poll_devices(&mut self) {
        match self.midi.poll() {
            Some(PortChange::Connected(name)) => self.status = format!("MIDI: connected {name}"),
            Some(PortChange::Disconnected(name)) => {
                self.status = format!("MIDI: {name} was unplugged")
            }
            None => {}
        }
        for event in self.audio.drain_output_events() {
            self.status = match event {
                OutputEvent::Rerouted { device } => format!("Audio output switched to {device}"),
                OutputEvent::Lost => "Audio output device lost — sound is paused".to_string(),
                OutputEvent::Recovered { device } => format!("Audio output restored: {device}"),
                OutputEvent::SampleRateMismatch {
                    device,
                    device_rate,
                    engine_rate,
                } => format!(
                    "Audio device {device} is {} kHz (Surf is {} kHz) — restart Surf to use it",
                    device_rate as f32 / 1000.0,
                    engine_rate as f32 / 1000.0,
                ),
                OutputEvent::Error(message) => format!("Audio output: {message}"),
                OutputEvent::Glitch => continue,
            };
        }
    }

    fn drain_midi(&mut self) {
        for msg in self.midi.drain() {
            self.handle_live(msg.event, msg.at, false);
        }
    }

    pub fn handle_live(&mut self, event: LiveEvent, at: Instant, send_audio: bool) {
        match event {
            LiveEvent::NoteOn { key, velocity } => {
                if self.recorder.is_recording() {
                    self.recorder.note_on(key, velocity, at);
                }
                let id = self.next_live_note_id;
                self.next_live_note_id = self.next_live_note_id.wrapping_add(1).max(1);
                self.live_notes.push(LiveNote {
                    id,
                    key,
                    velocity,
                    start: at,
                    end: None,
                });
                if send_audio {
                    self.audio.note_on(key, velocity);
                }
            }
            LiveEvent::NoteOff { key } => {
                if self.recorder.is_recording() {
                    self.recorder.note_off(key, at);
                }
                if let Some(note) = self
                    .live_notes
                    .iter_mut()
                    .rev()
                    .find(|n| n.key == key && n.end.is_none())
                {
                    note.end = Some(at);
                }
                // The key is up but the pedal keeps the note sounding, so remember
                // it for the keyboard highlight until the pedal lifts.
                if self.sustain {
                    self.sustained_keys.insert(key);
                }
                if send_audio {
                    self.audio.note_off(key);
                }
            }
            LiveEvent::Sustain(val) => {
                let val = val.min(127);
                self.hw_pedal = val;
                if send_audio {
                    self.audio.sustain(val);
                }
                self.pedal_changed(at);
            }
        }
    }

    fn live_sustain_value(&self) -> u8 {
        if self.typing_pedal {
            127
        } else {
            self.hw_pedal
        }
    }

    /// Musical Typing's pedal key went down or up. It is a pedal of its own:
    /// lifting it does not lift a hardware pedal that is still down.
    pub fn typing_sustain(&mut self, down: bool) {
        self.typing_pedal = down;
        self.audio.typing_sustain(down);
        self.pedal_changed(Instant::now());
    }

    /// Whether Musical Typing's pedal key is down.
    pub fn typing_pedal(&self) -> bool {
        self.typing_pedal
    }

    /// Update the combined pedal after one of the two moved.
    fn pedal_changed(&mut self, at: Instant) {
        let value = self.live_sustain_value();
        let down = value >= 64;
        // The recorder hears every pedal event: it may have started a take (and
        // reset its own pedal) while one was already held.
        if self.recorder.is_recording() {
            self.recorder.control_change(CC_SUSTAIN, value, at);
        }
        if down == self.sustain {
            return;
        }
        self.sustain = down;
        if !down {
            // Pedal up: everything it was holding stops ringing.
            self.sustained_keys.clear();
        }
    }

    fn trim_live_notes(&mut self, now: Instant) {
        let max_age = self.project.visual.look_ahead_secs.max(4.0);
        self.live_notes.retain(|n| {
            n.end
                .map(|end| now.duration_since(end).as_secs_f32() < max_age)
                .unwrap_or(true)
        });
        if self.live_notes.len() > 512 {
            let excess = self.live_notes.len() - 512;
            self.live_notes.drain(0..excess);
        }
    }

    /// Advance per-frame state: drain MIDI, react to devices, plugin loads,
    /// async saves, host ops, crashes, finish background renders, and sample
    /// the engine.
    pub fn tick(&mut self) {
        // Changes inside a plugin's editor are not undo steps: while one is open,
        // even after a save, the project may have changed.
        let mut any_editor_open = false;
        for host in &self.rack.hosts {
            if host.handle.editor_open() {
                any_editor_open = true;
                if self.saving {
                    self.editors_open_during_save.insert(host.path.clone());
                }
            }
        }
        if any_editor_open {
            self.plugins_touched = true;
        }
        if let Some(path) = self.pending_vst.take()
            && path.exists()
        {
            self.load_vst_path_inner(path, true);
        }
        self.poll_plugin_loads();
        self.poll_soundfont_download();
        self.poll_soundfont_loads();
        self.poll_host_ops();
        self.poll_project_save();
        self.drain_midi();
        self.poll_devices();
        self.poll_vst_health();
        self.poll_render();
        self.trim_live_notes(Instant::now());
        self.report_transport();
        self.engine = self.audio.status();
        self.apply_pending_default_soundfont_if_idle();
        let duration = self.timeline.duration.max(self.engine.duration);
        if !self.engine.playing
            && duration > 0.0
            && self.engine.position >= duration - 0.05
            && self.status.starts_with("Playing")
        {
            self.status = "Finished — press play to restart".to_string();
        }
    }

    pub fn is_recording(&self) -> bool {
        self.recorder.is_recording()
    }

    pub fn record_secs(&self) -> f64 {
        self.recorder.elapsed(Instant::now())
    }

    /// Seconds into the song, clamped to its length.
    pub fn position(&self) -> f64 {
        let duration = self.timeline.duration.max(self.engine.duration);
        self.engine.position.clamp(0.0, duration.max(0.0))
    }

    /// Keys sounding right now: song notes under the playhead (including notes
    /// sustained by CC 64), held live notes, and notes the live sustain pedal
    /// is holding.
    pub fn active_keys(&self) -> HashSet<u8> {
        let position = self.position();
        let mut keys: HashSet<u8> = self
            .timeline
            .sounding_at(position)
            .into_iter()
            .map(|n| n.key)
            .collect();
        keys.extend(
            self.live_notes
                .iter()
                .filter(|n| n.end.is_none())
                .map(|n| n.key),
        );
        keys.extend(self.sustained_keys.iter().copied());
        keys
    }

    /// Tempo at the start of the song.
    pub fn bpm(&self) -> f64 {
        self.project.tempos.first().map(|t| t.bpm).unwrap_or(120.0)
    }

    pub fn time_signature(&self) -> (u8, u8) {
        self.project.time_signature
    }

    pub fn seek(&mut self, secs: f64) {
        let target = secs.clamp(0.0, self.timeline.duration.max(0.0));
        self.audio.seek(target);
        self.engine.position = target;
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.5);
        self.audio.set_volume(self.volume);
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(cancel) = self.sf_download_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        if let Some(cancel) = self.render_cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        let mut deferred = Vec::new();
        for (path, mut writers) in std::mem::take(&mut self.parked_files) {
            writers.retain(|s| !s.is_done());
            if writers.is_empty() {
                // No background park or project-state load can still write this
                // file, so delete it synchronously before app quit exits.
                let _ = std::fs::remove_file(&path);
            } else {
                deferred.push((path, writers));
            }
        }
        if !deferred.is_empty() {
            // Let in-flight host parks and project-state loads finish writing
            // before removing their temporary parked state files, without
            // blocking the UI thread on drop.
            std::thread::spawn(move || {
                for (path, writers) in deferred {
                    for sig in writers {
                        sig.wait();
                    }
                    let _ = std::fs::remove_file(&path);
                }
            });
        }
    }
}

/// Forward a progress tick from `surf_visual::export_video_mp4` to the UI
/// status channel. The exporter already throttles callbacks to ~4 Hz of video
/// time (plus first/last frames), so every tick is forwarded without extra
/// modulo filtering.
fn send_video_export_progress(tx: &Sender<RenderEvent>, p: &ExportProgress) {
    let pct = (p.frame as f64 / p.total_frames.max(1) as f64) * 100.0;
    let _ = tx.send(RenderEvent::Status(format!(
        "Exporting MP4 ({}) {}/{} ({pct:.0}%)…",
        p.backend.short_label(),
        p.frame,
        p.total_frames
    )));
}

fn run_audio_bounce(
    plan: AudioBouncePlan,
    output_wav: &Path,
    tx: &Sender<RenderEvent>,
    cancel: &AtomicBool,
) -> anyhow::Result<RenderStats> {
    // Await every already-queued plugin render before returning so a slower host
    // cannot recreate `stem_dir` and leave an orphaned WAV behind after an
    // earlier render fails or is cancelled.
    let mut stems = Vec::new();
    let mut first_err: Option<anyhow::Error> = None;
    for job in plan.plugin_jobs {
        if first_err.is_none() && !cancel.load(Ordering::Relaxed) {
            let _ = tx.send(RenderEvent::Status(format!(
                "Rendering {} in its plugin host…",
                job.name
            )));
        }
        match job
            .rx
            .recv()
            .map_err(|_| anyhow::anyhow!("plugin host stopped before rendering"))
            .and_then(|r| r)
        {
            Ok(_) => stems.push((job.stem, job.gain)),
            Err(err) => {
                if first_err.is_none() {
                    first_err = Some(anyhow::anyhow!("{} render failed: {err:#}", job.name));
                }
            }
        }
    }
    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("export cancelled");
    }
    if let Some(err) = first_err {
        return Err(err);
    }
    if !plan.pianos.is_empty() {
        let _ = tx.send(RenderEvent::Status("Rendering audio stems…".to_string()));
    }
    for (stem, timeline, gain, bank, programs) in plan.pianos {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("export cancelled");
        }
        match bank {
            Some(bank) => {
                let mut inst = bank.instantiate(plan.sample_rate)?;
                for (channel, sf_bank, program) in programs {
                    inst.select_preset(channel, sf_bank, program);
                }
                render_with_instrument(&timeline, &mut inst, &stem, &plan.options)?;
            }
            None => {
                render_timeline_to_wav(&timeline, &stem, &plan.options)?;
            }
        }
        stems.push((stem, gain));
    }
    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("export cancelled");
    }
    mix_stems(&stems, output_wav, plan.sample_rate, plan.master)
}

fn plugin_label(path: &Path) -> String {
    path.file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Last `lines` non-empty lines of the helper log, for the status bar.
///
/// Kontakt writes its own diagnostics to the helper's stderr (in the system
/// code page, not UTF-8), so read bytes and decode lossily.
/// Lines that show up on *successful* loads too, so they say nothing about a failure.
///
/// Kontakt logs all of these while loading fine (verified against helper logs that end in
/// `plugin loaded`). Surfacing them as "helper says: ..." actively misleads, because they
/// crowd out the line that does matter. Keep this list tight — only add a pattern once a
/// successful load has been seen emitting it.
const HELPER_LOG_NOISE: &[&str] = &[
    "Failed to read install_state",
    "cannot resolve resource:",
    "Failed to locate 'Win32_ComputerSystemProduct'",
    "DoVMLock:",
    "DoVMUnLock:",
];

/// The last `lines` interesting lines of the helper log, newest last, newline-separated.
///
/// Drops the per-run banner and the known-harmless plugin chatter (see [`HELPER_LOG_NOISE`]).
/// If *everything* was noise we fall back to the raw tail rather than returning nothing — an
/// unexpected message is better than silence.
fn helper_log_tail(lines: usize) -> String {
    let Ok(bytes) = std::fs::read(helper_log_path()) else {
        return String::new();
    };
    let text = decode_helper_log(&bytes);

    let is_candidate = |line: &&str| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with("--- helper for ")
    };
    let interesting: Vec<&str> = text
        .lines()
        .filter(is_candidate)
        .filter(|line| !HELPER_LOG_NOISE.iter().any(|noise| line.contains(noise)))
        .collect();
    let pool = if interesting.is_empty() {
        text.lines().filter(is_candidate).collect()
    } else {
        interesting
    };

    let start = pool.len().saturating_sub(lines);
    pool[start..].join("\n")
}

/// Decode the helper log, which mixes our own ASCII with whatever encoding the plugin used.
///
/// Native Instruments writes Windows error strings in the system ANSI codepage (GBK on this
/// machine), so a plain `from_utf8_lossy` turns "拒绝访问" into a row of replacement
/// characters. Decode per line: valid UTF-8 is kept as-is, and anything else falls back to
/// cp936/GBK, which covers the NI logger's output. Undecodable bytes still become U+FFFD.
fn decode_helper_log(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for (i, raw) in bytes.split(|&b| b == b'\n').enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let raw = raw.strip_suffix(b"\r").unwrap_or(raw);
        match std::str::from_utf8(raw) {
            Ok(line) => out.push_str(line),
            Err(_) => out.push_str(&decode_gbk_lossy(raw)),
        }
    }
    out
}

/// Minimal GBK/cp936 decoder: ASCII passes through, two-byte sequences in the GBK lead/trail
/// range are decoded via the OS, and stray bytes become U+FFFD.
///
/// Uses `MultiByteToWideChar` so we get the real codepage tables instead of shipping our own.
#[cfg(windows)]
fn decode_gbk_lossy(bytes: &[u8]) -> String {
    use windows::Win32::Globalization::MultiByteToWideChar;
    const CP_GBK: u32 = 936;
    if bytes.is_empty() {
        return String::new();
    }
    // SAFETY: both calls pass a valid slice and honour the length the first call returns.
    unsafe {
        let needed = MultiByteToWideChar(CP_GBK, Default::default(), bytes, None);
        if needed <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        let mut wide = vec![0u16; needed as usize];
        let written = MultiByteToWideChar(CP_GBK, Default::default(), bytes, Some(&mut wide));
        if written <= 0 {
            return String::from_utf8_lossy(bytes).into_owned();
        }
        String::from_utf16_lossy(&wide[..written as usize])
    }
}

#[cfg(not(windows))]
fn decode_gbk_lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn piano(sample_rate: u32) -> Synth {
    let mut synth = Synth::new(sample_rate as f32);
    synth.set_master_gain(0.9);
    synth
}

/// Status line for a plugin that would not load, mirrored to stderr: the
/// status bar truncates, and a terminal transcript is what goes into a bug
/// report.
fn load_failure(path: &Path, err: &anyhow::Error) -> String {
    let tail = helper_log_tail(3);
    eprintln!("---- VST helper load failed ----");
    eprintln!("plugin: {}", path.display());
    eprintln!("error : {err:#}");
    if !tail.is_empty() {
        eprintln!("helper log tail:");
        for line in tail.lines() {
            eprintln!("  {line}");
        }
    }
    eprintln!("full log: {}", helper_log_path().display());
    eprintln!("--------------------------------");
    if tail.is_empty() {
        format!(
            "VST helper load failed for {}: {err:#} (helper log: {})",
            path.display(),
            helper_log_path().display()
        )
    } else {
        format!(
            "VST helper load failed: {err:#} · helper says: {} (log: {})",
            tail.replace('\n', " | "),
            helper_log_path().display()
        )
    }
}

fn vst_state_path_for(plugin_path: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    plugin_path
        .to_string_lossy()
        .to_lowercase()
        .hash(&mut hasher);
    surf_platform::data_dir().join(format!("vst-{:016x}.state", hasher.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The path the file picker hands back is loaded, played and named.
    #[test]
    fn loading_a_midi_path_replaces_the_song() {
        let dir = std::env::temp_dir().join(format!("surf-session-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("Two Notes.mid");
        let mut song = Song::empty();
        song.name = "Two Notes".into();
        song.notes = vec![
            surf_core::song::Note {
                key: 60,
                velocity: 100,
                channel: 0,
                start_tick: 0,
                duration_ticks: 480,
            },
            surf_core::song::Note {
                key: 67,
                velocity: 90,
                channel: 0,
                start_tick: 480,
                duration_ticks: 480,
            },
        ];
        surf_midi::smf::save(&song, &path).unwrap();

        let mut session = Session::new();
        session.load_midi_path(&path);
        assert_eq!(
            session.project.name, "Two Notes",
            "status: {}",
            session.status
        );
        assert_eq!(session.timeline.notes.len(), 2);

        // A file that is not MIDI is refused with a message, not loaded.
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, b"hi").unwrap();
        session.load_midi_path(&txt);
        assert_eq!(session.timeline.notes.len(), 2);
        assert!(session.status.contains("is not a .surf"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An edit reaches playback, and undo puts playback back.
    #[test]
    fn edits_and_undo_refresh_what_plays() {
        let mut s = Session::new();
        let region = s.project.tracks[0].regions[0].id;
        let first = s.project.tracks[0].regions[0].notes[0].clone();
        let before = s.timeline.notes.len();
        s.apply(
            "Delete Note",
            Edit::DeleteNotes {
                region,
                notes: vec![first.id],
            },
        );
        assert_eq!(s.timeline.notes.len(), before - 1);
        assert_eq!(s.history.undo_label(), Some("Delete Note"));
        s.undo();
        assert_eq!(s.timeline.notes.len(), before);
        assert!(s.status.contains("Undo Delete Note"));
        s.redo();
        assert_eq!(s.timeline.notes.len(), before - 1);
    }

    /// Muting a track takes its notes out of playback (undoably).
    #[test]
    fn mute_changes_playback() {
        let mut s = Session::new();
        let t = s.project.tracks[0].id;
        let before = s.timeline.notes.len();
        assert!(before > 0);
        s.apply(
            "Mute",
            Edit::SetTrack {
                track: t,
                field: surf_core::edit::TrackField::Mute(true),
            },
        );
        assert_eq!(s.timeline.notes.len(), 0);
        s.undo();
        assert_eq!(s.timeline.notes.len(), before);
    }

    /// A recorded take lands as a new region on the record track.
    #[test]
    fn recording_adds_a_take_region() {
        let mut s = Session::new();
        let track = s.project.tracks[0].id;
        let regions = s.project.tracks[0].regions.len();
        s.add_take(&RecordedTake {
            notes: vec![RecordedNote {
                key: 64,
                velocity: 100,
                start: 0.0,
                end: 0.25,
            }],
            controls: vec![
                surf_core::song::RecordedControl {
                    controller: surf_core::song::CC_SUSTAIN,
                    value: 127,
                    time: 0.0,
                },
                surf_core::song::RecordedControl {
                    controller: surf_core::song::CC_SUSTAIN,
                    value: 0,
                    time: 0.75,
                },
            ],
        });
        let t = s.project.track(track).unwrap();
        assert_eq!(t.regions.len(), regions + 1);
        let new = t.regions.last().unwrap();
        assert_eq!(new.name, "Take 1");
        assert_eq!(new.notes.len(), 1);
        assert_eq!(new.controls.len(), 2);
        assert_eq!(new.controls[0].value, 127);
        assert_eq!(new.controls[1].value, 0);
        assert_eq!(s.record_region, Some(new.id));
        s.undo();
        assert_eq!(s.project.track(track).unwrap().regions.len(), regions);
    }

    /// Review: a take is in seconds and must land at the project's tempo, not at a
    /// fixed 120 BPM. One beat at 90 BPM is 2/3 of a second.
    #[test]
    fn a_take_follows_the_project_tempo() {
        let mut s = Session::new();
        s.project.tempos[0].bpm = 90.0;
        s.add_take(&RecordedTake {
            notes: vec![RecordedNote {
                key: 60,
                velocity: 100,
                start: 0.0,
                end: 2.0 / 3.0,
            }],
            controls: Vec::new(),
        });
        let note = &s.project.tracks[0].regions.last().unwrap().notes[0];
        let beat = s.project.ticks_per_beat();
        assert_eq!(note.start, 0);
        assert!(
            (note.len as i64 - beat as i64).abs() <= 1,
            "{} vs {beat}",
            note.len
        );
    }

    /// Review: deleting the armed track must not leave recording aimed at it.
    #[test]
    fn deleting_the_armed_track_records_elsewhere() {
        let mut s = two_tracks();
        let armed = s.project.tracks[0].id;
        let other = s.project.tracks[1].id;
        s.set_record_arm(Some(armed));
        crate::editing::delete_track(
            &mut s,
            &mut crate::editing::Editing {
                track: Some(armed),
                ..Default::default()
            },
        );
        assert_eq!(s.record_track(), Some(other));
        s.add_take(&RecordedTake {
            notes: vec![RecordedNote {
                key: 62,
                velocity: 90,
                start: 0.0,
                end: 0.5,
            }],
            controls: Vec::new(),
        });
        assert!(
            s.project
                .track(other)
                .unwrap()
                .regions
                .iter()
                .any(|r| r.name == "Take 1")
        );
        assert!(s.history.undo_label().is_some());
        // Undo the take, then the deletion: the track comes back armed.
        s.undo();
        s.undo();
        assert_eq!(s.record_track(), Some(armed));
    }

    /// Review: a save that does not land must not look like it did.
    #[test]
    fn a_failed_save_stays_dirty() {
        let mut s = two_tracks();
        let t = s.project.tracks[0].id;
        s.apply(
            "Mute",
            Edit::SetTrack {
                track: t,
                field: TrackField::Mute(true),
            },
        );
        s.project_path = Some(std::env::temp_dir().join("surf-no-such-dir").join("x.surf"));
        assert_eq!(s.save_project(), Saved::Failed);
        assert!(s.is_dirty());
        assert!(s.status.starts_with("Could not save"));
        assert_eq!(
            s.save_project_to(s.project_path.clone().unwrap()),
            Saved::Failed
        );
    }

    fn two_tracks() -> Session {
        let mut s = Session::new();
        let mut song = Song::demo();
        for n in song.notes.iter_mut().filter(|n| n.key < 55) {
            n.channel = 1;
        }
        s.set_project(Project::from_song(&song));
        s
    }

    fn pianos(s: &Session) -> Vec<Id> {
        s.rack
            .slots
            .iter()
            .flatten()
            .filter_map(|src| match src {
                Source::Piano(id) => Some(*id),
                Source::SoundFont(_, _) | Source::Plugin(_) => None,
            })
            .collect()
    }

    /// Each track plays its own piano, so its fader is a real gain stage;
    /// deleting a track frees its slot, and undo brings it back.
    #[test]
    fn every_track_gets_its_own_instrument_slot() {
        let mut s = two_tracks();
        let ids: Vec<Id> = s.project.tracks.iter().map(|t| t.id).collect();
        assert_eq!(pianos(&s), ids);
        let plan = rack::plan(&s.project, &s.rack.slots, &s.rack.failed);
        assert_ne!(plan.routes[0].slot, plan.routes[1].slot);
        assert_eq!(plan.routes[1].channel, 1);

        s.apply("Delete Track", Edit::RemoveTrack { track: ids[1] });
        assert_eq!(pianos(&s), vec![ids[0]]);
        s.undo();
        assert_eq!(pianos(&s).len(), 2);
    }

    /// Volume, mute and solo change the mix, not the notes that play.
    #[test]
    fn mixing_does_not_touch_the_timeline() {
        let mut s = two_tracks();
        let before = s.timeline.clone();
        let t = s.project.tracks[0].id;
        s.apply(
            "Volume",
            Edit::SetTrack {
                track: t,
                field: TrackField::Volume(0.4),
            },
        );
        assert_eq!(s.timeline, before, "velocities stay as written");
        let plan = rack::plan(&s.project, &s.rack.slots, &s.rack.failed);
        assert!(plan.gains.contains(&(plan.routes[0].slot, 0.4)));
    }

    /// Pump `tick` until `done` is true (up to 5 s).
    fn tick_until(s: &mut Session, done: impl Fn(&Session) -> bool) {
        tick_until_for(s, std::time::Duration::from_secs(5), done);
    }

    /// Pump `tick` until `done` is true or `timeout` elapses.
    fn tick_until_for(
        s: &mut Session,
        timeout: std::time::Duration,
        done: impl Fn(&Session) -> bool,
    ) {
        let deadline = Instant::now() + timeout;
        loop {
            s.tick();
            if done(s) || Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// A plugin that will not load leaves the track as it was, with no undo
    /// step, and says why.
    #[test]
    fn a_plugin_that_fails_to_load_changes_nothing() {
        let mut s = two_tracks();
        let before = s.project.clone();
        let label = s.history.undo_label().map(str::to_string);
        s.load_vst_path(PathBuf::from("/nonexistent/Missing.vst3"));
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.project, before);
        assert_eq!(s.history.undo_label().map(str::to_string), label);
        assert!(s.status.contains("failed"), "status: {}", s.status);
        assert!(s.rack.hosts.is_empty());
    }

    /// Two tracks on one real Kontakt share a single host on their own
    /// channels, and export renders through it. Needs Kontakt installed:
    /// `cargo test -p surf-ui kontakt -- --ignored`.
    #[test]
    #[ignore]
    fn tracks_share_one_kontakt_host() {
        let kontakt = PathBuf::from("/Library/Audio/Plug-Ins/VST3/Kontakt 8.vst3");
        if !kontakt.exists() {
            return;
        }
        // SAFETY: set before any thread reads it.
        unsafe { std::env::set_var("SURF_NO_EDITOR", "1") };
        // Real Kontakt cold-starts can take ~80 s; match `VstClient::load`'s
        // 240 s IPC timeout rather than the 5 s fake-host test deadline.
        let ipc_timeout = std::time::Duration::from_secs(240);
        let mut s = two_tracks();
        let ids: Vec<Id> = s.project.tracks.iter().map(|t| t.id).collect();
        for id in &ids {
            s.set_input_track(Some(*id));
            s.load_vst_path(kontakt.clone());
            tick_until_for(&mut s, ipc_timeout, |s| !s.is_loading_plugins());
            assert!(s.rack.host(&kontakt).is_some(), "status: {}", s.status);
        }
        assert_eq!(s.rack.hosts.len(), 1, "one host for both tracks");
        assert!(pianos(&s).is_empty());
        let plan = rack::plan(&s.project, &s.rack.slots, &s.rack.failed);
        assert_eq!(plan.routes[0].slot, plan.routes[1].slot);
        assert_eq!((plan.routes[0].channel, plan.routes[1].channel), (0, 1));
        assert_eq!(plan.cc7.len(), 2);

        let out = std::env::temp_dir().join(format!("surf-kontakt-{}.wav", std::process::id()));
        s.export_wav_to(out.clone());
        while s.rendering {
            s.poll_render();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(s.status.starts_with("WAV ready"), "status: {}", s.status);
        assert!(out.exists());
        std::fs::remove_file(&out).ok();

        // Back to the piano on one track: the host stays for the other.
        s.set_input_track(Some(ids[0]));
        s.unload_vst();
        assert_eq!(s.rack.hosts.len(), 1);
        s.set_input_track(Some(ids[1]));
        s.unload_vst();
        assert!(s.rack.hosts.is_empty(), "no track uses it: the host stops");
        s.undo();
        tick_until_for(&mut s, ipc_timeout, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 1, "undo brings it back");

        // Saved and reopened, both tracks are on one Kontakt again, started
        // from the state in the file. (Undo put only track 2 back.)
        s.set_input_track(Some(ids[0]));
        s.load_vst_path(kontakt.clone());
        tick_until_for(&mut s, ipc_timeout, |s| !s.is_loading_plugins());
        let path = temp_project("kontakt");
        assert_eq!(s.save_project_to(path.clone()), Saved::Pending);
        tick_until_for(&mut s, ipc_timeout, |s| !s.is_saving());
        let doc = Document::load(&path).unwrap();
        assert!(
            doc.plugin_states
                .get(&kontakt)
                .is_some_and(|b| !b.is_empty())
        );
        let mut t = Session::new();
        t.open_project(&path);
        tick_until_for(&mut t, ipc_timeout, |s| !s.is_loading_plugins());
        assert!(t.status.starts_with("Opened"), "status: {}", t.status);
        assert_eq!(t.rack.hosts.len(), 1);
        assert!(
            t.project
                .tracks
                .iter()
                .all(|tr| tr.instrument.as_ref() == Some(&kontakt))
        );
        std::fs::remove_file(path).ok();
    }

    fn temp_project(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("surf-{tag}-{}.surf", std::process::id()))
    }

    /// Save, edit, reopen: the file brings back the tracks and mix as saved,
    /// with a clean undo stack.
    /// Review M23: changes made inside a plugin's editor are not undo steps, so
    /// opening the editor counts as unsaved; saving clears it. (While an editor
    /// stays open, `tick` sets it again; that needs a running plugin host.)
    #[test]
    fn using_a_plugin_editor_counts_as_unsaved() {
        let path = temp_project("plugin-touched");
        let mut s = two_tracks();
        s.save_project_to(path.clone());
        assert!(!s.is_dirty());
        s.plugins_touched = true; // what a successful open_vst_editor sets
        assert!(s.is_dirty(), "the plugin may have changed");
        s.save_project_to(path.clone());
        assert!(!s.is_dirty(), "saved with the plugin's state");
        s.plugins_touched = true;
        s.open_path(&path);
        assert!(!s.is_dirty(), "a freshly opened project is clean");
        let _ = std::fs::remove_file(&path);
    }

    /// Review: a pedal held when the take starts (Tab), then the hardware pedal,
    /// keeps CC 64 down until both pedals are up while preserving the raw note
    /// duration.
    #[test]
    fn a_pedal_held_into_a_take_still_sustains() {
        let mut s = two_tracks();
        let t0 = Instant::now();
        s.typing_sustain(true);
        s.toggle_record();
        s.handle_live(LiveEvent::Sustain(127), t0, false);
        s.handle_live(
            LiveEvent::NoteOn {
                key: 60,
                velocity: 90,
            },
            t0,
            false,
        );
        s.handle_live(
            LiveEvent::NoteOff { key: 60 },
            t0 + std::time::Duration::from_millis(100),
            false,
        );
        s.typing_sustain(false);
        s.handle_live(
            LiveEvent::Sustain(0),
            t0 + std::time::Duration::from_millis(900),
            false,
        );
        let take = s.recorder.finish(t0 + std::time::Duration::from_secs(1));
        assert_eq!(take.notes.len(), 1);
        assert!(
            take.notes[0].end - take.notes[0].start < 0.25,
            "raw note length preserved: {:?}",
            take.notes[0]
        );
        assert!(
            take.controls
                .iter()
                .any(|c| c.controller == surf_core::song::CC_SUSTAIN
                    && c.value >= 64
                    && c.time < 0.1),
            "initial held pedal recorded: {:?}",
            take.controls
        );
        let release = take
            .controls
            .iter()
            .find(|c| c.controller == surf_core::song::CC_SUSTAIN && c.value < 64)
            .expect("release recorded after both pedals lift");
        assert!(
            release.time >= 0.85,
            "pedal stayed down until both Tab and hardware pedal lifted: {:?}",
            take.controls
        );
    }

    /// Wait (up to 2 s) for the engine's clock to show `ok`.
    fn until(s: &Session, ok: impl Fn(&EngineStatus) -> bool) -> EngineStatus {
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        loop {
            let status = s.audio.status();
            if ok(&status) || Instant::now() > deadline {
                return status;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Review M24 (design §4): Stop while playing stops where the playhead is;
    /// Stop again goes back to the start; Play then resumes from there.
    #[test]
    fn stop_stays_put_then_returns_to_the_start() {
        let mut s = two_tracks();
        s.toggle_play();
        let playing = until(&s, |e| e.playing && e.position > 0.1);
        assert!(playing.playing && playing.position > 0.1, "{playing:?}");
        s.stop_playback();
        let stopped = until(&s, |e| !e.playing);
        assert!(!stopped.playing);
        assert!(stopped.position > 0.1, "stays where it was: {stopped:?}");
        std::thread::sleep(std::time::Duration::from_millis(50));
        let later = s.audio.status().position;
        assert!((later - stopped.position).abs() < 1e-9, "not moving");
        s.stop_playback();
        let start = until(&s, |e| e.position == 0.0);
        assert_eq!(start.position, 0.0, "second Stop: back to the start");
        assert!(!start.playing);
    }

    /// Review (M24): the status says what the engine did, not what the UI
    /// guessed: resume then Stop at once pauses in place, and says so.
    #[test]
    fn stop_reports_what_the_engine_did() {
        let mut s = two_tracks();
        s.toggle_play();
        until(&s, |e| e.playing && e.position > 0.1);
        s.stop_playback();
        until(&s, |e| !e.playing);
        s.tick();
        assert_eq!(s.status, "Stopped · Stop again to go back to the start");
        // Resume and Stop before the audio thread runs either.
        s.toggle_play();
        s.stop_playback();
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while s.pending_transport.is_some() && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            s.tick();
        }
        assert!(s.engine.position > 0.1, "paused in place: {:?}", s.engine);
        assert_eq!(s.status, "Stopped · Stop again to go back to the start");
        s.stop_playback();
        while s.pending_transport.is_some() && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            s.tick();
        }
        assert_eq!(s.status, "Stopped at the start");
    }

    /// Review (M24): a message set after Stop (a take starting) is not
    /// overwritten when the Stop's own report comes in.
    #[test]
    fn a_newer_status_outlives_the_stop_report() {
        let mut s = two_tracks();
        s.stop_playback();
        s.toggle_record();
        assert!(s.status.starts_with("Recording"));
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while s.pending_transport.is_some() && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
            s.tick();
        }
        assert!(s.pending_transport.is_none());
        assert!(s.status.starts_with("Recording"), "{}", s.status);
        s.toggle_record();
    }

    /// Review (M24): two Stops sent back to back, before the audio thread has
    /// run either, still pause and then go back to the start.
    #[test]
    fn two_quick_stops_return_to_the_start() {
        let mut s = two_tracks();
        s.toggle_play();
        let playing = until(&s, |e| e.playing && e.position > 0.1);
        assert!(playing.playing, "{playing:?}");
        s.stop_playback();
        s.stop_playback();
        let start = until(&s, |e| !e.playing && e.position == 0.0);
        assert!(!start.playing && start.position == 0.0, "{start:?}");
    }

    /// Review: Stop does not lift a pedal that is still held, so a take started
    /// after it monitors and records the pedal alike. (The engine side is
    /// `stop_keeping_pedals_uses_the_engines_pedals`.)
    #[test]
    fn stop_keeps_a_held_pedal() {
        let mut s = two_tracks();
        s.typing_sustain(true);
        s.stop_playback();
        assert!(s.sustain, "Tab still held after Stop");
        s.toggle_record();
        let t0 = Instant::now();
        s.handle_live(
            LiveEvent::NoteOn {
                key: 62,
                velocity: 90,
            },
            t0,
            false,
        );
        s.handle_live(LiveEvent::NoteOff { key: 62 }, t0, false);
        std::thread::sleep(std::time::Duration::from_millis(150));
        s.typing_sustain(false);
        let take = s.recorder.finish(Instant::now());
        assert_eq!(take.notes.len(), 1);
        assert!(
            take.controls
                .iter()
                .any(|c| c.controller == surf_core::song::CC_SUSTAIN && c.value >= 64),
            "initial Tab sustain recorded: {:?}",
            take.controls
        );
        let release = take
            .controls
            .iter()
            .find(|c| c.controller == surf_core::song::CC_SUSTAIN && c.value < 64)
            .expect("Tab-up release recorded");
        assert!(release.time > 0.1, "held to Tab-up: {:?}", take.controls);
    }

    #[test]
    fn a_saved_project_opens_as_it_was() {
        let path = temp_project("roundtrip");
        let mut s = two_tracks();
        let t = s.project.tracks[1].id;
        s.apply(
            "Volume",
            Edit::SetTrack {
                track: t,
                field: TrackField::Volume(0.3),
            },
        );
        assert!(s.is_dirty());
        s.save_project_to(path.clone());
        assert!(!s.is_dirty(), "status: {}", s.status);
        let saved = s.project.clone();

        s.apply(
            "Mute",
            Edit::SetTrack {
                track: t,
                field: TrackField::Mute(true),
            },
        );
        assert!(s.is_dirty());
        s.open_path(&path);
        assert_eq!(s.project, saved, "status: {}", s.status);
        assert!(!s.is_dirty());
        assert_eq!(s.history.undo_label(), None);
        assert_eq!(s.project_path.as_deref(), Some(path.as_path()));
        assert_eq!(pianos(&s).len(), 2);

        // ⌘S goes back to the same file.
        s.apply(
            "Mute",
            Edit::SetTrack {
                track: t,
                field: TrackField::Mute(true),
            },
        );
        assert_eq!(s.save_project(), Saved::Yes);
        assert!(Document::load(&path).unwrap().project.tracks[1].mute);
        std::fs::remove_file(path).ok();
    }

    /// A project whose plugin isn't installed opens on the piano, keeps the
    /// plugin on the track, and saves its state back untouched.
    #[test]
    fn a_missing_plugin_plays_the_piano_and_keeps_its_state() {
        let path = temp_project("missing");
        let ghost = PathBuf::from("/nonexistent/Ghost.vst3");
        let mut project = two_tracks().project.clone();
        project.tracks[0].instrument = Some(ghost.clone());
        let doc = Document {
            project,
            plugin_states: [(ghost.clone(), vec![7, 7, 7])].into(),
        };
        doc.save(&path).unwrap();

        let mut s = Session::new();
        s.open_project(&path);
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert!(
            s.status.contains("Ghost not available"),
            "status: {}",
            s.status
        );
        assert_eq!(s.project.tracks[0].instrument.as_ref(), Some(&ghost));
        assert!(s.rack.failed.contains(&ghost));
        assert_eq!(s.save_project_to(path.clone()), Saved::Yes);
        let back = Document::load(&path).unwrap();
        assert_eq!(back.plugin_states.get(&ghost), Some(&vec![7, 7, 7]));
        std::fs::remove_file(path).ok();
    }

    /// Export writes every track, on its own channel.
    #[test]
    fn export_round_trips_tracks() {
        let dir = std::env::temp_dir().join(format!("surf-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut s = Session::new();
        let mut song = Song::demo();
        for n in song.notes.iter_mut().filter(|n| n.key < 55) {
            n.channel = 1;
        }
        s.set_project(Project::from_song(&song));
        assert_eq!(s.project.tracks.len(), 2);
        let path = dir.join("out.mid");
        s.export_midi_to(&path);
        let back = Project::from_song(&surf_midi::smf::load(&path).unwrap());
        assert_eq!(back.tracks.len(), 2);
        let count = |p: &Project| {
            p.tracks
                .iter()
                .map(|t| t.regions[0].notes.len())
                .collect::<Vec<_>>()
        };
        assert_eq!(count(&back), count(&s.project));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    struct FakePluginControls {
        load_gate: std::sync::Mutex<Option<DoneSignal>>,
        save_gate: std::sync::Mutex<Option<DoneSignal>>,
        render_gate: std::sync::Mutex<Option<DoneSignal>>,
        editor_gate: std::sync::Mutex<Option<DoneSignal>>,
        state_payload: std::sync::Mutex<Vec<u8>>,
        loaded_states: std::sync::Mutex<Vec<Option<Vec<u8>>>>,
        alive: std::sync::atomic::AtomicBool,
        editor_open: std::sync::atomic::AtomicBool,
        fail_render: std::sync::atomic::AtomicBool,
        last_render_output: std::sync::Mutex<Option<PathBuf>>,
        load_count: AtomicU64,
        render_count: AtomicU64,
    }

    impl FakePluginControls {
        fn new(state: &[u8]) -> Arc<Self> {
            Arc::new(Self {
                load_gate: std::sync::Mutex::new(None),
                save_gate: std::sync::Mutex::new(None),
                render_gate: std::sync::Mutex::new(None),
                editor_gate: std::sync::Mutex::new(None),
                state_payload: std::sync::Mutex::new(state.to_vec()),
                loaded_states: std::sync::Mutex::new(Vec::new()),
                alive: std::sync::atomic::AtomicBool::new(true),
                editor_open: std::sync::atomic::AtomicBool::new(false),
                fail_render: std::sync::atomic::AtomicBool::new(false),
                last_render_output: std::sync::Mutex::new(None),
                load_count: AtomicU64::new(0),
                render_count: AtomicU64::new(0),
            })
        }

        fn wait_gate(gate: &std::sync::Mutex<Option<DoneSignal>>) {
            let sig = gate.lock().unwrap().clone();
            if let Some(sig) = sig {
                sig.wait();
            }
        }
    }

    struct FakePluginClient {
        name: String,
        sample_rate: u32,
        ctrl: Arc<FakePluginControls>,
    }

    impl crate::plugin_host::PluginClient for FakePluginClient {
        fn name(&self) -> &str {
            &self.name
        }

        fn instrument(&self) -> Box<dyn Instrument> {
            Box::new(piano(self.sample_rate))
        }

        fn open_editor(&mut self) -> anyhow::Result<()> {
            FakePluginControls::wait_gate(&self.ctrl.editor_gate);
            self.ctrl.editor_open.store(true, Ordering::Release);
            Ok(())
        }

        fn editor_open(&mut self) -> bool {
            self.ctrl.editor_open.load(Ordering::Acquire)
        }

        fn save_state(&mut self, path: &Path) -> anyhow::Result<usize> {
            FakePluginControls::wait_gate(&self.ctrl.save_gate);
            let bytes = self.ctrl.state_payload.lock().unwrap().clone();
            std::fs::write(path, &bytes)?;
            Ok(bytes.len())
        }

        fn render(
            &mut self,
            output: &Path,
            notes: Vec<RenderNote>,
            timed_controls: Vec<RenderControl>,
            duration: f64,
            sample_rate: u32,
            tail_secs: f64,
            _controls: Vec<(u8, u8, u8)>,
        ) -> anyhow::Result<(String, f64, f32)> {
            FakePluginControls::wait_gate(&self.ctrl.render_gate);
            *self.ctrl.last_render_output.lock().unwrap() = Some(output.to_path_buf());
            self.ctrl.render_count.fetch_add(1, Ordering::Relaxed);
            if self.ctrl.fail_render.load(Ordering::Acquire) {
                anyhow::bail!("simulated render failure");
            }
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let timeline = Timeline {
                notes: notes
                    .into_iter()
                    .map(|n| surf_core::song::TimedNote {
                        key: n.key,
                        velocity: n.velocity,
                        channel: n.channel,
                        track: 0,
                        track_id: 0,
                        start: n.start,
                        end: n.end,
                        hand: None,
                        voice: 0,
                    })
                    .collect(),
                controls: timed_controls
                    .into_iter()
                    .map(|c| surf_core::song::TimedControl {
                        controller: c.controller,
                        value: c.value,
                        channel: c.channel,
                        track: 0,
                        track_id: 0,
                        time: c.time,
                    })
                    .collect(),
                duration,
            };
            let stats = render_timeline_to_wav(
                &timeline,
                output,
                &RenderOptions {
                    sample_rate,
                    tail_secs,
                    gain: 1.0,
                },
            )?;
            Ok((stats.path, stats.duration, stats.peak))
        }

        fn is_alive(&mut self) -> bool {
            self.ctrl.alive.load(Ordering::Acquire)
        }
    }

    struct FakePluginBackend {
        ctrl: Arc<FakePluginControls>,
    }

    impl PluginBackend for FakePluginBackend {
        fn load(
            &self,
            plugin: &Path,
            sample_rate: u32,
            state_path: Option<&Path>,
        ) -> anyhow::Result<Box<dyn crate::plugin_host::PluginClient>> {
            FakePluginControls::wait_gate(&self.ctrl.load_gate);
            let bytes = state_path.and_then(|p| std::fs::read(p).ok());
            self.ctrl.loaded_states.lock().unwrap().push(bytes);
            self.ctrl.load_count.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(FakePluginClient {
                name: plugin_label(plugin),
                sample_rate,
                ctrl: Arc::clone(&self.ctrl),
            }))
        }
    }

    fn two_tracks_with_backend(ctrl: &Arc<FakePluginControls>) -> Session {
        let mut s = Session::with_plugin_backend(Arc::new(FakePluginBackend {
            ctrl: Arc::clone(ctrl),
        }));
        let mut song = Song::demo();
        for n in song.notes.iter_mut().filter(|n| n.key < 55) {
            n.channel = 1;
        }
        s.set_project(Project::from_song(&song));
        s
    }

    fn fake_plugin_path(name: &str) -> PathBuf {
        let raw = PathBuf::from(format!("/fake-plugins/{name}.vst3"));
        std::path::absolute(&raw).unwrap_or(raw)
    }

    /// Review M18: loading a plugin returns immediately without blocking the
    /// UI thread, keeps the track untouched while loading, and assigns once ready.
    #[test]
    fn load_vst_path_runs_off_ui_thread() {
        let ctrl = FakePluginControls::new(b"init");
        let load_gate = DoneSignal::new();
        *ctrl.load_gate.lock().unwrap() = Some(load_gate.clone());
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("SlowKontakt");

        s.load_vst_path(plugin.clone());
        assert!(s.is_loading_plugin(&plugin));
        assert!(s.rack.hosts.is_empty());
        assert_eq!(s.project.tracks[0].instrument, None);
        assert!(s.status.contains("Loading SlowKontakt"));

        // Releasing the gate lets the background load complete on the next tick.
        load_gate.signal();
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 1);
        assert_eq!(s.project.tracks[0].instrument.as_ref(), Some(&plugin));
        assert_eq!(s.history.undo_label(), Some("Change Instrument"));
    }

    /// Review M18: unloading a plugin and undoing "Change Instrument" never
    /// blocks the UI thread; the reload waits for state parking to finish so
    /// the plugin comes back with its parked state.
    #[test]
    fn undo_change_instrument_runs_off_thread_and_restores_parked_state() {
        let ctrl = FakePluginControls::new(b"patch-v1");
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("KontaktUndo");

        s.load_vst_path(plugin.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 1);

        // Simulate state changes inside the plugin, then gate both parking and reload.
        *ctrl.state_payload.lock().unwrap() = b"patch-v2".to_vec();
        let save_gate = DoneSignal::new();
        let load_gate = DoneSignal::new();
        *ctrl.save_gate.lock().unwrap() = Some(save_gate.clone());
        *ctrl.load_gate.lock().unwrap() = Some(load_gate.clone());

        // Unload returns immediately even though state parking is blocked.
        s.unload_vst();
        assert!(s.rack.hosts.is_empty());
        assert_eq!(s.project.tracks[0].instrument, None);

        // Undo returns immediately even though parking AND reload are blocked.
        s.undo();
        assert_eq!(s.project.tracks[0].instrument.as_ref(), Some(&plugin));
        assert!(s.is_loading_plugin(&plugin));
        assert!(s.rack.hosts.is_empty());
        // While reloading, the track falls back to the spare piano (slot 0).
        let plan = rack::plan(&s.project, &s.rack.slots, &s.rack.failed);
        assert_eq!(plan.routes[0].slot, 0);

        // Allow parking, then reload: the reload must see the parked "patch-v2" state.
        save_gate.signal();
        load_gate.signal();
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 1);
        let states = ctrl.loaded_states.lock().unwrap();
        assert_eq!(states.last(), Some(&Some(b"patch-v2".to_vec())));
    }

    /// Review M18: saving a project with a running plugin captures plugin state
    /// off-thread, returns `Saved::Pending`, and keeps `is_dirty` true if an
    /// edit lands while the save is still in flight.
    #[test]
    fn save_project_with_plugin_runs_off_thread_and_tracks_mid_save_edits() {
        let ctrl = FakePluginControls::new(b"kontakt-blob");
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("KontaktSave");

        s.load_vst_path(plugin.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        // Wait for the auto-opened editor job to finish, then close the editor
        // and let the host worker observe the close before saving.
        tick_until(&mut s, |s| s.pending_host_ops.is_empty());
        ctrl.editor_open.store(false, Ordering::Release);
        tick_until(&mut s, |s| !s.rack.hosts[0].handle.editor_open());

        let t0 = s.project.tracks[0].id;
        s.apply(
            "Mute",
            Edit::SetTrack {
                track: t0,
                field: TrackField::Mute(true),
            },
        );

        let save_gate = DoneSignal::new();
        *ctrl.save_gate.lock().unwrap() = Some(save_gate.clone());
        let path = temp_project("async-save");
        assert_eq!(s.save_project_to(path.clone()), Saved::Pending);
        assert!(s.is_saving());
        assert!(s.is_dirty());

        // Edit the project while the plugin state capture is still blocked.
        s.apply(
            "Volume",
            Edit::SetTrack {
                track: t0,
                field: TrackField::Volume(0.25),
            },
        );

        save_gate.signal();
        tick_until(&mut s, |s| !s.is_saving());
        assert_eq!(
            s.take_save_outcome(),
            Some(SaveOutcome::SavedWithPendingEdits)
        );
        assert!(
            s.is_dirty(),
            "volume edit made during async save must remain dirty"
        );

        let doc = Document::load(&path).unwrap();
        assert_eq!(
            doc.plugin_states.get(&plugin).map(Vec::as_slice),
            Some(b"kontakt-blob".as_slice())
        );
        assert!(doc.project.tracks[0].mute);
        assert!(
            (doc.project.tracks[0].volume - 1.0).abs() < 1e-6,
            "file has the pre-volume-edit snapshot"
        );

        // Undoing the mid-save edit returns cleanly to the saved state.
        s.undo();
        assert!(!s.is_dirty());
        std::fs::remove_file(path).ok();
    }

    /// Review M18: WAV export renders plugin stems off the UI thread too.
    #[test]
    fn export_wav_renders_plugin_stem_off_ui_thread() {
        let ctrl = FakePluginControls::new(b"render-state");
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("KontaktRender");

        s.load_vst_path(plugin.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());

        let render_gate = DoneSignal::new();
        *ctrl.render_gate.lock().unwrap() = Some(render_gate.clone());
        let out = std::env::temp_dir().join(format!(
            "surf-async-render-{}-{}.wav",
            std::process::id(),
            s.session_id
        ));

        s.export_wav_to(out.clone());
        assert!(s.rendering, "export must return while plugin stem renders");
        assert!(s.status.contains("Rendering KontaktRender"));

        render_gate.signal();
        tick_until(&mut s, |s| !s.rendering);
        assert!(s.status.starts_with("WAV ready"), "status: {}", s.status);
        assert_eq!(ctrl.render_count.load(Ordering::Relaxed), 1);
        assert!(out.exists());
        std::fs::remove_file(out).ok();
    }

    /// Review M18: cancelling a pending plugin pick before it finishes loading
    /// leaves the track on the piano and shuts down the late host off-thread.
    #[test]
    fn switching_to_piano_while_loading_discards_late_plugin() {
        let ctrl = FakePluginControls::new(b"unused");
        let load_gate = DoneSignal::new();
        *ctrl.load_gate.lock().unwrap() = Some(load_gate.clone());
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("DiscardedPlugin");

        s.load_vst_path(plugin.clone());
        assert!(s.is_loading_plugin(&plugin));

        // User changes their mind before the plugin finishes loading.
        s.unload_vst();
        assert!(!s.is_loading_plugin(&plugin));

        load_gate.signal();
        tick_until(&mut s, |s| s.loading_plugins.is_empty());
        assert!(s.rack.hosts.is_empty());
        assert_eq!(s.project.tracks[0].instrument, None);
    }

    /// Review M18: opening the editor and saving standalone VST state both run
    /// on the host's worker thread without blocking the UI thread.
    #[test]
    fn editor_open_and_save_vst_state_run_off_thread() {
        let ctrl = FakePluginControls::new(b"standalone-state");
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("KontaktOps");

        s.load_vst_path(plugin.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        tick_until(&mut s, |s| s.pending_host_ops.is_empty());
        ctrl.editor_open.store(false, Ordering::Release);
        s.plugins_touched = false;

        let editor_gate = DoneSignal::new();
        let save_gate = DoneSignal::new();
        *ctrl.editor_gate.lock().unwrap() = Some(editor_gate.clone());
        *ctrl.save_gate.lock().unwrap() = Some(save_gate.clone());

        s.open_vst_editor();
        s.save_vst_state();
        assert_eq!(s.pending_host_ops.len(), 2);

        editor_gate.signal();
        save_gate.signal();
        tick_until(&mut s, |s| s.pending_host_ops.is_empty());
        assert!(s.plugins_touched);
        assert!(
            s.status.contains("VST state saved in helper (16 bytes)"),
            "status: {}",
            s.status
        );
        let _ = std::fs::remove_file(vst_state_path_for(&plugin));
    }

    /// Review M18: a helper crash is surfaced off-thread via `HostHandle::is_alive`
    /// and its track falls back to its own piano slot.
    #[test]
    fn host_crash_is_detected_without_blocking_ui_thread() {
        let ctrl = FakePluginControls::new(b"live");
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("CrashyPlugin");

        s.load_vst_path(plugin.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 1);

        ctrl.alive.store(false, Ordering::Release);
        tick_until(&mut s, |s| s.rack.hosts.is_empty());
        assert!(s.rack.failed.contains(&plugin));
        assert!(
            s.status.contains("CrashyPlugin crashed"),
            "status: {}",
            s.status
        );
        assert_eq!(pianos(&s).len(), 2, "crashed track gets a piano slot");
    }

    struct PerPathBackend {
        by_path: BTreeMap<PathBuf, Arc<FakePluginControls>>,
    }

    impl PluginBackend for PerPathBackend {
        fn load(
            &self,
            plugin: &Path,
            sample_rate: u32,
            state_path: Option<&Path>,
        ) -> anyhow::Result<Box<dyn crate::plugin_host::PluginClient>> {
            let ctrl = self
                .by_path
                .get(plugin)
                .ok_or_else(|| anyhow::anyhow!("no fake backend for {}", plugin.display()))?;
            FakePluginControls::wait_gate(&ctrl.load_gate);
            let bytes = state_path.and_then(|p| std::fs::read(p).ok());
            ctrl.loaded_states.lock().unwrap().push(bytes);
            ctrl.load_count.fetch_add(1, Ordering::Relaxed);
            Ok(Box::new(FakePluginClient {
                name: plugin_label(plugin),
                sample_rate,
                ctrl: Arc::clone(ctrl),
            }))
        }
    }

    /// Review (PR #26): a stale load from an earlier `project_gen` finishing
    /// while the current project is parking the same plugin path must not
    /// overwrite the active park barrier in `retiring_hosts`.
    #[test]
    fn stale_load_does_not_clobber_active_park_barrier() {
        let ctrl = FakePluginControls::new(b"gen1-initial");
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("BarrierPlugin");

        // Advance to project_gen 1 via `open_project` so a synthetic gen-0
        // completion is stale.
        let empty_path = temp_project("barrier-empty");
        Document {
            project: two_tracks().project.clone(),
            plugin_states: BTreeMap::new(),
        }
        .save(&empty_path)
        .unwrap();
        s.open_project(&empty_path);
        std::fs::remove_file(&empty_path).ok();

        s.load_vst_path(plugin.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 1);

        // Start parking gen-1 with `save_gate` held closed.
        let save_gate = DoneSignal::new();
        *ctrl.save_gate.lock().unwrap() = Some(save_gate.clone());
        *ctrl.state_payload.lock().unwrap() = b"gen1-parked".to_vec();
        s.unload_vst();
        assert!(s.rack.hosts.is_empty());

        // Deliver a late gen-0 load completion for the SAME plugin path while
        // gen-1's park barrier is still active.
        let (stale_handle, stale_name, stale_inst) =
            HostHandle::spawn(Box::new(FakePluginClient {
                name: "BarrierPlugin".to_string(),
                sample_rate: s.audio.sample_rate(),
                ctrl: Arc::clone(&ctrl),
            }));
        let _ = s.load_tx.send(PluginLoadDone {
            path: plugin.clone(),
            project_gen: 0,
            state_used: None,
            used_project_state: false,
            result: Ok((stale_handle, stale_name, stale_inst)),
        });
        s.tick();

        // Undo immediately starts reloading `plugin`; it must still wait for
        // `save_gate` to write "gen1-parked" before loading.
        s.undo();
        assert!(s.is_loading_plugin(&plugin));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            s.is_loading_plugin(&plugin),
            "reload must stay blocked behind the active park barrier"
        );

        save_gate.signal();
        tick_until(&mut s, |s| !s.is_loading_plugins());
        let states = ctrl.loaded_states.lock().unwrap();
        assert_eq!(states.last(), Some(&Some(b"gen1-parked".to_vec())));
    }

    /// Review (PR #26): dropping `Session` (and its `HostHandle`s) never blocks
    /// the UI thread on an in-flight render or park, and temp parked files are
    /// reaped once background parking completes.
    #[test]
    fn drop_session_is_non_blocking_and_reaps_parked_files_after_park() {
        let ctrl = FakePluginControls::new(b"park-on-drop");
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("DropReap");

        s.load_vst_path(plugin.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());

        let parked = s.parked_state_path(&plugin);
        let save_gate = DoneSignal::new();
        *ctrl.save_gate.lock().unwrap() = Some(save_gate.clone());
        s.unload_vst();
        let park_signals = s.retiring_signals(&plugin);
        assert_eq!(park_signals.len(), 1);

        // Dropping `Session` while parking is still blocked must return
        // immediately rather than joining the host worker thread.
        let t0 = Instant::now();
        drop(s);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(250),
            "Session::drop blocked for {:?}",
            t0.elapsed()
        );

        // Release parking, wait until the park worker has actually finished
        // writing the file, and then verify the background reaper removes it.
        save_gate.signal();
        for sig in park_signals {
            sig.wait();
        }
        let deadline = Instant::now() + std::time::Duration::from_secs(2);
        while parked.exists() && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            !parked.exists(),
            "parked file {} was not cleaned up after delayed park",
            parked.display()
        );
    }

    /// Review (PR #26): when a session with an active host drops on quit,
    /// parked state files that have no active writers are deleted synchronously
    /// instead of relying on a detached thread that process exit would kill.
    #[test]
    fn drop_session_removes_idle_parked_files_synchronously_with_active_host() {
        let ctrl = FakePluginControls::new(b"opened-state");
        let plugin = fake_plugin_path("QuitCleanup");
        let proj_path = temp_project("quit-cleanup");
        let mut project = two_tracks().project.clone();
        project.tracks[0].instrument = Some(plugin.clone());
        Document {
            project,
            plugin_states: [(plugin.clone(), b"saved-in-project".to_vec())].into(),
        }
        .save(&proj_path)
        .unwrap();

        let mut s = two_tracks_with_backend(&ctrl);
        s.open_project(&proj_path);
        std::fs::remove_file(&proj_path).ok();
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 1);

        let parked = s.parked_state_path(&plugin);
        assert!(
            parked.exists(),
            "open_project must have written parked state"
        );

        // Block the active host on an in-flight render so its Shutdown cannot
        // complete during `drop(s)`. The idle parked file must still be deleted
        // synchronously before `drop(s)` returns.
        let render_gate = DoneSignal::new();
        *ctrl.render_gate.lock().unwrap() = Some(render_gate.clone());
        let wav = std::env::temp_dir().join(format!(
            "surf-quit-cleanup-{}-{}.wav",
            std::process::id(),
            s.session_id
        ));
        s.export_wav_to(wav.clone());

        let t0 = Instant::now();
        drop(s);
        assert!(
            t0.elapsed() < std::time::Duration::from_millis(250),
            "Session::drop blocked for {:?}",
            t0.elapsed()
        );
        assert!(
            !parked.exists(),
            "idle parked file {} must be deleted synchronously on drop",
            parked.display()
        );

        render_gate.signal();
        let _ = std::fs::remove_file(&wav);
    }

    /// Review (PR #26): picking the same plugin again while Undo/open is
    /// already loading it still refreshes instrument routing once the host
    /// attaches, rather than leaving the track on the fallback piano.
    #[test]
    fn re_picking_already_loading_plugin_refreshes_routing() {
        let ctrl = FakePluginControls::new(b"routing-state");
        let plugin = fake_plugin_path("RePickRouting");
        let proj_path = temp_project("repick-routing");
        let mut project = two_tracks().project.clone();
        project.tracks[0].instrument = Some(plugin.clone());
        project.tracks[1].instrument = Some(plugin.clone());
        Document {
            project,
            plugin_states: BTreeMap::new(),
        }
        .save(&proj_path)
        .unwrap();

        let load_gate = DoneSignal::new();
        *ctrl.load_gate.lock().unwrap() = Some(load_gate.clone());
        let mut s = two_tracks_with_backend(&ctrl);
        s.open_project(&proj_path);
        std::fs::remove_file(&proj_path).ok();
        assert!(s.is_loading_plugin(&plugin));

        // User picks the same plugin again on track 0 while `open_project` is
        // still loading it; this adds track 0 (which already references
        // `plugin`) to `assign_tracks`, making `set_instrument` a no-op.
        s.load_vst_path(plugin.clone());
        assert!(s.rack.sent_cc7.is_empty());

        load_gate.signal();
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 1);
        let slot = s.rack.hosts[0].slot;
        assert!(
            s.rack.sent_cc7.contains_key(&(slot, 0)) && s.rack.sent_cc7.contains_key(&(slot, 1)),
            "sync_instruments/send_plan must run when host attaches even after a no-op set_instrument"
        );
    }

    /// Review (PR #26): `save_project_to` and `export_wav_to` enqueue every
    /// host's work on the UI thread immediately, so unloading a second host
    /// while the first is still busy cannot preempt the second host's capture
    /// or render with `ParkAndShutdown`.
    #[test]
    fn unloading_second_host_mid_save_and_export_does_not_preempt_its_work() {
        let ctrl_a = FakePluginControls::new(b"state-a");
        let ctrl_b = FakePluginControls::new(b"state-b");
        let plugin_a = fake_plugin_path("HostA");
        let plugin_b = fake_plugin_path("HostB");
        let backend = Arc::new(PerPathBackend {
            by_path: [
                (plugin_a.clone(), Arc::clone(&ctrl_a)),
                (plugin_b.clone(), Arc::clone(&ctrl_b)),
            ]
            .into(),
        });
        let mut s = Session::with_plugin_backend(backend);
        let mut song = Song::demo();
        for n in song.notes.iter_mut().filter(|n| n.key < 55) {
            n.channel = 1;
        }
        s.set_project(Project::from_song(&song));
        let t0 = s.project.tracks[0].id;
        let t1 = s.project.tracks[1].id;

        s.set_input_track(Some(t0));
        s.load_vst_path(plugin_a.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        s.set_input_track(Some(t1));
        s.load_vst_path(plugin_b.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        tick_until(&mut s, |s| s.pending_host_ops.is_empty());
        ctrl_a.editor_open.store(false, Ordering::Release);
        ctrl_b.editor_open.store(false, Ordering::Release);
        tick_until(&mut s, |s| {
            s.rack.hosts.iter().all(|h| !h.handle.editor_open())
        });

        // 1. Async save: block HostA, start save, immediately unload HostB.
        let save_gate_a = DoneSignal::new();
        *ctrl_a.save_gate.lock().unwrap() = Some(save_gate_a.clone());
        let save_path = temp_project("two-host-fifo-save");
        assert_eq!(s.save_project_to(save_path.clone()), Saved::Pending);
        s.set_instrument(t1, None);
        save_gate_a.signal();
        tick_until(&mut s, |s| !s.is_saving());
        assert_eq!(
            s.take_save_outcome(),
            Some(SaveOutcome::SavedWithPendingEdits)
        );
        let doc = Document::load(&save_path).unwrap();
        assert_eq!(
            doc.plugin_states.get(&plugin_a).map(Vec::as_slice),
            Some(b"state-a".as_slice())
        );
        assert_eq!(
            doc.plugin_states.get(&plugin_b).map(Vec::as_slice),
            Some(b"state-b".as_slice())
        );
        std::fs::remove_file(&save_path).ok();

        // Reload HostB via Undo, then test WAV export with the same pattern.
        s.undo();
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.rack.hosts.len(), 2);

        let render_gate_a = DoneSignal::new();
        *ctrl_a.render_gate.lock().unwrap() = Some(render_gate_a.clone());
        let wav_path = std::env::temp_dir().join(format!(
            "surf-two-host-fifo-render-{}-{}.wav",
            std::process::id(),
            s.session_id
        ));
        s.export_wav_to(wav_path.clone());
        assert!(s.rendering);
        s.set_instrument(t1, None);
        render_gate_a.signal();
        tick_until(&mut s, |s| !s.rendering);
        assert!(s.status.starts_with("WAV ready"), "status: {}", s.status);
        assert_eq!(ctrl_a.render_count.load(Ordering::Relaxed), 1);
        assert_eq!(ctrl_b.render_count.load(Ordering::Relaxed), 1);
        std::fs::remove_file(&wav_path).ok();
    }

    /// Review (PR #26): if a plugin editor is open while an async save is in
    /// flight and then closed before the save finishes, the project must stay
    /// dirty and report `SavedWithPendingEdits` rather than clearing
    /// `plugins_touched`.
    #[test]
    fn closing_open_editor_mid_save_keeps_project_dirty() {
        let ctrl = FakePluginControls::new(b"editor-state");
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("EditorMidSave");

        s.load_vst_path(plugin.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        tick_until(&mut s, |s| s.pending_host_ops.is_empty());
        assert!(s.rack.hosts[0].handle.editor_open());

        let save_gate = DoneSignal::new();
        *ctrl.save_gate.lock().unwrap() = Some(save_gate.clone());
        let path = temp_project("editor-closed-mid-save");
        assert_eq!(s.save_project_to(path.clone()), Saved::Pending);

        // User edits in the already-open editor and closes it while the save
        // is still in flight.
        ctrl.editor_open.store(false, Ordering::Release);
        // Let the worker stay blocked on `save_gate`, release it, and wait for
        // `poll_project_save`: `save_gate` finishes with `editor_open == false`
        // right after `save_state`, while `editor_open_during_save` was already
        // recorded as true when the save began.
        save_gate.signal();
        tick_until(&mut s, |s| !s.is_saving());
        assert!(
            s.is_dirty(),
            "closing an editor mid-save must not clear plugins_touched"
        );
        assert_eq!(
            s.take_save_outcome(),
            Some(SaveOutcome::SavedWithPendingEdits)
        );
        std::fs::remove_file(&path).ok();
    }

    /// Review (PR #26): if one host's editor closes mid-save while a second
    /// host's editor remains open, per-host tracking still reports
    /// `SavedWithPendingEdits` so a deferred close/quit does not discard edits.
    #[test]
    fn closing_one_of_two_open_editors_mid_save_reports_pending_edits() {
        let ctrl_a = FakePluginControls::new(b"a-state");
        let ctrl_b = FakePluginControls::new(b"b-state");
        let plugin_a = fake_plugin_path("EditorHostA");
        let plugin_b = fake_plugin_path("EditorHostB");
        let backend = Arc::new(PerPathBackend {
            by_path: [
                (plugin_a.clone(), Arc::clone(&ctrl_a)),
                (plugin_b.clone(), Arc::clone(&ctrl_b)),
            ]
            .into(),
        });
        let mut s = Session::with_plugin_backend(backend);
        let mut song = Song::demo();
        for n in song.notes.iter_mut().filter(|n| n.key < 55) {
            n.channel = 1;
        }
        s.set_project(Project::from_song(&song));
        let t0 = s.project.tracks[0].id;
        let t1 = s.project.tracks[1].id;

        s.set_input_track(Some(t0));
        s.load_vst_path(plugin_a.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        s.set_input_track(Some(t1));
        s.load_vst_path(plugin_b.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        tick_until(&mut s, |s| s.pending_host_ops.is_empty());
        assert!(s.rack.hosts.iter().all(|h| h.handle.editor_open()));

        let save_gate_b = DoneSignal::new();
        *ctrl_b.save_gate.lock().unwrap() = Some(save_gate_b.clone());
        let path = temp_project("two-editors-one-closes");
        assert_eq!(s.save_project_to(path.clone()), Saved::Pending);

        // Close only editor A while host B is still blocked saving with its
        // editor open. Wait for A's cached editor_open flag to reflect closed
        // before releasing host B.
        ctrl_a.editor_open.store(false, Ordering::Release);
        tick_until(&mut s, |s| {
            s.rack
                .host(&plugin_a)
                .is_some_and(|h| !h.handle.editor_open())
        });
        assert!(
            s.rack
                .host(&plugin_b)
                .is_some_and(|h| h.handle.editor_open())
        );

        save_gate_b.signal();
        tick_until(&mut s, |s| !s.is_saving());
        assert_eq!(
            s.take_save_outcome(),
            Some(SaveOutcome::SavedWithPendingEdits)
        );
        std::fs::remove_file(&path).ok();
    }

    /// Review (PR #26): saving while a wanted plugin is still loading fails
    /// cleanly with a status message instead of writing a project without that
    /// plugin's state.
    #[test]
    fn save_project_rejects_while_plugins_are_loading() {
        let ctrl = FakePluginControls::new(b"loaded-state");
        let load_gate = DoneSignal::new();
        *ctrl.load_gate.lock().unwrap() = Some(load_gate.clone());
        let mut s = two_tracks_with_backend(&ctrl);
        let plugin = fake_plugin_path("SaveWaitLoad");

        s.load_vst_path(plugin.clone());
        assert!(s.is_loading_plugins());
        let path = temp_project("save-while-loading");
        assert_eq!(s.save_project_to(path.clone()), Saved::Failed);
        assert!(s.status.contains("loading"), "status: {}", s.status);
        assert!(!path.exists());

        load_gate.signal();
        tick_until(&mut s, |s| !s.is_loading_plugins());
        tick_until(&mut s, |s| s.pending_host_ops.is_empty());
        assert_eq!(s.save_project_to(path.clone()), Saved::Pending);
        tick_until(&mut s, |s| !s.is_saving());
        assert_eq!(s.take_save_outcome(), Some(SaveOutcome::Saved));
        let doc = Document::load(&path).unwrap();
        assert_eq!(
            doc.plugin_states.get(&plugin).map(Vec::as_slice),
            Some(b"loaded-state".as_slice())
        );
        std::fs::remove_file(&path).ok();
    }

    /// Review (PR #26): when an earlier plugin render fails, `export_wav_to`
    /// still awaits every remaining queued render before deleting `stem_dir`
    /// and reporting completion, so slower hosts cannot leak WAV files behind.
    #[test]
    fn export_wav_awaits_all_queued_renders_before_cleaning_stems() {
        let ctrl_a = FakePluginControls::new(b"a");
        let ctrl_b = FakePluginControls::new(b"b");
        let plugin_a = fake_plugin_path("FailRenderA");
        let plugin_b = fake_plugin_path("SlowRenderB");
        let backend = Arc::new(PerPathBackend {
            by_path: [
                (plugin_a.clone(), Arc::clone(&ctrl_a)),
                (plugin_b.clone(), Arc::clone(&ctrl_b)),
            ]
            .into(),
        });
        let mut s = Session::with_plugin_backend(backend);
        let mut song = Song::demo();
        for n in song.notes.iter_mut().filter(|n| n.key < 55) {
            n.channel = 1;
        }
        s.set_project(Project::from_song(&song));
        let t0 = s.project.tracks[0].id;
        let t1 = s.project.tracks[1].id;

        s.set_input_track(Some(t0));
        s.load_vst_path(plugin_a);
        tick_until(&mut s, |s| !s.is_loading_plugins());
        s.set_input_track(Some(t1));
        s.load_vst_path(plugin_b);
        tick_until(&mut s, |s| !s.is_loading_plugins());

        ctrl_a.fail_render.store(true, Ordering::Release);
        let render_gate_b = DoneSignal::new();
        *ctrl_b.render_gate.lock().unwrap() = Some(render_gate_b.clone());

        let wav_path = std::env::temp_dir().join(format!(
            "surf-render-drain-{}-{}.wav",
            std::process::id(),
            s.session_id
        ));
        s.export_wav_to(wav_path.clone());
        assert!(s.rendering);

        // Wait until host A has failed, then confirm export is still running
        // because host B's queued render has not finished yet.
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        while ctrl_a.render_count.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        s.tick();
        assert!(
            s.rendering,
            "export must wait for all queued renders before finishing"
        );

        render_gate_b.signal();
        tick_until(&mut s, |s| !s.rendering);
        assert!(
            s.status.starts_with("WAV render failed"),
            "status: {}",
            s.status
        );
        assert_eq!(ctrl_b.render_count.load(Ordering::Relaxed), 1);
        let stem_b = ctrl_b
            .last_render_output
            .lock()
            .unwrap()
            .clone()
            .expect("host B ran");
        assert!(
            !stem_b.exists() && !stem_b.parent().unwrap().exists(),
            "stem_dir must be removed only after host B finishes rendering"
        );
        std::fs::remove_file(&wav_path).ok();
    }

    /// Review (PR #26): undoing an instrument assignment while a slow load of
    /// another plugin is in flight invalidates the pending load so the late
    /// plugin neither overwrites the undone instrument nor clears the redo stack.
    #[test]
    fn undo_instrument_change_invalidates_pending_load_assignment() {
        let ctrl_a = FakePluginControls::new(b"a");
        let ctrl_b = FakePluginControls::new(b"b");
        let plugin_a = fake_plugin_path("UndoKeepA");
        let plugin_b = fake_plugin_path("UndoCancelB");
        let backend = Arc::new(PerPathBackend {
            by_path: [
                (plugin_a.clone(), Arc::clone(&ctrl_a)),
                (plugin_b.clone(), Arc::clone(&ctrl_b)),
            ]
            .into(),
        });
        let mut s = Session::with_plugin_backend(backend);
        s.set_project(Project::from_song(&Song::demo()));
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));

        // Load plugin A on track 0.
        s.load_vst_path(plugin_a.clone());
        tick_until(&mut s, |s| !s.is_loading_plugins());
        assert_eq!(s.project.tracks[0].instrument.as_ref(), Some(&plugin_a));

        // Start a slow load of plugin B on track 0, then Undo A back to piano.
        let gate_b = DoneSignal::new();
        *ctrl_b.load_gate.lock().unwrap() = Some(gate_b.clone());
        s.load_vst_path(plugin_b.clone());
        assert!(s.is_loading_plugin(&plugin_b));

        s.undo();
        assert_eq!(s.project.tracks[0].instrument, None);
        assert!(s.history.redo_label().is_some());
        assert!(
            !s.is_loading_plugins(),
            "undoing the track's instrument must drop B's pending assignment"
        );

        gate_b.signal();
        tick_until(&mut s, |s| s.loading_plugins.is_empty());
        assert_eq!(
            s.project.tracks[0].instrument, None,
            "late B load must not overwrite the undone piano"
        );
        assert!(
            s.history.redo_label().is_some(),
            "redo stack must stay intact"
        );
        assert!(s.rack.host(&plugin_b).is_none());
    }

    /// Review (PR #26): repeatedly picking distinct slow plugins on one track
    /// cannot spawn unbounded in-flight helpers past the max host limit, even
    /// after earlier picks become obsolete.
    #[test]
    fn obsolete_plugin_loads_are_bounded_by_max_hosts() {
        let ctrl = FakePluginControls::new(b"slow");
        let load_gate = DoneSignal::new();
        *ctrl.load_gate.lock().unwrap() = Some(load_gate.clone());
        let mut s = two_tracks_with_backend(&ctrl);
        let limit = s.max_plugin_hosts();

        for i in 0..limit {
            s.load_vst_path(fake_plugin_path(&format!("SlowSpam{i}")));
        }
        assert_eq!(s.loading_plugins.len(), limit);
        assert_eq!(s.loading_plugin_count(), 1);

        // One more distinct plugin must be rejected while `limit` helpers are
        // still in flight, keeping the last wanted pick intact.
        let extra = fake_plugin_path("SlowSpamOverflow");
        s.load_vst_path(extra.clone());
        assert_eq!(s.loading_plugins.len(), limit);
        assert!(!s.loading_plugins.contains_key(&extra));
        assert!(s.status.contains("still loading"), "status: {}", s.status);

        load_gate.signal();
        tick_until(&mut s, |s| s.loading_plugins.is_empty());
        assert_eq!(
            s.rack.hosts.len(),
            1,
            "only the final wanted plugin attaches"
        );
    }

    /// Review (PR #26): deleting a track while its plugin is loading drops its
    /// pending assignment immediately so saves and exports are not blocked.
    #[test]
    fn deleting_track_clears_pending_load_and_unblocks_save() {
        let ctrl = FakePluginControls::new(b"state");
        let load_gate = DoneSignal::new();
        *ctrl.load_gate.lock().unwrap() = Some(load_gate.clone());
        let mut s = two_tracks_with_backend(&ctrl);
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));

        let plugin = fake_plugin_path("DeletedTrackPlugin");
        s.load_vst_path(plugin);
        assert!(s.is_loading_plugins());

        s.apply("Delete Track", Edit::RemoveTrack { track: t0 });
        assert!(
            !s.is_loading_plugins(),
            "deleting the only target track must clear wanted-load state immediately"
        );
        let path = temp_project("save-after-delete-track");
        assert_eq!(s.save_project_to(path.clone()), Saved::Yes);
        std::fs::remove_file(&path).ok();

        load_gate.signal();
        tick_until(&mut s, |s| s.loading_plugins.is_empty());
        assert!(s.rack.hosts.is_empty());
    }

    #[test]
    fn export_wav_passes_timed_sustain_to_plugin_and_builtin() {
        let rms_window = |wav: &Path, start_sec: f64, end_sec: f64| -> f32 {
            let bytes = std::fs::read(wav).expect("valid wav");
            assert!(bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE");
            let mut sr = 48_000usize;
            let mut ch = 2usize;
            let mut bits = 24usize;
            let mut data: &[u8] = &[];
            let mut off = 12usize;
            while off + 8 <= bytes.len() {
                let id = &bytes[off..off + 4];
                let len = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
                let end = (off + 8 + len).min(bytes.len());
                let body = &bytes[off + 8..end];
                if id == b"fmt " && body.len() >= 16 {
                    ch = u16::from_le_bytes(body[2..4].try_into().unwrap()) as usize;
                    sr = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
                    bits = u16::from_le_bytes(body[14..16].try_into().unwrap()) as usize;
                } else if id == b"data" {
                    data = body;
                }
                off = off + 8 + len + (len & 1);
            }
            assert_eq!(bits, 24, "expected 24-bit PCM WAV");
            let samples: Vec<f32> = data
                .as_chunks::<3>()
                .0
                .iter()
                .map(|&b| {
                    let sign = if b[2] & 0x80 != 0 { 0xff } else { 0x00 };
                    i32::from_le_bytes([b[0], b[1], b[2], sign]) as f32 / 8_388_607.0
                })
                .collect();
            let a = (start_sec * sr as f64) as usize * ch;
            let b = ((end_sec * sr as f64) as usize * ch).min(samples.len());
            let slice = &samples[a..b];
            (slice.iter().map(|s| s * s).sum::<f32>() / slice.len().max(1) as f32).sqrt()
        };

        let make_project = |with_pedal: bool| {
            let mut p = Project::empty();
            p.tempos[0].bpm = 120.0; // 1 beat = 480 ticks = 0.5 s
            let r_id = p.alloc();
            let n_id = p.alloc();
            let controls = if with_pedal {
                let c_dn = p.alloc();
                let c_up = p.alloc();
                vec![
                    ControlEvent {
                        id: c_dn,
                        controller: surf_core::song::CC_SUSTAIN,
                        value: 127,
                        tick: 0,
                    },
                    ControlEvent {
                        id: c_up,
                        controller: surf_core::song::CC_SUSTAIN,
                        value: 0,
                        tick: 960, // 1.0 s
                    },
                ]
            } else {
                Vec::new()
            };
            p.tracks[0].regions.push(surf_core::project::Region {
                id: r_id,
                name: "Part".to_string(),
                start: 0,
                len: 1920,
                notes: vec![surf_core::project::Note {
                    id: n_id,
                    key: 60,
                    velocity: 100,
                    start: 0,
                    len: 96, // 0.1 s
                    hand: None,
                    voice: 0,
                }],
                controls,
            });
            p
        };

        // 1. Built-in piano path
        let noop_ctrl = FakePluginControls::new(b"");
        let mut bi_dry = Session::with_plugin_backend(Arc::new(FakePluginBackend {
            ctrl: Arc::clone(&noop_ctrl),
        }));
        bi_dry.set_project(make_project(false));
        let bi_dry_wav = std::env::temp_dir().join(format!(
            "surf-export-builtin-sustain-dry-{}.wav",
            std::process::id()
        ));
        bi_dry.export_wav_to(bi_dry_wav.clone());
        tick_until(&mut bi_dry, |s| !s.rendering);

        let mut bi_wet =
            Session::with_plugin_backend(Arc::new(FakePluginBackend { ctrl: noop_ctrl }));
        bi_wet.set_project(make_project(true));
        let bi_wet_wav = std::env::temp_dir().join(format!(
            "surf-export-builtin-sustain-wet-{}.wav",
            std::process::id()
        ));
        bi_wet.export_wav_to(bi_wet_wav.clone());
        tick_until(&mut bi_wet, |s| !s.rendering);

        let bi_dry_rms = rms_window(&bi_dry_wav, 0.45, 0.85);
        let bi_wet_rms = rms_window(&bi_wet_wav, 0.45, 0.85);
        assert!(
            bi_wet_rms > bi_dry_rms * 5.0 && bi_wet_rms > 0.005,
            "built-in WAV export must honor CC 64 sustain (dry={bi_dry_rms:.5}, wet={bi_wet_rms:.5})"
        );
        std::fs::remove_file(&bi_dry_wav).ok();
        std::fs::remove_file(&bi_wet_wav).ok();

        // 2. Plugin host stem path
        let ctrl = FakePluginControls::new(b"sustain");
        let plugin = fake_plugin_path("SustainExportPlugin");
        let mut dry_s = Session::with_plugin_backend(Arc::new(FakePluginBackend {
            ctrl: Arc::clone(&ctrl),
        }));
        dry_s.set_project(make_project(false));
        dry_s.load_vst_path(plugin.clone());
        tick_until(&mut dry_s, |s| !s.is_loading_plugins());
        let dry_wav = std::env::temp_dir().join(format!(
            "surf-export-sustain-dry-{}.wav",
            std::process::id()
        ));
        dry_s.export_wav_to(dry_wav.clone());
        tick_until(&mut dry_s, |s| !s.rendering);

        let mut wet_s = Session::with_plugin_backend(Arc::new(FakePluginBackend {
            ctrl: Arc::clone(&ctrl),
        }));
        wet_s.set_project(make_project(true));
        wet_s.load_vst_path(plugin);
        tick_until(&mut wet_s, |s| !s.is_loading_plugins());
        let wet_wav = std::env::temp_dir().join(format!(
            "surf-export-sustain-wet-{}.wav",
            std::process::id()
        ));
        wet_s.export_wav_to(wet_wav.clone());
        tick_until(&mut wet_s, |s| !s.rendering);

        let dry_rms = rms_window(&dry_wav, 0.45, 0.85);
        let wet_rms = rms_window(&wet_wav, 0.45, 0.85);
        assert!(
            wet_rms > dry_rms * 5.0 && wet_rms > 0.005,
            "plugin WAV export must honor CC 64 sustain (dry={dry_rms:.5}, wet={wet_rms:.5})"
        );
        std::fs::remove_file(&dry_wav).ok();
        std::fs::remove_file(&wet_wav).ok();
    }

    #[test]
    fn control_only_take_and_half_pedal_values_are_retained() {
        let mut s = two_tracks();
        let before_regions = s.project.tracks[0].regions.len();
        s.toggle_record();
        let t0 = Instant::now();
        s.handle_live(LiveEvent::Sustain(48), t0, false);
        s.handle_live(
            LiveEvent::Sustain(0),
            t0 + std::time::Duration::from_millis(200),
            false,
        );
        s.toggle_record();
        assert_eq!(
            s.project.tracks[0].regions.len(),
            before_regions + 1,
            "a take with only pedal events must still create a region"
        );
        let take_region = s.project.tracks[0].regions.last().unwrap();
        let vals: Vec<u8> = take_region.controls.iter().map(|c| c.value).collect();
        assert_eq!(
            vals,
            vec![48, 0],
            "half-pedal CC 64 value must be preserved"
        );
    }

    #[test]
    fn empty_take_with_preheld_sustain_does_not_create_region() {
        let mut s = two_tracks();
        let before_regions = s.project.tracks[0].regions.len();
        let t0 = Instant::now();
        s.handle_live(LiveEvent::Sustain(127), t0, false);
        s.toggle_record();
        s.toggle_record();
        assert_eq!(
            s.project.tracks[0].regions.len(),
            before_regions,
            "holding the pedal without playing or moving it must not create an empty take"
        );
    }

    #[test]
    fn control_only_project_can_export_midi_and_boundary_release_does_not_pad_bar() {
        let mut s = Session::new();
        let mut p = Project::new("pedal-only");
        let tid = p.alloc();
        p.tracks.push(surf_core::project::Track {
            id: tid,
            name: "Piano".to_string(),
            color: 0,
            channel: 0,
            volume: 1.0,
            mute: false,
            solo: false,
            instrument: None,
            bank: 0,
            program: 0,
            hand: None,
            regions: vec![],
        });
        s.set_project(p);
        s.set_input_track(Some(tid));
        assert!(!s.can_export_midi());

        // Record a 1-bar take (at 120 BPM, 4/4 -> 1 bar = 2.0 s = 1920 ticks)
        // ending with CC 64 = 0 right on the bar boundary.
        s.toggle_record();
        let t0 = Instant::now();
        s.recorder.start(t0);
        s.handle_live(LiveEvent::Sustain(127), t0, false);
        s.handle_live(
            LiveEvent::Sustain(0),
            t0 + std::time::Duration::from_secs(2),
            false,
        );
        s.toggle_record();

        assert_eq!(s.project.tracks[0].regions.len(), 1);
        assert_eq!(
            s.project.tracks[0].regions[0]
                .controls
                .last()
                .map(|c| (c.tick, c.value)),
            Some((1920, 0))
        );
        assert_eq!(
            s.project.tracks[0].regions[0].len, 1920,
            "final CC 64 = 0 at bar end must not pad an extra empty bar"
        );
        assert!(
            s.can_export_midi(),
            "control-only take must be exportable to MIDI"
        );
    }

    #[test]
    fn live_sustain_highlight_uses_cc64_threshold_and_playback_highlights_sustained_notes() {
        let mut s = Session::new();
        let now = Instant::now();
        // Press pedal (127), strike & release C4, then lower pedal below 64 (48).
        s.handle_live(LiveEvent::Sustain(127), now, true);
        s.handle_live(
            LiveEvent::NoteOn {
                key: 60,
                velocity: 100,
            },
            now,
            true,
        );
        s.handle_live(LiveEvent::NoteOff { key: 60 }, now, true);
        assert!(s.sustain);
        assert!(s.sustained_keys.contains(&60));
        assert!(s.active_keys().contains(&60));

        // Recording still captures the raw value 48, while highlighting clears at < 64.
        s.toggle_record();
        s.handle_live(LiveEvent::Sustain(48), Instant::now(), true);
        assert!(
            !s.sustain,
            "sustain highlighting state must turn off below CC 64 threshold"
        );
        assert!(
            s.sustained_keys.is_empty(),
            "sustained keys must clear when pedal drops below 64"
        );
        let raw_recorded = s
            .recorder
            .finish(Instant::now())
            .controls
            .iter()
            .any(|c| c.controller == CC_SUSTAIN && c.value == 48);
        assert!(
            raw_recorded,
            "raw CC 64 value 48 must still be forwarded to the recorder"
        );

        // Playback highlighting: note [0.0, 0.1] under pedal [0.0..1.0] stays
        // highlighted at 0.5 s and clears at 1.0 s without stretching note len.
        let mut p = Project::new("playback-sustain-highlight");
        let tid = p.alloc();
        let rid = p.alloc();
        let nid = p.alloc();
        let c1 = p.alloc();
        let c2 = p.alloc();
        p.tracks.push(surf_core::project::Track {
            id: tid,
            name: "Piano".to_string(),
            color: 0,
            channel: 0,
            volume: 1.0,
            mute: false,
            solo: false,
            instrument: None,
            bank: 0,
            program: 0,
            hand: None,
            regions: vec![surf_core::project::Region {
                id: rid,
                name: "R".to_string(),
                start: 0,
                len: 1920,
                notes: vec![surf_core::project::Note {
                    id: nid,
                    key: 64,
                    velocity: 100,
                    start: 0,
                    len: 96, // 0.1 s at 120 BPM
                    hand: None,
                    voice: 0,
                }],
                controls: vec![
                    surf_core::project::ControlEvent {
                        id: c1,
                        controller: CC_SUSTAIN,
                        tick: 0,
                        value: 127,
                    },
                    surf_core::project::ControlEvent {
                        id: c2,
                        controller: CC_SUSTAIN,
                        tick: 960, // 1.0 s at 120 BPM
                        value: 0,
                    },
                ],
            }],
        });
        s.timeline = p.timeline();
        s.engine.duration = s.timeline.duration;
        s.engine.position = 0.5;
        assert!(
            s.active_keys().contains(&64),
            "released note held by CC 64 must stay highlighted during playback"
        );
        s.engine.position = 1.0;
        assert!(
            !s.active_keys().contains(&64),
            "note highlight must clear when CC 64 lifts at 1.0 s"
        );
        assert_eq!(
            p.tracks[0].regions[0].notes[0].len, 96,
            "editable note duration must remain untouched"
        );
    }

    #[test]
    fn load_soundfont_runs_off_thread_shares_bank_and_supports_undo() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-session-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2_path = dir.join("GrandSampled.sf2");
        let sf2_abs = std::path::absolute(&sf2_path).unwrap();
        std::fs::write(&sf2_path, soundfont::synthetic_test_sf2()).unwrap();

        let mut s = two_tracks();
        let t0 = s.project.tracks[0].id;
        let t1 = s.project.tracks[1].id;
        s.set_input_track(Some(t0));

        // First load parses off-thread and assigns track 0 once ready.
        s.load_soundfont_path(sf2_path.clone());
        tick_until(&mut s, |s| !s.is_loading_soundfonts());

        assert_eq!(
            s.project.track(t0).unwrap().instrument,
            Some(sf2_abs.clone())
        );
        assert!(s.soundfont_name(&sf2_abs).is_some());
        assert!(
            s.rack
                .slots
                .contains(&Some(Source::SoundFont(t0, sf2_abs.clone()))),
            "track 0 should hold a SoundFont slot"
        );
        assert!(
            s.soundfont_scan.iter().any(|e| e.path == sf2_abs),
            "loaded SoundFont should be registered in Library scan list"
        );

        // Second track hits the in-memory SoundFontBank cache immediately and
        // gets its own engine slot for independent fader gain.
        s.set_input_track(Some(t1));
        s.load_soundfont_path(sf2_path.clone());
        assert!(!s.is_loading_soundfonts(), "second track should hit cache");
        assert!(
            s.rack
                .slots
                .contains(&Some(Source::SoundFont(t1, sf2_abs.clone()))),
            "track 1 should get its own SoundFont slot"
        );
        let sf_slots: Vec<usize> = s
            .rack
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, src)| matches!(src, Some(Source::SoundFont(_, _))).then_some(i))
            .collect();
        assert_eq!(sf_slots.len(), 2, "each track gets an independent slot");

        // Undo returns track 1 to Surf Piano while track 0 stays on the SoundFont.
        s.undo();
        assert_eq!(s.project.track(t1).unwrap().instrument, None);
        assert!(s.rack.slots.contains(&Some(Source::Piano(t1))));
        assert!(
            s.rack
                .slots
                .contains(&Some(Source::SoundFont(t0, sf2_abs.clone())))
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn soundfont_project_round_trip_and_missing_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-roundtrip-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2_path = dir.join("Upright.sf2");
        let sf2_abs = std::path::absolute(&sf2_path).unwrap();
        let proj_path = dir.join("song.surf");
        std::fs::write(&sf2_path, soundfont::synthetic_test_sf2()).unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.load_soundfont_path(sf2_path.clone());
        tick_until(&mut s, |s| !s.is_loading_soundfonts());

        // Saving a SoundFont project is synchronous and writes no VST plugin state blob.
        assert_eq!(s.save_project_to(proj_path.clone()), Saved::Yes);
        let saved_doc = Document::load(&proj_path).unwrap();
        assert!(
            saved_doc.plugin_states.is_empty(),
            "SoundFont tracks must not emit VST plugin state blobs"
        );
        assert_eq!(
            saved_doc.project.tracks[0].instrument,
            Some(sf2_abs.clone())
        );

        // Re-open in a fresh session: SoundFont loads asynchronously and binds.
        let mut reopened = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        reopened.open_project(&proj_path);
        tick_until(&mut reopened, |s| !s.is_loading_soundfonts());
        assert!(
            reopened
                .rack
                .slots
                .contains(&Some(Source::SoundFont(t0, sf2_abs.clone()))),
            "reopened project should bind SoundFont slot"
        );
        assert!(
            reopened.status.starts_with("Opened "),
            "status: {}",
            reopened.status
        );

        // Delete the .sf2 and open again: must fall back cleanly to Surf Piano.
        std::fs::remove_file(&sf2_path).unwrap();
        let mut missing = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        missing.open_project(&proj_path);
        tick_until(&mut missing, |s| !s.is_loading_soundfonts());
        assert!(missing.rack.failed.contains(&sf2_abs));
        assert!(missing.rack.slots.contains(&Some(Source::Piano(t0))));
        assert!(
            missing.status.contains("playing the piano instead"),
            "missing SoundFont should report piano fallback: {}",
            missing.status
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_wav_renders_soundfont_track_and_default_piano_with_sustain() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-export-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2_path = dir.join("TestPiano.sf2");
        let bytes = soundfont::synthetic_test_sf2();
        std::fs::write(&sf2_path, &bytes).unwrap();
        let bank = SoundFontBank::from_bytes("Test Piano", &bytes).unwrap();

        let make_sustain_project = || {
            let mut p = Project::new("sf2-sustain");
            let tid = p.alloc();
            let rid = p.alloc();
            let nid = p.alloc();
            let c1 = p.alloc();
            let c2 = p.alloc();
            p.tracks.push(surf_core::project::Track {
                id: tid,
                name: "Piano".to_string(),
                color: 0,
                channel: 0,
                volume: 1.0,
                mute: false,
                solo: false,
                instrument: None,
                bank: 0,
                program: 0,
                hand: None,
                regions: vec![surf_core::project::Region {
                    id: rid,
                    name: "Take".to_string(),
                    start: 0,
                    len: 1920,
                    notes: vec![surf_core::project::Note {
                        id: nid,
                        key: 60,
                        velocity: 110,
                        start: 0,
                        len: 96, // 0.1 s at 120 BPM
                        hand: None,
                        voice: 0,
                    }],
                    controls: vec![
                        surf_core::project::ControlEvent {
                            id: c1,
                            controller: CC_SUSTAIN,
                            tick: 0,
                            value: 127,
                        },
                        surf_core::project::ControlEvent {
                            id: c2,
                            controller: CC_SUSTAIN,
                            tick: 960, // 1.0 s
                            value: 0,
                        },
                    ],
                }],
            });
            p
        };

        let read_window_rms = |wav_path: &Path, start_sec: f64, end_sec: f64| -> f32 {
            let bytes = std::fs::read(wav_path).expect("valid wav");
            assert!(bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE");
            let mut sr = 48_000usize;
            let mut ch = 2usize;
            let mut bits = 24usize;
            let mut data: &[u8] = &[];
            let mut off = 12usize;
            while off + 8 <= bytes.len() {
                let id = &bytes[off..off + 4];
                let len = u32::from_le_bytes(bytes[off + 4..off + 8].try_into().unwrap()) as usize;
                let end = (off + 8 + len).min(bytes.len());
                let body = &bytes[off + 8..end];
                if id == b"fmt " && body.len() >= 16 {
                    ch = u16::from_le_bytes(body[2..4].try_into().unwrap()) as usize;
                    sr = u32::from_le_bytes(body[4..8].try_into().unwrap()) as usize;
                    bits = u16::from_le_bytes(body[14..16].try_into().unwrap()) as usize;
                } else if id == b"data" {
                    data = body;
                }
                off = off + 8 + len + (len & 1);
            }
            assert_eq!(bits, 24, "expected 24-bit PCM WAV");
            let samples: Vec<f32> = data
                .as_chunks::<3>()
                .0
                .iter()
                .map(|&b| {
                    let sign = if b[2] & 0x80 != 0 { 0xff } else { 0x00 };
                    i32::from_le_bytes([b[0], b[1], b[2], sign]) as f32 / 8_388_607.0
                })
                .collect();
            let start = (start_sec * sr as f64) as usize * ch;
            let end = ((end_sec * sr as f64) as usize * ch).min(samples.len());
            let slice = &samples[start..end];
            let sum_sq: f32 = slice.iter().map(|&x| x * x).sum();
            (sum_sq / slice.len().max(1) as f32).sqrt()
        };

        // 1. Per-track SoundFont export
        let mut s_track = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        s_track.set_project(make_sustain_project());
        s_track.load_soundfont_path(sf2_path.clone());
        tick_until(&mut s_track, |s| !s.is_loading_soundfonts());
        let wav_track = dir.join("track-sf2.wav");
        s_track.export_wav_to(wav_track.clone());
        tick_until(&mut s_track, |s| !s.rendering);
        assert!(
            s_track.status.starts_with("WAV ready:"),
            "track export failed: {}",
            s_track.status
        );
        assert!(
            read_window_rms(&wav_track, 0.35, 0.75) > 0.01,
            "per-track SoundFont WAV should sustain while CC 64 is held"
        );

        // 2. Default sampled piano export (instrument == None + default_soundfont set)
        let mut s_default = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        s_default.set_project(make_sustain_project());
        s_default.set_default_soundfont(Some(bank));
        assert_eq!(s_default.default_soundfont_name(), Some("Test Piano"));
        let wav_default = dir.join("default-sf2.wav");
        s_default.export_wav_to(wav_default.clone());
        tick_until(&mut s_default, |s| !s.rendering);
        assert!(
            s_default.status.starts_with("WAV ready:"),
            "default piano export failed: {}",
            s_default.status
        );
        assert!(
            read_window_rms(&wav_default, 0.35, 0.75) > 0.01,
            "default sampled piano WAV should sustain while CC 64 is held"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_and_track_soundfont_loads_deduplicate_and_guard_export_and_save() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-dedup-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2_path = dir.join("UprightPiano.sf2");
        let sf2_abs = std::path::absolute(&sf2_path).unwrap();
        let proj_path = dir.join("pending.surf");
        std::fs::write(&sf2_path, soundfont::synthetic_test_sf2()).unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));

        // Start a default piano load: WAV export must wait until it finishes.
        s.spawn_default_soundfont_load(sf2_path.clone());
        assert!(s.is_loading_default_soundfont());
        assert!(s.is_loading_soundfonts());
        assert!(
            !s.can_export_wav(),
            "WAV export must wait while default SoundFont is loading"
        );
        assert!(
            s.status.contains("Wait for instruments"),
            "status: {}",
            s.status
        );

        // Request the exact same .sf2 for track 0 before the default load lands:
        // must reuse the single in-flight load rather than spawning a second parse,
        // and must block saving until the track assignment resolves.
        s.load_soundfont_path(sf2_path.clone());
        assert_eq!(
            s.loading_soundfonts.len(),
            1,
            "default and per-track load of the same .sf2 must coalesce"
        );
        assert_eq!(
            s.save_project_to(proj_path.clone()),
            Saved::Failed,
            "save_project_to must wait while a track SoundFont load is pending"
        );
        assert!(
            s.status.contains("Wait for instruments"),
            "status: {}",
            s.status
        );
        assert!(!proj_path.exists());

        tick_until(&mut s, |s| !s.is_loading_soundfonts());
        assert!(!s.is_loading_default_soundfont());
        assert_eq!(
            s.project.track(t0).unwrap().instrument,
            Some(sf2_abs.clone())
        );
        let default_bank = s.default_soundfont.as_ref().expect("default bank loaded");
        let track_bank = s.soundfonts.get(&sf2_abs).expect("cached bank loaded");
        assert!(
            default_bank.shares_font_with(track_bank),
            "default piano and per-track bank must share one parsed Arc<SoundFont>"
        );
        assert_eq!(s.save_project_to(proj_path.clone()), Saved::Yes);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_auto_discovers_newly_installed_default_piano() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-rescan-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2_path = dir.join("UprightPianoKW.sf2");
        let sf2_abs = std::path::absolute(&sf2_path).unwrap();
        std::fs::write(&sf2_path, soundfont::synthetic_test_sf2()).unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        s.soundfont_scan = soundfont::scan_folder(&dir);

        // Disabled auto-discovery leaves default piano untouched.
        assert!(!s.maybe_load_default_soundfont_from_scan());
        assert!(s.default_soundfont_name().is_none());

        // Enabling auto-discovery (as in production Session::new) lets SCAN
        // upgrade the default piano automatically.
        s.auto_discover_soundfonts = true;
        assert!(s.maybe_load_default_soundfont_from_scan());
        tick_until(&mut s, |s| !s.is_loading_soundfonts());
        assert_eq!(s.default_soundfont_name(), Some("UprightPianoKW"));
        assert!(s.soundfonts.contains_key(&sf2_abs));

        // Subsequent scans are a no-op once a default piano is already loaded.
        assert!(!s.maybe_load_default_soundfont_from_scan());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn soundfont_load_queue_is_bounded_and_skips_obsolete_entries() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-queue-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = soundfont::synthetic_test_sf2();
        let sf_a = std::path::absolute(dir.join("BankA.sf2")).unwrap();
        let sf_b = std::path::absolute(dir.join("BankB.sf2")).unwrap();
        let sf_c = std::path::absolute(dir.join("BankC.sf2")).unwrap();
        std::fs::write(&sf_a, &bytes).unwrap();
        std::fs::write(&sf_b, &bytes).unwrap();
        std::fs::write(&sf_c, &bytes).unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));

        // Rapidly switch track 0 across A -> B -> C without ticking in between.
        // A starts immediately; B is queued behind it, then pruned before ever
        // spawning once C supersedes it.
        s.load_soundfont_path(sf_a.clone());
        s.load_soundfont_path(sf_b.clone());
        s.load_soundfont_path(sf_c.clone());

        let started_count = s.loading_soundfonts.values().filter(|p| p.started).count();
        assert_eq!(
            started_count, MAX_CONCURRENT_SOUNDFONT_LOADS,
            "at most MAX_CONCURRENT_SOUNDFONT_LOADS parses may run concurrently"
        );
        assert!(
            !s.loading_soundfonts.contains_key(&sf_b),
            "superseded queued entry B must be pruned before parsing"
        );
        assert!(
            s.loading_soundfonts.contains_key(&sf_c),
            "latest selection C must stay queued"
        );

        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());
        assert_eq!(s.project.track(t0).unwrap().instrument, Some(sf_c.clone()));
        assert!(s.soundfonts.contains_key(&sf_c));
        assert!(
            !s.soundfonts.contains_key(&sf_a),
            "superseded bank A must not linger in cache"
        );
        assert!(!s.soundfonts.contains_key(&sf_b));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unused_soundfont_banks_are_evicted_and_reload_on_undo() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-evict-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bytes = soundfont::synthetic_test_sf2();
        let sf_a = std::path::absolute(dir.join("BankA.sf2")).unwrap();
        let sf_b = std::path::absolute(dir.join("BankB.sf2")).unwrap();
        let sf_default = std::path::absolute(dir.join("DefaultPiano.sf2")).unwrap();
        std::fs::write(&sf_a, &bytes).unwrap();
        std::fs::write(&sf_b, &bytes).unwrap();
        std::fs::write(&sf_default, &bytes).unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));

        // Load default piano and bank A on track 0.
        s.spawn_default_soundfont_load(sf_default.clone());
        s.load_soundfont_path(sf_a.clone());
        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());
        assert!(s.soundfonts.contains_key(&sf_default));
        assert!(s.soundfonts.contains_key(&sf_a));

        // Switching track 0 to bank B evicts unused bank A while keeping default.
        s.load_soundfont_path(sf_b.clone());
        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());
        assert_eq!(s.project.track(t0).unwrap().instrument, Some(sf_b.clone()));
        assert!(s.soundfonts.contains_key(&sf_b));
        assert!(s.soundfonts.contains_key(&sf_default));
        assert!(
            !s.soundfonts.contains_key(&sf_a),
            "unreferenced bank A must be evicted from cache"
        );

        // Undo restores bank A asynchronously and evicts bank B.
        s.undo();
        assert_eq!(s.project.track(t0).unwrap().instrument, Some(sf_a.clone()));
        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());
        assert!(s.soundfonts.contains_key(&sf_a));
        assert!(!s.soundfonts.contains_key(&sf_b));
        assert!(
            s.rack
                .slots
                .contains(&Some(Source::SoundFont(t0, sf_a.clone())))
        );

        // Replacing the project evicts track banks while preserving default piano.
        s.set_project(Project::new("Fresh"));
        assert!(s.soundfonts.contains_key(&sf_default));
        assert!(!s.soundfonts.contains_key(&sf_a));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn panicking_soundfont_parse_returns_err_and_does_not_stall_queue() {
        let err = run_soundfont_load_caught(|| panic!("corrupt sf2 zone index"))
            .expect_err("panic must be converted to Err");
        assert!(
            err.to_string().contains("corrupt sf2 zone index"),
            "unexpected error: {err:#}"
        );

        // Verify a failed load at the head of the single-worker queue unblocks
        // the next queued valid SoundFont load.
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-unblock-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bad_sf = std::path::absolute(dir.join("Corrupt.sf2")).unwrap();
        let good_sf = std::path::absolute(dir.join("GoodPiano.sf2")).unwrap();
        std::fs::write(&bad_sf, b"not a valid sf2").unwrap();
        std::fs::write(&good_sf, soundfont::synthetic_test_sf2()).unwrap();

        let mut s = two_tracks();
        let t0 = s.project.tracks[0].id;
        let t1 = s.project.tracks[1].id;
        s.set_input_track(Some(t0));
        s.load_soundfont_path(bad_sf);
        s.set_input_track(Some(t1));
        s.load_soundfont_path(good_sf.clone());

        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());
        assert_eq!(s.project.track(t1).unwrap().instrument, Some(good_sf));
        assert!(s.project.track(t0).unwrap().instrument.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_soundfont_upgrade_waits_until_piano_is_idle() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-defer-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2 = std::path::absolute(dir.join("GrandDeferred.sf2")).unwrap();
        std::fs::write(&sf2, soundfont::synthetic_test_sf2()).unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        // Hold the sustain pedal so the piano is actively sounding when the
        // background default SoundFont load completes.
        s.typing_sustain(true);
        assert!(s.is_piano_sounding());

        s.spawn_default_soundfont_load(sf2.clone());
        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());

        assert!(
            s.default_soundfont.is_none(),
            "slot swap must wait while piano is sounding"
        );
        assert!(
            s.pending_default_soundfont.is_some(),
            "loaded default SoundFont must be queued until idle"
        );
        assert!(
            s.soundfonts.contains_key(&sf2),
            "deferred default bank must not be evicted before activation"
        );

        // Once the pedal releases and the piano goes idle, the next tick
        // activates the sampled piano cleanly.
        s.typing_sustain(false);
        s.tick();
        assert_eq!(s.default_soundfont_name(), Some("GrandDeferred"));
        assert!(s.pending_default_soundfont.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unwanted_failed_soundfont_load_retires_pending_open() {
        let dir = std::env::temp_dir().join(format!(
            "surf-sf2-open-retire-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let bad_sf = std::path::absolute(dir.join("Broken.sf2")).unwrap();
        std::fs::write(&bad_sf, b"broken sf2 data").unwrap();
        let proj_path = dir.join("song.surf");

        let mut proj = Project::empty();
        proj.name = "RetireTest".to_string();
        proj.tracks[0].instrument = Some(bad_sf.clone());
        Document {
            project: proj,
            plugin_states: BTreeMap::new(),
        }
        .save(&proj_path)
        .unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        s.open_project(&proj_path);
        assert!(s.pending_open.is_some());

        // Reassign the track away from the failing SoundFont while its load
        // is already in flight so `wanted_by_track` becomes false.
        let t0 = s.project.tracks[0].id;
        s.set_instrument(t0, None);

        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());
        assert!(
            s.pending_open.is_none(),
            "unwanted failed SoundFont load must still retire pending_open"
        );
        assert!(
            s.status.starts_with("Opened RetireTest"),
            "status: {}",
            s.status
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_gm_instrument_and_drum_kit_round_trip_with_undo() {
        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));

        // Pick GM Violin (#041 -> program 40).
        s.select_gm_instrument(40);
        let t = s.project.track(t0).unwrap();
        assert_eq!(t.instrument, None);
        assert_eq!(t.channel, 0);
        assert_eq!(t.bank, 0);
        assert_eq!(t.program, 40);
        assert_eq!(s.track_preset_name(t).as_deref(), Some("Violin"));

        // Switch to GM Room Kit on MIDI channel 10 (program 8).
        s.select_gm_drum_kit(8);
        let t = s.project.track(t0).unwrap();
        assert_eq!(t.channel, DRUM_CHANNEL);
        assert_eq!(t.program, 8);
        assert_eq!(s.track_preset_name(t).as_deref(), Some("Room Kit"));

        // Switch back to a melodic GM instrument (Trumpet, program 56): leaves channel 10.
        s.select_gm_instrument(56);
        let t = s.project.track(t0).unwrap();
        assert_eq!(t.channel, 0);
        assert_eq!(t.program, 56);

        // Undo reverts the entire batch (channel + program) in one step.
        s.undo();
        let t = s.project.track(t0).unwrap();
        assert_eq!(t.channel, DRUM_CHANNEL);
        assert_eq!(t.program, 8);

        s.undo();
        let t = s.project.track(t0).unwrap();
        assert_eq!(t.channel, 0);
        assert_eq!(t.program, 40);

        s.undo();
        let t = s.project.track(t0).unwrap();
        assert_eq!(t.channel, 0);
        assert_eq!(t.program, 0);
    }

    #[test]
    fn set_default_soundfont_resends_programs_and_exports_gm_wav() {
        let dir = std::env::temp_dir().join(format!(
            "surf-gm-wav-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sf2 = std::path::absolute(dir.join("SyntheticGM.sf2")).unwrap();
        std::fs::write(&sf2, soundfont::synthetic_gm_test_sf2()).unwrap();
        let bank = SoundFontBank::load(&sf2).unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));
        // Add a note and select Violin (program 40) BEFORE the default SF2 arrives.
        let note_id = s.project.alloc();
        s.project.tracks[0].regions[0]
            .notes
            .push(surf_core::project::Note {
                id: note_id,
                key: 60,
                velocity: 100,
                start: 0,
                len: 480,
                hand: None,
                voice: 0,
            });
        s.select_gm_instrument(40);

        // Activating the default GM SoundFont must swap the piano slot AND
        // re-send program 40 so the newly instantiated SoundFont plays Violin.
        s.set_default_soundfont(Some(bank));
        assert_eq!(s.default_soundfont_name(), Some("SyntheticGM"));
        let sent_violin = s
            .rack
            .sent_program
            .iter()
            .any(|(&(_, ch), &(bk, prog))| ch == 0 && bk == 0 && prog == 40);
        assert!(
            sent_violin,
            "refresh_piano_slots must resend program 40 to the new SoundFont slot"
        );
        assert_eq!(
            s.track_preset_name(s.project.track(t0).unwrap()).as_deref(),
            Some("Test Violin")
        );

        // Export WAV and verify it renders cleanly with the active GM preset.
        let wav_path = dir.join("violin.wav");
        s.export_wav_to(wav_path.clone());
        tick_until(&mut s, |s| !s.rendering);
        assert!(
            wav_path.exists() && std::fs::metadata(&wav_path).unwrap().len() > 44,
            "status: {}",
            s.status
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn step_track_program_wraps_melodic_drums_and_ignores_plugins() {
        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));

        // Melodic wrap backward from 0 -> 127, forward from 127 -> 0.
        s.step_track_program(t0, -1);
        assert_eq!(s.project.track(t0).unwrap().program, 127);
        s.step_track_program(t0, 1);
        assert_eq!(s.project.track(t0).unwrap().program, 0);

        // Drum kit stepping cycles known GM kits.
        s.select_gm_drum_kit(0);
        s.step_track_program(t0, 1);
        assert_eq!(s.project.track(t0).unwrap().program, 8);
        s.step_track_program(t0, -1);
        assert_eq!(s.project.track(t0).unwrap().program, 0);

        // VST plugin track ignores program stepping.
        s.set_instrument(t0, Some(PathBuf::from("/fake/MySynth.vst3")));
        let before = s.project.track(t0).unwrap().program;
        s.step_track_program(t0, 1);
        assert_eq!(s.project.track(t0).unwrap().program, before);
    }

    #[test]
    fn non_gm_default_soundfont_does_not_claim_gm_and_allows_upgrade() {
        let dir = std::env::temp_dir().join(format!(
            "surf-non-gm-default-{}",
            NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let piano_sf2 = std::path::absolute(dir.join("UprightPianoKW.sf2")).unwrap();
        let a320u_sf2 = std::path::absolute(dir.join("A320U.sf2")).unwrap();
        std::fs::write(&piano_sf2, soundfont::synthetic_test_sf2()).unwrap();
        std::fs::write(&a320u_sf2, soundfont::synthetic_gm_test_sf2()).unwrap();

        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.set_input_track(Some(t0));
        s.auto_discover_soundfonts = true;

        // Load a solo piano SoundFont as the default bank. It must NOT start an
        // automatic background download that would silently replace the user's
        // existing piano bank.
        s.spawn_default_soundfont_load(piano_sf2.clone());
        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());
        assert_eq!(s.default_soundfont_name(), Some("UprightPianoKW"));
        assert!(!s.has_gm_default_soundfont());
        assert_eq!(s.default_sf_download, SoundFontDownloadState::Idle);

        // Picking GM Violin or Drums on a solo piano bank must not report a
        // bogus GM preset label from the bank, and should prompt for A320U.
        s.select_gm_instrument(40);
        assert_eq!(s.track_preset_name(s.project.track(t0).unwrap()), None);
        assert!(
            s.status.contains("has no GM #041") && s.status.contains("A320U"),
            "status: {}",
            s.status
        );

        s.select_gm_drum_kit(0);
        assert_eq!(s.track_preset_name(s.project.track(t0).unwrap()), None);
        assert!(
            s.status.contains("has no drum kits") && s.status.contains("A320U"),
            "status: {}",
            s.status
        );

        // Once A320U.sf2 appears in the scan list, scan upgrade replaces the
        // solo piano default SoundFont even though a default was already loaded.
        s.soundfont_scan = vec![
            soundfont::SoundFontEntry {
                name: "UprightPianoKW".to_string(),
                path: piano_sf2.clone(),
                size_bytes: 0,
            },
            soundfont::SoundFontEntry {
                name: "A320U".to_string(),
                path: a320u_sf2.clone(),
                size_bytes: 0,
            },
        ];
        assert!(s.maybe_load_default_soundfont_from_scan());
        tick_until(&mut s, |s| s.loading_soundfonts.is_empty());
        assert_eq!(s.default_soundfont_name(), Some("A320U"));
        assert_eq!(
            s.track_preset_name(s.project.track(t0).unwrap()).as_deref(),
            Some("Test Standard Kit")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_track_inherits_melodic_preset_but_resets_drum_kit_on_melodic_channel() {
        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        let t0 = s.project.tracks[0].id;
        s.project.tracks[0].bank = 2;
        s.project.tracks[0].program = 40;
        let mut e = crate::editing::Editing::default();
        e.reconcile(&s.project);
        e.track = Some(t0);

        crate::editing::new_track(&mut s, &mut e);
        let t1 = s.project.track(e.track.unwrap()).unwrap();
        assert_eq!((t1.bank, t1.program), (2, 40));
        assert_ne!(t1.channel, DRUM_CHANNEL);

        // Selecting a drum track must not copy its kit program onto a newly
        // allocated melodic channel.
        s.project.tracks[0].channel = DRUM_CHANNEL;
        s.project.tracks[0].bank = 0;
        s.project.tracks[0].program = 32;
        e.track = Some(t0);
        crate::editing::new_track(&mut s, &mut e);
        let t2 = s.project.track(e.track.unwrap()).unwrap();
        assert_ne!(t2.channel, DRUM_CHANNEL);
        assert_eq!((t2.bank, t2.program), (0, 0));
    }

    #[test]
    fn set_visual_config_is_undoable_and_persists_in_surf_v5() {
        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        assert!(!s.is_dirty());
        s.set_visual_config(|v| {
            v.aspect = surf_core::visual::AspectPreset::Portrait9x16;
            v.theme = surf_core::visual::VisualTheme::Aurora;
            v.resolution = surf_core::visual::VideoResolution::Hd720;
            v.color_mode = surf_core::visual::VisualColorMode::ByVelocity;
        });
        assert!(s.is_dirty());
        assert_eq!(
            s.project.visual.aspect,
            surf_core::visual::AspectPreset::Portrait9x16
        );
        assert_eq!(
            s.project.visual.theme,
            surf_core::visual::VisualTheme::Aurora
        );

        let path = temp_project("visual-v5");
        assert_eq!(s.save_project_to(path.clone()), Saved::Yes);
        let loaded = Document::load(&path).unwrap();
        assert_eq!(loaded.project.visual, s.project.visual);
        std::fs::remove_file(&path).ok();

        s.undo();
        assert_eq!(s.project.visual, surf_core::visual::VisualConfig::default());
        s.redo();
        assert_eq!(
            s.project.visual.theme,
            surf_core::visual::VisualTheme::Aurora
        );
    }

    #[test]
    fn export_stage_png_to_renders_off_thread_and_writes_png() {
        let mut s = Session::with_plugin_backend(Arc::new(VstBackend::production()));
        s.set_project(Project::from_song(&Song::demo()));
        s.set_visual_config(|v| {
            v.resolution = surf_core::visual::VideoResolution::Hd720;
            v.theme = surf_core::visual::VisualTheme::Obsidian;
        });
        let out = std::env::temp_dir().join(format!(
            "surf-session-stage-{}-{}.png",
            std::process::id(),
            s.session_id
        ));
        assert!(s.can_export_stage_png());
        s.export_stage_png_to(out.clone(), 0.65);
        assert!(s.rendering);
        tick_until(&mut s, |s| !s.rendering);
        assert!(
            s.status.starts_with("Stage PNG saved"),
            "status: {}",
            s.status
        );
        let bytes = std::fs::read(&out).unwrap();
        assert!(bytes.len() > 64);
        assert_eq!(&bytes[0..8], b"\x89PNG\r\n\x1a\n");
        let _ = std::fs::remove_file(&out);
    }

    #[test]
    fn video_export_progress_reports_intermediate_frames_at_all_frame_rates() {
        for fps in [24u32, 30, 60] {
            let total_frames = fps * 2;
            let stride = (fps / 4).max(1);
            let (tx, rx) = mpsc::channel();
            for frame in 0..total_frames {
                if frame == 0 || frame + 1 == total_frames || frame % stride == 0 {
                    send_video_export_progress(
                        &tx,
                        &ExportProgress {
                            frame: frame + 1,
                            total_frames,
                            backend: ActiveBackend::Cpu,
                        },
                    );
                }
            }
            drop(tx);
            let statuses: Vec<String> = rx
                .into_iter()
                .filter_map(|ev| match ev {
                    RenderEvent::Status(s) => Some(s),
                    _ => None,
                })
                .collect();
            assert!(
                statuses.len() >= 8,
                "expected intermediate progress updates at {fps} fps, got {statuses:?}"
            );
            assert!(
                statuses
                    .iter()
                    .any(|s| s.contains(&format!("{}/{total_frames}", stride + 1))),
                "missing first interior tick at {fps} fps: {statuses:?}"
            );
            assert!(
                statuses
                    .last()
                    .is_some_and(|s| s.contains(&format!("{total_frames}/{total_frames} (100%)"))),
                "missing 100% completion tick at {fps} fps: {statuses:?}"
            );
        }
    }
}
