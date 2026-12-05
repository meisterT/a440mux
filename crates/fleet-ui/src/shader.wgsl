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
    @location(7) border_w: f32,    // border thickness (mode == 2)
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

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    let rgb = srgb_to_linear(in.color.rgb);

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
