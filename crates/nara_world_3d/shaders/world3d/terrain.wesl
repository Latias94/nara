import package::core::math::unit;
import package::pbr::brdf::direct_brdf;
import package::pbr::bindings::{SHADING_UNLIT, SHADING_NORMALS, SHADING_SHADOW_CASCADES,
    SHADING_CLUSTER_DENSITY, SHADING_LOD_LEVEL, cascade_color, density_color, debug_form};
import package::pbr::scene_lighting::{pbr_view, cluster_words, scene_cluster_cell};
import package::pbr::scene_lighting::{scene_lighting_surface, scene_local_light, scene_local_range};
import package::world3d::light_cookies::world_directional_radiance;
import package::world3d::lighting::{
    WorldView, sky_radiance, to_eye, world_screen_indirect, world_cloud_visibility, world_fog,
    world_visibility_components_grad,
};

struct Layer {
    color_roughness: vec4f,
    params: vec4f, // Metallic, repeats per unit, triplanar sharpness, slope threshold.
    receptivity_bias: vec4f,
    phase_cliff: vec4f,
}

struct Accumulation {
    cascades: array<vec4f, 3>,
    snow: vec4f,
    litter: vec4f,
    frost: vec4f,
    wet: vec4f, // Darkening, roughness scale, active cascades.
    scales: vec4f,
}

struct Terrain {
    view: WorldView,
    world_from_local: mat4x4f,
    clip_from_local: mat4x4f,
    normal_from_local: mat3x3f,
    grid: vec4u, // Source columns/rows, ring resolution, ring count.
    terrain: vec4f, // XZ extent, height scale, skirt depth.
    slope: vec4f, // Cliff layer, slope start/end, has splat grid.
    projection: vec4f, // Steep slope interval, macro repeats per metre and strength.
    macro_phase: vec4f, // XYZ phase and maximum shadow distance.
    coverage: vec4u, // Rect offset/count, hole bitset offset, reserved.
    elevation_detail_bounds: vec4f, // Raster-relative minimum XZ and inverse span.
    elevation_macro_bounds: vec4f,
    elevation_params: vec4f, // Relative base Y, detail/macro pitch, valid and overlap bits.
    elevation_stacked_bounds: vec4f, // Raster-relative XZ union of same-tier intersections.
    edge_steps: vec4f, // -X, -Z, +X, +Z max outer step. Zero means no neighbor.
    edge_half: vec4f, // -X, -Z, +X, +Z min(self, neighbor) clipmap half-resolution.
    edge_camera: vec4f, // Unclamped local eye in source grid coordinates (xy), material mip bias (z), reserved (w).
    rings: array<vec4f, 11>, // Snapped source-grid center and XZ step per ring.
    layers: array<Layer, 16>,
    texture_masks: array<vec4u, 4>,
    material_grid: vec4u, // Indexed grid columns/rows, palette length, far shadow steps.
    blend: vec4f, // Height sharpness, ghost width, cutout enabled, camera shading mode.
    accumulation: Accumulation,
}

@group(0) @binding(0) var<uniform> surface: Terrain;
@group(0) @binding(1) var<storage, read> heights: array<u32>;
@group(0) @binding(2) var<storage, read> splats: array<u32>;
@group(0) @binding(3) var layer_albedo: texture_2d_array<f32>;
@group(0) @binding(4) var layer_normal: texture_2d_array<f32>;
@group(0) @binding(5) var layer_ao_roughness_height: texture_2d_array<f32>;
@group(0) @binding(6) var layer_sampler: sampler;
@group(0) @binding(7) var accumulation_field: texture_2d_array<f32>;
@group(0) @binding(8) var elevation_field: texture_2d_array<f32>;

fn last_sample() -> vec2f {
    return vec2f(surface.grid.xy - 1u);
}

fn grid_index(p: vec2u) -> u32 {
    return p.y * surface.grid.x + p.x;
}

fn grid_height(p: vec2u) -> f32 {
    let stride = surface.grid.x + 2u * u32(surface.blend.y);
    return bitcast<f32>(heights[p.y * stride + p.x]) * surface.terrain.z;
}

fn bilinear_height(p: vec2f) -> f32 {
    let pad = u32(surface.blend.y);
    let a = vec2u(floor(p) + f32(pad));
    let b = min(a + 1u, surface.grid.xy + 2u * pad - 1u);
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

fn palette_weights(p: vec2f, slope: f32) -> array<f32, 16> {
    var weights: array<f32, 16>;
    let count = surface.material_grid.z;
    if surface.material_grid.x == 0u {
        let rgba = splat(p);
        for (var i = 0u; i < min(count, 4u); i += 1u) {
            weights[i] = rgba[i];
        }
    } else {
        let shape = surface.material_grid.xy;
        let grid = p / last_sample() * vec2f(shape - 1u);
        let a = vec2u(grid);
        let b = min(a + 1u, shape - 1u);
        let f = fract(grid);
        let corners = array<vec2u, 4>(a, vec2u(b.x, a.y), vec2u(a.x, b.y), b);
        let bilinear = vec4f((1.0 - f.x) * (1.0 - f.y), f.x * (1.0 - f.y), (1.0 - f.x) * f.y, f.x * f.y);
        for (var corner = 0u; corner < 4u; corner += 1u) {
            let xy = corners[corner];
            let offset = 2u * (xy.y * shape.x + xy.x);
            let indices = splats[offset];
            let local_weights = unpack4x8unorm(splats[offset + 1u]);
            var valid = vec4f(0.0);
            for (var i = 0u; i < 4u; i += 1u) {
                let index = (indices >> (i * 8u)) & 255u;
                valid[i] = select(0.0, local_weights[i], index < count);
            }
            let total = dot(valid, vec4f(1.0));
            if total > 0.0 {
                for (var i = 0u; i < 4u; i += 1u) {
                    let index = (indices >> (i * 8u)) & 255u;
                    if valid[i] > 0.0 {
                        weights[index] += bilinear[corner] * valid[i] / total;
                    }
                }
            } else {
                weights[0] += bilinear[corner];
            }
        }
    }
    if surface.slope.x >= 0.0 {
        let start = surface.slope.y;
        let end = surface.slope.z;
        let amount = select(smoothstep(start, max(end, start + 0.00001), slope), step(start, slope), end == start);
        for (var i = 0u; i < count; i += 1u) {
            weights[i] *= 1.0 - amount;
        }
        weights[u32(surface.slope.x)] += amount;
    }
    return weights;
}

struct TopLayers {
    indices: vec4u,
    weights: vec4f,
}

fn top_layers(weights: array<f32, 16>, count: u32) -> TopLayers {
    var result = TopLayers(vec4u(0u), vec4f(0.0));
    for (var i = 0u; i < count; i += 1u) {
        var weight = weights[i];
        var index = i;
        for (var slot = 0u; slot < 4u; slot += 1u) {
            if weight > result.weights[slot] || (weight > 0.0 && weight == result.weights[slot] && index < result.indices[slot]) {
                let old_weight = result.weights[slot];
                let old_index = result.indices[slot];
                result.weights[slot] = weight;
                result.indices[slot] = index;
                weight = old_weight;
                index = old_index;
            }
        }
    }
    let total = dot(result.weights, vec4f(1.0));
    result.weights = select(vec4f(1.0, 0.0, 0.0, 0.0), result.weights / max(total, 1e-20), total > 0.0);
    return result;
}

// Shift the log scores before exponentiating so zero weights stay zero even at high contrast.
fn height_weights(weights: vec4f, heights: vec4f, sharpness: f32) -> vec4f {
    let scores = select(vec4f(-1e6), log2(max(weights, vec4f(1e-20))) + heights * sharpness, weights > vec4f(0.0));
    let peak = max(max(scores.x, scores.y), max(scores.z, scores.w));
    let adjusted = exp2(scores - peak);
    return adjusted / dot(adjusted, vec4f(1.0));
}

// Bilinear sampling with explicit edge clamping, shared by vertex, shadow and color stages.
fn coverage_layer(uv: vec2f, layer: u32, dimensions: vec2i) -> vec4f {
    let texel = uv * vec2f(dimensions) - 0.5;
    let base = vec2i(floor(texel));
    let a = clamp(base, vec2i(0), dimensions - 1);
    let b = clamp(base + 1, vec2i(0), dimensions - 1);
    let f = fract(texel);
    let north = mix(textureLoad(accumulation_field, a, layer, 0), textureLoad(accumulation_field, vec2i(b.x, a.y), layer, 0), f.x);
    let south = mix(textureLoad(accumulation_field, vec2i(a.x, b.y), layer, 0), textureLoad(accumulation_field, b, layer, 0), f.x);
    return mix(north, south, f.y);
}

fn coverage_at(position: vec2f) -> vec4f {
    let count = min(u32(surface.accumulation.wet.z), min(3u, textureNumLayers(accumulation_field)));
    if count == 0u {
        return vec4f(0.0);
    }
    let dimensions = vec2i(textureDimensions(accumulation_field));
    var result = vec4f(0.0);
    for (var i = count; i > 0u; i -= 1u) {
        let cascade = surface.accumulation.cascades[i - 1u];
        let uv = (position - cascade.xy) * cascade.zw;
        let centered = abs(uv - 0.5);
        let blend = 1.0 - smoothstep(0.42, 0.5, max(centered.x, centered.y));
        if blend > 0.0 {
            result = mix(result, coverage_layer(uv, i - 1u, dimensions), blend);
        }
    }
    return clamp(result * surface.accumulation.scales, vec4f(0.0), vec4f(1.0));
}

// Return both the material projection height and the snow-displaced geometry height.
fn displaced_height(p: vec2f) -> vec2f {
    let y = bilinear_height(p);
    if surface.accumulation.wet.z <= 0.0 {
        return vec2f(y);
    }
    let xz = (p / last_sample() - 0.5) * surface.terrain.xy;
    let field_position = (surface.world_from_local * vec4f(xz.x, y, xz.y, 0.0)).xz;
    let n = terrain_normal(p);
    let up = normalize(surface.normal_from_local[1]);
    let slope = clamp(dot(normalize(surface.normal_from_local * n), up), 0.0, 1.0);
    let palette = top_layers(palette_weights(p, 1.0 - slope), surface.material_grid.z);
    var bias: vec4f;
    var receptivity: vec4f;
    for (var i = 0u; i < 4u; i += 1u) {
        let layer = surface.layers[palette.indices[i]].receptivity_bias;
        receptivity[i] = layer.x;
        bias[i] = layer.w;
    }
    var weights = palette.weights;
    if surface.blend.x > 0.0 {
        weights = height_weights(weights, bias, surface.blend.x);
    }
    let thickness = 0.04 * coverage_at(field_position).x * slope * slope * dot(weights, receptivity);
    let lift = thickness / max(length(surface.world_from_local[1].xyz), 0.0001);
    return vec2f(y, y + lift);
}

// Choose the finest power-of-two lattice step along a shared border that is guaranteed
// at or above both tiles' active ring step across the dyadic interval containing `t`,
// using only inputs that are symmetric across the shared edge.
fn edge_step_at(max_step: f32, min_half: f32, t: f32, last_t: f32, d_perp: f32, eye_t: f32) -> f32 {
    if max_step <= 1.0 {
        return 1.0;
    }
    let reach = max(min_half * 0.5 - 1.5, 1.0);
    var s = 1.0;
    for (var k = 0u; k < 10u; k += 1u) {
        let next_s = s * 2.0;
        if next_s > max_step {
            break;
        }
        let a = floor(t / next_s) * next_s;
        let b = min(a + next_s, last_t);
        let d_far = max(d_perp, max(abs(a - eye_t), abs(b - eye_t)));
        if d_far < reach * s {
            break;
        }
        s = next_s;
    }
    return s;
}

// Keep border vertices on their undistorted clipmap XZ grid (eliminating intra-tile
// ring seam holes) and interpolate height linearly along the symmetric coarse lattice.
fn stitched_height(p: vec2f) -> vec2f {
    let last = last_sample();
    let on_w = p.x == 0.0 && surface.edge_steps.x > 0.0;
    let on_e = p.x == last.x && surface.edge_steps.z > 0.0;
    let on_n = p.y == 0.0 && surface.edge_steps.y > 0.0;
    let on_s = p.y == last.y && surface.edge_steps.w > 0.0;
    let on_x = on_w || on_e;
    let on_y = on_n || on_s;
    if (!on_x && !on_y) || (on_x && on_y) {
        return displaced_height(p);
    }
    if on_x {
        let max_step = select(surface.edge_steps.z, surface.edge_steps.x, on_w);
        let min_half = select(surface.edge_half.z, surface.edge_half.x, on_w);
        let border_x = select(last.x, 0.0, on_w);
        let s = edge_step_at(
            max_step,
            min_half,
            p.y,
            last.y,
            abs(surface.edge_camera.x - border_x),
            surface.edge_camera.y,
        );
        if s <= 1.0 {
            return displaced_height(p);
        }
        let y0 = floor(p.y / s) * s;
        let y1 = min(y0 + s, last.y);
        let t = select(0.0, (p.y - y0) / (y1 - y0), y1 > y0);
        return mix(displaced_height(vec2f(p.x, y0)), displaced_height(vec2f(p.x, y1)), t);
    }
    let max_step = select(surface.edge_steps.w, surface.edge_steps.y, on_n);
    let min_half = select(surface.edge_half.w, surface.edge_half.y, on_n);
    let border_y = select(last.y, 0.0, on_n);
    let s = edge_step_at(
        max_step,
        min_half,
        p.x,
        last.x,
        abs(surface.edge_camera.y - border_y),
        surface.edge_camera.x,
    );
    if s <= 1.0 {
        return displaced_height(p);
    }
    let x0 = floor(p.x / s) * s;
    let x1 = min(x0 + s, last.x);
    let t = select(0.0, (p.x - x0) / (x1 - x0), x1 > x0);
    return mix(displaced_height(vec2f(x0, p.y)), displaced_height(vec2f(x1, p.y)), t);
}

// The coarse inner edge uses the fine ring's center. Evaluate its triangular surface
// after clipping the endpoints so the entire shared edge lies on the same coarse segment.
fn coarse_height(p: vec2f, ring: vec4f) -> vec2f {
    let step = ring.zw * 2.0;
    let base = floor((p - ring.xy) / step) * step + ring.xy;
    let a = clamp(base, vec2f(0.0), last_sample());
    let b = clamp(base + step, vec2f(0.0), last_sample());
    let f = (p - a) / max(b - a, vec2f(1.0));
    let ne = stitched_height(vec2f(b.x, a.y));
    let sw = stitched_height(vec2f(a.x, b.y));
    if f.x + f.y <= 1.0 {
        return stitched_height(a) * (1.0 - f.x - f.y) + ne * f.x + sw * f.y;
    }
    return stitched_height(b) * (f.x + f.y - 1.0) + ne * (1.0 - f.y) + sw * (1.0 - f.x);
}

struct TerrainVertex {
    @invariant @builtin(position) position: vec4f,
    @location(0) world: vec3f,
    @location(1) grid_position: vec2f,
    @location(2) local_height: f32, // Reused for the instance index only in ring diagnostics.
    @location(3) field_position: vec2f,
    @location(4) lifted_height: f32,
    @location(5) anchor_xz: vec2f,
}

@vertex fn vs_main(@builtin(vertex_index) index: u32, @builtin(instance_index) level: u32) -> TerrainVertex {
    return terrain_vertex(index, level);
}

fn terrain_vertex(index: u32, level: u32) -> TerrainVertex {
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
    let last = last_sample();
    let p = clamp(source, vec2f(0.0), last);
    var height = stitched_height(p);
    if level + 1u < surface.grid.w && edge > 0.75 {
        height = mix(height, coarse_height(p, ring), smoothstep(0.75, 1.0, edge));
    }
    if on_skirt {
        height -= surface.terrain.w;
    }
    let xz = (p / last_sample() - 0.5) * surface.terrain.xy;
    let field_position = (surface.world_from_local * vec4f(xz.x, height.x, xz.y, 0.0)).xz;
    let local = vec4f(xz.x, height.y, xz.y, 1.0);
    let world = surface.world_from_local * local;
    // Ring diagnostics skip material sampling, so the unused texture height can
    // carry the same instance index on all three vertices without a new varying.
    let height_or_level = select(height.x, f32(level), u32(surface.blend.w) == SHADING_LOD_LEVEL);
    return TerrainVertex(surface.clip_from_local * local, world.xyz, p, height_or_level, field_position, height.y, (surface.world_from_local * vec4f(local.xyz, 0.0)).xz);
}

fn terrain_normal(p: vec2f) -> vec3f {
    let lo = max(p - 1.0, select(vec2f(0.0), vec2f(-1.0), surface.edge_steps.xy > vec2f(0.0)));
    let hi = min(p + 1.0, last_sample() + select(vec2f(0.0), vec2f(1.0), surface.edge_steps.zw > vec2f(0.0)));
    let x = bilinear_height(vec2f(hi.x, p.y)) - bilinear_height(vec2f(lo.x, p.y));
    let z = bilinear_height(vec2f(p.x, hi.y)) - bilinear_height(vec2f(p.x, lo.y));
    let span = (hi - lo) * (surface.terrain.xy / last_sample());
    return unit(vec3f(-x / span.x, 1.0, -z / span.y), vec3f(0.0, 1.0, 0.0));
}

fn projection_weights(normal: vec3f, sharpness: f32, threshold: f32, cliff_weight: f32) -> vec3f {
    let slope = 1.0 - clamp(normal.y, 0.0, 1.0);
    let blend = smoothstep(max(0.0, threshold - 0.10), min(1.0, threshold + 0.10), slope);
    let weights = pow(abs(normal), vec3f(sharpness));
    let interval = surface.projection.xy;
    var steep = 0.0;
    if interval.x < 1.0 {
        steep = smoothstep(interval.x, max(interval.y, interval.x + 1e-6), slope);
    }
    let projected = mix(vec3f(0.0, 1.0, 0.0), weights / dot(weights, vec3f(1.0)), max(blend * cliff_weight, steep));
    let retained = projected * smoothstep(vec3f(0.02), vec3f(0.04), projected);
    return retained / dot(retained, vec3f(1.0));
}

struct LayerSample {
    albedo: vec3f,
    normal_offset: vec3f,
    ao_roughness_height: vec3f,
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
    let material = surface.layers[layer];
    let scale = material.params.y;
    var sampled = LayerSample(vec3f(0.0), vec3f(0.0), vec3f(0.0));
    for (var axis = 0u; axis < 3u; axis += 1u) {
        let weight = weights[axis];
        if weight == 0.0 {
            continue;
        }
        let basis = axes[axis];
        let project = transpose(basis);
        let uv = (project * (position * scale + material.phase_cliff.xyz)).xy;
        let bias_scale = exp2(surface.edge_camera.z);
        let du = (project * dx).xy * bias_scale;
        let dv = (project * dy).xy * bias_scale;
        if (flags & 1u) != 0u {
            var color = textureSampleGrad(layer_albedo, layer_sampler, uv, layer, du * scale, dv * scale).rgb;
            let footprint = max(length(du), length(dv)) * scale;
            let amount = surface.projection.w * smoothstep(0.02, 0.25, footprint);
            if amount > 0.0 {
                let frequency = surface.projection.z;
                let macro_uv = (project * (position * frequency + surface.macro_phase.xyz)).xy;
                color = mix(color, textureSampleGrad(layer_albedo, layer_sampler, macro_uv, layer, du * frequency, dv * frequency).rgb, amount);
            }
            sampled.albedo += weight * color;
        }
        if (flags & 2u) != 0u {
            let encoded = textureSampleGrad(layer_normal, layer_sampler, uv, layer, du * scale, dv * scale).rgb;
            let detail = clamp((encoded.rg * 255.0 - 128.0) / 127.0, vec2f(-1.0), vec2f(1.0));
            let detail_z = max(encoded.b * 2.0 - 1.0, 0.0);
            // Whiteout adds the tangential detail and multiplies the axis component.
            // Accumulate its offset so a neutral texel preserves the heightfield normal.
            let world_basis = world_projection_basis(basis);
            let axial = dot(geometric_normal, world_basis[2]);
            sampled.normal_offset += weight * (world_basis * vec3f(detail, axial * (detail_z - 1.0)));
        }
        if (flags & 4u) != 0u {
            sampled.ao_roughness_height += weight * textureSampleGrad(layer_ao_roughness_height, layer_sampler, uv, layer, du * scale, dv * scale).rgb;
        }
    }
    return sampled;
}

fn terrain_word(i: u32) -> f32 {
    return bitcast<f32>(heights[i]);
}

fn terrain_words(i: u32) -> vec4f {
    return vec4f(terrain_word(i), terrain_word(i+1u), terrain_word(i+2u), terrain_word(i+3u));
}

fn carved(header: vec3u, p: vec2f, cells: vec2u) -> bool {
    if header.z == 0u { return false; }
    let cell = min(vec2u(max(p, vec2f(0.0))), cells - 1u);
    let i = cell.y * cells.x + cell.x;
    return (heights[header.z + (i >> 5u)] & (1u << (i & 31u))) != 0u;
}

fn cut_out(header: vec3u, xz: vec2f) -> bool {
    for (var i = 0u; i < header.y; i += 1u) {
        let rect = terrain_words(header.x + i * 4u);
        if all(xz >= rect.xy) && all(xz < rect.zw) { return true; }
    }
    return false;
}

fn uncovered(header: vec3u, xz: vec2f, p: vec2f, cells: vec2u) -> bool {
    return carved(header, p, cells) || cut_out(header, xz);
}

@fragment fn fs_depth_coverage(input: TerrainVertex) {
    if uncovered(surface.coverage.xyz, input.anchor_xz, input.grid_position, surface.grid.xy - 1u) { discard; }
}

const NO_BLOCKER: f32 = -1.0e30;
const DETAIL_HOLE: f32 = -1.0e25;

// Mask empty taps before interpolation. In particular a zero-weight valid tap
// next to three holes must not manufacture a zero-height blocker.
fn elevation_bilinear(h: vec4f, f: vec2f) -> f32 {
    let valid = h > vec4f(-1.0e20);
    let w = vec4f(1.0 - f.x, f.x, 1.0 - f.x, f.x) * vec4f(1.0 - f.y, 1.0 - f.y, f.y, f.y);
    let weights = select(vec4f(0.0), w, valid);
    let total = dot(weights, vec4f(1.0));
    if total < 0.5 {
        // Only a majority of unclaimed taps can expose the coarser vista.
        let owned = dot(select(vec4f(0.0), w, h > vec4f(-1.0e27)), vec4f(1.0));
        return select(NO_BLOCKER, DETAIL_HOLE, owned >= 0.5);
    }
    return dot(select(vec4f(0.0), h, valid), weights) / total;
}

fn elevation_layer(xz: vec2f, bounds: vec4f, layer: i32) -> f32 {
    let size = vec2f(textureDimensions(elevation_field, 0));
    let p = (xz - bounds.xy) * bounds.zw * size - 0.5;
    if !(all(p >= vec2f(0.0)) && all(p < size - 1.0)) { return NO_BLOCKER; }
    let a = vec2i(p);
    let heights4 = vec4f(textureLoad(elevation_field, a, layer, 0).r,
        textureLoad(elevation_field, a + vec2i(1, 0), layer, 0).r,
        textureLoad(elevation_field, a + vec2i(0, 1), layer, 0).r,
        textureLoad(elevation_field, a + vec2i(1, 1), layer, 0).r);
    return elevation_bilinear(heights4, fract(p));
}

// Return elevation above the common base and the pitch of the contributing grid.
fn elevation_at(xz: vec2f, flags: u32) -> vec2f {
    if (flags & 1u) != 0u {
        let detail = elevation_layer(xz, surface.elevation_detail_bounds, 0);
        if detail > -1.0e20 { return vec2f(detail, surface.elevation_params.y); }
        if detail > -1.0e27 { return vec2f(NO_BLOCKER, 0.0); }
    }
    if (flags & 2u) != 0u {
        return vec2f(elevation_layer(xz, surface.elevation_macro_bounds, 1), surface.elevation_params.z);
    }
    return vec2f(NO_BLOCKER, 0.0);
}

fn far_weight(splits: vec4f, depth: f32) -> f32 {
    let start = mix(splits.z, splits.y, splits.w);
    if start >= splits.z { return step(splits.z, depth); }
    return smoothstep(start, splits.z, depth);
}

// Inside the receiver, the exact heightfield already tested its own surface.
// A vista may still see detail (bit 2), or a peer in the same tier (bit 3).
fn interior_layers(flags: u32, xz: vec2f, stacked: vec4f) -> u32 {
    if (flags & 8u) != 0u && all(xz >= stacked.xy) && all(xz < stacked.zw) {
        return flags;
    }
    return select(0u, flags & 1u, (flags & 4u) != 0u);
}

fn far_visibility(local: vec3f, toward_light: vec3f) -> f32 {
    let steps = surface.material_grid.w;
    let reach = surface.macro_phase.w;
    if steps == 0u || reach <= 0.0 || length(toward_light.xz) < 1e-4 { return 1.0; }
    let direction = transpose(surface.normal_from_local) * toward_light;
    if length(direction.xz) < 1e-8 { return 1.0; }
    let size = surface.terrain.xy;
    let origin = local.xz + 0.5 * size;
    let cell = size / last_sample();
    let stride = reach / f32(steps);
    // A coarse triangle may lie below the source at the receiver. Starting
    // inside the full-resolution surface produces false shadows at LOD seams.
    let receiver = max(local.y, bilinear_height(clamp(origin / cell, vec2f(0.0), last_sample())));
    let flags = u32(surface.elevation_params.w);
    let world_origin = (surface.world_from_local * vec4f(local.x, receiver, local.z, 1.0)).xyz;
    for (var i = 0u; i < steps; i += 1u) {
        let distance = f32(i + 1u) * stride;
        let point = origin + direction.xz * distance;
        let ray_y = receiver + direction.y * distance + 0.02;
        let inside = all(point >= vec2f(0.0)) && all(point <= size);
        let ray = world_origin + toward_light * distance;
        var layers = flags;
        var solid = false;
        let grid = min(point / cell, last_sample());
        if inside {
            let h = bilinear_height(grid);
            let blocker = vec4f(point.x - 0.5 * size.x, h, point.y - 0.5 * size.y, 0.0);
            let cutout = cut_out(surface.coverage.xyz, (surface.world_from_local * blocker).xz);
            solid = !cutout && !carved(surface.coverage.xyz, grid, surface.grid.xy - 1u);
            if solid && h > ray_y { return 0.0; }
            // A carved hole still belongs to this tile. A cutout can expose a parent.
            if !cutout {
                layers = interior_layers(flags, ray.xz, surface.elevation_stacked_bounds);
                if layers == 0u { continue; }
            }
        } else if flags == 0u { break; }
        let coarse = elevation_at(ray.xz, layers);
        let excess = coarse.x - (ray.y - surface.elevation_params.x);
        if coarse.x > -1.0e20 && excess > 0.02 {
            // Only a same-tier lookup can include the solid receiver itself.
            // Bound the reconstruction error by the height change over one texel.
            if solid && (layers & 8u) != 0u {
                let n = surface.normal_from_local * terrain_normal(grid);
                let slope = (abs(n.x) + abs(n.z)) / max(abs(n.y), 1e-5);
                if excess <= 0.02 + slope * coarse.y { continue; }
            }
            return 0.0;
        }
    }
    return 1.0;
}

fn sun_visibility(csm: f32, weight: f32, far: f32) -> f32 {
    return clamp(csm - weight * (1.0 - far), 0.0, 1.0);
}

@fragment fn fs_main(input: TerrainVertex) -> @location(0) vec4f {
    // Evaluate all implicit screen-space derivatives in uniform control flow
    // BEFORE any non-uniform cutout discard (WGSL derivative_uniformity = error).
    let p = clamp(input.grid_position, vec2f(0.0), last_sample());
    let local_normal = terrain_normal(p);
    let terrain_up = unit(surface.normal_from_local[1], vec3f(0.0, 1.0, 0.0));
    let geometric_normal = unit(surface.normal_from_local * local_normal, terrain_up);
    let xz = (p / last_sample() - 0.5) * surface.terrain.xy;
    let position = vec3f(xz.x, input.local_height, xz.y);
    let dx = dpdx(position);
    let dy = dpdy(position);
    let world_axes = mat3x3f(surface.world_from_local[0].xyz, surface.world_from_local[1].xyz,
        surface.world_from_local[2].xyz);
    let lifted = vec3f(xz.x, input.lifted_height, xz.y);
    let lifted_dx = world_axes * dpdx(lifted);
    let lifted_dy = world_axes * dpdy(lifted);
    let world_dx = dpdx(input.world);
    let world_dy = dpdy(input.world);
    let relative = world_axes * lifted + surface.world_from_local[3].xyz;
    let receiver = scene_lighting_surface(input.position.xy, relative, geometric_normal);
    if uncovered(surface.coverage.xyz, input.anchor_xz, p, surface.grid.xy - 1u) { discard; }
    let mode = u32(surface.blend.w);
    if mode == SHADING_SHADOW_CASCADES {
        let csm = surface.view.csm;
        let depth = dot(vec4f(input.world, 1.0), csm.depth_axis);
        return vec4f(cascade_color(csm.splits, csm.bias_radius.w, depth) * debug_form(geometric_normal), 1.0);
    }
    if mode == SHADING_CLUSTER_DENSITY {
        let lights = scene_local_range(input.position.xy, relative);
        var count = lights.y - lights.x;
        if pbr_view.decal_view.x != 0u {
            let cell = pbr_view.decal_view.x - 1u + scene_cluster_cell(input.position.xy, relative);
            count += cluster_words[cell + 1u] - cluster_words[cell];
        }
        return vec4f(density_color(count), 1.0);
    }
    if mode == SHADING_LOD_LEVEL {
        let rings = array<vec3f, 11>(
            vec3f(0.04, 0.92, 0.12), vec3f(0.98, 0.90, 0.04), vec3f(1.0, 0.31, 0.02),
            vec3f(0.98, 0.035, 0.025), vec3f(0.57, 0.12, 0.92), vec3f(0.06, 0.51, 1.0),
            vec3f(0.02, 0.85, 0.74), vec3f(0.5, 0.9, 0.18), vec3f(0.98, 0.51, 0.15),
            vec3f(0.94, 0.13, 0.39), vec3f(0.24, 0.18, 0.66));
        return vec4f(rings[min(u32(round(max(input.local_height, 0.0))), 10u)] * debug_form(geometric_normal), 1.0);
    }
    let v = to_eye(surface.view, input.world);
    let up = clamp(dot(geometric_normal, terrain_up), 0.0, 1.0);
    let layers = top_layers(palette_weights(p, 1.0 - up), surface.material_grid.z);
    let footprint = max(length(dx), length(dy));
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
    var metal = 0.0;
    var normal_offset = vec3f(0.0);
    var colors: array<vec3f, 4>;
    var normals: array<vec3f, 4>;
    var properties: array<vec3f, 4>;
    var raised: vec4f;
    for (var i = 0u; i < 4u; i += 1u) {
        if layers.weights[i] == 0.0 {
            continue;
        }
        let layer = layers.indices[i];
        let material = surface.layers[layer];
        let scale = material.params.y;
        let flags = surface.texture_masks[layer / 4u][layer % 4u];
        var albedo = vec3f(1.0);
        var ao_roughness_height = vec3f(1.0, 1.0, 0.5);
        if flags != 0u {
            let triplanar = projection_weights(local_normal, material.params.z, material.params.w, material.phase_cliff.w);
            let sample = sample_layer(i32(layer), flags, geometric_normal, axes, triplanar,
                position, dx, dy);
            albedo = select(albedo, sample.albedo, (flags & 1u) != 0u);
            ao_roughness_height = select(ao_roughness_height, sample.ao_roughness_height, (flags & 4u) != 0u);
            normals[i] = sample.normal_offset;
        }
        if (flags & 1u) == 0u {
            let uv = xz * scale + material.phase_cliff.xz;
            let mask = 1.0 - smoothstep(0.10, 0.30, footprint * scale);
            let detail = 1.0 + 0.13 * mask * sin(6.28318530718 * (uv.x + uv.y)) * sin(6.28318530718 * (uv.y - uv.x));
            albedo *= detail;
        }
        colors[i] = material.color_roughness.rgb * albedo;
        properties[i] = vec3f(max(material.color_roughness.w * ao_roughness_height.g, 0.045), ao_roughness_height.r, material.params.x);
        raised[i] = ao_roughness_height.b + material.receptivity_bias.w;
    }
    var weights = layers.weights;
    if surface.blend.x > 0.0 {
        weights = height_weights(weights, raised, surface.blend.x);
    }
    var occlusion = 0.0;
    var receptivity = vec3f(0.0);
    for (var i = 0u; i < 4u; i += 1u) {
        let weight = weights[i];
        base += weight * colors[i];
        roughness += weight * properties[i].x;
        occlusion += weight * properties[i].y;
        metal += weight * properties[i].z;
        normal_offset += weight * normals[i];
        receptivity += weight * surface.layers[layers.indices[i]].receptivity_bias.xyz;
    }
    let coverage = coverage_at(input.field_position);
    let snow = coverage.x * receptivity.x * smoothstep(0.28, 0.80, up);
    let wet = coverage.y * receptivity.y;
    let leaf_uv = vec2f(dot(xz, vec2f(14.2, 8.3)), dot(xz, vec2f(-8.3, 14.2)));
    let leaf_seed = fract(52.9829189 * fract(dot(floor(leaf_uv), vec2f(0.06711056, 0.00583715))));
    let leaf = (fract(leaf_uv) - vec2f(0.32 + 0.36 * leaf_seed, 0.5)) * vec2f(3.6, 2.2);
    let leaf_shape = (1.0 - smoothstep(0.65, 1.0, length(leaf))) * step(0.28, leaf_seed);
    let litter_pattern = mix(leaf_shape, 0.2, smoothstep(0.008, 0.03, footprint));
    let litter = coverage.z * receptivity.z * up * up * mix(0.55, 1.0, litter_pattern);
    let frost = coverage.w * (1.0 - snow);
    let grazing = pow(1.0 - clamp(dot(geometric_normal, v), 0.0, 1.0), 4.0);
    let grain = fract(52.9829189 * fract(dot(floor(xz * 95.0), vec2f(0.06711056, 0.00583715))));
    let sparkle = step(0.985, grain) * (1.0 - smoothstep(0.005, 0.02, footprint)) * 0.12;
    base *= 1.0 - wet * surface.accumulation.wet.x;
    base = mix(base, surface.accumulation.litter.rgb, litter);
    base = mix(base, surface.accumulation.frost.rgb, frost * (0.16 + 0.28 * grazing));
    base = mix(base, surface.accumulation.snow.rgb + sparkle, snow);
    roughness *= mix(1.0, surface.accumulation.wet.y, wet);
    roughness = mix(roughness, 0.32, frost * 0.22);
    roughness = clamp(mix(roughness, surface.accumulation.snow.w, snow), 0.045, 1.0);
    metal *= (1.0 - snow) * (1.0 - litter);
    let n = unit(geometric_normal + normal_offset, geometric_normal);
    if mode == SHADING_UNLIT { return vec4f(base, 1.0); }
    if mode == SHADING_NORMALS { return vec4f(n * 0.5 + 0.5, 1.0); }
    let frost_sheen = surface.accumulation.frost.rgb * (frost * grazing * 0.03);
    let f0 = mix(vec3f(0.04) + frost_sheen, base, metal);
    let radiance = world_directional_radiance(surface.view, relative, lifted_dx, lifted_dy);
    let visibility = world_visibility_components_grad(surface.view, input.world, geometric_normal, input.position.xy, world_dx, world_dy);
    var csm = visibility.csm;
    var sun = world_cloud_visibility(surface.view, input.world, surface.view.sun_direction.xyz);
    if surface.material_grid.w > 0u {
        // A dominant caster already carries the sun. A secondary caster must
        // retain its own independent CSM and contact visibility.
        if surface.view.caster_direction.w == 2.0 {
            let cascades = surface.view.csm;
            let w = far_weight(cascades.splits, dot(vec4f(input.world, 1.0), cascades.depth_axis));
            if w > 0.0 && any(radiance.caster > vec3f(0.0)) {
                csm = sun_visibility(csm, w, far_visibility(lifted, surface.view.caster_direction.xyz));
            }
        } else if any(radiance.sun > vec3f(0.0)) {
            sun *= far_visibility(lifted, surface.view.sun_direction.xyz);
        }
    }
    let caster = visibility.contact * visibility.cloud * csm;
    var direct = direct_brdf(base, f0, metal, roughness, n, v, surface.view.sun_direction.xyz)
        * (radiance.sun * sun)
        + direct_brdf(base, f0, metal, roughness, n, v, surface.view.caster_direction.xyz) * radiance.caster * caster;
    let local_range = scene_local_range(input.position.xy, relative);
    for (var word = local_range.x; word < local_range.y; word += 1u) {
        let incident = scene_local_light(word, receiver);
        direct += direct_brdf(base, f0, metal, roughness, n, v, incident.direction) * incident.radiance;
    }
    let screen = world_screen_indirect(input.position.xy);
    let indirect = base * (1.0 - metal) * (surface.view.ambient.rgb + sky_radiance(surface.view, n) * 0.35 + screen.rgb);
    return vec4f(world_fog(surface.view, direct + indirect * occlusion * screen.a, input.world), 1.0);
}
