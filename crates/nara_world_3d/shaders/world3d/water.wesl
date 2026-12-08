import package::core::math::unit;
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
    patch_inv_size: f32,
    ocean_foam_strength: f32,
    caustic_strength: f32,
    wave_mode: u32,
}

@group(0) @binding(0) var<uniform> surface: Water;
@group(0) @binding(1) var opaque_color: texture_2d<f32>;
@group(0) @binding(2) var opaque_depth: texture_depth_2d;
@group(0) @binding(3) var planar_reflection: texture_2d<f32>;
@group(0) @binding(4) var reflection_sampler: sampler;
@group(0) @binding(5) var ocean_displacement: texture_2d<f32>;
@group(0) @binding(6) var ocean_normal: texture_2d<f32>;
@group(0) @binding(7) var ocean_sampler: sampler;

struct WaterVertex {
    @invariant @builtin(position) position: vec4f,
    @location(0) world: vec3f,
    @location(1) xz: vec2f,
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

fn ocean_uv(xz: vec2f) -> vec2f {
    return xz * surface.patch_inv_size + 0.5 / vec2f(textureDimensions(ocean_displacement));
}

@vertex fn vs_main(@builtin(vertex_index) index: u32) -> WaterVertex {
    let divisions = u32(surface.geometry.z);
    let stride = divisions + 1u;
    let xz = (vec2f(f32(index % stride), f32(index / stride)) / f32(divisions) - 0.5) * surface.geometry.xy;
    var displacement = vec3f(0.0);
    if surface.wave_mode == 1u {
        displacement = textureSampleLevel(ocean_displacement, ocean_sampler, ocean_uv(xz), 0.0).xyz;
    } else {
        for (var i = 0u; i < 3u; i += 1u) {
            displacement += gerstner(i, xz).displacement;
        }
    }
    let world = surface.world_from_local * vec4f(vec3f(xz.x, 0.0, xz.y) + displacement, 1.0);
    return WaterVertex(surface.view.view_proj * world, world.xyz, xz);
}

fn wave_normal(xz: vec2f, up: vec3f) -> vec3f {
    var dx = vec3f(1.0, 0.0, 0.0);
    var dz = vec3f(0.0, 0.0, 1.0);
    for (var i = 0u; i < 3u; i += 1u) {
        let wave = gerstner(i, xz);
        dx += wave.dx;
        dz += wave.dz;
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
        (surface.caustic_strength * elevation * shallows * focus);
}

@fragment fn fs_main(input: WaterVertex) -> @location(0) vec4f {
    let pixel = input.position.xy;
    let texel = viewport_texel(vec2i(pixel));
    let depth = textureLoad(opaque_depth, texel, 0);
    let behind_water = depth > 0.0 && depth <= input.position.z + 0.000001;
    let up = unit(surface.normal_from_local[1], vec3f(0.0, 1.0, 0.0));
    let v = to_eye(surface.view, input.world);
    let facing = select(-1.0, 1.0, dot(up, v) >= 0.0);
    var n: vec3f;
    var crest_foam = 0.0;
    var ocean_surface = vec4f(0.0);
    if surface.wave_mode == 1u {
        let uv = ocean_uv(input.xz);
        ocean_surface = textureSample(ocean_normal, ocean_sampler, uv);
        crest_foam = textureSample(ocean_displacement, ocean_sampler, uv).w * surface.ocean_foam_strength;
        n = unit(surface.normal_from_local * ocean_surface.xyz, up) * facing;
    } else {
        n = wave_normal(input.xz, up) * facing;
    }
    var column = 1000.0;
    var path = 1000.0;
    var caustics = vec3f(0.0);
    if behind_water {
        let behind = unproject(vec2f(texel) + 0.5, depth);
        let water_to_bottom = behind - input.world;
        column = max(dot(water_to_bottom, -up * facing), 0.0);
        path = max(dot(water_to_bottom, -v), 0.0);
        if surface.wave_mode == 1u && facing > 0.0 && surface.caustic_strength > 0.0 {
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
    var refracted = select(surface.deep.rgb, textureLoad(opaque_color, texel, 0).rgb / exposure, behind_water);
    if behind_water && surface.optical.x > 0.0 && shallow_fade > 0.0 {
        let candidate = scene_sample(refracted_uv, input.world, n);
        refracted = mix(refracted, candidate.rgb / exposure, candidate.a);
    }

    let extinction = exp(-min(path, 1000.0) * surface.absorption.rgb);
    let depth_tint = mix(surface.shallow.rgb, surface.deep.rgb, 1.0 - exp(-column));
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
    let f0 = vec3f(surface.optical.y);
    let reflectance = fresnel(f0, clamp(dot(n, v), 0.0, 1.0));
    let highlight = direct_brdf(vec3f(0.0), f0, 1.0, surface.optical.z, n, v, surface.view.sun_direction.xyz)
        * (unshadowed_sun(surface.view) * world_cloud_visibility(surface.view, input.world))
        + direct_brdf(vec3f(0.0), f0, 1.0, surface.optical.z, n, v, surface.view.caster_direction.xyz) * surface.view.caster_radiance.rgb * world_visibility(surface.view, input.world, n, input.position.xy);
    var color = mix(transmitted, reflection, reflectance) + highlight;
    if surface.foam.w > 0.0 && behind_water {
        let foam = 1.0 - smoothstep(0.0, surface.foam.w, column);
        let flecks = 0.85 + 0.15 * sin(dot(input.xz, vec2f(13.1, 7.7)) + surface.phase.x);
        color = mix(color, surface.foam.rgb, foam * flecks);
    }
    if surface.wave_mode == 1u {
        color += caustics * extinction * (vec3f(1.0) - reflectance);
        color = mix(color, surface.foam.rgb, crest_foam);
    }
    return vec4f(world_fog(surface.view, color, input.world), 1.0);
}
