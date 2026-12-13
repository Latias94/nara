import package::core::math::unit;
import package::pbr::brdf::direct_brdf;
import package::world3d::light_cookies::{world_cookie_view, world_directional_radiance};
import package::world3d::lighting::{
    WorldView, sky_radiance, to_eye, world_screen_indirect, world_cloud_visibility, world_fog,
    world_visibility,
};

struct Layer {
    color_roughness: vec4f,
    params: vec4f, // Metallic, repeats per unit, triplanar sharpness, slope threshold.
}

struct Terrain {
    view: WorldView,
    world_from_local: mat4x4f,
    clip_from_local: mat4x4f,
    normal_from_local: mat3x3f,
    grid: vec4u, // Source columns/rows, ring resolution, ring count.
    terrain: vec4f, // XZ extent, height scale, skirt depth.
    slope: vec4f, // Cliff layer, slope start/end, has splat grid.
    rings: array<vec4f, 11>, // Snapped source-grid center and XZ step per ring.
    layers: array<Layer, 4>,
    texture_masks: vec4u,
}

@group(0) @binding(0) var<uniform> surface: Terrain;
@group(0) @binding(1) var<storage, read> heights: array<f32>;
@group(0) @binding(2) var<storage, read> splats: array<u32>;
@group(0) @binding(3) var layer_albedo: texture_2d_array<f32>;
@group(0) @binding(4) var layer_normal: texture_2d_array<f32>;
@group(0) @binding(5) var layer_roughness_ao: texture_2d_array<f32>;
@group(0) @binding(6) var layer_sampler: sampler;

fn last_sample() -> vec2f {
    return vec2f(surface.grid.xy - 1u);
}

fn grid_index(p: vec2u) -> u32 {
    return p.y * surface.grid.x + p.x;
}

fn grid_height(p: vec2u) -> f32 {
    return heights[grid_index(p)] * surface.terrain.z;
}

fn bilinear_height(p: vec2f) -> f32 {
    let a = vec2u(p);
    let b = min(a + 1u, surface.grid.xy - 1u);
    let f = fract(p);
    let north = mix(grid_height(a), grid_height(vec2u(b.x, a.y)), f.x);
    let south = mix(grid_height(vec2u(a.x, b.y)), grid_height(b), f.x);
    return mix(north, south, f.y);
}

fn splat(p: vec2f) -> vec4f {
    let fallback = vec4f(1.0, 0.0, 0.0, 0.0);
    if surface.slope.w == 0.0 {
        return fallback;
    }
    let a = vec2u(p);
    let b = min(a + 1u, surface.grid.xy - 1u);
    let f = fract(p);
    let north = mix(unpack4x8unorm(splats[grid_index(a)]), unpack4x8unorm(splats[grid_index(vec2u(b.x, a.y))]), f.x);
    let south = mix(unpack4x8unorm(splats[grid_index(vec2u(a.x, b.y))]), unpack4x8unorm(splats[grid_index(b)]), f.x);
    let weights = mix(north, south, f.y);
    let total = dot(weights, vec4f(1.0));
    return select(fallback, weights / max(total, 1.0e-20), total > 0.0);
}

// The coarse inner edge uses the fine ring's center. Evaluate its triangular surface
// after clipping the endpoints so the entire shared edge lies on the same coarse segment.
fn coarse_height(p: vec2f, ring: vec4f) -> f32 {
    let step = ring.zw * 2.0;
    let base = floor((p - ring.xy) / step) * step + ring.xy;
    let a = clamp(base, vec2f(0.0), last_sample());
    let b = clamp(base + step, vec2f(0.0), last_sample());
    let f = (p - a) / max(b - a, vec2f(1.0));
    let ne = bilinear_height(vec2f(b.x, a.y));
    let sw = bilinear_height(vec2f(a.x, b.y));
    if f.x + f.y <= 1.0 {
        return bilinear_height(a) * (1.0 - f.x - f.y) + ne * f.x + sw * f.y;
    }
    return bilinear_height(b) * (f.x + f.y - 1.0) + ne * (1.0 - f.y) + sw * (1.0 - f.x);
}

struct TerrainVertex {
    @invariant @builtin(position) position: vec4f,
    @location(0) world: vec3f,
    @location(1) grid_position: vec2f,
    @location(2) local_height: f32,
}

@vertex fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) level: u32) -> TerrainVertex {
    let resolution = surface.grid.z;
    let stride = resolution + 1u;
    let on_skirt = index >= stride * stride;
    var vertex = vec2u(index % stride, index / stride);
    if on_skirt {
        let extra = index - stride * stride;
        let offset = extra % stride;
        switch extra / stride {
            case 0u: { vertex = vec2u(offset, 0u); }
            case 1u: { vertex = vec2u(resolution, offset); }
            case 2u: { vertex = vec2u(resolution - offset, resolution); }
            default: { vertex = vec2u(0u, resolution - offset); }
        }
    }
    let half_grid = f32(resolution) * 0.5;
    let centered = vec2f(vertex) - half_grid;
    let edge = max(abs(centered.x), abs(centered.y)) / half_grid;
    let ring = surface.rings[level];
    var source = ring.xy + centered * ring.zw;
    if level > 0u {
        // Opposite snaps can shift the hole by one fine sample. Absorb the shift well
        // before the outer transition band, where this ring's own anchor takes over.
        let shift = 1.0 - smoothstep(0.50, 0.72, edge);
        source += (surface.rings[level - 1u].xy - ring.xy) * shift;
    }
    // Fully outside triangles collapse onto a footprint edge (or a corner).
    let p = clamp(source, vec2f(0.0), last_sample());
    var y = bilinear_height(p);
    if level + 1u < surface.grid.w && edge > 0.75 {
        y = mix(y, coarse_height(p, ring), smoothstep(0.75, 1.0, edge));
    }
    if on_skirt {
        y -= surface.terrain.w;
    }
    let xz = (p / last_sample() - 0.5) * surface.terrain.xy;
    let local = vec4f(xz.x, y, xz.y, 1.0);
    let world = surface.world_from_local * local;
    return TerrainVertex(surface.clip_from_local * local, world.xyz, p, y);
}

fn terrain_normal(p: vec2f) -> vec3f {
    let lo = max(p - 1.0, vec2f(0.0));
    let hi = min(p + 1.0, last_sample());
    let x = bilinear_height(vec2f(hi.x, p.y)) - bilinear_height(vec2f(lo.x, p.y));
    let z = bilinear_height(vec2f(p.x, hi.y)) - bilinear_height(vec2f(p.x, lo.y));
    let span = (hi - lo) / last_sample() * surface.terrain.xy;
    return unit(vec3f(-x / span.x, 1.0, -z / span.y), vec3f(0.0, 1.0, 0.0));
}

fn projection_weights(normal: vec3f, sharpness: f32, threshold: f32) -> vec3f {
    let slope = 1.0 - clamp(normal.y, 0.0, 1.0);
    let blend = smoothstep(max(0.0, threshold - 0.10), min(1.0, threshold + 0.10), slope);
    let weights = pow(abs(normal), vec3f(sharpness));
    return mix(vec3f(0.0, 1.0, 0.0), weights / dot(weights, vec3f(1.0)), blend);
}

struct LayerSample {
    albedo: vec3f,
    normal_offset: vec3f,
    roughness_ao: vec2f,
}

fn world_projection_basis(local: mat3x3f) -> mat3x3f {
    let normal = normalize(surface.normal_from_local * local[2]);
    let u = (surface.world_from_local * vec4f(local[0], 0.0)).xyz;
    let v = (surface.world_from_local * vec4f(local[1], 0.0)).xyz;
    let tangent = normalize(u - normal * dot(u, normal));
    let bitangent = cross(normal, tangent);
    // Keep the bitangent aligned with increasing V under mirrored transforms.
    let handedness = select(-1.0, 1.0, dot(bitangent, v) >= 0.0);
    return mat3x3f(tangent, bitangent * handedness, normal);
}

fn sample_layer(
    layer: i32, flags: u32, geometric_normal: vec3f, axes: array<mat3x3f, 3>, weights: vec3f,
    position: vec3f, dx: vec3f, dy: vec3f,
) -> LayerSample {
    var sampled = LayerSample(vec3f(0.0), vec3f(0.0), vec2f(0.0));
    for (var axis = 0u; axis < 3u; axis += 1u) {
        let weight = weights[axis];
        if weight == 0.0 {
            continue;
        }
        let basis = axes[axis];
        let project = transpose(basis);
        let uv = (project * position).xy;
        let du = (project * dx).xy;
        let dv = (project * dy).xy;
        if (flags & 1u) != 0u {
            sampled.albedo += weight * textureSampleGrad(layer_albedo, layer_sampler, uv, layer, du, dv).rgb;
        }
        if (flags & 2u) != 0u {
            let encoded = textureSampleGrad(layer_normal, layer_sampler, uv, layer, du, dv).rgb;
            let detail = clamp((encoded.rg * 255.0 - 128.0) / 127.0, vec2f(-1.0), vec2f(1.0));
            let detail_z = max(encoded.b * 2.0 - 1.0, 0.0);
            // Whiteout adds the tangential detail and multiplies the axis component.
            // Accumulate its offset so a neutral texel preserves the heightfield normal.
            let world_basis = world_projection_basis(basis);
            let axial = dot(geometric_normal, world_basis[2]);
            sampled.normal_offset += weight * (world_basis * vec3f(detail, axial * (detail_z - 1.0)));
        }
        if (flags & 4u) != 0u {
            sampled.roughness_ao += weight * textureSampleGrad(layer_roughness_ao, layer_sampler, uv, layer, du, dv).rg;
        }
    }
    return sampled;
}

@fragment fn fs_main(input: TerrainVertex) -> @location(0) vec4f {
    let p = clamp(input.grid_position, vec2f(0.0), last_sample());
    let local_normal = terrain_normal(p);
    let terrain_up = unit(surface.normal_from_local[1], vec3f(0.0, 1.0, 0.0));
    let geometric_normal = unit(surface.normal_from_local * local_normal, terrain_up);
    let v = to_eye(surface.view, input.world);
    var weights = splat(p);
    if surface.slope.x >= 0.0 {
        let slope = 1.0 - clamp(dot(geometric_normal, terrain_up), 0.0, 1.0);
        let start = surface.slope.y;
        let end = surface.slope.z;
        let amount = select(smoothstep(start, max(end, start + 0.00001), slope), step(start, slope), end == start);
        let cliff = u32(surface.slope.x);
        weights *= 1.0 - amount;
        weights[cliff] += amount;
    }
    let xz = (p / last_sample() - 0.5) * surface.terrain.xy;
    let position = vec3f(xz.x, input.local_height, xz.y);
    let dx = dpdx(position);
    let dy = dpdy(position);
    let footprint = max(length(dx.xz), length(dy.xz));
    let sx = select(-1.0, 1.0, local_normal.x >= 0.0);
    let sz = select(-1.0, 1.0, local_normal.z >= 0.0);
    // Tangent, bitangent, and outward axis. Both cliff projections put height on V.
    let axes = array<mat3x3f, 3>(
        mat3x3f(vec3f(0.0, 0.0, -sx), vec3f(0.0, 1.0, 0.0), vec3f(sx, 0.0, 0.0)),
        mat3x3f(vec3f(1.0, 0.0, 0.0), vec3f(0.0, 0.0, -1.0), vec3f(0.0, 1.0, 0.0)),
        mat3x3f(vec3f(sz, 0.0, 0.0), vec3f(0.0, 1.0, 0.0), vec3f(0.0, 0.0, sz)),
    );
    var base = vec3f(0.0);
    var roughness = 0.0;
    var occlusion = 0.0;
    var metal = 0.0;
    var normal_offset = vec3f(0.0);
    for (var layer = 0u; layer < 4u; layer += 1u) {
        let weight = weights[layer];
        if weight == 0.0 {
            continue;
        }
        let material = surface.layers[layer];
        let scale = material.params.y;
        let flags = surface.texture_masks[layer];
        var albedo = vec3f(1.0);
        var roughness_ao = vec2f(1.0);
        if flags != 0u {
            let triplanar = projection_weights(local_normal, material.params.z, material.params.w);
            let sample = sample_layer(i32(layer), flags, geometric_normal, axes, triplanar,
                position * scale, dx * scale, dy * scale);
            albedo = select(albedo, sample.albedo, (flags & 1u) != 0u);
            roughness_ao = select(roughness_ao, sample.roughness_ao, (flags & 4u) != 0u);
            normal_offset += weight * sample.normal_offset;
        }
        if (flags & 1u) == 0u {
            let uv = xz * scale;
            let mask = 1.0 - smoothstep(0.10, 0.30, footprint * scale);
            let detail = 1.0 + 0.13 * mask * sin(dot(uv, vec2f(6.1, 4.7))) * sin(dot(uv, vec2f(-3.7, 7.3)));
            albedo *= detail;
        }
        base += weight * material.color_roughness.rgb * albedo;
        roughness += weight * max(material.color_roughness.w * roughness_ao.r, 0.045);
        occlusion += weight * roughness_ao.g;
        metal += weight * material.params.x;
    }
    let n = unit(geometric_normal + normal_offset, geometric_normal);
    let f0 = mix(vec3f(0.04), base, metal);
    let world_axes = mat3x3f(surface.world_from_local[0].xyz, surface.world_from_local[1].xyz,
        surface.world_from_local[2].xyz);
    let relative = world_axes * position + (surface.world_from_local[3].xyz - world_cookie_view.camera_world_origin.xyz);
    let radiance = world_directional_radiance(surface.view, relative, world_axes * dx, world_axes * dy);
    let direct = direct_brdf(base, f0, metal, roughness, n, v, surface.view.sun_direction.xyz)
        * (radiance.sun * world_cloud_visibility(surface.view, input.world, surface.view.sun_direction.xyz))
        + direct_brdf(base, f0, metal, roughness, n, v, surface.view.caster_direction.xyz) * radiance.caster * world_visibility(surface.view, input.world, geometric_normal, input.position.xy);
    let screen = world_screen_indirect(input.position.xy);
    let indirect = base * (1.0 - metal) * (surface.view.ambient.rgb + sky_radiance(surface.view, n) * 0.35 + screen.rgb);
    return vec4f(world_fog(surface.view, direct + indirect * occlusion * screen.a, input.world), 1.0);
}
