// Sharpening and noise reduction: a port of
// `safelight_pipeline::detail::detail_pixel`, run as a second pass over the developed
// image. Golden tests hold it within one 8-bit level of the CPU; change both together.

struct Detail {
    // sharpen sigma, amount, mask threshold, radius (output pixels)
    a: vec4f,
    // luma sigma, luma range, chroma sigma, chroma range
    b: vec4f,
    // texture sigma, texture amount
    c: vec4f,
}

@group(0) @binding(0) var<uniform> d: Detail;
@group(0) @binding(1) var src: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let uv = vec2f(f32((i << 1u) & 2u), f32(i & 2u));
    return vec4f(uv * 2.0 - 1.0, 0.0, 1.0);
}

const LUMA: vec3f = vec3f(0.2126, 0.7152, 0.0722);

fn inv(s: f32) -> f32 {
    if (s > 0.0) {
        return 1.0 / (2.0 * s * s);
    }
    return 0.0;
}

@fragment
fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let size = vec2i(textureDimensions(src));
    let p = vec2i(pos.xy);
    let c = textureLoad(src, p, 0).rgb;
    let y = dot(LUMA, c);
    var cb = c.b - y;
    var cr = c.r - y;
    let sharpen_sigma = d.a.x;
    let luma_sigma = d.b.x;
    let chroma_sigma = d.b.z;
    let k_sh = inv(sharpen_sigma);
    let k_l = inv(luma_sigma);
    let k_lr = inv(d.b.y);
    let k_c = inv(chroma_sigma);
    let k_cr = inv(d.b.w);
    var blur = 0.0;
    var blur_w = 0.0;
    var luma = 0.0;
    var luma_w = 0.0;
    var chroma = vec2f(0.0);
    var chroma_w = 0.0;
    let texture_sigma = d.c.x;
    let k_tx = inv(texture_sigma);
    var tex = 0.0;
    var tex_w = 0.0;
    let r = i32(d.a.w);
    for (var dy = -r; dy <= r; dy++) {
        for (var dx = -r; dx <= r; dx++) {
            let q = clamp(p + vec2i(dx, dy), vec2i(0), size - 1);
            let n = textureLoad(src, q, 0).rgb;
            let yn = dot(LUMA, n);
            let d2 = f32(dx * dx + dy * dy);
            let dy2 = (yn - y) * (yn - y);
            if (sharpen_sigma > 0.0) {
                let w = exp(-d2 * k_sh);
                blur += w * yn;
                blur_w += w;
            }
            if (texture_sigma > 0.0) {
                let w = exp(-d2 * k_tx);
                tex += w * yn;
                tex_w += w;
            }
            if (luma_sigma > 0.0) {
                let w = exp(-d2 * k_l - dy2 * k_lr);
                luma += w * yn;
                luma_w += w;
            }
            if (chroma_sigma > 0.0) {
                let w = exp(-d2 * k_c - dy2 * k_cr);
                chroma += w * vec2f(n.b - yn, n.r - yn);
                chroma_w += w;
            }
        }
    }
    var y_out = y;
    if (luma_sigma > 0.0) {
        y_out = luma / luma_w;
    }
    if (sharpen_sigma > 0.0) {
        let detail = y - blur / blur_w;
        var mask = 1.0;
        let t = d.a.z;
        if (t > 0.0) {
            mask = clamp((abs(detail) - t) / t, 0.0, 1.0);
        }
        y_out += d.a.y * mask * detail;
    }
    if (texture_sigma > 0.0) {
        y_out += d.c.y * (y - tex / tex_w);
    }
    if (chroma_sigma > 0.0) {
        cb = chroma.x / chroma_w;
        cr = chroma.y / chroma_w;
    }
    let r_out = y_out + cr;
    let b_out = y_out + cb;
    let g_out = (y_out - LUMA.x * r_out - LUMA.z * b_out) / LUMA.y;
    return vec4f(clamp(vec3f(r_out, g_out, b_out), vec3f(0.0), vec3f(1.0)), 1.0);
}
