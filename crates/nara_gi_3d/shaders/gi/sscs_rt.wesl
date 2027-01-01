import package::gi::numeric::{finite_channels, ray_min_distance};
import package::gi::sscs::{contact_ray, distance_fade, mask, view};

enable wgpu_ray_query;

@group(1) @binding(0) var rt_scene: acceleration_structure;

fn visibility(pixel: vec2i) -> f32 {
    let ray = contact_ray(pixel);
    if !ray.valid {
        return 1.0;
    }
    // Hardware traversal needs the raster-to-TLAS offset instead of a march step count.
    let origin = ray.start + bitcast<vec3f>(view.caster.yzw);
    let distance = view.settings.x;
    let bias = min(ray.bias, distance * 0.25);
    let t_min = ray_min_distance(origin, bias);
    if !(t_min < distance) || !all(finite_channels(vec4f(origin, t_min))) {
        return 1.0;
    }
    let layers = u32(view.toward_light.w);
    var rq: ray_query;
    rayQueryInitialize(&rq, rt_scene, RayDesc(0x01u, layers, t_min, distance, origin, view.toward_light.xyz));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == 1u {
        return 1.0 - distance_fade(hit.t / distance) * view.settings.w;
    }
    return 1.0;
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    let viewport = view.camera.region.active_rect;
    if any(id.xy >= viewport.zw) { return; }
    let pixel = vec2i(viewport.xy + id.xy);
    textureStore(mask, pixel, vec4f(visibility(pixel)));
}
