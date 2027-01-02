use std::{sync::mpsc, time::Duration};

use nara_app::{App, RuntimeInstance};
use nara_core::{Color, Mat3};
use nara_ecs::{Entity, World};
use nara_post_process::register_stock_post_process;
#[cfg(feature = "shader-wesl")]
use nara_render_core::RenderFrameTarget;
#[cfg(feature = "shader-reflect")]
use nara_render_core::gpu::RenderPassRegistry;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderImage2d, RenderImagePacket,
    RenderTarget, RenderViewId, ViewDimension, ViewLoadOp, ViewMapping2d, ViewportRect,
    WorldCanvas, build_render_frame_packet_with_world_canvas,
    gpu::{
        GpuContext, GraphPass, PooledTextureDescriptor, RenderInput, RenderPass, RenderPassContext,
        RenderReport, RenderTargetView, Renderer, TextureCacheStats, ViewGraph, WgpuImageOutput,
        WgpuNativeWorkStats, WgpuRenderError,
        post_process::{BloomMode, HdrSettings, ToneMapping},
    },
    graph::PassId,
};
use nara_window::{Window, WindowResolution};

const EDITOR_PASS: PassId = PassId("test.editor");

mod post_process;

struct EditorOverlay(wgpu::RenderPipeline);

impl RenderPass for EditorOverlay {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let mut pass = context.begin_color_pass("test editor overlay", wgpu::LoadOp::Load);
        pass.set_pipeline(&self.0);
        pass.set_scissor_rect(4, 4, 1, 1);
        pass.draw(0..3, 0..1);
        Ok(())
    }
}

fn editor_overlay(device: &wgpu::Device, format: wgpu::TextureFormat) -> EditorOverlay {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(
            r"
            @vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                let vertices = array(vec2f(-1., -1.), vec2f(3., -1.), vec2f(-1., 3.));
                return vec4f(vertices[i], 0., 1.);
            }
            @fragment fn fragment() -> @location(0) vec4f { return vec4f(0., 1., 0., 1.); }
        "
            .into(),
        ),
    });
    EditorOverlay(
        device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: None,
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        }),
    )
}

fn gpu() -> Renderer {
    let mut renderer = Renderer::new(crate::gpu::shared_gpu(None));
    register_stock_post_process(renderer.passes_mut());
    renderer
}

fn frame(canvas: bool) -> (RenderInput, RenderInput, Extent2d) {
    frame_for_camera(canvas, Entity::PLACEHOLDER)
}

fn frame_for_camera(canvas: bool, camera: Entity) -> (RenderInput, RenderInput, Extent2d) {
    let extent = Extent2d::new(8, 8).unwrap();
    let canvas = canvas.then(|| {
        WorldCanvas::new(4, 2)
            .unwrap()
            .with_bar_color(Color::rgb(0.0, 0.0, 1.0))
            .unwrap()
    });
    let window_frame =
        window_camera_packet(extent, canvas, Color::rgba(1.0, 0.0, 0.0, 0.25), camera);
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let image_frame = window_frame.with_image_target(image).unwrap();
    let world = World::new();
    (
        RenderInput::capture(&world, window_frame),
        RenderInput::capture(&world, image_frame),
        extent,
    )
}

fn window_packet(extent: Extent2d, canvas: Option<WorldCanvas>, clear: Color) -> RenderFramePacket {
    window_camera_packet(extent, canvas, clear, Entity::PLACEHOLDER)
}

fn window_camera_packet(
    extent: Extent2d,
    canvas: Option<WorldCanvas>,
    clear: Color,
    camera_entity: Entity,
) -> RenderFramePacket {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let window = Window::new(
        "test target",
        WindowResolution::new(extent.width, extent.height),
    );
    let scene_extent = canvas.map_or(extent, WorldCanvas::extent);
    let viewport = ViewportRect::from_extent(scene_extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Window(window.id),
        order: 0,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(clear),
    });
    let window_frame = build_render_frame_packet_with_world_canvas(
        runtime.generation(),
        1,
        Some(window.id),
        [&window],
        &views,
        canvas,
    )
    .unwrap()
    .unwrap();
    runtime.finish().unwrap();
    window_frame
}

fn size(extent: Extent2d) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: extent.width,
        height: extent.height,
        depth_or_array_layers: 1,
    }
}

fn wait(device: &wgpu::Device, submission: Option<wgpu::SubmissionIndex>) {
    device
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(Duration::from_secs(5)),
        })
        .unwrap();
}

fn read(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    extent: Extent2d,
) -> Vec<[u8; 4]> {
    let (buffer, submission) = copy_to_readback(device, queue, texture, extent);
    read_pixels(device, buffer, submission, extent)
}

fn copy_to_readback(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    extent: Extent2d,
) -> (wgpu::Buffer, Option<wgpu::SubmissionIndex>) {
    let row_stride = (extent.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(row_stride) * u64::from(extent.height),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(row_stride),
                rows_per_image: None,
            },
        },
        size(extent),
    );
    let submission = queue.submit([encoder.finish()]);
    (buffer, submission)
}

fn read_pixels(
    device: &wgpu::Device,
    buffer: wgpu::Buffer,
    submission: Option<wgpu::SubmissionIndex>,
    extent: Extent2d,
) -> Vec<[u8; 4]> {
    let row_stride = (buffer.size() / u64::from(extent.height)) as usize;
    let (mapped, received) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap()
        });
    wait(device, submission);
    received
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    buffer
        .slice(..)
        .get_mapped_range()
        .unwrap()
        .chunks_exact(row_stride)
        .flat_map(|row| row[..extent.width as usize * 4].as_chunks::<4>().0.iter())
        .copied()
        .collect()
}
