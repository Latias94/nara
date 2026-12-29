use nara_core::{Mat4, Vec2, Vec3, Vec4};
use nara_ecs::Entity;

use super::*;
use crate::{
    Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImagePacket, RenderTarget,
    ViewLoadOp, ViewMapping3d, ViewportRect, build_image_render_frame_packet,
};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn view_3d_metadata_is_isolated_by_view_and_cleared_between_submissions() {
    let gpu = crate::prepare_tests::gpu::shared_gpu(None);
    let extent = Extent2d::new(4, 4).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let packet = RenderImagePacket::new(image, extent).unwrap();
    let first = RenderViewId::try_acquire().unwrap();
    let second = first.subview(0);
    let missing = RenderViewId::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    for id in [first, second] {
        views.push(ExtractedView {
            view_layers: Default::default(),
            id,
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::Image(image),
            order: 0,
            viewport,
            mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
            load: if id == first {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let frame = build_image_render_frame_packet(source, 1, &views, packet)
        .unwrap()
        .unwrap();
    let next = build_image_render_frame_packet(source, 2, &views, packet)
        .unwrap()
        .unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let texture = create_sampled_texture(
        gpu.device(),
        "metadata test",
        wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 1,
        },
        format,
    );
    let target = RenderTargetView {
        view: &texture.create_view(&Default::default()),
        extent,
        format,
    };
    let mut resources = GpuFrameResources::new(&gpu);
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    let mut work = WgpuNativeWorkStats::default();
    let metadata = ViewFrameContext3d {
        view_proj: Mat4::IDENTITY,
        inv_view_proj: Mat4::IDENTITY,
        projection: Mat4::IDENTITY,
        jitter_pixels: Vec2::ZERO,
        previous_jitter_pixels: Vec2::ZERO,
        view_to_prev_clip: Mat4::IDENTITY,
        camera_position: Vec3::X,
        viewport,
        attachment_extent: extent,
        scene_color_bounds: Vec4::new(0.125, 0.125, 0.875, 0.875),
        sun_direction: Vec3::NEG_Y,
        sun_radiance: nara_core::LinearRgb::WHITE,
        ambient_color: nara_core::LinearRgb::BLACK,
        sky_horizon: nara_core::LinearRgb::BLACK,
        sky_zenith: nara_core::LinearRgb::BLACK,
        fog_color: nara_core::LinearRgb::BLACK,
        fog_params: Vec4::ZERO,
        fog_mode: 0,
        temporal: ViewTemporalContext {
            prev_world_to_clip: Mat4::IDENTITY,
            prev_relative_world_to_clip: Mat4::IDENTITY,
            prev_origin: Vec3::X,
            prev_forward: Vec3::NEG_Z,
            world_origin_offset: [0.0; 3],
            time_seconds: 0.0,
            delta_seconds: 0.0,
            frame_index: 0,
            reset_geometry: true,
            reset_lighting: true,
            target: RenderTarget::Image(image),
            target_sequence: 1,
        },
    };
    let other = ViewFrameContext3d {
        camera_position: Vec3::Y,
        ..metadata
    };
    resources.begin_frame(gpu.epoch());
    {
        let mut context = RenderPassContext::new(
            &gpu,
            &mut encoder,
            target,
            &frame,
            &mut work,
            &mut resources,
        );
        context.publish_view_frame_context_3d(first, metadata);
        assert!(context.view_frame_context_3d(second).is_none());
        context.publish_view_frame_context_3d(second, other);
        assert_eq!(context.view_frame_context_3d(first), Some(&metadata));
        assert_eq!(context.view_frame_context_3d(second), Some(&other));
        assert!(context.view_frame_context_3d(missing).is_none());
    }
    resources.begin_frame(gpu.epoch());
    let mut context =
        RenderPassContext::new(&gpu, &mut encoder, target, &next, &mut work, &mut resources);
    assert!(context.view_frame_context_3d(first).is_none());
    assert!(context.view_frame_context_3d(second).is_none());
    context.publish_view_frame_context_3d(first, other);
    assert_eq!(context.view_frame_context_3d(first), Some(&other));
}

fn with_cache_context(mut test: impl FnMut(&mut RenderPassContext<'_>)) {
    let gpu = crate::prepare_tests::gpu_fixtures::no_bc_gpu();
    let extent = Extent2d::new(4, 4).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::Image(image),
        order: 0,
        viewport: ViewportRect::from_extent(extent).unwrap(),
        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        RenderImagePacket::new(image, extent).unwrap(),
    )
    .unwrap()
    .unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let texture = create_sampled_texture(
        gpu.device(),
        "cache test",
        wgpu::Extent3d {
            width: 4,
            height: 4,
            depth_or_array_layers: 1,
        },
        format,
    );
    let target = RenderTargetView {
        view: &texture.create_view(&Default::default()),
        extent,
        format,
    };
    let mut resources = GpuFrameResources::new(&gpu);
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    let mut work = WgpuNativeWorkStats::default();
    resources.begin_frame(gpu.epoch());
    test(&mut RenderPassContext::new(
        &gpu,
        &mut encoder,
        target,
        &frame,
        &mut work,
        &mut resources,
    ));
    gpu.queue().submit([encoder.finish()]);
    gpu.device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn frame_cache_keeps_1201_images_and_meshes_live_then_expires_them() {
    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        vec![0, 1, 2],
        Default::default(),
    )
    .unwrap();
    let inputs: Vec<_> = (0..1201u32)
        .map(|id| {
            (
                ImageAsset::new(
                    ImageExtent::new(1, 1),
                    ImageFormat::Rgba8,
                    ImageColorSpace::Linear,
                    id.to_le_bytes().to_vec(),
                )
                .unwrap(),
                Arc::new(mesh.clone()),
            )
        })
        .collect();
    with_cache_context(|ctx| {
        let mut resolve = || {
            inputs
                .iter()
                .map(|(i, m)| {
                    (
                        ctx.sampled_image(i).unwrap(),
                        ctx.mesh_buffers(m).unwrap().vertex_buffer,
                    )
                })
                .collect::<Vec<_>>()
        };
        let handles = resolve();
        assert_eq!(handles, resolve());
        assert_eq!(ctx.work.created_texture_calls, 1201);
        assert_eq!(ctx.work.created_buffer_calls, 2402);
        ctx.resources.begin_frame(ctx.epoch);
        for ((i, m), (view, buffer)) in inputs.iter().zip(handles) {
            assert_eq!(ctx.sampled_image(i).unwrap(), view);
            assert_eq!(ctx.mesh_buffers(m).unwrap().vertex_buffer, buffer);
        }
        for _ in 0..7 {
            ctx.resources.begin_frame(ctx.epoch);
        }
        for (i, m) in &inputs {
            assert!(
                ctx.resources
                    .images
                    .resident_view(Some(i.content_hash()))
                    .is_none()
            );
            assert!(
                ctx.resources
                    .meshes
                    .as_mut()
                    .unwrap()
                    .resident(&MeshKey(m.clone()), ctx.resources.frame)
                    .is_none()
            );
        }
    });
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mesh_pool_grows_past_96_mib_and_reclaims_only_idle_pages() {
    use crate::gpu::mesh_asset::{MeshPool, PageCapacity};
    let mesh = MeshAsset::new(
        vec![Vec3::ZERO, Vec3::X, Vec3::Y],
        [0, 1, 2].repeat(87_382),
        Default::default(),
    )
    .unwrap();
    let keys: Vec<_> = (0..18).map(|_| MeshKey(Arc::new(mesh.clone()))).collect();
    with_cache_context(|ctx| {
        let mut pool = MeshPool::default();
        let capacity = PageCapacity::new(&ctx.device.limits());
        let mut vertices = Vec::new();
        for key in &keys[..17] {
            assert!(pool.admit(key, capacity, 1).unwrap());
            let page = pool.resident_page_id(key).unwrap();
            let uploaded = pool.upload(ctx, key, &mut vertices).unwrap().unwrap();
            assert_eq!(uploaded.page_id(), page);
        }
        let (pages, bytes) = pool.stats();
        assert_eq!(pages, 17);
        assert!(bytes > 96 << 20 && bytes <= 256 << 20);
        pool.set_budget(capacity, Some(bytes));
        assert!(!pool.admit(&keys[17], capacity, 1).unwrap());
        let live = &keys[16];
        for frame in 2..=69 {
            pool.prune(frame);
            assert!(pool.admit(live, capacity, frame).unwrap());
            assert!(pool.resident(live).is_some());
            if frame < 69 {
                assert_eq!(pool.stats(), (pages, bytes));
            }
        }
        assert_eq!(pool.stats(), (1, bytes / 17));
        // The survivor occupies the last slot. A one-page budget must keep it.
        pool.set_budget(capacity, Some(bytes / 17));
        assert!(pool.resident(live).is_some());
        assert!(!pool.admit(&keys[17], capacity, 69).unwrap());
        pool.set_budget(capacity, None);
        assert!(pool.admit(&keys[17], capacity, 69).unwrap());
        pool.upload(ctx, &keys[17], &mut vertices).unwrap().unwrap();
        assert_eq!(pool.stats(), (2, 2 * bytes / 17));
        assert!(pool.resident(live).is_some());
        pool.set_budget(capacity, Some(0));
        assert_eq!(pool.stats(), (0, 0));
        assert!(!pool.admit(live, capacity, 70).unwrap());
    });
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn resident_buffer_partial_writes_preserve_neighbors_and_growth_retires_identity() {
    use crate::gpu::{DirtyRangePolicy, ResidentBuffer};
    use wgpu::BufferUsages as Usage;
    with_cache_context(|ctx| {
        let mut buffer =
            ResidentBuffer::new("nara_test_resident", Usage::INDEX | Usage::COPY_SRC).unwrap();
        let mut dirty = DirtyRangePolicy::default();
        let mut indices = [1u16, 2, 3, 4, 5];
        buffer.upload(ctx, &indices, &mut dirty).unwrap();
        let first = buffer.allocation_id().unwrap();
        let writes = ctx.work.issued_buffer_write_calls;
        buffer.upload(ctx, &indices, &mut dirty).unwrap();
        assert_eq!(ctx.work.issued_buffer_write_calls, writes);
        indices[1] = 8;
        dirty.mark_elements::<u16>(1..2);
        buffer.upload(ctx, &indices, &mut dirty).unwrap();
        assert_eq!(ctx.work.issued_buffer_write_calls, writes + 1);
        assert_eq!(buffer.allocation_id(), Some(first));
        assert!(dirty.ranges().is_empty());
        let (send, receive) = std::sync::mpsc::channel();
        wgpu::util::DownloadBuffer::read_buffer(
            ctx.device,
            ctx.queue,
            &buffer.buffer().unwrap().slice(..12),
            move |result| {
                let _ = send.send(result.map(|data| data.to_vec()));
            },
        );
        ctx.device
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        let bytes = receive.try_recv().unwrap().unwrap();
        assert_eq!(&bytes[..10], bytemuck::cast_slice::<_, u8>(&indices));
        assert_eq!(&bytes[10..], &[0, 0]);
        buffer.upload(ctx, &[9u16; 10], &mut dirty).unwrap();
        assert!(!first.is_live());
        assert!(buffer.allocation_id().unwrap().is_live());
        assert_eq!(ctx.work.created_buffer_calls, 2);
    });
}
