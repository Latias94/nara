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

fn hybrid(pixel: vec2f, z: f32, surface: vec4f) -> vec4f {
    // Reuse the entire portable march, anisotropic lobes and temporal filtering.
    let screen = package::post::ssr::reflect_scene(pixel, z, surface);
    let camera = package::post::camera_inputs::camera;
    let distance = camera.parameters.z;
    if screen.a != 0.0 || distance <= 0.02 {
        return screen;
    }
    let uv = (pixel - camera.viewport.xy) / camera.viewport.zw;
    let eye_pos = package::post::ssr::view_position(uv, z);
    let incident = select(vec3f(0.0, 0.0, -1.0), normalize(eye_pos), camera.projection[2].w != 0.0);
    let normal = normalize(surface.xyz);
    let direction = normalize(to_world(reflect(incident, normal)));
    let bias = min(camera.parameters.y * 0.15, 0.025);
    let origin = camera.tilt.xyz + to_world(eye_pos + normal * bias);
    var rq: ray_query;
    rayQueryInitialize(&rq, rt_scene, RayDesc(0x01u, 0xffu, 0.02, distance, origin, direction));
    while rayQueryProceed(&rq) {}
    let hit = rayQueryGetCommittedIntersection(&rq);
    if hit.kind == 1u {
        let material = rt_geo_meta[hit.instance_custom_data];
        let diffuse = material.albedo_roughness.rgb * (1.0 - saturate(material.emissive_metallic.w));
        var n = -direction;
        let hint = material.normal_flags.xyz;
        if dot(hint, hint) > 1e-12 {
            n = normalize(select(-hint, hint, hit.front_face));
        }
        // Neutral hemispherical ambient for hits with no visible lighting sample.
        let radiance = material.emissive_metallic.rgb + diffuse * (0.08 + 0.22 * saturate(n.y));
        return vec4f(clamp(radiance, vec3f(0.0), vec3f(65504.0)), package::post::ssr::signed_confidence(1.0, surface.w));
    }
    return vec4f(0.0);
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
