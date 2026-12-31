import package::gi::screen::{ScreenCamera, depth_at, facing_normal, on_screen, project, unproject};

struct ContactView {
    camera: ScreenCamera,
    toward_light: vec4f,
    settings: vec4f,
    caster: vec4u,
}

@group(0) @binding(0) var<uniform> view: ContactView;
@group(0) @binding(1) var resolved_depth: texture_depth_2d;
@group(0) @binding(2) var mask: texture_storage_2d<r32float, write>;

fn distance_fade(fraction: f32) -> f32 {
    return 1.0 - smoothstep(view.settings.z, 1.0, fraction);
}

fn visibility(pixel: vec2i) -> f32 {
    let depth = depth_at(view.camera, resolved_depth, pixel);
    if depth <= 0.0 || view.caster.x == 0u {
        return 1.0;
    }
    let max_distance = view.settings.x;
    let thickness = view.settings.y;
    let light = view.toward_light.xyz;
    let receiver = unproject(view.camera, pixel, depth);
    let normal = facing_normal(view.camera, resolved_depth, pixel, depth, receiver);
    if dot(normal, light) <= 0.01 {
        return 1.0;
    }
    let start = receiver + normal * min(thickness * 0.1, 0.01);
    let jitter = fract(dot(vec2f(pixel), vec2f(0.75487766, 0.56984029)));
    for (var step = 0u; step < view.caster.y; step += 1u) {
        let t = (f32(step) + 0.5 + 0.5 * jitter) / f32(view.caster.y);
        let position = start + light * (max_distance * t * t);
        let raster = project(view.camera, position);
        let tap = vec2i(floor(raster.xy));
        if raster.z <= 0.0 || raster.z > 1.0 || !on_screen(view.camera, tap) {
            break;
        }
        if all(tap == pixel) {
            continue;
        }
        let scene_z = depth_at(view.camera, resolved_depth, tap);
        if scene_z <= raster.z {
            continue;
        }
        let surface = unproject(view.camera, tap, scene_z);
        let gap = dot(position - surface, view.camera.forward.xyz);
        if gap <= 0.0 || gap > thickness || dot(surface - receiver, normal) <= thickness * 0.08 {
            continue;
        }
        let fade = distance_fade(t * t);
        let edge = 1.0 - smoothstep(thickness * 0.5, thickness, gap);
        return 1.0 - fade * edge * view.settings.w;
    }
    return 1.0;
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    let viewport = view.camera.viewport;
    if any(id.xy >= viewport.zw) { return; }
    let pixel = vec2i(viewport.xy + id.xy);
    textureStore(mask, pixel, vec4f(visibility(pixel)));
}
