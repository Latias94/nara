import package::gi::lattice::{Lattice, oct_uv, tile_origin, wrap_index};
import package::gi::numeric::{finite, radiance_rgb};
import package::gi::screen::{ScreenCamera, depth_at, facing_normal, on_screen, unproject};

struct Coverage {
    info: vec4f,
    volumes: array<mat4x4f, 16>,
}

struct Resolve {
    camera: ScreenCamera,
    near: Lattice,
    far: Lattice,
    settings: vec4f,
    environment: Coverage,
}

@group(0) @binding(0) var<uniform> view: Resolve;
@group(0) @binding(1) var resolved_depth: texture_depth_2d;
@group(0) @binding(2) var screen_indirect: texture_2d<f32>;
@group(0) @binding(3) var near_irradiance: texture_2d<f32>;
@group(0) @binding(4) var near_distance: texture_2d<f32>;
@group(0) @binding(5) var far_irradiance: texture_2d<f32>;
@group(0) @binding(6) var far_distance: texture_2d<f32>;
@group(0) @binding(7) var indirect: texture_storage_2d<rgba16float, write>;
@group(0) @binding(8) var probe_sampler: sampler;

fn oct_sample(map: texture_2d<f32>, origin: vec2u, oct: u32, direction: vec3f) -> vec4f {
    let uv = (vec2f(origin) + 1.0 + oct_uv(direction) * f32(oct)) / vec2f(textureDimensions(map));
    return textureSampleLevel(map, probe_sampler, uv, 0.0);
}

fn cascade(lattice: Lattice, irradiance: texture_2d<f32>, distances: texture_2d<f32>, point: vec3f, normal: vec3f) -> vec4f {
    let spacing = lattice.first_probe_spacing.w;
    let position = (point - lattice.first_probe_spacing.xyz) / spacing;
    let end = vec3f(lattice.counts.xyz - 1u);
    let edge = min(position, end - position);
    let blend = clamp(min(edge.x, min(edge.y, edge.z)), 0.0, 1.0);
    if !(blend > 0.0) {
        return vec4f(0.0);
    }
    let first = vec3i(floor(position));
    let frac = fract(position);
    var sum = vec3f(0.0);
    var total = 0.0;
    var valid_weight = 0.0;
    for (var i = 0u; i < 8u; i += 1u) {
        let corner = vec3u(i & 1u, (i >> 1u) & 1u, i >> 2u);
        let local = first + vec3i(corner);
        let slot = wrap_index(local + lattice.scroll.xyz, lattice.counts.xyz);
        let from_probe = point - (lattice.first_probe_spacing.xyz + vec3f(local) * spacing);
        let distance = length(from_probe);
        let direction = select(normal, from_probe / max(distance, 1e-6), distance > 1e-6);
        let irr_oct = lattice.oct_phase_valid.x;
        let dist_oct = lattice.oct_phase_valid.y;
        let irr = oct_sample(irradiance, tile_origin(slot, lattice.counts.xyz, irr_oct), irr_oct, normal);
        let moments = oct_sample(distances, tile_origin(slot, lattice.counts.xyz, dist_oct), dist_oct, direction);
        let excess = max(distance / lattice.blending.y - moments.x, 0.0);
        let variance = max(moments.y - moments.x * moments.x, 1e-5);
        let visibility = pow(variance / (variance + excess * excess), 3.0);
        let backface = clamp(0.5 - 0.5 * dot(normal, direction), 0.05, 1.0);
        let trilinear = select(1.0 - frac, frac, corner == vec3u(1u));
        // Occlusion reduces radiance, never the spatial support of a seeded lattice.
        let initialized = trilinear.x * trilinear.y * trilinear.z * irr.a * moments.a;
        valid_weight += initialized;
        let weight = initialized * visibility * backface;
        sum += irr.rgb * weight;
        total += weight;
    }
    let coverage = blend * clamp(valid_weight * 4.0, 0.0, 1.0);
    return vec4f(sum / max(total, 1e-5), coverage);
}

fn environment_at(point: vec3f) -> bool {
    if view.environment.info.y > 0.0 {
        return true;
    }
    for (var i = 0u; i < u32(view.environment.info.x); i += 1u) {
        let volume = view.environment.volumes[i];
        let inverse_axes = mat3x3f(volume[0].xyz, volume[1].xyz, volume[2].xyz);
        if all(abs(inverse_axes * (point - volume[3].xyz)) < vec3f(1.0)) {
            return true;
        }
    }
    return false;
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    let viewport = view.camera.region.active_rect;
    if any(id.xy >= viewport.zw) { return; }
    let pixel = vec2i(viewport.xy + id.xy);
    let z = depth_at(view.camera, resolved_depth, pixel);
    if z <= 0.0 || !on_screen(view.camera, pixel) {
        textureStore(indirect, pixel, vec4f(0.0, 0.0, 0.0, 1.0));
        return;
    }
    let raw = textureLoad(screen_indirect, min(pixel, vec2i(textureDimensions(screen_indirect)) - 1), 0);
    let screen = vec4f(radiance_rgb(raw.rgb), saturate(select(1.0, raw.a, finite(raw.a))));
    let point = unproject(view.camera, pixel, z);
    var probes = vec3f(0.0);
    if view.settings.z > 0.0 {
        let normal = facing_normal(view.camera, resolved_depth, pixel, z, point);
        if any(normal != vec3f(0.0)) {
            let to_eye = view.camera.eye.xyz - point;
            let eye_distance = length(to_eye);
            var toward_eye = -view.camera.forward.xyz;
            if view.camera.eye.w != 0.0 && finite(eye_distance) && eye_distance > 1e-6 {
                toward_eye = to_eye / eye_distance;
            }
            let biased = point + normal * view.settings.x + toward_eye * view.settings.y;
            let fine = cascade(view.near, near_irradiance, near_distance, biased, normal);
            if fine.a >= 0.9999 {
                probes = fine.rgb;
            } else {
                let coarse = cascade(view.far, far_irradiance, far_distance, biased, normal);
                probes = mix(coarse.rgb * coarse.a, fine.rgb, fine.a);
            }
        }
    }
    // Keep one diffuse bounce where screen and probe estimates overlap.
    var result = vec4f(max(screen.rgb, probes * view.settings.z), screen.a);
    let mode = view.settings.w;
    if mode == 1.0 || mode == 3.0 {
        // Direct and probe screen estimates overlap. Keep the stronger one and
        // preserve the proxy share even when direct bounce is bright.
        let peak = max(0.0, max(screen.r, max(screen.g, screen.b)));
        let direct_screen = peak / (peak + 0.05);
        let proxy_w = clamp(probes.r, 0.0, 1.0);
        let screen_w = max(clamp(probes.g, 0.0, 1.0), direct_screen);
        let weights = vec2f(proxy_w, screen_w) / max(1.0, proxy_w + screen_w);
        let remaining = clamp(1.0 - weights.x - weights.y, 0.0, 1.0);
        let environment = environment_at(point);
        let fallback = vec3f(1.0, 0.45, 0.0);
        let static_color = select(fallback, vec3f(0.0, 0.2, 1.0), environment);
        let sources = vec3f(weights, 0.0) + static_color * remaining;
        let missing = select(fallback * remaining, vec3f(0.0), environment);
        result = vec4f(select(sources, missing, mode == 3.0), screen.a);
    } else if mode == 2.0 {
        result = vec4f(probes, screen.a);
    } else if view.settings.z == 0.0 && !environment_at(point) {
        result = vec4f(max(screen.rgb, vec3f(view.environment.info.z)), screen.a);
    }
    textureStore(indirect, pixel, vec4f(radiance_rgb(result.rgb), result.a));
}
