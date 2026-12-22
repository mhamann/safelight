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
    // x: shadows EV at full weight; y: highlights EV; z: 1 = on.
    local_amount: vec4f,
    // Pixel → guide coordinates: (x + 0.5) * xy + zw.
    guide_map: vec4f,
}

@group(0) @binding(0) var<uniform> plan: Plan;
@group(0) @binding(1) var scene: texture_2d<f32>;
@group(0) @binding(2) var lut: texture_2d<f32>;
// Guided-filter coefficients (a, b) for the base layer: base = a * log2(Y) + b.
@group(0) @binding(4) var guide: texture_2d<f32>;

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

fn lut_lookup(x: f32) -> f32 {
    let last = plan.misc.y;
    let pos = clamp(x, 0.0, 1.0) * last;
    let i = u32(pos);
    let j = min(i + 1u, u32(last));
    let t = pos - f32(i);
    let a = textureLoad(lut, vec2u(i, 0u), 0).r;
    let b = textureLoad(lut, vec2u(j, 0u), 0).r;
    return a + (b - a) * t;
}

fn srgb_encode(x: f32) -> f32 {
    if (x <= 0.0031308) {
        return 12.92 * x;
    }
    return 1.055 * pow(x, 1.0 / 2.4) - 0.055;
}

// Bilinear lookup of the guide, clamped at the borders (`ToneGuide::sample`).
fn guide_sample(pixel: vec2u) -> vec2f {
    let size = textureDimensions(guide);
    let g = (vec2f(pixel) + 0.5) * plan.guide_map.xy + plan.guide_map.zw;
    let p = clamp(g, vec2f(0.0), vec2f(size - 1u));
    let p0 = vec2u(p);
    let p1 = min(p0 + 1u, size - 1u);
    let t = p - vec2f(p0);
    let top = mix(textureLoad(guide, p0, 0).rg, textureLoad(guide, vec2u(p1.x, p0.y), 0).rg, t.x);
    let bottom = mix(textureLoad(guide, vec2u(p0.x, p1.y), 0).rg, textureLoad(guide, p1, 0).rg, t.x);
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
    let ab = guide_sample(pixel);
    let y = dot(plan.local_luma.xyz, cam);
    var l = -20.0;
    if (y > 0.0) {
        l = max(log2(y), -20.0);
    }
    let base = ab.x * l + ab.y + plan.local_luma.w;
    let t = clamp(srgb_encode(shoulder(exp2(base), plan.wb_white.w)), 0.0, 1.0);
    let shadows = 1.0 - smoothstep_(0.05, 0.6, t);
    let highlights = smoothstep_(0.4, 0.95, t);
    return exp2(plan.local_amount.x * shadows + plan.local_amount.y * highlights);
}

// The whole pipeline for one pixel: camera RGB → encoded output 0..1.
fn develop(cam: vec3f, pixel: vec2u) -> vec3f {
    let unclipped = cam * plan.wb_white.xyz;
    let clipped = min(unclipped, vec3f(1.0));
    var balanced = clipped;
    if (plan.misc.z > 0.5 && any(unclipped > vec3f(1.0))) {
        balanced = blend_highlight(unclipped, clipped);
    }
    let working = apply_vibrance(
        rows(plan.cam0, plan.cam1, plan.cam2, balanced) * local_gain(cam, pixel),
        plan.luma_vibrance.w,
    );
    let out = rows(plan.out0, plan.out1, plan.out2, working);
    let white = plan.wb_white.w;
    return vec3f(
        lut_lookup(shoulder(out.r, white)),
        lut_lookup(shoulder(out.g, white)),
        lut_lookup(shoulder(out.b, white)),
    );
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
    if (p.x < size.x && p.y < size.y) {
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
