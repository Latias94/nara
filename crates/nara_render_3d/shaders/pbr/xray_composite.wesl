import package::post::fullscreen::fullscreen_position;

@group(0) @binding(0) var xray_color: texture_2d<f32>;
@group(0) @binding(1) var xray_depth: texture_depth_2d;
@group(0) @binding(2) var scene_depth: texture_depth_2d;

@group(0) @binding(3) var xray_color_msaa: texture_multisampled_2d<f32>;
@group(0) @binding(4) var xray_depth_msaa: texture_depth_multisampled_2d;
@group(0) @binding(5) var scene_depth_msaa: texture_depth_multisampled_2d;

@vertex
fn vs_fullscreen(@builtin(vertex_index) vertex: u32) -> @builtin(position) vec4f {
    return vec4f(fullscreen_position(vertex), 0.0, 1.0);
}

fn occluded_xray(color: vec4f, z_unit: f32, z_scene: f32) -> vec4f {
    // Reverse-Z: nearer = larger depth; 0.0 is the cleared far plane.
    // Composite only where the unit's nearest surface is strictly behind the scene depth.
    let eps = max(z_scene * 1e-4, 1e-6);
    if z_unit <= 0.0 || z_unit >= z_scene - eps || color.a <= 0.0 {
        discard;
    }
    return color;
}

@fragment
fn fs_composite(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let color = textureLoad(xray_color, pixel, 0);
    let z_unit = textureLoad(xray_depth, pixel, 0);
    let z_scene = textureLoad(scene_depth, pixel, 0);
    return occluded_xray(color, z_unit, z_scene);
}

@fragment
fn fs_composite_msaa(
    @builtin(position) position: vec4f,
    @builtin(sample_index) sample: u32,
) -> @location(0) vec4f {
    let pixel = vec2i(position.xy);
    let s = i32(sample);
    let color = textureLoad(xray_color_msaa, pixel, s);
    let z_unit = textureLoad(xray_depth_msaa, pixel, s);
    let z_scene = textureLoad(scene_depth_msaa, pixel, s);
    return occluded_xray(color, z_unit, z_scene);
}
