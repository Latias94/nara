import package::render2d::lighting_data::{lighting, lights, tile_columns, TILE_WIDTH, WORDS_PER_TILE};
import package::render2d::soft_shadow::soft_shadow;

const MAX_HDR_CHANNEL = 65504.0;

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(2) var unlit_source: texture_2d<f32>;
@group(0) @binding(4) var<storage, read> tile_masks: array<u32>;
@group(0) @binding(5) var shadow_field: texture_2d<f32>;
@group(0) @binding(6) var alpha_source: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let positions = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    return vec4(positions[index], 0.0, 1.0);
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
    let local = position - lighting.viewport.xy;
    let uv = local / lighting.viewport.zw;
    let clip = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let world = (lighting.clip_to_world * vec3(clip, 1.0)).xy;
    let tile = vec2<u32>(local) / TILE_WIDTH;
    let first_word = (tile.y * tile_columns() + tile.x) * WORDS_PER_TILE;
    var illumination = lighting.ambient;
    for (var word = 0u; word < (lighting.light_count + 31u) / 32u; word += 1u) {
        var mask = tile_masks[first_word + word];
        while mask != 0u {
            let index = word * 32u + firstTrailingBit(mask);
            mask &= mask - 1u;
            let light = lights[index];
            let delta = world - light.position;
            let normalized = delta / light.radius;
            let distance_squared = dot(normalized, normalized);
            if distance_squared >= 1.0 {
                continue;
            }
            let distance = sqrt(distance_squared);
            let angular = cone_factor(light.cone, normalized, distance);
            if angular <= 0.0 {
                continue;
            }
            var shadow = 1.0;
            if lighting.polygon_count > 0u && light.source_radius >= 0.0 {
                shadow = soft_shadow(shadow_field, lighting.field, world, -delta, distance * light.radius, light.source_radius);
            }
            let falloff = 1.0 - distance;
            illumination += light.radiance * (falloff * falloff * angular * shadow);
        }
    }
    return rgb * illumination;
}

fn output_layer(rgb: vec3<f32>, coverage: f32) -> vec4<f32> {
    return vec4(clamp(rgb, vec3(-MAX_HDR_CHANNEL), vec3(MAX_HDR_CHANNEL)), coverage);
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let layer = textureLoad(source, vec2<i32>(position.xy), 0);
    return output_layer(light_layer(layer.rgb, position.xy), layer.a);
}

@fragment
fn fs_mixed(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let coord = vec2<i32>(position.xy);
    let layer = textureLoad(source, coord, 0);
    let unlit = textureLoad(unlit_source, coord, 0);
    return output_layer(light_layer(layer.rgb, position.xy) + unlit.rgb, layer.a);
}

@fragment
fn fs_alpha(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return vec4(vec3(0.0), textureLoad(alpha_source, vec2<i32>(position.xy), 0).a);
}
