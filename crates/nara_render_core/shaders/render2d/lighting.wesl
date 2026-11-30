const MAX_POINT_LIGHTS = 16u;
const MAX_LIGHT_OCCLUDERS = 32u;
const MAX_HDR_CHANNEL = 65504.0;

struct PointLight {
    position: vec2<f32>,
    radius: f32,
    occluder_mask: u32,
    radiance: vec3<f32>,
    padding: f32,
};

struct Lighting {
    clip_to_world: mat3x3<f32>,
    viewport: vec4<f32>,
    ambient: vec3<f32>,
    light_count: u32,
    point_lights: array<PointLight, MAX_POINT_LIGHTS>,
    occluders: array<vec4<f32>, MAX_LIGHT_OCCLUDERS>,
};

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var<uniform> lighting: Lighting;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let positions = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    return vec4(positions[index], 0.0, 1.0);
}

fn clip_axis(start: f32, delta: f32, lower: f32, upper: f32, segment: vec2<f32>) -> vec2<f32> {
    if delta == 0.0 {
        return select(vec2(1.0, 0.0), segment, lower <= start && start <= upper);
    }
    let a = (lower - start) / delta;
    let b = (upper - start) / delta;
    return vec2(max(segment.x, min(a, b)), min(segment.y, max(a, b)));
}

fn occluded(light: PointLight, delta: vec2<f32>) -> bool {
    var candidates = light.occluder_mask;
    while candidates != 0u {
        let bounds = lighting.occluders[firstTrailingBit(candidates)];
        candidates &= candidates - 1u;
        // Clip the light-to-pixel segment against both slabs, including boundary contacts.
        let x = clip_axis(light.position.x, delta.x, bounds.x, bounds.z, vec2(0.0, 1.0));
        let xy = clip_axis(light.position.y, delta.y, bounds.y, bounds.w, x);
        if xy.x <= xy.y {
            return true;
        }
    }
    return false;
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let layer = textureLoad(source, vec2<i32>(position.xy), 0);
    if all(layer.rgb == vec3(0.0)) {
        return layer;
    }
    let uv = (position.xy - lighting.viewport.xy) / lighting.viewport.zw;
    let clip = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let world = (lighting.clip_to_world * vec3(clip, 1.0)).xy;
    var illumination = lighting.ambient;
    for (var i = 0u; i < min(lighting.light_count, MAX_POINT_LIGHTS); i += 1u) {
        let light = lighting.point_lights[i];
        let delta = world - light.position;
        let normalized = delta / light.radius;
        let distance_squared = dot(normalized, normalized);
        if distance_squared < 1.0 && !occluded(light, delta) {
            let falloff = 1.0 - sqrt(distance_squared);
            illumination += light.radiance * (falloff * falloff);
        }
    }
    // Alpha stays coverage, including additive RGB with zero coverage.
    let rgb = clamp(layer.rgb * illumination, vec3(-MAX_HDR_CHANNEL), vec3(MAX_HDR_CHANNEL));
    return vec4(rgb, layer.a);
}
