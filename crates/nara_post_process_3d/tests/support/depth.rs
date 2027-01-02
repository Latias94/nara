use nara_render_core::{ViewportRect, gpu::*};

/// Two adjacent surfaces in an offset active rectangle. Leave the padding at the sentinel depth.
pub fn step(
    device: &wgpu::Device,
    encoder: &mut wgpu::CommandEncoder,
    view: &wgpu::TextureView,
    rect: ViewportRect,
    sentinel: f32,
) {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("depth step"),
        source: wgpu::ShaderSource::Wgsl(r#"
            @vertex fn vs_fullscreen(@builtin(vertex_index) i: u32, @builtin(instance_index) surface: u32)
                -> @builtin(position) vec4f {
                let p = array(vec2f(-1,-1), vec2f(-1,3), vec2f(3,-1));
                return vec4f(p[i], select(0.75, 0.25, surface == 1u), 1.0);
            }"#.into()),
    });
    let pipeline = RasterPipeline {
        fragment: None,
        depth: Some(depth_state(
            wgpu::TextureFormat::Depth32Float,
            true,
            wgpu::CompareFunction::Always,
        )),
        ..RasterPipeline::fullscreen("depth step", &shader, "", &[])
    }
    .create(device);
    let mut pass =
        begin_depth_pass_with_load(encoder, "depth step", view, wgpu::LoadOp::Clear(sentinel));
    pass.set_pipeline(&pipeline);
    let half = rect.physical_width / 2;
    for side in 0..2 {
        pass.set_scissor_rect(
            rect.physical_x + side * half,
            rect.physical_y,
            half,
            rect.physical_height,
        );
        pass.draw(0..3, side..side + 1);
    }
}
