// SeeMusic-grade multi-pass concert piano shaders for `surf-visual`.
//
// Pass 1 (HDR Rgba16Float):
//   - Backdrop gradient + concert spotlight + hit-line energy beam + sustain bar
//   - Instanced falling bar/beat lines
//   - Instanced SDF rounded falling notes with velocity & active-hit illumination
//   - Instanced additive key-impact halos & upward light pillars
//   - Instanced additive sparks & bokeh embers
// Pass 2 (HDR Rgba16Float half-res): Bright-pass downsample
// Pass 3/4 (HDR Rgba16Float half-res): 9-tap separable Gaussian blur (H & V)
// Pass 5 (Rgba8Unorm output):
//   - Filmic ACES composite (scene + bloom) -> sRGB
//   - Instanced 3D-shaded 88-key concert piano keyboard on top of bloom

struct StageUniforms {
    // [width, height, hit_y, keyboard_h]
    dims: vec4<f32>,
    // [glow_intensity, bloom_strength, sustain_energy, hit_line_energy]
    fx: vec4<f32>,
    bg_top: vec4<f32>,
    bg_mid: vec4<f32>,
    bg_bottom: vec4<f32>,
    spotlight: vec4<f32>,
    hit_line_col: vec4<f32>,
    sustain_col: vec4<f32>,
    bar_col: vec4<f32>,
    beat_col: vec4<f32>,
}

@group(0) @binding(0)
var<uniform> stage: StageUniforms;

struct FullscreenOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_fullscreen(@builtin(vertex_index) idx: u32) -> FullscreenOut {
    var out: FullscreenOut;
    let x = f32((idx << 1u) & 2u);
    let y = f32(idx & 2u);
    out.uv = vec2<f32>(x, y);
    out.pos = vec4<f32>(x * 2.0 - 1.0, 1.0 - y * 2.0, 0.0, 1.0);
    return out;
}

fn px_to_ndc(p: vec2<f32>) -> vec4<f32> {
    let nx = (p.x / stage.dims.x) * 2.0 - 1.0;
    let ny = 1.0 - (p.y / stage.dims.y) * 2.0;
    return vec4<f32>(nx, ny, 0.0, 1.0);
}

fn quad_corner(vertex_index: u32) -> vec2<f32> {
    switch vertex_index {
        case 0u: { return vec2<f32>(0.0, 0.0); }
        case 1u: { return vec2<f32>(1.0, 0.0); }
        case 2u: { return vec2<f32>(0.0, 1.0); }
        case 3u: { return vec2<f32>(0.0, 1.0); }
        case 4u: { return vec2<f32>(1.0, 0.0); }
        default: { return vec2<f32>(1.0, 1.0); }
    }
}

fn aces_tonemap(x: vec3<f32>) -> vec3<f32> {
    let v = max(x, vec3<f32>(0.0));
    let a = 2.51;
    let b = 0.03;
    let c = 2.43;
    let d = 0.59;
    let e = 0.14;
    return clamp((v * (a * v + b)) / (v * (c * v + d) + e), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn linear_to_srgb_scalar(v: f32) -> f32 {
    let c = clamp(v, 0.0, 1.0);
    if c <= 0.0031308 {
        return c * 12.92;
    }
    return 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}

fn linear_to_srgb(col: vec3<f32>) -> vec3<f32> {
    return vec3<f32>(
        linear_to_srgb_scalar(col.r),
        linear_to_srgb_scalar(col.g),
        linear_to_srgb_scalar(col.b),
    );
}

fn rounded_box_sdf(p: vec2<f32>, half_size: vec2<f32>, radius: f32) -> f32 {
    let r = min(radius, min(half_size.x, half_size.y));
    let q = abs(p) - (half_size - vec2<f32>(r));
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - r;
}

// ---------------------------------------------------------------------------
// Pass 1a: Atmospheric concert-stage backdrop + hit-line aura + sustain bar
// ---------------------------------------------------------------------------
@fragment
fn fs_backdrop(in: FullscreenOut) -> @location(0) vec4<f32> {
    let px = in.uv * stage.dims.xy;
    let hit_y = stage.dims.z;
    let t_y = clamp(px.y / max(hit_y, 1.0), 0.0, 1.0);

    var col: vec3<f32>;
    if t_y < 0.55 {
        col = mix(stage.bg_top.rgb, stage.bg_mid.rgb, t_y / 0.55);
    } else {
        col = mix(stage.bg_mid.rgb, stage.bg_bottom.rgb, (t_y - 0.55) / 0.45);
    }

    // Soft overhead concert spotlight centered over the keyboard horizon.
    let dx = (in.uv.x - 0.5) * 1.65;
    let dy = (t_y - 0.92) * 1.35;
    let spot = exp(-(dx * dx * 1.4 + dy * dy * 2.2));
    let energy_boost = 1.0 + 0.55 * stage.fx.w * stage.fx.x;
    col += stage.spotlight.rgb * spot * 0.48 * energy_boost;

    // Gentle vignette at top corners for depth.
    let vx = (in.uv.x - 0.5) * 2.0;
    let vignette = clamp(1.0 - 0.24 * vx * vx - 0.16 * (1.0 - t_y) * (1.0 - t_y), 0.55, 1.0);
    col *= vignette;

    // Shimmering hit-line beam right above the keyboard.
    let dist_hit = abs(px.y - hit_y);
    let glow_mul = stage.fx.x;
    let beam_wide = exp(-dist_hit * 0.065) * (0.12 + 0.34 * stage.fx.w) * glow_mul;
    let beam_core = exp(-dist_hit * 0.72) * (0.35 + 0.75 * stage.fx.w) * max(glow_mul, 0.35);
    let edge_fade = 0.55 + 0.45 * (1.0 - pow(abs(in.uv.x - 0.5) * 2.0, 2.2));
    col += stage.hit_line_col.rgb * (beam_wide + beam_core) * edge_fade;

    // CC 64 sustain pedal horizon ribbon when pedal is held down.
    if stage.fx.z > 0.01 && px.y <= hit_y {
        let sust_band = exp(-dist_hit * 0.032) * stage.fx.z * 0.26 * glow_mul;
        col += stage.sustain_col.rgb * sust_band * edge_fade;
    }

    return vec4<f32>(col, 1.0);
}

// ---------------------------------------------------------------------------
// Pass 1b: Falling bar / beat grid lines
// ---------------------------------------------------------------------------
struct BeatOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
}

@vertex
fn vs_beat(
    @builtin(vertex_index) v_idx: u32,
    @location(0) line_info: vec4<f32>, // [y, thickness, is_bar, _]
) -> BeatOut {
    let corner = quad_corner(v_idx);
    let y = line_info.x;
    let h = line_info.y;
    let p = vec2<f32>(corner.x * stage.dims.x, y - h * 0.5 + corner.y * h);
    var out: BeatOut;
    out.pos = px_to_ndc(p);
    let c = select(stage.beat_col, stage.bar_col, line_info.z > 0.5);
    // Fade lines softly near the very top edge.
    let top_fade = clamp(y / (stage.dims.z * 0.18), 0.0, 1.0);
    out.color = vec4<f32>(c.rgb, c.a * top_fade);
    return out;
}

@fragment
fn fs_beat(in: BeatOut) -> @location(0) vec4<f32> {
    return in.color;
}

// ---------------------------------------------------------------------------
// Pass 1c: Instanced SDF rounded falling notes
// ---------------------------------------------------------------------------
struct NoteOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local_px: vec2<f32>,
    @location(1) size_px: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) params: vec4<f32>, // [vel_norm, active_hit, is_black, radius]
    @location(4) screen_y: f32,
}

@vertex
fn vs_note(
    @builtin(vertex_index) v_idx: u32,
    @location(0) rect: vec4<f32>,
    @location(1) color: vec4<f32>,
    @location(2) params: vec4<f32>,
) -> NoteOut {
    let corner = quad_corner(v_idx);
    // 1.5px AA margin around the rounded box.
    let pad = 1.5;
    let local = corner * (rect.zw + vec2<f32>(pad * 2.0)) - vec2<f32>(pad);
    let world = rect.xy + local;
    var out: NoteOut;
    out.pos = px_to_ndc(world);
    out.local_px = local - rect.zw * 0.5;
    out.size_px = rect.zw;
    out.color = color;
    out.params = params;
    out.screen_y = world.y;
    return out;
}

@fragment
fn fs_note(in: NoteOut) -> @location(0) vec4<f32> {
    let half_sz = in.size_px * 0.5;
    let d = rounded_box_sdf(in.local_px, half_sz, in.params.w);
    let alpha = clamp(0.5 - d, 0.0, 1.0) * in.color.a;
    if alpha <= 0.002 {
        discard;
    }

    let uv = clamp((in.local_px + half_sz) / max(in.size_px, vec2<f32>(1.0)), vec2<f32>(0.0), vec2<f32>(1.0));
    let vel = in.params.x;
    let active_hit = in.params.y;
    let is_black = in.params.z;

    // Horizontal cylindrical glossy highlight across the note pill.
    let center_shine = exp(-pow((uv.x - 0.38) * 2.7, 2.0));
    let edge_darken = mix(0.76, 1.12, center_shine);
    let vert_grad = mix(0.84, 1.14, uv.y);

    var base = in.color.rgb * edge_darken * vert_grad;
    // Velocity lifts luminance and warmth.
    base *= mix(0.68, 1.24, vel);
    if is_black > 0.5 {
        base *= 0.92;
    }

    // Crisp luminous inner rim right inside the SDF border.
    let rim = smoothstep(-2.4, -0.5, d) * (1.0 - smoothstep(-0.5, 0.3, d));
    base += (in.color.rgb * 0.65 + vec3<f32>(0.35)) * rim * 0.45;

    // Active hit illumination: bottom tip glows white-hot into HDR bloom!
    if active_hit > 0.01 {
        let hit_dist = abs(stage.dims.z - in.screen_y);
        let tip_glow = exp(-hit_dist * 0.022) * active_hit;
        let boost = 1.0 + active_hit * 0.42 + tip_glow * 1.15;
        base = mix(base * boost, vec3<f32>(1.55, 1.48, 1.38), tip_glow * 0.48);
    }

    // Soft fade at the top horizon so incoming notes appear smoothly.
    let top_fade = smoothstep(0.0, stage.dims.z * 0.08, in.screen_y);
    return vec4<f32>(base, alpha * (0.25 + 0.75 * top_fade));
}

// ---------------------------------------------------------------------------
// Pass 1d: Instanced additive key-impact halos & vertical energy pillars
// ---------------------------------------------------------------------------
struct GlowOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local: vec2<f32>, // [-1, 1]
    @location(1) color: vec4<f32>,
    @location(2) params: vec4<f32>,
    @location(3) screen_y: f32,
}

@vertex
fn vs_glow(
    @builtin(vertex_index) v_idx: u32,
    @location(0) center_size: vec4<f32>, // [cx, cy, rx, ry]
    @location(1) color: vec4<f32>,
    @location(2) params: vec4<f32>,
) -> GlowOut {
    let corner = quad_corner(v_idx);
    let local = corner * 2.0 - vec2<f32>(1.0);
    let world = center_size.xy + local * center_size.zw;
    var out: GlowOut;
    out.pos = px_to_ndc(world);
    out.local = local;
    out.color = color;
    out.params = params;
    out.screen_y = world.y;
    return out;
}

@fragment
fn fs_glow(in: GlowOut) -> @location(0) vec4<f32> {
    // Keep upward pillars strictly above the keyboard hit line.
    if in.params.z > 0.5 && in.screen_y > stage.dims.z + 2.0 {
        discard;
    }
    var g: f32;
    if in.params.z > 0.5 {
        // Vertical pillar: narrow horizontal Gaussian * smooth vertical decay.
        let gx = exp(-in.local.x * in.local.x * 4.5);
        let gy = pow(clamp((in.local.y + 1.0) * 0.5, 0.0, 1.0), 1.45) * (1.0 - smoothstep(0.82, 1.0, in.local.y));
        g = gx * gy;
    } else {
        let r2 = dot(in.local, in.local);
        if r2 >= 1.0 {
            discard;
        }
        let soft = exp(-r2 * (2.6 + in.params.x));
        let core = exp(-r2 * 14.0) * in.params.y;
        let edge = 1.0 - smoothstep(0.65, 1.0, sqrt(r2));
        g = (soft + core) * edge;
    }
    let rgb = in.color.rgb * (in.color.a * g);
    return vec4<f32>(rgb, 1.0);
}

// ---------------------------------------------------------------------------
// Pass 1e: Instanced additive particles (star sparks & soft bokeh orbs)
// ---------------------------------------------------------------------------
struct ParticleOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) kind: f32,
}

@vertex
fn vs_particle(
    @builtin(vertex_index) v_idx: u32,
    @location(0) pos_size: vec4<f32>, // [x, y, radius, stretch]
    @location(1) color: vec4<f32>,
    @location(2) params: vec4<f32>,   // [kind, vx, vy, life]
) -> ParticleOut {
    let corner = quad_corner(v_idx);
    let local = corner * 2.0 - vec2<f32>(1.0);
    let r = pos_size.z * 2.4;
    let stretch = pos_size.w;

    // Align stretched spark quad along velocity vector.
    let v = params.yz;
    let speed = length(v);
    var dir = vec2<f32>(0.0, -1.0);
    if speed > 1.0 {
        dir = v / speed;
    }
    let perp = vec2<f32>(-dir.y, dir.x);
    let offset = perp * (local.x * r) + dir * (local.y * r * stretch);
    let world = pos_size.xy + offset;

    var out: ParticleOut;
    out.pos = px_to_ndc(world);
    out.local = local;
    out.color = color;
    out.kind = params.x;
    return out;
}

@fragment
fn fs_particle(in: ParticleOut) -> @location(0) vec4<f32> {
    let r2 = dot(in.local, in.local);
    if r2 >= 1.0 {
        discard;
    }
    var intensity: f32;
    if in.kind < 0.5 {
        // Crisp luminous spark with subtle 4-point star flare.
        let core = exp(-r2 * 10.5);
        let star = exp(-abs(in.local.x) * 9.0) * exp(-abs(in.local.y) * 2.5) * 0.45
                 + exp(-abs(in.local.y) * 9.0) * exp(-abs(in.local.x) * 2.5) * 0.25;
        let edge = 1.0 - smoothstep(0.6, 1.0, sqrt(r2));
        intensity = (core * 1.45 + star) * edge;
    } else {
        // Soft bokeh ember disc with subtle glowing ring.
        let r = sqrt(r2);
        let fill_glow = exp(-r2 * 2.8) * 0.72;
        let ring = exp(-pow((r - 0.58) * 5.5, 2.0)) * 0.28;
        let edge = 1.0 - smoothstep(0.75, 1.0, r);
        intensity = (fill_glow + ring) * edge;
    }
    let rgb = in.color.rgb * (in.color.a * intensity);
    return vec4<f32>(rgb, 1.0);
}

// ---------------------------------------------------------------------------
// Pass 2: Half-res Bloom bright-pass extract
// ---------------------------------------------------------------------------
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_sampler: sampler;

@fragment
fn fs_bloom_extract(in: FullscreenOut) -> @location(0) vec4<f32> {
    let dims = vec2<f32>(textureDimensions(src_tex));
    let texel = 1.0 / max(dims, vec2<f32>(1.0));
    // 4-tap box downsample to prevent shimmer on thin sparks.
    let c0 = textureSample(src_tex, src_sampler, in.uv + texel * vec2<f32>(-0.5, -0.5)).rgb;
    let c1 = textureSample(src_tex, src_sampler, in.uv + texel * vec2<f32>( 0.5, -0.5)).rgb;
    let c2 = textureSample(src_tex, src_sampler, in.uv + texel * vec2<f32>(-0.5,  0.5)).rgb;
    let c3 = textureSample(src_tex, src_sampler, in.uv + texel * vec2<f32>( 0.5,  0.5)).rgb;
    let c = (c0 + c1 + c2 + c3) * 0.25;

    let lum = dot(c, vec3<f32>(0.2126, 0.7152, 0.0722));
    let threshold = 0.52;
    let knee = 0.35;
    let soft = clamp(lum - threshold + knee, 0.0, 2.0 * knee);
    let contrib = max(lum - threshold, (soft * soft) / (4.0 * knee + 1e-4)) / max(lum, 1e-4);
    return vec4<f32>(c * contrib, 1.0);
}

// ---------------------------------------------------------------------------
// Pass 3 & 4: 9-tap separable Gaussian blur
// ---------------------------------------------------------------------------
struct BlurUniforms {
    // [dx, dy, 0, 0] in UV texel units
    dir: vec4<f32>,
}

@group(0) @binding(0) var blur_tex: texture_2d<f32>;
@group(0) @binding(1) var blur_sampler: sampler;
@group(0) @binding(2) var<uniform> blur: BlurUniforms;

@fragment
fn fs_bloom_blur(in: FullscreenOut) -> @location(0) vec4<f32> {
    let d = blur.dir.xy;
    var acc = textureSample(blur_tex, blur_sampler, in.uv).rgb * 0.227027;
    acc += textureSample(blur_tex, blur_sampler, in.uv + d * 1.384615).rgb * 0.316216;
    acc += textureSample(blur_tex, blur_sampler, in.uv - d * 1.384615).rgb * 0.316216;
    acc += textureSample(blur_tex, blur_sampler, in.uv + d * 3.230769).rgb * 0.070270;
    acc += textureSample(blur_tex, blur_sampler, in.uv - d * 3.230769).rgb * 0.070270;
    return vec4<f32>(acc, 1.0);
}

// ---------------------------------------------------------------------------
// Pass 5a: Filmic ACES composite (scene + bloom -> sRGB output)
// ---------------------------------------------------------------------------
struct CompositeUniforms {
    // [bloom_strength, exposure, 0, 0]
    params: vec4<f32>,
}

@group(0) @binding(0) var comp_scene_tex: texture_2d<f32>;
@group(0) @binding(1) var comp_bloom_tex: texture_2d<f32>;
@group(0) @binding(2) var comp_sampler: sampler;
@group(0) @binding(3) var<uniform> comp: CompositeUniforms;

@fragment
fn fs_composite(in: FullscreenOut) -> @location(0) vec4<f32> {
    let scene_col = textureSample(comp_scene_tex, comp_sampler, in.uv).rgb;
    let bloom_col = textureSample(comp_bloom_tex, comp_sampler, in.uv).rgb;
    let hdr = (scene_col + bloom_col * comp.params.x) * comp.params.y;
    let mapped = aces_tonemap(hdr);
    return vec4<f32>(linear_to_srgb(mapped), 1.0);
}

// ---------------------------------------------------------------------------
// Pass 5b: Crisp 3D-shaded 88-key concert piano keyboard (in sRGB output)
// ---------------------------------------------------------------------------
struct KeyOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) local_px: vec2<f32>,
    @location(1) size_px: vec2<f32>,
    @location(2) color: vec4<f32>,
    @location(3) params: vec4<f32>, // [pressed, sustained, is_black, radius]
}

@vertex
fn vs_key(
    @builtin(vertex_index) v_idx: u32,
    @location(0) rect: vec4<f32>,
    @location(1) color: vec4<f32>,
    @location(2) params: vec4<f32>,
) -> KeyOut {
    let corner = quad_corner(v_idx);
    let local = corner * rect.zw;
    let world = rect.xy + local;
    var out: KeyOut;
    out.pos = px_to_ndc(world);
    out.local_px = local - rect.zw * 0.5;
    out.size_px = rect.zw;
    out.color = color;
    out.params = params;
    return out;
}

@fragment
fn fs_key(in: KeyOut) -> @location(0) vec4<f32> {
    let half_sz = in.size_px * 0.5;
    let uv = clamp((in.local_px + half_sz) / max(in.size_px, vec2<f32>(1.0)), vec2<f32>(0.0), vec2<f32>(1.0));
    let pressed = in.params.x;
    let sustained = in.params.y;
    let is_black = in.params.z;

    // Round only the bottom corners of piano keys.
    var p = in.local_px;
    let r = select(0.0, in.params.w, p.y > 0.0);
    let d = rounded_box_sdf(p, half_sz, r);
    let alpha = clamp(0.5 - d, 0.0, 1.0);
    if alpha <= 0.002 {
        discard;
    }

    var col: vec3<f32>;
    if is_black < 0.5 {
        // Ivory white key with subtle vertical lighting, top fallboard shadow,
        // and a narrow concert-grand crimson felt strip along the top edge.
        let top_shadow = smoothstep(0.0, 0.11, uv.y);
        let bottom_lip = 1.0 - 0.14 * smoothstep(0.88, 1.0, uv.y);
        var ivory = vec3<f32>(0.93, 0.93, 0.95) * (0.76 + 0.24 * top_shadow) * bottom_lip;
        let edge_shade = 1.0 - 0.06 * pow(abs(uv.x - 0.5) * 2.0, 3.0);
        ivory *= edge_shade;
        let felt = 1.0 - smoothstep(0.015, 0.032, uv.y);
        ivory = mix(ivory, vec3<f32>(0.36, 0.04, 0.06), felt * 0.85);

        if pressed > 0.01 {
            // Luminous colored glow cascading from the hit line down the depressed key.
            let tint_grad = mix(0.95, 0.52, uv.y);
            let active_col = mix(in.color.rgb, vec3<f32>(1.0, 0.99, 0.96), 0.18 * (1.0 - uv.y));
            ivory = mix(ivory, active_col, pressed * tint_grad);
        } else if sustained > 0.01 {
            let tint_grad = mix(0.68, 0.22, uv.y);
            ivory = mix(ivory, in.color.rgb, sustained * tint_grad);
        }
        col = ivory;
    } else {
        // Glossy beveled ebony black key.
        let bevel_x = 1.0 - smoothstep(0.70, 1.0, abs(uv.x - 0.5) * 2.0);
        let bottom_bevel = smoothstep(0.86, 0.98, uv.y);
        var ebony = mix(vec3<f32>(0.045, 0.050, 0.065), vec3<f32>(0.13, 0.14, 0.17), bevel_x * (0.55 + 0.45 * (1.0 - uv.y)));
        ebony += vec3<f32>(0.07, 0.075, 0.09) * bottom_bevel * bevel_x;

        if pressed > 0.01 {
            let glow_grad = mix(0.96, 0.58, uv.y);
            let lit = mix(in.color.rgb * 0.85, vec3<f32>(1.0, 0.98, 0.94), 0.22 * (1.0 - uv.y));
            ebony = mix(ebony, lit, pressed * glow_grad);
        } else if sustained > 0.01 {
            let glow_grad = mix(0.62, 0.22, uv.y);
            ebony = mix(ebony, in.color.rgb * 0.78, sustained * glow_grad);
        }
        col = ebony;
    }

    return vec4<f32>(clamp(col, vec3<f32>(0.0), vec3<f32>(1.0)), alpha);
}
