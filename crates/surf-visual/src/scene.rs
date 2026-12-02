//! Deterministic scene extraction from a [`Project`] into GPU/CPU-shared
//! render instances (`SceneFrame`).

use bytemuck::{Pod, Zeroable};
use surf_core::project::Project;
use surf_core::song::{CC_SUSTAIN, Hand};
use surf_core::visual::{AspectPreset, VisualConfig};

use crate::palette::{self, StagePalette, lerp3, note_color};
use crate::particles::ParticleInstance;

/// First and last MIDI keys of a standard 88-key concert piano (A0..=C8).
pub const FIRST_KEY: u8 = 21;
pub const LAST_KEY: u8 = 108;
pub const KEY_COUNT: usize = 88;
pub const WHITE_KEY_COUNT: usize = 52;

#[inline]
pub const fn is_black(key: u8) -> bool {
    matches!(key % 12, 1 | 3 | 6 | 8 | 10)
}

/// Horizontal pixel geometry of one piano key across the keyboard strip.
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyGeom {
    pub x: f32,
    pub w: f32,
    pub black: bool,
}

impl KeyGeom {
    #[inline]
    pub fn center_x(self) -> f32 {
        self.x + self.w * 0.5
    }
}

/// Compute standard 88-key concert piano layout spanning `[0, width]` with
/// realistic slight black-key offsets.
pub fn keyboard_layout(width: f32) -> [KeyGeom; KEY_COUNT] {
    let mut keys = [KeyGeom::default(); KEY_COUNT];
    let ww = width / WHITE_KEY_COUNT as f32;
    let bw = ww * 0.60;
    let mut x = 0.0f32;
    for key in FIRST_KEY..=LAST_KEY {
        let idx = (key - FIRST_KEY) as usize;
        if is_black(key) {
            // Subtle authentic piano asymmetry for C#/D# and F#/G#/A#.
            let bias = match key % 12 {
                1 => -0.07 * bw,
                3 => 0.07 * bw,
                6 => -0.08 * bw,
                8 => 0.0,
                10 => 0.08 * bw,
                _ => 0.0,
            };
            keys[idx] = KeyGeom {
                x: x - bw * 0.5 + bias,
                w: bw,
                black: true,
            };
        } else {
            keys[idx] = KeyGeom {
                x,
                w: ww,
                black: false,
            };
            x += ww;
        }
    }
    keys
}

/// Aspect-aware keyboard height and hit-line Y coordinate.
pub fn stage_metrics(width: u32, height: u32, aspect: AspectPreset) -> (f32, f32) {
    let h = height.max(16) as f32;
    let ratio = match aspect {
        AspectPreset::Landscape16x9 => 0.175,
        AspectPreset::Portrait9x16 => 0.125,
    };
    let max_kb = (h * 0.24).max(8.0);
    let min_kb = 48.0f32.min(max_kb);
    let kb_h = (h * ratio).clamp(min_kb, max_kb);
    let _ = width;
    let hit_y = (h - kb_h).max(1.0);
    (hit_y, kb_h)
}

/// One audible falling note pre-resolved into seconds and visual attributes.
#[derive(Clone, Copy, Debug)]
pub struct VisualNote {
    pub id: u32,
    pub start: f64,
    pub end: f64,
    pub key: u8,
    pub velocity: u8,
    pub hand: Hand,
    pub track_color: usize,
    pub channel: u8,
    /// Routing group identifying `(instrument_slot, channel)` so independent
    /// instruments (e.g. separate built-in pianos or SoundFonts on channel 0)
    /// do not cross-sustain each other while tracks sharing one plugin host do.
    pub sustain_group: u32,
}

/// Time interval during which CC 64 sustain pedal is depressed (`value >= 64`).
#[derive(Clone, Copy, Debug)]
pub struct SustainInterval {
    pub channel: u8,
    pub sustain_group: u32,
    pub start: f64,
    pub end: f64,
}

/// Routing identity matching `surf-ui::rack`: built-in pianos and SoundFonts
/// each own a dedicated engine slot per track, while tracks referencing the
/// same external plugin path share one multi-channel plugin host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum InstrumentRoute {
    Track(u64),
    Plugin(std::path::PathBuf),
}

fn track_instrument_route(track: &surf_core::project::Track) -> InstrumentRoute {
    match &track.instrument {
        Some(path)
            if !path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("sf2")) =>
        {
            InstrumentRoute::Plugin(path.clone())
        }
        _ => InstrumentRoute::Track(track.id.0),
    }
}

/// Precomputed beat/bar grid line in seconds (variable-tempo aware).
#[derive(Clone, Copy, Debug)]
pub struct BeatMarker {
    pub time: f64,
    pub is_bar: bool,
}

/// Flattened, sorted, audio-synced visual timeline derived from a [`Project`].
#[derive(Clone, Debug)]
pub struct VisualTimeline {
    pub notes: Vec<VisualNote>,
    pub sustains: Vec<SustainInterval>,
    pub beats: Vec<BeatMarker>,
    pub duration: f64,
}

impl VisualTimeline {
    /// Extract all audible notes, CC 64 sustain intervals, and variable-tempo
    /// beat/bar markers from `project`.
    pub fn from_project(project: &Project, config: &VisualConfig) -> Self {
        let mut group_ids: std::collections::HashMap<(InstrumentRoute, u8), u32> =
            std::collections::HashMap::new();
        let mut next_group = 0u32;
        let mut track_meta: std::collections::HashMap<_, (usize, u8, Option<Hand>, u32)> =
            std::collections::HashMap::new();
        let mut track_id_to_group: std::collections::HashMap<u64, (u32, u8)> =
            std::collections::HashMap::new();
        for t in &project.tracks {
            if project.audible(t) {
                let channel = t.channel.min(15);
                let route = track_instrument_route(t);
                let sustain_group = *group_ids.entry((route, channel)).or_insert_with(|| {
                    let id = next_group;
                    next_group += 1;
                    id
                });
                track_meta.insert(t.id, (t.color, channel, t.hand, sustain_group));
                track_id_to_group.insert(t.id.0, (sustain_group, channel));
            }
        }

        let mut notes: Vec<VisualNote> = project
            .timed_notes()
            .into_iter()
            .filter_map(|(track_id, n)| {
                let &(track_color, channel, track_hand, sustain_group) =
                    track_meta.get(&track_id)?;
                if n.key < FIRST_KEY || n.key > LAST_KEY {
                    return None;
                }
                let hand = n
                    .hand
                    .or(track_hand)
                    .unwrap_or_else(|| Hand::for_key_at(n.key, config.hand_split_key));
                Some(VisualNote {
                    id: 0,
                    start: n.start,
                    end: n.end.max(n.start + 0.015),
                    key: n.key,
                    velocity: n.velocity.clamp(1, 127),
                    hand,
                    track_color,
                    channel,
                    sustain_group,
                })
            })
            .collect();
        notes.sort_by(|a, b| {
            a.start
                .total_cmp(&b.start)
                .then(a.key.cmp(&b.key))
                .then(a.sustain_group.cmp(&b.sustain_group))
                .then(a.channel.cmp(&b.channel))
        });
        for (idx, n) in notes.iter_mut().enumerate() {
            n.id = idx as u32;
        }

        let timeline = project.timeline();
        let duration = notes
            .iter()
            .map(|n| n.end)
            .fold(timeline.duration, f64::max)
            .max(0.0);

        // Build per-(instrument_route, channel) CC 64 sustain intervals so
        // independent instruments on the same MIDI channel stay isolated while
        // tracks sharing one multi-channel plugin share sustain on that channel.
        let mut by_group: std::collections::BTreeMap<u32, (u8, Vec<(f64, u8)>)> =
            std::collections::BTreeMap::new();
        for c in &timeline.controls {
            if c.controller == CC_SUSTAIN
                && let Some(&(group, ch)) = track_id_to_group.get(&c.track_id)
            {
                by_group
                    .entry(group)
                    .or_insert_with(|| (ch, Vec::new()))
                    .1
                    .push((c.time, c.value));
            }
        }
        let mut sustains = Vec::new();
        let sustain_horizon = duration + 4.0;
        for (group, (ch, mut events)) in by_group {
            events.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut down_at: Option<f64> = None;
            for (t, val) in events {
                if val >= 64 {
                    if down_at.is_none() {
                        down_at = Some(t);
                    }
                } else if let Some(start) = down_at.take()
                    && t > start
                {
                    sustains.push(SustainInterval {
                        channel: ch,
                        sustain_group: group,
                        start,
                        end: t,
                    });
                }
            }
            if let Some(start) = down_at {
                sustains.push(SustainInterval {
                    channel: ch,
                    sustain_group: group,
                    start,
                    end: sustain_horizon.max(start + 0.1),
                });
            }
        }

        // Precompute variable-tempo beat/bar markers across the full song + tail + look-ahead.
        // `ticks_per_beat()` is quarter-note PPQ; scale beats by the time-signature
        // denominator and anchor every `num`-th marker to `ticks_per_bar()`.
        let per_bar = project.time_signature.0.max(1) as u64;
        let ticks_per_bar = project.ticks_per_bar().max(1);
        let beat_ticks_f = (ticks_per_bar as f64 / per_bar as f64).max(1.0);
        let max_sec = duration + config.look_ahead_secs as f64 + 4.0;
        let last_beat = (project.sec_to_tick_f64(max_sec) / beat_ticks_f)
            .ceil()
            .max(0.0) as u64;
        let beats = (0..=last_beat.min(100_000))
            .map(|b| {
                let tick = (b / per_bar) * ticks_per_bar + (b % per_bar) * ticks_per_bar / per_bar;
                BeatMarker {
                    time: project.tick_to_sec(tick),
                    is_bar: b.is_multiple_of(per_bar),
                }
            })
            .collect();

        Self {
            notes,
            sustains,
            beats,
            duration,
        }
    }

    /// True if CC 64 sustain pedal is held down on `sustain_group` at `time`.
    pub fn is_sustained(&self, sustain_group: u32, time: f64) -> bool {
        self.sustains
            .iter()
            .any(|s| s.sustain_group == sustain_group && time >= s.start && time < s.end)
    }

    /// True if any instrument currently has the sustain pedal pressed at `time`.
    pub fn any_sustain_active(&self, time: f64) -> bool {
        self.sustains
            .iter()
            .any(|s| time >= s.start && time < s.end)
    }

    /// Return the end time of the active sustain interval covering `note.end`,
    /// if the pedal was already down on the note's instrument + channel strictly
    /// before it released (matching audio's NoteOff-before-Control dispatch).
    pub fn sustain_release_for(&self, note: &VisualNote) -> Option<f64> {
        self.sustains
            .iter()
            .find(|s| {
                s.sustain_group == note.sustain_group && note.end > s.start && note.end < s.end
            })
            .map(|s| s.end)
    }
}

/// GPU/CPU shared instance for one horizontal falling bar or beat line.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct BeatLineInstance {
    pub y: f32,
    pub thickness: f32,
    pub is_bar: f32,
    pub _pad: f32,
}

/// GPU/CPU shared instance for one falling note pill.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct NoteInstance {
    /// `[x, y, w, h]` in pixels (`y` is top, `y + h` is bottom).
    pub rect: [f32; 4],
    /// `[r, g, b, alpha]` accent color.
    pub color: [f32; 4],
    /// `[velocity_norm, active_hit (0..1), is_black (0|1), corner_radius_px]`.
    pub params: [f32; 4],
}

/// GPU/CPU shared additive glow sprite (key impact halo, sustain aura, light beam).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct GlowInstance {
    /// `[cx, cy, rx, ry]` in pixels.
    pub center_size: [f32; 4],
    /// `[r, g, b, intensity]` linear HDR color & energy.
    pub color: [f32; 4],
    /// `[falloff_exp, core_boost, kind (0=radial, 1=vertical_pillar), 0.0]`.
    pub params: [f32; 4],
}

/// GPU/CPU shared visual state for one piano key (index `0..88`).
#[derive(Clone, Copy, Debug, Default)]
pub struct KeyVisualState {
    pub geom: KeyGeom,
    /// `0.0..=1.0` physical press intensity (velocity-scaled).
    pub pressed: f32,
    /// `0.0..=1.0` CC 64 sustain-held illumination after finger release.
    pub sustained: f32,
    /// Accent color when pressed or sustained.
    pub color: [f32; 3],
}

/// GPU/CPU shared instance for one piano key quad drawn over the bloomed stage.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct KeyInstance {
    /// `[x, y, w, h]` in pixels.
    pub rect: [f32; 4],
    /// `[r, g, b, alpha]` accent color when active.
    pub color: [f32; 4],
    /// `[pressed (0..1), sustained (0..1), is_black (0|1), radius_px]`.
    pub params: [f32; 4],
}

/// Complete, self-contained visual state for one frame at timestamp `time`.
///
/// Consumed identically by both the `wgpu` GPU renderer and the CPU fallback.
#[derive(Clone, Debug)]
pub struct SceneFrame {
    pub width: u32,
    pub height: u32,
    pub time: f64,
    pub hit_y: f32,
    pub keyboard_h: f32,
    pub palette: StagePalette,
    pub glow_intensity: f32,
    pub bloom_strength: f32,
    pub sustain_energy: f32,
    pub hit_line_energy: f32,
    pub beat_lines: Vec<BeatLineInstance>,
    pub notes: Vec<NoteInstance>,
    pub glows: Vec<GlowInstance>,
    pub particles: Vec<ParticleInstance>,
    pub keys: [KeyVisualState; KEY_COUNT],
}

impl SceneFrame {
    /// Build a complete [`SceneFrame`] at `time` from `timeline`, `config`, and
    /// the current particle snapshot.
    pub fn build(
        width: u32,
        height: u32,
        time: f64,
        timeline: &VisualTimeline,
        config: &VisualConfig,
        particles: Vec<ParticleInstance>,
    ) -> Self {
        let pal = palette::palette(config.theme);
        let (hit_y, keyboard_h) = stage_metrics(width, height, config.aspect);
        let key_geoms = keyboard_layout(width as f32);
        let look_ahead = config.look_ahead_secs.max(0.5) as f64;
        let px_per_sec = hit_y / look_ahead as f32;

        // Beat & bar lines scrolling toward `hit_y`.
        let mut beat_lines = Vec::new();
        if config.show_beat_grid {
            for b in &timeline.beats {
                if b.time < time || b.time > time + look_ahead {
                    continue;
                }
                let y = hit_y - ((b.time - time) as f32) * px_per_sec;
                if y >= -2.0 && y <= hit_y {
                    beat_lines.push(BeatLineInstance {
                        y,
                        thickness: if b.is_bar { 1.6 } else { 1.0 },
                        is_bar: if b.is_bar { 1.0 } else { 0.0 },
                        _pad: 0.0,
                    });
                }
            }
        }

        let mut keys: [KeyVisualState; KEY_COUNT] = std::array::from_fn(|i| KeyVisualState {
            geom: key_geoms[i],
            pressed: 0.0,
            sustained: 0.0,
            color: pal.right_hand,
        });

        let mut notes = Vec::new();
        let mut glows = Vec::new();
        let mut total_energy = 0.0f32;
        let glow_mul = config.glow_intensity.clamp(0.0, 2.0);
        let sustain_on = config.show_sustain_glow && timeline.any_sustain_active(time);

        for n in &timeline.notes {
            let sustain_end = if config.show_sustain_glow {
                timeline.sustain_release_for(n)
            } else {
                None
            };
            let audible_end = sustain_end.unwrap_or(n.end);

            // Skip notes completely in the past (after sustain release) or far in the future.
            if audible_end < time - 0.15 || n.start > time + look_ahead {
                continue;
            }

            let idx = (n.key - FIRST_KEY) as usize;
            let geom = key_geoms[idx];
            let base_col = note_color(n.hand, n.track_color, n.velocity, config.color_mode, &pal);
            let vel_norm = (n.velocity as f32 / 127.0).clamp(0.12, 1.0);
            let active = time >= n.start && time < n.end;
            let sustained = !active && time >= n.end && time < audible_end;

            // Visible falling bar (above `hit_y`).
            if n.end > time && n.start < time + look_ahead {
                let top = (hit_y - ((n.end - time) as f32) * px_per_sec).max(0.0);
                let bottom = (hit_y - ((n.start - time) as f32) * px_per_sec).min(hit_y);
                let bar_h = (bottom - top).max(3.0);
                let pad_x = if geom.black {
                    (geom.w * 0.06).min(1.5)
                } else {
                    (geom.w * 0.09).min(2.5)
                };
                let bar_x = geom.x + pad_x;
                let bar_w = (geom.w - 2.0 * pad_x).max(2.5);
                let radius = (bar_w * 0.32).clamp(2.5, 9.0).min(bar_h * 0.45);
                let active_hit = if active {
                    // Bright flash on attack that settles to a strong sustained glow.
                    let age = (time - n.start) as f32;
                    let strike_flash = (-age * 9.0).exp() * 0.45;
                    (0.55 + strike_flash).min(1.0)
                } else {
                    0.0
                };
                // Slight shading contrast so black-key notes read distinctly over white lanes.
                let shaded = if geom.black {
                    lerp3(base_col, [1.0, 1.0, 1.0], 0.08)
                } else {
                    base_col
                };
                notes.push(NoteInstance {
                    rect: [bar_x, top, bar_w, bar_h],
                    color: [shaded[0], shaded[1], shaded[2], 0.96],
                    params: [
                        vel_norm,
                        active_hit,
                        if geom.black { 1.0 } else { 0.0 },
                        radius,
                    ],
                });
            }

            // Key state & additive impact/sustain glows.
            if active {
                let age = (time - n.start).max(0.0) as f32;
                let impact = (-age * 7.5).exp();
                let press_strength = (0.55 + 0.45 * vel_norm).min(1.0);
                if press_strength >= keys[idx].pressed {
                    keys[idx].pressed = press_strength;
                    keys[idx].color = base_col;
                }
                total_energy += vel_norm * (0.7 + 0.6 * impact);

                if glow_mul > 0.01 {
                    let cx = geom.center_x();
                    let base_rx = geom.w * (2.6 + 1.8 * vel_norm + 1.2 * impact);
                    let base_ry = hit_y * (0.075 + 0.055 * vel_norm + 0.045 * impact);
                    let halo_intensity = glow_mul * (0.55 + 0.65 * vel_norm + 0.55 * impact);
                    // Hot white-tinted impact bloom at the hit line.
                    let hot_col = lerp3(base_col, [1.0, 0.98, 0.94], 0.35 + 0.35 * impact);
                    glows.push(GlowInstance {
                        center_size: [cx, hit_y, base_rx, base_ry],
                        color: [hot_col[0], hot_col[1], hot_col[2], halo_intensity],
                        params: [2.1, 0.65 + 0.35 * impact, 0.0, 0.0],
                    });
                    // Subtle upward vertical light pillar rising behind the struck note.
                    let pillar_h = hit_y * (0.20 + 0.16 * vel_norm + 0.10 * impact);
                    glows.push(GlowInstance {
                        center_size: [cx, hit_y - pillar_h * 0.48, geom.w * 1.45, pillar_h * 0.55],
                        color: [
                            base_col[0],
                            base_col[1],
                            base_col[2],
                            glow_mul * (0.24 + 0.24 * vel_norm + 0.20 * impact),
                        ],
                        params: [1.6, 0.18, 1.0, 0.0],
                    });
                }
            } else if sustained {
                let decay_age = (time - n.end).max(0.0) as f32;
                let sustain_level = (0.62 * (-decay_age * 0.45).exp() + 0.18) * vel_norm;
                if sustain_level > keys[idx].sustained {
                    keys[idx].sustained = sustain_level.min(0.85);
                    if keys[idx].pressed < 0.01 {
                        keys[idx].color = base_col;
                    }
                }
                total_energy += sustain_level * 0.35;
                if glow_mul > 0.01 {
                    let cx = geom.center_x();
                    let aura_col = lerp3(base_col, pal.sustain_tint, 0.25);
                    glows.push(GlowInstance {
                        center_size: [cx, hit_y, geom.w * 2.2, hit_y * 0.055],
                        color: [
                            aura_col[0],
                            aura_col[1],
                            aura_col[2],
                            glow_mul * sustain_level * 0.48,
                        ],
                        params: [2.0, 0.20, 0.0, 0.0],
                    });
                }
            }
        }

        let hit_line_energy = (1.0 - (-total_energy * 0.45).exp()).clamp(0.0, 1.0);
        let sustain_energy = if sustain_on { 0.85 } else { 0.0 };

        Self {
            width,
            height,
            time,
            hit_y,
            keyboard_h,
            palette: pal,
            glow_intensity: glow_mul,
            bloom_strength: config.bloom_strength.clamp(0.0, 1.5),
            sustain_energy,
            hit_line_energy,
            beat_lines,
            notes,
            glows,
            particles,
            keys,
        }
    }

    /// Build ordered piano key draw instances (52 white keys first, then 36
    /// black keys on top) shared by both GPU and CPU renderers.
    pub fn key_instances(&self) -> Vec<KeyInstance> {
        let mut out = Vec::with_capacity(KEY_COUNT);
        let y = self.hit_y + 1.0;
        let white_h = (self.keyboard_h - 1.0).max(8.0);
        let black_h = (white_h * 0.63).max(6.0);

        for k in &self.keys {
            if k.geom.black {
                continue;
            }
            let gap = (k.geom.w * 0.045).clamp(0.6, 1.6);
            let srgb = crate::palette::linear3_to_srgb(k.color);
            out.push(KeyInstance {
                rect: [k.geom.x + gap * 0.5, y, (k.geom.w - gap).max(1.5), white_h],
                color: [srgb[0], srgb[1], srgb[2], 1.0],
                params: [
                    k.pressed,
                    k.sustained,
                    0.0,
                    (k.geom.w * 0.16).clamp(1.5, 4.5),
                ],
            });
        }
        for k in &self.keys {
            if !k.geom.black {
                continue;
            }
            let srgb = crate::palette::linear3_to_srgb(k.color);
            out.push(KeyInstance {
                rect: [k.geom.x, y, k.geom.w.max(1.5), black_h],
                color: [srgb[0], srgb[1], srgb[2], 1.0],
                params: [
                    k.pressed,
                    k.sustained,
                    1.0,
                    (k.geom.w * 0.20).clamp(1.2, 3.8),
                ],
            });
        }
        out
    }
}
