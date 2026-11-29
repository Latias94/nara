struct ViewData {
    world_to_clip: mat4x4<f32>,
    clip_to_world: mat4x4<f32>,
    eye: vec4<f32>,
    forward: vec4<f32>,
    ambient: vec4<f32>,
    sky_color: vec4<f32>,
    counts: vec4<u32>,
    shadow_matrices: array<mat4x4<f32>, 3>,
    shadow_splits: vec4<f32>,
    shadow_depth_axis: vec4<f32>,
    shadow_texel_sizes: vec4<f32>,
    shadow_inverse_depth_spans: vec4<f32>,
    sky_zenith: vec4<f32>,
    sky_ground: vec4<f32>,
};

struct Light {
    position_range: vec4<f32>,
    direction_outer: vec4<f32>,
    radiance: vec3<f32>,
    kind: u32,
    inner: f32,
    shadow_base: u32,
    shadow_outer_angle: f32,
    padding: u32,
};

struct LocalShadowTile {
    world_to_clip: mat4x4<f32>,
    atlas_rect: vec4<u32>,
};

struct DrawData {
    world_from_local: mat4x4<f32>,
    normal_from_local: mat4x4<f32>,
    base_color: vec4<f32>,
    emissive_cutoff: vec4<f32>,
    surface: vec4<f32>,
    skin_offset: u32,
    skin_count: u32,
    uv_mask: u32,
    flags: u32,
};

@group(0) @binding(0) var<uniform> view: ViewData;
@group(0) @binding(1) var<storage, read> lights: array<Light>;
@group(0) @binding(2) var sky_image: texture_2d<f32>;
@group(0) @binding(3) var sky_sampler: sampler;
@group(0) @binding(4) var shadow_map: texture_depth_2d_array;
@group(0) @binding(5) var shadow_sampler: sampler_comparison;
@group(0) @binding(6) var<uniform> shadow_camera: mat4x4<f32>;
@group(0) @binding(7) var local_shadow_atlas: texture_depth_2d;
@group(0) @binding(8) var<storage, read> local_shadow_tiles: array<LocalShadowTile>;

@group(1) @binding(0) var<storage, read> draws: array<DrawData>;
@group(1) @binding(1) var<storage, read> joints: array<mat4x4<f32>>;
@group(1) @binding(2) var<storage, read> instance_draws: array<u32>;

@group(2) @binding(0) var base_image: texture_2d<f32>;
@group(2) @binding(1) var base_sampler: sampler;
@group(2) @binding(2) var metal_rough_image: texture_2d<f32>;
@group(2) @binding(3) var metal_rough_sampler: sampler;
@group(2) @binding(4) var normal_image: texture_2d<f32>;
@group(2) @binding(5) var normal_sampler: sampler;
@group(2) @binding(6) var occlusion_image: texture_2d<f32>;
@group(2) @binding(7) var occlusion_sampler: sampler;
@group(2) @binding(8) var emissive_image: texture_2d<f32>;
@group(2) @binding(9) var emissive_sampler: sampler;

const PI: f32 = 3.14159265359;
const DIRECTIONAL: u32 = 0u;
const SPOT: u32 = 2u;
const HAS_NORMAL_MAP: u32 = 1u;
const REFLECTED_TRANSFORM: u32 = 2u;
const TWO_CHANNEL_NORMAL_MAP: u32 = 4u;
const REFLECTED_SKIN: u32 = 8u;
const SKY_PROCEDURAL: u32 = 2u;
const SKY_HDR: u32 = 3u;

struct Vertex {
    @location(0) position: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) tangent: vec4<f32>,
    @location(3) uv0: vec2<f32>,
    @location(4) uv1: vec2<f32>,
    @location(5) color: vec4<f32>,
    @location(6) joint_indices: vec4<u32>,
    @location(7) weights: vec4<f32>,
};

fn unit(v: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
    let scale = max(abs(v.x), max(abs(v.y), abs(v.z)));
    if scale > 0.0 {
        return normalize(v / scale);
    }
    return fallback;
}

// Normalized linear blend of the palette entries available to this vertex. A missing pose or
// vertex with no usable influences uses the bind pose.
fn skin(vertex: Vertex, draw: DrawData) -> mat4x4<f32> {
    var blend = mat4x4<f32>();
    var weight_sum = 0.0;
    if draw.skin_count != 0u {
        // The CPU stores one shared pose for every vertex when the draw has a uniform reflection.
        if (draw.flags & REFLECTED_SKIN) != 0u {
            return joints[draw.skin_offset];
        }
        for (var i = 0u; i < 4u; i += 1u) {
            let joint = vertex.joint_indices[i];
            let weight = vertex.weights[i];
            if weight > 0.0 && joint < draw.skin_count {
                blend += joints[draw.skin_offset + joint] * weight;
                weight_sum += weight;
            }
        }
    }
    if weight_sum > 0.0 {
        return blend * (1.0 / weight_sum);
    }
    return mat4x4<f32>(
        vec4(1.0, 0.0, 0.0, 0.0), vec4(0.0, 1.0, 0.0, 0.0),
        vec4(0.0, 0.0, 1.0, 0.0), vec4(0.0, 0.0, 0.0, 1.0),
    );
}

struct Varyings {
    @invariant @builtin(position) position: vec4<f32>,
    @location(0) world: vec3<f32>,
    @location(1) normal: vec3<f32>,
    @location(2) tangent: vec4<f32>,
    @location(3) uv0: vec2<f32>,
    @location(4) uv1: vec2<f32>,
    @location(5) color: vec4<f32>,
    @location(6) @interpolate(flat) draw_index: u32,
};

@vertex
fn vs_mesh(vertex: Vertex, @builtin(instance_index) instance: u32) -> Varyings {
    let draw_index = instance_draws[instance];
    let draw = draws[draw_index];
    let pose = skin(vertex, draw);
    let local = pose * vec4(vertex.position, 1.0);
    let world = draw.world_from_local * vec4(local.xyz, 1.0);
    let tangent = draw.world_from_local * pose * vec4(vertex.tangent.xyz, 0.0);
    // Cofactors follow the deformed triangle winding. Compensate for the pipeline's
    // front-face flip when the draw shares one reflected pose, then orient per fragment.
    let a = cross(pose[1].xyz, pose[2].xyz);
    let b = cross(pose[2].xyz, pose[0].xyz);
    let c = cross(pose[0].xyz, pose[1].xyz);
    let skin_sign = select(1.0, -1.0, (draw.flags & REFLECTED_SKIN) != 0u);
    let local_normal = (mat3x3(a, b, c) * vertex.normal) * skin_sign;
    let normal = draw.normal_from_local * vec4(local_normal, 0.0);
    let world_sign = select(1.0, -1.0, (draw.flags & REFLECTED_TRANSFORM) != 0u);
    return Varyings(
        view.world_to_clip * world, world.xyz, unit(normal.xyz, vec3(0.0)),
        vec4(unit(tangent.xyz, vec3(0.0)), vertex.tangent.w * world_sign * skin_sign),
        vertex.uv0, vertex.uv1, vertex.color, draw_index,
    );
}

fn select_uv(uv0: vec2<f32>, uv1: vec2<f32>, mask: u32, slot: u32) -> vec2<f32> {
    return select(uv0, uv1, (mask & (1u << slot)) != 0u);
}

fn base_color(input: Varyings, draw: DrawData) -> vec4<f32> {
    let uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 0u);
    return textureSample(base_image, base_sampler, uv) * draw.base_color * input.color;
}

struct SurfaceNormals {
    shading: vec3<f32>,
    geometric: vec3<f32>,
};

fn surface_normals(input: Varyings, draw: DrawData, front: bool) -> SurfaceNormals {
    let dx = dpdx(input.world);
    let dy = dpdy(input.world);
    let face_sign = select(-1.0, 1.0, front);
    let geometric = unit(cross(dy, dx), vec3(0.0, 1.0, 0.0));
    let n = unit(input.normal * face_sign, geometric);
    let uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 2u);
    let du = dpdx(uv);
    let dv = dpdy(uv);
    var texture_normal = textureSample(normal_image, normal_sampler, uv).xyz * 2.0 - 1.0;
    if (draw.flags & HAS_NORMAL_MAP) == 0u {
        return SurfaceNormals(n, geometric);
    }
    if (draw.flags & TWO_CHANNEL_NORMAL_MAP) != 0u {
        texture_normal.z = sqrt(max(0.0, 1.0 - dot(texture_normal.xy, texture_normal.xy)));
    }

    // Asset tangents are defined for UV0. Derive the basis for UV1 or absent tangents.
    var tangent = input.tangent.xyz;
    var handedness = input.tangent.w;
    if handedness == 0.0 || (draw.uv_mask & 4u) != 0u {
        let determinant = du.x * dv.y - du.y * dv.x;
        if determinant == 0.0 {
            return SurfaceNormals(n, geometric);
        }
        tangent = (dx * dv.y - dy * du.y) * sign(determinant);
        let bitangent = (dy * du.x - dx * dv.x) * sign(determinant);
        handedness = sign(dot(cross(n, tangent), bitangent));
    } else {
        handedness = sign(handedness) * face_sign;
    }
    tangent = unit(tangent - n * dot(n, tangent), vec3(0.0));
    let bitangent = cross(n, tangent) * handedness;
    let mapped = vec3(texture_normal.xy * draw.surface.z, texture_normal.z);
    let shading = unit(tangent * mapped.x + bitangent * mapped.y + n * mapped.z, n);
    return SurfaceNormals(shading, geometric);
}

fn fresnel(f0: vec3<f32>, cos_theta: f32) -> vec3<f32> {
    return f0 + (vec3(1.0) - f0) * pow(1.0 - cos_theta, 5.0);
}

fn direct_brdf(
    albedo: vec3<f32>, f0: vec3<f32>, metal: f32, roughness: f32,
    n: vec3<f32>, v: vec3<f32>, l: vec3<f32>,
) -> vec3<f32> {
    let no_l = max(0.0, dot(n, l));
    if no_l == 0.0 {
        return vec3(0.0);
    }
    let h = unit(v + l, n);
    let no_v = max(0.0001, dot(n, v));
    let no_h = max(0.0, dot(n, h));
    let f = fresnel(f0, clamp(dot(v, h), 0.0, 1.0));
    let a2 = pow(roughness, 4.0);
    let d = (no_h * a2 - no_h) * no_h + 1.0;
    let distribution = a2 / (PI * d * d);
    let ggx_v = no_l * sqrt(no_v * no_v * (1.0 - a2) + a2);
    let ggx_l = no_v * sqrt(no_l * no_l * (1.0 - a2) + a2);
    let visibility = 0.5 / max(ggx_v + ggx_l, 0.0001);
    let diffuse = (vec3(1.0) - f) * albedo * ((1.0 - metal) / PI);
    return (diffuse + f * (distribution * visibility)) * no_l;
}

fn toward_light(light: Light, world: vec3<f32>) -> vec4<f32> {
    if light.kind == DIRECTIONAL {
        return vec4(-light.direction_outer.xyz, 1.0);
    }
    let delta = light.position_range.xyz - world;
    let distance = length(delta);
    let l = unit(delta, vec3(0.0));
    let relative = distance / light.position_range.w;
    let window = max(0.0, 1.0 - pow(relative, 4.0));
    var attenuation = window * window / max(distance * distance, 0.01);
    if light.kind == SPOT {
        let cos_angle = dot(-l, light.direction_outer.xyz);
        let outer = light.direction_outer.w;
        let ramp = clamp((cos_angle - outer) / max(light.inner - outer, 0.00001), 0.0, 1.0);
        attenuation *= ramp * ramp;
    }
    return vec4(l, attenuation);
}

fn sample_cascade(cascade: u32, world: vec3<f32>, offset_normal: vec3<f32>) -> f32 {
    let texel = view.shadow_texel_sizes[cascade];
    let receiver = world + offset_normal * (0.6 * texel);
    let clip = view.shadow_matrices[cascade] * vec4(receiver, 1.0);
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    if any(uv < vec2(0.0)) || any(uv > vec2(1.0)) || ndc.z < 0.0 || ndc.z > 1.0 {
        return 1.0;
    }
    let bias = 0.1 * texel * view.shadow_inverse_depth_spans[cascade];
    return textureSampleCompareLevel(shadow_map, shadow_sampler, uv, i32(cascade), ndc.z + bias);
}

fn directional_shadow(world: vec3<f32>, geometric: vec3<f32>, light: vec3<f32>) -> f32 {
    let depth = dot(vec4(world, 1.0), view.shadow_depth_axis);
    let splits = view.shadow_splits;
    if depth >= splits.z {
        return 1.0;
    }
    var cascade = 0u;
    if depth > splits.x { cascade = 1u; }
    if depth > splits.y { cascade = 2u; }
    let previous = select(0.0, splits[max(cascade, 1u) - 1u], cascade > 0u);
    let end = splits[cascade];
    let start = mix(end, previous, 0.10);
    // Keep the receiver offset on the visible side at a smooth-shaded terminator.
    let no_l = clamp(dot(geometric, light), -1.0, 1.0);
    let grazing = sqrt(max(0.0, 1.0 - no_l * no_l));
    let offset_normal = geometric * grazing;
    let current = sample_cascade(cascade, world, offset_normal);
    if depth <= start {
        return current;
    }
    var next = 1.0;
    if cascade < 2u {
        next = sample_cascade(cascade + 1u, world, offset_normal);
    }
    return mix(current, next, smoothstep(start, end, depth));
}

// The axis and sign order matches the six consecutive projections in local_shadows.rs.
fn point_shadow_face(delta: vec3<f32>) -> u32 {
    let axis = abs(delta);
    if axis.x >= max(axis.y, axis.z) {
        return select(1u, 0u, delta.x >= 0.0);
    }
    if axis.y >= axis.z {
        return select(3u, 2u, delta.y >= 0.0);
    }
    return select(5u, 4u, delta.z >= 0.0);
}

fn local_shadow(light: Light, world: vec3<f32>, geometric: vec3<f32>, to_light: vec3<f32>) -> f32 {
    var index = light.shadow_base - 1u;
    if light.kind != SPOT {
        index += point_shadow_face(world - light.position_range.xyz);
    }
    if index >= arrayLength(&local_shadow_tiles) {
        return 1.0;
    }
    let tile = local_shadow_tiles[index];
    if tile.atlas_rect.z == 0u {
        return 1.0;
    }
    let receiver = tile.world_to_clip * vec4(world, 1.0);
    if receiver.w <= 0.0 {
        return 1.0;
    }
    let clip_x = vec3(tile.world_to_clip[0].x, tile.world_to_clip[1].x, tile.world_to_clip[2].x);
    let world_texel = (receiver.w / f32(tile.atlas_rect.z)) * (2.0 / length(clip_x));
    let no_l = clamp(dot(geometric, to_light), -1.0, 1.0);
    let grazing = sqrt(max(0.0, 1.0 - no_l * no_l));
    let offset = tile.world_to_clip * vec4(geometric * (0.3 * world_texel * grazing), 0.0);
    let clip = receiver + offset;
    if clip.w <= 0.0 || clip.z < 0.0 || clip.z > clip.w || any(abs(clip.xy) > vec2(clip.w)) {
        return 1.0;
    }
    let ndc = clip.xyz / clip.w;
    let uv = vec2(ndc.x * 0.5 + 0.5, 0.5 - ndc.y * 0.5);
    let size = vec2<f32>(tile.atlas_rect.zw);
    // Leave half a texel of headroom beyond the bilinear footprint, even after normalization.
    let texel = vec2<f32>(tile.atlas_rect.xy) + clamp(uv * size, vec2(1.0), size - vec2(1.0));
    let atlas_uv = texel / vec2<f32>(textureDimensions(local_shadow_atlas));
    let bias = ndc.z * 0.0001 + 0.0000001;
    return textureSampleCompareLevel(local_shadow_atlas, shadow_sampler, atlas_uv, ndc.z + bias);
}

fn environment(direction: vec3<f32>) -> vec4<f32> {
    if view.counts.y == SKY_HDR {
        return vec4(ibl_sky(direction), 1.0);
    }
    if view.counts.y == SKY_PROCEDURAL {
        let pole = select(view.sky_ground, view.sky_zenith, direction.y >= 0.0);
        return mix(view.sky_color, pole, abs(direction.y));
    }
    var u = 0.5;
    if any(direction.xz != vec2(0.0)) {
        u += atan2(direction.z, direction.x) / (2.0 * PI);
    }
    let v = acos(clamp(direction.y, -1.0, 1.0)) / PI;
    return vec4(textureSampleLevel(sky_image, sky_sampler, vec2(u, v), 0.0).rgb, 1.0);
}

fn diffuse_environment(n: vec3<f32>) -> vec3<f32> {
    if view.counts.y != SKY_PROCEDURAL {
        return ibl_diffuse(n);
    }
    // Cosine-convolve the l=0, 1, 2 terms of the piecewise-linear sky gradient.
    let y = n.y;
    let odd = (view.sky_zenith.rgb - view.sky_ground.rgb) * 0.5;
    let even = (view.sky_zenith.rgb + view.sky_ground.rgb) * 0.5 - view.sky_color.rgb;
    let p2 = 0.5 * (3.0 * y * y - 1.0);
    return max(view.sky_color.rgb + odd * ((2.0 / 3.0) * y) + even * (0.5 + 0.15625 * p2), vec3(0.0));
}

fn specular_environment(n: vec3<f32>, v: vec3<f32>, rough: f32, f0: vec3<f32>) -> EnvironmentSpecular {
    if view.counts.y != SKY_PROCEDURAL {
        return ibl_specular(n, v, rough, f0);
    }
    let reflection = reflect(-v, n);
    let axis = unit(mix(reflection, n, rough * rough), n);
    let up = select(vec3(0.0, 1.0, 0.0), vec3(1.0, 0.0, 0.0), abs(axis.y) > 0.9);
    let tangent = unit(cross(up, axis), vec3(0.0, 0.0, 1.0));
    let bitangent = cross(axis, tangent);
    let spread = rough * rough;
    // Widen the procedural sky's angular footprint for rough materials.
    let center = environment(axis).rgb;
    let ring = environment(unit(axis + tangent * spread, axis)).rgb
        + environment(unit(axis - tangent * spread, axis)).rgb
        + environment(unit(axis + bitangent * spread, axis)).rgb
        + environment(unit(axis - bitangent * spread, axis)).rgb;
    let sampled = mix(center, ring * 0.25, rough);
    let no_v = clamp(dot(v, n), 0.0, 1.0);
    let f90 = max(vec3(1.0 - rough), f0);
    let reflectance = f0 + (f90 - f0) * pow(1.0 - no_v, 5.0);
    return EnvironmentSpecular(sampled, reflectance);
}

struct MaterialInput {
    world_position: vec3f,
    world_normal: vec3f,
    uv0: vec2f,
    uv1: vec2f,
    base_color: vec3f,
    shaded_color: vec3f,
    roughness: f32,
    metallic: f32,
};

fn shade(input: Varyings, draw: DrawData, base: vec3<f32>, front: bool) -> vec3<f32> {
    let metal_rough_uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 1u);
    let metal_rough = textureSample(metal_rough_image, metal_rough_sampler, metal_rough_uv);
    let metal = clamp(draw.surface.x * metal_rough.b, 0.0, 1.0);
    let rough = clamp(draw.surface.y * metal_rough.g, 0.045, 1.0);
    let ao_uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 3u);
    let ao = mix(1.0, textureSample(occlusion_image, occlusion_sampler, ao_uv).r, draw.surface.w);
    let emissive_uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 4u);
    let emissive = textureSample(emissive_image, emissive_sampler, emissive_uv).rgb;
    let normals = surface_normals(input, draw, front);
    let n = normals.shading;
    let v = unit(select(-view.forward.xyz, view.eye.xyz - input.world, view.eye.w != 0.0), n);
    let f0 = mix(vec3(0.04), base, metal);
    var indirect = view.ambient.rgb * base * (1.0 - metal);
    if view.counts.y != 0u {
        let specular = specular_environment(n, v, rough, f0);
        let ks = clamp(specular.reflectance, vec3(0.0), vec3(1.0));
        indirect += diffuse_environment(n) * base * (vec3(1.0) - ks) * (1.0 - metal);
        indirect += specular.radiance * ks;
    }
    var outgoing = indirect * ao + draw.emissive_cutoff.rgb * emissive;
    for (var index = 0u; index < view.counts.x; index += 1u) {
        let light = lights[index];
        let l = toward_light(light, input.world);
        if l.w == 0.0 {
            continue;
        }
        var visibility = 1.0;
        if view.counts.z == index + 1u {
            visibility = directional_shadow(input.world, normals.geometric, l.xyz);
        } else if light.shadow_base != 0u {
            visibility = local_shadow(light, input.world, normals.geometric, l.xyz);
        }
        outgoing += direct_brdf(base, f0, metal, rough, n, v, l.xyz) * light.radiance * (l.w * visibility);
    }
    return material_color(MaterialInput(input.world, n, input.uv0, input.uv1, base, outgoing, rough, metal));
}

@fragment
fn fs_opaque(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let draw = draws[input.draw_index];
    let base = base_color(input, draw);
    return vec4(shade(input, draw, base.rgb, front), 1.0);
}

@fragment
fn fs_mask(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let draw = draws[input.draw_index];
    let base = base_color(input, draw);
    let shaded = shade(input, draw, base.rgb, front);
    if base.a < draw.emissive_cutoff.w {
        discard;
    }
    return vec4(shaded, 1.0);
}

@fragment
fn fs_blend(input: Varyings, @builtin(front_facing) front: bool) -> @location(0) vec4<f32> {
    let draw = draws[input.draw_index];
    let base = base_color(input, draw);
    return vec4(shade(input, draw, base.rgb, front) * base.a, base.a);
}

struct ShadowVertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv0: vec2<f32>,
    @location(1) uv1: vec2<f32>,
    @location(2) alpha: f32,
    @location(3) @interpolate(flat) draw_index: u32,
};

@vertex
fn vs_shadow(vertex: Vertex, @builtin(instance_index) instance: u32) -> ShadowVertex {
    let draw = draws[instance];
    let local = skin(vertex, draw) * vec4(vertex.position, 1.0);
    let world = draw.world_from_local * vec4(local.xyz, 1.0);
    return ShadowVertex(shadow_camera * world, vertex.uv0, vertex.uv1, vertex.color.a, instance);
}

@fragment
fn fs_shadow_mask(input: ShadowVertex) {
    let draw = draws[input.draw_index];
    let uv = select_uv(input.uv0, input.uv1, draw.uv_mask, 0u);
    let alpha = textureSample(base_image, base_sampler, uv).a * draw.base_color.a * input.alpha;
    if alpha < draw.emissive_cutoff.w {
        discard;
    }
}

struct SkyVertex {
    @builtin(position) position: vec4<f32>,
    @location(0) clip: vec2<f32>,
};

@vertex
fn vs_sky(@builtin(vertex_index) vertex: u32) -> SkyVertex {
    let clip = array(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0))[vertex];
    return SkyVertex(vec4(clip, 0.0, 1.0), clip);
}

@fragment
fn fs_sky(input: SkyVertex) -> @location(0) vec4<f32> {
    if view.counts.y != 0u {
        let near = view.clip_to_world * vec4(input.clip, 1.0, 1.0);
        let far = view.clip_to_world * vec4(input.clip, 0.0, 1.0);
        let direction = unit(far.xyz - near.xyz * (far.w / near.w), view.forward.xyz);
        let color = environment(direction);
        return vec4(color.rgb * color.a, color.a);
    }
    return vec4(view.sky_color.rgb * view.sky_color.a, view.sky_color.a);
}
