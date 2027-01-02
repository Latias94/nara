use nara_core::{Quat, Vec2};
use nara_ecs::Entity;
use nara_render_core::{
    RenderTarget, RenderViewId, ViewLoadOp, ViewportRect, viewport_physical_to_clip,
};

use nara_render_data::CameraProjection;

use super::*;

#[test]
fn reconstruction_uses_the_captured_projection_and_offset_viewport() {
    let viewport = ViewportRect::new(36, 21, 156, 104).unwrap();
    let rotation = Quat::from_rotation_y(0.42);
    let translation = Vec3::new(18.0, -5.0, 24.0);
    let world_from_camera = Mat4::from_rotation_translation(rotation, translation);
    let camera_point = Vec3::new(0.55, -0.32, -3.75);
    for projection in [
        CameraProjection::default(),
        CameraProjection::Perspective {
            fov_y: 1.1,
            near: 0.2,
            far: Some(24.0),
        },
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 4.0,
            near: 0.3,
            far: 12.0,
        },
    ] {
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: projection
                .view_mapping(world_from_camera, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Load,
        };
        let settings = GtaoSettings {
            half_resolution: false,
            enabled: true,
            radius: 1.8,
            intensity: 1.2,
        };
        let jitter = ViewJitter3d::sample(
            Some(nara_render_data_3d::TemporalJitter3d::default()),
            1,
            viewport,
        );
        let prev_origin = translation + Vec3::new(0.125, 0.5, -0.25);
        let uniform = GtaoView::for_reconstruction(
            &view,
            settings.radius,
            settings.intensity,
            jitter,
            prev_origin,
            None,
        )
        .unwrap();
        let far = Vec3::new(524288., -262144., 131072.);
        let moved = ExtractedView {
            mapping: projection
                .view_mapping(Mat4::from_rotation_translation(rotation, far), viewport)
                .unwrap()
                .into(),
            ..view
        };
        let distant = GtaoView::for_reconstruction(
            &moved,
            settings.radius,
            settings.intensity,
            jitter,
            far,
            None,
        )
        .unwrap();
        assert!(
            Mat4::from_cols_array_2d(&distant.clip_to_relative)
                .abs_diff_eq(Mat4::from_cols_array_2d(&uniform.clip_to_relative), 1e-5)
        );
        assert_eq!(uniform.viewport, [36, 21, 156, 104]);
        assert_eq!(uniform.orthographic_view_intensity[3], settings.intensity);
        assert_eq!(uniform.radius, settings.radius);

        let raster = view
            .world_to_viewport_3d(world_from_camera.transform_point3(camera_point))
            .unwrap();
        let ndc = viewport_physical_to_clip(viewport, Vec2::new(raster.x, raster.y)).unwrap();
        let clip = (ndc + jitter.current_ndc).extend(raster.z).extend(1.0);
        let relative = Mat4::from_cols_array_2d(&uniform.clip_to_relative) * clip;
        let orthographic_view = Vec3::from_slice(&uniform.orthographic_view_intensity);
        let from_anchor = match projection {
            CameraProjection::Perspective { .. } => {
                assert_eq!(orthographic_view, Vec3::ZERO);
                camera_point
            }
            CameraProjection::Orthographic { near, .. } => {
                assert!(orthographic_view.abs_diff_eq(rotation * Vec3::Z, 1e-5));
                camera_point + near * Vec3::Z
            }
        };
        let position = relative.truncate() / relative.w;
        assert!(position.abs_diff_eq(rotation * from_anchor, 1e-4));
        let history_position = position + Vec3::from_array(uniform.origin_delta);
        assert!(history_position.abs_diff_eq(
            world_from_camera.transform_point3(camera_point) - prev_origin,
            1e-4
        ));
    }
}

#[test]
fn shader_uniform_layout_matches_the_ring_upload() {
    let module = naga::front::wgsl::parse_str(GTAO()).unwrap();
    let uniform = module
        .global_variables
        .iter()
        .find_map(|(_, variable)| {
            (variable.space == naga::AddressSpace::Uniform).then_some(variable)
        })
        .unwrap();
    let naga::TypeInner::Struct { members, span } = &module.types[uniform.ty].inner else {
        panic!("GTAO view uniform must be a struct");
    };
    assert_eq!(*span as usize, size_of::<GtaoView>());
    assert!(members.iter().map(|member| member.offset as usize).eq([
        std::mem::offset_of!(GtaoView, clip_to_relative),
        std::mem::offset_of!(GtaoView, viewport),
        std::mem::offset_of!(GtaoView, orthographic_view_intensity),
        std::mem::offset_of!(GtaoView, radius),
        std::mem::offset_of!(GtaoView, half_resolution),
        std::mem::offset_of!(GtaoView, world_to_view_normal),
        std::mem::offset_of!(GtaoView, relative_to_prev),
        std::mem::offset_of!(GtaoView, prev_clip_to_relative),
        std::mem::offset_of!(GtaoView, ssil),
        std::mem::offset_of!(GtaoView, origin_delta),
        std::mem::offset_of!(GtaoView, bounce_limit),
        std::mem::offset_of!(GtaoView, previous),
        std::mem::offset_of!(GtaoView, raw),
    ]));

    let extent = Extent2d::new(168, 112).unwrap();
    let attachment = descriptor(extent);
    assert_eq!(attachment.format, wgpu::TextureFormat::Rgba16Float);
    assert_eq!(attachment.sample_count, 1);
    assert_eq!((attachment.size.width, attachment.size.height), (168, 112));
    assert!(
        attachment.usage.contains(
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT
        )
    );
}

#[test]
fn half_resolution_grid_is_view_local() {
    let target = Extent2d::new(640, 480).unwrap();
    let half = Some(GtaoSettings {
        half_resolution: true,
        ..Default::default()
    });
    let full = ViewportRect::from_extent(target).unwrap();
    assert_eq!(
        raw_extent(full, target, Some(GtaoSettings::default())),
        target
    );
    assert_eq!(
        raw_extent(full, target, half),
        Extent2d::new(320, 240).unwrap()
    );
    assert_eq!(
        raw_extent(ViewportRect::new(7, 9, 103, 109).unwrap(), target, half),
        Extent2d::new(52, 55).unwrap()
    );
}

#[test]
fn webgpu_core_gtao_ssil_and_history_layouts() {
    for entry in [
        "fs_gtao",
        "fs_gtao_blur",
        "fs_view_normal",
        "fs_opaque_history",
    ] {
        crate::assert_webgpu_core_layout(entry, &[&layout_entries(entry)]);
    }
}

#[test]
fn singular_ssil_history_disables_reprojection() {
    for previous in [
        Mat4::ZERO,
        Mat4::NAN,
        Mat4::from_scale(Vec3::new(1., 0., 1.)),
    ] {
        let mut view = GtaoView::zeroed();
        view.set_history(previous, SsilSettings::default());
        assert_eq!(view.ssil, [0.; 4]);
        assert!(Mat4::from_cols_array_2d(&view.prev_clip_to_relative).is_finite());
    }
}

#[cfg(not(target_family = "wasm"))]
pub(in crate::gpu) fn poison_blur(gpu: &nara_render_core::gpu::GpuContext) {
    use nara_render_core::gpu::{bind_group, binding};
    use wgpu::TextureUsages as U;
    let device = gpu.device();
    let viewport = ViewportRect::new(3, 1, 13, 9).unwrap();
    let mut camera = GtaoView {
        viewport: [3, 1, 13, 9],
        clip_to_relative: Mat4::IDENTITY.to_cols_array_2d(),
        radius: 1.,
        ..GtaoView::zeroed()
    };
    let size = wgpu::Extent3d {
        width: 32,
        height: 16,
        depth_or_array_layers: 1,
    };
    let texture = |format, usage| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("E05 GTAO"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    };
    let raw = texture(FORMAT, U::TEXTURE_BINDING | U::COPY_DST);
    let depth = texture(DEPTH_FORMAT, U::TEXTURE_BINDING | U::RENDER_ATTACHMENT);
    let output = texture(FORMAT, U::COPY_SRC | U::RENDER_ATTACHMENT);
    let uniform = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: size_of::<GtaoView>() as u64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::UNIFORM,
        mapped_at_creation: false,
    });
    let read = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 4096,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let module = crate::gpu::bindings::shader(device, "E05 GTAO", GTAO());
    let (pipeline, layout) = Auxiliary::Gtao(1).build(device, None, &module);
    let depth_fill = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("E05 active depth"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs_fullscreen"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: Default::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: DEPTH_FORMAT,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Always),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        fragment: None,
        multiview_mask: None,
        cache: None,
    });
    let depth = depth.create_view(&Default::default());
    let group = bind_group(
        device,
        "E05 GTAO",
        &layout,
        &[
            binding(0, uniform.as_entire_binding()),
            texture_binding(1, &depth),
            texture_binding(2, &raw.create_view(&Default::default())),
        ],
    );
    for half in [false, true] {
        camera.half_resolution = u32::from(half);
        let rect = if half { [0, 0, 7, 5] } else { camera.viewport };
        camera.raw = nara_render_core::gpu::RegionUniform {
            active_rect: rect,
            allocation: [32, 16, 0, 0],
        };
        gpu.queue()
            .write_buffer(&uniform, 0, bytemuck::bytes_of(&camera));
        let sample = |poison: u16, outside: f32, active: u16| {
            let mut pixels = vec![[poison; 4]; 512];
            let [x, y, w, h] = rect;
            for j in y..y + h {
                for i in x..x + w {
                    pixels[(j * 32 + i) as usize] = [active; 4];
                }
            }
            gpu.queue().write_texture(
                raw.as_image_copy(),
                bytemuck::cast_slice(&pixels),
                wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(256),
                    ..Default::default()
                },
                size,
            );
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &depth,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(outside),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });
                pass.set_pipeline(&depth_fill);
                pass.set_viewport(3., 1., 13., 9., 0.5, 0.5);
                pass.draw(0..3, 0..1);
            }
            {
                let out = output.create_view(&Default::default());
                let mut pass = nara_render_core::gpu::begin_color_pass(
                    &mut encoder,
                    &out,
                    "E05 blur",
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                );
                crate::gpu::set_viewport(&mut pass, viewport);
                pass.set_pipeline(&pipeline);
                pass.set_bind_group(0, &group, &[]);
                pass.draw(0..3, 0..1);
            }
            encoder.copy_texture_to_buffer(
                output.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &read,
                    layout: wgpu::TexelCopyBufferLayout {
                        bytes_per_row: Some(256),
                        ..Default::default()
                    },
                },
                size,
            );
            gpu.queue().submit([encoder.finish()]);
            let (tx, rx) = std::sync::mpsc::channel();
            read.slice(..)
                .map_async(wgpu::MapMode::Read, move |r| tx.send(r).unwrap());
            device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
            rx.recv().unwrap().unwrap();
            let result = read.slice(..).get_mapped_range().unwrap().to_vec();
            read.unmap();
            result
        };
        let reference = sample(0, 0., 0x3800);
        assert_eq!(reference, sample(0x7bff, 0., 0x3800));
        assert_eq!(reference, sample(0x7bff, 0.5, 0x3800));
        assert_ne!(reference, sample(0, 0., 0x3400));
    }
}
