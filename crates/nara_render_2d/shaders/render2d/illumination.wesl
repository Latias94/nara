import package::render2d::lighting_data::{DirectLight, lighting, read_light, tile_columns, TILE_WIDTH, WORDS_PER_TILE};
import package::render2d::shadow_geometry::geometry_visibility;
@if(!RASTER_LIGHTING) import package::render2d::soft_shadow::{soft_shadow, shadow_ray};

@if(!RASTER_LIGHTING && (NORMAL_LIGHTING || FORWARD_LIGHTING)) @group(3) @binding(4) var<storage, read> tile_masks: array<u32>;
@elif(!RASTER_LIGHTING) @group(0) @binding(4) var<storage, read> tile_masks: array<u32>;
@if(!RASTER_LIGHTING && (NORMAL_LIGHTING || FORWARD_LIGHTING)) @group(3) @binding(5) var shadow_field: texture_2d<f32>;
@elif(!RASTER_LIGHTING) @group(0) @binding(5) var shadow_field: texture_2d<f32>;
@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(8) var light_cookie_atlas: texture_2d<f32>;
@else @group(0) @binding(8) var light_cookie_atlas: texture_2d<f32>;

@if(!RASTER_LIGHTING && (NORMAL_LIGHTING || FORWARD_LIGHTING))
@group(3) @binding(10) var gi_radiance: texture_2d_array<f32>;

// The sprite sampler can use nearest or repeat. Explicit clamped bilinear
// taps keep indirect light smooth and independent of the material sampler.
@if(!RASTER_LIGHTING && (NORMAL_LIGHTING || FORWARD_LIGHTING))
fn gi_layer(uv: vec2f, layer: i32) -> vec3f {
    let size = textureDimensions(gi_radiance);
    let p = clamp(uv * vec2f(size) - 0.5, vec2f(0.0), vec2f(size) - 1.0);
    let lo = vec2i(p);
    let hi = min(lo + 1, vec2i(size) - 1);
    let w = fract(p);
    return mix(mix(textureLoad(gi_radiance, lo, layer, 0).rgb,
                   textureLoad(gi_radiance, vec2i(hi.x, lo.y), layer, 0).rgb, w.x),
               mix(textureLoad(gi_radiance, vec2i(lo.x, hi.y), layer, 0).rgb,
                   textureLoad(gi_radiance, hi, layer, 0).rgb, w.x), w.y);
}

struct LightingDraw {
    receiver: vec4u, // owner ID low/high, light mask, receives-shadow and unlit flags
    surface: vec4f, // painter Z, height, normal scale and roughness
    specular: vec4f,
    emission: vec4f,
};

@if(NORMAL_LIGHTING || FORWARD_LIGHTING) @group(3) @binding(0) var<uniform> lighting_draw: LightingDraw;

struct Receiver {
    id: vec2u,
    light_mask: u32,
    receives_shadows: bool,
    world: vec2f,
    z: f32,
    height: f32,
    base: vec3f,
    normal: vec3f,
    has_normal: bool,
    specular: vec3f,
    roughness: f32,
    mask: vec4f,
};

fn nara_mask_channel(mask: vec4f, channel: u32) -> f32 {
    if channel == 0u {
        return 1.0;
    }
    return clamp(mask[min(channel, 4u) - 1u], 0.0, 1.0);
}

fn cone_factor(cone: vec4f, normalized_delta: vec2f, distance: f32) -> f32 {
    if all(cone.xy == vec2f(0.0)) || distance == 0.0 {
        return 1.0;
    }
    let cosine = dot(normalized_delta / distance, cone.xy);
    if cone.z == cone.w {
        return step(cone.w, cosine);
    }
    return smoothstep(cone.w, cone.z, cosine);
}

fn cookie_color(light: DirectLight, delta: vec2f) -> vec4f {
    if light.cookie_rect.z == 0u {
        return vec4f(1.0);
    }
    let projected = vec2f(dot(delta, light.cookie_basis.xy), dot(delta, light.cookie_basis.zw));
    let uv = (projected * 0.5 + 0.5) * light.cookie_uv.xy + light.cookie_uv.zw;
    if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
        return vec4f(0.0);
    }
    // Base-level bilinear filtering in linear space. The four taps are inside the
    // cookie's replicated one-texel border, regardless of neighboring atlas tiles.
    let rect = light.cookie_rect;
    let texel = clamp(vec2f(rect.xy) + uv * vec2f(rect.zw) - 0.5,
        vec2f(rect.xy) - 0.5, vec2f(rect.xy + rect.zw) - 0.5);
    let low = vec2i(floor(texel));
    let weight = fract(texel);
    let row0 = mix(textureLoad(light_cookie_atlas, low, 0),
        textureLoad(light_cookie_atlas, low + vec2i(1, 0), 0), weight.x);
    let row1 = mix(textureLoad(light_cookie_atlas, low + vec2i(0, 1), 0),
        textureLoad(light_cookie_atlas, low + vec2i(1, 1), 0), weight.x);
    return mix(row0, row1, weight.y);
}

fn world_position(position: vec2f) -> vec2f {
    let uv = (position - lighting.viewport.xy) / lighting.viewport.zw;
    let clip = vec2f(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0);
    let world = (lighting.clip_to_world * vec3f(clip, 1.0)).xy;
    if lighting.snap.z > 0.0 {
        let snapped = lighting.snap.xy + (floor((world - lighting.snap.xy) / lighting.snap.z) + 0.5) * lighting.snap.z;
        // A finite authored cell can still overflow at the edges of f32 world space.
        if all(abs(snapped) <= vec2f(3.402823466e38)) {
            return snapped;
        }
    }
    return world;
}

@if(!RASTER_LIGHTING)
fn field_contains_ray(start: vec2f, end: vec2f, aperture: f32) -> bool {
    let low = (min(start, end) - vec2f(aperture) - lighting.field.xy) / lighting.field.zw;
    let high = (max(start, end) + vec2f(aperture) - lighting.field.xy) / lighting.field.zw;
    return all(low >= vec2f(0.0)) && all(high < vec2f(lighting.field_extent));
}

fn visibility(receiver: Receiver, light: DirectLight, delta: vec2f, distance: f32,
    end_height: f32, aperture: f32, directional: bool) -> vec3f {
    if !receiver.receives_shadows || light.source_radius < 0.0 {
        return vec3f(1.0);
    }
    let to = receiver.world + delta;
    @if(!RASTER_LIGHTING) {
        if (light.influence.w & 32u) != 0u && field_contains_ray(receiver.world, to, aperture) {
            if directional {
                return vec3f(shadow_ray(shadow_field, lighting.field, lighting.field_extent,
                    receiver.world, light.position, distance, 0.0, light.source_radius));
            }
            return vec3f(soft_shadow(shadow_field, lighting.field, lighting.field_extent,
                receiver.world, delta, distance, aperture));
        }
    }
    return geometry_visibility(receiver.world, to, receiver.height, end_height,
        receiver.id, light.influence.y, aperture);
}

fn direction_or_z(vector: vec3f) -> vec3f {
    let scale = max(max(abs(vector.x), abs(vector.y)), abs(vector.z));
    if scale > 0.0 {
        return normalize(vector / scale);
    }
    return vec3f(0.0, 0.0, 1.0);
}

fn lit_response(receiver: Receiver, incident: vec3f) -> vec3f {
    let lambert = max(dot(receiver.normal, incident), 0.0);
    var response = receiver.base * select(1.0, lambert, receiver.has_normal);
    if lambert > 0.0 && any(receiver.specular > vec3f(0.0)) {
        let roughness = clamp(receiver.roughness, 0.05, 1.0);
        let exponent = max(1.0, 2.0 / (roughness * roughness) - 2.0);
        let half_vector = direction_or_z(incident + vec3f(0.0, 0.0, 1.0));
        let lobe = (exponent + 2.0) * 0.159154943 * pow(max(dot(receiver.normal, half_vector), 0.0), exponent);
        response += receiver.specular * (lambert * lobe);
    }
    return response;
}

fn accumulate_light(total: vec3f, receiver: Receiver, light: DirectLight, directional: bool) -> vec3f {
    if (light.influence.x & receiver.light_mask) == 0u
        || receiver.z < light.falloff.x || receiver.z > light.falloff.y {
        return total;
    }
    var weight = nara_mask_channel(receiver.mask, (light.influence.w >> 2u) & 7u);
    var delta = light.position * light.radius;
    var distance = light.radius;
    var incident = light.cone.xyz;
    var end_height = receiver.height + light.radius * light.height;
    var aperture = light.source_radius * light.radius;
    var color = light.radiance;
    if !directional {
        delta = light.position - receiver.world;
        let normalized = -delta / light.radius;
        let distance_squared = dot(normalized, normalized);
        if distance_squared >= 1.0 {
            return total;
        }
        let relative_distance = sqrt(distance_squared);
        distance = relative_distance * light.radius;
        let falloff = 1.0 - relative_distance;
        let attenuation = select(pow(falloff, light.falloff.z), falloff * falloff, light.falloff.z == 2.0);
        let cookie = cookie_color(light, normalized);
        weight *= attenuation * cone_factor(light.cone, normalized, relative_distance) * cookie.a;
        color *= cookie.rgb;
        end_height = light.height;
        aperture = light.source_radius;
        incident = direction_or_z(vec3f(delta / light.radius, (light.height - receiver.height) / light.radius));
    }
    let mode = light.influence.w & 3u;
    if weight <= 0.0 || (all(color == vec3f(0.0)) && mode != 2u) {
        return total;
    }
    let contribution = color * lit_response(receiver, incident);
    let transmission = visibility(receiver, light, delta, distance, end_height, aperture, directional);
    let factor = transmission * weight;
    switch mode {
        case 1u: { return total - contribution * factor; }
        case 2u: { return mix(total, contribution, clamp(light.falloff.w * factor, vec3f(0.0), vec3f(1.0))); }
        default: { return total + contribution * factor; }
    }
}

fn illuminate(position: vec2f, receiver: Receiver) -> vec3f {
    var result = receiver.base * lighting.ambient;
    @if(!RASTER_LIGHTING && (NORMAL_LIGHTING || FORWARD_LIGHTING)) {
        if lighting.gi_intensity > 0.0 {
            let uv = (receiver.world - lighting.field.xy) / (lighting.field.zw * vec2f(lighting.field_extent));
            var gi = gi_layer(uv, 0);
            if receiver.has_normal && lighting.snap.w > 0.0 {
                gi += receiver.normal.x * gi_layer(uv, 1) + receiver.normal.y * gi_layer(uv, 2);
            }
            result += receiver.base * max(gi, vec3f(0.0)) * lighting.gi_intensity;
        }
    }
    var sun_index = lighting.light_count;
    let end = sun_index + lighting.directional_count;
    @if(RASTER_LIGHTING) {
        for (var index = 0u; index < lighting.light_count; index += 1u) {
            let light = read_light(index);
            while sun_index < end {
                let sun = read_light(sun_index);
                if sun.influence.z > light.influence.z { break; }
                result = accumulate_light(result, receiver, sun, true);
                sun_index += 1u;
            }
            result = accumulate_light(result, receiver, light, false);
        }
    }
    @else {
        let tile = vec2u(max(position - lighting.viewport.xy, vec2f(0.0))) / TILE_WIDTH;
        let first_word = (tile.y * tile_columns() + tile.x) * WORDS_PER_TILE;
        for (var word = 0u; word < (lighting.light_count + 31u) / 32u; word += 1u) {
            var mask = tile_masks[first_word + word];
            while mask != 0u {
                let index = word * 32u + firstTrailingBit(mask);
                mask &= mask - 1u;
                let light = read_light(index);
                while sun_index < end {
                    let sun = read_light(sun_index);
                    if sun.influence.z > light.influence.z { break; }
                    result = accumulate_light(result, receiver, sun, true);
                    sun_index += 1u;
                }
                result = accumulate_light(result, receiver, light, false);
            }
        }
    }
    for (; sun_index < end; sun_index += 1u) {
        result = accumulate_light(result, receiver, read_light(sun_index), true);
    }
    return max(result, vec3f(0.0));
}

fn nara_2d_illumination(position: vec2f) -> vec3f {
    return illuminate(position, Receiver(vec2u(0u), 1u, true, world_position(position),
        0.0, 0.0, vec3f(1.0), vec3f(0.0, 0.0, 1.0), false, vec3f(0.0), 1.0, vec4f(1.0)));
}

@if(NORMAL_LIGHTING || FORWARD_LIGHTING)
fn nara_2d_surface_illumination(position: vec2f, base_color: vec3f, normal: vec3f, has_normal: bool,
    specular: vec3f, roughness: f32, mask: vec4f) -> vec3f {
    let receiver = lighting_draw.receiver;
    if (receiver.w & 2u) != 0u {
        return base_color;
    }
    return illuminate(position, Receiver(receiver.xy, receiver.z, (receiver.w & 1u) != 0u,
        world_position(position), lighting_draw.surface.x, lighting_draw.surface.y,
        base_color, normal, has_normal, specular, roughness, mask));
}
