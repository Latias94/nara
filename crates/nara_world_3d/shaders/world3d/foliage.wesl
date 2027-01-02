import package::pbr::scene_lighting::{scene_lighting_surface, scene_local_light, scene_local_range};
import package::core::scattering::henyey_greenstein;
import package::core::global_shader_params::GlobalShaderParams;
import package::core::math::{PI, unit};
import package::world3d::light_cookies::world_directional_radiance;
import package::world3d::lighting::{
    WorldView, sky_radiance, to_eye, world_screen_indirect, world_cloud_visibility, world_fog,
    world_visibility,
};

// first_vertex selects topology without a second pipeline or a nonzero first_instance.
const FAR_VERTEX_BASE = 20u;
const CLUMP_LEAN_MAX: f32 = 0.65;
const TRAIL_RES_F32: f32 = 256.0;

struct FoliageAccumulation {
    cascades: array<vec4f, 3>,
    snow: vec4f,
    litter: vec4f,
    frost: vec4f,
    wet: vec4f, // Darkening, roughness scale, active cascades, reserved.
    scales: vec4f,
}

struct Foliage {
    view: WorldView,
    grid_axes: mat3x3f, // X, up, and Z axes of the world sampling grid.
    height_from_eye: vec4f, // Projects local terrain coordinates onto the grid's up axis.
    normal_from_local: mat3x3f,
    frustum: array<vec4f, 6>,
    local_from_grid: array<vec4f, 2>,
    camera_spacing: vec4f, // Current origin relative to the previous origin and grid cell size.
    grid_offsets: vec4f, // First grid cell relative to the eye and to the field origin.
    cell_origin: vec4u, // Low integer bits of the first absolute world cell.
    cells: vec4u, // Cell counts and ceil(log2(count)) on X and Z.
    field: vec4u, // Source columns, rows, seed, and splat channel (4+ disables filtering).
    terrain: vec4f, // Source XZ extent, height scale, and minimum world elevation.
    splat_grid: vec4f, // Splat columns, rows, and XZ extent.
    clipmap: vec4u, // Ring resolution/count, apron width, hole bitset word offset (0 disables).
    edge_steps: vec4f,
    edge_half: vec4f,
    edge_camera: vec4f, // xy: terrain grid eye, z: geometry LOD cutoff in meters
    morph_bands: vec4f, // Anchor blend start/end, height blend start/end.
    rings: array<vec4f, 11>, // Snapped source-grid center and XZ step per ring.
    limits: vec4f, // Minimum up cosine, minimum splat weight, view and LOD distances.
    blade: vec4f, // Width, minimum and maximum height, capacity.
    wind: vec4f,
    globals: GlobalShaderParams,
    clump_params: vec4f, // [clump_scale, clump_strength, clump_lean_coherence, clump_step]
    clump_origin: vec4f, // [clump_origin_frac_x, clump_origin_frac_z, terrain_root_blend, terrain_normal_blend]
    clump_cell_origin: vec4u, // [clump_cell_x, clump_cell_z, has_non_grass_species, trail_enabled]
    trail_params: vec4f, // [origin_from_eye_x, origin_from_eye_z, inv_extent, camera_y_minus_ref_y]
    terrain_slope: vec4f, // [slope_layer (<0 disabled), slope_start, slope_end, has_rgba_splat]
    terrain_material_grid: vec4u, // [cols, rows, layer_count, is_indexed]
    terrain_layer_colors: array<vec4f, 16>, // Linear base_color RGB per terrain palette layer.
    species_params: array<vec4f, 5>, // [cdf, height_scale, width_scale, kind_discriminant]
    species_colors: array<vec4f, 5>, // [accent_r, accent_g, accent_b, weight]
    interactor_count: u32,
    pixel_card_mode: u32,
    lighting_bands: u32,
    sway_quantize_steps: f32,
    phases: vec4f, // Rolling wind and gust phases, then NDC units per viewport pixel.
    colors: array<vec4f, 4>, // Root, tip, dry tip, and subsurface colors in linear RGB.
    previous_clip: mat4x4f,
    previous_clip_to_view_depth: vec4f,
    previous_globals: GlobalShaderParams,
    previous_wind: vec4f, // Local phases and zeroed wind tile shift.
    jitter: vec4f, // Current and previous NDC jitter.
    style_params: vec4f, // [blade_arch, view_tilt, width_compensation, wind_wave_sheen]
    previous_forward: vec4f, // Previous view forward direction for velocity view-tilt continuity.
    accumulation: FoliageAccumulation,
}

struct Blade {
    position_from_eye: vec3f,
    height: f32,
    facing_sin_cos: vec2f,
    width: f32,
    lean: f32,
    packed_normal: u32,
    packed_ground_species: u32,
    packed_variation: u32,
    clump_bend_xy: u32,
}

fn pack_octahedral_normal(n: vec3f) -> u32 {
    let inv_l1 = 1.0 / max(abs(n.x) + abs(n.y) + abs(n.z), 1.0e-8);
    var p = n.xz * inv_l1;
    if n.y < 0.0 {
        let sx = select(-1.0, 1.0, p.x >= 0.0);
        let sz = select(-1.0, 1.0, p.y >= 0.0);
        p = (1.0 - abs(p.yx)) * vec2f(sx, sz);
    }
    return pack2x16snorm(clamp(p, vec2f(-1.0), vec2f(1.0)));
}

fn unpack_octahedral_normal(packed: u32) -> vec3f {
    let p = unpack2x16snorm(packed);
    var n = vec3f(p.x, 1.0 - abs(p.x) - abs(p.y), p.y);
    if n.y < 0.0 {
        let sx = select(-1.0, 1.0, n.x >= 0.0);
        let sz = select(-1.0, 1.0, n.z >= 0.0);
        let folded = (1.0 - abs(n.zx)) * vec2f(sx, sz);
        n.x = folded.x;
        n.z = folded.y;
    }
    return normalize(n);
}

fn pack_ground_species(linear_rgb: vec3f, species_slot: u32, snow_frost: f32) -> u32 {
    let enc = pack4x8unorm(vec4f(sqrt(clamp(linear_rgb, vec3f(0.0), vec3f(1.0))), 0.0)) & 0x00ffffffu;
    let snow_q = min(u32(clamp(snow_frost, 0.0, 1.0) * 31.0 + 0.5), 31u);
    return enc | ((species_slot & 0x7u) << 24u) | (snow_q << 27u);
}

fn unpack_ground_albedo(packed: u32) -> vec3f {
    let s = unpack4x8unorm(packed).rgb;
    return s * s;
}

fn unpack_species_slot(packed: u32) -> u32 {
    return min((packed >> 24u) & 0x7u, 4u);
}

fn unpack_snow_frost(packed: u32) -> f32 {
    return f32((packed >> 27u) & 0x1fu) * (1.0 / 31.0);
}

fn species_kind_for_slot(slot: u32) -> u32 {
    return min(u32(grass.species_params[min(slot, 4u)].w + 0.5), 4u);
}

@group(0) @binding(0) var<uniform> grass: Foliage;
@group(0) @binding(1) var<storage, read> blades: array<Blade>;

struct Interactor {
    position_radius: vec4f,
    axis_half_height: vec4f,
    velocity_strength: vec4f,
    params: vec4f,
}

@group(2) @binding(0) var wind_noise: texture_2d<f32>;
@group(2) @binding(1) var wind_repeat: sampler;
@group(2) @binding(2) var<storage, read> interactors: array<Interactor>;
@group(2) @binding(3) var trail_map: texture_2d<f32>;
@group(2) @binding(4) var trail_clamp: sampler;

struct BladeVertex {
    @invariant @builtin(position) position: vec4f,
    @location(0) point_from_eye: vec3f,
    @location(1) normal: vec3f,
    @location(2) @interpolate(flat) terrain_normal: vec3f,
    @if(PER_SAMPLE) @location(3) @interpolate(perspective, sample) height_wave: vec2f,
    @else @location(3) height_wave: vec2f,
    @location(4) @interpolate(flat) packed_variation: u32,
    @if(PER_SAMPLE) @location(5) @interpolate(perspective, sample) blade_side: f32,
    @else @location(5) blade_side: f32,
    @location(6) @interpolate(flat) across: vec3f,
    @location(7) @interpolate(flat) packed_ground_species: u32,
}

struct SpeciesMask {
    coverage: f32,
    accent: f32,
    center: f32,
}

// Unified, side-effect-free botanical silhouette mask shared by Color, Depth Prepass, and CSM Shadow.
fn eval_species_shape(kind: u32, u: f32, t: f32, variant: f32) -> SpeciesMask {
    if kind == 0u {
        return SpeciesMask(1.0, 0.0, 0.0);
    }
    if kind == 1u {
        // Wildflower: slender stem + 5-petal polar blossom crown at t in [0.56, 1.0].
        let stem_half = mix(0.14, 0.09, clamp(t / 0.68, 0.0, 1.0));
        let in_stem = select(0.0, 1.0, t <= 0.76 && abs(u) <= stem_half);
        let p = vec2f(u / 0.92, (t - 0.78) / 0.21);
        let r = length(p);
        let angle = atan2(p.y, p.x) + variant * (2.0 * PI);
        let petal_radius = 0.62 + 0.34 * pow(0.5 + 0.5 * cos(5.0 * angle), 0.75);
        let in_blossom = select(0.0, 1.0, r <= petal_radius);
        let is_stamen = select(0.0, 1.0, r <= 0.27);
        return SpeciesMask(max(in_stem, in_blossom), in_blossom, is_stamen);
    }
    if kind == 2u {
        // Clover: thin petiole + 3-lobed trefoil rosette with pale crescent chevron.
        let stem_half = 0.10;
        let in_stem = select(0.0, 1.0, t <= 0.56 && abs(u) <= stem_half);
        let p = vec2f(u / 0.94, (t - 0.68) / 0.30);
        let rot = variant * (2.0 * PI);
        let c = cos(rot);
        let s = sin(rot);
        let pr = vec2f(p.x * c - p.y * s, p.x * s + p.y * c);
        let r = length(pr);
        let ang = atan2(pr.y, pr.x);
        let lobe = 0.5 + 0.5 * cos(3.0 * ang);
        let leaflet_r = 0.32 + 0.64 * pow(lobe, 0.55);
        let in_clover = select(0.0, 1.0, r <= leaflet_r);
        let chevron = select(0.0, 1.0, in_clover > 0.5 && abs(r - 0.46) < 0.08 && lobe > 0.55);
        return SpeciesMask(max(in_stem, in_clover), in_clover, chevron);
    }
    if kind == 3u {
        // Fern: central rachis + paired serrated pinnae along the lanceolate frond.
        let rachis_half = mix(0.11, 0.04, t);
        let in_rachis = select(0.0, 1.0, abs(u) <= rachis_half);
        let pinna_freq = 9.0 + floor(variant * 4.0);
        let phase = (t - 0.12) * pinna_freq;
        let local_p = fract(phase - abs(u) * 0.28);
        let env = smoothstep(0.08, 0.24, t) * (1.0 - smoothstep(0.55, 1.0, t) * 0.85);
        let leaflet_band = smoothstep(0.10, 0.22, local_p) * (1.0 - smoothstep(0.68, 0.86, local_p));
        let outer_limit = env * (0.22 + 0.78 * leaflet_band);
        let in_pinna = select(0.0, 1.0, t >= 0.10 && abs(u) <= outer_limit);
        return SpeciesMask(max(in_rachis, in_pinna), in_pinna, in_rachis);
    }
    // Reed (kind == 4): slender stalk + cylindrical cattail seed-head in t in [0.69, 0.95].
    let stalk_half = mix(0.32, 0.16, t);
    let in_stalk = select(0.0, 1.0, abs(u) <= stalk_half);
    let head_t = (t - 0.82) / 0.13;
    let head_profile = sqrt(max(0.0, 1.0 - head_t * head_t * 0.85));
    let in_head = select(0.0, 1.0, abs(head_t) <= 1.0 && abs(u) <= 0.78 * head_profile);
    let head_core = select(0.0, 1.0, in_head > 0.5 && abs(u) < 0.25);
    return SpeciesMask(max(in_stalk, in_head), in_head, head_core);
}

fn species_coverage(kind: u32, u: f32, t: f32, variant: f32) -> f32 {
    return eval_species_shape(kind, u, t, variant).coverage;
}

// Project a world direction into the screen plane at the current point. The common
// denominator can be omitted when only the projected direction is needed.
fn screen_direction(projection: mat4x4f, point_clip: vec4f, direction: vec3f) -> vec2f {
    let clip_delta = projection * vec4f(direction, 0.0);
    return (clip_delta.xy * point_clip.w - point_clip.xy * clip_delta.w) / grass.phases.zw;
}

fn wind_bend(blade: Blade, tint: f32, clump_phase: f32, globals: GlobalShaderParams, phases: vec2f, shift: vec2f) -> vec2f {
    if grass.wind.z == 0.0 {
        return vec2f(0.0);
    }
    if globals.wind_tile.z > 0.0 {
        if globals.wind.z == 0.0 {
            return vec2f(0.0);
        }
        let uv = globals.wind_tile.xy + (blade.position_from_eye.xz + shift) * globals.wind_tile.z;
        let noise = textureSampleLevel(wind_noise, wind_repeat, uv, 0.0) * 2.0 - 1.0;
        let gust = (0.75 * noise.x + 0.25 * noise.y) * globals.wind_tile.w;
        let velocity = (globals.wind.xy * (1.0 + gust) + noise.zw * globals.wind_motion.w)
            * globals.wind.z;
        return grass.wind.z * velocity / (2.0 + length(velocity));
    }
    let breeze = grass.wind.xy;
    let wind_side = vec2f(-breeze.y, breeze.x);
    let uv = blade.position_from_eye.xz * grass.wind.w;
    let wave = sin(dot(uv, breeze) - phases.x);
    let gust_phase = mix(tint, clump_phase, grass.clump_params.y * 0.5);
    let gust = sin(dot(uv, breeze * 0.63 + wind_side * 0.84) - phases.y + gust_phase);
    return grass.wind.z * (breeze * (0.42 + 0.48 * wave) + wind_side * (0.24 * gust));
}

fn terrain_tangent(v: vec3f, normal: vec3f) -> vec3f {
    return v - normal * dot(v, normal);
}

fn trample(blade: Blade, terrain_normal: vec3f, up: vec3f) -> vec4f {
    var strongest = 0.0;
    var push = vec3f(0.0);
    var total_weight = 0.0;
    for (var i = 0u; i < grass.interactor_count; i += 1u) {
        let row = interactors[i];
        let delta = blade.position_from_eye - row.position_radius.xyz;
        let half_height = row.axis_half_height.w;
        let falloff = max(row.params.x, 1.0e-4);
        let reach = row.position_radius.w + falloff + half_height + blade.height;
        if dot(delta, delta) >= reach * reach {
            continue;
        }
        let axis = row.axis_half_height.xyz;
        let parallel = dot(up, axis);
        let axial = dot(delta, axis);
        let vertical = dot(delta, up);
        let along_blade = clamp((parallel * axial - vertical) / max(1.0 - parallel * parallel, 1.0e-5), 0.0, blade.height);
        let along_axis = clamp(axial + parallel * along_blade, -half_height, half_height);
        let blade_contact = clamp(parallel * along_axis - vertical, 0.0, blade.height);
        let separation = delta + up * blade_contact - axis * along_axis;
        let outside = length(separation) - row.position_radius.w;
        let weight = clamp(row.velocity_strength.w * (1.0 - smoothstep(0.0, falloff, outside)), 0.0, 1.0);
        let outward = terrain_tangent(separation, terrain_normal);
        push += (outward / max(0.05, length(outward))) * weight * weight;
        total_weight += weight * weight;
        strongest = max(strongest, weight);
    }
    return vec4f(push / max(total_weight, 1.0e-6), strongest);
}

fn sample_trail(blade: Blade, terrain_normal: vec3f) -> vec4f {
    if grass.clump_cell_origin.w == 0u || grass.trail_params.z <= 0.0 {
        return vec4f(0.0);
    }
    let uv = (blade.position_from_eye.xz - grass.trail_params.xy) * grass.trail_params.z;
    let edge = min(min(uv.x, 1.0 - uv.x), min(uv.y, 1.0 - uv.y));
    let fade = smoothstep(0.0, 2.0 / TRAIL_RES_F32, edge);
    if fade <= 0.0 {
        return vec4f(0.0);
    }
    let raw = textureSampleLevel(trail_map, trail_clamp, clamp(uv, vec2f(0.0), vec2f(1.0)), 0.0);
    let crush = clamp(raw.z, 0.0, 1.0) * fade;
    if crush <= 1.0e-4 {
        return vec4f(0.0);
    }
    let contact_y = raw.w / max(raw.z, 1.0e-4);
    let blade_y = blade.position_from_eye.y + grass.trail_params.w;
    let vert_gap = abs(blade_y - contact_y);
    let vert_mask = 1.0 - smoothstep(blade.height + 1.0, blade.height + 2.5, vert_gap);
    let final_crush = crush * vert_mask;
    if final_crush <= 1.0e-4 {
        return vec4f(0.0);
    }
    let dir_xz = raw.xy / max(raw.z, 1.0e-4);
    let dir_len = length(dir_xz);
    let norm_xz = select(vec2f(0.0), dir_xz / dir_len, dir_len > 1.0e-4);
    let world_dir = terrain_tangent(vec3f(norm_xz.x, 0.0, norm_xz.y), terrain_normal);
    let outward = unit(world_dir, vec3f(norm_xz.x, 0.0, norm_xz.y));
    return vec4f(outward, final_crush);
}

fn blade_thin_density(distance: f32, lod_distance: f32, view_distance: f32) -> f32 {
    let thin = smoothstep(lod_distance, view_distance, distance);
    return 1.0 - 0.84 * thin * (1.35 - 0.35 * thin);
}

fn blade_dist_width_scale(
    distance: f32,
    lod_distance: f32,
    view_distance: f32,
    width_compensation: f32,
    pixel_card_mode: u32,
) -> f32 {
    if pixel_card_mode != 0u {
        return 1.0;
    }
    let thin_density = blade_thin_density(distance, lod_distance, view_distance);
    let raw_width_comp = min(inverseSqrt(max(thin_density, 0.12)), 2.25);
    return mix(1.0, raw_width_comp, width_compensation);
}

fn bezier_pos(p0: vec3f, p1: vec3f, p2: vec3f, p3: vec3f, t: f32) -> vec3f {
    let u = 1.0 - t;
    return p0 * (u * u * u)
        + p1 * (3.0 * u * u * t)
        + p2 * (3.0 * u * t * t)
        + p3 * (t * t * t);
}

fn bezier_tan(p0: vec3f, p1: vec3f, p2: vec3f, p3: vec3f, t: f32) -> vec3f {
    let u = 1.0 - t;
    return (p1 - p0) * (3.0 * u * u)
        + (p2 - p1) * (6.0 * u * t)
        + (p3 - p2) * (3.0 * t * t);
}

struct BladeSpine {
    center: vec3f,
    tangent: vec3f,
    across: vec3f,
    tilted_across: vec3f,
    tilt_weight: f32,
    terrain_normal: vec3f,
    p3: vec3f,
    half_width: f32,
    t: f32,
    gust_wave: f32,
    taper: f32,
    side: f32,
    distance_to_eye: f32,
    blade_width: f32,
    packed_variation: u32,
    packed_ground_species: u32,
    kind: u32,
    card: bool,
    allow_edge_widening: bool,
}

fn blade_evaluate_spine(
    vertex_index: u32,
    instance: u32,
    globals: GlobalShaderParams,
    motion: vec4f,
    origin_delta: vec3f,
    view_forward: vec3f,
) -> BladeSpine {
    let distant = vertex_index >= FAR_VERTEX_BASE;
    let vertex = select(vertex_index, vertex_index - FAR_VERTEX_BASE, distant);
    let blade = blades[select(instance, u32(grass.blade.w) - 1u - instance, distant)];
    let terrain_normal = unpack_octahedral_normal(blade.packed_normal);
    let variation = unpack4x8unorm(blade.packed_variation);
    let tint = variation.x;
    let clump_phase = variation.z;
    let species_slot = unpack_species_slot(blade.packed_ground_species);
    let kind = species_kind_for_slot(species_slot);
    let card = grass.pixel_card_mode != 0u;
    let is_shadow = (grass.cell_origin.w & 1u) != 0u;
    let distance_to_eye = length(blade.position_from_eye + origin_delta);
    let cutoff = max(grass.edge_camera.z, 0.0001);
    let morph = select(smoothstep(0.8 * cutoff, cutoff, distance_to_eye), 1.0, distant);
    var t = f32(vertex / 2u) / select(3.0, 1.0, distant);
    var side = select(-1.0, 1.0, vertex % 2u == 1u);
    if card {
        // Five adjoining columns in one strip. Duplicate edges make vertical steps
        // in depth and shadow passes too, without a fragment discard or a mask.
        let heights = array(0.75, 0.5, 1.0, 0.5, 0.875);
        let column = vertex / 4u;
        t = select(0.0, heights[column], vertex % 2u == 1u);
        side = f32(column + (vertex / 2u) % 2u) * 0.4 - 1.0;
    }
    let horizontal = vec3f(blade.facing_sin_cos.y, 0.0, blade.facing_sin_cos.x);
    let across = unit(terrain_tangent(horizontal, terrain_normal), horizontal);
    let blade_up = normalize(mix(vec3f(0.0, 1.0, 0.0), terrain_normal, 0.22));
    let lean = vec2f(-horizontal.z, horizontal.x) * blade.lean;
    let clump_bend = unpack2x16snorm(blade.clump_bend_xy) * CLUMP_LEAN_MAX;
    var wind = wind_bend(blade, tint, clump_phase, globals, motion.xy, motion.zw);
    if grass.sway_quantize_steps > 0.0 {
        let steps = clamp(grass.sway_quantize_steps, 1e-6, 1e6);
        wind = floor(wind * steps + 0.5) / steps;
        // Keep rounded offsets inside the existing compute and CPU culling envelope.
        wind *= min(1.0, grass.wind.z / max(length(wind), 1e-6));
    }
    var gust_wave = 0.0;
    if grass.wind.z > 0.0 {
        if globals.wind_tile.z > 0.0 {
            if globals.wind.z > 0.0 {
                let wdir = select(
                    grass.wind.xy,
                    normalize(globals.wind.xy),
                    dot(globals.wind.xy, globals.wind.xy) > 1.0e-6,
                );
                let base_speed = grass.wind.z * globals.wind.z / (2.0 + globals.wind.z);
                let ratio = dot(wind, wdir) / max(base_speed, 1.0e-4);
                gust_wave = smoothstep(0.80, 1.22, ratio) * clamp(grass.wind.z * 2.5, 0.0, 1.0);
            }
        } else {
            let ratio = dot(wind, grass.wind.xy) / max(grass.wind.z, 1.0e-4);
            gust_wave = smoothstep(0.18, 0.85, ratio);
        }
    }
    var bend = wind + lean + clump_bend;
    if !card && kind == 3u {
        // Fern fronds arch more prominently along their lean axis.
        bend *= 1.32;
    } else if !card && kind == 2u {
        // Clover rosettes lean outward gently over the ground.
        bend *= 1.18;
    } else if !card && kind == 4u {
        // Reeds are stiffer near the root.
        bend *= 0.85;
    }
    let live_contact = trample(blade, terrain_normal, blade_up);
    let trail_contact = sample_trail(blade, terrain_normal);
    let contact_w = max(live_contact.w, trail_contact.w);
    var contact_dir = live_contact.xyz;
    if trail_contact.w > 0.0 {
        let blended = live_contact.xyz * (live_contact.w * live_contact.w)
            + trail_contact.xyz * (trail_contact.w * trail_contact.w);
        let fallback = select(trail_contact.xyz, live_contact.xyz, live_contact.w >= trail_contact.w);
        contact_dir = unit(blended, fallback);
    }
    // Orthogonalize bend and trample axes against `blade_up` so sloped terrain preserves
    // exact arc-length and symmetric bidirectional wind response.
    let raw_breeze = terrain_tangent(vec3f(bend.x, 0.0, bend.y), terrain_normal);
    let raw_breeze_len = length(raw_breeze);
    let ortho_breeze = raw_breeze - blade_up * dot(raw_breeze, blade_up);
    let bend_ortho = unit(ortho_breeze, raw_breeze) * raw_breeze_len;
    let inv_norm = inverseSqrt(1.0 + raw_breeze_len * raw_breeze_len);
    let ortho_contact = unit(contact_dir - blade_up * dot(contact_dir, blade_up), contact_dir);
    let upright = mix(inv_norm, 0.09, contact_w);
    let horiz_vec = mix(bend_ortho * inv_norm, ortho_contact * 0.97, contact_w);
    let arch = grass.style_params.x;
    let h = blade.height;
    var p1_up = (0.33 + 0.15 * arch) * (0.35 + 0.65 * upright) * (1.0 - 0.85 * contact_w);
    var p1_h = 0.06 * arch;
    var p2_up = (0.67 + 0.21 * arch) * (0.25 + 0.75 * upright) * (1.0 - 0.85 * contact_w);
    var p2_h = 0.33 + 0.23 * arch;
    if !card && kind == 4u {
        // Reeds stay stiffer near the root and arch gracefully toward the seed-head.
        p1_up = min(p1_up * 1.15, 0.52);
        p1_h *= 0.5;
        p2_h *= 0.82;
    }
    let p0 = vec3f(0.0);
    let p1 = blade_up * (h * p1_up) + horiz_vec * (h * p1_h);
    let p2 = blade_up * (h * p2_up) + horiz_vec * (h * p2_h);
    let p3 = blade_up * (h * upright) + horiz_vec * h;
    let curve_pos = select(bezier_pos(p0, p1, p2, p3, t), p3 * t, card);
    let curve_tan = select(bezier_tan(p0, p1, p2, p3, t), p3, card);
    // Converge the strip and its tangent to the root-to-tip chord before switching.
    let center = blade.position_from_eye + mix(curve_pos, p3 * t, morph);
    let tangent = mix(curve_tan, p3, morph);

    // Edge-on View-Space Tilt: softly face camera-right when viewed edge-on to prevent thin
    // ribbon aliasing; strictly disabled in CSM shadow passes and pixel-card mode.
    let cam_right_raw = cross(view_forward, blade_up);
    let cam_right_len = length(cam_right_raw);
    let cam_right_valid = smoothstep(0.05, 0.25, cam_right_len);
    let cam_right = select(across, cam_right_raw / cam_right_len, cam_right_len > 1.0e-4);
    let across_dot = dot(across, cam_right);
    let screen_sign = select(-1.0, 1.0, across_dot >= 0.0);
    let edge_on = pow(1.0 - min(abs(across_dot), 1.0), 1.75) * cam_right_valid;
    let tilt_weight = select(
        grass.style_params.y * edge_on * (1.0 - 0.35 * morph),
        0.0,
        is_shadow || card,
    );
    let tilted_across = unit(mix(across, cam_right * screen_sign, tilt_weight), across);

    // Carrying width profile per species: Grass preserves its exact default tapered profile,
    // while non-grass species keep continuous wide carrying strips to t = 1.0 so petals,
    // clover leaflets, fern pinnae, and reed heads never collapse at the tip.
    var half_width = 0.0;
    var allow_edge_widening = false;
    let taper = (1.0 - t) * (1.0 + t * 0.62 * (1.0 - morph));
    if card {
        half_width = blade.width * 0.9;
    } else if kind == 0u {
        half_width = 0.5 * blade.width * taper;
        allow_edge_widening = t < 1.0;
    } else if kind == 1u {
        // Wildflower carrying strip: narrow stem expanding into wide blossom crown.
        half_width = blade.width * mix(0.45, 1.15, smoothstep(0.32, 0.62, t));
    } else if kind == 2u {
        // Clover carrying strip: wide trefoil canopy over short stalk.
        half_width = blade.width * mix(0.35, 1.15, smoothstep(0.18, 0.45, t));
    } else if kind == 3u {
        // Fern carrying strip: full lanceolate frond envelope.
        half_width = blade.width * (0.28 + 0.97 * sin(clamp(t, 0.04, 0.98) * PI));
    } else {
        // Reed carrying strip: slender stalk swelling into upper cattail head.
        half_width = blade.width * mix(0.50, 0.85, smoothstep(0.55, 0.78, t));
    }
    if !card && kind != 0u {
        // Constant-width cards keep the fragment silhouette coordinates affine.
        let carrier = array(0.0, 1.15, 1.15, 1.25, 0.85);
        half_width = mix(half_width, blade.width * carrier[kind], morph);
    }

    return BladeSpine(
        center,
        tangent,
        across,
        tilted_across,
        tilt_weight,
        terrain_normal,
        p3,
        half_width,
        t,
        gust_wave,
        taper,
        side,
        distance_to_eye,
        blade.width,
        blade.packed_variation,
        blade.packed_ground_species,
        kind,
        card,
        allow_edge_widening,
    );
}

fn blade_finish_vertex(
    spine: BladeSpine,
    projection: mat4x4f,
    side_flip: f32,
    width_ratio: f32,
) -> BladeVertex {
    if spine.card {
        let point = spine.center + spine.across * (spine.side * spine.half_width);
        let flat_normal = unit(cross(spine.across, spine.p3), spine.terrain_normal);
        return BladeVertex(
            projection * vec4f(point, 1.0),
            point,
            flat_normal,
            spine.terrain_normal,
            vec2f(spine.t, spine.gust_wave),
            spine.packed_variation,
            0.0,
            spine.across,
            spine.packed_ground_species,
        );
    }
    let side = spine.side * side_flip;
    let out_side = select(side, 0.0, spine.kind == 0u && spine.t == 1.0);
    let scaled_half_width = spine.half_width * width_ratio;
    let edge = spine.tilted_across * scaled_half_width;
    let point = spine.center + side * edge;
    let center_clip = projection * vec4f(spine.center, 1.0);
    var clip = projection * vec4f(point, 1.0);
    if spine.allow_edge_widening && center_clip.w > 0.0 {
        let vertical = screen_direction(projection, center_clip, spine.tangent);
        let lateral = unit(vec3f(vertical.y, -vertical.x, 0.0), vec3f(1.0, 0.0, 0.0)).xy;
        let half_px = dot(screen_direction(projection, center_clip, edge), lateral)
            / max(center_clip.w * center_clip.w, 1.0e-8);
        let distance_fade = smoothstep(grass.limits.w, grass.limits.z, spine.distance_to_eye);
        let minimum = mix(0.50, 0.18, distance_fade)
            * spine.taper
            * min(spine.blade_width * width_ratio / grass.blade.x, 1.0);
        let widening = clamp(minimum - abs(half_px), 0.0, mix(0.50, 0.10, distance_fade));
        let delta = lateral
            * grass.phases.zw
            * (select(-side, side, half_px >= 0.0) * widening * clip.w);
        clip = vec4f(clip.xy + delta, clip.zw);
    }
    let normal = unit(cross(spine.tilted_across, spine.tangent), spine.terrain_normal);
    return BladeVertex(
        clip,
        point,
        normal,
        spine.terrain_normal,
        vec2f(spine.t, spine.gust_wave),
        spine.packed_variation,
        out_side,
        spine.tilted_across,
        spine.packed_ground_species,
    );
}

fn blade_light(
    base: vec3f,
    n: vec3f,
    facing: vec3f,
    terrain_normal: vec3f,
    v: vec3f,
    t: f32,
    light: vec3f,
    dist_smooth: f32,
    wave_sheen: f32,
    snow_frost: f32,
) -> vec3f {
    let wrapped_ndotl = clamp((dot(n, light) + 0.22) / 1.22, 0.0, 1.0);
    let terrain_ndotl = max(dot(terrain_normal, light), 0.0);
    let diffuse = wrapped_ndotl * 0.52 + 0.17 * terrain_ndotl;
    let h = unit(light + v, n);
    let spec_pow = mix(30.0, 12.0, dist_smooth);
    let spec_gain = (0.09 + 0.08 * wave_sheen) * (1.0 - 0.55 * snow_frost) * mix(1.0, 0.45, dist_smooth);
    let spec_tint = mix(vec3f(1.0, 0.98, 0.88), base * 1.8, 0.35);
    let specular = spec_tint * (pow(max(dot(n, h), 0.0), spec_pow) * wrapped_ndotl * spec_gain);
    let backlight = max(-dot(facing, light), 0.0) * 0.65 + 0.35 * terrain_ndotl;
    let scattering = henyey_greenstein(dot(-light, v), 0.52) * backlight * (0.15 + 0.85 * t);
    let fresnel = pow(1.0 - clamp(dot(n, v), 0.0, 1.0), 3.4);
    let grazing_rim = fresnel * smoothstep(0.40, 0.98, t) * terrain_ndotl * (0.11 + 0.14 * wave_sheen);
    let sss_tint = mix(grass.colors[3].rgb, base * 0.45, snow_frost * 0.75);
    return base * diffuse + specular + sss_tint * scattering + (base * 0.55 + sss_tint * 0.50) * grazing_rim;
}

fn directional_light(
    base: vec3f,
    n: vec3f,
    facing: vec3f,
    terrain_normal: vec3f,
    v: vec3f,
    t: f32,
    light: vec3f,
    dist_smooth: f32,
    wave_sheen: f32,
    snow_frost: f32,
) -> vec3f {
    if grass.lighting_bands >= 2u {
        let intervals = f32(grass.lighting_bands - 1u);
        let wrapped = clamp((dot(n, light) + 0.35) / 1.35, 0.0, 1.0);
        return base * (0.59 * floor(wrapped * intervals + 0.5) / intervals);
    }
    return blade_light(base, n, facing, terrain_normal, v, t, light, dist_smooth, wave_sheen, snow_frost);
}

@vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> BladeVertex {
    let spine = blade_evaluate_spine(
        vertex,
        instance,
        grass.globals,
        vec4f(grass.phases.xy, 0.0, 0.0),
        vec3f(0.0),
        grass.view.forward.xyz,
    );
    return blade_finish_vertex(spine, grass.view.view_proj, 1.0, 1.0);
}

struct VelocityVertex {
    @invariant @builtin(position) position: vec4f,
    @if(PER_SAMPLE) @location(0) @interpolate(perspective, sample) current: vec4f,
    @else @location(0) current: vec4f,
    @if(PER_SAMPLE) @location(1) @interpolate(perspective, sample) previous: vec4f,
    @else @location(1) previous: vec4f,
    @if(PER_SAMPLE) @location(2) @interpolate(perspective, sample) shape: vec2f,
    @else @location(2) shape: vec2f,
    @location(3) @interpolate(flat) species_variation: vec2u,
}

@vertex fn vs_velocity(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> VelocityVertex {
    let now_spine = blade_evaluate_spine(
        vertex,
        instance,
        grass.globals,
        vec4f(grass.phases.xy, 0.0, 0.0),
        vec3f(0.0),
        grass.view.forward.xyz,
    );
    let prev_spine = blade_evaluate_spine(
        vertex,
        instance,
        grass.previous_globals,
        grass.previous_wind,
        grass.camera_spacing.xyz,
        grass.previous_forward.xyz,
    );
    // Only swap lateral edges when post-tilt view-space tilt is actually active and the
    // projected screen-space edge direction inverted between the previous and current views.
    var side_flip = 1.0;
    if !now_spine.card && (now_spine.tilt_weight > 1.0e-4 || prev_spine.tilt_weight > 1.0e-4) {
        let now_center_clip = grass.view.view_proj * vec4f(now_spine.center, 1.0);
        let prev_center_clip = grass.previous_clip * vec4f(prev_spine.center, 1.0);
        if now_center_clip.w > 0.0 && prev_center_clip.w > 0.0 {
            let edge_now = screen_direction(
                grass.view.view_proj,
                now_center_clip,
                now_spine.tilted_across,
            );
            let edge_prev = screen_direction(
                grass.previous_clip,
                prev_center_clip,
                prev_spine.tilted_across,
            );
            if dot(edge_now, edge_now) > 1.0e-12
                && dot(edge_prev, edge_prev) > 1.0e-12
                && dot(edge_now, edge_prev) < 0.0
            {
                side_flip = -1.0;
            }
        }
    }
    let curr_width_scale = blade_dist_width_scale(
        now_spine.distance_to_eye,
        grass.limits.w,
        grass.limits.z,
        grass.style_params.z,
        grass.pixel_card_mode,
    );
    let prev_width_scale = blade_dist_width_scale(
        prev_spine.distance_to_eye,
        grass.limits.w,
        grass.limits.z,
        grass.style_params.z,
        grass.pixel_card_mode,
    );
    let prior_width_ratio = prev_width_scale / max(curr_width_scale, 1.0e-4);

    let now = blade_finish_vertex(now_spine, grass.view.view_proj, 1.0, 1.0);
    let prior = blade_finish_vertex(prev_spine, grass.previous_clip, side_flip, prior_width_ratio);
    return VelocityVertex(
        now.position,
        vec4f(now.position.xy - grass.jitter.xy * now.position.w, now.position.zw),
        vec4f(prior.position.xy - grass.jitter.zw * prior.position.w, prior.position.zw),
        vec2f(now.blade_side, now.height_wave.x),
        vec2u(now.packed_ground_species, now.packed_variation),
    );
}

@fragment fn fs_depth_coverage(input: BladeVertex) {
    clip_species(input.blade_side, input.height_wave.x, input.packed_ground_species, input.packed_variation);
}

@fragment fn fs_velocity(input: VelocityVertex) -> @location(0) vec4f {
    clip_species(input.shape.x, input.shape.y, input.species_variation.x, input.species_variation.y);
    // Match `pbr/motion_view.wesl`: orthographic clip W stays positive behind the camera,
    // so test signed previous view depth when `cell_origin.z != 0u`, and `w <= 0` otherwise.
    if (grass.cell_origin.z != 0u && dot(input.previous, grass.previous_clip_to_view_depth) <= 0.0)
        || input.previous.w <= 0.0
    {
        return vec4f(0.0);
    }
    let delta = (input.current.xy / input.current.w - input.previous.xy / input.previous.w) * vec2f(0.5, -0.5);
    let depth = select(input.previous.w, dot(input.previous, grass.previous_clip_to_view_depth), grass.cell_origin.z != 0u);
    return vec4f(clamp(delta, vec2f(-65504.0), vec2f(65504.0)), log2(depth), 1.0);
}

fn clip_species(side: f32, height: f32, species: u32, variation: u32) {
    if grass.pixel_card_mode != 0u {
        return;
    }
    let species_slot = unpack_species_slot(species);
    let kind = species_kind_for_slot(species_slot);
    if kind == 0u {
        return;
    }
    let variant = unpack4x8unorm(variation).w;
    if species_coverage(kind, side, height, variant) < 0.5 {
        discard;
    }
}

@fragment fn fs_main(input: BladeVertex) -> @location(0) vec4f {
    var t = input.height_wave.x;
    let gust_wave = input.height_wave.y;
    if grass.pixel_card_mode != 0u {
        t = min(floor(t * 4.0), 3.0) / 3.0;
    }
    let variation = unpack4x8unorm(input.packed_variation);
    let tint = variation.x;
    let clump_factor = variation.y;
    let variant = variation.w;
    let species_slot = unpack_species_slot(input.packed_ground_species);
    let kind = species_kind_for_slot(species_slot);
    let ground_albedo = unpack_ground_albedo(input.packed_ground_species);
    let snow_frost = unpack_snow_frost(input.packed_ground_species);

    // Evaluate all implicit screen-space derivatives in uniform control flow BEFORE any divergent discard.
    let relative = input.point_from_eye;
    let dpdx_eye = dpdx(input.point_from_eye);
    let dpdy_eye = dpdy(input.point_from_eye);
    let radiance = world_directional_radiance(grass.view, relative, dpdx_eye, dpdy_eye);
    let v = to_eye(grass.view, relative);
    let dist = length(relative);
    let dist_smooth = smoothstep(grass.limits.w * 0.45, grass.limits.z * 0.85, dist);
    let plane_normal = unit(input.normal, input.terrain_normal);
    let facing = select(-plane_normal, plane_normal, dot(plane_normal, v) >= 0.0);
    var side_tilt = input.blade_side * 0.38;
    if grass.pixel_card_mode == 0u && kind == 3u {
        side_tilt = sign(input.blade_side) * 0.28;
    } else if grass.pixel_card_mode == 0u && kind == 4u {
        side_tilt = input.blade_side * 0.52;
    }
    side_tilt *= 1.0 - 0.72 * dist_smooth;
    let rounded = normalize(facing + input.across * side_tilt);
    let base_normal_blend = mix(grass.clump_origin.w, 0.88, dist_smooth);
    let root_normal_weight = grass.clump_origin.z * (1.0 - smoothstep(0.0, 0.55, t));
    let normal_blend = clamp(mix(base_normal_blend, 1.0, root_normal_weight), 0.0, 1.0);
    var n = normalize(mix(rounded, input.terrain_normal, normal_blend));
    if grass.pixel_card_mode != 0u {
        n = unit(facing + input.terrain_normal * 0.65 + vec3f(0.0, 1.1, 0.0), input.terrain_normal);
    }
    let visibility = world_visibility(grass.view, relative, n, input.position.xy);
    let receiver = scene_lighting_surface(input.position.xy, relative, input.terrain_normal);

    let shape = eval_species_shape(kind, input.blade_side, t, variant);
    if grass.pixel_card_mode == 0u && kind != 0u && shape.coverage < 0.5 {
        discard;
    }

    let dry = smoothstep(0.43, 0.88, tint) * 0.75;
    let tip = mix(grass.colors[1].rgb, grass.colors[2].rgb, dry);
    let root_blend = grass.clump_origin.z * (1.0 - smoothstep(0.0, 0.45, t));
    let root_color = mix(grass.colors[0].rgb, ground_albedo, root_blend);
    var base = mix(root_color, tip, smoothstep(0.0, 0.92, t));
    let clump_ao = mix(1.0, mix(0.84, 1.08, clump_factor), grass.clump_params.y * 0.5);
    base *= clump_ao;

    let wave_sheen = grass.style_params.w * gust_wave * smoothstep(0.28, 0.95, t);
    if grass.pixel_card_mode == 0u && wave_sheen > 0.0 {
        let wave_lift = mix(tip * vec3f(1.26, 1.24, 0.86), vec3f(0.92, 0.94, 0.97), snow_frost * 0.75);
        base = mix(base, wave_lift, clamp(wave_sheen * 0.38, 0.0, 0.50));
    }

    if grass.pixel_card_mode == 0u && kind != 0u {
        let accent = grass.species_colors[species_slot].rgb;
        if kind == 1u {
            // Wildflower blossom petals with subtle warm center gradient + golden stamen.
            let p_blossom = vec2f(input.blade_side / 0.92, (t - 0.78) / 0.21);
            let radial = clamp(length(p_blossom), 0.0, 1.0);
            let petal_inner = accent * vec3f(1.05, 0.90, 0.62);
            let petal = mix(petal_inner, accent * mix(0.88, 1.12, variant), smoothstep(0.22, 0.85, radial));
            let stamen = mix(vec3f(0.95, 0.52, 0.04), accent * 0.45, 0.18);
            base = mix(base, petal, shape.accent);
            base = mix(base, stamen, shape.center);
        } else if kind == 2u {
            // Clover trefoil leaflet + pale chevron vein mark.
            base = mix(base, mix(base, accent, 0.68), shape.accent);
            base = mix(base, vec3f(0.55, 0.72, 0.42), shape.center * 0.35);
        } else if kind == 3u {
            // Fern pinnae + darker central rachis.
            base = mix(base, mix(base, accent, 0.65), shape.accent);
            base = mix(base, base * 0.65, shape.center * 0.75);
        } else {
            // Reed olive stalk + velvety cattail seed-head.
            base = mix(base, grass.colors[2].rgb, 0.22 * t);
            let head_shade = mix(0.82, 1.08, shape.center);
            base = mix(base, accent * head_shade, shape.accent);
        }
    }

    if snow_frost > 0.0 {
        let rime_color = mix(
            grass.accumulation.frost.rgb,
            grass.accumulation.snow.rgb,
            smoothstep(0.25, 0.75, snow_frost),
        );
        let snow_mask = clamp(snow_frost * mix(0.45, 1.0, smoothstep(0.15, 0.85, t)), 0.0, 0.95);
        base = mix(base, rime_color, snow_mask);
    }

    let clump_root_ao = mix(
        1.0,
        mix(0.76, 1.04, 1.0 - clump_factor * (1.0 - smoothstep(0.0, 0.58, t))),
        grass.clump_params.y * 0.75,
    );
    let ambient_occlusion = mix(0.38, 1.0, smoothstep(0.0, 0.72, t)) * clump_root_ao;
    var direct = directional_light(
            base,
            n,
            facing,
            input.terrain_normal,
            v,
            t,
            grass.view.sun_direction.xyz,
            dist_smooth,
            wave_sheen,
            snow_frost,
        ) * (radiance.sun * world_cloud_visibility(grass.view, relative, grass.view.sun_direction.xyz))
        + directional_light(
            base,
            n,
            facing,
            input.terrain_normal,
            v,
            t,
            grass.view.caster_direction.xyz,
            dist_smooth,
            wave_sheen,
            snow_frost,
        ) * radiance.caster * visibility;
    let local_range = scene_local_range(input.position.xy, relative);
    for (var word = local_range.x; word < local_range.y; word += 1u) {
        let incident = scene_local_light(word, receiver);
        direct += blade_light(
            base,
            n,
            facing,
            input.terrain_normal,
            v,
            t,
            incident.direction,
            dist_smooth,
            wave_sheen,
            snow_frost,
        ) * incident.radiance;
    }
    let hemisphere = sky_radiance(grass.view, n) * (0.22 + 0.23 * max(n.y, 0.0));
    let screen = world_screen_indirect(input.position.xy);
    let indirect = base * (grass.view.ambient.rgb + hemisphere + screen.rgb) * ambient_occlusion;
    return vec4f(world_fog(grass.view, direct + indirect * screen.a, relative), 1.0);
}
