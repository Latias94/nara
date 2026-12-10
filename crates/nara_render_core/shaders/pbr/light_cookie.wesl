import package::core::math::{PI, unit};
import package::pbr::bindings::{DIRECTIONAL, Light, SPOT};
import package::pbr::gi::lightmap_array;
import package::pbr::reflections::ibl_sampler;

fn cookie_projection(light: Light, relative: vec3f) -> vec2f {
    let right = light.projector_right.xyz;
    let up = light.projector_up.xyz;
    if light.kind == DIRECTIONAL {
        // The CPU wraps the camera origin in tile space before narrowing it to f32.
        let tile = vec2f(dot(relative, right), dot(relative, up))
            * vec2f(light.projector_right.w, light.projector_up.w) + light.position_range.xy;
        return fract(vec2f(tile.x, -tile.y) + 0.5);
    }

    let forward = light.direction_outer.xyz;
    let ray = unit(relative - light.position_range.xyz, forward);
    let x = dot(ray, right);
    let y = dot(ray, up);
    let z = dot(ray, forward);
    if light.kind == SPOT {
        return vec2f(x, -y) * (light.projector_right.w / max(z, 1e-6)) + 0.5;
    }

    // Equirectangular point projection. Local -Z is the image center and +Y is the north pole.
    var longitude = 0.0;
    if max(abs(x), abs(z)) > 1e-6 {
        longitude = atan2(x, z);
    }
    return vec2f(longitude / (2.0 * PI) + 0.5, acos(clamp(y, -1.0, 1.0)) / PI);
}

fn light_cookie(light: Light, relative: vec3f) -> vec3f {
    if light.cookie_layer == 0u {
        return vec3f(1.0);
    }

    let intensity = light.shadow_filter.w;
    var uv = cookie_projection(light, relative) * light.cookie_uv.xy + light.cookie_uv.zw;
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

    let origin = vec2f(light.cookie_rect.xy);
    let extent = vec2f(light.cookie_rect.zw);
    // Clamp to texel centers so bilinear filtering stays inside this packed image.
    let texel = origin + clamp(uv * extent, vec2f(0.5), extent - 0.5);
    let atlas_uv = texel / vec2f(textureDimensions(lightmap_array, 0));
    let color = textureSampleLevel(lightmap_array, ibl_sampler, atlas_uv, i32(light.cookie_layer - 1u), 0.0).rgb;
    return mix(vec3f(1.0), color, intensity);
}
