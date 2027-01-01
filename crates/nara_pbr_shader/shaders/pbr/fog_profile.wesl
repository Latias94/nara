import package::core::math::unit;

struct ViewFog {
    color_mode: vec4f,
    profile: vec4f,
    sun_color: vec4f,
    sun_direction: vec4f,
    near_center: vec4f, // Raster-relative near center and linear exposure multiplier.
}

struct FogCamera {
    eye: vec4f,
    forward: vec4f,
    settings: ViewFog,
}

fn mean_height_density(start: f32, end: f32, base: f32, falloff: f32) -> f32 {
    if falloff <= 0.0 {
        return 1.0;
    }
    let low = clamp(min(start, end) - base, -1.0e20, 1.0e20);
    let high = clamp(max(start, end) - base, -1.0e20, 1.0e20);
    if high <= 0.0 {
        return 1.0;
    }
    let first = max(low, 0.0);
    let span = (high - first) * falloff;
    // Integrate the exponential over the part above the base. Use the limit for short spans.
    var above = exp(-first * falloff);
    if span > 0.001 {
        above *= (1.0 - exp(-span)) / span;
    } else {
        above *= 1.0 - span * 0.5;
    }
    if low >= 0.0 {
        return above;
    }
    return mix(1.0, above, high / max(high - low, 1e-20));
}

// Position, eye and fog settings share one origin. Mesh passes use camera-relative inputs.
// eye.w is nonzero for a perspective view. Orthographic rays start on the near plane.
fn fog_path(position: vec3f, fog: ViewFog, eye: vec4f, forward: vec3f) -> vec4f {
    let mode = fog.color_mode.w;
    if mode == 0.0 {
        return vec4f(forward, 1.0);
    }

    var direction = forward;
    var distance = max(dot(position - fog.near_center.xyz, direction), 0.0);
    var start_height = position.y - direction.y * distance;
    if eye.w != 0.0 {
        let eye_to_pixel = position - eye.xyz;
        distance = length(eye_to_pixel);
        direction = unit(eye_to_pixel, direction);
        start_height = eye.y;
    }
    let height_density = mean_height_density(start_height, position.y, fog.profile.x, fog.profile.y);
    let path = min(distance, 1.0e20) * height_density;

    var amount = 0.0;
    if mode == 1.0 {
        let span = fog.profile.w - fog.profile.z;
        if span > 0.0 {
            amount = clamp((path - fog.profile.z) / span, 0.0, 1.0);
        } else {
            amount = select(0.0, 1.0, path >= fog.profile.z);
        }
    } else {
        var optical_depth = clamp(fog.profile.z * path, 0.0, 100.0);
        if mode == 3.0 {
            optical_depth *= optical_depth;
        }
        amount = 1.0 - exp(-optical_depth);
    }
    return vec4f(direction, 1.0 - amount);
}

fn fog_scattering(path: vec4f, fog: ViewFog) -> vec3f {
    let toward_sun = clamp(dot(path.xyz, fog.sun_direction.xyz), 0.0, 1.0);
    let aligned = toward_sun * toward_sun;
    let lobe = aligned * aligned;
    let in_scattering = fog.sun_color.rgb * (lobe * lobe);
    return (fog.color_mode.rgb + in_scattering) * (1.0 - path.w);
}

fn apply_fog_with(shaded: vec3f, position: vec3f, fog: ViewFog, eye: vec4f, forward: vec3f) -> vec3f {
    let path = fog_path(position, fog, eye, forward);
    return (shaded * path.w + fog_scattering(path, fog)) * fog.near_center.w;
}
