import package::gi::lattice::{Lattice, oct_uv, tile_origin, wrap_index};
import package::gi::screen::{ScreenCamera, depth_at, facing_normal, on_screen, unproject};

struct Resolve {
    camera: ScreenCamera,
    near: Lattice,
    far: Lattice,
    settings: vec4f,
}

@group(0) @binding(0) var<uniform> view: Resolve;
@group(0) @binding(1) var resolved_depth: texture_depth_2d;
@group(0) @binding(2) var screen_indirect: texture_2d<f32>;
@group(0) @binding(3) var near_irradiance: texture_2d<f32>;
@group(0) @binding(4) var near_distance: texture_2d<f32>;
@group(0) @binding(5) var far_irradiance: texture_2d<f32>;
@group(0) @binding(6) var far_distance: texture_2d<f32>;
@group(0) @binding(7) var indirect: texture_storage_2d<rgba16float, write>;

fn oct_sample(map: texture_2d<f32>, origin: vec2u, oct: u32, direction: vec3f) -> vec4f {
    let coordinate = clamp(oct_uv(direction) * f32(oct) - 0.5, vec2f(0.0), vec2f(f32(oct - 1u)));
    let a = vec2u(coordinate);
    let b = min(a + 1u, vec2u(oct - 1u));
    let t = fract(coordinate);
    let bottom = mix(textureLoad(map, vec2i(origin + a), 0), textureLoad(map, vec2i(origin + vec2u(b.x, a.y)), 0), t.x);
    let top = mix(textureLoad(map, vec2i(origin + vec2u(a.x, b.y)), 0), textureLoad(map, vec2i(origin + b), 0), t.x);
    return mix(bottom, top, t.y);
}

fn cascade(lattice: Lattice, irradiance: texture_2d<f32>, distances: texture_2d<f32>, point: vec3f, normal: vec3f) -> vec4f {
    let spacing = lattice.first_probe_spacing.w;
    let position = (point - lattice.first_probe_spacing.xyz) / spacing;
    let end = vec3f(lattice.counts.xyz - 1u);
    let edge = min(position, end - position);
    let blend = clamp(min(edge.x, min(edge.y, edge.z)), 0.0, 1.0);
    if blend <= 0.0 {
        return vec4f(0.0);
    }
    let first = vec3i(floor(position));
    let frac = fract(position);
    var sum = vec3f(0.0);
    var total = 0.0;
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
        let weight = trilinear.x * trilinear.y * trilinear.z * visibility * backface * irr.a * moments.a;
        sum += irr.rgb * weight;
        total += weight;
    }
    let coverage = blend * clamp(total * 4.0, 0.0, 1.0);
    return vec4f(sum / max(total, 1e-5), coverage);
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    if any(id.xy >= textureDimensions(indirect)) {
        return;
    }
    let pixel = vec2i(id.xy);
    let z = depth_at(view.camera, resolved_depth, pixel);
    if z <= 0.0 || !on_screen(view.camera, pixel) {
        textureStore(indirect, pixel, vec4f(0.0, 0.0, 0.0, 1.0));
        return;
    }
    let screen = textureLoad(screen_indirect, min(pixel, vec2i(textureDimensions(screen_indirect)) - 1), 0);
    var result = screen;
    if view.settings.z > 0.0 {
        let point = unproject(view.camera, pixel, z);
        let normal = facing_normal(view.camera, resolved_depth, pixel, z, point);
        if any(normal != vec3f(0.0)) {
            let toward_eye = select(-view.camera.forward.xyz, normalize(view.camera.eye.xyz - point), view.camera.eye.w != 0.0);
            let biased = point + normal * view.settings.x + toward_eye * view.settings.y;
            let fine = cascade(view.near, near_irradiance, near_distance, biased, normal);
            var probes: vec3f;
            if fine.a >= 0.9999 {
                probes = fine.rgb * view.settings.z;
            } else {
                let coarse = cascade(view.far, far_irradiance, far_distance, biased, normal);
                probes = mix(coarse.rgb * coarse.a, fine.rgb, fine.a) * view.settings.z;
            }
            // Screen bounce has first claim on overlapping radiance.
            result = vec4f(max(screen.rgb, probes), screen.a);
        }
    }
    let rgb = clamp(select(vec3f(0.0), result.rgb, result.rgb == result.rgb), vec3f(0.0), vec3f(65504.0));
    textureStore(indirect, pixel, vec4f(rgb, result.a));
}
