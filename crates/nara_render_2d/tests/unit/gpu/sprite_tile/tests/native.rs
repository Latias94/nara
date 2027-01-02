use std::time::Duration;

#[cfg(feature = "shader-reflect")]
use nara_asset::AssetPath;
use nara_asset::{AssetEvents, AssetStates, Assets, Handle};

#[cfg(feature = "shader-reflect")]
use crate::material::{Material2dLibrary, MaterialTextureDeclaration};
use crate::sprite_render::batching::SpriteBatches;
use nara_ecs::World;
use nara_render_core::gpu::{
    GpuContext, RenderInput, RenderTargetView, Renderer, WgpuNativeWorkStats,
};
use nara_render_core::image::{
    ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, PreparedImageSnapshot,
};
use nara_render_core::{
    ClearColor, Extent2d, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderWindowPacket, build_image_render_frame_packet,
    runtime_integration::build_window_overlay_frame_packet,
};

use super::*;

mod cutoff;
mod meshes;
mod parallax;
mod promotion;
mod visual;

const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [0, 0, 255, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_alpha_mask_discards_fragments_and_writes_opaque_coverage() {
    let mut harness = NativeSceneTest::new();
    let view = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::BLUE),
    );
    let mut sprite = batch(&view, 0, Color::WHITE, None);
    sprite.material.alpha_mode = AlphaMode::Mask { cutoff: 0.5 };
    sprite.instances = vec![
        SpriteInstance::axis_aligned(
            Vec2::new(-0.5, 0.0),
            Vec2::new(0.5, 1.0),
            Color::rgba(1.0, 0.0, 0.0, 0.25),
        ),
        SpriteInstance::axis_aligned(
            Vec2::new(0.5, 0.0),
            Vec2::new(0.5, 1.0),
            Color::rgba(0.0, 1.0, 0.0, 0.75),
        ),
    ]
    .into();
    let frame = harness.input(&[view], vec![sprite]);
    let (pixels, _) = harness.draw(&frame);
    assert_eq!(pixels[0], [BLUE, BLUE, GREEN, GREEN]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_immediate_tile_can_be_followed_by_an_ordinary_sprite() {
    let mut harness = NativeSceneTest::with_optional_immediates(TILE_VIEW_BYTES);
    let first = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::BLACK),
    );
    let tile = SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::ONE, Color::rgb(1.0, 0.0, 0.0));
    let tile_draw = batch(
        &first,
        0,
        tile.color,
        Some(tile_chunk(&first, 0, 1, [tile])),
    );
    let mut sprite = batch(&first, 0, Color::rgb(0.0, 1.0, 0.0), None);
    sprite.instances[0] = SpriteInstance::axis_aligned(
        Vec2::new(0.5, 0.0),
        Vec2::new(0.5, 1.0),
        Color::rgb(0.0, 1.0, 0.0),
    );
    let frame = harness.input(&[first], vec![tile_draw, sprite]);
    let (pixels, _) = harness.draw(&frame);
    assert_eq!(pixels[0], [RED, RED, GREEN, GREEN]);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_sprite_tile_bindings_expire_on_empty_frames() {
    let mut harness = NativeSceneTest::new();
    let first = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::BLACK),
    );
    let tile = SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::ONE, Color::WHITE);
    let mut tile_draw = batch(
        &first,
        0,
        tile.color,
        Some(tile_chunk(&first, 0, 1, [tile])),
    );
    tile_draw.image = Some(publish_pixel(
        &mut Assets::default(),
        &mut AssetStates::default(),
        nara_asset::allocate_anonymous_handle().unwrap(),
        ImageColorSpace::Linear,
        GREEN,
    ));
    let frame = harness.input(&[first], vec![tile_draw]);
    harness.draw(&frame);

    let binding_counts = |harness: &mut NativeSceneTest| {
        let native = harness
            .renderer
            .passes_mut()
            .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
            .unwrap()
            .native
            .as_ref()
            .unwrap();
        (native.textures.len(), native.uniforms.len())
    };
    assert_eq!(binding_counts(&mut harness), (1, 1));
    for expected in [(1, 1), (1, 1), (1, 0), (0, 0)] {
        let empty = harness.input(&[first], vec![]);
        harness.draw(&empty);
        assert_eq!(binding_counts(&mut harness), expected);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_sprite_tile_pass_draws_ordered_views_and_reuses_static_gpu_resources() {
    let mut harness = NativeSceneTest::new();
    let first = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::TRANSPARENT),
    );
    let mut second = view(harness.logical_target(), 1, 4, ViewLoadOp::Load);
    let half_red = Color::rgba(1.0, 0.0, 0.0, 0.5);
    let mut first_draw = batch(&first, 0, half_red, None);
    let mut texture_draw = batch(&second, 1, Color::WHITE, None);
    let mut images = Assets::default();
    let mut states = AssetStates::default();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    texture_draw.image = Some(publish_pixel(
        &mut images,
        &mut states,
        handle,
        ImageColorSpace::Srgb,
        [0, 0, 128, 0],
    ));
    texture_draw.material.alpha_mode = AlphaMode::Opaque;

    let start = harness.input(
        &[first, second],
        vec![first_draw.clone(), texture_draw.clone()],
    );
    let (pixels, cold) = harness.draw(&start);
    assert_pixel(pixels[0][1], [128, 0, 0, 128]);
    assert_pixel(pixels[1][1], [0, 0, 55, 255]);
    assert_eq!(cold.created_buffer_calls, 2);
    assert_eq!(cold.created_texture_calls, 2);

    first_draw.instances[0].color = Color::rgba(0.0, 1.0, 0.0, 0.5);
    let animated = harness.input(
        &[first, second],
        vec![first_draw.clone(), texture_draw.clone()],
    );
    let (pixels, warm) = harness.draw(&animated);
    assert_pixel(pixels[0][1], [0, 128, 0, 128]);
    assert_pixel(pixels[1][1], [0, 0, 55, 255]);
    assert_no_native_creates(warm);
    assert_eq!(warm.issued_buffer_write_calls, 1);
    assert_eq!(warm.issued_texture_write_calls, 0);

    second.load = ViewLoadOp::Clear(Color::rgba(0.0, 0.0, 1.0, 0.5));
    let clear_second = harness.input(&[first, second], vec![first_draw]);
    let (pixels, _) = harness.draw(&clear_second);
    for pixel in pixels.into_iter().flatten() {
        assert_pixel(pixel, [0, 0, 128, 128]);
    }

    let runtime = nara_app::RuntimeInstance::start(nara_app::App::new()).unwrap();
    let overlay = build_window_overlay_frame_packet(
        runtime.generation(),
        1,
        RenderWindowPacket {
            id: nara_window::WindowId::PRIMARY,
            resolution: nara_window::WindowResolution::new(8, 4),
            present_mode: nara_window::PresentMode::default(),
        },
        None,
    )
    .unwrap();
    let mut world = nara_ecs::World::new();
    world.insert_resource(ClearColor(Color::rgba(0.0, 1.0, 0.0, 0.5)));
    let overlay_frame = TestFrame::capture(&world, overlay);
    let (pixels, _) = harness.draw(&overlay_frame);
    // Window UNORM surfaces go through the sRGB presentation transfer pass (linear 0.5 -> sRGB 188).
    for pixel in pixels.into_iter().flatten() {
        assert_pixel(pixel, [0, 188, 0, 128]);
    }
    let (_, warm_clear_only) = harness.draw(&overlay_frame);
    assert_eq!(warm_clear_only, WgpuNativeWorkStats::default());
    runtime.finish().unwrap();
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_dirty_tiles_and_custom_materials_follow_frozen_geometry_and_resource_generations() {
    let mut harness = NativeSceneTest::new();
    let first = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::BLACK),
    );
    let left_quad =
        SpriteInstance::axis_aligned(Vec2::new(-0.5, 0.0), Vec2::new(0.5, 1.0), Color::WHITE);
    let right_quad =
        SpriteInstance::axis_aligned(Vec2::new(0.5, 0.0), Vec2::new(0.5, 1.0), Color::WHITE);
    let mut left = batch(
        &first,
        0,
        Color::WHITE,
        Some(tile_chunk(&first, 0, 1, [left_quad])),
    );
    let mut right = batch(
        &first,
        0,
        Color::WHITE,
        Some(tile_chunk(&first, 32, 1, [right_quad])),
    );
    left.instances[0] = left_quad;
    right.instances[0] = right_quad;

    let mut images = Assets::default();
    let mut states = AssetStates::default();
    let image = nara_asset::allocate_anonymous_handle().unwrap();
    let red = publish_pixel(
        &mut images,
        &mut states,
        image,
        ImageColorSpace::Linear,
        RED,
    );
    let mut library = Material2dLibrary::default();
    let id = "test.tile-material";
    library
        .declare(
            Material2dDeclaration::from_parameters::<Tint>(
                id,
                1,
                AlphaMode::Blend(nara_asset::BlendMode::Straight),
                vec![MaterialTextureDeclaration::new("palette", "palette_image", 1).unwrap()],
            )
            .unwrap(),
        )
        .unwrap();
    let rgba = Tint { rgba: Vec4::ONE };
    let older = publish_material(
        &mut library,
        id,
        "select(vec4<f32>(0.0), textureLoad(palette_image, vec2<i32>(0, 0), 0) * material_parameters.rgba * tint, nara_view.viewport.z == 4.0)",
    );
    let prepared = |generation: &Material2dGeneration, snapshot| {
        Arc::new(PreparedMaterial2d {
            binding: generation
                .bind(
                    &rgba,
                    BTreeMap::from([("palette".into(), nara_asset::TextureRef::handle(image))]),
                )
                .unwrap(),
            textures: vec![(1, snapshot)],
        })
    };
    let old_material = prepared(&older, red);
    left.material_extension = Some(Arc::clone(&old_material));
    right.material_extension = Some(old_material);
    let old_frame = harness.input(&[first], vec![left.clone(), right.clone()]);
    let (pixels, cold) = harness.draw(&old_frame);
    assert_eq!(pixels[0], [RED; 4]);
    assert_eq!(pixels[1], [BLACK; 4]);
    assert_eq!(cold.created_buffer_calls, 4);
    let (_, warm) = harness.draw(&old_frame);
    assert_no_native_creates(warm);
    assert_eq!(warm.issued_buffer_write_calls, 1);

    left.instances[0].color = Color::BLACK;
    left.tile_chunk = Some(tile_chunk(&first, 0, 2, [left.instances[0]]));
    let green = publish_pixel(
        &mut images,
        &mut states,
        image,
        ImageColorSpace::Linear,
        GREEN,
    );
    let newer = publish_material(
        &mut library,
        id,
        "vec4<f32>(textureLoad(palette_image, vec2<i32>(0, 0), 0).rbg * material_parameters.rgba.rgb * tint.rgb, 1.0)",
    );
    assert_ne!(older.sequence(), newer.sequence());
    assert_ne!(older.shader().digest(), newer.shader().digest());
    let new_material = prepared(&newer, green);
    left.material_extension = Some(Arc::clone(&new_material));
    right.material_extension = Some(new_material);
    let new_frame = harness.input(&[first], vec![left, right]);
    let (pixels, changed) = harness.draw(&new_frame);
    assert_eq!(pixels[0], [BLACK, BLACK, BLUE, BLUE]);
    assert_eq!(changed.created_buffer_calls, 0);
    assert_eq!(changed.created_texture_calls, 1);
    assert_eq!(changed.issued_buffer_write_calls, 2);
    assert_eq!(changed.issued_texture_write_calls, 1);

    let (pixels, loaded_old) = harness.draw(&old_frame);
    assert_eq!(pixels[0], [RED; 4]);
    assert_no_native_creates(loaded_old);
    assert_eq!(loaded_old.issued_buffer_write_calls, 2);
    assert_eq!(loaded_old.issued_texture_write_calls, 0);
}

fn assert_no_native_creates(work: WgpuNativeWorkStats) {
    assert_eq!(work.created_buffer_calls, 0);
    assert_eq!(work.created_texture_calls, 0);
}

fn assert_pixel(actual: [u8; 4], expected: [u8; 4]) {
    assert!(
        actual
            .into_iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 1),
        "expected {expected:?}, got {actual:?}"
    );
}

#[cfg(feature = "shader-reflect")]
fn publish_material(
    library: &mut Material2dLibrary,
    id: &str,
    result: &str,
) -> Material2dGeneration {
    let body: Arc<str> = tint_shader(result).into();
    let path = AssetPath::new("test.wgsl").unwrap();
    let prepared = library
        .prepare_update(id, &[path], |_| Ok(Arc::clone(&body)))
        .unwrap();
    library
        .publish(&prepared, |_| Ok(Arc::clone(&body)))
        .unwrap()
}

fn publish_pixel(
    images: &mut Assets<ImageAsset>,
    states: &mut AssetStates,
    handle: Handle<ImageAsset>,
    color_space: ImageColorSpace,
    color: [u8; 4],
) -> crate::sprite_render::PreparedTexture2d {
    let image = ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        color_space,
        color.to_vec(),
    )
    .unwrap();
    images
        .commit_loaded(handle, image, states, &mut AssetEvents::default())
        .unwrap();
    crate::sprite_render::PreparedTexture2d::Image(
        PreparedImageSnapshot::capture(handle, images, states).unwrap(),
    )
}

struct NativeSceneTest {
    renderer: Renderer,
    target: wgpu::Texture,
    view: wgpu::TextureView,
    source: RenderFrameSourceGeneration,
    packet_target: RenderImagePacket,
    frame: u64,
}

struct TestFrame {
    input: RenderInput,
    world: World,
}

impl TestFrame {
    fn capture(world: &World, packet: RenderFramePacket) -> Self {
        let input = RenderInput::capture(world, packet);
        let mut snapshot = World::new();
        if let Some(batches) = world.get_resource::<SpriteBatches>() {
            snapshot.insert_resource(batches.clone());
        }
        if let Some(meshes) = world.get_resource::<crate::mesh2d::extract::ExtractedMeshes2d>() {
            snapshot.insert_resource(meshes.clone());
            if let Some(queue) = world.get_resource::<crate::sprite_render::QueuedSpriteItems>() {
                snapshot.insert_resource(queue.clone());
            }
        }
        Self {
            input,
            world: snapshot,
        }
    }

    fn sprite_batches(&self) -> impl Iterator<Item = &SpriteBatch> {
        self.world
            .get_resource::<SpriteBatches>()
            .into_iter()
            .flat_map(|batches| {
                batches.as_slice().iter().filter(|batch| {
                    self.input
                        .packet()
                        .local_view_index(batch.view_index)
                        .is_some()
                })
            })
    }
}

impl NativeSceneTest {
    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;

    fn new() -> Self {
        Self::with_optional_immediates(0)
    }

    fn with_optional_immediates(immediate_size: u32) -> Self {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let context =
            GpuContext::request_with_optional_immediates(instance, None, immediate_size).unwrap();
        Self::with_context(context)
    }

    fn with_context(context: GpuContext) -> Self {
        Self::with_width(context, 8)
    }

    fn with_width(context: GpuContext, width: u32) -> Self {
        let target = context.device().create_texture(&wgpu::TextureDescriptor {
            label: Some("sprite_tile_readback"),
            size: wgpu::Extent3d {
                width,
                height: 4,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: Self::FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        let view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let packet_target = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(width, 4).unwrap(),
        )
        .unwrap();
        let mut renderer = Renderer::new(context);
        crate::gpu::SpriteTilePass::register(renderer.passes_mut()).unwrap();
        Self {
            renderer,
            target,
            view,
            source: RenderFrameSourceGeneration::try_acquire().unwrap(),
            packet_target,
            frame: 0,
        }
    }

    fn logical_target(&self) -> RenderTarget {
        RenderTarget::Image(self.packet_target.image())
    }

    fn input(&mut self, views: &[ExtractedView], batches: Vec<SpriteBatch>) -> TestFrame {
        let mut views_resource = ExtractedViews::default();
        for view in views {
            views_resource.push(*view);
        }
        let mut world = nara_ecs::World::new();
        let mut batches_resource = SpriteBatches::default();
        batches_resource.replace(batches);
        world.insert_resource(batches_resource);
        self.capture(&world, &views_resource)
    }

    fn capture(&mut self, world: &nara_ecs::World, views: &ExtractedViews) -> TestFrame {
        self.frame += 1;
        let packet =
            build_image_render_frame_packet(self.source, self.frame, views, self.packet_target)
                .unwrap()
                .unwrap();
        TestFrame::capture(world, packet)
    }

    fn draw(&mut self, input: &TestFrame) -> ([[[u8; 4]; 4]; 2], WgpuNativeWorkStats) {
        let (pixels, work) = self.draw_pixels(input);
        let row = pixels[2];
        (
            [row[..4].try_into().unwrap(), row[4..].try_into().unwrap()],
            work,
        )
    }

    fn draw_pixels(&mut self, input: &TestFrame) -> ([[[u8; 4]; 8]; 4], WgpuNativeWorkStats) {
        let report = self.render(input);
        (self.read_pixels(&self.target), report.work)
    }

    fn render(&mut self, input: &TestFrame) -> nara_render_core::gpu::RenderReport {
        self.renderer
            .render_to_view(
                &input.world,
                &input.input,
                RenderTargetView {
                    view: &self.view,
                    format: Self::FORMAT,
                    extent: self.packet_target.extent(),
                },
            )
            .unwrap()
    }

    fn read_pixels(&self, target: &wgpu::Texture) -> [[[u8; 4]; 8]; 4] {
        let context = self.renderer.context();
        let device = context.device();
        let stride = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("sprite_tile_readback"),
            size: u64::from(stride) * 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            target.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: None,
                },
            },
            target.size(),
        );
        let submission = context.queue().submit([encoder.finish()]);
        let (ready, completion) = std::sync::mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                ready.send(result).unwrap();
            });
        device
            .poll(wgpu::PollType::Wait {
                submission_index: submission,
                timeout: Some(Duration::from_secs(10)),
            })
            .unwrap();
        completion
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        let mapped = buffer.slice(..).get_mapped_range().unwrap();
        let pixels = std::array::from_fn(|row| {
            let start = row * stride as usize;
            bytemuck::cast_slice(&mapped[start..start + 32])
                .try_into()
                .unwrap()
        });
        drop(mapped);
        buffer.unmap();
        pixels
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn uniform_cache_reuses_a_working_set_above_512_and_trims_idle_groups() {
    let gpu = nara_render_host::OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let device = gpu.device();
    let stride = u64::from(device.limits().min_uniform_buffer_offset_alignment).max(16);
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: stride * 600,
        usage: wgpu::BufferUsages::UNIFORM,
        mapped_at_creation: false,
    });
    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(16),
            },
            count: None,
        }],
    });
    let allocation = nara_render_core::gpu::GpuAllocation::default();
    let buffer = pipeline::UniformBuffer(buffer, allocation.id());
    let mut cache = pipeline::UniformBindings::default();
    let bind = |cache: &mut pipeline::UniformBindings, index: u64, frame| {
        cache.bind(
            device,
            &layout,
            buffer.binding(index * stride, 16),
            &[],
            frame,
        )
    };
    let groups: Vec<_> = (0..600).map(|index| bind(&mut cache, index, 1)).collect();
    assert_eq!(cache.len(), 600);
    for (index, group) in groups.iter().enumerate().rev() {
        assert_eq!(*group, bind(&mut cache, index as u64, 1));
    }
    cache.prune(2);
    assert_eq!(groups[599], bind(&mut cache, 599, 2));
    cache.prune(3);
    assert_eq!(cache.len(), 512);
    assert_eq!(groups[599], bind(&mut cache, 599, 3));
    cache.prune(6);
    assert_eq!(cache.len(), 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_palettes_separate_world_generations_and_retire_growth() {
    use nara_core::Affine2;
    use nara_render_core::gpu::{GpuFrameResources, RenderPassContext};
    let harness = NativeSceneTest::new();
    let gpu = harness.renderer.context();
    let mut encoder = gpu.create_command_encoder("nara_2d_test_palettes");
    let mut work = WgpuNativeWorkStats::default();
    let mut resources = GpuFrameResources::new(gpu);
    let mut palettes = skin::PaletteBuffers::default();
    let layout = skin::layout(gpu.device(), false);
    let mut views = ExtractedViews::default();
    views.push(view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::BLACK),
    ));
    let first = harness.source;
    let second = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut bind = |generation, size| {
        let packet = build_image_render_frame_packet(generation, 1, &views, harness.packet_target)
            .unwrap()
            .unwrap();
        let mut ctx = RenderPassContext::new(
            gpu,
            &mut encoder,
            RenderTargetView {
                view: &harness.view,
                format: NativeSceneTest::FORMAT,
                extent: harness.packet_target.extent(),
            },
            &packet,
            &mut work,
            &mut resources,
        );
        palettes
            .bind(
                &mut ctx,
                &layout,
                nara_ecs::Entity::PLACEHOLDER,
                &[Affine2::IDENTITY; 4][..size],
                None,
                1,
            )
            .unwrap()
    };
    let a = bind(first, 1);
    let b = bind(second, 1);
    assert_ne!(a, b);
    assert_eq!(a, bind(first, 1));
    assert_ne!(a, bind(first, 4));
    assert_eq!(b, bind(second, 1));
    assert_eq!(palettes.binding_count(), 2);
}
