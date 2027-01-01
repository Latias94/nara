// xyzw = grid size, cell size including gutter, gutter in texels, full sphere flag.
struct ImpostorParameters {
    impostor_layout: vec4f,
    leaf_spring: vec4f,
    leaf_summer: vec4f,
    leaf_autumn: vec4f,
    leaf_winter: vec4f,
    blossom_spring: vec4f,
    blossom_summer: vec4f,
    blossom_autumn: vec4f,
    blossom_winter: vec4f,
    snow: vec4f,
}
@group(3) @binding(0) var<uniform> material_parameters: ImpostorParameters;
@group(3) @binding(4) var impostor_albedo: texture_2d<f32>;
@group(3) @binding(5) var impostor_normal_depth: texture_2d<f32>;
@group(3) @binding(6) var impostor_sampler: sampler;

fn impostor_unit(v: vec3f, fallback: vec3f) -> vec3f {
    if dot(v, v) == 0.0 { return fallback; }
    return normalize(v);
}

fn impostor_basis(v: vec3f) -> mat3x3f {
    let right = impostor_unit(cross(vec3f(0.0, 1.0, 0.0), v), vec3f(1.0, 0.0, 0.0));
    return mat3x3f(right, cross(v, right), v);
}

// Cofactors divided by the determinant's sign are proportional to inverse transpose.
fn impostor_normals(x: vec3f, y: vec3f, z: vec3f) -> mat3x3f {
    let c = cross(y, z);
    return mat3x3f(c, cross(z, x), cross(x, y)) * select(1.0, -1.0, dot(x, c) < 0.0);
}

// Sample the same advected field at the instance origin in every projection.
// The height shear leaves the root fixed even when the padded quad extends below it.
fn impostor_wind(input: VertexDisplaceInput, y: f32, top: f32) -> vec3f {
    let wind = input.wind_direction_speed;
    let custom = input.instance_custom;
    // Reject NaNs and infinities before any phase, height or amplitude arithmetic.
    let valid_custom = all((bitcast<vec4u>(custom) & vec4u(0x7f800000u)) != vec4u(0x7f800000u));
    if wind.z <= 1e-5 || !valid_custom || custom.y <= 0.0 { return vec3f(0.0); }
    let amplitude = min(custom.y, 1.5);
    let uv = input.wind_uv - (input.camera_relative - input.instance_center_camera_relative).xz / max(input.wind_motion.y, 0.001);
    let field = textureSampleLevel(world_wind_noise, world_wind_sampler, uv, 0.0) * 2.0 - 1.0;
    let gust = 0.75 * field.x + 0.25 * field.y;
    let base_phase = fract(clamp(custom.x, -1e6, 1e6) * 0.15915494) * 6.283185307;
    let phase = input.wind_motion.x * 6.283185307 + base_phase + 0.35 * gust * wind.w;
    let sway = amplitude * min(wind.z * 0.25, 1.0) * (0.25 + (0.5 + 0.25 * wind.w) * sin(phase));
    let d = wind.xy + field.zw * (0.35 * input.wind_motion.w);
    let along = impostor_unit(vec3f(d.x, 0.0, d.y), vec3f(1.0, 0.0, 0.0));
    return along * (sway * y / max(max(custom.w, top), 0.5));
}

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let model = mat3x3f(input.world_from_local_x, input.world_from_local_y, input.world_from_local_z);
    let normals = impostor_normals(model[0], model[1], model[2]);
    let corner = vec3f(input.uv0.x * 2.0 - 1.0, 1.0 - input.uv0.y * 2.0, 0.0) * input.uv1.x;
    let center = input.local_position - corner;
    let ray = input.projection_eye.xyz - model * center * input.projection_eye.w;
    let local = impostor_unit(transpose(normals) * ray, vec3f(0.0, 0.0, 1.0));
    let frame = impostor_basis(local);
    let rotated = frame * corner;
    // Undo projection of trunk height onto the quad. Limit gain near the pole.
    let up_y = frame[1].y;
    let y = center.y + corner.y * up_y / max(up_y * up_y, 0.25);
    let offset = model * (rotated - corner) + impostor_wind(input, y, center.y + input.uv1.x);
    return VertexDisplacement(offset, normalize(normals * local), vec4f(normalize(model * frame[0]), input.world_tangent.w));
}

fn impostor_fold(p: vec2f) -> vec2f {
    return (1.0 - abs(p.yx)) * select(vec2f(1.0), vec2f(-1.0), p < vec2f(0.0));
}
fn impostor_decode(p: vec2f) -> vec3f {
    let y = 1.0 - abs(p.x) - abs(p.y);
    let q = select(p, impostor_fold(p), y < 0.0);
    return normalize(vec3f(q.x, y, q.y));
}
fn impostor_knot(cell: vec2f) -> vec3f {
    let config = material_parameters.impostor_layout;
    let p = cell * 2.0 / (config.x - 1.0) - 1.0;
    if config.w > 0.5 { return impostor_decode(p); }
    return normalize(vec3f((p.x + p.y)*0.5, 1.0 - max(abs(p.x), abs(p.y)), (p.y - p.x)*0.5));
}
fn impostor_grid(v: vec3f) -> vec2f {
    let config = material_parameters.impostor_layout;
    let hemi = config.w < 0.5;
    let y = select(abs(v.y), max(v.y, 0.0), hemi);
    let p = v.xz / max(abs(v.x) + y + abs(v.z), 1e-8);
    let full = select(p, impostor_fold(p), v.y < 0.0);
    let knot = select(full, vec2f(p.x-p.y, p.x+p.y), hemi);
    return clamp(knot * 0.5 + 0.5, vec2f(0.0), vec2f(1.0)) * (config.x - 1.0);
}
struct ImpostorFootprint {
    dx: vec2f,
    dy: vec2f,
    inset: f32,
    layers: f32,
}
fn impostor_tex_inset(tex: texture_2d<f32>, grid: f32, grad: f32) -> f32 {
    let size = max(f32(textureDimensions(tex).x) / grid, 1.0);
    let lod = min(ceil(log2(max(1.0, grad * size))), f32(textureNumLevels(tex) - 1u));
    return exp2(lod) * 0.5 / size;
}
fn impostor_footprint(dx: vec2f, dy: vec2f) -> ImpostorFootprint {
    let grid = material_parameters.impostor_layout.x;
    // A second grid alongside the first stores independent blossom depth and coverage.
    let size = textureDimensions(impostor_albedo);
    let layers = select(1.0, 2.0, size.x > size.y);
    // Use each map's physical mip-zero size and mip count independently so mismatched
    // streaming levels between albedo and normal_depth never bleed across cell borders.
    let grad = max(length(dx), length(dy));
    let inset = max(
        impostor_tex_inset(impostor_albedo, grid * layers, grad),
        impostor_tex_inset(impostor_normal_depth, grid * layers, grad),
    );
    let cells = vec2f(grid * layers, grid);
    return ImpostorFootprint(dx / cells, dy / cells, min(0.5, inset), layers);
}
fn impostor_uv(cell: vec2f, uv: vec2f, g: ImpostorFootprint, layer: f32) -> vec2f {
    let coord = (cell + clamp(uv, vec2f(g.inset), vec2f(1.0-g.inset))) / material_parameters.impostor_layout.x;
    return vec2f((coord.x + layer) / g.layers, coord.y);
}
// Data planes are stacked vertically so both have identical residency and LOD.
fn impostor_data(uv: vec2f, plane: f32, g: ImpostorFootprint) -> vec4f {
    let scale = vec2f(1.0, 0.5);
    return textureSampleGrad(impostor_normal_depth, impostor_sampler,
        (uv + vec2f(0.0, plane)) * scale, g.dx * scale, g.dy * scale);
}
struct ImpostorSample {
    color: vec4f,
    normal_roughness: vec4f,
    lighting: vec4f,
    ray_depth: f32,
}
// Per-invocation data shared from surface evaluation into the clustered light loop.
// No resampling or derivatives are needed under divergent light control flow.
var<private> impostor_ray_depth: f32;
var<private> impostor_transmission: f32;
fn impostor_frame(cell: vec2f, uv: vec2f, ray: vec3f, g: ImpostorFootprint, layer: f32) -> ImpostorSample {
    let config = material_parameters.impostor_layout;
    let span = 0.5 - config.z / config.y;
    let point = impostor_basis(ray) * vec3f((uv-0.5) * vec2f(1.0,-1.0) / span, 0.0);
    let to_frame = transpose(impostor_basis(impostor_knot(cell)));
    let projected = to_frame * point;
    let direction = to_frame * ray;
    let scale = vec2f(span,-span);
    let initial = impostor_uv(cell, 0.5 + projected.xy*scale, g, layer);
    let depth = impostor_data(initial, 0.0, g).b;
    // The baker projects depth = (1-z)/2 in units of the bounding sphere radius.
    let t = (1.0 - 2.0*depth - projected.z) / max(direction.z, 1e-4);
    let corrected = projected.xy + direction.xy * clamp(t,-1.0,1.0);
    let coord = impostor_uv(cell, 0.5 + corrected*scale, g, layer);
    let color = textureSampleGrad(impostor_albedo, impostor_sampler, coord, g.dx, g.dy);
    let data = impostor_data(coord, 0.0, g);
    let lighting = impostor_data(coord, 1.0, g);
    let refined = (1.0 - 2.0 * data.b - projected.z) / max(direction.z, 1e-4);
    let limit = sqrt(max(0.0, 1.0 - dot(point, point)));
    return ImpostorSample(color, vec4f(impostor_decode(data.rg*2.0-1.0), data.a),
        lighting, clamp(refined, -limit, limit));
}
fn impostor_layer(uv: vec2f, ray: vec3f, g: ImpostorFootprint, layer: f32) -> ImpostorSample {
    let grid = impostor_grid(ray);
    let cell = min(floor(grid), vec2f(material_parameters.impostor_layout.x-2.0));
    let f = grid - cell;
    let middle = select(vec2f(0.0,1.0), vec2f(1.0,0.0), f.x >= f.y);
    let a = impostor_frame(cell, uv, ray, g, layer);
    let b = impostor_frame(cell+middle, uv, ray, g, layer);
    let c = impostor_frame(cell+1.0, uv, ray, g, layer);
    let w = vec3f(1.0-max(f.x,f.y), abs(f.x-f.y), min(f.x,f.y)) * vec3f(a.color.a,b.color.a,c.color.a);
    let alpha = w.x+w.y+w.z;
    let blend = w / max(alpha, 1e-6);
    let rgb = mat3x3f(a.color.rgb,b.color.rgb,c.color.rgb)*blend;
    let nr = mat3x4f(a.normal_roughness,b.normal_roughness,c.normal_roughness)*blend;
    let lighting = mat3x4f(a.lighting,b.lighting,c.lighting)*blend;
    let depth = dot(vec3f(a.ray_depth,b.ray_depth,c.ray_depth), blend);
    return ImpostorSample(vec4f(rgb,alpha),nr,lighting,depth);
}
fn impostor_season() -> vec4f {
    let p = material_parameters;
    let w = view.globals.climate_weights;
    return w.x*p.leaf_spring + w.y*p.leaf_summer + w.z*p.leaf_autumn + w.w*p.leaf_winter;
}
fn impostor_noise(uv: vec2f) -> f32 {
    return fract(52.9829189 * fract(dot(floor(uv), vec2f(0.06711056, 0.00583715))));
}
fn impostor_blossoms() -> vec4f {
    let p = material_parameters;
    let w = view.globals.climate_weights;
    return w.x*p.blossom_spring + w.y*p.blossom_summer + w.z*p.blossom_autumn + w.w*p.blossom_winter;
}
fn impostor_alpha(uv: vec2f, alpha: f32, mask: f32, density: f32) -> f32 {
    let noise = impostor_noise(uv * material_parameters.impostor_layout.y);
    let fade = smoothstep(0.86*noise, 0.86*noise + 0.14, density);
    return alpha * mix(1.0, fade, mask);
}
fn impostor_coverage(uv: vec2f, ray: vec3f, g: ImpostorFootprint) -> ImpostorSample {
    var base = impostor_layer(uv, ray, g, 0.0);
    let leaves = impostor_season();
    let tint = mix(vec3f(1.0), leaves.rgb, base.lighting.g);
    base.color = vec4f(base.color.rgb * tint, impostor_alpha(uv, base.color.a, base.lighting.g, leaves.w));
    let flowers = impostor_blossoms();
    if g.layers > 1.0 && flowers.w > 0.0 {
        var petals = impostor_layer(uv, ray, g, 1.0);
        let alpha = impostor_alpha(uv, petals.color.a, 1.0, flowers.w);
        // Resolve depth after erosion so a shed card cannot hide a surviving layer.
        if alpha >= 0.5 && (base.color.a < 0.5 || petals.ray_depth >= base.ray_depth) {
            petals.color = vec4f(petals.color.rgb * flowers.rgb, alpha);
            return petals;
        }
    }
    return base;
}
fn impostor_shadow_layer(input: ShadowCoverageInput, g: ImpostorFootprint, layer: f32, density: f32) -> f32 {
    let cell = round(impostor_grid(input.local_view_direction));
    let uv = impostor_uv(cell, input.uv0, g, layer);
    let alpha = textureSampleGrad(impostor_albedo, impostor_sampler, uv, g.dx, g.dy).a;
    return impostor_alpha(input.uv0, alpha, impostor_data(uv, 1.0, g).g, density);
}
fn shadow_coverage(input: ShadowCoverageInput) -> f32 {
    let g = impostor_footprint(dpdx(input.uv0), dpdy(input.uv0));
    if input.is_shadow_pass {
        var alpha = impostor_shadow_layer(input, g, 0.0, impostor_season().w);
        let density = impostor_blossoms().w;
        if g.layers > 1.0 && density > 0.0 {
            alpha = max(alpha, impostor_shadow_layer(input, g, 1.0, density));
        }
        return alpha * input.base_color_alpha;
    }
    return impostor_coverage(input.uv0, input.local_view_direction, g).color.a * input.base_color_alpha;
}
fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {
    let sample_data = impostor_coverage(input.uv0, input.local_view_direction, impostor_footprint(dpdx(input.uv0), dpdy(input.uv0)));
    let normals = impostor_normals(input.world_from_local_x, input.world_from_local_y, input.world_from_local_z);
    let n = impostor_unit(normals * sample_data.normal_roughness.xyz, input.world_normal);
    let lighting = sample_data.lighting;
    impostor_ray_depth = sample_data.ray_depth;
    impostor_transmission = lighting.b;
    let color = input.base_color * sample_data.color;
    let snow = max(dot(material_parameters.snow, view.globals.climate_weights), view.globals.surface_targets.x);
    let cap = select(0.0, smoothstep(0.13, 0.63,
        (lighting.a + 0.14 * impostor_noise(input.uv0*61.0)) * snow), lighting.a > 0.0);
    let base = vec4f(mix(color.rgb, vec3f(0.78,0.88,0.98), cap), color.a);
    return SurfaceOverrideOutput(base, n, 0.0, sample_data.normal_roughness.w, input.ao * lighting.r, input.emissive, input.alpha_cutoff);
}

fn shadow_receiver_offset(input: ShadowReceiverInput) -> vec3f {
    let ray = input.local_view_direction;
    let model = input.world_from_local;
    let radius = input.uv1.y;
    let plane = impostor_basis(ray) * vec3f((input.uv0 - 0.5) * vec2f(2.0, -2.0) * input.uv1.x, 0.0);
    let relief = ray * (impostor_ray_depth * radius);
    let normals = impostor_normals(model[0], model[1], model[2]);
    let light = impostor_unit(transpose(normals) * input.light_direction, ray);
    // The light proxy is a zero-thickness plane through the centre. Receivers behind
    // that plane would sample their own proxy even with exact depth (e.g. backlit leaves).
    // Move only along the shadow ray, retaining the reconstructed light-space XY.
    let behind = max(0.0, -dot(plane + relief, light));
    let bias = radius * 0.005;
    return model * (relief + light * (behind + bias));
}

fn direct_light_custom(input: DirectLightingInput) -> DirectLightingOutput {
    let back = max(-dot(input.world_normal, input.light_direction), 0.0);
    let forward = pow(max(dot(-input.light_direction, input.view_direction), 0.0), 3.0);
    let glow = input.base_color * input.light_radiance * (back * 0.38 + forward * 0.31)
        * impostor_transmission * input.shadow_visibility;
    return DirectLightingOutput(input.stock_diffuse + glow, input.stock_specular);
}
