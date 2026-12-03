//! Off-UI-thread live `surf-visual` concert stage renderer for the Perform view.
//!
//! Renders HDR glowing notes, particles, sustain wash, 3D piano keyboard, and
//! separable bloom via `StageRenderer` (`wgpu` with CPU fallback) on a dedicated
//! worker thread, swizzling directly into BGRA `gpui::RenderImage` frames and
//! explicitly releasing replaced GPUI sprite-atlas images via `window.drop_image`.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use gpui::{Bounds, Pixels, RenderImage, Window, point, px, size as gsize};
use image::{Frame, RgbaImage};
use smallvec::SmallVec;
use surf_core::project::Project;
use surf_core::visual::{AspectPreset, VisualConfig};
use surf_visual::{
    ActiveBackend, LiveOverlay, LiveParticleSystem, ParticleSystem, RendererBackend, SceneFrame,
    StageRenderer, VisualTimeline, keyboard_layout, stage_metrics,
};

/// Maximum preview long-edge resolution in physical pixels for GPU rendering.
const MAX_PREVIEW_LONG_EDGE_GPU: u32 = 1280;
/// Maximum preview long-edge resolution in physical pixels for CPU fallback so
/// headless or software-only machines remain interactive.
const MAX_PREVIEW_LONG_EDGE_CPU: u32 = 640;
/// Minimum preview dimension in physical pixels.
const MIN_PREVIEW_DIM: u32 = 64;

/// Compute the largest centered rectangle inside `container` that preserves the
/// exact aspect ratio of `aspect` (`16:9` or `9:16`).
pub fn fit_aspect_rect(container: Bounds<Pixels>, aspect: AspectPreset) -> Bounds<Pixels> {
    let cw = f32::from(container.size.width).max(1.0);
    let ch = f32::from(container.size.height).max(1.0);
    let target = match aspect {
        AspectPreset::Landscape16x9 => 16.0 / 9.0,
        AspectPreset::Portrait9x16 => 9.0 / 16.0,
    };
    let (w, h) = if cw / ch > target {
        (ch * target, ch)
    } else {
        (cw, cw / target)
    };
    let ox = f32::from(container.origin.x) + (cw - w) * 0.5;
    let oy = f32::from(container.origin.y) + (ch - h) * 0.5;
    Bounds::new(point(px(ox), px(oy)), gsize(px(w), px(h)))
}

/// Convert logical stage dimensions and display scale factor into even physical
/// pixel dimensions clamped to `max_long_edge` while preserving `aspect`.
pub fn preview_render_size(
    stage_w: f32,
    stage_h: f32,
    scale_factor: f32,
    aspect: AspectPreset,
    max_long_edge: u32,
) -> (u32, u32) {
    let scale = scale_factor.clamp(1.0, 2.0);
    let max_edge = max_long_edge.max(MIN_PREVIEW_DIM) as f32;
    let ratio = match aspect {
        AspectPreset::Landscape16x9 => 16.0 / 9.0,
        AspectPreset::Portrait9x16 => 9.0 / 16.0,
    };
    let raw_w = (stage_w.max(1.0) * scale).max(MIN_PREVIEW_DIM as f32);
    let raw_h = (stage_h.max(1.0) * scale).max(MIN_PREVIEW_DIM as f32);
    let (w_f, h_f) = match aspect {
        AspectPreset::Landscape16x9 => {
            let w = raw_w.min(max_edge);
            let h = (w / ratio).max(MIN_PREVIEW_DIM as f32);
            (w, h)
        }
        AspectPreset::Portrait9x16 => {
            let h = raw_h.min(max_edge);
            let w = (h * ratio).max(MIN_PREVIEW_DIM as f32);
            (w, h)
        }
    };
    let snap_even = |v: f32| -> u32 {
        let rounded = (v.round() as u32).max(MIN_PREVIEW_DIM);
        (rounded & !1).max(MIN_PREVIEW_DIM)
    };
    (snap_even(w_f), snap_even(h_f))
}

/// A rendered stage frame ready to be painted by GPUI.
#[derive(Clone)]
pub struct PresentedFrame {
    pub image: Arc<RenderImage>,
    pub width: u32,
    pub height: u32,
    pub aspect: AspectPreset,
    pub backend: ActiveBackend,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FrameKey {
    project_rev: u64,
    width: u32,
    height: u32,
    time_ms: i64,
    config_bits: ConfigKey,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ConfigKey {
    theme: u8,
    aspect: u8,
    fps: u32,
    color_mode: u8,
    hand_split_key: u8,
    look_ahead: u32,
    glow: u32,
    particles: u32,
    bloom: u32,
    sustain_glow: bool,
    beat_grid: bool,
}

impl ConfigKey {
    fn from_config(c: &VisualConfig) -> Self {
        Self {
            theme: c.theme as u8,
            aspect: c.aspect as u8,
            fps: c.fps,
            color_mode: c.color_mode as u8,
            hand_split_key: c.hand_split_key,
            look_ahead: c.look_ahead_secs.to_bits(),
            glow: c.glow_intensity.to_bits(),
            particles: c.particle_density.to_bits(),
            bloom: c.bloom_strength.to_bits(),
            sustain_glow: c.show_sustain_glow,
            beat_grid: c.show_beat_grid,
        }
    }
}

struct StageRequest {
    time_secs: f64,
    config: VisualConfig,
    live: LiveOverlay,
    width: u32,
    height: u32,
    requested_at: Instant,
}

struct CompletedFrame {
    frame: PresentedFrame,
    live_particles_active: bool,
}

struct Mailbox {
    /// Latest project snapshot queued for the worker, stored separately from
    /// `pending` so frame coalescing can never drop a project update.
    pending_project: Option<(u64, Project)>,
    pending: Option<StageRequest>,
    completed: Option<CompletedFrame>,
    shutdown: bool,
}

struct WorkerHandle {
    shared: Arc<(Mutex<Mailbox>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        {
            let mut mb = self.shared.0.lock().unwrap_or_else(|e| e.into_inner());
            mb.shutdown = true;
            mb.pending = None;
            self.shared.1.notify_one();
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Manages the asynchronous live `surf-visual` stage preview and GPUI atlas
/// lifetime for the Perform view.
pub struct StagePreview {
    worker: Option<WorkerHandle>,
    current: Option<PresentedFrame>,
    retired: Vec<Arc<RenderImage>>,
    last_project_rev_sent: u64,
    last_submitted: Option<FrameKey>,
    last_submit_at: Option<Instant>,
    last_live_active: bool,
    live_particles_active: bool,
    backend_hint: Option<ActiveBackend>,
}

impl Default for StagePreview {
    fn default() -> Self {
        Self::new()
    }
}

impl StagePreview {
    pub fn new() -> Self {
        Self {
            worker: None,
            current: None,
            retired: Vec::new(),
            last_project_rev_sent: 0,
            last_submitted: None,
            last_submit_at: None,
            last_live_active: false,
            live_particles_active: false,
            backend_hint: None,
        }
    }

    /// Most recently presented frame, if the worker has produced at least one.
    pub fn current(&self) -> Option<&PresentedFrame> {
        self.current.as_ref()
    }

    /// Active backend badge once the renderer has initialized.
    pub fn backend(&self) -> Option<&ActiveBackend> {
        self.backend_hint.as_ref()
    }

    /// Maximum long-edge resolution recommended for the active backend.
    pub fn max_long_edge(&self) -> u32 {
        match self.backend_hint {
            Some(ActiveBackend::Cpu) => MAX_PREVIEW_LONG_EDGE_CPU,
            _ => MAX_PREVIEW_LONG_EDGE_GPU,
        }
    }

    /// Pick up any newly completed frame from the worker thread and free any
    /// replaced GPUI sprite-atlas images on `window`.
    pub fn poll(&mut self, window: &mut Window) {
        if let Some(worker) = &self.worker {
            let next = {
                let mut mb = worker.shared.0.lock().unwrap_or_else(|e| e.into_inner());
                mb.completed.take()
            };
            if let Some(done) = next {
                self.live_particles_active = done.live_particles_active;
                self.backend_hint = Some(done.frame.backend.clone());
                if let Some(old) = self.current.replace(done.frame) {
                    self.retired.push(old.image);
                }
            }
        }
        self.flush_retired(window);
    }

    /// Release the currently held GPUI sprite-atlas image (for example when
    /// switching away from `Perform` or toggling to `Flat` mode). Keeps the
    /// worker thread and GPU device warm so returning to `Stage` is instant.
    pub fn clear_presentation(&mut self, window: &mut Window) {
        if let Some(old) = self.current.take() {
            self.retired.push(old.image);
        }
        self.last_submitted = None;
        self.last_live_active = false;
        self.flush_retired(window);
    }

    fn flush_retired(&mut self, window: &mut Window) {
        for img in self.retired.drain(..) {
            let _ = window.drop_image(img);
        }
    }

    /// Enqueue a stage render if playback, live input, particles, project
    /// state, config, playhead, or viewport size changed since the last frame.
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &mut self,
        project: &Project,
        project_rev: u64,
        time_secs: f64,
        playing: bool,
        config: &VisualConfig,
        live: LiveOverlay,
        width: u32,
        height: u32,
    ) {
        let live_active = !live.notes.is_empty()
            || !live.sustained_keys.is_empty()
            || live.sustain_pedal
            || self.live_particles_active;
        let key = FrameKey {
            project_rev,
            width,
            height,
            time_ms: (time_secs * 1000.0).round() as i64,
            config_bits: ConfigKey::from_config(config),
        };
        let static_changed = match self.last_submitted.as_ref() {
            None => true,
            Some(prev) => {
                prev.project_rev != key.project_rev
                    || prev.width != key.width
                    || prev.height != key.height
                    || prev.config_bits != key.config_bits
                    || (!playing && prev.time_ms != key.time_ms)
            }
        };
        let live_edge = live_active != self.last_live_active;
        let animating = playing || live_active;

        if !static_changed && !live_edge {
            if !animating {
                return;
            }
            if let Some(last) = self.last_submit_at {
                let fps = config.fps.clamp(24, 120) as f64;
                let min_interval =
                    Duration::from_secs_f64(1.0 / fps).saturating_sub(Duration::from_millis(1));
                if last.elapsed() < min_interval {
                    return;
                }
            }
        }
        let now = Instant::now();
        self.last_submitted = Some(key);
        self.last_submit_at = Some(now);
        self.last_live_active = live_active;

        let needs_project = self.last_project_rev_sent != project_rev;
        let project_update = needs_project.then(|| (project_rev, project.clone()));
        if needs_project {
            self.last_project_rev_sent = project_rev;
        }
        let worker = self.ensure_worker();
        let mut mb = worker.shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(update) = project_update {
            mb.pending_project = Some(update);
        }
        mb.pending = Some(StageRequest {
            time_secs,
            config: config.clone(),
            live,
            width,
            height,
            requested_at: now,
        });
        worker.shared.1.notify_one();
    }

    fn ensure_worker(&mut self) -> &WorkerHandle {
        self.worker.get_or_insert_with(|| {
            let shared = Arc::new((
                Mutex::new(Mailbox {
                    pending_project: None,
                    pending: None,
                    completed: None,
                    shutdown: false,
                }),
                Condvar::new(),
            ));
            let worker_shared = Arc::clone(&shared);
            let join = thread::Builder::new()
                .name("surf-stage-preview".to_string())
                .spawn(move || worker_loop(worker_shared))
                .expect("spawning surf-stage-preview worker thread");
            WorkerHandle {
                shared,
                join: Some(join),
            }
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TimelineKey {
    project_rev: u64,
    hand_split_key: u8,
    look_ahead_bits: u32,
    show_beat_grid: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ParticleCacheKey {
    project_rev: u64,
    theme: u8,
    color_mode: u8,
    particle_density_bits: u32,
    show_sustain_glow: bool,
    hand_split_key: u8,
    fps: u32,
    width: u32,
    height: u32,
    aspect: u8,
}

fn quantize_particle_time(time_secs: f64, fps: u32) -> f64 {
    let fps_f = fps.clamp(24, 120) as f64;
    (time_secs.max(0.0) * fps_f).round() / fps_f
}

fn worker_loop(shared: Arc<(Mutex<Mailbox>, Condvar)>) {
    let mut renderer: Option<StageRenderer> = None;
    let mut cached_project: Option<(u64, Project)> = None;
    let mut cached_timeline: Option<(TimelineKey, VisualTimeline)> = None;
    let mut song_particles = ParticleSystem::new();
    let mut last_song_particle_key: Option<ParticleCacheKey> = None;
    let mut live_particles = LiveParticleSystem::new();
    let mut last_live_geom: Option<(u32, u32, u8)> = None;
    let mut last_tick: Option<Instant> = None;

    loop {
        let (proj_update, req) = {
            let mut mb = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            while !mb.shutdown && mb.pending.is_none() {
                mb = shared.1.wait(mb).unwrap_or_else(|e| e.into_inner());
            }
            if mb.shutdown {
                break;
            }
            (mb.pending_project.take(), mb.pending.take())
        };

        if let Some(p) = proj_update {
            cached_project = Some(p);
            cached_timeline = None;
        }

        let Some(req) = req else {
            continue;
        };
        let Some((cached_rev, project)) = cached_project.as_ref() else {
            continue;
        };

        let mut cfg = req.config;
        cfg.repair();

        // Cap dimensions if the active backend is CPU fallback so software
        // rendering remains fluid.
        let (target_w, target_h) = match renderer.as_ref().map(|r| r.backend()) {
            Some(ActiveBackend::Cpu) => preview_render_size(
                req.width as f32,
                req.height as f32,
                1.0,
                cfg.aspect,
                MAX_PREVIEW_LONG_EDGE_CPU,
            ),
            _ => (
                req.width.max(MIN_PREVIEW_DIM),
                req.height.max(MIN_PREVIEW_DIM),
            ),
        };

        if let Some(r) = renderer.as_mut() {
            if r.dimensions() != (target_w, target_h) {
                r.resize(target_w, target_h);
            }
        } else {
            match StageRenderer::new(target_w, target_h, RendererBackend::Auto) {
                Ok(mut r) => {
                    if matches!(r.backend(), ActiveBackend::Cpu) {
                        let (cw, ch) = preview_render_size(
                            target_w as f32,
                            target_h as f32,
                            1.0,
                            cfg.aspect,
                            MAX_PREVIEW_LONG_EDGE_CPU,
                        );
                        if r.dimensions() != (cw, ch) {
                            r.resize(cw, ch);
                        }
                    }
                    renderer = Some(r);
                }
                Err(_) => continue,
            }
        }

        let Some(r) = renderer.as_mut() else {
            continue;
        };
        let (w, h) = r.dimensions();

        let tl_key = TimelineKey {
            project_rev: *cached_rev,
            hand_split_key: cfg.hand_split_key,
            look_ahead_bits: cfg.look_ahead_secs.to_bits(),
            show_beat_grid: cfg.show_beat_grid,
        };
        let timeline = match cached_timeline.as_ref() {
            Some((k, _)) if *k == tl_key => &cached_timeline.as_ref().unwrap().1,
            _ => {
                let tl = VisualTimeline::from_project(project, &cfg);
                cached_timeline = Some((tl_key, tl));
                &cached_timeline.as_ref().unwrap().1
            }
        };

        let (hit_y, _) = stage_metrics(w, h, cfg.aspect);
        let keys = keyboard_layout(w as f32);

        let song_particle_key = ParticleCacheKey {
            project_rev: *cached_rev,
            theme: cfg.theme as u8,
            color_mode: cfg.color_mode as u8,
            particle_density_bits: cfg.particle_density.to_bits(),
            show_sustain_glow: cfg.show_sustain_glow,
            hand_split_key: cfg.hand_split_key,
            fps: cfg.fps,
            width: w,
            height: h,
            aspect: cfg.aspect as u8,
        };
        if last_song_particle_key != Some(song_particle_key) {
            song_particles.reset();
            last_song_particle_key = Some(song_particle_key);
        }
        let particle_time = quantize_particle_time(req.time_secs, cfg.fps);
        song_particles.advance_to(particle_time, timeline, &cfg, w as f32, hit_y, &keys);

        let live_geom = (w, h, cfg.aspect as u8);
        if last_live_geom != Some(live_geom) {
            live_particles.clear();
            last_live_geom = Some(live_geom);
        }
        let dt = last_tick
            .map(|prev| {
                req.requested_at
                    .saturating_duration_since(prev)
                    .as_secs_f32()
            })
            .unwrap_or(1.0 / 60.0)
            .clamp(0.0, 0.05);
        last_tick = Some(req.requested_at);
        live_particles.step(dt, &req.live, &cfg, w as f32, hit_y, &keys);

        let mut combined_particles = song_particles.instances();
        combined_particles.extend(live_particles.instances());

        let scene = SceneFrame::build_with_live(
            w,
            h,
            req.time_secs,
            timeline,
            &cfg,
            combined_particles,
            Some(&req.live),
        );

        let Ok(bgra) = r.render_frame_bgra(&scene) else {
            continue;
        };
        let Some(img_buf) = RgbaImage::from_raw(w, h, bgra) else {
            continue;
        };
        let render_image = Arc::new(RenderImage::new(SmallVec::from_elem(
            Frame::new(img_buf),
            1,
        )));

        let completed = CompletedFrame {
            frame: PresentedFrame {
                image: render_image,
                width: w,
                height: h,
                aspect: cfg.aspect,
                backend: r.backend().clone(),
            },
            live_particles_active: !live_particles.is_empty(),
        };
        let mut mb = shared.0.lock().unwrap_or_else(|e| e.into_inner());
        if !mb.shutdown {
            mb.completed = Some(completed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use surf_core::song::Song;

    #[test]
    fn fit_aspect_rect_preserves_landscape_and_portrait_ratios() {
        let container = Bounds::new(point(px(10.0), px(20.0)), gsize(px(1000.0), px(600.0)));

        let r16 = fit_aspect_rect(container, AspectPreset::Landscape16x9);
        let w16 = f32::from(r16.size.width);
        let h16 = f32::from(r16.size.height);
        assert!((w16 / h16 - 16.0 / 9.0).abs() < 1e-3);
        assert!(w16 <= 1000.01 && h16 <= 600.01);
        assert!((f32::from(r16.origin.x) - 10.0).abs() < 1e-2);

        let r9 = fit_aspect_rect(container, AspectPreset::Portrait9x16);
        let w9 = f32::from(r9.size.width);
        let h9 = f32::from(r9.size.height);
        assert!((w9 / h9 - 9.0 / 16.0).abs() < 1e-3);
        assert!(w9 <= 1000.01 && h9 <= 600.01);
        assert!((f32::from(r9.origin.y) - 20.0).abs() < 1e-2);
    }

    #[test]
    fn preview_render_size_caps_long_edge_and_stays_even() {
        let (w, h) = preview_render_size(1920.0, 1080.0, 2.0, AspectPreset::Landscape16x9, 1280);
        assert_eq!(w, 1280);
        assert_eq!(h, 720);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);

        let (pw, ph) = preview_render_size(400.0, 711.0, 2.0, AspectPreset::Portrait9x16, 1280);
        assert_eq!(ph, 1280);
        assert_eq!(pw, 720);
        assert_eq!(pw % 2, 0);
        assert_eq!(ph % 2, 0);

        // Switching aspect with stale opposite-orientation bounds must still cap the long edge.
        let (sw, sh) = preview_render_size(960.0, 540.0, 2.0, AspectPreset::Portrait9x16, 1280);
        assert!(sw <= 1280 && sh <= 1280);
        assert_eq!(sh, 1080);
        assert_eq!(sw, 608);
    }

    #[test]
    fn worker_renders_live_stage_frame_and_shuts_down_cleanly() {
        let mut preview = StagePreview::new();
        let project = Project::from_song(&Song::demo());
        let cfg = VisualConfig::default();

        preview.submit(
            &project,
            1,
            0.65,
            false,
            &cfg,
            LiveOverlay::default(),
            320,
            180,
        );

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut received = None;
        while Instant::now() < deadline {
            if let Some(worker) = &preview.worker {
                let mut mb = worker.shared.0.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(done) = mb.completed.take() {
                    received = Some(done);
                    break;
                }
            }
            thread::sleep(Duration::from_millis(20));
        }

        let done = received.expect("stage preview worker should produce a frame");
        assert!(done.frame.width >= MIN_PREVIEW_DIM && done.frame.height >= MIN_PREVIEW_DIM);
        assert_eq!(done.frame.image.frame_count(), 1);

        // Releasing a live key with particles off must still enqueue one clean
        // idle frame so the pressed key does not stay visually stuck.
        let mut cfg_no_particles = cfg;
        cfg_no_particles.particle_density = 0.0;
        let pressed = LiveOverlay {
            notes: vec![surf_visual::LiveStageNote {
                id: 1,
                key: 60,
                velocity: 100,
                hand: surf_core::song::Hand::Right,
                age_secs: 0.1,
                released_age_secs: None,
                track_color: 0,
            }],
            sustained_keys: Vec::new(),
            sustain_pedal: false,
            track_color: 0,
        };
        preview.submit(
            &project,
            1,
            0.65,
            false,
            &cfg_no_particles,
            pressed,
            320,
            180,
        );
        assert!(preview.last_live_active);
        let shared = Arc::clone(&preview.worker.as_ref().unwrap().shared);
        let wait_frame = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let mut mb = shared.0.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(frame) = mb.completed.take() {
                    return Some(frame);
                }
                drop(mb);
                thread::sleep(Duration::from_millis(15));
            }
            None
        };
        assert!(wait_frame().is_some(), "pressed live frame should render");

        // Now release all keys: one more frame must be enqueued and rendered.
        preview.submit(
            &project,
            1,
            0.65,
            false,
            &cfg_no_particles,
            LiveOverlay::default(),
            320,
            180,
        );
        assert!(!preview.last_live_active);
        assert!(
            wait_frame().is_some(),
            "releasing live keys must submit a final clean idle frame"
        );

        // A second identical idle submit must be throttled (no pending request).
        preview.submit(
            &project,
            1,
            0.65,
            false,
            &cfg_no_particles,
            LiveOverlay::default(),
            320,
            180,
        );
        {
            let mb = shared.0.lock().unwrap_or_else(|e| e.into_inner());
            assert!(
                mb.pending.is_none(),
                "steady idle frame should be throttled"
            );
        }

        // Drop must join cleanly without blocking.
        drop(preview);
    }

    #[test]
    fn submit_throttles_animation_by_fps_and_quantizes_particle_time() {
        assert!((quantize_particle_time(1.0 / 60.0 + 0.002, 60) - 1.0 / 60.0).abs() < 1e-9);
        assert_eq!(quantize_particle_time(-0.5, 60), 0.0);

        let mut preview = StagePreview::new();
        let project = Project::from_song(&Song::demo());
        let cfg = VisualConfig {
            fps: 24,
            ..VisualConfig::default()
        };

        preview.submit(
            &project,
            1,
            0.5,
            true,
            &cfg,
            LiveOverlay::default(),
            320,
            180,
        );
        let first_at = preview.last_submit_at.expect("first submit recorded");

        // Immediate second animated tick well within 1/24s (~41.7ms) is throttled.
        preview.submit(
            &project,
            1,
            0.505,
            true,
            &cfg,
            LiveOverlay::default(),
            320,
            180,
        );
        assert_eq!(preview.last_submit_at, Some(first_at));

        // A static change (project_rev bump) bypasses the FPS throttle immediately.
        preview.submit(
            &project,
            2,
            0.505,
            true,
            &cfg,
            LiveOverlay::default(),
            320,
            180,
        );
        assert_eq!(preview.last_project_rev_sent, 2);
    }
}
