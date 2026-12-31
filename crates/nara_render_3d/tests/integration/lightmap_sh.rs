use std::sync::Arc;

use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::{Color, Vec2, Vec3};
use nara_render_3d::{IrradianceSh3d, LightmapAtlas3d, LightmapUvRect};

#[test]
fn lightmap_atlas_and_uv_rect_validate_inputs() {
    let extent = ImageExtent::new(2, 2);
    let layer0 = vec![[1.0, 0.25, 0.0, 1.0]; 4];
    let layer1 = vec![[0.0, 0.5, 2.0, 1.0]; 4];
    let atlas = LightmapAtlas3d::from_hdr_pixels(extent, vec![layer0, layer1]).unwrap();
    assert_eq!(atlas.extent(), extent);
    assert_eq!(atlas.layer_count(), 2);

    // Rejects empty layers, NaN, negative, and > MAX_HALF.
    assert!(LightmapAtlas3d::from_hdr_pixels(extent, vec![]).is_err());
    assert!(
        LightmapAtlas3d::from_hdr_pixels(extent, vec![vec![[-0.1, 0.0, 0.0, 1.0]; 4]]).is_err()
    );
    assert!(
        LightmapAtlas3d::from_hdr_pixels(extent, vec![vec![[f32::NAN, 0.0, 0.0, 1.0]; 4]]).is_err()
    );
    assert!(
        LightmapAtlas3d::from_hdr_pixels(extent, vec![vec![[70_000.0, 0.0, 0.0, 1.0]; 4]]).is_err()
    );

    // RGBA8 sRGB + linear pages with matching extent succeed; mismatched extent rejected.
    let img_srgb = ImageAsset::new(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        [255, 128, 0, 255].repeat(4),
    )
    .unwrap();
    let img_lin = ImageAsset::new(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        [64, 128, 255, 255].repeat(4),
    )
    .unwrap();
    let rgba_atlas = LightmapAtlas3d::from_images(vec![img_srgb, img_lin]).unwrap();
    assert_eq!(rgba_atlas.layer_count(), 2);
    assert_ne!(rgba_atlas.generation(), atlas.generation());

    let wrong_extent = ImageAsset::new(
        ImageExtent::new(4, 2),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![0; 4 * 2 * 4],
    )
    .unwrap();
    assert!(
        LightmapAtlas3d::from_images(vec![
            wrong_extent.clone(),
            ImageAsset::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![0; 16],
            )
            .unwrap()
        ])
        .is_err()
    );

    assert!(LightmapUvRect::FULL.is_valid());
    assert!(LightmapUvRect::new(Vec2::new(0.25, 0.5), Vec2::new(0.5, 0.5)).is_some());
    assert!(LightmapUvRect::new(Vec2::new(0.6, 0.0), Vec2::new(0.5, 0.5)).is_none());
    assert!(LightmapUvRect::new(Vec2::new(-0.1, 0.0), Vec2::new(0.5, 0.5)).is_none());
    assert!(LightmapUvRect::new(Vec2::ZERO, Vec2::new(0.0, 0.5)).is_none());
}

#[test]
fn irradiance_sh_l2_evaluates_constant_hemisphere_and_directional_accurately() {
    let constant = IrradianceSh3d::from_constant(Color::rgb(0.4, 0.7, 0.2));
    for normal in [
        Vec3::X,
        Vec3::NEG_X,
        Vec3::Y,
        Vec3::NEG_Y,
        Vec3::Z,
        Vec3::NEG_Z,
    ] {
        let eval = constant.evaluate(normal);
        assert!(
            eval.abs_diff_eq(Vec3::new(0.4, 0.7, 0.2), 1e-4),
            "constant SH mismatch for {normal}: {eval}"
        );
    }

    let hemi =
        IrradianceSh3d::from_hemisphere(Color::rgb(0.0, 1.0, 0.0), Color::rgb(1.0, 0.0, 0.0));
    let up = hemi.evaluate(Vec3::Y);
    let down = hemi.evaluate(Vec3::NEG_Y);
    let horizon = hemi.evaluate(Vec3::X);
    assert!(up.abs_diff_eq(Vec3::new(0.0, 1.0, 0.0), 1e-4), "{up}");
    assert!(down.abs_diff_eq(Vec3::new(1.0, 0.0, 0.0), 1e-4), "{down}");
    assert!(
        horizon.abs_diff_eq(Vec3::new(0.5, 0.5, 0.0), 1e-4),
        "{horizon}"
    );

    let sun = IrradianceSh3d::from_directional(Vec3::Y, Vec3::new(2.0, 1.0, 0.5));
    let lit = sun.evaluate(Vec3::Y);
    let back = sun.evaluate(Vec3::NEG_Y);
    let pi_sq = std::f32::consts::PI * std::f32::consts::PI;
    assert!(
        lit.abs_diff_eq(Vec3::new(2.0, 1.0, 0.5) * (17.0 / (16.0 * pi_sq)), 1e-5),
        "lit={lit}"
    );
    assert!(
        back.abs_diff_eq(Vec3::new(2.0, 1.0, 0.5) * (1.0 / (16.0 * pi_sq)), 1e-5),
        "back={back}"
    );
    assert_eq!(
        IrradianceSh3d::from_directional(Vec3::ZERO, Vec3::ONE),
        IrradianceSh3d::ZERO
    );

    let blended = constant.lerp(hemi, 0.5).scale(2.0);
    let expected = (constant.evaluate(Vec3::Y).lerp(hemi.evaluate(Vec3::Y), 0.5)) * 2.0;
    assert!(blended.evaluate(Vec3::Y).abs_diff_eq(expected, 1e-4));
}

#[cfg(not(target_family = "wasm"))]
mod gpu_tests {
    use std::time::Duration;

    use nara_asset::model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes,
    };
    use nara_core::Mat4;
    use nara_ecs::World;
    use nara_render_3d::{
        Camera, CameraProjection, DirectionalLight, EnvironmentMap, Gpu3dPass, IrradianceProbe3d,
        LightAtlasFallback, LightAtlasSource, Lightmap3d, LightmapUvSet, Mesh3d, StandardMaterial,
    };
    use nara_render_core::{
        Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
        build_image_render_frame_packet,
        gpu::{
            GpuContext, GpuDeviceRequirements, RenderInput, Renderer, post_process::HdrSettings,
        },
    };
    use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

    use super::*;

    fn unit_quad_with_uv1(normal_z: f32) -> Mesh3d {
        let positions = vec![
            Vec3::new(-0.5, -0.5, 0.0),
            Vec3::new(0.5, -0.5, 0.0),
            Vec3::new(0.5, 0.5, 0.0),
            Vec3::new(-0.5, 0.5, 0.0),
        ];
        let normals = vec![Vec3::new(0.0, 0.0, normal_z); 4];
        let uvs = vec![
            Vec2::new(0.0, 1.0),
            Vec2::new(1.0, 1.0),
            Vec2::new(1.0, 0.0),
            Vec2::new(0.0, 0.0),
        ];
        let indices = if normal_z >= 0.0 {
            vec![0, 1, 2, 0, 2, 3]
        } else {
            vec![0, 2, 1, 0, 3, 2]
        };
        let attrs = MeshAttributes {
            normals: Some(normals),
            tex_coords_0: Some(uvs.clone()),
            tex_coords_1: Some(uvs),
            ..Default::default()
        };
        Mesh3d::from_mesh(Arc::new(MeshAsset::new(positions, indices, attrs).unwrap()))
    }

    fn white_diffuse_material() -> StandardMaterial {
        let desc = Material3dDescriptor {
            base_color: Color::WHITE,
            metallic: 0.0,
            roughness: 1.0,
            alpha_mode: AlphaMode::Opaque,
            ..Default::default()
        };
        StandardMaterial::from_asset(Arc::new(Material3dAsset::new(desc).unwrap()))
    }

    struct FrameReq {
        image: RenderImagePacket,
        view_id: RenderViewId,
        generation: RenderFrameSourceGeneration,
        frame_index: u64,
        camera: nara_ecs::Entity,
        pose: Mat4,
    }

    fn render_pixels(
        gpu: &GpuContext,
        renderer: &mut Renderer,
        world: &World,
        req: FrameReq,
    ) -> (Vec<[u8; 4]>, nara_render_core::gpu::RenderReport) {
        let extent = req.image.extent();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let projection = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 20.0,
        };
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: req.view_id,
            camera_entity: req.camera,
            target: RenderTarget::Image(req.image.image()),
            order: 0,
            viewport,
            mapping: projection.view_mapping(req.pose, viewport).unwrap().into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let mut views = ExtractedViews::default();
        views.push(view);
        let packet =
            build_image_render_frame_packet(req.generation, req.frame_index, &views, req.image)
                .unwrap()
                .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        renderer.check_errors().unwrap();

        let stride = (extent.width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_lightmap_sh_readback"),
            size: u64::from(stride * extent.height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            output.native_texture().unwrap().as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(stride),
                    ..Default::default()
                },
            },
            wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
        );
        let submission = gpu.queue().submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        let timeout = Duration::from_secs(10);
        gpu.device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let mut pixels = Vec::with_capacity((extent.width * extent.height) as usize);
        for y in 0..extent.height as usize {
            for x in 0..extent.width as usize {
                let offset = stride as usize * y + x * 4;
                pixels.push([
                    mapped[offset],
                    mapped[offset + 1],
                    mapped[offset + 2],
                    mapped[offset + 3],
                ]);
            }
        }
        drop(mapped);
        readback.unmap();
        (pixels, report)
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn lightmap_array_and_sh_probes_render_within_webgpu_16_16_8_limits() {
        let gpu = GpuContext::request_with_requirements(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
            GpuDeviceRequirements {
                contract: nara_render_settings::GpuShaderContract::Restricted,
                required_limits: wgpu::Limits::default(),
                ..Default::default()
            },
        )
        .unwrap();
        let limits = gpu.device().limits();
        assert_eq!(limits.max_sampled_textures_per_shader_stage, 16);
        assert_eq!(limits.max_samplers_per_shader_stage, 16);
        assert_eq!(limits.max_storage_buffers_per_shader_stage, 8);

        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(
                nara_render_core::ViewPipelineId::RENDER_3D,
                Gpu3dPass::default(),
            )
            .unwrap();

        let mut world = World::new();

        // Mixed-size HDR pages share the array. The larger page has two charts.
        let extent_atlas = ImageExtent::new(4, 2);
        let mut layer0 = Vec::with_capacity(8);
        for _y in 0..2 {
            for x in 0..4 {
                if x < 2 {
                    layer0.push([0.8, 0.0, 0.0, 1.0]);
                } else {
                    layer0.push([0.0, 0.8, 0.0, 1.0]);
                }
            }
        }
        let atlas = Arc::new(LightmapAtlas3d::from_hdr_pixels(extent_atlas, vec![layer0]).unwrap());
        let blue_page = Arc::new(
            LightmapAtlas3d::from_hdr_pixels(
                ImageExtent::new(2, 1),
                vec![vec![[0.0, 0.0, 0.8, 1.0]; 2]],
            )
            .unwrap(),
        );

        let quad = unit_quad_with_uv1(1.0);
        let mat = white_diffuse_material();

        // Left mesh (-1.0, 0): Layer 0 right half sub-rect (green!), replaces_diffuse_ibl = true.
        let mut lm_left = Lightmap3d::new(Arc::clone(&atlas), 0);
        lm_left.uv_rect = LightmapUvRect::new(Vec2::new(0.5, 0.0), Vec2::new(0.5, 1.0)).unwrap();
        lm_left.uv_set = LightmapUvSet::Uv1;
        lm_left.replaces_diffuse_ibl = true;
        let left_mesh = world
            .spawn((
                quad.clone(),
                mat.clone(),
                lm_left,
                GlobalTransform::from_transform(Transform::from_xyz(-1.0, 0.0, 0.0)),
                InheritedVisibility::VISIBLE,
            ))
            .id();

        // Center mesh (0.0, 0): a smaller blue page, also replacing diffuse IBL.
        let lm_center = Lightmap3d::new(blue_page, 0);
        world.spawn((
            quad.clone(),
            mat.clone(),
            lm_center,
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
        ));

        // Right mesh (+1.0, 0): NO lightmap, lit by L2 SH IrradianceProbe3d (low-prio red overridden by high-prio warm yellow).
        world.spawn((
            quad,
            mat,
            GlobalTransform::from_transform(Transform::from_xyz(1.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
        ));

        let mut low_probe = IrradianceProbe3d::new(
            Vec3::splat(0.9),
            IrradianceSh3d::from_constant(Color::rgb(0.8, 0.0, 0.0)),
        );
        low_probe.priority = 1;
        low_probe.blend_distance = 0.0;
        world.spawn((
            low_probe,
            GlobalTransform::from_transform(Transform::from_xyz(1.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
        ));

        let mut high_probe = IrradianceProbe3d::new(
            Vec3::splat(0.8),
            IrradianceSh3d::from_directional(Vec3::Z, Vec3::new(4.0, 4.0, 0.0)),
        );
        high_probe.priority = 5;
        high_probe.blend_distance = 0.0;
        world.spawn((
            high_probe,
            GlobalTransform::from_transform(Transform::from_xyz(1.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
        ));

        // Include shadow-casting sun (zero intensity) + EnvironmentMap so all Group 0 bindings stay active under 16/16/8!
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 0.0,
                shadows_enabled: true,
            },
            GlobalTransform::IDENTITY,
        ));
        let env = EnvironmentMap::try_equirectangular(2, 1, vec![[0.6, 0.6, 0.6]; 2]).unwrap();
        let camera = world
            .spawn((HdrSettings::linear(), Camera::pbr_3d(), env))
            .id();

        let extent = Extent2d::new(96, 32).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let view_id = RenderViewId::try_acquire().unwrap();
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        let pose = Mat4::from_translation(Vec3::new(0.0, 0.0, 5.0));

        let (pixels, _) = render_pixels(
            &gpu,
            &mut renderer,
            &world,
            FrameReq {
                image,
                view_id,
                generation,
                frame_index: 0,
                camera,
                pose,
            },
        );
        let _ = render_pixels(
            &gpu,
            &mut renderer,
            &world,
            FrameReq {
                image,
                view_id,
                generation,
                frame_index: 1,
                camera,
                pose,
            },
        );
        // Third frame verifies steady-state zero texture/buffer churn for lightmaps & probes.
        let (_, report3) = render_pixels(
            &gpu,
            &mut renderer,
            &world,
            FrameReq {
                image,
                view_id,
                generation,
                frame_index: 2,
                camera,
                pose,
            },
        );
        assert_eq!(report3.work.created_texture_calls, 0);
        assert_eq!(report3.work.created_buffer_calls, 0);

        let at = |x: usize, y: usize| pixels[y * 96 + x];
        // Orthographic viewport_height = 2.0, aspect = 3.0 -> world X spans [-3.0, 3.0].
        // x = -1.0 -> px 32; x = 0.0 -> px 48; x = +1.0 -> px 64.
        let left = at(32, 16);
        let center = at(48, 16);
        let right = at(64, 16);

        // Left: layer 0 green sub-rect, replaces diffuse IBL (no white wash).
        assert!(
            left[1] > 140 && left[0] < 35 && left[2] < 35,
            "expected baked green lightmap replacing diffuse IBL, got {left:?}"
        );
        // Center: layer 1 blue page, replaces diffuse IBL.
        assert!(
            center[2] > 140 && center[0] < 35 && center[1] < 35,
            "expected baked blue lightmap on layer 1, got {center:?}"
        );
        // Right: high-priority directional +Z yellow SH probe overrides low-priority red probe.
        assert!(
            right[0] > 100 && right[1] > 100 && right[2] < 50,
            "expected high-priority yellow SH probe on +Z facing quad, got {right:?}"
        );
        let report = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .light_atlas_admission()
            .unwrap();
        assert_eq!(report.admitted_sources, 2);
        assert!(report.dropped.is_empty());

        let width = limits.max_texture_dimension_2d + 1;
        let oversized = Arc::new(
            LightmapAtlas3d::from_hdr_pixels(
                ImageExtent::new(width, 1),
                vec![vec![[0.0, 1.0, 0.0, 1.0]; width as usize]],
            )
            .unwrap(),
        );
        let generation_id = oversized.generation();
        world
            .entity_mut(left_mesh)
            .insert(Lightmap3d::new(oversized, 0));
        let (missing, _) = render_pixels(
            &gpu,
            &mut renderer,
            &world,
            FrameReq {
                image,
                view_id,
                generation,
                frame_index: 3,
                camera,
                pose,
            },
        );
        let report = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .light_atlas_admission()
            .unwrap();
        assert_eq!(report.admitted_sources, 1);
        assert_eq!(
            report.dropped,
            [nara_render_3d::LightAtlasDrop {
                source: LightAtlasSource::Lightmap {
                    generation: generation_id,
                    layer: 0
                },
                entity: left_mesh,
                fallback: LightAtlasFallback::MissingBakedIrradiance,
            }]
        );
        world.entity_mut(left_mesh).remove::<Lightmap3d>();
        let (unbaked, _) = render_pixels(
            &gpu,
            &mut renderer,
            &world,
            FrameReq {
                image,
                view_id,
                generation,
                frame_index: 4,
                camera,
                pose,
            },
        );
        let left_px = 16 * 96 + 32;
        assert!(
            unbaked[left_px][0] > missing[left_px][0].saturating_add(40),
            "missing={:?}, environment={:?}",
            missing[left_px],
            unbaked[left_px]
        );
        assert_eq!(missing[16 * 96 + 48], center);
    }
}
