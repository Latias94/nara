import package::render2d::vertex_output::VertexOutput;

@group(0) @binding(0) var sprite_texture: texture_2d<f32>;
@group(0) @binding(1) var sprite_sampler: sampler;
@group(1) @binding(0) var<uniform> threshold: f32;

// Covered fragments replace a single stencil bit. Replaying one channel at a
// time allows independent overlapping silhouettes without encoding channel IDs.
@fragment
fn fs_main(input: VertexOutput) {
    if textureSample(sprite_texture, sprite_sampler, input.uv).a < threshold {
        discard;
    }
}
