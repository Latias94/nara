import package::render2d::lighting_data::{lighting, lights, tile_columns, TILE_WIDTH, WORDS_PER_TILE};
import package::render2d::soft_shadow::{soft_shadow, shadow_ray};

@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(4) var<storage, read> tile_masks: array<u32>;
@else @group(0) @binding(4) var<storage, read> tile_masks: array<u32>;
@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(5) var shadow_field: texture_2d<f32>;
@else @group(0) @binding(5) var shadow_field: texture_2d<f32>;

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

// Forward-lit normal sprites and the ordinary layer composite share the same light bins,
// planar radius/cone falloff and JFA field. The normal variant adds a lifted light vector.
fn nara_2d_illumination(position: vec2<f32>, @if(NORMAL_LIGHTING) normal: vec3<f32>) -> vec3<f32> {
    let local = position - lighting.viewport.xy;
    let uv = local / lighting.viewport.zw;
    let clip = vec2(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let world = (lighting.clip_to_world * vec3(clip, 1.0)).xy;
    let tile = vec2<u32>(local) / TILE_WIDTH;
    let first_word = (tile.y * tile_columns() + tile.x) * WORDS_PER_TILE;
    var illumination = lighting.ambient;
    // Parallel rays bypass the local light bins and use the same world-space normal.
    for (var i = 0u; i < lighting.directional_count; i += 1u) {
        let sun = lighting.directional[i];
        @if(NORMAL_LIGHTING) let lambert = max(dot(normal, sun.normal_direction.xyz), 0.0);
        @else let lambert = 1.0;
        if lambert <= 0.0 {
            continue;
        }
        var visibility = 1.0;
        if sun.distance > 0.0 {
            visibility = shadow_ray(shadow_field, lighting.field, lighting.field_extent, world,
                sun.to_source, sun.distance, 0.0, sun.angular_slope);
        }
        illumination += sun.radiance * (lambert * visibility);
    }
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
            // Elevation is one fifth of the light radius in world units.
            @if(NORMAL_LIGHTING) let lambert = max(dot(normal, normalize(vec3(-normalized, 0.2))), 0.0);
            @if(NORMAL_LIGHTING) if lambert <= 0.0 {
                continue;
            }
            var shadow = 1.0;
            if light.source_radius >= 0.0 {
                shadow = soft_shadow(shadow_field, lighting.field, lighting.field_extent, world, -delta, distance * light.radius, light.source_radius);
            }
            let falloff = 1.0 - distance;
            @if(NORMAL_LIGHTING) illumination += light.radiance * (falloff * falloff * angular * shadow * lambert);
            @else illumination += light.radiance * (falloff * falloff * angular * shadow);
        }
    }
    return illumination;
}
