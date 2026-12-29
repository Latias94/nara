enable wgpu_ray_query;

// Qualified WESL references share the stock group 0, workgroup arrays, filtering,
// hysteresis and border mapping without altering the portable entry point.
struct RtGeometryMeta {
    albedo_roughness: vec4f,
    emissive_metallic: vec4f,
    normal_flags: vec4f,
    geometry_refs: vec4u,
}

@group(1) @binding(0) var rt_scene: acceleration_structure;
@group(1) @binding(1) var<storage, read> rt_geo_meta: array<RtGeometryMeta>;

// Reuse the portable proxy shapes, but never march the screen after a hardware miss.
fn trace_miss(origin: vec3f, direction: vec3f, max_distance: f32) -> vec4f {
    var closest = max_distance;
    var radiance = vec3f(0.0);
    var found = false;
    for (var i = 0u; i < package::gi::ddgi_update::influences.counts.y; i += 1u) {
        let proxy = package::gi::ddgi_update::influences.proxies[i];
        let p = package::gi::ddgi_update::to_unit_shape(proxy, origin - proxy.center_box.xyz);
        let d = package::gi::ddgi_update::to_unit_shape(proxy, direction);
        let limit = min(closest, proxy.parameters.w);
        var distance: f32;
        if proxy.center_box.w == 0.0 {
            distance = package::gi::ddgi_update::sphere_hit(p, d);
        } else {
            distance = package::gi::ddgi_update::box_hit(p, d, limit);
        }
        if distance > 0.0 && distance <= limit && (!found || distance < closest) {
            closest = distance;
            radiance = proxy.parameters.rgb;
            found = true;
        }
    }
    let mode = package::gi::ddgi_update::view.ambient.w;
    if mode == 1.0 || mode == 3.0 {
        radiance = select(vec3f(0.0, 0.0, 1.0), vec3f(1.0, 0.0, 0.0), found);
    }
    return vec4f(radiance, clamp(closest / max_distance, 0.001, 1.0));
}

fn trace_rt(relative: vec3f, direction: vec3f) -> vec4f {
    let view = package::gi::ddgi_update::view;
    let max_distance = view.lattice.blending.y;
    // Probe and screen coordinates are raster-relative. The TLAS is shared by all views.
    let anchor = vec3f(view.sun_radiance.w, view.sky_horizon.w, view.sky_zenith.w);
    let origin = relative + anchor;
    var rq: ray_query;
    rayQueryInitialize(&rq, rt_scene, RayDesc(0x01u, 0xffu, 0.01, max_distance, origin, direction));
    while rayQueryProceed(&rq) {}
    let intersection = rayQueryGetCommittedIntersection(&rq);
    if intersection.kind == 1u {
        let surface = rt_geo_meta[intersection.instance_custom_data];
        let hit_pos = origin + direction * intersection.t;
        var normal = -direction;
        let hint = surface.normal_flags.xyz;
        if dot(hint, hint) > 1e-12 {
            normal = normalize(hint);
            if !intersection.front_face {
                normal = -normal;
            }
        }
        let sky = mix(view.sky_horizon.rgb, view.sky_zenith.rgb, max(normal.y, 0.0));
        let sun = view.sun_radiance.rgb * max(dot(view.sun_direction_history.xyz, normal), 0.0);
        var bounce = view.ambient.rgb + sky + sun * (1.0 / 3.14159265);
        // Only borrow depth-tested color history for a currently visible surface.
        if view.sun_direction_history.w != 0.0 {
            let raster = package::gi::screen::project(view.camera, hit_pos - anchor);
            let pixel = vec2i(floor(raster.xy));
            let z = package::gi::screen::depth_at(view.camera, package::gi::ddgi_update::resolved_depth, pixel);
            if z > 0.0 && abs(z - raster.z) <= max(0.004 * z, 0.00005) {
                bounce = package::gi::ddgi_update::scene_bounce(hit_pos - anchor, normal);
            }
        }
        let diffuse = clamp(surface.albedo_roughness.rgb, vec3f(0.0), vec3f(1.0)) * (1.0 - saturate(surface.emissive_metallic.w));
        var radiance = clamp(surface.emissive_metallic.rgb + diffuse * bounce, vec3f(0.0), vec3f(65504.0));
        if view.ambient.w == 1.0 || view.ambient.w == 3.0 {
            radiance = vec3f(0.0, 1.0, 0.0);
        }
        return vec4f(radiance, clamp(intersection.t / max_distance, 0.001, 1.0));
    }
    return trace_miss(relative, direction, max_distance);
}

@compute @workgroup_size(64)
fn main(@builtin(workgroup_id) slot: vec3u, @builtin(local_invocation_index) lane: u32) {
    let lattice = package::gi::ddgi_update::view.lattice;
    let counts = lattice.counts.xyz;
    let local = package::gi::lattice::wrap_index(vec3i(slot) - lattice.scroll.xyz, counts);
    let previous_local = vec3i(local) + lattice.shift.xyz;
    let retained = lattice.oct_phase_valid.w != 0u && all(previous_local >= vec3i(0)) && all(previous_local < vec3i(counts));
    let index = (slot.z * counts.y + slot.y) * counts.x + slot.x;
    let origin = lattice.first_probe_spacing.xyz + vec3f(local) * lattice.first_probe_spacing.w;
    if lane == 0u {
        package::gi::ddgi_update::probe_dirty = package::gi::ddgi_update::dirty_override(origin, lattice.blending.x);
    }
    workgroupBarrier();
    let dirty = package::gi::ddgi_update::probe_dirty;
    // A new toroidal slot must be valid before the resolve can interpolate across it.
    let refresh = !retained || dirty.y != 0.0 || index % 4u == lattice.oct_phase_valid.z;
    if refresh {
        let y = 1.0 - 2.0 * (f32(lane) + 0.5) / f32(package::gi::ddgi_update::RAYS);
        let phase = fract(f32(index) * 0.75487766) * 6.2831853;
        let angle = f32(lane) * 2.39996323 + phase;
        let r = sqrt(max(0.0, 1.0 - y * y));
        let direction = vec3f(r * cos(angle), y, r * sin(angle));
        package::gi::ddgi_update::ray_directions[lane] = vec4f(direction, 0.0);
        package::gi::ddgi_update::ray_results[lane] = trace_rt(origin, direction);
    }
    workgroupBarrier();
    let ir_oct = lattice.oct_phase_valid.x;
    let distance_oct = lattice.oct_phase_valid.y;
    let ir_origin = package::gi::lattice::tile_origin(slot, counts, ir_oct);
    let distance_origin = package::gi::lattice::tile_origin(slot, counts, distance_oct);
    for (var index_in_tile = lane; index_in_tile < ir_oct * ir_oct; index_in_tile += package::gi::ddgi_update::RAYS) {
        let texel = vec2u(index_in_tile % ir_oct, index_in_tile / ir_oct);
        let pixel = vec2i(ir_origin + vec2u(1u) + texel);
        var value = vec4f(0.0);
        if retained {
            value = textureLoad(package::gi::ddgi_update::previous_irradiance, pixel, 0);
        }
        if refresh {
            let sample = package::gi::ddgi_update::irradiance(texel, ir_oct);
            let adaptive = package::gi::ddgi_update::adaptive_hysteresis(sample.rgb, value.rgb, lattice.blending.x);
            value = mix(sample, value, min(adaptive, dirty.x) * value.a);
        }
        package::gi::ddgi_update::tile_scratch[index_in_tile] = value;
        textureStore(package::gi::ddgi_update::current_irradiance, pixel, value);
    }
    workgroupBarrier();
    for (var b = lane; b < 4u * ir_oct + 4u; b += package::gi::ddgi_update::RAYS) {
        let map = package::gi::ddgi_update::border_mapping(b, ir_oct);
        textureStore(package::gi::ddgi_update::current_irradiance, vec2i(ir_origin + map.xy), package::gi::ddgi_update::tile_scratch[map.z]);
    }
    workgroupBarrier();
    for (var index_in_tile = lane; index_in_tile < distance_oct * distance_oct; index_in_tile += package::gi::ddgi_update::RAYS) {
        let texel = vec2u(index_in_tile % distance_oct, index_in_tile / distance_oct);
        let pixel = vec2i(distance_origin + vec2u(1u) + texel);
        var value = vec4f(0.0);
        if retained {
            value = textureLoad(package::gi::ddgi_update::previous_distance, pixel, 0);
        }
        if refresh {
            value = mix(package::gi::ddgi_update::distance_moments(texel, distance_oct), value, dirty.x * value.a);
        }
        package::gi::ddgi_update::tile_scratch[index_in_tile] = value;
        textureStore(package::gi::ddgi_update::current_distance, pixel, value);
    }
    workgroupBarrier();
    for (var b = lane; b < 4u * distance_oct + 4u; b += package::gi::ddgi_update::RAYS) {
        let map = package::gi::ddgi_update::border_mapping(b, distance_oct);
        textureStore(package::gi::ddgi_update::current_distance, vec2i(distance_origin + map.xy), package::gi::ddgi_update::tile_scratch[map.z]);
    }
}
