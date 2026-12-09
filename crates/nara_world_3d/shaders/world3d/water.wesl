import package::core::math::{PI, unit};
import package::pbr::brdf::{direct_brdf, fresnel};
import package::world3d::lighting::{
    WorldView, sky_radiance, to_eye, unshadowed_sun, world_cloud_visibility, world_fog,
    world_visibility,
};

struct Water {
    view: WorldView,
    inv_view_proj: mat4x4f,
    world_from_local: mat4x4f,
    normal_from_local: mat3x3f,
    world_normal_to_view: mat3x3f,
    viewport: vec4f,
    scene_bounds: vec4f,
    attachment: vec4f, // Dimensions and inverse dimensions.
    geometry: vec4f, // XZ size, subdivisions, amplitude.
    phase: vec4f, // Three phases and the base wave number.
    shallow: vec4f,
    deep: vec4f,
    absorption: vec4f,
    foam: vec4f, // RGB and contact depth.
    optical: vec4f, // Refraction strength, F0, roughness, planar reflection available.
    subsurface: vec4f,
    ocean: vec4f, // Inverse patch sizes and whitecap strength.
    wave: vec4f, // Jacobian threshold, clock, caustic strength and FFT resolution.
    clipmap: vec4f, // Local camera XZ, smallest grid step and outer radius.
    foam_region: vec4f,
    control: vec4u, // FFT mode, foam layer, interactor count and clipmap ring count.
    ssr_strength: vec4f,
}

@group(0) @binding(0) var<uniform> surface: Water;
@group(0) @binding(1) var opaque_color: texture_2d<f32>;
@group(0) @binding(2) var opaque_depth: texture_depth_2d;
@group(0) @binding(3) var planar_reflection: texture_2d<f32>;
@group(0) @binding(4) var reflection_sampler: sampler;
@group(0) @binding(5) var ocean_displacement: texture_2d_array<f32>;
@group(0) @binding(6) var ocean_normal: texture_2d_array<f32>;
@group(0) @binding(7) var ocean_sampler: sampler;
@group(0) @binding(8) var foam_history: texture_2d_array<f32>;
@group(0) @binding(9) var<storage, read> interactors: array<WakeInteractor>;
@group(0) @binding(10) var<uniform> local_lights: LocalLights;

struct LocalLight {
    position_range: vec4f,
    direction_outer: vec4f, // Negative outer cosine marks a point light.
    radiance_inner: vec4f,
}

struct LocalLights {
    count: vec4u,
    lights: array<LocalLight, 64>,
}

struct LocalWaterLighting {
    specular: vec3f,
    diffuse: vec3f,
}

fn local_water_lighting(world: vec3f, n: vec3f, v: vec3f, f0: vec3f) -> LocalWaterLighting {
    var specular = vec3f(0.0);
    var diffuse = vec3f(0.0);
    for (var i = 0u; i < local_lights.count.x; i += 1u) {
        let light = local_lights.lights[i];
        let delta = light.position_range.xyz - world;
        let distance = length(delta);
        if distance <= 0.0001 || distance >= light.position_range.w || dot(n, delta) <= 0.0 {
            continue;
        }
        let l = delta / distance;
        // Use the same smooth range window and spotlight cone as the opaque PBR pass.
        let q = distance / light.position_range.w;
        let window = 1.0 - q * q * q * q;
        var attenuation = window * window / max(distance * distance, 0.01);
        let outer = light.direction_outer.w;
        if outer >= 0.0 {
            let cone = clamp((dot(-l, light.direction_outer.xyz) - outer) /
                max(light.radiance_inner.w - outer, 0.00001), 0.0, 1.0);
            attenuation *= cone * cone;
        }
        let incoming = light.radiance_inner.rgb * attenuation;
        specular += direct_brdf(vec3f(0.0), f0, 1.0, surface.optical.z, n, v, l) * incoming;
        diffuse += incoming * (max(dot(n, l), 0.0) / PI);
    }
    return LocalWaterLighting(specular, diffuse);
}

struct WaterVertex {
    @invariant @builtin(position) position: vec4f,
    @location(0) world: vec3f,
    @location(1) xz: vec2f,
    @location(2) crest_height: f32,
}

struct Wave {
    displacement: vec3f,
    dx: vec3f,
    dz: vec3f,
}

fn gerstner(octave: u32, xz: vec2f) -> Wave {
    let directions = array(vec2f(0.8, 0.6), vec2f(-0.6, 0.8), vec2f(0.28, -0.96));
    let frequency = array(1.0, 1.91, 3.23);
    let amplitude = array(0.55, 0.29, 0.16);
    let d = directions[octave];
    let k = surface.phase.w * frequency[octave];
    let a = surface.geometry.w * amplitude[octave];
    let horizontal = min(a * 0.50, 0.24 / max(k, 0.0001));
    let phase = k * dot(d, xz) - surface.phase[octave];
    let s = sin(phase);
    let c = cos(phase);
    let derivative = vec3f(-d.x * horizontal * s, a * c, -d.y * horizontal * s) * k;
    return Wave(vec3f(d.x * horizontal * c, a * s, d.y * horizontal * c), derivative * d.x, derivative * d.y);
}

struct WakeInteractor {
    position_radius: vec4f,
    axis_half_height: vec4f,
    velocity_strength: vec4f,
    params: vec4f,
}

struct Wake {
    height: f32,
    gradient: vec3f,
    foam: f32,
}

fn kelvin_wake(interactor: WakeInteractor, world: vec3f, up: vec3f, seconds: f32) -> Wake {
    let empty = Wake(0.0, vec3f(0.0), 0.0);
    let strength = clamp(interactor.params.y, 0.0, 4.0);
    if strength == 0.0 {
        return empty;
    }
    let relative = world - interactor.position_radius.xyz;
    let radius = clamp(interactor.position_radius.w, 0.2, 20.0);
    let falloff = clamp(interactor.params.x, 0.0, 12.0);
    let axis = interactor.axis_half_height;
    let half_height = clamp(axis.w, 0.0, 24.0);
    let immersion = radius + falloff + half_height * abs(dot(axis.xyz, up));
    let contact = 1.0 - smoothstep(0.5 * immersion, immersion, abs(dot(up, relative)));
    if contact <= 0.0 || dot(relative, relative) > 14500.0 {
        return empty;
    }
    let velocity = clamp(interactor.velocity_strength.xyz, vec3f(-100.0), vec3f(100.0));
    let horizontal_velocity = velocity - up * dot(up, velocity);
    let speed = length(horizontal_velocity);
    if speed <= 0.2 {
        return empty;
    }
    let direction = horizontal_velocity / speed;
    let lateral_axis = cross(up, direction);
    let stern = half_height * abs(dot(axis.xyz, direction));
    let aft = -dot(direction, relative) - stern;
    let reach = clamp(speed * 4.0 + 5.0 * radius + falloff, 4.0, 100.0);
    if aft <= 0.0 || aft >= reach {
        return empty;
    }
    let side = dot(relative, lateral_axis);
    let beam = radius + half_height * abs(dot(axis.xyz, lateral_axis));
    // The envelope follows the deep-water Kelvin cusp at asin(1/3) from the track.
    let cusp = beam * 0.45 + aft * 0.35355339;
    let distance_from_arm = abs(abs(side) - cusp);
    let arm_width = 0.35 + 0.38 * beam + 0.065 * aft;
    let arm = 1.0 - smoothstep(0.12 * arm_width, arm_width, distance_from_arm);
    let wash = 1.0 - smoothstep(0.18 * beam, 0.7 + 0.65 * beam + 0.04 * aft, abs(side));
    let envelope = smoothstep(0.0, radius, aft) * (1.0 - smoothstep(0.3 * reach, reach, aft));
    let k = clamp(9.81 / max(0.33 * speed * speed, 0.6), 0.45, 9.0);
    // The divergent crests run obliquely across each arm of the cusp.
    let phase = k * (0.58 * aft + 0.82 * abs(side));
    let amplitude = min(0.3, 0.025 * speed) * strength * contact * envelope * arm;
    let gradient = k * (-0.58 * direction + 0.82 * sign(side) * lateral_axis);
    let bubbles = 0.64 + 0.36 * sin(3.3 * aft - 4.1 * seconds + sin(8.0 * side));
    let crest = smoothstep(0.0, 0.9, cos(phase));
    let foam = clamp(strength * contact * envelope * (0.72 * arm * crest + 0.67 * wash * bubbles), 0.0, 1.0);
    return Wake(amplitude * cos(phase), -amplitude * sin(phase) * gradient, foam);
}

fn water_wake(world: vec3f, up: vec3f) -> Wake {
    var result = Wake(0.0, vec3f(0.0), 0.0);
    for (var i = 0u; i < surface.control.z; i += 1u) {
        let wake = kelvin_wake(interactors[i], world, up, surface.wave.y);
        result.height += wake.height;
        result.gradient += wake.gradient;
        result.foam = max(result.foam, wake.foam);
    }
    return result;
}

fn ocean_uv(xz: vec2f, inverse_patch: f32, resolution: f32) -> vec2f {
    return xz * inverse_patch + 0.5 / resolution;
}

fn cascade_weight(inverse_patch: vec3f, resolution: f32, cascade: u32, distance: f32, footprint: f32) -> f32 {
    let patch_size = 1.0 / inverse_patch[cascade];
    let far_scale = vec3f(45.0, 9.0, 7.0);
    let far_min = vec3f(480.0, 40.0, 10.0);
    let far_max = vec3f(2400.0, 280.0, 80.0);
    let far = clamp(patch_size * far_scale[cascade], far_min[cascade], far_max[cascade]);
    let minimum_wavelength = 2.5 * patch_size / resolution;
    let maximum_wavelength = select(2.5 / (inverse_patch[max(cascade, 1u) - 1u] * resolution),
        patch_size, cascade == 0u);
    return (1.0 - smoothstep(0.22 * far, far, distance)) *
        (1.0 - smoothstep(0.20 * minimum_wavelength, 0.50 * maximum_wavelength, footprint));
}

fn crest_coverage(jacobian: f32, threshold: f32) -> f32 {
    return 1.0 - smoothstep(threshold - 0.17, min(threshold + 0.28, 0.995), jacobian);
}

fn clipmap_vertex(grid: vec2f, divisions: f32, ring: u32) -> vec2f {
    let step = surface.clipmap.z * f32(1u << ring);
    let eye = surface.clipmap.xy;
    let fine_anchor = floor(eye / step);
    let center = fine_anchor * step;
    let radius = max(abs(grid.x), abs(grid.y));
    let outer = 0.5 * divisions;
    let point = grid * step;
    if ring + 1u == surface.control.w {
        // Round the last ring while leaving its inner edge aligned with the preceding grid.
        let circular = point * (radius / max(length(grid), 1e-5));
        return center + mix(point, circular, smoothstep(0.55 * outer, outer, radius));
    }
    // Snap only odd world-space lattice vertices toward their preceding even neighbor so
    // adjacent vertices remain strictly monotonic across all four anchor parities (zero flips).
    let coarse = 2.0 * step;
    let parity = fine_anchor - floor(eye / coarse) * 2.0;
    let shifted = grid + parity;
    let odd = shifted - floor(shifted * 0.5) * 2.0;
    let morph = smoothstep(outer - 4.0, outer, radius);
    return center + (grid - odd * morph) * step;
}

fn ocean_distance(xz: vec2f) -> f32 {
    return distance(xz, surface.clipmap.xy);
}

fn horizon_fade(distance: f32) -> f32 {
    let reach = surface.clipmap.w;
    if surface.control.w == 0u {
        return 0.0;
    }
    return smoothstep(0.58 * reach, 0.86 * reach, distance);
}

@vertex fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) ring: u32) -> WaterVertex {
    let divisions = u32(surface.geometry.z);
    let stride = divisions + 1u;
    let grid = vec2f(f32(index % stride), f32(index / stride)) - 0.5 * f32(divisions);
    var xz = grid * (surface.geometry.xy / f32(divisions));
    var spacing = max(surface.geometry.x, surface.geometry.y) / f32(divisions);
    if surface.control.w != 0u {
        xz = clipmap_vertex(grid, f32(divisions), ring);
        spacing = max(surface.clipmap.z, ocean_distance(xz) / (0.5 * f32(divisions)));
    }
    let distance = ocean_distance(xz);
    let horizon = 1.0 - horizon_fade(distance);
    var displacement = vec3f(0.0);
    if surface.control.x != 0u {
        for (var cascade = 0u; cascade < 3u; cascade += 1u) {
            let weight = cascade_weight(surface.ocean.xyz, surface.wave.w, cascade, distance, spacing);
            if weight > 0.0 {
                let uv = ocean_uv(xz, surface.ocean[cascade], surface.wave.w);
                displacement += textureSampleLevel(ocean_displacement, ocean_sampler, uv, cascade, 0.0).xyz * weight;
            }
        }
    } else {
        for (var i = 0u; i < 3u; i += 1u) {
            displacement += gerstner(i, xz).displacement;
        }
        if surface.control.w != 0u {
            displacement *= 1.0 - smoothstep(0.8, 2.8, spacing * surface.phase.w);
        }
    }
    let base = (surface.world_from_local * vec4f(xz.x, 0.0, xz.y, 1.0)).xyz;
    let up = unit(surface.normal_from_local[1], vec3f(0.0, 1.0, 0.0));
    let wake_height = water_wake(base, up).height;
    let delta = (surface.world_from_local * vec4f(displacement, 0.0)).xyz + up * wake_height;
    let world = base + delta * horizon;
    return WaterVertex(surface.view.view_proj * vec4f(world, 1.0), world, xz, dot(delta, up) * horizon);
}

fn wave_normal(xz: vec2f, up: vec3f, weight: f32) -> vec3f {
    var dx = vec3f(1.0, 0.0, 0.0);
    var dz = vec3f(0.0, 0.0, 1.0);
    for (var i = 0u; i < 3u; i += 1u) {
        let wave = gerstner(i, xz);
        dx += wave.dx * weight;
        dz += wave.dz * weight;
    }
    return unit(surface.normal_from_local * cross(dz, dx), up);
}

fn view_uv(pixel: vec2f) -> vec2f {
    return (pixel - surface.viewport.xy) / surface.viewport.zw;
}

fn unproject(pixel: vec2f, depth: f32) -> vec3f {
    let clip = view_uv(pixel) * vec2f(2.0, -2.0) + vec2f(-1.0, 1.0);
    let world = surface.inv_view_proj * vec4f(clip, depth, 1.0);
    return world.xyz / world.w;
}

fn viewport_texel(pixel: vec2i) -> vec2i {
    let start = vec2i(surface.viewport.xy);
    let end = start + vec2i(surface.viewport.zw) - 1;
    return clamp(pixel, start, end);
}

struct SsrProbe {
    uv: vec2f,
    depth: f32,
    difference: f32,
    inside: bool,
}

fn ssr_probe(clip: vec4f) -> SsrProbe {
    if clip.w <= 0.0001 || clip.z <= 0.0 || clip.z > clip.w {
        return SsrProbe(vec2f(0.0), 0.0, 0.0, false);
    }
    let ndc = clip.xyz / clip.w;
    let pixel = surface.viewport.xy + (ndc.xy * vec2f(0.5, -0.5) + 0.5) * surface.viewport.zw;
    let uv = pixel * surface.attachment.zw;
    if any(uv < surface.scene_bounds.xy) || any(uv > surface.scene_bounds.zw) {
        return SsrProbe(uv, 0.0, 0.0, false);
    }
    let texel = viewport_texel(vec2i(pixel));
    let depth = textureLoad(opaque_depth, texel, 0);
    // Reverse Z. Empty depth stays on the front side of every valid ray sample.
    return SsrProbe(uv, depth, depth - ndc.z, true);
}

fn screen_reflection(world: vec3f, ray: vec3f, up: vec3f, n: vec3f) -> vec4f {
    let grazing = smoothstep(0.025, 0.22, dot(ray, up));
    let smoothness = 1.0 - smoothstep(0.18, 0.58, surface.optical.z);
    let confidence = surface.ssr_strength.x * grazing * smoothness;
    if confidence <= 0.0 {
        return vec4f(0.0);
    }

    // Project the ray as a homogeneous origin and direction. Subsequent steps need
    // only a multiply-add and one reverse-Z depth load.
    let origin = world + n * 0.035;
    let start = surface.view.view_proj * vec4f(origin, 1.0);
    let direction = surface.view.view_proj * vec4f(ray, 0.0);
    let reach = select(60.0, clamp(start.w * 4.0, 18.0, 80.0), surface.view.eye.w != 0.0);
    var previous_t = 0.08;
    var previous = ssr_probe(start + direction * previous_t);
    if !previous.inside {
        return vec4f(0.0);
    }
    for (var i = 1u; i <= 16u; i += 1u) {
        let step_fraction = f32(i) * (1.0 / 16.0);
        let t = 0.08 + reach * step_fraction * step_fraction;
        let sample = ssr_probe(start + direction * t);
        if !sample.inside {
            break;
        }
        if previous.difference < 0.0 && sample.difference >= 0.0 {
            var lo = previous_t;
            var hi = t;
            var hit = sample;
            for (var j = 0u; j < 4u; j += 1u) {
                let mid = 0.5 * (lo + hi);
                let refined = ssr_probe(start + direction * mid);
                if refined.inside && refined.difference >= 0.0 {
                    hi = mid;
                    hit = refined;
                } else {
                    lo = mid;
                }
            }
            let texel = viewport_texel(vec2i(hit.uv * surface.attachment.xy));
            let scene = unproject(vec2f(texel) + 0.5, hit.depth);
            let gap = dot(origin + ray * hi - scene, surface.view.forward.xyz);
            let thickness = clamp(0.07 + hi * 0.009, 0.07, 0.40);
            // Reject silhouettes where the ray crossed a depth discontinuity, and
            // floor geometry under the water. Neither is a reflection hit.
            if gap >= -0.001 && gap < thickness && dot(scene - world, up) > 0.025 {
                let local = view_uv(hit.uv * surface.attachment.xy);
                let edge = min(local, 1.0 - local);
                let edge_fade = smoothstep(0.01, 0.14, min(edge.x, edge.y));
                let distance_fade = 1.0 - smoothstep(0.68 * reach, reach, hi);
                let depth_fade = 1.0 - smoothstep(0.4 * thickness, thickness, gap);
                let color = textureLoad(opaque_color, texel, 0).rgb / surface.view.fog.near_center.w;
                return vec4f(color, confidence * edge_fade * distance_fade * depth_fade);
            }
        }
        previous_t = t;
        previous = sample;
    }
    return vec4f(0.0);
}

fn water_diffuse(n: vec3f, sun: vec3f, caster: vec3f) -> vec3f {
    // Match terrain indirect sky scaling so shallow water and foam stay physically
    // consistent with adjacent beaches under sky-dominated dusk and night lighting.
    let sky = sky_radiance(surface.view, n) * 0.35;
    let direct = sun * max(dot(n, surface.view.sun_direction.xyz), 0.0)
        + caster * max(dot(n, surface.view.caster_direction.xyz), 0.0);
    return surface.view.ambient.rgb + sky + direct / PI;
}

// Use the same bounded texels for color interpolation and foreground depth tests. Even
// at viewport edges the bilinear footprint never reads the neighboring view.
fn scene_sample(uv: vec2f, world: vec3f, n: vec3f) -> vec4f {
    let p = uv * surface.attachment.xy - 0.5;
    let base = vec2i(floor(p));
    let f = fract(p);
    let taps = array(vec2i(0, 0), vec2i(1, 0), vec2i(0, 1), vec2i(1, 1));
    let weights = array((1.0 - f.x) * (1.0 - f.y), f.x * (1.0 - f.y), (1.0 - f.x) * f.y, f.x * f.y);
    var rgb = vec3f(0.0);
    for (var i = 0u; i < 4u; i += 1u) {
        if weights[i] > 0.0 {
            let texel = viewport_texel(base + taps[i]);
            let depth = textureLoad(opaque_depth, texel, 0);
            if depth > 0.0 {
                let pixel = vec2f(texel) + 0.5;
                let behind = unproject(pixel, depth);
                let near = unproject(pixel, 1.0);
                let ray = unit(behind - near, surface.view.forward.xyz);
                // Reject color taps above the water tangent plane at their own pixel.
                // A surface whose plane is behind the near sample also cannot refract here.
                if dot(ray, n) >= -0.00001 || dot(behind - world, n) > 0.0 {
                    return vec4f(0.0);
                }
            }
            rgb += textureLoad(opaque_color, texel, 0).rgb * weights[i];
        }
    }
    return vec4f(rgb, 1.0);
}

fn shallow_caustics(bottom: vec3f, up: vec3f, normal: vec4f, column: f32) -> vec3f {
    let sun = surface.view.sun_direction.xyz;
    let elevation = max(dot(up, sun), 0.0);
    let light_ray = refract(-sun, up, 0.75);
    let surface_point = bottom - light_ray * (column / max(-dot(light_ray, up), 0.25));
    let local = transpose(surface.normal_from_local) * (surface_point - surface.world_from_local[3].xyz);
    let p = local.xz * 4.0 + normal.xz * (1.5 + column);
    let t = surface.phase.x;
    // Three moving wavefronts form intersecting bright filaments on the bottom.
    let a = sin(dot(p, vec2f(1.0, 0.32)) + sin(p.y - t) + t);
    let b = cos(dot(p, vec2f(-0.44, 0.96)) + cos(p.x + t) - 2.0 * t);
    let c = sin(dot(p, vec2f(0.62, -0.74)) + t);
    let ridge = 1.0 - smoothstep(0.035, 0.5, abs((a + b + c) / 3.0));
    let shallows = (1.0 - smoothstep(0.3, 4.0, column)) * smoothstep(0.0, 0.10, column);
    let focus = ridge * ridge * (0.6 + 0.4 * clamp(normal.w, 0.0, 1.0));
    return surface.view.sun_radiance.rgb * vec3f(0.56, 0.95, 0.87) *
        (surface.wave.z * elevation * shallows * focus);
}

fn shoreline(xz: vec2f, column: f32, footprint: f32, column_width: f32) -> vec2f {
    let edge = column / max(surface.foam.w, 0.001);
    let seconds = surface.wave.y;
    // Depth contours trace the contact line. Advection and phase offsets break up the fronts.
    let uv = xz - vec2f(0.22, -0.13) * seconds;
    let swell = sin(dot(uv, vec2f(0.72, 0.51))) * 0.24;
    let phase = 2.9 * edge - 0.81 * seconds + swell;
    let filter_width = 2.9 * column_width / max(surface.foam.w, 0.001);
    let waves = 1.0 - smoothstep(0.035, 0.13 + min(filter_width, 0.16), abs(fract(phase) - 0.5));
    let ripple = waves * (1.0 - smoothstep(0.10, 0.55, filter_width)) *
        (1.0 - smoothstep(0.4, 2.5, edge));
    let lace = 0.5 + 0.5 * sin(dot(uv, vec2f(8.1, 5.3)) + 1.4 * sin(uv.y * 6.7));
    let cells = 0.5 + 0.5 * cos(dot(uv, vec2f(13.4, -9.7)) + sin(uv.x * 4.6));
    let details = mix(0.45, smoothstep(0.27, 0.74, max(lace, cells * 0.76)),
        1.0 - smoothstep(0.10, 0.38, footprint));
    let fringe = 1.0 - smoothstep(0.02, 0.55 + swell * 0.3, edge);
    let foam = max(fringe * mix(0.65, 1.0, details), 0.70 * ripple * details);
    return vec2f(foam, ripple);
}

@fragment fn fs_main(input: WaterVertex) -> @location(0) vec4f {
    let pixel = input.position.xy;
    let texel = viewport_texel(vec2i(pixel));
    let depth = textureLoad(opaque_depth, texel, 0);
    let behind_water = depth > 0.0 && depth <= input.position.z + 0.000001;
    let up = unit(surface.normal_from_local[1], vec3f(0.0, 1.0, 0.0));
    let v = to_eye(surface.view, input.world);
    let facing = select(-1.0, 1.0, dot(up, v) >= 0.0);
    let distance = ocean_distance(input.xz);
    let horizon = horizon_fade(distance);
    let footprint = max(length(dpdx(input.xz)), length(dpdy(input.xz)));
    var n: vec3f;
    var crest_foam = 0.0;
    var ocean_surface = vec4f(0.0);
    if surface.control.x != 0u {
        var slope = vec2f(0.0);
        var jacobian = 1.0;
        var foam_lod = 0.0;
        for (var cascade = 0u; cascade < 3u; cascade += 1u) {
            let weight = cascade_weight(surface.ocean.xyz, surface.wave.w, cascade, distance, footprint);
            if weight > 0.0 {
                let uv = ocean_uv(input.xz, surface.ocean[cascade], surface.wave.w);
                let sample = textureSampleLevel(ocean_normal, ocean_sampler, uv, cascade, 0.0);
                slope += sample.xz * (weight / max(0.22, sample.y));
                jacobian += weight * (sample.w - 1.0);
                foam_lod = max(foam_lod, weight);
            }
        }
        crest_foam = crest_coverage(jacobian, surface.wave.x) * foam_lod;
        ocean_surface = vec4f(normalize(vec3f(slope.x, 1.0, slope.y)), length(slope));
        n = unit(surface.normal_from_local * ocean_surface.xyz, up);
    } else {
        var detail = 1.0;
        if surface.control.w != 0u {
            let spacing = max(max(surface.clipmap.z, footprint), distance / (0.5 * surface.geometry.z));
            detail = 1.0 - smoothstep(0.8, 2.8, spacing * surface.phase.w);
        }
        n = wave_normal(input.xz, up, detail);
    }
    let base = (surface.world_from_local * vec4f(input.xz.x, 0.0, input.xz.y, 1.0)).xyz;
    let wake = water_wake(base, up);
    n = unit(mix(n - wake.gradient, up, horizon), up) * facing;
    let sun = surface.view.sun_direction.xyz;
    let cloud = world_cloud_visibility(surface.view, input.world);
    let sunlight = unshadowed_sun(surface.view) * cloud;
    let caster_light = surface.view.caster_radiance.rgb * world_visibility(surface.view, input.world, n, pixel);
    let irradiance = water_diffuse(n, sunlight, caster_light);
    let f0 = vec3f(surface.optical.y);
    let local = local_water_lighting(input.world, n, v, f0);
    let shallow_radiance = surface.shallow.rgb * irradiance;
    let deep_radiance = surface.deep.rgb * irradiance;
    let foam_radiance = surface.foam.rgb * (irradiance + local.diffuse);
    var column = 1000.0;
    var path = 1000.0;
    var caustics = vec3f(0.0);
    if behind_water {
        let behind = unproject(vec2f(texel) + 0.5, depth);
        let water_to_bottom = behind - input.world;
        column = max(dot(water_to_bottom, -up * facing), 0.0);
        path = max(dot(water_to_bottom, -v), 0.0);
        if surface.control.x != 0u && facing > 0.0 && surface.wave.z > 0.0 {
            caustics = shallow_caustics(behind, up, ocean_surface, column);
        }
    }

    let nv = unit(surface.world_normal_to_view * n, vec3f(0.0, 1.0, 0.0));
    let offset = vec2f(nv.x, -nv.y) * surface.optical.x;
    let shallow_fade = smoothstep(0.0, max(surface.foam.w, 0.15), column);
    let uv = pixel * surface.attachment.zw;
    let refracted_uv = clamp(uv + offset * shallow_fade * surface.viewport.zw * surface.attachment.zw,
        surface.scene_bounds.xy, surface.scene_bounds.zw);
    // The snapshot used the same camera exposure. Convert it back to scene radiance
    // so it can share the water's fog, lighting, and final exposure.
    let exposure = surface.view.fog.near_center.w;
    var refracted = select(deep_radiance, textureLoad(opaque_color, texel, 0).rgb / exposure, behind_water);
    if behind_water && surface.optical.x > 0.0 && shallow_fade > 0.0 {
        let candidate = scene_sample(refracted_uv, input.world, n);
        refracted = mix(refracted, candidate.rgb / exposure, candidate.a);
    }

    let extinction = exp(-min(path, 1000.0) * surface.absorption.rgb);
    let depth_tint = mix(shallow_radiance, deep_radiance, 1.0 - exp(-column));
    let transmitted = refracted * extinction + depth_tint * (vec3f(1.0) - extinction);
    let reflected_ray = reflect(-v, n);
    var reflection = sky_radiance(surface.view, reflected_ray);
    if surface.optical.w != 0.0 {
        var base_uv = view_uv(pixel);
        if surface.optical.w < 0.0 {
            base_uv.x = 1.0 - base_uv.x;
        }
        let reflection_uv = clamp(base_uv + offset * 0.25, vec2f(0.0), vec2f(1.0));
        let planar = textureSampleLevel(planar_reflection, reflection_sampler, reflection_uv, 0.0);
        reflection = planar.rgb + reflection * (1.0 - planar.a);
    }
    let reflectance = fresnel(f0, clamp(dot(n, v), 0.0, 1.0));
    if facing > 0.0 && surface.ssr_strength.x > 0.0 {
        let ssr = screen_reflection(input.world, reflected_ray, up, n);
        reflection = mix(reflection, ssr.rgb, ssr.a);
    }
    let highlight = direct_brdf(vec3f(0.0), f0, 1.0, surface.optical.z, n, v, sun)
        * sunlight
        + direct_brdf(vec3f(0.0), f0, 1.0, surface.optical.z, n, v, surface.view.caster_direction.xyz) * caster_light;
    let crest = smoothstep(0.02, 0.48, input.crest_height);
    let sun_subsurface = pow(clamp(dot(v, -sun + n * 0.45), 0.0, 1.0), 4.0)
        * smoothstep(0.0, 0.26, dot(sun, up))
        * sunlight;
    let caster_dir = surface.view.caster_direction.xyz;
    let caster_subsurface = pow(clamp(dot(v, -caster_dir + n * 0.45), 0.0, 1.0), 4.0)
        * smoothstep(0.0, 0.26, dot(caster_dir, up))
        * caster_light;
    let subsurface = surface.subsurface.rgb * ((sun_subsurface + caster_subsurface) / PI)
        * (crest * max(facing, 0.0));
    var color = mix(transmitted, reflection, reflectance) + highlight + local.specular + subsurface;
    let column_width = fwidth(column);
    if surface.foam.w > 0.0 && behind_water && facing > 0.0 {
        let shore = shoreline(input.xz, column, footprint, column_width);
        color = mix(color + shallow_radiance * (0.13 * shore.y), foam_radiance, shore.x);
    }
    color += caustics * extinction * (vec3f(1.0) - reflectance) * cloud;
    if facing > 0.0 {
        let history_uv = (input.xz - surface.foam_region.xy) * surface.foam_region.zw;
        let margin = min(history_uv, vec2f(1.0) - history_uv);
        let tile_fade = smoothstep(0.0, 0.025, min(margin.x, margin.y));
        let history = textureSampleLevel(foam_history, reflection_sampler, history_uv,
            surface.control.y, 0.0).rg * tile_fade;
        let crests = max(0.78 * crest_foam, history.x) * surface.ocean.w;
        let wake_foam = max(0.72 * wake.foam, history.y);
        let foam = (1.0 - (1.0 - crests) * (1.0 - wake_foam)) * (1.0 - horizon);
        color = mix(color, foam_radiance, foam);
    }
    // The circular rim merges into the already rendered atmosphere, including when fog is off.
    let shaded = world_fog(surface.view, color, input.world);
    return vec4f(mix(shaded, textureLoad(opaque_color, texel, 0).rgb, horizon), 1.0);
}
