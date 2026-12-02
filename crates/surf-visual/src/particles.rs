//! Deterministic, plain-data particle simulation shared identically by the
//! `wgpu` GPU renderer and the CPU software fallback.
//!
//! Spawns two layers of SeeMusic-style particles at the keyboard hit line:
//! - Crisp velocity-weighted impact sparks on every note onset.
//! - Soft rising bokeh embers drifting upward with subtle curl while notes are
//!   actively held or sustained by CC 64 pedal.

use bytemuck::{Pod, Zeroable};
use surf_core::visual::VisualConfig;

use crate::palette::{lerp3, note_color, palette};
use crate::scene::{FIRST_KEY, KEY_COUNT, KeyGeom, VisualTimeline};

const MAX_PARTICLES: usize = 3072;
const PREROLL_SECS: f64 = 1.6;

/// GPU/CPU shared particle instance (`48` bytes, 16-byte aligned).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
pub struct ParticleInstance {
    /// `[x, y, radius_px, stretch]`
    pub pos_size: [f32; 4],
    /// `[r, g, b, alpha]`
    pub color: [f32; 4],
    /// `[kind (0=spark, 1=bokeh), vx, vy, life_norm]`
    pub params: [f32; 4],
}

#[derive(Clone, Copy, Debug)]
struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    radius: f32,
    age: f32,
    lifetime: f32,
    color: [f32; 3],
    /// `0` = crisp star spark, `1` = soft floating bokeh orb.
    kind: u8,
    phase: f32,
    curl: f32,
}

/// Deterministic fixed-step particle simulator.
#[derive(Clone, Debug, Default)]
pub struct ParticleSystem {
    particles: Vec<Particle>,
    last_time: Option<f64>,
    step_index: u64,
}

impl ParticleSystem {
    pub fn new() -> Self {
        Self {
            particles: Vec::with_capacity(512),
            last_time: None,
            step_index: 0,
        }
    }

    pub fn reset(&mut self) {
        self.particles.clear();
        self.last_time = None;
        self.step_index = 0;
    }

    /// Advance the particle simulation deterministically to `time`.
    ///
    /// During sequential frame export (`0 < dt <= 0.1s`), takes a single exact
    /// step `dt = time - prev_time`. On first frame or backward/large seek,
    /// resets and pre-rolls the preceding 1.6 s at `1 / fps` so single-frame
    /// snapshots match continuous video frames deterministically.
    pub fn advance_to(
        &mut self,
        time: f64,
        timeline: &VisualTimeline,
        config: &VisualConfig,
        width: f32,
        hit_y: f32,
        keys: &[KeyGeom; KEY_COUNT],
    ) {
        if config.particle_density <= 0.01 {
            self.particles.clear();
            self.last_time = Some(time);
            return;
        }
        let fps = config.fps.clamp(24, 120) as f64;
        let fixed_dt = 1.0 / fps;

        match self.last_time {
            Some(prev) if time > prev && (time - prev) <= 0.12 => {
                self.step_interval(prev, time, timeline, config, width, hit_y, keys);
                self.last_time = Some(time);
            }
            Some(prev) if (time - prev).abs() < 1e-9 => {}
            _ => {
                self.reset();
                let start = (time - PREROLL_SECS).max(0.0);
                let steps = ((time - start) / fixed_dt).ceil().max(0.0) as u32;
                let mut cur = start;
                for i in 0..steps {
                    let next = if i + 1 == steps {
                        time
                    } else {
                        (start + (i + 1) as f64 * fixed_dt).min(time)
                    };
                    if next > cur {
                        self.step_interval(cur, next, timeline, config, width, hit_y, keys);
                        cur = next;
                    }
                }
                // Even at `t == 0.0`, trigger any notes that start right at 0.0.
                if steps == 0 {
                    self.step_interval(-fixed_dt, time, timeline, config, width, hit_y, keys);
                }
                self.last_time = Some(time);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn step_interval(
        &mut self,
        t_prev: f64,
        t_now: f64,
        timeline: &VisualTimeline,
        config: &VisualConfig,
        width: f32,
        hit_y: f32,
        keys: &[KeyGeom; KEY_COUNT],
    ) {
        let dt = (t_now - t_prev).max(1e-4) as f32;
        self.step_index = self.step_index.wrapping_add(1);
        let density = config.particle_density.clamp(0.0, 2.0);
        let scale = (hit_y / 900.0).clamp(0.45, 2.4);
        let pal = palette(config.theme);

        // 1. Integrate existing particles with upward buoyancy, subtle curl and air drag.
        self.particles.retain_mut(|p| {
            p.age += dt;
            if p.age >= p.lifetime {
                return false;
            }
            let drag = if p.kind == 0 {
                (-dt * 2.2).exp()
            } else {
                (-dt * 0.9).exp()
            };
            p.vx *= drag;
            p.vy *= drag;
            // Gentle upward float + sinusoidal sway.
            let sway = (p.age * 3.6 + p.phase).sin() * p.curl;
            p.vy -= (if p.kind == 0 { 26.0 } else { 42.0 }) * scale * dt;
            p.x += (p.vx + sway) * dt;
            p.y += p.vy * dt;
            p.y >= -40.0 && p.x >= -40.0 && p.x <= width + 40.0
        });

        // 2. Spawn impact bursts for notes whose onset falls inside `(t_prev, t_now]`,
        //    plus continuous gentle rising embers for active/sustained notes.
        let mut seed = splitmix64(
            self.step_index
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add((t_now * 1000.0) as u64),
        );

        for n in &timeline.notes {
            if n.start > t_now {
                break;
            }
            let sustain_end = if config.show_sustain_glow {
                timeline.sustain_release_for(n).unwrap_or(n.end)
            } else {
                n.end
            };
            if sustain_end < t_prev {
                continue;
            }
            let idx = (n.key - FIRST_KEY) as usize;
            let geom = keys[idx];
            let base_col = note_color(n.hand, n.track_color, n.velocity, config.color_mode, &pal);
            let vel = (n.velocity as f32 / 127.0).clamp(0.15, 1.0);

            // Note onset burst!
            if n.start > t_prev && n.start <= t_now {
                let mut note_seed = splitmix64(
                    (n.id as u64)
                        .wrapping_mul(0xBF58_476D_1CE4_E5B9)
                        .wrapping_add((n.key as u64) << 16),
                );
                let spark_count = ((5.0 + 13.0 * vel) * density).round() as usize;
                let bokeh_count = ((2.0 + 4.0 * vel) * density).round() as usize;

                for _ in 0..spark_count {
                    if self.particles.len() >= MAX_PARTICLES {
                        break;
                    }
                    let rx = rand_f32(&mut note_seed) - 0.5;
                    let r_angle = (rand_f32(&mut note_seed) - 0.5) * 1.35;
                    let speed = (110.0 + 250.0 * vel * rand_f32(&mut note_seed)) * scale;
                    let hot = lerp3(
                        base_col,
                        [1.0, 0.97, 0.90],
                        0.28 + 0.42 * rand_f32(&mut note_seed),
                    );
                    self.particles.push(Particle {
                        x: geom.center_x() + rx * geom.w * 0.95,
                        y: hit_y - rand_f32(&mut note_seed) * 4.0 * scale,
                        vx: r_angle.sin() * speed * 0.72,
                        vy: -r_angle.cos().abs() * speed,
                        radius: (1.6 + 2.6 * vel * rand_f32(&mut note_seed)) * scale,
                        age: 0.0,
                        lifetime: 0.42 + 0.75 * rand_f32(&mut note_seed),
                        color: hot,
                        kind: 0,
                        phase: rand_f32(&mut note_seed) * std::f32::consts::TAU,
                        curl: (10.0 + 18.0 * rand_f32(&mut note_seed)) * scale,
                    });
                }

                for _ in 0..bokeh_count {
                    if self.particles.len() >= MAX_PARTICLES {
                        break;
                    }
                    let rx = rand_f32(&mut note_seed) - 0.5;
                    let speed = (55.0 + 125.0 * vel * rand_f32(&mut note_seed)) * scale;
                    self.particles.push(Particle {
                        x: geom.center_x() + rx * geom.w * 1.15,
                        y: hit_y - rand_f32(&mut note_seed) * 8.0 * scale,
                        vx: (rand_f32(&mut note_seed) - 0.5) * 48.0 * scale,
                        vy: -speed,
                        radius: (4.0 + 7.0 * vel * rand_f32(&mut note_seed)) * scale,
                        age: 0.0,
                        lifetime: 0.85 + 0.95 * rand_f32(&mut note_seed),
                        color: base_col,
                        kind: 1,
                        phase: rand_f32(&mut note_seed) * std::f32::consts::TAU,
                        curl: (16.0 + 26.0 * rand_f32(&mut note_seed)) * scale,
                    });
                }
            }

            // Continuous embers while actively sounding (or gently while sustained).
            if t_now >= n.start && t_now < sustain_end && self.particles.len() < MAX_PARTICLES {
                let is_active = t_now < n.end;
                let rate = if is_active {
                    (8.0 + 14.0 * vel) * density
                } else {
                    (3.0 + 4.0 * vel) * density
                };
                let prob = (rate * dt).min(0.95);
                if rand_f32(&mut seed) < prob {
                    let is_bokeh = rand_f32(&mut seed) < 0.42;
                    let speed = (48.0 + 115.0 * vel * rand_f32(&mut seed)) * scale;
                    let col = if is_bokeh {
                        base_col
                    } else {
                        lerp3(base_col, [1.0, 0.96, 0.88], 0.35)
                    };
                    self.particles.push(Particle {
                        x: geom.center_x() + (rand_f32(&mut seed) - 0.5) * geom.w * 0.9,
                        y: hit_y - rand_f32(&mut seed) * 5.0 * scale,
                        vx: (rand_f32(&mut seed) - 0.5) * 34.0 * scale,
                        vy: -speed,
                        radius: if is_bokeh {
                            (3.5 + 5.5 * rand_f32(&mut seed)) * scale
                        } else {
                            (1.4 + 2.1 * rand_f32(&mut seed)) * scale
                        },
                        age: 0.0,
                        lifetime: if is_bokeh {
                            0.75 + 0.85 * rand_f32(&mut seed)
                        } else {
                            0.35 + 0.55 * rand_f32(&mut seed)
                        },
                        color: col,
                        kind: u8::from(is_bokeh),
                        phase: rand_f32(&mut seed) * std::f32::consts::TAU,
                        curl: (12.0 + 22.0 * rand_f32(&mut seed)) * scale,
                    });
                }
            }
        }
    }

    /// Snapshot live particles into GPU/CPU-shared [`ParticleInstance`] records.
    pub fn instances(&self) -> Vec<ParticleInstance> {
        self.particles
            .iter()
            .map(|p| {
                let life = (p.age / p.lifetime).clamp(0.0, 1.0);
                let fade_in = (life / 0.08).min(1.0);
                let fade_out = (1.0 - life).powf(if p.kind == 0 { 1.45 } else { 1.75 });
                let alpha = fade_in * fade_out * if p.kind == 0 { 1.15 } else { 0.42 };
                let radius = p.radius * (1.0 - 0.45 * life);
                let speed = (p.vx * p.vx + p.vy * p.vy).sqrt();
                let stretch = if p.kind == 0 {
                    (1.0 + speed * 0.008).min(3.2)
                } else {
                    1.0
                };
                ParticleInstance {
                    pos_size: [p.x, p.y, radius.max(0.75), stretch],
                    color: [p.color[0], p.color[1], p.color[2], alpha],
                    params: [p.kind as f32, p.vx, p.vy, life],
                }
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.particles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.particles.is_empty()
    }
}

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

#[inline]
fn rand_f32(state: &mut u64) -> f32 {
    *state = splitmix64(*state);
    // 24 bits of mantissa precision in `[0.0, 1.0)`.
    ((*state >> 40) as f32) * (1.0 / ((1u32 << 24) as f32))
}
