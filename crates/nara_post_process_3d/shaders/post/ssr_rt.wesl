enable wgpu_ray_query;

struct RtGeometryMeta {
    albedo_roughness: vec4f,
    emissive_metallic: vec4f,
    normal_flags: vec4f,
    geometry_refs: vec4u,
}

@group(1) @binding(0) var rt_scene: acceleration_structure;
@group(1) @binding(1) var<storage, read> rt_geo_meta: array<RtGeometryMeta>;

// Invert the stereographic projection of a unit quaternion. The history flag's
// sign carries parity for mirrored cameras without changing its zero test.
fn to_world(v: vec3f) -> vec3f {
    let camera = package::post::camera_inputs::camera;
    let p = vec3f(camera.extra.zw, camera.tilt.w);
    let r2 = dot(p, p);
    let q = vec4f(2.0 * p, 1.0 - r2) / (1.0 + r2);
    let x = select(v.x, -v.x, (bitcast<u32>(camera.extra.y) >> 31u) != 0u);
    let local = vec3f(x, v.yz);
    return local + 2.0 * cross(q.xyz, cross(q.xyz, local) + q.w * local);
}

// Recover shaded radiance when a coarse screen march skipped a visible hit.
// Away from the screen only emission is known. Leave the environment in place
// when neither source supplies radiance instead of fabricating ambient light.
fn hit_radiance(position: vec3f, emission: vec3f) -> vec4f {
    let camera = package::post::camera_inputs::camera;
    let clip = camera.projection * vec4f(position, 1.0);
    if package::post::finite::finite_vector(clip) && clip.w > 1e-6 {
        let uv = package::post::ssr::viewport_uv(clip.xy / clip.w);
        if all(uv >= vec2f(0.0)) && all(uv < vec2f(1.0)) {
            let raster = package::post::ssr::raster_pixel(uv);
            let z = package::post::camera_inputs::depth_at(vec2i(floor(raster)));
            let gap = abs(package::post::camera_inputs::linear_depth(z) + position.z);
            if z > 0.0 && gap <= camera.parameters.y {
                let scene = package::post::camera_inputs::scene_sample(raster);
                return vec4f(scene.rgb, 1.0);
            }
        }
    }
    let color = package::post::sanitize::sanitize_post_color(vec4f(emission, 1.0), 0.0);
    return select(vec4f(0.0), color, any(color.rgb > vec3f(0.0)));
}

fn hybrid(pixel: vec2f, z: f32, surface: vec4f) -> vec4f {
    // Reuse the entire portable march, anisotropic lobes and temporal filtering.
    let screen = package::post::ssr::reflect_scene(pixel, z, surface);
    let camera = package::post::camera_inputs::camera;
    let distance = camera.parameters.z;
    let layers = u32(fract(camera.parameters.x) * 256.0);
    if abs(screen.a) >= 1.0 || layers == 0u {
        return screen;
    }
    let uv = (pixel - camera.viewport.xy) / camera.viewport.zw;
    let eye_pos = package::post::camera_inputs::view_position(uv, z);
    let incident = package::post::camera_inputs::view_incident(eye_pos);
    let normal = package::core::math::unit(surface.xyz, vec3f(0.0, 0.0, 1.0));
    let ray = reflect(incident, normal);
    let direction = package::core::math::unit(to_world(ray), vec3f(0.0));
    let bias = max(min(camera.parameters.y * 0.15, 0.025), 0.002 * max(-eye_pos.z, 1.0));
    let start = eye_pos + normal * bias;
    let origin = camera.tilt.xyz + to_world(start);
    let origin_mag = max(abs(origin.x), max(abs(origin.y), abs(origin.z)));
    let t_min = max(max(0.02, bias), origin_mag * 1e-5);
    let valid_ray = package::post::finite::finite_vector(vec4f(origin, t_min))
        && package::post::finite::finite_vector(vec4f(direction, distance))
        && t_min < distance && dot(direction, direction) > 0.0;
    if !valid_ray {
        return screen;
    }
    var rq: ray_query;
    rayQueryInitialize(&rq, rt_scene, RayDesc(0x01u, layers, t_min, distance, origin, direction));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == 1u && package::post::finite::finite_scalar(hit.t) {
        let material = rt_geo_meta[hit.instance_custom_data];
        // Stay in view space for reprojection to avoid subtracting large world coordinates.
        let position = start + ray * hit.t;
        let color = hit_radiance(position, material.emissive_metallic.rgb);
        let sample = package::post::ssr::ReflectionHit(color, position);
        let filtered = package::post::ssr::filter_reflection(sample, eye_pos, normal, color, surface.w);
        // Screen RGB already includes the smooth edge fade. Fill only missing coverage.
        let coverage = abs(screen.a);
        let combined = coverage + (1.0 - coverage) * filtered.a;
        return vec4f(screen.rgb + (1.0 - coverage) * filtered.rgb,
            package::post::ssr::signed_confidence(combined, surface.w));
    }
    return screen;
}

@compute @workgroup_size(8, 8)
fn cs_ssr(@builtin(global_invocation_id) id: vec3u) {
    let camera = package::post::camera_inputs::camera;
    if any(id.xy >= vec2u(camera.viewport.zw)) {
        return;
    }
    let pixel = vec2i(id.xy) + vec2i(camera.viewport.xy);
    let z = package::post::camera_inputs::depth_at(pixel);
    let surface = package::post::camera_inputs::aux_at(pixel);
    var reflection = vec4f(0.0);
    if package::post::ssr::eligible(z, surface) {
        reflection = hybrid(vec2f(pixel) + 0.5, z, surface);
    }
    textureStore(package::post::ssr::reflection_current, vec2i(id.xy), reflection);
}
