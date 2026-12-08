import package::core::math::{PI, unit};
import package::world3d::lighting::{
    WorldView, sky_radiance, to_eye, unshadowed_sun, world_ao, world_cloud_visibility, world_fog,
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
    wind: vec4f, // XZ direction, strength relative to blade height, and spatial frequency.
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

struct BladeVertex {
    @invariant @builtin(position) position: vec4f,
    @location(0) world: vec3f,
    @location(1) normal: vec3f,
    @location(2) @interpolate(flat) terrain_normal: vec3f,
    @location(3) height_fraction: f32,
    @location(4) @interpolate(flat) tint: f32,
}

// Project a world direction into the screen plane at the current point. The common
// denominator can be omitted when only the projected direction is needed.
fn screen_direction(point_clip: vec4f, direction: vec3f) -> vec2f {
    let clip_delta = grass.view.view_proj * vec4f(direction, 0.0);
    return (clip_delta.xy * point_clip.w - point_clip.xy * clip_delta.w) / grass.phases.zw;
}

@vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> BladeVertex {
    let blade = blades[instance];
    let t = f32(vertex / 2u) / 3.0;
    let across = vec3f(blade.facing_sin_cos.y, 0.0, blade.facing_sin_cos.x);
    let blade_up = normalize(mix(vec3f(0.0, 1.0, 0.0), blade.terrain_normal, 0.22));
    let breeze = grass.wind.xy;
    let wind_side = vec2f(-breeze.y, breeze.x);
    let uv = blade.position_from_eye.xz * grass.wind.w;
    let wave = sin(dot(uv, breeze) - grass.phases.x);
    let gust = sin(dot(uv, breeze * 0.63 + wind_side * 0.84) - grass.phases.y + blade.tint);
    let displacement = grass.wind.z * (breeze * (0.42 + 0.48 * wave) + wind_side * (0.24 * gust));
    let lean = vec2f(-across.z, across.x) * blade.lean;
    let bend = displacement + lean;
    let span = blade_up * (blade.height / sqrt(1.0 + dot(bend, bend)));
    let curve = vec3f(bend.x, 0.0, bend.y) * blade.height;
    let center = blade.position_from_eye + span * t + curve * (t * t);
    let tangent = span + curve * (2.0 * t);
    let normal = unit(cross(across, tangent), blade.terrain_normal);
    let side = select(-1.0, 1.0, vertex % 2u == 1u);
    let taper = (1.0 - t) * (1.0 + t * 0.62);
    let edge = across * (0.5 * blade.width * taper);
    let point = center + side * edge;
    let center_clip = grass.view.view_proj * vec4f(center, 1.0);
    var clip = grass.view.view_proj * vec4f(point, 1.0);
    if center_clip.w > 0.0 && t < 1.0 {
        let vertical = screen_direction(center_clip, tangent);
        let lateral = unit(vec3f(vertical.y, -vertical.x, 0.0), vec3f(1.0, 0.0, 0.0)).xy;
        let half_width = dot(screen_direction(center_clip, edge), lateral) / max(center_clip.w * center_clip.w, 1.0e-8);
        let minimum = 0.50 * taper * min(blade.width / grass.blade.x, 1.0);
        let widening = max(0.0, minimum - abs(half_width));
        let delta = lateral * grass.phases.zw * (select(-side, side, half_width >= 0.0) * widening * clip.w);
        clip = vec4f(clip.xy + delta, clip.zw);
    }
    return BladeVertex(clip, point + grass.camera_spacing.xyz, normal, blade.terrain_normal, t, blade.tint);
}

fn henyey_greenstein(cos_theta: f32) -> f32 {
    let g = 0.45;
    let k = 1.0 + g * g - 2.0 * g * clamp(cos_theta, -1.0, 1.0);
    return (1.0 - g * g) / (4.0 * PI * k * sqrt(k));
}

fn blade_light(base: vec3f, n: vec3f, facing: vec3f, terrain_normal: vec3f, v: vec3f, t: f32, light: vec3f) -> vec3f {
    let diffuse = max(dot(n, light), 0.0) * 0.46 + 0.13 * max(dot(terrain_normal, light), 0.0);
    let h = unit(light + v, n);
    let specular = pow(max(dot(n, h), 0.0), 24.0) * diffuse * 0.15;
    let backlight = max(-dot(facing, light), 0.0);
    let scattering = henyey_greenstein(dot(-light, v)) * backlight * (0.17 + 0.83 * t);
    return base * diffuse + specular + grass.colors[3].rgb * scattering;
}

@fragment fn fs_main(input: BladeVertex) -> @location(0) vec4f {
    let t = input.height_fraction;
    let v = to_eye(grass.view, input.world);
    let plane_normal = unit(input.normal, input.terrain_normal);
    let facing = select(-plane_normal, plane_normal, dot(plane_normal, v) >= 0.0);
    let n = normalize(mix(facing, input.terrain_normal, 0.36));
    let visibility = world_visibility(grass.view, input.world, n, input.position.xy);
    let dry = smoothstep(0.43, 0.88, input.tint) * 0.75;
    let tip = mix(grass.colors[1].rgb, grass.colors[2].rgb, dry);
    let base = mix(grass.colors[0].rgb, tip, smoothstep(0.0, 0.92, t));
    let ambient_occlusion = mix(0.43, 1.0, smoothstep(0.0, 0.72, t));
    let direct = blade_light(base, n, facing, input.terrain_normal, v, t, grass.view.sun_direction.xyz)
        * (unshadowed_sun(grass.view) * world_cloud_visibility(grass.view, input.world))
        + blade_light(base, n, facing, input.terrain_normal, v, t, grass.view.caster_direction.xyz) * grass.view.caster_radiance.rgb * visibility;
    let hemisphere = sky_radiance(grass.view, n) * (0.22 + 0.23 * max(n.y, 0.0));
    let indirect = base * (grass.view.ambient.rgb + hemisphere) * ambient_occlusion;
    return vec4f(world_fog(grass.view, direct + indirect * world_ao(input.position.xy), input.world), 1.0);
}
