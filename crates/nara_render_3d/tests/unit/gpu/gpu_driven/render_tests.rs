use std::{mem::size_of, sync::Arc, sync::mpsc, time::Duration};

use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        AlphaMode, Indices, Material3dAsset, Material3dDescriptor, MeshAsset, MeshTopology,
        ShadingModel3d, SubMeshRange, TextureBinding3d, TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Affine3A, Color, Mat4, Quat, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
    RenderFramePacketError, RenderFrameSourceGeneration, RenderFrameTarget, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewportRect, build_image_render_frame_packet,
    gpu::{GpuContext, RenderFrameOutput, RenderInput, Renderer, WgpuRenderError},
};
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{Transform, propagate_spatial, register_spatial},
};
use wgpu::util::DrawIndexedIndirectArgs;

use crate::{
    Camera, CameraProjection, DirectionalLight, FeatureDescriptor, FeatureFlags, Gpu3dPass, Mesh3d,
    MsaaSamples, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d,
    RenderFeature3d, RenderFeature3dStage, RenderLayers, ShadowConfig3d, SpotLight,
    StandardMaterial, geometry,
    gpu::readback::{ImageReadback, capture_pixels, wait_for_submission},
};

use super::{GpuDrivenConfig, GpuDrivenMode, GpuDrivenStats};

#[path = "appearance.rs"]
mod appearance;
#[path = "bindless.rs"]
pub(super) mod bindless;
#[path = "mega_indirect.rs"]
pub(super) mod mega_indirect;
#[path = "shared_stream.rs"]
pub(super) mod shared_stream;

const PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 6.0,
    near: 0.1,
    far: 50.0,
};
const RED: [u8; 3] = [255, 0, 0];
const GREEN: [u8; 3] = [0, 255, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const OCCLUDER: Vec3 = Vec3::new(0.0, 0.0, -1.5);
const REAR_LEFT: Vec3 = Vec3::new(-0.24, 0.45, -17.0);
const REAR_RIGHT: Vec3 = Vec3::new(0.16, -0.40, -20.0);

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_compacts_frustum_and_hiz_per_instance_and_uploads_only_dirty_records() {
    let mut probe = Probe::new();
    assert_eq!(
        probe.gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let image = image_target(161, 129);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    spawn_quad(&mut world, Vec2::new(2.7, 3.2), OCCLUDER, RED);
    let outside = Vec3::new(80.0, 0.0, -2.0);
    let cyan = Vec3::new(2.8, 0.6, -4.0);
    let records = [
        (REAR_LEFT, Vec4::Y),
        (REAR_RIGHT, Vec4::Z),
        (cyan, Vec4::Y + Vec4::Z),
        (outside, Vec4::ONE),
    ]
    .map(|(position, color)| MultiMesh3dInstance {
        transform: Affine3A::from_translation(position),
        color: color.with_w(1.0),
        ..Default::default()
    });
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    world.get_resource_or_init::<Assets<MeshAsset>>().insert(
        handle,
        (*geometry::quad(Vec2::splat(0.45)).unwrap()).clone(),
    );
    let entity = world
        .spawn((
            MultiMesh3d::new(handle, MultiMesh3dInstances::new(records.to_vec()).unwrap()),
            unlit([255; 3]),
        ))
        .id();
    let view = spawn_view(&mut world, image);
    let turned = ExtractedView {
        mapping: PROJECTION
            .view_mapping(Mat4::from_rotation_y(0.16), view.viewport)
            .unwrap()
            .into(),
        ..view
    };
    propagate_scene(&mut world);
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let cpu = probe.render_pixels(&world, image, turned, &readback);
    assert_pixel(&cpu, turned, REAR_LEFT, GREEN);
    assert_pixel(&cpu, turned, REAR_RIGHT, BLUE);
    assert_pixel(&cpu, turned, cyan, [0, 255, 255]);
    assert_eq!(probe.stats(turned).cpu_fallback_draws, 2);

    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    for _ in 0..4 {
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
    }
    probe.assert_warm_indirect(view, 2);
    probe.assert_cull_counts(view, 2, 0, 2);
    let indirect = probe.render_pixels(&world, image, turned, &readback);
    assert_pixel_parity(
        &cpu,
        &indirect,
        "multi-mesh CPU and indirect after disocclusion",
    );
    capture_pixels(
        "multi-mesh-indirect",
        MsaaSamples::Off,
        image.extent(),
        &indirect,
    );
    probe.assert_cull_counts(turned, 4, 2, 2);

    world
        .get_mut::<MultiMesh3d>(entity)
        .unwrap()
        .instances
        .set_range(
            2,
            &[MultiMesh3dInstance {
                color: Vec4::new(1.0, 0.0, 1.0, 1.0),
                ..records[2]
            }],
        )
        .unwrap();
    let output = probe.render(&world, [(image, turned)]);
    assert_eq!(output.report.work.dirty_draw_slots, 1);
    assert_eq!(
        output.report.work.draw_data_uploaded_bytes as usize,
        size_of::<crate::gpu::instances::DrawAppearance>()
    );
    let pixels = probe.pixels(&readback, &output, image);
    assert_pixel(&pixels, turned, cyan, [255, 0, 255]);
    probe.finish(output);
    for _ in 0..4 {
        let output = probe.render(&world, [(image, turned)]);
        assert_eq!(output.report.work.created_buffer_calls, 0);
        assert_eq!(output.report.work.created_texture_calls, 0);
        assert_eq!(output.report.work.draw_data_uploaded_bytes, 0);
        probe.finish(output);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_opaque_and_masked_match_cpu_direct_at_1x_and_4x() {
    let mut probe = Probe::new();
    let image = image_target(129, 97);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    let front = Vec3::new(-1.25, 0.0, -3.75);
    spawn_quad(&mut world, Vec2::new(5.4, 3.6), Vec3::NEG_Z * 5.0, GREEN);
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.8, 1.7, 0.5)).unwrap()),
        Transform::from_translation(front),
        unlit(RED),
    ));
    let mask = unlit(BLUE)
        .with_alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
        .unwrap()
        .with_base_color_texture(half_mask(&mut world))
        .unwrap();
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(2.1, 2.0)).unwrap()),
        Transform::from_translation(Vec3::new(1.05, 0.0, -2.0)),
        mask,
    ));
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        world
            .get_mut::<Camera>(view.camera_entity)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
        let direct = probe.render_pixels(&world, image, view, &readback);
        capture_pixels("gpu-driven-parity-direct", samples, image.extent(), &direct);
        let stats = probe.stats(view);
        assert_eq!(stats.requested_mode, GpuDrivenMode::CpuDirect);
        assert_eq!(stats.active_mode, GpuDrivenMode::CpuDirect);
        assert_eq!(stats.eligible_indirect_draws, 0);
        assert!(!stats.hiz_pass1_active && !stats.hiz_pass2_active);
        assert_pixel(&direct, view, front, RED);
        assert_pixel(&direct, view, Vec3::new(0.5, 0.0, -2.0), GREEN);
        assert_pixel(&direct, view, Vec3::new(1.6, 0.0, -2.0), BLUE);
        assert_pixel(&direct, view, Vec3::new(3.5, 2.5, -5.0), [0; 3]);
        let partial_coverage = direct.iter().any(|pixel| (1..254).contains(&pixel[1]));
        assert_eq!(partial_coverage, samples == MsaaSamples::X4, "{samples:?}");

        world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
        let warmup = probe.render(&world, [(image, view)]);
        probe.finish(warmup);
        let indirect = probe.render_pixels(&world, image, view, &readback);
        capture_pixels(
            "gpu-driven-parity-indirect",
            samples,
            image.extent(),
            &indirect,
        );
        probe.assert_warm_indirect(view, 3);
        probe.assert_cull_counts(view, 3, 0, 0);
        assert_pixel_parity(
            &direct,
            &indirect,
            &format!("{samples:?} opaque and masked"),
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_hiz_recovers_disocclusions_and_reuses_gpu_allocations() {
    let mut probe = Probe::new();
    let image = image_target(161, 129);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    spawn_occlusion_scene(&mut world);
    let straight = spawn_view(&mut world, image);
    let turned = ExtractedView {
        mapping: PROJECTION
            .view_mapping(Mat4::from_rotation_y(0.16), straight.viewport)
            .unwrap()
            .into(),
        ..straight
    };
    propagate_scene(&mut world);

    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let reference = probe.render_pixels(&world, image, turned, &readback);
    capture_pixels(
        "gpu-driven-turn-direct",
        MsaaSamples::Off,
        image.extent(),
        &reference,
    );
    assert_pixel(&reference, turned, REAR_LEFT, GREEN);
    assert_pixel(&reference, turned, REAR_RIGHT, BLUE);

    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let warmup = probe.render(&world, [(image, straight)]);
    probe.finish(warmup);
    let hidden = probe.render_pixels(&world, image, straight, &readback);
    capture_pixels(
        "gpu-driven-occluded",
        MsaaSamples::Off,
        image.extent(),
        &hidden,
    );
    assert_pixel(&hidden, straight, REAR_LEFT, RED);
    assert_pixel(&hidden, straight, REAR_RIGHT, RED);
    probe.assert_warm_indirect(straight, 3);
    probe.assert_cull_counts(straight, 1, 0, 2);

    let revealed = probe.render_pixels(&world, image, turned, &readback);
    capture_pixels(
        "gpu-driven-turn-indirect",
        MsaaSamples::Off,
        image.extent(),
        &revealed,
    );
    assert_pixel_parity(&reference, &revealed, "first frame after turning");
    let resident = probe.assert_warm_indirect(turned, 3);
    probe.assert_cull_counts(turned, 3, 2, 2);

    let uploads = probe
        .driven()
        .view_static_uploads(turned.target, turned.id)
        .unwrap();
    for frame in 1..=8 {
        let output = probe.render(&world, [(image, turned)]);
        assert_eq!(
            output.report.work.created_buffer_calls, 0,
            "steady frame {frame}"
        );
        assert_eq!(
            output.report.work.created_texture_calls, 0,
            "steady frame {frame}"
        );
        probe.finish(output);
        assert_eq!(
            probe
                .driven()
                .view_static_uploads(turned.target, turned.id)
                .unwrap(),
            uploads
        );
        let stats = probe.assert_warm_indirect(turned, 3);
        assert_eq!(
            stats.pool_pages, resident.pool_pages,
            "steady frame {frame}"
        );
        assert_eq!(
            stats.pool_bytes, resident.pool_bytes,
            "steady frame {frame}"
        );
    }
    probe.assert_cull_counts(turned, 3, 0, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_hiz_preserves_first_pass_occlusion_across_origin_rebase() {
    assert_eq!(
        translated_cull(Vec3::ZERO),
        translated_cull(Vec3::splat(1_048_576.))
    );
    let mut probe = Probe::new();
    let image = image_target(161, 129);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    spawn_occlusion_scene(&mut world);
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let view = spawn_view(&mut world, image);
    let base = Vec3::X * 10_000.0;
    let far_view = ExtractedView {
        mapping: PROJECTION
            .view_mapping(Mat4::from_translation(base), view.viewport)
            .unwrap()
            .into(),
        ..view
    };
    let translate = |world: &mut World, delta: Vec3| {
        for mut pose in world.query::<&mut Transform>().iter_mut(world) {
            pose.translation += delta;
        }
        propagate_scene(world);
    };
    translate(&mut world, base);
    let warmup = probe.render(&world, [(image, far_view)]);
    probe.finish(warmup);
    let before = probe.render_pixels(&world, image, far_view, &readback);
    probe.assert_warm_indirect(far_view, 3);
    probe.assert_cull_counts(far_view, 1, 0, 2);

    translate(&mut world, -base);
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: base.as_dvec3().to_array(),
        generation: 1,
        last_delta: base,
    });
    let after = probe.render_pixels(&world, image, view, &readback);
    assert_pixel_parity(&before, &after, "same scene after rebasing");
    probe.assert_warm_indirect(view, 3);
    probe.assert_cull_counts(view, 1, 0, 2);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_hiz_isolates_main_and_secondary_rtt() {
    let mut probe = Probe::new();
    let main = image_target(161, 129);
    let secondary = image_target(161, 129);
    let readback = ImageReadback::new(&probe.gpu, main.extent());
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let occluder = spawn_occlusion_scene(&mut world);
    let main_view = spawn_view(&mut world, main);
    let secondary_view = spawn_view(&mut world, secondary);
    let occluder_layer = RenderLayers::layer(1);
    world.entity_mut(occluder).insert(occluder_layer);
    let layers = RenderLayers::DEFAULT.union(occluder_layer);
    world
        .get_mut::<Camera>(main_view.camera_entity)
        .unwrap()
        .render_layers = layers;
    let main_view = ExtractedView {
        view_layers: layers.mask(),
        ..main_view
    };
    propagate_scene(&mut world);

    let warmup = probe.render(&world, [(main, main_view), (secondary, secondary_view)]);
    probe.finish(warmup);
    let output = probe.render(&world, [(secondary, secondary_view), (main, main_view)]);
    let main_pixels = probe.pixels(&readback, &output, main);
    let secondary_pixels = probe.pixels(&readback, &output, secondary);
    capture_pixels(
        "gpu-driven-main",
        MsaaSamples::Off,
        main.extent(),
        &main_pixels,
    );
    capture_pixels(
        "gpu-driven-secondary-rtt",
        MsaaSamples::Off,
        secondary.extent(),
        &secondary_pixels,
    );
    assert_pixel(&main_pixels, main_view, REAR_LEFT, RED);
    assert_pixel(&main_pixels, main_view, REAR_RIGHT, RED);
    assert_pixel(&secondary_pixels, secondary_view, REAR_LEFT, GREEN);
    assert_pixel(&secondary_pixels, secondary_view, REAR_RIGHT, BLUE);
    assert_pixel(&secondary_pixels, secondary_view, OCCLUDER, [0; 3]);
    probe.assert_warm_indirect(main_view, 3);
    probe.assert_cull_counts(main_view, 1, 0, 2);
    probe.assert_warm_indirect(secondary_view, 2);
    probe.assert_cull_counts(secondary_view, 2, 0, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_one_shot_rtt_leases_bound_view_residency() {
    let mut probe = Probe::new();
    let mut world = World::new();
    spawn_quad(&mut world, Vec2::ONE, Vec3::NEG_Z * 3.0, RED);
    let first = image_target(8, 8);
    let view = spawn_view(&mut world, first);
    propagate_scene(&mut world);
    for index in 0..nara_render_core::gpu::RenderPassRegistry::MAX_RETAINED_IMAGE_OUTPUTS + 5 {
        let image = if index == 0 {
            first
        } else {
            image_target(8, 8)
        };
        let mut lease = None;
        for (offset, id) in [view.id, RenderViewId::try_acquire().unwrap()]
            .into_iter()
            .enumerate()
        {
            let mut views = ExtractedViews::default();
            views.push(ExtractedView {
                id,
                target: RenderTarget::Image(image.image()),
                ..view
            });
            let packet = build_image_render_frame_packet(
                probe.generation,
                (2 * index + offset) as u64,
                &views,
                image,
            )
            .unwrap()
            .unwrap();
            let (output, report) = probe
                .renderer
                .render_to_image(&world, &RenderInput::capture(&world, packet))
                .unwrap();
            wait_for_submission(&probe.gpu, report.submission);
            assert!(
                probe
                    .driven()
                    .cull_buffers(RenderTarget::Image(image.image()), id)
                    .is_some()
            );
            drop(lease.replace(output));
        }
    }
    assert_eq!(
        probe.driven().view_count(),
        nara_render_core::gpu::RenderPassRegistry::MAX_RETAINED_IMAGE_OUTPUTS
    );
    assert!(!probe.driven().has_view(view.target, view.id));
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_dynamic_lighting_updates_shadow_plan_and_image_order_in_both_directions() {
    #[derive(nara_ecs::Resource)]
    struct LightingEnabled(bool);

    #[derive(Default)]
    struct Receiver(bool);

    impl RenderFeature3d for Receiver {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor {
                flags: FeatureFlags::SCENE_LIGHTING,
                ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
            }
        }

        fn extract(&mut self, world: &World, _: &[&nara_render_core::RenderFramePacket]) {
            self.0 = world.resource::<LightingEnabled>().0;
        }

        fn is_active_for_view(&self, _: &ExtractedView) -> bool {
            self.0
        }
    }

    let mut probe = Probe::new();
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .register_feature(Receiver::default());
    let mut world = World::new();
    let image = image_target(32, 32);
    let mask = image_target(8, 8);
    let mut views = ExtractedViews::default();
    views.push(spawn_view(&mut world, image));
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        Transform::from_translation(Vec3::new(5., 0., -4.)),
        unlit([255; 3])
            .with_alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
            .unwrap()
            .base_color_texture(nara_asset::TextureRef::render_target(mask.image())),
    ));
    world.spawn((
        SpotLight {
            shadows_enabled: true,
            range: 12.,
            ..Default::default()
        },
        Transform::from_translation(Vec3::X * 5.),
    ));
    propagate_scene(&mut world);
    let target = RenderFrameTarget::Image(image);
    let mut observed = Vec::new();
    for (index, enabled) in [false, true, false].into_iter().enumerate() {
        world.insert_resource(LightingEnabled(enabled));
        let mut builder = RenderFrameBuilder::new(probe.generation, index as u64, &views);
        builder.add_image(image);
        builder.add_image(mask);
        let output = probe
            .renderer
            .render_frame(&world, &builder.build().unwrap(), &[])
            .unwrap();
        let packet = output.report.presented_packet(target).unwrap();
        let shadowed = output
            .report
            .pass_ids(target)
            .iter()
            .any(|pass| pass.0 == "3d.shadow_atlas");
        observed.push((
            shadowed,
            packet.image_inputs().to_vec(),
            output.images[0].0.image(),
        ));
        probe.finish(output);
    }
    assert_eq!(
        observed,
        [
            (false, vec![], image.image()),
            (true, vec![mask.image()], mask.image()),
            (false, vec![], image.image()),
        ]
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_off_frustum_pbr_does_not_create_rtt_shadow_feedback() {
    let mut probe = Probe::new();
    for mode in [GpuDrivenMode::Auto, GpuDrivenMode::Indirect] {
        for (visible, x, transmission, cycle) in [
            (false, 5., false, false),
            (true, 5., false, true),
            (true, 12., false, false),
            (true, 5., true, true),
        ] {
            let image = image_target(32, 32);
            let mut world = World::new();
            let view = spawn_view(&mut world, image);
            world.insert_resource(GpuDrivenConfig::new(mode));
            let offscreen = Vec3::new(x, 0., -3.);
            world.spawn((
                Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
                Transform::from_translation(if visible { Vec3::NEG_Z * 3. } else { offscreen }),
                StandardMaterial::default(),
            ));
            let caster = if transmission {
                StandardMaterial::default().transmission(0.75)
            } else {
                unlit([255; 3])
                    .with_alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
                    .unwrap()
            };
            world.spawn((
                Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
                Transform::from_translation(offscreen - Vec3::Z),
                caster.base_color_texture(nara_asset::TextureRef::render_target(image.image())),
            ));
            world.spawn((
                SpotLight {
                    shadows_enabled: true,
                    range: 12.,
                    ..Default::default()
                },
                Transform::from_translation(Vec3::X * x),
            ));
            propagate_scene(&mut world);
            if cycle {
                let mut views = ExtractedViews::default();
                views.push(view);
                let packet = build_image_render_frame_packet(probe.generation, 3, &views, image)
                    .unwrap()
                    .unwrap();
                let error = probe
                    .renderer
                    .render_to_image(&world, &RenderInput::capture(&world, packet))
                    .err();
                assert!(
                    matches!(
                        error,
                        Some(WgpuRenderError::Frame(
                            RenderFramePacketError::TargetCycle { .. }
                        ))
                    ),
                    "{mode:?}, x={x}, transmission={transmission}, got {error:?}"
                );
            } else {
                let output = probe.render(&world, [(image, view)]);
                assert_eq!(output.images.len(), 1);
                if !visible {
                    probe.assert_cull_counts(view, 0, 0, 0);
                }
                probe.finish(output);
                assert_eq!(probe.stats(view).eligible_indirect_draws, 1);
            }
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_compacts_shared_instances_and_preserves_coplanar_batch_order() {
    let mut probe = Probe::new();
    let image = image_target(64, 64);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    let view = spawn_view(&mut world, image);
    let quad = geometry::quad(Vec2::splat(1.65)).unwrap();
    let mesh = Mesh3d::from_mesh(Arc::new(
        MeshAsset::from_streams(
            quad.positions().to_vec(),
            Indices::U16(quad.indices().iter().map(|index| index as u16).collect()),
            quad.attributes().clone(),
            MeshTopology::TriangleList,
            vec![
                SubMeshRange {
                    first_index: 0,
                    index_count: 3,
                },
                SubMeshRange {
                    first_index: 3,
                    index_count: 3,
                },
            ],
        )
        .unwrap(),
    ));
    spawn_quad(&mut world, Vec2::splat(1.3), Vec3::NEG_Z * 8.0, BLUE);
    let red = unlit(RED);
    world.spawn((
        mesh.clone(),
        Transform::from_translation(Vec3::new(0.6, 0.0, -8.0)),
        red.clone(),
    ));
    world.spawn((
        mesh.clone(),
        Transform::from_translation(Vec3::new(4.0, 0.0, -1.0)),
        red.clone(),
    ));
    for _ in 0..69 {
        world.spawn((
            mesh.clone(),
            Transform::from_translation(Vec3::new(1.6, 0.0, -8.0)),
            red.clone(),
        ));
    }
    propagate_scene(&mut world);
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let direct = probe.render_pixels(&world, image, view, &readback);
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Auto));
    let output = probe.render(&world, [(image, view)]);
    let indirect = probe.pixels(&readback, &output, image);
    assert_pixel_parity(
        &direct,
        &indirect,
        "coplanar batches with a closer off-frustum peer",
    );
    capture_pixels(
        "gpu-driven-coplanar",
        MsaaSamples::Off,
        image.extent(),
        &indirect,
    );
    assert_eq!(probe.stats(view).eligible_indirect_draws, 3);
    probe.assert_cull_counts(view, 141, 0, 0);
    let native = probe
        .gpu
        .device()
        .features()
        .contains(wgpu::Features::MULTI_DRAW_INDIRECT_COUNT)
        && nara_render_core::gpu::supports_safe_multi_draw_indirect_count(
            &probe.gpu.adapter().get_info(),
        );
    let stats = probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .view_submission_stats(view.target, view.id)
        .unwrap();
    // Shared MDI merges the singleton and two-submesh batch in both passes.
    let merged = native && probe.driven().shared_first_instance;
    assert_eq!(stats.native_mdi_calls, if native { 2 } else { 0 });
    assert_eq!(
        stats.indirect_draw_calls,
        if merged {
            0
        } else if native {
            2
        } else {
            6
        }
    );
    assert_eq!(stats.direct_draw_calls, 0);
    assert_eq!(
        output.report.draw_calls(RenderFrameTarget::Image(image)),
        stats.indirect_draw_calls + stats.native_mdi_calls
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_zero_count_multi_submesh_does_not_suppress_subsequent_indirect_draws() {
    let mut probe = Probe::new();
    let image = image_target(64, 64);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    let view = spawn_view(&mut world, image);
    let quad = geometry::quad(Vec2::splat(0.2)).unwrap();
    let multi_submesh = Mesh3d::from_mesh(Arc::new(
        MeshAsset::from_streams(
            quad.positions().to_vec(),
            Indices::U16(quad.indices().iter().map(|index| index as u16).collect()),
            quad.attributes().clone(),
            MeshTopology::TriangleList,
            vec![
                SubMeshRange {
                    first_index: 0,
                    index_count: 3,
                },
                SubMeshRange {
                    first_index: 3,
                    index_count: 3,
                },
            ],
        )
        .unwrap(),
    ));
    // Off-frustum 2-submesh batch spawns before the visible quad and compacts to 0 instances.
    world.spawn((
        multi_submesh,
        Transform::from_translation(Vec3::new(5.0, 0.0, -3.0)),
        unlit(RED),
    ));
    spawn_quad(&mut world, Vec2::splat(2.0), Vec3::NEG_Z * 5.0, GREEN);
    propagate_scene(&mut world);
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let direct = probe.render_pixels(&world, image, view, &readback);
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Auto));
    let indirect = probe.render_pixels(&world, image, view, &readback);
    assert!(
        indirect.iter().any(|&px| px[1] > 200 && px[0] < 20),
        "visible subsequent indirect batch must not be suppressed by an earlier zero-count draw"
    );
    assert_pixel_parity(
        &direct,
        &indirect,
        "zero-count multi-submesh indirect batch preceding a visible indirect batch",
    );
    probe.assert_cull_counts(view, 1, 0, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_driven_hiz_seed_groups_reuse_alternating_depth_attachments() {
    let mut probe = Probe::new();
    let (a, b) = (image_target(24, 24), image_target(24, 24));
    let mut world = World::new();
    spawn_quad(&mut world, Vec2::ONE, Vec3::NEG_Z * 3.0, RED);
    let views = [spawn_view(&mut world, a), spawn_view(&mut world, b)];
    propagate_scene(&mut world);
    let bindings = |probe: &mut Probe| {
        views.map(|view| {
            probe
                .driven()
                .view_pyramid_seed_bind_groups(view.target, view.id)
                .unwrap()
        })
    };
    let mut render = |probe: &mut Probe, frame| {
        let modes = [MsaaSamples::Off, MsaaSamples::X4];
        for (index, view) in views.iter().enumerate() {
            world
                .get_mut::<Camera>(view.camera_entity)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = modes[(index + frame) % 2];
        }
        let output = probe.render(&world, [(a, views[0]), (b, views[1])]);
        probe.finish(output);
    };
    render(&mut probe, 0);
    render(&mut probe, 1);
    let warm = bindings(&mut probe);
    assert_eq!(warm, [2, 2]);
    for frame in 2..10 {
        render(&mut probe, frame);
        assert_eq!(bindings(&mut probe), warm);
    }
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn indirect_shadow_culling_matches_direct_for_csm_atlas_and_multimesh_lods() {
    let mut probe = Probe::new();
    let image = image_target(128, 128);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        local_shadow_resolution: 512,
        shadow_distance: 25.0,
        ..Default::default()
    });
    let matte = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::from_srgb_u8(220, 220, 220, 255),
            roughness: 0.9,
            ..Default::default()
        })
        .unwrap(),
    ));
    // Receiver wall lit by both directional CSM and spotlight local atlas.
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(9.0)).unwrap()),
        Transform::from_translation(Vec3::new(0.0, 0.0, -10.0)),
        matte.clone(),
    ));
    // Single opaque caster.
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.7)).unwrap()),
        Transform::from_translation(Vec3::new(-1.6, 0.1, -6.5)),
        matte.clone(),
    ));
    // 3-LOD MultiMesh3d with near (LOD 0) and far (LOD 1) instances casting shadows.
    let instances = MultiMesh3dInstances::new(vec![
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(0.0, 0.1, -4.5)),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(1.5, -0.2, -8.2)),
            ..Default::default()
        },
    ])
    .unwrap();
    let mut multi = MultiMesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.6)).unwrap(), instances);
    multi.lods = vec![
        MultiMeshLod3d {
            mesh: geometry::cuboid(Vec3::new(0.45, 0.95, 0.45))
                .unwrap()
                .into(),
            min_distance: 6.5,
            max_screen_fraction: None,
        },
        MultiMeshLod3d {
            mesh: geometry::cuboid(Vec3::splat(0.4)).unwrap().into(),
            min_distance: 14.0,
            max_screen_fraction: None,
        },
    ];
    world.spawn((multi, matte));
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.0,
            shadows_enabled: true,
        },
        Transform {
            rotation: Quat::from_rotation_x(-0.18) * Quat::from_rotation_y(0.14),
            ..Default::default()
        },
    ));
    world.spawn((
        SpotLight {
            color: Color::from_srgb_u8(255, 220, 180, 255),
            intensity: 600.0,
            range: 20.0,
            inner_angle: 0.35,
            outer_angle: 0.7,
            shadows_enabled: true,
        },
        Transform::from_translation(Vec3::new(1.4, 0.6, -2.5)),
    ));
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    // Compare direct shadow pass vs GPU indirect shadow pass (same indirect main-view LOD path).
    world
        .insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect).with_shadow_indirect(false));
    let direct_shadow = probe.render_pixels(&world, image, view, &readback);
    assert!(
        direct_shadow.iter().any(|&px| px[0] > 80) && direct_shadow.iter().any(|&px| px[0] < 30),
        "test scene must contain both lit and shadowed pixels"
    );

    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect).with_shadow_indirect(true));
    for _ in 0..3 {
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
    }
    let steady = probe.render(&world, [(image, view)]);
    assert_eq!(steady.report.work.created_buffer_calls, 0);
    assert_eq!(steady.report.work.created_other_bind_group_calls, 0);
    assert_eq!(steady.report.work.created_pipeline_calls, 0);
    let indirect_shadow = probe.pixels(&readback, &steady, image);
    let (has_csm, has_atlas) = probe.driven().view_has_shadow_buffers(view.target, view.id);
    assert!(has_csm, "CSM pass must execute GPU indirect shadow culling");
    assert!(
        has_atlas,
        "Local Shadow Atlas pass must execute GPU indirect shadow culling"
    );
    assert_pixel_parity(
        &direct_shadow,
        &indirect_shadow,
        "GPU indirect shadow culling vs CPU direct shadow pass (CSM + Local Atlas + 3-LOD MultiMesh)",
    );
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn small_feature_and_shadow_texel_culling_match_between_cpu_direct_and_indirect() {
    let mut probe = Probe::new();
    let image = image_target(128, 128);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 25.0,
        ..Default::default()
    });
    let matte = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::from_srgb_u8(210, 210, 210, 255),
            roughness: 0.9,
            ..Default::default()
        })
        .unwrap(),
    ));
    // Receiver plane on the left half; dark background on the right where tiny green quad sits.
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::new(3.6, 5.0)).unwrap()),
        Transform::from_translation(Vec3::new(-1.1, 0.0, -10.0)),
        matte.clone(),
    ));
    // Large caster (~1.0 world => >20px screen & >16 shadow texels): must survive culling.
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.9)).unwrap()),
        Transform::from_translation(Vec3::new(-1.2, 0.0, -5.0)),
        matte,
    ));
    // Tiny green unlit quad (0.12 world => ~3.6px projected diameter on 128px / 6.0 ortho):
    // visible at threshold=0.0, culled at min_screen_pixels=18.0!
    let tiny_pos = Vec3::new(1.8, 0.0, -4.0);
    spawn_quad(&mut world, Vec2::splat(0.12), tiny_pos, GREEN);
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.0,
            shadows_enabled: true,
        },
        Transform {
            rotation: Quat::from_rotation_x(-0.15) * Quat::from_rotation_y(0.12),
            ..Default::default()
        },
    ));
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    // Baseline: small-feature culling disabled -> tiny green quad is visible.
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let unculled = probe.render_pixels(&world, image, view, &readback);
    assert_pixel(&unculled, view, tiny_pos, GREEN);

    // Threshold enabled: tiny quad culled in BOTH CpuDirect and Indirect, matching pixel-for-pixel.
    let culled_cpu_cfg = GpuDrivenConfig::new(GpuDrivenMode::CpuDirect)
        .with_min_screen_pixels(18.0)
        .with_shadow_min_texels(12.0);
    world.insert_resource(culled_cpu_cfg);
    let culled_cpu = probe.render_pixels(&world, image, view, &readback);
    assert_pixel(&culled_cpu, view, tiny_pos, [0, 0, 0]);

    let culled_gpu_cfg = GpuDrivenConfig::new(GpuDrivenMode::Indirect)
        .with_min_screen_pixels(18.0)
        .with_shadow_min_texels(12.0)
        .with_shadow_indirect(true);
    world.insert_resource(culled_gpu_cfg);
    for _ in 0..3 {
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
    }
    let culled_gpu = probe.render_pixels(&world, image, view, &readback);
    assert_pixel(&culled_gpu, view, tiny_pos, [0, 0, 0]);
    assert_pixel_parity(
        &culled_cpu,
        &culled_gpu,
        "small-feature + shadow-texel culling parity between CpuDirect and Indirect",
    );
}

fn shared_gpu(backends: Option<wgpu::Backends>) -> GpuContext {
    static DEFAULT: std::sync::OnceLock<GpuContext> = std::sync::OnceLock::new();
    let open = || {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        if let Some(backends) = backends {
            descriptor.backends = backends;
        }
        GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap()
    };
    if backends.is_some() {
        open()
    } else {
        DEFAULT.get_or_init(open).clone()
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn solid_cubes_preserve_per_instance_colors_and_submission_counts() {
    let mut probe = Probe::with_gpu(shared_gpu(None));
    let caps = probe.gpu.capabilities().material_submission;
    eprintln!("{caps:?}");
    if nara_render_core::gpu::GpuEnvConfig::from_env()
        .unwrap()
        .force_tier1
    {
        assert!(
            !caps.supports_bindless_materials()
                && !caps.supports_shared_indirect_stream()
                && !caps.supports_native_mdi_count()
        );
    }
    let image = image_target(256, 256);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mesh = Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.56)).unwrap());
    for mixed in [false, true] {
        let mut world = World::new();
        let view = spawn_view(&mut world, image);
        let mut samples = Vec::new();
        for i in 0..64u8 {
            let point = Vec3::new(f32::from(i % 8) - 3.5, f32::from(i / 8) - 3.5, -6.) * 0.75;
            let color = [24 + 30 * (i % 8), 24 + 30 * (i / 8), 224 - i * 3];
            let material = StandardMaterial::from_asset(
                Material3dAsset::new(Material3dDescriptor {
                    base_color: Color::from_srgb_u8(color[0], color[1], color[2], 255),
                    // A positive height scale selects FullPbr even for exact unlit color readback.
                    height_scale: if mixed && i % 2 == 1 { 0.01 } else { 0.0 },
                    shading_model: ShadingModel3d::Unlit,
                    ..Default::default()
                })
                .unwrap(),
            );
            world.spawn((mesh.clone(), Transform::from_translation(point), material));
            samples.push((point, color));
        }
        propagate_scene(&mut world);
        // The first indirect frame has no Hi-Z history. The next frame also replays depth recovery.
        for (mode, warm) in [
            (GpuDrivenMode::CpuDirect, false),
            (GpuDrivenMode::Indirect, false),
            (GpuDrivenMode::Indirect, true),
        ] {
            world.insert_resource(GpuDrivenConfig::new(mode));
            let pixels = probe.render_pixels(&world, image, view, &readback);
            capture_pixels(
                if mixed { "solid-mixed" } else { "solid-lean" },
                MsaaSamples::Off,
                image.extent(),
                &pixels,
            );
            let pass = probe
                .renderer
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap();
            let stats = pass.view_submission_stats(view.target, view.id).unwrap();
            let driven = pass.gpu_driven_stats(view.target, view.id).unwrap();
            let active = driven.active_mode;
            eprintln!("mixed={mixed} {active:?} {stats:?}");
            let batches = if mixed { 2 } else { 1 };
            assert_eq!(stats.draw_batches, batches);
            assert_eq!(stats.material_group_binds, batches);
            let mdi = active == GpuDrivenMode::Indirect
                && pass.driven.multi_draw
                && pass.driven.shared_first_instance;
            let passes = 2 + usize::from(driven.hiz_pass2_active);
            assert_eq!(
                stats.native_mdi_calls,
                if mdi { passes * batches } else { 0 }
            );
            assert_eq!(
                stats.mesh_page_binds,
                if active == GpuDrivenMode::Indirect {
                    passes
                } else {
                    2 * batches
                }
            );
            assert!(stats.pipeline_binds >= passes && stats.pipeline_binds <= passes * batches);
            assert_eq!(
                stats.surface_upload_bytes,
                64 * size_of::<nara_render_data_3d::surface_packing::SurfaceData>() as u64
            );
            if active == GpuDrivenMode::Indirect {
                assert_eq!(driven.hiz_pass2_active, warm);
                assert_eq!(
                    stats.indirect_draw_calls,
                    if mdi { 0 } else { passes * batches }
                );
                assert_eq!(stats.direct_draw_calls, 0);
            } else {
                assert_eq!(stats.direct_draw_calls, 2 * batches);
                assert_eq!(stats.indirect_draw_calls, 0);
            }
            for &(point, color) in &samples {
                let p = view.world_to_viewport_3d(point).unwrap();
                let actual = pixels[p.y as usize * 256 + p.x as usize];
                assert!(
                    actual[..3]
                        .iter()
                        .zip(color)
                        .all(|(&a, b)| a.abs_diff(b) <= 1),
                    "{point:?}: {actual:?} expected {color:?}"
                );
            }
        }
    }
}

fn image_target(width: u32, height: u32) -> RenderImagePacket {
    RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(width, height).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled)
}

fn spawn_view(world: &mut World, image: RenderImagePacket) -> ExtractedView {
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let target = RenderTarget::Image(image.image());
    let camera = world
        .spawn(Camera {
            target,
            projection: PROJECTION,
            ..Camera::pbr_3d()
        })
        .id();
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        target,
        viewport,
        PROJECTION.view_mapping(Mat4::IDENTITY, viewport).unwrap(),
        0,
        Some(Color::BLACK),
    )
}

fn propagate_scene(world: &mut World) {
    register_spatial(world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(world);
}

fn spawn_occlusion_scene(world: &mut World) -> Entity {
    let occluder = spawn_quad(world, Vec2::new(2.7, 3.2), OCCLUDER, RED);
    spawn_quad(world, Vec2::new(0.40, 0.50), REAR_LEFT, GREEN);
    spawn_quad(world, Vec2::new(0.35, 0.45), REAR_RIGHT, BLUE);
    occluder
}

fn spawn_quad(world: &mut World, size: Vec2, position: Vec3, color: [u8; 3]) -> Entity {
    world
        .spawn((
            Mesh3d::from_mesh(geometry::quad(size).unwrap()),
            Transform::from_translation(position),
            unlit(color),
        ))
        .id()
}

fn unlit([red, green, blue]: [u8; 3]) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::from_srgb_u8(red, green, blue, 255),
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        })
        .unwrap(),
    ))
}

fn half_mask(world: &mut World) -> TextureBinding3d {
    let image = AssetProductRef::from_bytes([0x5a; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(image)
        .unwrap();
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255, 255, 255, 0, 255, 255, 255, 255],
        )
        .unwrap(),
    );
    TextureBinding3d {
        texture: image.into(),
        sampler: SamplerDescriptor::NEAREST_CLAMP,
        uv_set: TextureUvSet::Uv0,
        uv_transform: UvTransform2d::IDENTITY,
    }
}

#[track_caller]
fn assert_pixel(pixels: &[[u8; 4]], view: ExtractedView, point: Vec3, [red, green, blue]: [u8; 3]) {
    let projected = view.world_to_viewport_3d(point).unwrap();
    let extent = view.viewport.extent();
    assert!(
        (0.0..extent.width as f32).contains(&projected.x)
            && (0.0..extent.height as f32).contains(&projected.y)
            && (0.0..=1.0).contains(&projected.z),
        "{point:?} projects outside the view: {projected:?}"
    );
    let index = (projected.y as u32 * extent.width + projected.x as u32) as usize;
    assert_eq!(pixels[index], [red, green, blue, 255], "at {point:?}");
}

#[track_caller]
fn assert_pixel_parity(direct: &[[u8; 4]], indirect: &[[u8; 4]], label: &str) {
    assert_eq!(direct.len(), indirect.len(), "{label}");
    for (index, (direct, indirect)) in direct.iter().zip(indirect).enumerate() {
        assert!(
            direct
                .iter()
                .zip(indirect)
                .all(|(expected, actual)| expected.abs_diff(*actual) <= 1),
            "{label}: pixel {index}: CPU direct {direct:?}, indirect {indirect:?}"
        );
    }
}

struct Probe {
    gpu: GpuContext,
    renderer: Renderer,
    generation: RenderFrameSourceGeneration,
    frame: u64,
}

struct CullReadback {
    final_args: Vec<DrawIndexedIndirectArgs>,
    recover_args: Vec<DrawIndexedIndirectArgs>,
    main_slots: Vec<[u32; 4]>,
    recover_slots: Vec<[u32; 4]>,
    lod_history: Vec<u32>,
}

impl Probe {
    fn new() -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        Self::with_gpu(gpu)
    }

    fn with_gpu(gpu: GpuContext) -> Self {
        let adapter = gpu.adapter().get_info();
        println!(
            "GPU-driven 3D readback on {:?} ({})",
            adapter.backend, adapter.name
        );
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(
                nara_render_core::ViewPipelineId::RENDER_3D,
                Gpu3dPass::default(),
            )
            .unwrap();
        Self {
            gpu,
            renderer,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
        }
    }

    fn render<const TARGETS: usize>(
        &mut self,
        world: &World,
        targets: [(RenderImagePacket, ExtractedView); TARGETS],
    ) -> RenderFrameOutput {
        self.frame += 1;
        let mut views = ExtractedViews::default();
        for &(_, view) in &targets {
            views.push(view);
        }
        if let Some(origin) = world.get_resource::<WorldOriginOffset3d>() {
            views.set_world_origin_offset(origin.accumulated_offset);
        }
        let mut builder = RenderFrameBuilder::new(self.generation, self.frame, &views);
        for (image, _) in targets {
            builder.add_image(image);
        }
        self.renderer
            .render_frame(world, &builder.build().unwrap(), &[])
            .unwrap()
    }

    fn finish(&mut self, output: RenderFrameOutput) {
        drop(output.images);
        wait_for_submission(&self.gpu, output.report.submission);
        self.renderer.check_errors().unwrap();
    }

    fn render_pixels(
        &mut self,
        world: &World,
        image: RenderImagePacket,
        view: ExtractedView,
        readback: &ImageReadback,
    ) -> Vec<[u8; 4]> {
        let output = self.render(world, [(image, view)]);
        self.pixels(readback, &output, image)
    }

    fn pixels(
        &mut self,
        readback: &ImageReadback,
        output: &RenderFrameOutput,
        image: RenderImagePacket,
    ) -> Vec<[u8; 4]> {
        let (_, rendered) = output
            .images
            .iter()
            .find(|(packet, _)| *packet == image)
            .expect("rendered image target");
        let pixels = readback.read(&self.gpu, rendered);
        self.renderer.check_errors().unwrap();
        pixels
    }

    fn driven(&mut self) -> &super::GpuDriven {
        &self
            .renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .driven
    }

    fn stats(&mut self, view: ExtractedView) -> GpuDrivenStats {
        self.renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .gpu_driven_stats(view.target, view.id)
            .expect("view has GPU-driven stats")
    }

    #[track_caller]
    fn assert_warm_indirect(&mut self, view: ExtractedView, eligible: usize) -> GpuDrivenStats {
        let stats = self.stats(view);
        assert_eq!(stats.requested_mode, GpuDrivenMode::Indirect);
        assert_eq!(stats.active_mode, GpuDrivenMode::Indirect);
        assert_eq!(stats.eligible_indirect_draws, eligible);
        assert_eq!(stats.cpu_fallback_draws, 0);
        assert!(stats.hiz_pass1_active && stats.hiz_pass2_active);
        assert!(stats.pool_pages > 0 && stats.pool_bytes > 0);
        stats
    }

    fn readback_cull_state(&mut self, view: ExtractedView) -> CullReadback {
        let buffers = self
            .renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .driven
            .cull_slot_buffers(view.target, view.id)
            .expect("view has culling buffers");
        let args_bytes = 2 * buffers.args_per_region * size_of::<DrawIndexedIndirectArgs>();
        let flags_bytes = buffers.instance_count * size_of::<u32>();
        let slots_bytes = 2 * buffers.slot_stride * size_of::<[u32; 4]>();
        let history_bytes = buffers.instance_count * size_of::<u32>();
        let total = args_bytes + flags_bytes + slots_bytes + history_bytes;
        let readback = self.gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_3d_cull_lod_test_readback"),
            size: total as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .gpu
            .device()
            .create_command_encoder(&Default::default());
        let mut offset = 0u64;
        encoder.copy_buffer_to_buffer(buffers.args, 0, &readback, offset, args_bytes as u64);
        offset += args_bytes as u64;
        encoder.copy_buffer_to_buffer(buffers.flags, 0, &readback, offset, flags_bytes as u64);
        offset += flags_bytes as u64;
        encoder.copy_buffer_to_buffer(buffers.slots, 0, &readback, offset, slots_bytes as u64);
        offset += slots_bytes as u64;
        encoder.copy_buffer_to_buffer(
            buffers.lod_history,
            0,
            &readback,
            offset,
            history_bytes as u64,
        );
        let submission = self.gpu.queue().submit([encoder.finish()]);
        let (mapped, received) = mpsc::channel();
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap()
        });
        wait_for_submission(&self.gpu, submission);
        received
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        let data = slice.get_mapped_range().unwrap();
        let (args_raw, rest) = data.split_at(args_bytes);
        let (_flags_raw, rest) = rest.split_at(flags_bytes);
        let (slots_raw, history_raw) = rest.split_at(slots_bytes);
        let all_args = bytemuck::cast_slice::<u8, DrawIndexedIndirectArgs>(args_raw);
        let (final_args, recover_args) = all_args.split_at(buffers.args_per_region);
        let all_slots = bytemuck::cast_slice::<u8, [u32; 4]>(slots_raw);
        let (main_slots, recover_slots) = all_slots.split_at(buffers.slot_stride);
        let result = CullReadback {
            final_args: final_args.to_vec(),
            recover_args: recover_args.to_vec(),
            main_slots: main_slots.to_vec(),
            recover_slots: recover_slots.to_vec(),
            lod_history: bytemuck::cast_slice::<u8, u32>(history_raw).to_vec(),
        };
        drop(data);
        readback.unmap();
        self.renderer.check_errors().unwrap();
        result
    }

    #[track_caller]
    fn assert_cull_counts(
        &mut self,
        view: ExtractedView,
        visible: usize,
        disoccluded: usize,
        occluded_in_pass1: usize,
    ) -> Vec<u32> {
        let shared = self.driven().shared_first_instance;
        let super::CullSlotBuffers {
            args,
            flags,
            args_per_region,
            slot_stride,
            instance_count: candidates,
            ..
        } = self
            .renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .driven
            .cull_slot_buffers(view.target, view.id)
            .expect("view has culling buffers");
        let args_bytes = 2 * args_per_region * size_of::<DrawIndexedIndirectArgs>();
        let flags_bytes = candidates * size_of::<u32>();
        let readback = self.gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_3d_cull_test_readback"),
            size: (args_bytes + flags_bytes) as u64,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .gpu
            .device()
            .create_command_encoder(&Default::default());
        encoder.copy_buffer_to_buffer(args, 0, &readback, 0, args_bytes as u64);
        encoder.copy_buffer_to_buffer(flags, 0, &readback, args_bytes as u64, flags_bytes as u64);
        let submission = self.gpu.queue().submit([encoder.finish()]);
        let (mapped, received) = mpsc::channel();
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap()
        });
        wait_for_submission(&self.gpu, submission);
        received
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();

        let data = slice.get_mapped_range().unwrap();
        let (args, flags) = data.split_at(args_bytes);
        let args = bytemuck::cast_slice::<u8, DrawIndexedIndirectArgs>(args);
        let (final_args, new_args) = args.split_at(args_per_region);
        let visible_count = |region: &[DrawIndexedIndirectArgs]| {
            region
                .iter()
                .map(|args| args.instance_count as usize)
                .sum::<usize>()
        };
        for (main, recover) in final_args.iter().zip(new_args) {
            if shared {
                assert!((main.first_instance as usize) < slot_stride);
                assert_eq!(
                    recover.first_instance,
                    main.first_instance + slot_stride as u32
                );
            } else {
                assert_eq!(
                    (main.first_instance, recover.first_instance),
                    (0, 0),
                    "{view:?}"
                );
            }
        }
        let flagged = bytemuck::cast_slice::<u8, u32>(flags)
            .iter()
            .filter(|&&flag| flag & 1 != 0)
            .count();
        assert_eq!(
            visible_count(final_args),
            visible,
            "{view:?}: final visibility"
        );
        assert_eq!(
            visible_count(new_args),
            disoccluded,
            "{view:?}: recovered in pass 2"
        );
        assert_eq!(flagged, occluded_in_pass1, "{view:?}: occluded in pass 1");
        let flags = bytemuck::cast_slice(flags).to_vec();
        drop(data);
        readback.unmap();
        self.renderer.check_errors().unwrap();
        flags
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mesh_pool_tracks_world_budget_and_restores_indirect_draws() {
    use nara_render_core::gpu::RenderMemoryBudget;
    let mut probe = Probe::new();
    let image = image_target(161, 129);
    let mut world = World::new();
    spawn_occlusion_scene(&mut world);
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let reference = probe.render_pixels(&world, image, view, &readback);
    assert!(probe.driven().pool.stats().0 > 0);
    world.insert_resource(RenderMemoryBudget {
        mesh_pool_max_bytes: Some(0),
        ..Default::default()
    });
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let cpu = probe.render_pixels(&world, image, view, &readback);
    assert_eq!(probe.driven().pool.stats(), (0, 0));
    assert_pixel_parity(&reference, &cpu, "CPU direct after disabling the pool");
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let direct = probe.render_pixels(&world, image, view, &readback);
    assert_eq!(probe.driven().pool.stats(), (0, 0));
    assert_pixel_parity(&reference, &direct, "pool disabled");
    world.remove_resource::<RenderMemoryBudget>();
    let restored = probe.render_pixels(&world, image, view, &readback);
    assert!(probe.driven().pool.stats().0 > 0);
    assert_pixel_parity(&reference, &restored, "pool restored");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pso_off_frustum_masked_caster_is_warmed_for_the_local_shadow_atlas() {
    let mut probe = Probe::new();
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .set_pso_manifest_with_shaders(nara_pbr_shader::PsoManifest::new([]).unwrap(), []);
    let image = image_target(32, 32);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let view = spawn_view(&mut world, image);
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 3.),
        StandardMaterial::default(),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        Transform::from_translation(Vec3::new(5., 0., -4.)),
        unlit([255; 3])
            .with_alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
            .unwrap(),
    ));
    world.spawn((
        SpotLight {
            shadows_enabled: true,
            range: 12.,
            ..Default::default()
        },
        Transform::from_translation(Vec3::X * 5.),
    ));
    propagate_scene(&mut world);
    let output = probe.render(&world, [(image, view)]);
    let renderer = &mut probe.renderer;
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    let stats = pass.frame_pso_stats();
    assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
    assert_eq!(
        stats.stock_draw_misses + stats.custom_missing_keys + stats.unexpected_fallback_draws,
        0
    );
    assert!(pass.startup_prewarm_report().unwrap().resident > 0);
    assert!(stats.prewarm_creations_by_pass["shadow"] >= 2);
    assert_eq!(stats.prewarm_creations_by_pass["mesh"], 1);
    probe.finish(output);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_gpu_lod_cross_fade_hysteresis_recovery_and_reset() {
    let mut probe = Probe::new();
    let image = image_target(96, 96);
    let readback = ImageReadback::new(&probe.gpu, image.extent());
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));

    let mesh_lod0 = geometry::quad(Vec2::splat(2.4)).unwrap();
    let mesh_lod1 = geometry::quad(Vec2::splat(2.4)).unwrap();
    let mesh_lod2 = geometry::quad(Vec2::splat(2.4)).unwrap();
    let make_records = |z: f32| {
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, z)),
            color: Vec4::ONE,
            ..Default::default()
        }])
        .unwrap()
    };
    let mut multi = MultiMesh3d::from_mesh(Arc::clone(&mesh_lod0), make_records(-3.0));
    multi.lods = vec![
        MultiMeshLod3d {
            mesh: Arc::clone(&mesh_lod1).into(),
            min_distance: 6.0,
            max_screen_fraction: None,
        },
        MultiMeshLod3d {
            mesh: Arc::clone(&mesh_lod2).into(),
            min_distance: 14.0,
            max_screen_fraction: None,
        },
    ];
    multi.lod_hysteresis = 0.8;
    multi.lod_transition_width = 2.0;
    let entity = world.spawn((multi, unlit(GREEN))).id();
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    let set_z = |world: &mut World, z: f32| {
        world
            .get_mut::<MultiMesh3d>(entity)
            .unwrap()
            .instances
            .set_transform_if_changed(0, Affine3A::from_translation(Vec3::new(0.0, 0.0, z)))
            .unwrap();
    };

    // 1. Outside transition band (d = 3.0 < 5.0): single LOD0 bucket, fade == 0.0.
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let state = probe.readback_cull_state(view);
    assert_eq!(state.final_args.len(), 3);
    assert_eq!(
        [
            state.final_args[0].instance_count,
            state.final_args[1].instance_count,
            state.final_args[2].instance_count
        ],
        [1, 0, 0]
    );
    assert_eq!(f32::from_bits(state.main_slots[0][2]), 0.0);
    assert!((f32::from_bits(state.lod_history[0]) - 3.0).abs() < 1e-3);

    // 2. Exact transition endpoint (d = 5.0 == start1): single bucket collapse, zero degenerate overdraw.
    set_z(&mut world, -5.0);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    // Push past hysteresis deadband by cutting camera so filtered_d == 5.0 exactly.
    world
        .entity_mut(view.camera_entity)
        .insert(crate::CameraCut3d::default());
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let state = probe.readback_cull_state(view);
    assert_eq!(
        [
            state.final_args[0].instance_count,
            state.final_args[1].instance_count,
            state.final_args[2].instance_count
        ],
        [1, 0, 0],
        "endpoint start1 must collapse to a single bucket"
    );
    assert_eq!(f32::from_bits(state.main_slots[0][2]), 0.0);

    // 3. Midpoint of LOD0->LOD1 transition (d = 6.0 in [5.0, 7.0]): BOTH LOD0 (+0.5) & LOD1 (-0.5)!
    set_z(&mut world, -6.0);
    world
        .entity_mut(view.camera_entity)
        .insert(crate::CameraCut3d::default());
    let mid_pixels = probe.render_pixels(&world, image, view, &readback);
    let state = probe.readback_cull_state(view);
    assert_eq!(
        [
            state.final_args[0].instance_count,
            state.final_args[1].instance_count,
            state.final_args[2].instance_count
        ],
        [1, 1, 0],
        "transition midpoint must emit both outgoing LOD0 and incoming LOD1"
    );
    let fade_out = f32::from_bits(state.main_slots[0][2]);
    let fade_in = f32::from_bits(state.main_slots[1][2]);
    assert!(
        (fade_out - 0.5).abs() < 1e-3 && (fade_in + 0.5).abs() < 1e-3,
        "expected complementary ±0.5 fade, got ({fade_out}, {fade_in})"
    );
    assert!((fade_out + fade_in).abs() < 1e-6);
    assert!((f32::from_bits(state.lod_history[0]) - 6.0).abs() < 1e-3);
    // Complementary screen-door mask must leave zero background holes at the center of the quad.
    for dy in -4..=4 {
        for dx in -4..=4 {
            let x = (image.extent().width as i32 / 2 + dx) as usize;
            let y = (image.extent().height as i32 / 2 + dy) as usize;
            assert_eq!(
                mid_pixels[y * image.extent().width as usize + x],
                [0, 255, 0, 255],
                "complementary cross-fade must produce solid coverage without holes"
            );
        }
    }

    // 4. Hysteresis reversal stability within ±0.8 deadband around filtered_d = 6.0.
    for jitter_z in [-6.5, -5.5, -6.4, -5.6] {
        set_z(&mut world, jitter_z);
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
        let state = probe.readback_cull_state(view);
        assert_eq!(
            [
                state.final_args[0].instance_count,
                state.final_args[1].instance_count,
                state.final_args[2].instance_count
            ],
            [1, 1, 0]
        );
        assert!(
            (f32::from_bits(state.lod_history[0]) - 6.0).abs() < 1e-3,
            "jitter to {jitter_z} must hold filtered_d at 6.0 inside ±0.8 deadband"
        );
        assert!((f32::from_bits(state.main_slots[0][2]) - 0.5).abs() < 1e-3);
    }

    // 5. CameraCut3d immediately resets lod_history (snapping filtered_d to 6.5 -> fade 0.75).
    set_z(&mut world, -6.5);
    world
        .entity_mut(view.camera_entity)
        .insert(crate::CameraCut3d::default());
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let state = probe.readback_cull_state(view);
    assert!((f32::from_bits(state.lod_history[0]) - 6.5).abs() < 1e-3);
    assert!((f32::from_bits(state.main_slots[0][2]) - 0.75).abs() < 1e-3);

    // 6. Host replace_all invalidates layout signature and resets lod_history cleanly.
    world
        .get_mut::<MultiMesh3d>(entity)
        .unwrap()
        .instances
        .replace_all(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, -6.2)),
            color: Vec4::ONE,
            ..Default::default()
        }])
        .unwrap();
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let state = probe.readback_cull_state(view);
    assert!(
        (f32::from_bits(state.lod_history[0]) - 6.2).abs() < 1e-3,
        "replace_all must reset lod_history instead of holding 6.5 across deadband"
    );

    // 7. Steady-state zero GPU allocations with cross-fade active.
    for frame in 0..4 {
        let output = probe.render(&world, [(image, view)]);
        assert_eq!(output.report.work.created_buffer_calls, 0, "frame {frame}");
        assert_eq!(output.report.work.created_texture_calls, 0, "frame {frame}");
        assert_eq!(
            output.report.work.created_pipeline_calls, 0,
            "frame {frame}"
        );
        probe.finish(output);
    }

    // 8. Hi-Z recovery while in transition: occlude full viewport on pass 1, move occluder away, verify both LODs recover!
    let occluder = spawn_quad(&mut world, Vec2::splat(7.0), Vec3::new(0.0, 0.0, -2.0), RED);
    set_z(&mut world, -6.0);
    propagate_scene(&mut world);
    for _ in 0..2 {
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
    }
    // Slide occluder out of the way so the transitioning MultiMesh disoccludes in Pass 2.
    world.get_mut::<Transform>(occluder).unwrap().translation = Vec3::new(15.0, 0.0, -2.0);
    propagate_scene(&mut world);
    let recovered_pixels = probe.render_pixels(&world, image, view, &readback);
    let state = probe.readback_cull_state(view);
    // Batch 0 is the occluder (1 arg), MultiMesh LOD0/1/2 follow.
    let multi_recover_total: u32 = state.recover_args.iter().map(|a| a.instance_count).sum();
    assert_eq!(
        multi_recover_total, 2,
        "both outgoing and incoming LODs must recover in Hi-Z pass 2: args={:?} recover={:?}",
        state.final_args, state.recover_args
    );
    let mut recovered_fades: Vec<f32> = state
        .recover_slots
        .iter()
        .map(|slot| f32::from_bits(slot[2]))
        .filter(|&f| f != 0.0)
        .collect();
    recovered_fades.sort_by(f32::total_cmp);
    assert_eq!(recovered_fades.len(), 2);
    assert!((recovered_fades[0] + recovered_fades[1]).abs() < 1e-6);
    assert_pixel(&recovered_pixels, view, Vec3::new(0.0, 0.0, -6.0), GREEN);

    // 9. CPU direct fallback renders cleanly even with lod_transition_width > 0.
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    let cpu_pixels = probe.render_pixels(&world, image, view, &readback);
    assert_pixel(&cpu_pixels, view, Vec3::new(0.0, 0.0, -6.0), GREEN);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_gpu_lod_clamps_overlapping_and_equal_cutoffs_and_respects_zero_width() {
    let mut probe = Probe::new();
    let image = image_target(64, 64);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));

    let q0 = geometry::quad(Vec2::splat(1.2)).unwrap();
    let q1 = geometry::quad(Vec2::splat(1.2)).unwrap();
    let q2 = geometry::quad(Vec2::splat(1.2)).unwrap();
    let make_multi =
        |d1: f32, d2: f32, f1: Option<f32>, f2: Option<f32>, hyst: f32, width: f32, z: f32| {
            let mut multi = MultiMesh3d::from_mesh(
                Arc::clone(&q0),
                MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, z)),
                    ..Default::default()
                }])
                .unwrap(),
            );
            multi.lods = vec![
                MultiMeshLod3d {
                    mesh: Arc::clone(&q1).into(),
                    min_distance: d1,
                    max_screen_fraction: f1,
                },
                MultiMeshLod3d {
                    mesh: Arc::clone(&q2).into(),
                    min_distance: d2,
                    max_screen_fraction: f2,
                },
            ];
            multi.lod_hysteresis = hyst;
            multi.lod_transition_width = width;
            multi
        };

    // A. Overlapping transition windows: cutoffs [6.0, 7.0] with width = 4.0 must clamp at midpoint 6.5 (never emit 3 LODs!).
    let entity = world
        .spawn((
            make_multi(6.0, 7.0, None, None, 0.0, 4.0, -6.5),
            unlit(BLUE),
        ))
        .id();
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);
    for z in [-4.5, -5.5, -6.0, -6.5, -7.0, -7.5, -8.5] {
        world
            .get_mut::<MultiMesh3d>(entity)
            .unwrap()
            .instances
            .set_transform_if_changed(0, Affine3A::from_translation(Vec3::new(0.0, 0.0, z)))
            .unwrap();
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
        let state = probe.readback_cull_state(view);
        let emitted: u32 = state.final_args.iter().map(|a| a.instance_count).sum();
        assert!(
            emitted == 1 || emitted == 2,
            "clamped transition at z={z} must emit 1 or 2 LODs, never 3: {:?}",
            state.final_args
        );
    }

    // B. Equal-distance degenerate cutoffs [6.0, 6.0] (valid via descending screen fractions satisfied
    // by the 1.2m quad's ~0.283 ortho footprint) with width = 2.0 transition directly 0 -> 2.
    world
        .entity_mut(entity)
        .insert(make_multi(6.0, 6.0, Some(0.9), Some(0.5), 0.0, 2.0, -6.0));
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let state = probe.readback_cull_state(view);
    assert_eq!(
        [
            state.final_args[0].instance_count,
            state.final_args[1].instance_count,
            state.final_args[2].instance_count
        ],
        [1, 0, 1],
        "equal cutoffs [6.0, 6.0] must transition directly from LOD0 to LOD2"
    );
    assert!((f32::from_bits(state.main_slots[0][2]) - 0.5).abs() < 1e-3);
    assert!((f32::from_bits(state.main_slots[2][2]) + 0.5).abs() < 1e-3);

    // C. Zero transition width with discrete hysteresis = 0.8 holds previous LOD across reversals.
    world
        .entity_mut(entity)
        .insert(make_multi(6.0, 14.0, None, None, 0.8, 0.0, -7.2));
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let state = probe.readback_cull_state(view);
    assert_eq!(
        [
            state.final_args[0].instance_count,
            state.final_args[1].instance_count,
            state.final_args[2].instance_count
        ],
        [0, 1, 0]
    );
    assert_eq!(state.lod_history[0], 1);
    // Move back to 5.5 (inside [6.0 - 0.8, 6.0]): must stay LOD1!
    world
        .get_mut::<MultiMesh3d>(entity)
        .unwrap()
        .instances
        .set_transform_if_changed(0, Affine3A::from_translation(Vec3::new(0.0, 0.0, -5.5)))
        .unwrap();
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let state = probe.readback_cull_state(view);
    assert_eq!(
        [
            state.final_args[0].instance_count,
            state.final_args[1].instance_count,
            state.final_args[2].instance_count
        ],
        [0, 1, 0],
        "discrete hysteresis must hold LOD1 at d=5.5 (>= 6.0 - 0.8)"
    );
    assert_eq!(state.lod_history[0], 1);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn stationary_lod_multimesh_preserves_hysteresis_when_non_lod_multimesh_moves_and_rebuilds() {
    let mut probe = Probe::new();
    let image = image_target(64, 64);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));

    // Spawn a moving non-LOD MultiMesh host BEFORE the stationary LOD tree host so they share
    // the same indirect view while the non-LOD host mutates its host transform & replaces instances.
    let moving_mesh = geometry::quad(Vec2::splat(0.6)).unwrap();
    let moving_records = |x_offset: f32| {
        MultiMesh3dInstances::new(vec![
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(-1.5 + x_offset, 0.0, -4.0)),
                ..Default::default()
            },
            MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(-1.5 + x_offset, 0.8, -4.0)),
                ..Default::default()
            },
        ])
        .unwrap()
    };
    let moving_host = world
        .spawn((
            MultiMesh3d::from_mesh(Arc::clone(&moving_mesh), moving_records(0.0)),
            Transform::from_translation(Vec3::ZERO),
            unlit(RED),
        ))
        .id();

    let tree_mesh = geometry::quad(Vec2::splat(1.4)).unwrap();
    let mut tree = MultiMesh3d::from_mesh(
        Arc::clone(&tree_mesh),
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(1.2, 0.0, -6.0)),
            ..Default::default()
        }])
        .unwrap(),
    );
    tree.lods = vec![
        MultiMeshLod3d {
            mesh: Arc::clone(&tree_mesh).into(),
            min_distance: 6.0,
            max_screen_fraction: None,
        },
        MultiMeshLod3d {
            mesh: Arc::clone(&tree_mesh).into(),
            min_distance: 14.0,
            max_screen_fraction: None,
        },
    ];
    tree.lod_hysteresis = 0.8;
    tree.lod_transition_width = 2.0;
    let tree_host = world.spawn((tree, Transform::IDENTITY, unlit(GREEN))).id();

    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    // Warm up two frames so the stationary tree's filtered distance locks to ~6.1188m.
    let expected_d = Vec3::new(1.2, 0.0, -6.0).length();
    for _ in 0..2 {
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
    }
    let warm = probe.readback_cull_state(view);
    assert_eq!(warm.lod_history.len(), 3);
    assert!((f32::from_bits(warm.lod_history[2]) - expected_d).abs() < 1e-3);

    // Move the non-LOD host Transform AND rebuild its instances every frame (same instance count)
    // while jittering the tree inside its ±0.8 hysteresis deadband.
    for (step, jitter_z) in [-6.5_f32, -5.5, -6.4, -5.6].into_iter().enumerate() {
        world
            .get_mut::<Transform>(moving_host)
            .unwrap()
            .translation
            .x = (step as f32 + 1.0) * 0.25;
        world
            .get_mut::<MultiMesh3d>(moving_host)
            .unwrap()
            .instances
            .replace_all(
                moving_records((step as f32 + 1.0) * 0.1)
                    .as_slice()
                    .to_vec(),
            )
            .unwrap();
        world
            .get_mut::<MultiMesh3d>(tree_host)
            .unwrap()
            .instances
            .set_transform_if_changed(0, Affine3A::from_translation(Vec3::new(1.2, 0.0, jitter_z)))
            .unwrap();
        propagate_scene(&mut world);

        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
        let state = probe.readback_cull_state(view);
        let held_d = f32::from_bits(state.lod_history[2]);
        assert!(
            (held_d - expected_d).abs() < 1e-3,
            "step {step} (z={jitter_z}): moving non-LOD host must not reset stationary tree hysteresis (expected {expected_d}, got {held_d})"
        );
    }
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn lod_history_buffer_realloc_then_abort_frame_never_reads_zeroed_buffer() {
    #[derive(nara_ecs::Resource, Default)]
    struct FailAfterOpaque(bool);

    #[derive(Default)]
    struct AbortInjector(bool);

    impl RenderFeature3d for AbortInjector {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }

        fn extract(&mut self, world: &World, _: &[&nara_render_core::RenderFramePacket]) {
            self.0 = world
                .get_resource::<FailAfterOpaque>()
                .is_some_and(|flag| flag.0);
        }

        fn draw(
            &mut self,
            _: &mut wgpu::RenderPass<'_>,
            _: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            if self.0 {
                return Err(WgpuRenderError::InvalidTarget("injected abort after cull"));
            }
            Ok(())
        }
    }

    let mut probe = Probe::new();
    probe
        .renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap()
        .register_feature(AbortInjector::default());

    let image = image_target(64, 64);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.insert_resource(FailAfterOpaque(false));

    let quad = geometry::quad(Vec2::splat(1.2)).unwrap();
    let mut multi = MultiMesh3d::from_mesh(
        Arc::clone(&quad),
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, -6.0)),
            ..Default::default()
        }])
        .unwrap(),
    );
    multi.lods = vec![
        MultiMeshLod3d {
            mesh: Arc::clone(&quad).into(),
            min_distance: 6.0,
            max_screen_fraction: None,
        },
        MultiMeshLod3d {
            mesh: Arc::clone(&quad).into(),
            min_distance: 14.0,
            max_screen_fraction: None,
        },
    ];
    multi.lod_hysteresis = 0.8;
    multi.lod_transition_width = 2.0;
    world.spawn((multi, unlit(GREEN)));
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    // Frame 1 & 2: warm history at d = 6.0 (initial capacity = 64).
    for _ in 0..2 {
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
    }
    let warm = probe.readback_cull_state(view);
    assert!((f32::from_bits(warm.lod_history[0]) - 6.0).abs() < 1e-3);

    // Frame 3: push instance count above 64 so `CullBuffers::fit` reallocates `lod_history` to
    // a brand-new zero-initialized buffer, then fail after culling to trigger `abort_frame()`.
    let filler_instances: Vec<_> = (0..70)
        .map(|i| MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(
                -2.0 + (i % 10) as f32 * 0.4,
                -2.0 + (i / 10) as f32 * 0.4,
                -12.0,
            )),
            ..Default::default()
        })
        .collect();
    let filler = world
        .spawn((
            MultiMesh3d::from_mesh(
                Arc::clone(&quad),
                MultiMesh3dInstances::new(filler_instances).unwrap(),
            ),
            unlit(RED),
        ))
        .id();
    world.insert_resource(FailAfterOpaque(true));
    propagate_scene(&mut world);
    {
        probe.frame += 1;
        let mut views = ExtractedViews::default();
        views.push(view);
        let mut builder = RenderFrameBuilder::new(probe.generation, probe.frame, &views);
        builder.add_image(image);
        let result = probe
            .renderer
            .render_frame(&world, &builder.build().unwrap(), &[]);
        assert!(result.is_err(), "injected abort must fail frame recording");
    }

    // Frame 4: restore the original 1-instance layout and signature.
    // If stale published history survived realloc+abort, `cull.wesl` would read `0.0` from the
    // zeroed buffer and clamp `d_eff` to `5.2` (fade 0.1) instead of fresh `6.0` (fade 0.5)!
    world.despawn(filler);
    world.insert_resource(FailAfterOpaque(false));
    propagate_scene(&mut world);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    let restored = probe.readback_cull_state(view);
    let d_eff = f32::from_bits(restored.lod_history[0]);
    let fade_out = f32::from_bits(restored.main_slots[0][2]);
    assert!(
        (d_eff - 6.0).abs() < 1e-3,
        "reallocated zeroed lod_history must not be treated as valid after abort_frame (got d_eff={d_eff})"
    );
    assert!(
        (fade_out - 0.5).abs() < 1e-3,
        "expected fresh midpoint fade 0.5 after realloc+abort, got {fade_out}"
    );
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn orthographic_hard_cut_lod_hysteresis_transitions_when_screen_fraction_is_constant() {
    let mut probe = Probe::new();
    let image = image_target(64, 64);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));

    // Under PROJECTION (ortho height = 6.0), a 0.402x0.402 quad has diameter ~0.5685 and constant
    // screen footprint ~0.09475 <= 0.10 (> 0.10 / 1.1 = 0.0909). Hysteresis must only gate world
    // distance, not tighten the constant ortho screen fraction threshold.
    let small_quad = geometry::quad(Vec2::splat(0.402)).unwrap();
    let mut multi = MultiMesh3d::from_mesh(
        Arc::clone(&small_quad),
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, -5.0)),
            ..Default::default()
        }])
        .unwrap(),
    );
    multi.lods = vec![MultiMeshLod3d {
        mesh: Arc::clone(&small_quad).into(),
        min_distance: 10.0,
        max_screen_fraction: Some(0.10),
    }];
    multi.lod_hysteresis = 1.0;
    multi.lod_transition_width = 0.0;
    let entity = world.spawn((multi, unlit(GREEN))).id();
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    let set_z = |world: &mut World, z: f32| {
        world
            .get_mut::<MultiMesh3d>(entity)
            .unwrap()
            .instances
            .set_transform_if_changed(0, Affine3A::from_translation(Vec3::new(0.0, 0.0, z)))
            .unwrap();
    };
    let read_lods = |probe: &mut Probe| {
        let state = probe.readback_cull_state(view);
        (
            [
                state.final_args[0].instance_count,
                state.final_args[1].instance_count,
            ],
            state.lod_history[0],
        )
    };

    // d = 5.0 -> LOD0.
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    assert_eq!(read_lods(&mut probe), ([1, 0], 0));

    // d = 10.5 (inside [10.0, 11.0)) -> hysteresis holds LOD0.
    set_z(&mut world, -10.5);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    assert_eq!(read_lods(&mut probe), ([1, 0], 0));

    // d = 11.5 (>= 10.0 + 1.0, footprint ~0.09475 <= 0.10) -> transitions cleanly to LOD1!
    set_z(&mut world, -11.5);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    assert_eq!(
        read_lods(&mut probe),
        ([0, 1], 1),
        "ortho hard-cut hysteresis must transition to LOD1 past min_distance + hysteresis"
    );

    // d = 9.5 (inside [9.0, 10.0]) -> hysteresis holds LOD1 on return.
    set_z(&mut world, -9.5);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    assert_eq!(read_lods(&mut probe), ([0, 1], 1));

    // d = 8.5 (< 10.0 - 1.0) -> transitions cleanly back to LOD0.
    set_z(&mut world, -8.5);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    assert_eq!(read_lods(&mut probe), ([1, 0], 0));

    // Oversized ortho quad (footprint ~0.111 > 0.10) must remain LOD0 even far past min_distance.
    let large_quad = geometry::quad(Vec2::splat(0.47)).unwrap();
    let mut large = MultiMesh3d::from_mesh(
        Arc::clone(&large_quad),
        MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, -30.0)),
            ..Default::default()
        }])
        .unwrap(),
    );
    large.lods = vec![MultiMeshLod3d {
        mesh: Arc::clone(&large_quad).into(),
        min_distance: 10.0,
        max_screen_fraction: Some(0.10),
    }];
    large.lod_hysteresis = 1.0;
    large.lod_transition_width = 0.0;
    world.entity_mut(entity).insert(large);
    let output = probe.render(&world, [(image, view)]);
    probe.finish(output);
    assert_eq!(read_lods(&mut probe), ([1, 0], 0));
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn multi_mesh_gpu_lod_near_coincident_cutoffs_stay_continuous_without_lod1_spike() {
    let mut probe = Probe::new();
    let image = image_target(64, 64);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));

    // 1.2x1.2 quad has ortho footprint ~0.283 < 0.5, so max_screen_fraction = Some(0.9) / Some(0.5)
    // is always satisfied and effective cutoffs equal min_distance exactly (c1 = 6.0, c2 = 6.0 + gap).
    let quad = geometry::quad(Vec2::splat(1.2)).unwrap();
    let width = 2.0_f32;
    let make_multi = |gap: f32, z: f32| {
        let mut multi = MultiMesh3d::from_mesh(
            Arc::clone(&quad),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::new(0.0, 0.0, z)),
                ..Default::default()
            }])
            .unwrap(),
        );
        multi.lods = vec![
            MultiMeshLod3d {
                mesh: Arc::clone(&quad).into(),
                min_distance: 6.0,
                max_screen_fraction: Some(0.9),
            },
            MultiMeshLod3d {
                mesh: Arc::clone(&quad).into(),
                min_distance: 6.0 + gap,
                max_screen_fraction: Some(0.5),
            },
        ];
        multi.lod_hysteresis = 0.0;
        multi.lod_transition_width = width;
        multi
    };

    let entity = world.spawn((make_multi(0.0, -6.0), unlit(BLUE))).id();
    let view = spawn_view(&mut world, image);
    propagate_scene(&mut world);

    let decode_weights = |state: &CullReadback| -> [f32; 3] {
        let counts = [
            state.final_args[0].instance_count,
            state.final_args[1].instance_count,
            state.final_args[2].instance_count,
        ];
        let emitted: u32 = counts.iter().sum();
        assert!(
            emitted == 1 || emitted == 2,
            "expected 1 or 2 emitted LODs, got {counts:?}"
        );
        let mut weights = [0.0_f32; 3];
        for lod in 0..3 {
            if counts[lod] == 1 {
                let fade = f32::from_bits(state.main_slots[lod][2]);
                weights[lod] = if fade == 0.0 {
                    1.0
                } else if fade > 0.0 {
                    1.0 - fade
                } else {
                    -fade
                };
            }
        }
        let sum: f32 = weights.iter().sum();
        assert!(
            (sum - 1.0).abs() < 1e-3,
            "complementary LOD weights must sum to 1.0, got {weights:?}"
        );
        weights
    };

    // 1. Sweep gap = c2 - c1 forward from 0.0 to width and back at d = c1 = 6.0.
    let gaps = [0.0_f32, 1e-4, 1e-3, 0.01, 0.05, 0.1, 0.25, 0.5, 1.0, width];
    let mut forward = Vec::with_capacity(gaps.len());
    for &gap in &gaps {
        world.entity_mut(entity).insert(make_multi(gap, -6.0));
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
        let state = probe.readback_cull_state(view);
        forward.push((gap, decode_weights(&state)));
    }
    let mut backward = Vec::with_capacity(gaps.len());
    for &gap in gaps.iter().rev() {
        world.entity_mut(entity).insert(make_multi(gap, -6.0));
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
        let state = probe.readback_cull_state(view);
        backward.push((gap, decode_weights(&state)));
    }
    backward.reverse();

    // Forward and reverse sweeps must match exactly.
    for ((g_f, w_f), (g_b, w_b)) in forward.iter().zip(&backward) {
        assert_eq!(g_f, g_b);
        for lod in 0..3 {
            assert!(
                (w_f[lod] - w_b[lod]).abs() < 1e-4,
                "gap={g_f} forward {w_f:?} != backward {w_b:?}"
            );
        }
    }

    // At gap = 0.0: exact 50/50 LOD0 + LOD2.
    let w0 = forward[0].1;
    assert!((w0[0] - 0.5).abs() < 1e-3 && w0[1] == 0.0 && (w0[2] - 0.5).abs() < 1e-3);

    // For small positive epsilons (1e-4, 1e-3, 0.01, 0.05, 0.1): zero LOD1 spike at d = c1
    // and continuous convergence to (0.5, 0.0, 0.5).
    for &(gap, w) in &forward[1..=5] {
        assert_eq!(
            w[1], 0.0,
            "near-coincident gap={gap} must not spike LOD1 at d=c1: {w:?}"
        );
        let expected_w2 = (0.5 - gap * 0.5) / (1.0 - gap * 0.5);
        assert!(
            (w[2] - expected_w2).abs() < 2e-3,
            "gap={gap}: expected continuous LOD2 weight {expected_w2:.4}, got {w:?}"
        );
    }
    // At gap = width: standard 50/50 LOD0 + LOD1 transition at d = c1.
    let w_full = forward.last().unwrap().1;
    assert!((w_full[0] - 0.5).abs() < 1e-3 && (w_full[1] - 0.5).abs() < 1e-3 && w_full[2] == 0.0);

    // 2. Across the full transition band [5.0, 7.01] for eps = 1e-4 and 0.01, LOD1 never spikes.
    for &(eps, max_lod1) in &[(1e-4_f32, 0.002_f32), (0.01_f32, 0.02_f32)] {
        world.entity_mut(entity).insert(make_multi(eps, -5.0));
        for step in 0..=20 {
            let d = 5.0 + step as f32 * 0.1;
            world
                .get_mut::<MultiMesh3d>(entity)
                .unwrap()
                .instances
                .set_transform_if_changed(0, Affine3A::from_translation(Vec3::new(0.0, 0.0, -d)))
                .unwrap();
            let output = probe.render(&world, [(image, view)]);
            probe.finish(output);
            let w = decode_weights(&probe.readback_cull_state(view));
            assert!(
                w[1] <= max_lod1,
                "eps={eps}, d={d}: LOD1 spiked to {:.4} (limit {max_lod1}): {w:?}",
                w[1]
            );
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CullSnapshot {
    flags: Vec<u32>,
    lod_levels: Vec<u32>,
    visible_per_draw: Vec<u32>,
    recovered_per_draw: Vec<u32>,
}

fn translated_cull(origin: Vec3) -> Vec<CullSnapshot> {
    let mut probe = Probe::new();
    let image = image_target(161, 129);
    let mut world = World::new();
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    let view = spawn_view(&mut world, image);
    spawn_quad(&mut world, Vec2::splat(2.5), origin + OCCLUDER, RED);
    let records = [-0.25, 0.25, 6.0].map(|x| MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(x, 0., -16.)),
        ..Default::default()
    });
    let mesh = geometry::quad(Vec2::splat(0.5)).unwrap();
    let mut multi = MultiMesh3d::from_mesh(
        mesh.clone(),
        MultiMesh3dInstances::new(records.to_vec()).unwrap(),
    );
    multi.lods.push(MultiMeshLod3d {
        mesh: mesh.into(),
        min_distance: 12.,
        max_screen_fraction: Some(0.15),
    });
    world.spawn((multi, Transform::from_translation(origin), unlit(GREEN)));
    propagate_scene(&mut world);
    let mut result = Vec::new();
    for (i, angle) in [0., 0., 0.16].into_iter().enumerate() {
        let view = ExtractedView {
            mapping: PROJECTION
                .view_mapping(
                    Mat4::from_translation(origin) * Mat4::from_rotation_y(angle),
                    view.viewport,
                )
                .unwrap()
                .into(),
            ..view
        };
        let output = probe.render(&world, [(image, view)]);
        probe.finish(output);
        let state = probe.readback_cull_state(view);
        let flags = match i {
            0 => probe.assert_cull_counts(view, 3, 0, 0),
            1 => probe.assert_cull_counts(view, 1, 0, 2),
            _ => probe.assert_cull_counts(view, 3, 2, 2),
        };
        result.push(CullSnapshot {
            flags,
            lod_levels: state.lod_history,
            visible_per_draw: state
                .final_args
                .iter()
                .map(|arg| arg.instance_count)
                .collect(),
            recovered_per_draw: state
                .recover_args
                .iter()
                .map(|arg| arg.instance_count)
                .collect(),
        });
    }
    result
}
