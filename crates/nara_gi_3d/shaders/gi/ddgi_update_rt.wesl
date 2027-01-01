import package::gi::ddgi_update::{
    MISS, RAYS, begin_probe, depth_matches, finish_probe, incident_light, resolved_depth, scene_bounce, view,
};
import package::gi::numeric::{finite, finite_channels, radiance_rgb, ray_min_distance};
import package::gi::screen::{depth_at, raster_position};

enable wgpu_ray_query;

struct RtGeometryMeta {
    albedo_roughness: vec4f,
    emissive_metallic: vec4f,
    normal_flags: vec4f,
    geometry_refs: vec4u,
}

@group(1) @binding(0) var rt_scene: acceleration_structure;
@group(1) @binding(1) var<storage, read> rt_geo_meta: array<RtGeometryMeta>;

fn trace_rt(relative: vec3f, direction: vec3f) -> vec4f {
    let max_distance = view.lattice.blending.y;
    // Probe and screen coordinates are raster-relative. The TLAS is shared by all views.
    let anchor = vec3f(view.sun_radiance.w, view.sky_horizon.w, view.sky_zenith.w);
    let origin = relative + anchor;
    let t_min = ray_min_distance(origin, 0.01f);
    if !(t_min < max_distance) || !all(finite_channels(vec4f(origin, t_min))) {
        return MISS;
    }
    let layers = u32(view.lattice.scroll.w);
    var rq: ray_query;
    rayQueryInitialize(&rq, rt_scene, RayDesc(0x01u, layers, t_min, max_distance, origin, direction));
    while rayQueryProceed(&rq) {}
    let intersection = rayQueryGetCommittedIntersection(&rq);
    if intersection.kind != 1u {
        return MISS;
    }
    let surface = rt_geo_meta[intersection.instance_custom_data];
    if !intersection.front_face && surface.normal_flags.w == 0.0 {
        // Negative RGB is an internal marker, distinct from the negative distance of a miss.
        return vec4f(-1.0, 0.0, 0.0, intersection.t);
    }
    var normal = -direction;
    let hint = surface.normal_flags.xyz;
    let norm_squared = dot(hint, hint);
    if finite(norm_squared) && norm_squared > 1e-12 {
        normal = select(-hint, hint, intersection.front_face) * inverseSqrt(norm_squared);
    }
    let metallic = surface.emissive_metallic.w;
    let diffuse = saturate(radiance_rgb(surface.albedo_roughness.rgb))
        * (1.0 - saturate(select(0.0, metallic, finite(metallic))));
    let emission = radiance_rgb(surface.emissive_metallic.rgb);
    var radiance = radiance_rgb(emission + diffuse * incident_light(normal));
    // Test current visibility before borrowing outgoing radiance from the previous frame.
    if view.sun_direction_history.w != 0.0 {
        let rel_hit = relative + direction * intersection.t;
        let clip = view.camera.relative_to_clip * vec4f(rel_hit, 1.0);
        let raster = raster_position(view.camera, clip);
        let pixel = vec2i(floor(raster.xy));
        let z = depth_at(view.camera, resolved_depth, pixel);
        if raster.z > 0.0 && depth_matches(view.camera.relative_to_clip, clip, z) {
            radiance = scene_bounce(rel_hit, radiance);
        }
    }
    return vec4f(radiance, intersection.t);
}

@compute @workgroup_size(RAYS)
fn main(@builtin(workgroup_id) slot: vec3u, @builtin(local_invocation_index) lane: u32) {
    let ray = begin_probe(slot, lane);
    var hit = MISS;
    if ray.refresh {
        hit = trace_rt(ray.origin, ray.direction);
    }
    finish_probe(slot, lane, ray, hit);
}
