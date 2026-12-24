import package::pbr::scene_lighting::{scene_lighting_surface, scene_local_light, scene_local_range};
import package::core::scattering::henyey_greenstein;
import package::core::global_shader_params::GlobalShaderParams;
import package::core::math::unit;
import package::world3d::light_cookies::{world_cookie_view, world_directional_radiance};
import package::world3d::lighting::{
    WorldView, sky_radiance, to_eye, world_screen_indirect, world_cloud_visibility, world_fog,
    world_visibility,
};

struct Foliage {
    view: WorldView,
    grid_axes: mat3x3f, // X, up, and Z axes of the world sampling grid.
    height_from_eye: vec4f, // Projects local terrain coordinates onto the grid's up axis.
    normal_from_local: mat3x3f,
    frustum: array<vec4f, 6>,
    local_from_grid: array<vec4f, 2>,
    camera_spacing: vec4f, // World-space eye and grid cell size.
    grid_offsets: vec4f, // First grid cell relative to the eye and to the field origin.
    cell_origin: vec4u, // Low integer bits of the first absolute world cell.
    cells: vec4u, // Cell counts and ceil(log2(count)) on X and Z.
    field: vec4u, // Source columns, rows, seed, and splat channel (4+ disables filtering).
    terrain: vec4f, // Source XZ extent, height scale, and minimum world elevation.
    splat_grid: vec4f, // Splat columns, rows, and XZ extent.
    clipmap: vec4u, // Ring resolution and effective count. Zero count uses source triangles.
    morph_bands: vec4f, // Anchor blend start/end, height blend start/end.
    rings: array<vec4f, 11>, // Snapped source-grid center and XZ step per ring.
    limits: vec4f, // Minimum up cosine, minimum splat weight, view and LOD distances.
    blade: vec4f, // Width, minimum and maximum height, capacity.
    wind: vec4f,
    globals: GlobalShaderParams,
    interactor_count: u32,
    pixel_card_mode: u32,
    lighting_bands: u32,
    sway_quantize_steps: f32,
    phases: vec4f, // Rolling wind and gust phases, then NDC units per viewport pixel.
    colors: array<vec4f, 4>, // Root, tip, dry tip, and subsurface colors in linear RGB.
}

struct Blade {
    position_from_eye: vec3f,
    height: f32,
    facing_sin_cos: vec2f,
    width: f32,
    lean: f32,
    terrain_normal: vec3f,
    tint: f32,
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

struct BladeVertex {
    @invariant @builtin(position) position: vec4f,
    @location(0) point_from_eye: vec3f,
    @location(1) normal: vec3f,
    @location(2) @interpolate(flat) terrain_normal: vec3f,
    @location(3) height_fraction: f32,
    @location(4) @interpolate(flat) tint: f32,
    @location(5) blade_side: f32,
    @location(6) @interpolate(flat) across: vec3f,
}

// Project a world direction into the screen plane at the current point. The common
// denominator can be omitted when only the projected direction is needed.
fn screen_direction(point_clip: vec4f, direction: vec3f) -> vec2f {
    let clip_delta = grass.view.view_proj * vec4f(direction, 0.0);
    return (clip_delta.xy * point_clip.w - point_clip.xy * clip_delta.w) / grass.phases.zw;
}

fn wind_bend(blade: Blade) -> vec2f {
    if grass.wind.z == 0.0 {
        return vec2f(0.0);
    }
    if grass.globals.wind_tile.z > 0.0 {
        if grass.globals.wind.z == 0.0 {
            return vec2f(0.0);
        }
        let uv = grass.globals.wind_tile.xy + blade.position_from_eye.xz * grass.globals.wind_tile.z;
        let noise = textureSampleLevel(wind_noise, wind_repeat, uv, 0.0) * 2.0 - 1.0;
        let gust = (0.75 * noise.x + 0.25 * noise.y) * grass.globals.wind_tile.w;
        let velocity = (grass.globals.wind.xy * (1.0 + gust) + noise.zw * grass.globals.wind_motion.w)
            * grass.globals.wind.z;
        return grass.wind.z * velocity / (2.0 + length(velocity));
    }
    let breeze = grass.wind.xy;
    let wind_side = vec2f(-breeze.y, breeze.x);
    let uv = blade.position_from_eye.xz * grass.wind.w;
    let wave = sin(dot(uv, breeze) - grass.phases.x);
    let gust = sin(dot(uv, breeze * 0.63 + wind_side * 0.84) - grass.phases.y + blade.tint);
    return grass.wind.z * (breeze * (0.42 + 0.48 * wave) + wind_side * (0.24 * gust));
}

fn terrain_tangent(v: vec3f, normal: vec3f) -> vec3f {
    return v - normal * dot(v, normal);
}

fn trample(blade: Blade, up: vec3f) -> vec4f {
    var strongest = 0.0;
    var push = vec3f(0.0);
    var total_weight = 0.0;
    for (var i = 0u; i < grass.interactor_count; i += 1u) {
        let row = interactors[i];
        let delta = blade.position_from_eye - (row.position_radius.xyz - grass.camera_spacing.xyz);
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
        let outward = terrain_tangent(separation, blade.terrain_normal);
        push += (outward / max(0.05, length(outward))) * weight * weight;
        total_weight += weight * weight;
        strongest = max(strongest, weight);
    }
    return vec4f(push / max(total_weight, 1.0e-6), strongest);
}

@vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> BladeVertex {
    let blade = blades[instance];
    let card = grass.pixel_card_mode != 0u;
    var t = f32(vertex / 2u) / 3.0;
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
    let across = unit(terrain_tangent(horizontal, blade.terrain_normal), horizontal);
    let blade_up = normalize(mix(vec3f(0.0, 1.0, 0.0), blade.terrain_normal, 0.22));
    let lean = vec2f(-horizontal.z, horizontal.x) * blade.lean;
    var wind = wind_bend(blade);
    if grass.sway_quantize_steps > 0.0 {
        let steps = clamp(grass.sway_quantize_steps, 1e-6, 1e6);
        wind = floor(wind * steps + 0.5) / steps;
        // Keep rounded offsets inside the existing compute and CPU culling envelope.
        wind *= min(1.0, grass.wind.z / max(length(wind), 1e-6));
    }
    let bend = wind + lean;
    let contact = trample(blade, blade_up);
    let upright = (1.0 - 0.91 * contact.w) / sqrt(1.0 + dot(bend, bend));
    let span = blade_up * (blade.height * upright);
    let breeze = terrain_tangent(vec3f(bend.x, 0.0, bend.y), blade.terrain_normal);
    let curve = mix(breeze, contact.xyz * 0.97, contact.w) * blade.height;
    let center = blade.position_from_eye + span * t + curve * select(t * t, t, card);
    let tangent = span + curve * (2.0 * t);
    let normal = unit(cross(across, tangent), blade.terrain_normal);
    if card {
        let point = center + across * (side * blade.width * 0.9);
        let flat_normal = unit(cross(across, span + curve), blade.terrain_normal);
        return BladeVertex(grass.view.view_proj * vec4f(point, 1.0), point, flat_normal,
            blade.terrain_normal, t, blade.tint, 0.0, across);
    }
    let taper = (1.0 - t) * (1.0 + t * 0.62);
    let edge = across * (0.5 * blade.width * taper);
    let point = center + side * edge;
    let center_clip = grass.view.view_proj * vec4f(center, 1.0);
    var clip = grass.view.view_proj * vec4f(point, 1.0);
    if center_clip.w > 0.0 && t < 1.0 {
        let vertical = screen_direction(center_clip, tangent);
        let lateral = unit(vec3f(vertical.y, -vertical.x, 0.0), vec3f(1.0, 0.0, 0.0)).xy;
        let half_width = dot(screen_direction(center_clip, edge), lateral) / max(center_clip.w * center_clip.w, 1.0e-8);
        let distance_fade = smoothstep(grass.limits.w, grass.limits.z, length(blade.position_from_eye));
        let minimum = mix(0.50, 0.18, distance_fade) * taper * min(blade.width / grass.blade.x, 1.0);
        let widening = clamp(minimum - abs(half_width), 0.0, mix(0.50, 0.10, distance_fade));
        let delta = lateral * grass.phases.zw * (select(-side, side, half_width >= 0.0) * widening * clip.w);
        clip = vec4f(clip.xy + delta, clip.zw);
    }
    return BladeVertex(clip, point, normal, blade.terrain_normal,
        t, blade.tint, select(side, 0.0, t == 1.0), across);
}

fn blade_light(base: vec3f, n: vec3f, facing: vec3f, terrain_normal: vec3f, v: vec3f, t: f32, light: vec3f) -> vec3f {
    let diffuse = max(dot(n, light), 0.0) * 0.46 + 0.13 * max(dot(terrain_normal, light), 0.0);
    let h = unit(light + v, n);
    let specular = pow(max(dot(n, h), 0.0), 24.0) * diffuse * 0.15;
    let backlight = max(-dot(facing, light), 0.0);
    let scattering = henyey_greenstein(dot(-light, v), 0.45) * backlight * (0.17 + 0.83 * t);
    return base * diffuse + specular + grass.colors[3].rgb * scattering;
}

fn directional_light(base: vec3f, n: vec3f, facing: vec3f, terrain_normal: vec3f, v: vec3f, t: f32, light: vec3f) -> vec3f {
    if grass.lighting_bands >= 2u {
        let intervals = f32(grass.lighting_bands - 1u);
        let wrapped = clamp((dot(n, light) + 0.35) / 1.35, 0.0, 1.0);
        return base * (0.59 * floor(wrapped * intervals + 0.5) / intervals);
    }
    return blade_light(base, n, facing, terrain_normal, v, t, light);
}

@fragment fn fs_main(input: BladeVertex) -> @location(0) vec4f {
    var t = input.height_fraction;
    if grass.pixel_card_mode != 0u {
        t = min(floor(t * 4.0), 3.0) / 3.0;
    }
    let world = input.point_from_eye + grass.camera_spacing.xyz;
    let relative = input.point_from_eye + (grass.camera_spacing.xyz - world_cookie_view.camera_world_origin.xyz);
    let radiance = world_directional_radiance(grass.view, relative, dpdx(input.point_from_eye), dpdy(input.point_from_eye));
    let v = to_eye(grass.view, world);
    let plane_normal = unit(input.normal, input.terrain_normal);
    let facing = select(-plane_normal, plane_normal, dot(plane_normal, v) >= 0.0);
    let rounded = normalize(facing + input.across * (input.blade_side * 0.38));
    var n = normalize(mix(rounded, input.terrain_normal, 0.36));
    if grass.pixel_card_mode != 0u {
        n = unit(facing + input.terrain_normal * 0.65 + vec3f(0.0, 1.1, 0.0), input.terrain_normal);
    }
    let visibility = world_visibility(grass.view, world, n, input.position.xy);
    let dry = smoothstep(0.43, 0.88, input.tint) * 0.75;
    let tip = mix(grass.colors[1].rgb, grass.colors[2].rgb, dry);
    let base = mix(grass.colors[0].rgb, tip, smoothstep(0.0, 0.92, t));
    let ambient_occlusion = mix(0.43, 1.0, smoothstep(0.0, 0.72, t));
    var direct = directional_light(base, n, facing, input.terrain_normal, v, t, grass.view.sun_direction.xyz)
        * (radiance.sun * world_cloud_visibility(grass.view, world, grass.view.sun_direction.xyz))
        + directional_light(base, n, facing, input.terrain_normal, v, t, grass.view.caster_direction.xyz) * radiance.caster * visibility;
    let receiver = scene_lighting_surface(input.position.xy, relative, input.terrain_normal);
    let local_range = scene_local_range(input.position.xy, relative);
    for (var word = local_range.x; word < local_range.y; word += 1u) {
        let incident = scene_local_light(word, receiver);
        direct += blade_light(base, n, facing, input.terrain_normal, v, t, incident.direction) * incident.radiance;
    }
    let hemisphere = sky_radiance(grass.view, n) * (0.22 + 0.23 * max(n.y, 0.0));
    let screen = world_screen_indirect(input.position.xy);
    let indirect = base * (grass.view.ambient.rgb + hemisphere + screen.rgb) * ambient_occlusion;
    return vec4f(world_fog(grass.view, direct + indirect * screen.a, world), 1.0);
}
