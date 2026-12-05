const MAX_LIGHTS = 16u;
const MAX_LIGHT_OCCLUDERS = 32u;
const MAX_HDR_CHANNEL = 65504.0;

struct LocalLight {
    position: vec2<f32>,
    radius: f32,
    occluder_mask: u32,
    radiance: vec3<f32>,
    padding: f32,
    // World-space direction followed by the inner and outer half-angle cosines.
    cone: vec4<f32>,
};

struct Lighting {
    clip_to_world: mat3x3<f32>,
    viewport: vec4<f32>,
    ambient: vec3<f32>,
    light_count: u32,
    lights: array<LocalLight, MAX_LIGHTS>,
    occluders: array<vec4<f32>, MAX_LIGHT_OCCLUDERS>,
};

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(1) var<uniform> lighting: Lighting;
@group(0) @binding(2) var unlit_source: texture_2d<f32>;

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

fn occluded(light: LocalLight, delta: vec2<f32>) -> bool {
    var candidates = light.occluder_mask;
    while candidates != 0u {
        let bounds = lighting.occluders[firstTrailingBit(candidates)];
        candidates &= candidates - 1u;
        let x = clip_axis(light.position.x, delta.x, bounds.x, bounds.z, vec2(0.0, 1.0));
        let xy = clip_axis(light.position.y, delta.y, bounds.y, bounds.w, x);
        if xy.x <= xy.y {
            return true;
        }
    }
    return false;
}

fn cone_factor(cone: vec4<f32>, normalized_delta: vec2<f32>, distance: f32) -> f32 {
    if all(cone.xy == vec2(0.0)) || distance == 0.0 {
        return 1.0;
    }
    let cosine = dot(normalized_delta / distance, cone.xy);
    if cone.z == cone.w {
        return step(cone.w, cosine);
    }
    return smoothstep(cone.w, cone.z, cosine);
}

fn light_layer(rgb: vec3<f32>, position: vec2<f32>) -> vec3<f32> {
    if all(rgb == vec3(0.0)) {
        return rgb;
    }
    let uv = (position - lighting.viewport.xy) / lighting.viewport.zw;
    let clip = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let world = (lighting.clip_to_world * vec3(clip, 1.0)).xy;
    var illumination = lighting.ambient;
    for (var i = 0u; i < min(lighting.light_count, MAX_LIGHTS); i += 1u) {
        let light = lighting.lights[i];
        let delta = world - light.position;
        let normalized = delta / light.radius;
        let distance_squared = dot(normalized, normalized);
        if distance_squared < 1.0 {
            let distance = sqrt(distance_squared);
            let angular = cone_factor(light.cone, normalized, distance);
            if angular > 0.0 && !occluded(light, delta) {
                let falloff = 1.0 - distance;
                illumination += light.radiance * (falloff * falloff * angular);
            }
        }
    }
    return rgb * illumination;
}

fn output_layer(rgb: vec3<f32>, alpha: f32) -> vec4<f32> {
    return vec4(clamp(rgb, vec3(-MAX_HDR_CHANNEL), vec3(MAX_HDR_CHANNEL)), alpha);
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let layer = textureLoad(source, vec2<i32>(position.xy), 0);
    return output_layer(light_layer(layer.rgb, position.xy), layer.a);
}

@fragment
fn fs_mixed(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let layer = textureLoad(source, vec2<i32>(position.xy), 0);
    let unlit = textureLoad(unlit_source, vec2<i32>(position.xy), 0);
    // The lit attachment carries the accumulated coverage of both sets of draws.
    return output_layer(light_layer(layer.rgb, position.xy) + unlit.rgb, layer.a);
}
