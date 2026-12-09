import package::render2d::illumination::nara_2d_illumination;

const MAX_HDR_CHANNEL = 65504.0;

@group(0) @binding(0) var source: texture_2d<f32>;
@group(0) @binding(2) var unlit_source: texture_2d<f32>;
@group(0) @binding(6) var alpha_source: texture_2d<f32>;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let positions = array<vec2<f32>, 3>(vec2(-1.0, -1.0), vec2(3.0, -1.0), vec2(-1.0, 3.0));
    return vec4(positions[index], 0.0, 1.0);
}

fn light_layer(rgb: vec3<f32>, position: vec2<f32>) -> vec3<f32> {
    if all(rgb == vec3(0.0)) {
        return rgb;
    }
    return rgb * nara_2d_illumination(position);
}

fn output_layer(rgb: vec3<f32>, coverage: f32) -> vec4<f32> {
    return vec4(clamp(rgb, vec3(-MAX_HDR_CHANNEL), vec3(MAX_HDR_CHANNEL)), coverage);
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let layer = textureLoad(source, vec2<i32>(position.xy), 0);
    return output_layer(light_layer(layer.rgb, position.xy), layer.a);
}

@fragment
fn fs_mixed(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let coord = vec2<i32>(position.xy);
    let layer = textureLoad(source, coord, 0);
    let unlit = textureLoad(unlit_source, coord, 0);
    return output_layer(light_layer(layer.rgb, position.xy) + unlit.rgb, layer.a);
}

@fragment
fn fs_alpha(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    return vec4(vec3(0.0), textureLoad(alpha_source, vec2<i32>(position.xy), 0).a);
}
