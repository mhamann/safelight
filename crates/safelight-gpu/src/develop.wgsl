// Safelight's develop pipeline on the GPU: a line-by-line port of
// `safelight_pipeline::develop::RenderPlan::pixel`. Golden tests hold the two within
// one 8-bit level; change both together.

struct Plan {
    // Camera → linear Rec.2020 (exposure folded in), as rows.
    cam0: vec4f,
    cam1: vec4f,
    cam2: vec4f,
    // Linear Rec.2020 → linear sRGB (saturation folded in), as rows.
    out0: vec4f,
    out1: vec4f,
    out2: vec4f,
    // xyz: white balance multipliers; w: linear value where the shoulder reaches white.
    wb_white: vec4f,
    // xyz: Rec.2020 luminance weights; w: vibrance (−1…1).
    luma_vibrance: vec4f,
    // x: shoulder knee; y: last LUT index; z: 1 = blend highlights, 0 = clip.
    misc: vec4f,
    // Local highlights/shadows (process version 2). xyz: camera → guide luminance;
    // w: log2 of the exposure gain.
    local_luma: vec4f,
    // x: shadows EV at full weight; y: highlights EV; z: 1 = on; w: clarity.
    local_amount: vec4f,
    // Pixel → guide coordinates: (x + 0.5) * xy + zw.
    guide_map: vec4f,
    // Camera profile (`ProfilePlan`): balanced camera RGB → linear ProPhoto, rows...
    cam_pp0: vec4f,
    cam_pp1: vec4f,
    cam_pp2: vec4f,
    // ...and linear ProPhoto → working (exposure folded in), rows.
    pp_work0: vec4f,
    pp_work1: vec4f,
    pp_work2: vec4f,
    // Hue/sat and look tables: hue, sat, val divisions; w: 1 = on, 2 = on with the
    // value axis sRGB-encoded.
    hue_sat_dims: vec4f,
    look_dims: vec4f,
    // A profile look's table (Adobe Color...), after the profile's.
    preset_look_dims: vec4f,
    // x: 1 = a profile is in use; y: 1 = the color mixer is on.
    profile_on: vec4f,
    // Color mixer per band (red, orange, yellow, green, aqua, blue, purple, magenta):
    // hue shift (degrees), saturation − 1, luminance EV.
    hsl: array<vec4f, 8>,
    // Dehaze: xyz the haze color (camera RGB), w the amount (−1…1)...
    // Color grading: shadows, midtones, highlights, global (tint a, b, EV), then
    // the ranges (shadows end, highlights start, half-width, on).
    grade: array<vec4f, 5>,
    dehaze: vec4f,
    // ...xyz camera → guide luminance, w: 1 = on.
    dehaze_luma: vec4f,
    // Masks (`masks::MaskFrame`): pixel → display position (long-edge units) rows,
    // with the display's width / height in w.
    frame0: vec4f,
    frame1: vec4f,
    // The crop (`Crop`): edges in the rotated frame (fractions), then sin and cos of
    // the straighten angle and z: 1 = cropped. Only the histogram uses it.
    crop: vec4f,
    crop_rot: vec4f,
    // x: how many masks.
    mask_count: vec4f,
    // Per mask, 4 vec4s: [kind (0 linear, 1 radial), invert, feather, angle°],
    // [geometry], [exposure, contrast, temperature, tint], [saturation, …].
    masks: array<vec4f, 40>,
    // A creative look's RGB table (`RgbTablePlan`): linear sRGB → the table's
    // primaries, rows, and back...
    rgb_to0: vec4f,
    rgb_to1: vec4f,
    rgb_to2: vec4f,
    rgb_from0: vec4f,
    rgb_from1: vec4f,
    rgb_from2: vec4f,
    // ...x: divisions (0 = off); y: encoding; z: 1 = gamut extend; w: amount.
    rgb_params: vec4f,
}

@group(0) @binding(0) var<uniform> plan: Plan;
@group(0) @binding(1) var scene: texture_2d<f32>;
@group(0) @binding(2) var lut: texture_2d<f32>;
// Guided-filter coefficients (a, b) for the base layer: base = a * log2(Y) + b.
@group(0) @binding(4) var guide: texture_2d<f32>;
// Profile tables: texel (hue, val * sat_divisions + sat) = (hue shift°, sat scale, val scale).
@group(0) @binding(5) var hue_sat_table: texture_2d<f32>;
@group(0) @binding(6) var look_table: texture_2d<f32>;
@group(0) @binding(8) var preset_look_table: texture_2d<f32>;
// The RGB table: texel (b, r * divisions + g).
@group(0) @binding(9) var rgb_table: texture_2d<f32>;
// Brush masks' alpha maps, one layer per mask slot (`masks::Alpha`).
@group(0) @binding(7) var alphas: texture_2d_array<f32>;

// One triangle covering the viewport.
@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let uv = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4f(uv * 2.0 - 1.0, 0.0, 1.0);
}

fn rows(r0: vec4f, r1: vec4f, r2: vec4f, v: vec3f) -> vec3f {
    return vec3f(dot(r0.xyz, v), dot(r1.xyz, v), dot(r2.xyz, v));
}

const SQRT3: f32 = 1.7320508;

fn opponent(c: vec3f) -> vec3f {
    return vec3f(c.r + c.g + c.b, SQRT3 * (c.r - c.g), 2.0 * c.b - c.r - c.g);
}

// dcraw `-H 2`: lightness from the unclipped pixel, chroma limited to the clipped one.
fn blend_highlight(unclipped: vec3f, clipped: vec3f) -> vec3f {
    let u = opponent(unclipped);
    let c = opponent(clipped);
    let chroma_u = u.y * u.y + u.z * u.z;
    var ratio = 0.0;
    if (chroma_u > 1e-12) {
        ratio = sqrt((c.y * c.y + c.z * c.z) / chroma_u);
    }
    let l = u.x;
    let a = u.y * ratio;
    let b = u.z * ratio;
    let blue = (l + b) / 3.0;
    let red_plus_green = l - blue;
    let red_minus_green = a / SQRT3;
    return vec3f(
        (red_plus_green + red_minus_green) / 2.0,
        (red_plus_green - red_minus_green) / 2.0,
        blue,
    );
}

fn apply_vibrance(w: vec3f, vibrance: f32) -> vec3f {
    let mx = max(w.r, max(w.g, w.b));
    if (vibrance == 0.0 || mx <= 1e-6) {
        return w;
    }
    let mn = max(min(w.r, min(w.g, w.b)), 0.0);
    let chroma = clamp((mx - mn) / mx, 0.0, 1.0);
    let factor = 1.0 + 0.8 * vibrance * (1.0 - chroma) * (1.0 - chroma);
    let y = dot(plan.luma_vibrance.xyz, w);
    return vec3f(y) + factor * (w - vec3f(y));
}

fn shoulder(x_in: f32, white: f32) -> f32 {
    let x = max(x_in, 0.0);
    let k = plan.misc.x;
    if (x <= k) {
        return x;
    }
    if (white <= 1.0) {
        return min(x, 1.0);
    }
    let t = min((x - k) / (white - k), 1.0);
    if (t >= 1.0) {
        return 1.0; // pow(0, p) is undefined in WGSL
    }
    let p = (white - k) / (1.0 - k);
    return k + (1.0 - k) * (1.0 - pow(1.0 - t, p));
}

// Channel `c` of the per-channel tone LUT (tone curve, contrast, point curves).
fn lut_lookup(x: f32, c: u32) -> f32 {
    let last = plan.misc.y;
    let pos = clamp(x, 0.0, 1.0) * last;
    let i = u32(pos);
    let j = min(i + 1u, u32(last));
    let t = pos - f32(i);
    let a = textureLoad(lut, vec2u(i, 0u), 0)[c];
    let b = textureLoad(lut, vec2u(j, 0u), 0)[c];
    return a + (b - a) * t;
}

const BAND_HUES = array<f32, 9>(0.0, 30.0, 60.0, 120.0, 180.0, 240.0, 270.0, 300.0, 360.0);

// `adjust::apply_hsl`.
fn apply_hsl(rgb: vec3f) -> vec3f {
    let hsv = rgb_to_hsv(max(rgb, vec3f(0.0)));
    if (hsv.y <= 0.0 || hsv.z <= 0.0) {
        return rgb;
    }
    let deg = hsv.x * 60.0;
    let h = deg - floor(deg / 360.0) * 360.0;
    var a = 0u;
    var t = 0.0;
    for (var i = 0u; i < 8u; i++) {
        if (h >= BAND_HUES[i] && h < BAND_HUES[i + 1u]) {
            a = i;
            t = (h - BAND_HUES[i]) / (BAND_HUES[i + 1u] - BAND_HUES[i]);
        }
    }
    let b = (a + 1u) % 8u;
    let m = plan.hsl[a].xyz * (1.0 - t) + plan.hsl[b].xyz * t;
    let hue = hsv.x + m.x / 60.0;
    let sat = clamp(hsv.y * (1.0 + m.y), 0.0, 1.0);
    let val = hsv.z * exp2(m.z * hsv.y);
    return hsv_to_rgb(vec3f(hue, sat, val));
}

fn srgb_encode(x: f32) -> f32 {
    if (x <= 0.0031308) {
        return 12.92 * x;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

fn srgb_decode(x: f32) -> f32 {
    if (x <= 0.04045) {
        return x / 12.92;
    }
    return pow((x + 0.055) / 1.055, 2.4);
}

// `look::table_encode` / `table_decode`.
fn table_encode(gamma: u32, x_in: f32) -> f32 {
    let x = max(x_in, 0.0);
    switch gamma {
        case 1u: { return srgb_encode(x); }
        case 2u: { return pow(x, 1.0 / 1.8); }
        case 3u: { return pow(x, 1.0 / 2.2); }
        case 4u: {
            if (x < 0.01805397) {
                return 4.5 * x;
            }
            return 1.0992968 * pow(x, 0.45) - 0.0992968;
        }
        default: { return x; }
    }
}

fn table_decode(gamma: u32, x_in: f32) -> f32 {
    let x = max(x_in, 0.0);
    switch gamma {
        case 1u: { return srgb_decode(x); }
        case 2u: { return pow(x, 1.8); }
        case 3u: { return pow(x, 2.2); }
        case 4u: {
            if (x < 0.08124287) {
                return x / 4.5;
            }
            return pow((x + 0.0992968) / 1.0992968, 1.0 / 0.45);
        }
        default: { return x; }
    }
}

fn rgb_entry(n: u32, r: u32, g: u32, b: u32) -> vec3f {
    return textureLoad(rgb_table, vec2u(b, r * n + g), 0).rgb;
}

// `RgbTablePlan::apply` on display-encoded sRGB.
fn apply_rgb_table(encoded: vec3f) -> vec3f {
    let n = u32(plan.rgb_params.x);
    let gamma = u32(plan.rgb_params.y);
    let linear = vec3f(srgb_decode(encoded.r), srgb_decode(encoded.g), srgb_decode(encoded.b));
    let ours = rows(plan.rgb_to0, plan.rgb_to1, plan.rgb_to2, linear);
    let clipped = clamp(ours, vec3f(0.0), vec3f(1.0));
    let enc = vec3f(
        table_encode(gamma, clipped.r),
        table_encode(gamma, clipped.g),
        table_encode(gamma, clipped.b),
    );
    let last = f32(n - 1u);
    let pos = enc * last;
    let i = min(vec3u(pos), vec3u(n - 2u));
    let t = pos - vec3f(i);
    let c00 = mix(rgb_entry(n, i.x, i.y, i.z), rgb_entry(n, i.x, i.y, i.z + 1u), t.z);
    let c01 = mix(rgb_entry(n, i.x, i.y + 1u, i.z), rgb_entry(n, i.x, i.y + 1u, i.z + 1u), t.z);
    let c10 = mix(rgb_entry(n, i.x + 1u, i.y, i.z), rgb_entry(n, i.x + 1u, i.y, i.z + 1u), t.z);
    let c11 = mix(rgb_entry(n, i.x + 1u, i.y + 1u, i.z), rgb_entry(n, i.x + 1u, i.y + 1u, i.z + 1u), t.z);
    let looked = mix(mix(c00, c01, t.y), mix(c10, c11, t.y), t.x);
    var out = vec3f(
        table_decode(gamma, looked.r),
        table_decode(gamma, looked.g),
        table_decode(gamma, looked.b),
    );
    if (plan.rgb_params.z > 0.5) {
        out += ours - clipped;
    }
    let back = clamp(rows(plan.rgb_from0, plan.rgb_from1, plan.rgb_from2, out), vec3f(0.0), vec3f(1.0));
    let shown = vec3f(srgb_encode(back.r), srgb_encode(back.g), srgb_encode(back.b));
    return clamp(encoded + (shown - encoded) * plan.rgb_params.w, vec3f(0.0), vec3f(1.0));
}

// Bilinear lookup of the guide, clamped at the borders (`ToneGuide::sample`).
fn guide_sample(pixel: vec2u) -> vec4f {
    let size = textureDimensions(guide);
    let g = (vec2f(pixel) + 0.5) * plan.guide_map.xy + plan.guide_map.zw;
    let p = clamp(g, vec2f(0.0), vec2f(size - 1u));
    let p0 = vec2u(p);
    let p1 = min(p0 + 1u, size - 1u);
    let t = p - vec2f(p0);
    let top = mix(textureLoad(guide, p0, 0), textureLoad(guide, vec2u(p1.x, p0.y), 0), t.x);
    let bottom = mix(textureLoad(guide, vec2u(p0.x, p1.y), 0), textureLoad(guide, p1, 0), t.x);
    return mix(top, bottom, t.y);
}

fn smoothstep_(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    return t * t * (3.0 - 2.0 * t);
}

// `RenderPlan::local_gain`: scale by the neighborhood's brightness.
fn local_gain(cam: vec3f, pixel: vec2u) -> f32 {
    if (plan.local_amount.z < 0.5) {
        return 1.0;
    }
    let ab = guide_sample(pixel).xy;
    let y = dot(plan.local_luma.xyz, cam);
    var l = -20.0;
    if (y > 0.0) {
        l = max(log2(y), -20.0);
    }
    let base0 = ab.x * l + ab.y;
    let base = base0 + plan.local_luma.w;
    let t = clamp(srgb_encode(shoulder(exp2(base), plan.wb_white.w)), 0.0, 1.0);
    let shadows = 1.0 - smoothstep_(0.05, 0.6, t);
    let highlights = smoothstep_(0.4, 0.95, t);
    // Clarity: local detail (pixel vs neighborhood, EV), weighted to mid-tones.
    let detail = clamp(l - base0, -2.0, 2.0);
    let mid = 1.0 - (2.0 * t - 1.0) * (2.0 * t - 1.0);
    return exp2(plan.local_amount.x * shadows + plan.local_amount.y * highlights
        + plan.local_amount.w * detail * mid);
}

// ---- Camera profiles (`safelight_pipeline::dcp`) ----

fn rgb_to_hsv(c: vec3f) -> vec3f {
    let mx = max(c.r, max(c.g, c.b));
    let mn = min(c.r, min(c.g, c.b));
    let gap = mx - mn;
    if (gap <= 0.0 || mx <= 0.0) {
        return vec3f(0.0, 0.0, mx);
    }
    var h = 0.0;
    if (c.r == mx) {
        h = (c.g - c.b) / gap;
    } else if (c.g == mx) {
        h = 2.0 + (c.b - c.r) / gap;
    } else {
        h = 4.0 + (c.r - c.g) / gap;
    }
    if (h < 0.0) {
        h += 6.0;
    }
    return vec3f(h, gap / mx, mx);
}

fn hsv_to_rgb(hsv: vec3f) -> vec3f {
    let s = hsv.y;
    let v = hsv.z;
    if (s <= 0.0) {
        return vec3f(v);
    }
    var h = hsv.x - floor(hsv.x / 6.0) * 6.0;
    let i = min(i32(h), 5);
    let f = h - f32(i);
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    switch i {
        case 0: { return vec3f(v, t, p); }
        case 1: { return vec3f(q, v, p); }
        case 2: { return vec3f(p, v, t); }
        case 3: { return vec3f(p, q, v); }
        case 4: { return vec3f(t, p, v); }
        default: { return vec3f(v, p, q); }
    }
}

fn table_entry(table: texture_2d<f32>, dims: vec4f, v: u32, h: u32, s: u32) -> vec3f {
    return textureLoad(table, vec2u(h, v * u32(dims.y) + s), 0).rgb;
}

// `HsvTable::apply`.
fn apply_table(table: texture_2d<f32>, dims: vec4f, rgb: vec3f) -> vec3f {
    let hsv = rgb_to_hsv(max(rgb, vec3f(0.0)));
    let hue_div = u32(dims.x);
    let sat_div = u32(dims.y);
    let val_div = u32(dims.z);
    var hue_scale = 0.0;
    if (hue_div >= 2u) {
        hue_scale = f32(hue_div) / 6.0;
    }
    let h_scaled = hsv.x * hue_scale;
    let s_scaled = hsv.y * f32(sat_div - 1u);
    var h0 = u32(h_scaled);
    let s0 = min(u32(s_scaled), sat_div - 2u);
    var h1 = h0 + 1u;
    if (h0 >= hue_div - 1u) {
        h0 = hue_div - 1u;
        h1 = 0u;
    }
    let hf = h_scaled - f32(h0);
    let sf = s_scaled - f32(s0);
    var v0 = 0u;
    var v1 = 0u;
    var vf = 0.0;
    // sRGB-encoded tables index (and scale) value encoded.
    let encoded = dims.w > 1.5;
    var v_index = min(hsv.z, 1.0);
    if (encoded) {
        v_index = srgb_encode(v_index);
    }
    if (val_div >= 2u) {
        let v_scaled = v_index * f32(val_div - 1u);
        v0 = min(u32(v_scaled), val_div - 2u);
        v1 = v0 + 1u;
        vf = v_scaled - f32(v0);
    }
    let lo0 = mix(table_entry(table, dims, v0, h0, s0), table_entry(table, dims, v0, h1, s0), hf);
    let hi0 = mix(table_entry(table, dims, v0, h0, s0 + 1u), table_entry(table, dims, v0, h1, s0 + 1u), hf);
    var e = mix(lo0, hi0, sf);
    if (v1 != v0) {
        let lo1 = mix(table_entry(table, dims, v1, h0, s0), table_entry(table, dims, v1, h1, s0), hf);
        let hi1 = mix(table_entry(table, dims, v1, h0, s0 + 1u), table_entry(table, dims, v1, h1, s0 + 1u), hf);
        e = mix(e, mix(lo1, hi1, sf), vf);
    }
    let h = hsv.x + e.x * (6.0 / 360.0);
    let s = min(hsv.y * e.y, 1.0);
    var v = hsv.z * e.z;
    if (encoded) {
        if (hsv.z <= 1.0) {
            v = srgb_decode(clamp(v_index * e.z, 0.0, 1.0));
        } else {
            v = hsv.z * srgb_decode(min(e.z, 1.0));
        }
    }
    return hsv_to_rgb(vec3f(h, s, v));
}

// Balanced camera RGB → working (exposure applied), through the profile if any.
fn to_working(balanced: vec3f) -> vec3f {
    if (plan.profile_on.x < 0.5) {
        return rows(plan.cam0, plan.cam1, plan.cam2, balanced);
    }
    var pp = rows(plan.cam_pp0, plan.cam_pp1, plan.cam_pp2, balanced);
    if (plan.hue_sat_dims.w > 0.5) {
        pp = apply_table(hue_sat_table, plan.hue_sat_dims, pp);
    }
    if (plan.look_dims.w > 0.5) {
        pp = apply_table(look_table, plan.look_dims, pp);
    }
    if (plan.preset_look_dims.w > 0.5) {
        pp = apply_table(preset_look_table, plan.preset_look_dims, pp);
    }
    return rows(plan.pp_work0, plan.pp_work1, plan.pp_work2, pp);
}

// `masks::Mask::weight`.
fn mask_weight(i: u32, p: vec2f, size: vec2f) -> f32 {
    let a = plan.masks[i * 5u];
    let g = plan.masks[i * 5u + 1u];
    var w = 0.0;
    if (a.x > 1.5) {
        // Brush: bilinear lookup in this mask's alpha map (`Alpha::sample`).
        let dims = plan.mask_count.yz;
        let xy = clamp(p / size * dims - 0.5, vec2f(0.0), dims - 1.0);
        let p0 = vec2u(xy);
        let p1 = min(p0 + 1u, vec2u(dims) - 1u);
        let t = xy - vec2f(p0);
        let top = mix(textureLoad(alphas, p0, i, 0).r, textureLoad(alphas, vec2u(p1.x, p0.y), i, 0).r, t.x);
        let bottom = mix(textureLoad(alphas, vec2u(p0.x, p1.y), i, 0).r, textureLoad(alphas, p1, i, 0).r, t.x);
        w = mix(top, bottom, t.y);
    } else if (a.x < 0.5) {
        let s = g.xy * size;
        let e = g.zw * size;
        let d = e - s;
        let len2 = dot(d, d);
        if (len2 > 1e-12) {
            let t = clamp(dot(p - s, d) / len2, 0.0, 1.0);
            w = 1.0 - t * t * (3.0 - 2.0 * t);
        }
    } else {
        let c = g.xy * size;
        let ang = radians(a.w);
        let sn = sin(ang);
        let co = cos(ang);
        let dd = p - c;
        let u = dd.x * co + dd.y * sn;
        let v = -dd.x * sn + dd.y * co;
        let uu = u / max(g.z, 1e-4);
        let vv = v / max(g.w, 1e-4);
        let r = sqrt(uu * uu + vv * vv);
        let f = clamp(a.z, 0.001, 1.0);
        let t = clamp((r - (1.0 - f)) / f, 0.0, 1.0);
        w = 1.0 - t * t * (3.0 - 2.0 * t);
    }
    if (a.y > 0.5) {
        w = 1.0 - w;
    }
    return w;
}

// Luminance-keeping tint toward a hue (`masks::cast_color`), by a chroma vector.
fn apply_cast(c: vec3f, ab: vec2f) -> vec3f {
    let strength = min(length(ab), 1.0);
    if (strength <= 0.0) {
        return c;
    }
    var hue = degrees(atan2(ab.y, ab.x));
    hue = hue - floor(hue / 360.0) * 360.0;
    let pastel = 0.5 + 0.5 * hsv_to_rgb(vec3f(hue / 60.0, 1.0, 1.0));
    // `masks::SRGB_TO_WORKING`.
    let rgb = vec3f(
        dot(vec3f(0.627504, 0.329275, 0.043303), pastel),
        dot(vec3f(0.069108, 0.919519, 0.01136), pastel),
        dot(vec3f(0.016394, 0.088011, 0.89538), pastel),
    );
    let luma = plan.luma_vibrance.xyz;
    let tone = rgb / max(dot(luma, rgb), 1e-6);
    return c * (vec3f(1.0) + strength * (tone - vec3f(1.0)));
}

// `adjust::apply_grading`.
fn apply_grading(c: vec3f) -> vec3f {
    let y = max(dot(plan.luma_vibrance.xyz, c), 0.0);
    let t = srgb_encode(min(y, 1.0));
    let r = plan.grade[4];
    let shadows = 1.0 - smoothstep_(r.x - r.z, r.x + r.z, t);
    let highlights = smoothstep_(r.y - r.z, r.y + r.z, t);
    let mids = max(1.0 - shadows - highlights, 0.0);
    let acc = shadows * plan.grade[0].xyz + mids * plan.grade[1].xyz
        + highlights * plan.grade[2].xyz + plan.grade[3].xyz;
    return apply_cast(c * exp2(acc.z), acc.xy);
}

// `masks::MaskPlan::sum`: the masks' adjustments here, weighted and summed
// (`masks::Adjust` as three vec4s).
struct MaskSum {
    a: vec4f, // exposure, contrast, temperature, tint
    b: vec4f, // saturation, shadows, highlights, clarity
    c: vec4f, // dehaze, color cast (2)
}

// Whether a pixel is inside the crop (`Framing::photo_at` in reverse: the display
// position rotated about the photo's center into the crop's frame).
fn in_crop(pixel: vec2u) -> bool {
    if (plan.crop_rot.z < 0.5) {
        return true;
    }
    let q = vec3f(vec2f(pixel) + 0.5, 1.0);
    let p = vec2f(dot(plan.frame0.xyz, q), dot(plan.frame1.xyz, q));
    let size = vec2f(plan.frame0.w, plan.frame1.w);
    let c = size * 0.5;
    let d = p - c;
    let s = plan.crop_rot.x;
    let co = plan.crop_rot.y;
    let f = (c + vec2f(co * d.x - s * d.y, s * d.x + co * d.y)) / size;
    return all(f >= plan.crop.xy) && all(f <= plan.crop.zw);
}

fn mask_sum(pixel: vec2u) -> MaskSum {
    let q = vec3f(vec2f(pixel) + 0.5, 1.0);
    let p = vec2f(dot(plan.frame0.xyz, q), dot(plan.frame1.xyz, q));
    let size = vec2f(plan.frame0.w, plan.frame1.w);
    var sum = MaskSum(vec4f(0.0), vec4f(0.0), vec4f(0.0));
    let n = u32(plan.mask_count.x);
    for (var i = 0u; i < n; i++) {
        let w = mask_weight(i, p, size);
        if (w > 0.0) {
            sum.a += w * plan.masks[i * 5u + 2u];
            sum.b += w * plan.masks[i * 5u + 3u];
            sum.c += w * plan.masks[i * 5u + 4u];
        }
    }
    return sum;
}

// `RenderPlan::neighborhood`: brightness (display-encoded) and the pixel's detail.
fn neighborhood(cam: vec3f, pixel: vec2u) -> vec2f {
    let ab = guide_sample(pixel).xy;
    let y = dot(plan.local_luma.xyz, cam);
    var l = -20.0;
    if (y > 0.0) {
        l = max(log2(y), -20.0);
    }
    let base0 = ab.x * l + ab.y;
    let t = clamp(srgb_encode(shoulder(exp2(base0 + plan.local_luma.w), plan.wb_white.w)), 0.0, 1.0);
    return vec2f(t, clamp(l - base0, -2.0, 2.0));
}

// `masks::MaskPlan::apply`; `hood` is `neighborhood`'s.
fn apply_masks(working: vec3f, m: MaskSum, hood: vec2f) -> vec3f {
    if (all(m.a == vec4f(0.0)) && all(m.b == vec4f(0.0)) && all(m.c == vec4f(0.0))) {
        return working;
    }
    let t = hood.x;
    let mid = 1.0 - (2.0 * t - 1.0) * (2.0 * t - 1.0);
    // Exposure, highlights/shadows by the neighborhood, clarity at mid-tones.
    let ev = m.a.x + m.b.y * (1.0 - smoothstep_(0.05, 0.6, t))
        + m.b.z * smoothstep_(0.4, 0.95, t) + m.b.w * hood.y * mid;
    let temperature = m.a.z;
    let tint = m.a.w;
    let gain = exp2(vec3f(ev + temperature, ev - tint, ev - temperature));
    var c = working * gain;
    let luma = plan.luma_vibrance.xyz;
    let y = max(dot(luma, c), 1e-6);
    if (m.a.y != 0.0) {
        c *= pow(y / 0.18, m.a.y);
    }
    let sat = m.b.x;
    if (sat != 0.0) {
        let y2 = dot(luma, c);
        let k = max(1.0 + sat, 0.0);
        c = vec3f(y2) + k * (c - vec3f(y2));
    }
    // Color cast (`masks::cast_color`).
    c = apply_cast(c, m.c.yz);
    return c;
}

// The whole pipeline for one pixel: camera RGB → encoded output 0..1.
// `develop::dehaze`.
fn dehaze(cam: vec3f, pixel: vec2u, amount: f32) -> vec3f {
    let a = plan.dehaze.xyz;
    if (amount >= 0.0) {
        let haze = guide_sample(pixel).zw;
        let y = dot(plan.dehaze_luma.xyz, cam);
        var t = clamp(haze.x * y + haze.y, 0.05, 1.0);
        t = max(1.0 - amount * (1.0 - t), 0.1);
        return max((cam - a) / t + a, vec3f(0.0));
    }
    let k = -amount * 0.3;
    return cam * (1.0 - k) + a * k;
}

fn develop(cam_in: vec3f, pixel: vec2u) -> vec3f {
    // Local tone works from the original pixel; dehaze changes what's developed.
    let cam = cam_in;
    // The masks here (they steer dehaze too).
    var masked = MaskSum(vec4f(0.0), vec4f(0.0), vec4f(0.0));
    if (plan.mask_count.x > 0.5) {
        masked = mask_sum(pixel);
    }
    var hazeless = cam_in;
    if (plan.dehaze_luma.w > 0.5) {
        let amount = clamp(plan.dehaze.w + masked.c.x, -1.0, 1.0);
        if (amount != 0.0) {
            hazeless = dehaze(cam_in, pixel, amount);
        }
    }
    let unclipped = hazeless * plan.wb_white.xyz;
    let clipped = min(unclipped, vec3f(1.0));
    var balanced = clipped;
    if (plan.misc.z > 0.5 && any(unclipped > vec3f(1.0))) {
        balanced = blend_highlight(unclipped, clipped);
    }
    var working = apply_vibrance(
        to_working(balanced) * local_gain(cam, pixel),
        plan.luma_vibrance.w,
    );
    if (plan.profile_on.y > 0.5) {
        working = apply_hsl(working);
    }
    if (plan.grade[4].w > 0.5) {
        working = apply_grading(working);
    }
    if (plan.mask_count.x > 0.5) {
        var hood = vec2f(0.0);
        if (plan.mask_count.w > 0.5) {
            hood = neighborhood(cam, pixel);
        }
        working = apply_masks(working, masked, hood);
    }
    let out = rows(plan.out0, plan.out1, plan.out2, working);
    let white = plan.wb_white.w;
    let shown = vec3f(
        lut_lookup(shoulder(out.r, white), 0u),
        lut_lookup(shoulder(out.g, white), 1u),
        lut_lookup(shoulder(out.b, white), 2u),
    );
    if (plan.rgb_params.x > 0.5) {
        return apply_rgb_table(shown);
    }
    return shown;
}

@fragment
fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let p = vec2u(pos.xy);
    return vec4f(develop(textureLoad(scene, p, 0).rgb, p), 1.0);
}

// ---- Histogram: every HISTOGRAM_STRIDE-th pixel in each direction, binned exactly as
// the 8-bit output rounds (v * 255 + 0.5), into 3 × 256 counters (red, green, blue).

const HISTOGRAM_STRIDE: u32 = 2u;

@group(0) @binding(3) var<storage, read_write> bins: array<atomic<u32>, 768>;
var<workgroup> local_bins: array<atomic<u32>, 768>;

@compute @workgroup_size(16, 16)
fn cs_histogram(
    @builtin(global_invocation_id) gid: vec3u,
    @builtin(local_invocation_index) li: u32,
) {
    // Count per workgroup first: 256 threads hammering 768 global atomics is slow.
    for (var i = li; i < 768u; i += 256u) {
        atomicStore(&local_bins[i], 0u);
    }
    workgroupBarrier();
    let size = textureDimensions(scene);
    let p = gid.xy * HISTOGRAM_STRIDE;
    if (p.x < size.x && p.y < size.y && in_crop(p)) {
        let rgb = develop(textureLoad(scene, p, 0).rgb, p);
        let b = vec3u(min(rgb * 255.0 + 0.5, vec3f(255.0)));
        atomicAdd(&local_bins[b.r], 1u);
        atomicAdd(&local_bins[256u + b.g], 1u);
        atomicAdd(&local_bins[512u + b.b], 1u);
    }
    workgroupBarrier();
    for (var i = li; i < 768u; i += 256u) {
        let v = atomicLoad(&local_bins[i]);
        if (v > 0u) {
            atomicAdd(&bins[i], v);
        }
    }
}
