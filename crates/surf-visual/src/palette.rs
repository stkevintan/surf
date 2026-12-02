//! Curated concert-stage color palettes and color math shared by GPU and CPU
//! renderers.

use surf_core::song::Hand;
use surf_core::visual::{VisualColorMode, VisualTheme};

/// Stage lighting and note palette in linear-friendly RGB floats (`0.0..=1.0`).
#[derive(Clone, Copy, Debug)]
pub struct StagePalette {
    pub bg_top: [f32; 3],
    pub bg_mid: [f32; 3],
    pub bg_bottom: [f32; 3],
    pub spotlight: [f32; 3],
    pub hit_line: [f32; 3],
    pub sustain_tint: [f32; 3],
    pub bar_line: [f32; 4],
    pub beat_line: [f32; 4],
    pub left_hand: [f32; 3],
    pub right_hand: [f32; 3],
    pub tracks: [[f32; 3]; 8],
}

/// Convert an sRGB channel (`0..=1`) into linear light for HDR rendering.
#[inline]
pub fn srgb_to_linear(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
pub fn srgb3_to_linear(c: [f32; 3]) -> [f32; 3] {
    [
        srgb_to_linear(c[0]),
        srgb_to_linear(c[1]),
        srgb_to_linear(c[2]),
    ]
}

#[inline]
pub fn linear_to_srgb_f32(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
pub fn linear3_to_srgb(c: [f32; 3]) -> [f32; 3] {
    [
        linear_to_srgb_f32(c[0]),
        linear_to_srgb_f32(c[1]),
        linear_to_srgb_f32(c[2]),
    ]
}

fn linearize_palette(mut p: StagePalette) -> StagePalette {
    p.bg_top = srgb3_to_linear(p.bg_top);
    p.bg_mid = srgb3_to_linear(p.bg_mid);
    p.bg_bottom = srgb3_to_linear(p.bg_bottom);
    p.spotlight = srgb3_to_linear(p.spotlight);
    p.hit_line = srgb3_to_linear(p.hit_line);
    p.sustain_tint = srgb3_to_linear(p.sustain_tint);
    let bar = srgb3_to_linear([p.bar_line[0], p.bar_line[1], p.bar_line[2]]);
    p.bar_line = [bar[0], bar[1], bar[2], p.bar_line[3]];
    let beat = srgb3_to_linear([p.beat_line[0], p.beat_line[1], p.beat_line[2]]);
    p.beat_line = [beat[0], beat[1], beat[2], p.beat_line[3]];
    p.left_hand = srgb3_to_linear(p.left_hand);
    p.right_hand = srgb3_to_linear(p.right_hand);
    for t in &mut p.tracks {
        *t = srgb3_to_linear(*t);
    }
    p
}

pub fn palette(theme: VisualTheme) -> StagePalette {
    let srgb = match theme {
        VisualTheme::Obsidian => StagePalette {
            bg_top: [0.032, 0.038, 0.068],
            bg_mid: [0.058, 0.070, 0.125],
            bg_bottom: [0.115, 0.098, 0.165],
            spotlight: [0.22, 0.20, 0.36],
            hit_line: [0.98, 0.78, 0.36],
            sustain_tint: [0.98, 0.72, 0.24],
            bar_line: [0.58, 0.68, 0.88, 0.24],
            beat_line: [0.48, 0.56, 0.76, 0.09],
            // Electric sapphire for Left Hand, luminous champagne amber for Right Hand.
            left_hand: [0.20, 0.68, 1.00],
            right_hand: [1.00, 0.66, 0.18],
            tracks: [
                [1.00, 0.66, 0.18],
                [0.20, 0.68, 1.00],
                [0.22, 0.90, 0.60],
                [0.98, 0.32, 0.54],
                [0.72, 0.44, 1.00],
                [0.18, 0.90, 0.94],
                [1.00, 0.46, 0.22],
                [0.88, 0.86, 0.28],
            ],
        },
        VisualTheme::Concert => StagePalette {
            bg_top: [0.024, 0.048, 0.105],
            bg_mid: [0.045, 0.095, 0.195],
            bg_bottom: [0.088, 0.155, 0.285],
            spotlight: [0.18, 0.34, 0.54],
            hit_line: [0.36, 0.90, 1.00],
            sustain_tint: [0.30, 0.86, 1.00],
            bar_line: [0.52, 0.80, 1.00, 0.24],
            beat_line: [0.42, 0.68, 0.96, 0.09],
            left_hand: [0.18, 0.84, 1.00],
            right_hand: [1.00, 0.76, 0.28],
            tracks: [
                [0.18, 0.84, 1.00],
                [1.00, 0.76, 0.28],
                [0.40, 0.64, 1.00],
                [0.30, 0.94, 0.68],
                [0.98, 0.46, 0.66],
                [0.72, 0.52, 1.00],
                [1.00, 0.52, 0.26],
                [0.78, 0.92, 0.38],
            ],
        },
        VisualTheme::Ember => StagePalette {
            bg_top: [0.068, 0.026, 0.036],
            bg_mid: [0.135, 0.048, 0.056],
            bg_bottom: [0.235, 0.085, 0.066],
            spotlight: [0.44, 0.16, 0.11],
            hit_line: [1.00, 0.52, 0.16],
            sustain_tint: [1.00, 0.36, 0.20],
            bar_line: [1.00, 0.68, 0.50, 0.22],
            beat_line: [0.95, 0.56, 0.40, 0.085],
            left_hand: [0.98, 0.24, 0.44],
            right_hand: [1.00, 0.66, 0.16],
            tracks: [
                [1.00, 0.66, 0.16],
                [0.98, 0.24, 0.44],
                [1.00, 0.38, 0.18],
                [1.00, 0.84, 0.30],
                [0.82, 0.30, 0.88],
                [0.28, 0.76, 1.00],
                [0.32, 0.90, 0.58],
                [1.00, 0.52, 0.64],
            ],
        },
        VisualTheme::Aurora => StagePalette {
            bg_top: [0.028, 0.050, 0.082],
            bg_mid: [0.055, 0.095, 0.155],
            bg_bottom: [0.115, 0.080, 0.205],
            spotlight: [0.22, 0.36, 0.38],
            hit_line: [0.30, 0.98, 0.78],
            sustain_tint: [0.68, 0.44, 1.00],
            bar_line: [0.56, 0.92, 0.88, 0.22],
            beat_line: [0.48, 0.76, 0.88, 0.085],
            left_hand: [0.68, 0.38, 1.00],
            right_hand: [0.18, 0.96, 0.76],
            tracks: [
                [0.18, 0.96, 0.76],
                [0.68, 0.38, 1.00],
                [0.22, 0.78, 1.00],
                [0.98, 0.40, 0.78],
                [0.54, 0.96, 0.42],
                [1.00, 0.72, 0.26],
                [0.42, 0.54, 1.00],
                [0.96, 0.36, 0.42],
            ],
        },
    };
    linearize_palette(srgb)
}

#[inline]
pub fn lerp3(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    let t = t.clamp(0.0, 1.0);
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Velocity ramp from soft cool sapphire (`pp`) through vibrant cyan/violet
/// (`mf`) to luminous champagne gold (`ff`).
pub fn velocity_color(velocity: u8) -> [f32; 3] {
    let v = (velocity as f32 / 127.0).clamp(0.0, 1.0);
    let pp = [0.20, 0.48, 1.00];
    let mf = [0.18, 0.90, 0.78];
    let f = [1.00, 0.68, 0.18];
    let ff = [1.00, 0.90, 0.54];
    let srgb = if v < 0.45 {
        lerp3(pp, mf, v / 0.45)
    } else if v < 0.82 {
        lerp3(mf, f, (v - 0.45) / 0.37)
    } else {
        lerp3(f, ff, (v - 0.82) / 0.18)
    };
    srgb3_to_linear(srgb)
}

pub fn note_color(
    hand: Hand,
    track_color: usize,
    velocity: u8,
    mode: VisualColorMode,
    pal: &StagePalette,
) -> [f32; 3] {
    match mode {
        VisualColorMode::ByHand => match hand {
            Hand::Left => pal.left_hand,
            Hand::Right => pal.right_hand,
        },
        VisualColorMode::ByTrack => pal.tracks[track_color % pal.tracks.len()],
        VisualColorMode::ByVelocity => velocity_color(velocity),
    }
}

/// Filmic ACES-like tone map so additive HDR glows bloom organically without
/// hard flat clipping.
#[inline]
pub fn aces_tonemap(x: f32) -> f32 {
    let x = x.max(0.0);
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d = 0.59;
    let e = 0.14;
    ((x * (a * x + b)) / (x * (c * x + d) + e)).clamp(0.0, 1.0)
}

/// Convert linear light (`0..=1`) to sRGB byte (`0..=255`).
#[inline]
pub fn linear_to_srgb_u8(v: f32) -> u8 {
    let v = v.clamp(0.0, 1.0);
    let s = if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0 + 0.5).clamp(0.0, 255.0) as u8
}
