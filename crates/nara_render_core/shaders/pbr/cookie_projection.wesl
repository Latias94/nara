import package::core::math::{PI, unit};
import package::pbr::bindings::{DIRECTIONAL, Light, SPOT};

struct CookieProjection {
    uv: vec2f,
    gradient: mat2x3f,
}

fn cookie_projection(light: Light, relative: vec3f) -> CookieProjection {
    let right = light.projector_right.xyz;
    let up = light.projector_up.xyz;
    if light.kind == DIRECTIONAL {
        // The CPU wraps the camera origin in tile space before narrowing it to f32.
        let u = right * light.projector_right.w;
        let v = -up * light.projector_up.w;
        let phase = light.position_range.xy * vec2f(1.0, -1.0);
        let uv = fract(vec2f(dot(relative, u), dot(relative, v)) + phase + 0.5);
        return CookieProjection(uv, mat2x3f(u, v));
    }

    let forward = light.direction_outer.xyz;
    let offset = relative - light.position_range.xyz;
    let ray = unit(offset, forward);
    let inverse_distance = 1.0 / max(length(offset), 1e-6);
    let x = dot(ray, right);
    let y = dot(ray, up);
    let z = dot(ray, forward);
    if light.kind == SPOT {
        let depth = max(z, 1e-6);
        let scale = light.projector_right.w / depth;
        let uv = vec2f(x, -y) * scale + 0.5;
        // Differentiate the perspective division before applying the cookie's UV transform.
        let gradient = mat2x3f(right - forward * (x / depth), -up + forward * (y / depth));
        return CookieProjection(uv, gradient * (scale * inverse_distance));
    }

    // Equirectangular point projection. The analytic gradient is continuous at the longitude seam.
    let radial = length(vec2f(x, z));
    let safe_radial = max(radial, 1e-6);
    var longitude = 0.0;
    var azimuth = right;
    if max(abs(x), abs(z)) > 1e-6 {
        longitude = atan2(x, z);
        azimuth = (z * right - x * forward) / safe_radial;
    }
    let latitude = y * (x * right + z * forward) / safe_radial - radial * up;
    let uv = vec2f(longitude / (2.0 * PI) + 0.5, acos(clamp(y, -1.0, 1.0)) / PI);
    return CookieProjection(uv, mat2x3f(azimuth / (2.0 * safe_radial), latitude) * (inverse_distance / PI));
}

fn cookie_mip_rect(base: vec4u, level: u32) -> vec4u {
    var origin = base.xy;
    if level != 0u {
        // The atlas packs the tail along the longer edge, in decreasing level size.
        let horizontal = base.z >= base.w;
        origin += select(vec2u(base.z, 0u), vec2u(0u, base.w), horizontal);
        let axis = select(vec2u(0u, 1u), vec2u(1u, 0u), horizontal);
        for (var i = 1u; i < level; i += 1u) {
            origin += axis * (max(base.z, base.w) >> i);
        }
    }
    return vec4u(origin, max(base.zw >> vec2u(level), vec2u(1u)));
}

fn cookie_sample_mip(atlas: texture_2d_array<f32>, linear_sampler: sampler, layer: u32,
    rect: vec4u, uv: vec2f, inverse_atlas_size: vec2f) -> vec3f {
    let extent = vec2f(rect.zw);
    // Clamp to this level's texel centers before accessing the shared array.
    let texel = vec2f(rect.xy) + clamp(uv * extent, vec2f(0.5), extent - 0.5);
    return textureSampleLevel(atlas, linear_sampler, texel * inverse_atlas_size, i32(layer - 1u), 0.0).rgb;
}

fn cookie_sample_lod(atlas: texture_2d_array<f32>, linear_sampler: sampler, layer: u32,
    rect: vec4u, uv: vec2f, lod: f32) -> vec3f {
    let inverse_atlas_size = 1.0 / vec2f(textureDimensions(atlas, 0));
    let level = u32(lod);
    let blend = fract(lod);
    let passes = select(1u, 2u, blend > 0.0);
    var colors: array<vec3f, 2>;
    for (var mip_pass = 0u; mip_pass < passes; mip_pass += 1u) {
        colors[mip_pass] = cookie_sample_mip(atlas, linear_sampler, layer,
            cookie_mip_rect(rect, level + mip_pass), uv, inverse_atlas_size);
    }
    if passes == 1u {
        return colors[0];
    }
    return mix(colors[0], colors[1], blend);
}

// Footprint columns are offsets spanning one pixel in X and Y, plus one depth cell for a volume.
fn cookie_modulation(light: Light, relative: vec3f, footprint: mat3x3f,
    atlas: texture_2d_array<f32>, linear_sampler: sampler) -> vec3f {
    if light.cookie_layer == 0u {
        return vec3f(1.0);
    }

    let intensity = light.shadow_filter.w;
    let projected = cookie_projection(light, relative);
    var uv = projected.uv * light.cookie_uv.xy + light.cookie_uv.zw;
    let exponent = bitcast<vec2u>(uv) & vec2u(0x7f800000u);
    if any(exponent == vec2u(0x7f800000u)) {
        return vec3f(1.0);
    }
    if light.kind == DIRECTIONAL {
        uv = fract(uv);
    } else if light.kind == SPOT {
        if any(uv < vec2f(0.0)) || any(uv > vec2f(1.0)) {
            return vec3f(1.0 - intensity);
        }
    } else {
        uv = vec2f(fract(uv.x), clamp(uv.y, 0.0, 1.0));
    }

    let rect = light.cookie_rect;
    let last_level = firstLeadingBit(max(rect.z, rect.w));
    let texel_scale = light.cookie_uv.xy * vec2f(rect.zw);
    let gradient = transpose(projected.gradient) * footprint;
    let dx = length(gradient[0] * texel_scale);
    let dy = length(gradient[1] * texel_scale);
    let dz = length(gradient[2] * texel_scale);
    let width = max(dx, max(dy, dz));
    var lod = f32(last_level);
    if (bitcast<u32>(width) & 0x7f800000u) != 0x7f800000u {
        lod = min(log2(max(width, 1.0)), lod);
    }
    let color = cookie_sample_lod(atlas, linear_sampler, light.cookie_layer, rect, uv, lod);
    return mix(vec3f(1.0), color, intensity);
}
