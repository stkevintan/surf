//! Deterministic CPU software fallback renderer sharing the exact same
//! [`SceneFrame`], particle rules, palettes, bloom and tone-mapping math as
//! [`crate::gpu::GpuRenderer`].
//!
//! Ensures headless CI runners and machines without a Vulkan/DX12/Metal driver
//! still render rich concert-stage frames and MP4 videos deterministically.

use crate::palette::{aces_tonemap, lerp3, linear_to_srgb_u8};
use crate::scene::SceneFrame;

/// Software renderer matching [`crate::gpu::GpuRenderer`].
pub struct CpuRenderer {
    width: u32,
    height: u32,
    hdr: Vec<[f32; 3]>,
    bloom_a: Vec<[f32; 3]>,
    bloom_b: Vec<[f32; 3]>,
}

impl CpuRenderer {
    pub fn new(width: u32, height: u32) -> Self {
        let width = width.max(2);
        let height = height.max(2);
        let bw = (width / 2).max(2) as usize;
        let bh = (height / 2).max(2) as usize;
        Self {
            width,
            height,
            hdr: vec![[0.0; 3]; (width as usize) * (height as usize)],
            bloom_a: vec![[0.0; 3]; bw * bh],
            bloom_b: vec![[0.0; 3]; bw * bh],
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Render `scene` to tightly packed RGBA8 pixels (`width * height * 4`).
    pub fn render_frame_rgba(&mut self, scene: &SceneFrame) -> Vec<u8> {
        let w = self.width as usize;
        let h = self.height as usize;
        let wf = w as f32;
        let hit_y = scene.hit_y.max(1.0);
        let pal = &scene.palette;
        let glow_mul = scene.glow_intensity;

        // 1. Backdrop gradient + concert spotlight + hit-line beam + CC 64 sustain bar.
        for y in 0..h {
            let py = y as f32 + 0.5;
            let ty = (py / hit_y).clamp(0.0, 1.0);
            let base_row = if ty < 0.55 {
                lerp3(pal.bg_top, pal.bg_mid, ty / 0.55)
            } else {
                lerp3(pal.bg_mid, pal.bg_bottom, (ty - 0.55) / 0.45)
            };
            let dist_hit = (py - hit_y).abs();
            let beam_wide =
                (-dist_hit * 0.065).exp() * (0.12 + 0.34 * scene.hit_line_energy) * glow_mul;
            let beam_core = (-dist_hit * 0.72).exp()
                * (0.35 + 0.75 * scene.hit_line_energy)
                * glow_mul.max(0.35);
            let sust_band = if scene.sustain_energy > 0.01 && py <= hit_y {
                (-dist_hit * 0.032).exp() * scene.sustain_energy * 0.26 * glow_mul
            } else {
                0.0
            };
            let dy = (ty - 0.92) * 1.35;
            let energy_boost = 1.0 + 0.55 * scene.hit_line_energy * glow_mul;
            let row_off = y * w;

            for x in 0..w {
                let u = (x as f32 + 0.5) / wf;
                let dx = (u - 0.5) * 1.65;
                let spot = (-(dx * dx * 1.4 + dy * dy * 2.2)).exp() * 0.48 * energy_boost;
                let vx = (u - 0.5) * 2.0;
                let vig = (1.0 - 0.24 * vx * vx - 0.16 * (1.0 - ty) * (1.0 - ty)).clamp(0.55, 1.0);
                let edge_fade = 0.55 + 0.45 * (1.0 - ((u - 0.5).abs() * 2.0).powf(2.2));
                let beam = (beam_wide + beam_core) * edge_fade;
                let sust = sust_band * edge_fade;
                self.hdr[row_off + x] = [
                    (base_row[0] + pal.spotlight[0] * spot) * vig
                        + pal.hit_line[0] * beam
                        + pal.sustain_tint[0] * sust,
                    (base_row[1] + pal.spotlight[1] * spot) * vig
                        + pal.hit_line[1] * beam
                        + pal.sustain_tint[1] * sust,
                    (base_row[2] + pal.spotlight[2] * spot) * vig
                        + pal.hit_line[2] * beam
                        + pal.sustain_tint[2] * sust,
                ];
            }
        }

        // 2. Beat & bar lines.
        for b in &scene.beat_lines {
            let col = if b.is_bar > 0.5 {
                pal.bar_line
            } else {
                pal.beat_line
            };
            let top_fade = (b.y / (hit_y * 0.18)).clamp(0.0, 1.0);
            let a = col[3] * top_fade;
            if a <= 0.002 {
                continue;
            }
            let y0 = (b.y - b.thickness * 0.5).floor().max(0.0) as usize;
            let y1 = (b.y + b.thickness * 0.5).ceil().min(hit_y) as usize;
            for y in y0..y1.min(h) {
                let row_off = y * w;
                for x in 0..w {
                    let dst = &mut self.hdr[row_off + x];
                    dst[0] = dst[0] * (1.0 - a) + col[0] * a;
                    dst[1] = dst[1] * (1.0 - a) + col[1] * a;
                    dst[2] = dst[2] * (1.0 - a) + col[2] * a;
                }
            }
        }

        // 3. SDF rounded falling notes.
        for n in &scene.notes {
            let [rx, ry, rw, rh] = n.rect;
            let [vel, active, is_black, radius] = n.params;
            let x0 = (rx - 1.5).floor().max(0.0) as usize;
            let y0 = (ry - 1.5).floor().max(0.0) as usize;
            let x1 = (rx + rw + 1.5).ceil().min(wf) as usize;
            let y1 = (ry + rh + 1.5).ceil().min(hit_y) as usize;
            let hx = rw * 0.5;
            let hy = rh * 0.5;
            let cx = rx + hx;
            let cy = ry + hy;
            let vel_mul = 0.68 + (1.24 - 0.68) * vel;
            let black_mul = if is_black > 0.5 { 0.92 } else { 1.0 };

            for y in y0..y1.min(h) {
                let py = y as f32 + 0.5;
                let v = ((py - ry) / rh.max(1.0)).clamp(0.0, 1.0);
                let vert_grad = 0.84 + 0.30 * v;
                let top_fade = smoothstep(0.0, hit_y * 0.08, py);
                let tip_glow = if active > 0.01 {
                    (-(hit_y - py).abs() * 0.022).exp() * active
                } else {
                    0.0
                };
                let row_off = y * w;
                for x in x0..x1.min(w) {
                    let px = x as f32 + 0.5;
                    let d = rounded_box_sdf(px - cx, py - cy, hx, hy, radius);
                    let a = (0.5 - d).clamp(0.0, 1.0) * n.color[3] * (0.25 + 0.75 * top_fade);
                    if a <= 0.002 {
                        continue;
                    }
                    let u = ((px - rx) / rw.max(1.0)).clamp(0.0, 1.0);
                    let shine = (-((u - 0.38) * 2.7).powi(2)).exp();
                    let shade = (0.76 + 0.36 * shine) * vert_grad * vel_mul * black_mul;
                    let rim = smoothstep(-2.4, -0.5, d) * (1.0 - smoothstep(-0.5, 0.3, d));
                    let mut rgb = [
                        n.color[0] * shade + (n.color[0] * 0.65 + 0.35) * rim * 0.45,
                        n.color[1] * shade + (n.color[1] * 0.65 + 0.35) * rim * 0.45,
                        n.color[2] * shade + (n.color[2] * 0.65 + 0.35) * rim * 0.45,
                    ];
                    if active > 0.01 {
                        let boost = 1.0 + active * 0.42 + tip_glow * 1.15;
                        rgb = lerp3(
                            [rgb[0] * boost, rgb[1] * boost, rgb[2] * boost],
                            [1.55, 1.48, 1.38],
                            tip_glow * 0.48,
                        );
                    }
                    let dst = &mut self.hdr[row_off + x];
                    dst[0] = dst[0] * (1.0 - a) + rgb[0] * a;
                    dst[1] = dst[1] * (1.0 - a) + rgb[1] * a;
                    dst[2] = dst[2] * (1.0 - a) + rgb[2] * a;
                }
            }
        }

        // 4. Additive key-impact halos & vertical energy pillars.
        for g in &scene.glows {
            let [cx, cy, rx, ry] = g.center_size;
            let [falloff, core_boost, kind, _] = g.params;
            if rx <= 0.5 || ry <= 0.5 || g.color[3] <= 0.002 {
                continue;
            }
            let x0 = (cx - rx).floor().max(0.0) as usize;
            let y0 = (cy - ry).floor().max(0.0) as usize;
            let x1 = (cx + rx).ceil().min(wf) as usize;
            let y_max = if kind > 0.5 { hit_y + 2.0 } else { h as f32 };
            let y1 = (cy + ry).ceil().min(y_max).min(h as f32) as usize;

            for y in y0..y1 {
                let ly = ((y as f32 + 0.5) - cy) / ry;
                let row_off = y * w;
                for x in x0..x1 {
                    let lx = ((x as f32 + 0.5) - cx) / rx;
                    let wgt = if kind > 0.5 {
                        let gx = (-lx * lx * 4.5).exp();
                        let gy = ((ly + 1.0) * 0.5).clamp(0.0, 1.0).powf(1.45)
                            * (1.0 - smoothstep(0.82, 1.0, ly));
                        gx * gy
                    } else {
                        let r2 = lx * lx + ly * ly;
                        if r2 >= 1.0 {
                            continue;
                        }
                        let soft = (-r2 * (2.6 + falloff)).exp();
                        let core = (-r2 * 14.0).exp() * core_boost;
                        let edge = 1.0 - smoothstep(0.65, 1.0, r2.sqrt());
                        (soft + core) * edge
                    };
                    let s = g.color[3] * wgt;
                    let dst = &mut self.hdr[row_off + x];
                    dst[0] += g.color[0] * s;
                    dst[1] += g.color[1] * s;
                    dst[2] += g.color[2] * s;
                }
            }
        }

        // 5. Additive shared particles (star sparks & soft bokeh orbs).
        for p in &scene.particles {
            let [px, py, radius, stretch] = p.pos_size;
            let kind = p.params[0];
            let r = radius * 2.4;
            if r <= 0.5 || p.color[3] <= 0.002 {
                continue;
            }
            let r_bound = r * stretch.max(1.0);
            let x0 = (px - r_bound).floor().max(0.0) as usize;
            let y0 = (py - r_bound).floor().max(0.0) as usize;
            let x1 = (px + r_bound).ceil().min(wf) as usize;
            let y1 = (py + r_bound).ceil().min(h as f32) as usize;
            let (vx, vy) = (p.params[1], p.params[2]);
            let speed = (vx * vx + vy * vy).sqrt();
            let (dx, dy) = if speed > 1.0 {
                (vx / speed, vy / speed)
            } else {
                (0.0, -1.0)
            };
            let (px_axis, py_axis) = (-dy, dx);

            for y in y0..y1 {
                let oy = (y as f32 + 0.5) - py;
                let row_off = y * w;
                for x in x0..x1 {
                    let ox = (x as f32 + 0.5) - px;
                    let lx = (ox * px_axis + oy * py_axis) / r;
                    let ly = (ox * dx + oy * dy) / (r * stretch);
                    let r2 = lx * lx + ly * ly;
                    if r2 >= 1.0 {
                        continue;
                    }
                    let intensity = if kind < 0.5 {
                        let core = (-r2 * 10.5).exp();
                        let star = (-lx.abs() * 9.0).exp() * (-ly.abs() * 2.5).exp() * 0.45
                            + (-ly.abs() * 9.0).exp() * (-lx.abs() * 2.5).exp() * 0.25;
                        let edge = 1.0 - smoothstep(0.6, 1.0, r2.sqrt());
                        (core * 1.45 + star) * edge
                    } else {
                        let dist = r2.sqrt();
                        let fill_glow = (-r2 * 2.8).exp() * 0.72;
                        let ring = (-((dist - 0.58) * 5.5).powi(2)).exp() * 0.28;
                        let edge = 1.0 - smoothstep(0.75, 1.0, dist);
                        (fill_glow + ring) * edge
                    };
                    let s = p.color[3] * intensity;
                    let dst = &mut self.hdr[row_off + x];
                    dst[0] += p.color[0] * s;
                    dst[1] += p.color[1] * s;
                    dst[2] += p.color[2] * s;
                }
            }
        }

        // 6. Half-res bright-pass extract + 2x separable 5-tap Gaussian bloom.
        let bw = (self.width / 2).max(2) as usize;
        let bh = (self.height / 2).max(2) as usize;
        if scene.bloom_strength > 0.01 {
            for by in 0..bh {
                let sy0 = (by * 2).min(h - 1);
                let sy1 = (by * 2 + 1).min(h - 1);
                for bx in 0..bw {
                    let sx0 = (bx * 2).min(w - 1);
                    let sx1 = (bx * 2 + 1).min(w - 1);
                    let c0 = self.hdr[sy0 * w + sx0];
                    let c1 = self.hdr[sy0 * w + sx1];
                    let c2 = self.hdr[sy1 * w + sx0];
                    let c3 = self.hdr[sy1 * w + sx1];
                    let c = [
                        (c0[0] + c1[0] + c2[0] + c3[0]) * 0.25,
                        (c0[1] + c1[1] + c2[1] + c3[1]) * 0.25,
                        (c0[2] + c1[2] + c2[2] + c3[2]) * 0.25,
                    ];
                    let lum = c[0] * 0.2126 + c[1] * 0.7152 + c[2] * 0.0722;
                    let threshold = 0.52;
                    let knee = 0.35;
                    let soft = (lum - threshold + knee).clamp(0.0, 2.0 * knee);
                    let contrib =
                        (lum - threshold).max((soft * soft) / (4.0 * knee + 1e-4)) / lum.max(1e-4);
                    self.bloom_a[by * bw + bx] = [c[0] * contrib, c[1] * contrib, c[2] * contrib];
                }
            }
            for _ in 0..2 {
                // Horizontal blur: bloom_a -> bloom_b.
                for by in 0..bh {
                    let row = by * bw;
                    for bx in 0..bw {
                        let xm2 = bx.saturating_sub(2);
                        let xm1 = bx.saturating_sub(1);
                        let xp1 = (bx + 1).min(bw - 1);
                        let xp2 = (bx + 2).min(bw - 1);
                        let mut acc = [0.0f32; 3];
                        for (ix, wt) in [
                            (xm2, 0.070270),
                            (xm1, 0.316216),
                            (bx, 0.227027),
                            (xp1, 0.316216),
                            (xp2, 0.070270),
                        ] {
                            let s = self.bloom_a[row + ix];
                            acc[0] += s[0] * wt;
                            acc[1] += s[1] * wt;
                            acc[2] += s[2] * wt;
                        }
                        self.bloom_b[row + bx] = acc;
                    }
                }
                // Vertical blur: bloom_b -> bloom_a.
                for by in 0..bh {
                    let ym2 = by.saturating_sub(2) * bw;
                    let ym1 = by.saturating_sub(1) * bw;
                    let y0 = by * bw;
                    let yp1 = (by + 1).min(bh - 1) * bw;
                    let yp2 = (by + 2).min(bh - 1) * bw;
                    for bx in 0..bw {
                        let mut acc = [0.0f32; 3];
                        for (ry, wt) in [
                            (ym2, 0.070270),
                            (ym1, 0.316216),
                            (y0, 0.227027),
                            (yp1, 0.316216),
                            (yp2, 0.070270),
                        ] {
                            let s = self.bloom_b[ry + bx];
                            acc[0] += s[0] * wt;
                            acc[1] += s[1] * wt;
                            acc[2] += s[2] * wt;
                        }
                        self.bloom_a[y0 + bx] = acc;
                    }
                }
            }
        }

        // 7. ACES filmic composite -> RGBA8 sRGB.
        let mut rgba = vec![0u8; w * h * 4];
        let bs = scene.bloom_strength;
        for y in 0..h {
            let by = (y / 2).min(bh - 1) * bw;
            let row = y * w;
            for x in 0..w {
                let s = self.hdr[row + x];
                let b = if bs > 0.01 {
                    self.bloom_a[by + (x / 2).min(bw - 1)]
                } else {
                    [0.0; 3]
                };
                let r = linear_to_srgb_u8(aces_tonemap((s[0] + b[0] * bs) * 1.08));
                let g = linear_to_srgb_u8(aces_tonemap((s[1] + b[1] * bs) * 1.08));
                let bl = linear_to_srgb_u8(aces_tonemap((s[2] + b[2] * bs) * 1.08));
                let o = (row + x) * 4;
                rgba[o] = r;
                rgba[o + 1] = g;
                rgba[o + 2] = bl;
                rgba[o + 3] = 255;
            }
        }

        // 8. Crisp 3D-shaded 88-key concert piano keyboard on top of bloom.
        for k in scene.key_instances() {
            let [kx, ky, kw, kh] = k.rect;
            let [pressed, sustained, is_black, radius] = k.params;
            let x0 = kx.floor().max(0.0) as usize;
            let y0 = ky.floor().max(0.0) as usize;
            let x1 = (kx + kw).ceil().min(wf) as usize;
            let y1 = (ky + kh).ceil().min(h as f32) as usize;
            let hx = kw * 0.5;
            let hy = kh * 0.5;
            let cx = kx + hx;
            let cy = ky + hy;
            let accent = [k.color[0], k.color[1], k.color[2]];

            for y in y0..y1 {
                let py = y as f32 + 0.5;
                let v = ((py - ky) / kh.max(1.0)).clamp(0.0, 1.0);
                let ly = py - cy;
                let r = if ly > 0.0 { radius } else { 0.0 };
                let row = y * w;
                for x in x0..x1 {
                    let px = x as f32 + 0.5;
                    let d = rounded_box_sdf(px - cx, ly, hx, hy, r);
                    let a = (0.5 - d).clamp(0.0, 1.0);
                    if a <= 0.002 {
                        continue;
                    }
                    let u = ((px - kx) / kw.max(1.0)).clamp(0.0, 1.0);
                    let col = if is_black < 0.5 {
                        let top_shadow = smoothstep(0.0, 0.11, v);
                        let bottom_lip = 1.0 - 0.14 * smoothstep(0.88, 1.0, v);
                        let edge_shade = 1.0 - 0.06 * ((u - 0.5).abs() * 2.0).powi(3);
                        let shade = (0.76 + 0.24 * top_shadow) * bottom_lip * edge_shade;
                        let mut ivory = [0.93 * shade, 0.93 * shade, 0.95 * shade];
                        let felt = 1.0 - smoothstep(0.015, 0.032, v);
                        ivory = lerp3(ivory, [0.36, 0.04, 0.06], felt * 0.85);
                        if pressed > 0.01 {
                            let tint_grad = 0.95 + (0.52 - 0.95) * v;
                            let active_col = lerp3(accent, [1.0, 0.99, 0.96], 0.18 * (1.0 - v));
                            ivory = lerp3(ivory, active_col, pressed * tint_grad);
                        } else if sustained > 0.01 {
                            let tint_grad = 0.68 + (0.22 - 0.68) * v;
                            ivory = lerp3(ivory, accent, sustained * tint_grad);
                        }
                        ivory
                    } else {
                        let bevel_x = 1.0 - smoothstep(0.70, 1.0, (u - 0.5).abs() * 2.0);
                        let bottom_bevel = smoothstep(0.86, 0.98, v);
                        let t = bevel_x * (0.55 + 0.45 * (1.0 - v));
                        let mut ebony = lerp3([0.045, 0.050, 0.065], [0.13, 0.14, 0.17], t);
                        ebony[0] += 0.07 * bottom_bevel * bevel_x;
                        ebony[1] += 0.075 * bottom_bevel * bevel_x;
                        ebony[2] += 0.09 * bottom_bevel * bevel_x;
                        if pressed > 0.01 {
                            let glow_grad = 0.96 + (0.58 - 0.96) * v;
                            let lit = lerp3(
                                [accent[0] * 0.85, accent[1] * 0.85, accent[2] * 0.85],
                                [1.0, 0.98, 0.94],
                                0.22 * (1.0 - v),
                            );
                            ebony = lerp3(ebony, lit, pressed * glow_grad);
                        } else if sustained > 0.01 {
                            let glow_grad = 0.62 + (0.22 - 0.62) * v;
                            ebony = lerp3(
                                ebony,
                                [accent[0] * 0.78, accent[1] * 0.78, accent[2] * 0.78],
                                sustained * glow_grad,
                            );
                        }
                        ebony
                    };

                    let o = (row + x) * 4;
                    for c in 0..3 {
                        let src = col[c].clamp(0.0, 1.0) * 255.0 + 0.5;
                        let dst = rgba[o + c] as f32;
                        rgba[o + c] = (dst * (1.0 - a) + src * a).clamp(0.0, 255.0) as u8;
                    }
                    rgba[o + 3] = 255;
                }
            }
        }

        rgba
    }
}

#[inline]
fn rounded_box_sdf(px: f32, py: f32, hx: f32, hy: f32, radius: f32) -> f32 {
    let r = radius.min(hx).min(hy);
    let qx = px.abs() - (hx - r);
    let qy = py.abs() - (hy - r);
    let ox = qx.max(0.0);
    let oy = qy.max(0.0);
    (ox * ox + oy * oy).sqrt() + qx.max(qy).min(0.0) - r
}

#[inline]
fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-6)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}
