enable wgpu_ray_query;

@group(1) @binding(0) var rt_scene: acceleration_structure;

fn visibility(pixel: vec2i) -> f32 {
    let view = package::gi::sscs::view;
    let depth = package::gi::screen::depth_at(view.camera, package::gi::sscs::resolved_depth, pixel);
    if depth <= 0.0 || view.caster.x == 0u {
        return 1.0;
    }
    let receiver = package::gi::screen::unproject(view.camera, pixel, depth);
    // Hardware traversal needs the raster origin instead of a march step count.
    let origin = receiver + bitcast<vec3f>(view.caster.yzw);
    let distance = view.settings.x;
    let bias = min(min(view.settings.y * 0.1, 0.01), distance * 0.25);
    var rq: ray_query;
    rayQueryInitialize(&rq, rt_scene, RayDesc(0x01u, 0xffu, bias, distance, origin, view.toward_light.xyz));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == 1u {
        return 1.0 - package::gi::sscs::distance_fade(hit.t / distance) * view.settings.w;
    }
    return 1.0;
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    let viewport = package::gi::sscs::view.camera.viewport;
    if any(id.xy >= viewport.zw) { return; }
    let pixel = vec2i(viewport.xy + id.xy);
    textureStore(package::gi::sscs::mask, pixel, vec4f(visibility(pixel)));
}
