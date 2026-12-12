struct Globals {
    screen_size: vec2<f32>,
    _pad: vec2<f32>,
};

@group(0) @binding(0)
var<uniform> globals: Globals;

@group(1) @binding(0)
var atlas_tex: texture_2d<f32>;
@group(1) @binding(1)
var atlas_sampler: sampler;

struct InstanceInput {
    @location(0) pos: vec2<f32>,
    @location(1) size: vec2<f32>,
    @location(2) uv_pos: vec2<f32>,
    @location(3) uv_size: vec2<f32>,
    @location(4) color: vec4<f32>,
    @location(5) mode: u32,        // 0 = rounded fill, 1 = glyph, 2 = rounded border
    @location(6) radius: f32,      // corner radius in pixels
    @location(7) border_w: f32,    // border / line thickness (mode == 2, 3)
    @location(8) shape: u32,       // Powerline shape id (mode == 3)
};

struct VertexOutput {
    @builtin(position) clip_pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) local_px: vec2<f32>,
    @location(2) quad_size: vec2<f32>,
    @location(3) color: vec4<f32>,
    @location(4) @interpolate(flat) mode: u32,
    @location(5) @interpolate(flat) radius: f32,
    @location(6) @interpolate(flat) border_w: f32,
    @location(7) @interpolate(flat) shape: u32,
};

@vertex
fn vs_main(
    @builtin(vertex_index) vid: u32,
    inst: InstanceInput,
) -> VertexOutput {
    var corners = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 1.0),
    );
    let c = corners[vid];
    let px = inst.pos + c * inst.size;
    let ndc = vec2<f32>(
        (px.x / globals.screen_size.x) * 2.0 - 1.0,
        1.0 - (px.y / globals.screen_size.y) * 2.0,
    );

    var out: VertexOutput;
    out.clip_pos = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = inst.uv_pos + c * inst.uv_size;
    out.local_px = c * inst.size;
    out.quad_size = inst.size;
    out.color = inst.color;
    out.mode = inst.mode;
    out.radius = inst.radius;
    out.border_w = inst.border_w;
    out.shape = inst.shape;
    return out;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

fn sdf_rounded_box(p: vec2<f32>, half_size: vec2<f32>, r: f32) -> f32 {
    let clamped_r = min(r, min(half_size.x, half_size.y));
    let q = abs(p) - half_size + vec2<f32>(clamped_r);
    return length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - clamped_r;
}

// Coverage of the half-plane on the side of line a-b that contains `inside`.
fn half_plane(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>, inside: vec2<f32>) -> f32 {
    let e = b - a;
    let n = normalize(vec2<f32>(-e.y, e.x));
    let s = sign(dot(inside - a, n));
    return clamp(0.5 + dot(p - a, n) * s, 0.0, 1.0);
}

fn seg_dist(p: vec2<f32>, a: vec2<f32>, b: vec2<f32>) -> f32 {
    let pa = p - a;
    let ba = b - a;
    let h = clamp(dot(pa, ba) / dot(ba, ba), 0.0, 1.0);
    return length(pa - ba * h);
}

// Approximate signed distance to an axis-aligned ellipse centred at c with radii r.
fn ellipse_dist(p: vec2<f32>, c: vec2<f32>, r: vec2<f32>) -> f32 {
    let q = (p - c) / r;
    let f = length(q);
    let g = length(q / r) / max(f, 1e-4);
    return (f - 1.0) / max(g, 1e-4);
}

fn line_cov(d: f32, t: f32) -> f32 {
    return clamp(t * 0.5 + 0.5 - d, 0.0, 1.0);
}

// Powerline separators U+E0B0..=U+E0BF filling the cell (shape = codepoint - 0xE0B0 + 1).
fn powerline_cov(shape: u32, p: vec2<f32>, size: vec2<f32>, t: f32) -> f32 {
    let w = size.x;
    let h = size.y;
    let tl = vec2<f32>(0.0, 0.0);
    let tr = vec2<f32>(w, 0.0);
    let bl = vec2<f32>(0.0, h);
    let br = vec2<f32>(w, h);
    let ml = vec2<f32>(0.0, h * 0.5);
    let mr = vec2<f32>(w, h * 0.5);
    switch shape {
        case 1u: { return min(half_plane(p, tl, mr, ml), half_plane(p, mr, bl, ml)); }
        case 2u: { return line_cov(min(seg_dist(p, tl, mr), seg_dist(p, mr, bl)), t); }
        case 3u: { return min(half_plane(p, tr, ml, mr), half_plane(p, ml, br, mr)); }
        case 4u: { return line_cov(min(seg_dist(p, tr, ml), seg_dist(p, ml, br)), t); }
        case 5u: { return clamp(0.5 - ellipse_dist(p, ml, vec2<f32>(w, h * 0.5)), 0.0, 1.0); }
        case 6u: { return line_cov(abs(ellipse_dist(p, ml, vec2<f32>(w - t * 0.5, h * 0.5 - t * 0.5))), t); }
        case 7u: { return clamp(0.5 - ellipse_dist(p, mr, vec2<f32>(w, h * 0.5)), 0.0, 1.0); }
        case 8u: { return line_cov(abs(ellipse_dist(p, mr, vec2<f32>(w - t * 0.5, h * 0.5 - t * 0.5))), t); }
        case 9u: { return half_plane(p, tl, br, bl); }
        case 10u, 16u: { return line_cov(seg_dist(p, tl, br), t); }
        case 11u: { return half_plane(p, tr, bl, br); }
        case 12u, 14u: { return line_cov(seg_dist(p, tr, bl), t); }
        case 13u: { return half_plane(p, tr, bl, tl); }
        case 15u: { return half_plane(p, tl, br, tr); }
        default: { return 0.0; }
    }
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let rgb = srgb_to_linear(in.color.rgb);

    if (in.mode == 3u) {
        let cov = powerline_cov(in.shape, in.local_px, in.quad_size, in.border_w);
        return vec4<f32>(rgb, in.color.a * cov);
    }

    if (in.mode == 1u) {
        let alpha = textureSample(atlas_tex, atlas_sampler, in.uv).r;
        return vec4<f32>(rgb, in.color.a * alpha);
    }

    let half_size = in.quad_size * 0.5;
    let p = in.local_px - half_size;
    let d = sdf_rounded_box(p, half_size, in.radius);

    if (in.mode == 0u) {
        if (in.radius <= 0.01) {
            return vec4<f32>(rgb, in.color.a);
        }
        let cov = 1.0 - smoothstep(-0.5, 0.5, d);
        return vec4<f32>(rgb, in.color.a * cov);
    }

    // mode == 2u: anti-aliased rounded border ring
    let outer = 1.0 - smoothstep(-0.5, 0.5, d);
    let inner = 1.0 - smoothstep(-0.5, 0.5, d + in.border_w);
    let ring = clamp(outer - inner, 0.0, 1.0);
    return vec4<f32>(rgb, in.color.a * ring);
}
