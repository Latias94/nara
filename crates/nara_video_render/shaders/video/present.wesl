@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var<uniform> rect: vec4f;
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let p = array<vec2f,3>(vec2f(-1,-1),vec2f(3,-1),vec2f(-1,3));
    return vec4f(p[i],0,1);
}
@fragment fn fs_main(@builtin(position) pos:vec4f) -> @location(0) vec4f {
    if any(rect.zw <= vec2f(0)) { discard; }
    let uv=(pos.xy-rect.xy)/rect.zw;
    if any(uv<vec2f(0)) || any(uv>=vec2f(1)) { discard; }
    let size = textureDimensions(frame);
    return textureLoad(frame, min(vec2u(uv * vec2f(size)), size - vec2u(1u)), 0);
}
