use std::{
    f32::consts::FRAC_1_SQRT_2,
    sync::{Arc, Mutex},
};

use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
};
use nara_core::{Affine3A, Color, Mat4, Quat, Vec2, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::{Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{RenderInput, Renderer, WgpuRenderError, post_process::HdrSettings},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use crate::common::{capture_pixels, read_image};
use nara_render_3d::{
    CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples, MultiMesh3d,
    MultiMesh3dInstance, MultiMesh3dInstances, NotShadowCaster, NotShadowReceiver, PointLight,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dShadowCasterView, ShadowConfig3d,
    SpotLight, StandardMaterial, geometry,
};
include!("../common/cascade_scene.rs");

#[test]
#[ignore = "requires a native WGPU adapter"]
fn diagonal_shadow_receiver_stays_lit_with_a_graded_caster_edge() {
    #[derive(Clone, Copy, Debug)]
    enum LightKind {
        Directional,
        Point,
        Spot,
    }

    const SIDE: u32 = 256;
    let mut world = World::new();
    let positions = [(-3.0, -3.0), (3.0, -3.0), (3.0, 3.0), (-3.0, 3.0)]
        .map(|(x, y)| Vec3::new(x, y, FRAC_1_SQRT_2 * (x + y)));
    let normal = Vec3::new(-0.5, -0.5, FRAC_1_SQRT_2);
    let receiver = world
        .spawn(Mesh3d::from_mesh(Arc::new(
            MeshAsset::new(
                positions.to_vec(),
                vec![0, 1, 2, 0, 2, 3],
                MeshAttributes {
                    normals: Some(vec![normal; 4]),
                    ..Default::default()
                },
            )
            .unwrap(),
        )))
        .id();
    let blocker_mesh = Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.8, 0.8, 0.2)).unwrap());
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<nara_asset::Assets<MeshAsset>>()
        .insert(
            handle,
            blocker_mesh.0.inline_asset().unwrap().as_ref().clone(),
        );
    let blocker_material = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            shading_model: ShadingModel3d::Unlit,
            base_color: Color::rgb(0.0, 0.0, 1.0),
            ..Default::default()
        })
        .unwrap(),
    ));
    let extent = Extent2d::new(SIDE, SIDE).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    // Look obliquely across the light so the raised blocker leaves its shadow visible.
    let eye = Vec3::new(-4.0, -0.35, 8.5);
    let pose = look_to_mat4(eye, -eye.normalize(), Vec3::Y).inverse();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: world.spawn(HdrSettings::linear()).id(),
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 3.2,
            near: 0.1,
            far: 18.0,
        }
        .view_mapping(pose, viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    let gpu = crate::request_gpu();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0;
    let mut render = |world: &mut World, kind, shadows_enabled| {
        let light_pose = Transform::from_translation(Vec3::Z * 6.0);
        let light = match kind {
            LightKind::Directional => world.spawn(DirectionalLight {
                intensity: 1.2,
                shadows_enabled,
                ..Default::default()
            }),
            LightKind::Point => world.spawn((
                PointLight {
                    intensity: 56.0,
                    range: 20.0,
                    shadows_enabled,
                    ..Default::default()
                },
                light_pose,
            )),
            LightKind::Spot => world.spawn((
                SpotLight {
                    intensity: 56.0,
                    range: 20.0,
                    inner_angle: 60.0_f32.to_radians(),
                    outer_angle: 82.0_f32.to_radians(),
                    shadows_enabled,
                    ..Default::default()
                },
                light_pose,
            )),
        }
        .id();
        spatial.run(world);
        frame += 1;
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        world.despawn(light);
        read_image(&gpu, &output)
    };

    let interior =
        (16..SIDE - 16).flat_map(|y| (16..SIDE - 16).map(move |x| (y * SIDE + x) as usize));
    for kind in [LightKind::Directional, LightKind::Point, LightKind::Spot] {
        let lit = render(&mut world, kind, false);
        let shadowed = render(&mut world, kind, true);
        let mut maximum_delta = 0;
        for index in interior.clone() {
            assert!(
                lit[index][0] >= 48,
                "{kind:?}: no lit receiver at pixel {index}"
            );
            maximum_delta = maximum_delta.max(lit[index][0].abs_diff(shadowed[index][0]));
        }
        assert!(
            maximum_delta <= 2,
            "{kind:?}: unoccluded receiver changed by {maximum_delta} levels"
        );

        let blocker = world
            .spawn((
                blocker_mesh.clone(),
                blocker_material.clone(),
                Transform::from_translation(Vec3::Z * 1.75),
            ))
            .id();
        let lit = render(&mut world, kind, false);
        let shadowed = render(&mut world, kind, true);
        if matches!(kind, LightKind::Directional) {
            world.insert_resource(nara_render_3d::ShadowFilterMode::Pcss {
                light_angular_radius: 0.06,
                pcss_penumbra_scale: 1.5,
            });
            let soft = render(&mut world, kind, true);
            capture_pixels("pcss-shadow", MsaaSamples::Off, extent, &soft);
            let graded = |pixels: &[[u8; 4]]| {
                interior
                    .clone()
                    .filter(|&i| {
                        let red = pixels[i][0];
                        red > 12 && red.saturating_add(12) < lit[i][0]
                    })
                    .count()
            };
            assert!(
                graded(&soft) > graded(&shadowed),
                "PCSS {} vs PCF {}",
                graded(&soft),
                graded(&shadowed)
            );
            world
                .entity_mut(receiver)
                .insert(nara_render_3d::DetailLayer3d {
                    detail_uv_scale: 6.0,
                    detail_albedo_strength: 0.8,
                    detail_roughness_strength: 0.2,
                    detail_normal_strength: 0.6,
                    triplanar_scale: 1.0,
                    triplanar_sharpness: 4.0,
                    ..Default::default()
                });
            let detail = render(&mut world, kind, true);
            capture_pixels("pcss-detail", MsaaSamples::Off, extent, &detail);
            assert!(
                interior
                    .clone()
                    .filter(|&i| soft[i][0].abs_diff(detail[i][0]) > 3)
                    .count()
                    > 100
            );
            world
                .entity_mut(receiver)
                .remove::<nara_render_3d::DetailLayer3d>();
            world.remove_resource::<nara_render_3d::ShadowFilterMode>();
        }
        world.entity_mut(receiver).insert(NotShadowReceiver);
        let ignores_shadows = render(&mut world, kind, true);
        world.entity_mut(receiver).remove::<NotShadowReceiver>();
        world.entity_mut(blocker).insert(NotShadowCaster);
        let casts_no_shadow = render(&mut world, kind, true);
        world.entity_mut(blocker).remove::<NotShadowCaster>();
        world.entity_mut(blocker).insert(RenderLayers::layer(3));
        let other_layer = render(&mut world, kind, true);
        world.despawn(blocker);
        let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::Z * 1.75),
            ..Default::default()
        }])
        .unwrap();
        let multi = world
            .spawn((
                MultiMesh3d::new(handle, instances),
                blocker_material.clone(),
            ))
            .id();
        let multi_shadowed = render(&mut world, kind, true);
        // Keep the camera draw fixed. Only the shadow pass should use this tiny quad,
        // whose index count differs from the base cuboid.
        world.insert_resource(nara_render_3d::GpuDrivenConfig::new(
            nara_render_3d::GpuDrivenMode::CpuDirect,
        ));
        world
            .get_mut::<MultiMesh3d>(multi)
            .unwrap()
            .lods
            .push(nara_render_3d::MultiMeshLod3d {
                material: None,
                mesh: nara_asset::AssetSlot::inline(geometry::quad(Vec2::splat(0.05)).unwrap()),
                min_distance: 0.1,
                max_screen_fraction: None,
            });
        let coarse = render(&mut world, kind, true);
        world.insert_resource(ShadowConfig3d {
            cascade_lod_bias: false,
            lod_distance_scale: 0.,
            ..Default::default()
        });
        let restored = render(&mut world, kind, true);
        world.remove_resource::<ShadowConfig3d>();
        world.remove_resource::<nara_render_3d::GpuDrivenConfig>();
        let mut relit = 0;
        world.get_mut::<MultiMesh3d>(multi).unwrap().cast_shadows = false;
        let multi_unshadowed = render(&mut world, kind, true);
        world.despawn(multi);
        let mut umbra = 0;
        let mut transition = 0;
        for index in interior.clone() {
            let reference = lit[index];
            if reference[0].abs_diff(reference[2]) > 1 {
                continue;
            }
            let actual = u16::from(shadowed[index][0]);
            assert!(
                multi_shadowed[index][0].abs_diff(shadowed[index][0]) <= 2,
                "{kind:?} multi mesh caster at {index}"
            );
            let reference = u16::from(reference[0]);
            for unshadowed in [
                &ignores_shadows,
                &casts_no_shadow,
                &other_layer,
                &multi_unshadowed,
            ] {
                assert!(
                    u16::from(unshadowed[index][0]).abs_diff(reference) <= 2,
                    "{kind:?}: excluded caster or receiver still attenuated pixel {index}"
                );
            }
            assert!(
                restored[index][0].abs_diff(multi_shadowed[index][0]) <= 2,
                "{kind:?}: disabled LOD changed shadow at {index}"
            );
            if 3 * actual <= reference {
                relit += usize::from(u16::from(coarse[index][0]).abs_diff(reference) <= 2);
                umbra += 1;
            } else if actual + 8 <= reference {
                transition += 1;
            }
        }
        assert!(
            relit > umbra / 2,
            "{kind:?}: LOD only relit {relit}/{umbra} pixels"
        );
        assert!(
            umbra >= 16 && transition >= 8,
            "{kind:?}: {umbra} umbra and {transition} graded pixels"
        );
        if matches!(kind, LightKind::Directional) {
            capture_pixels("cascaded-shadow", MsaaSamples::Off, extent, &shadowed);
            capture_pixels(
                "shadow-receiver-excluded",
                MsaaSamples::Off,
                extent,
                &ignores_shadows,
            );
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn persistent_csm_reuses_far_depth_and_invalidates_on_cuts_sun_and_casters() {
    use nara_render_3d::{CameraCut3d, CameraLightingCut3d, CascadeRedraw::*};
    let (mut world, _, mut view) = oblique_cascade_scene();
    let extent = Extent2d::new(256, 256).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    view.viewport = ViewportRect::from_extent(extent).unwrap();
    view.target = RenderTarget::Image(image.image());
    let sun = world
        .query_filtered::<nara_ecs::Entity, nara_ecs::With<DirectionalLight>>()
        .single(&world)
        .unwrap();
    let angle = |r| Quat::from_rotation_y(r) * Quat::from_rotation_x(-0.35);
    world.get_mut::<Transform>(sun).unwrap().rotation = angle(0.51);
    // Both the receiver and the floating blocker are beyond the second split.
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(4., 4., 0.1)).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 14.),
    ));
    let mesh = Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.65, 0.65, 0.35)).unwrap());
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    let gpu = crate::request_gpu();
    eprintln!("CSM adapter {:?}", gpu.adapter().get_info());
    let mut renderer = Renderer::new(gpu.clone());
    let pipeline = nara_render_core::ViewPipelineId::RENDER_3D;
    renderer
        .passes_mut()
        .register_view_pass(pipeline, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0;
    let mut render = |world: &mut World, reason| {
        spatial.run(world);
        frame += 1;
        let packet = cascade_frame(image, view, generation, frame, Vec3::ZERO);
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        renderer.poll_gpu().unwrap();
        let stats = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap()
            .cascade_stats(view.id)
            .unwrap();
        eprintln!(
            "CSM {frame} {stats:?} buffers={} textures={}",
            report.work.created_buffer_calls, report.work.created_texture_calls
        );
        assert_eq!(stats.reasons, [Some(Near), Some(Near), reason]);
        assert_eq!(stats.redrawn_cascades, [1, 1, u8::from(reason.is_some())]);
        assert_eq!(stats.reused_cascades, [0, 0, u8::from(reason.is_none())]);
        if frame == 2 {
            // The second transaction owns a distinct final page and copies the retained C2.
            assert!(reason.is_none());
            assert_eq!(report.work.created_buffer_calls, 0);
            assert!(stats.final_page_allocated);
            assert_eq!(report.work.created_texture_calls, 1);
            assert_eq!(
                stats.copy_bytes,
                [0, 0, u64::from(CASCADE_RESOLUTION).pow(2) * 4]
            );
        } else if reason.is_none() {
            assert!(!stats.final_page_allocated);
            assert_eq!(report.work.created_buffer_calls, 0);
            assert_eq!(report.work.created_texture_calls, 0);
        }
        pixels
    };
    let blocker_pose = Transform::from_translation(Vec3::new(0.3, 0.2, -12.7));
    let blue = StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.05, 0.35, 0.9),
            ..Default::default()
        })
        .unwrap(),
    ));
    let blocker = world.spawn((mesh.clone(), blocker_pose, blue.clone())).id();
    let first = render(&mut world, Some(Cold));
    assert!(first.iter().any(|p| p[0] > 64));
    for _ in 0..9 {
        assert!(first == render(&mut world, None));
    }
    capture_pixels("persistent-csm", MsaaSamples::Off, extent, &first);
    world
        .entity_mut(view.camera_entity)
        .insert(CameraLightingCut3d::default());
    assert!(first == render(&mut world, Some(Cut)));
    world
        .entity_mut(view.camera_entity)
        .insert(CameraCut3d::default());
    assert!(first == render(&mut world, Some(Cut)));
    world.entity_mut(blocker).insert(NotShadowCaster);
    let lit = render(&mut world, Some(Casters));
    assert!(
        first
            .iter()
            .zip(&lit)
            .filter(|(a, b)| b[0].saturating_sub(a[0]) > 20)
            .count()
            > 100
    );
    world.entity_mut(blocker).remove::<NotShadowCaster>();
    assert!(first == render(&mut world, Some(Casters)));
    world.get_mut::<Transform>(blocker).unwrap().translation.x -= 0.5;
    let moved = render(&mut world, Some(Casters));
    assert!(first != moved && moved == render(&mut world, None));
    world.despawn(blocker);
    assert!(moved != render(&mut world, Some(Casters)));
    let blocker = world.spawn((mesh.clone(), blocker_pose, blue)).id();
    assert!(first == render(&mut world, Some(Casters)));
    world.get_mut::<Transform>(sun).unwrap().rotation = angle(-0.4);
    let rotated = render(&mut world, Some(Light));
    assert!(rotated != first && rotated == render(&mut world, None));
    world.resource_mut::<ShadowConfig3d>().cascade_resolution = 256;
    render(&mut world, Some(Cold));
    world.insert_resource(nara_render_3d::RenderQualityTier::Low);
    render(&mut world, Some(Settings));
    let multi_pose = |x| MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(x, -0.3, -12.5)),
        ..Default::default()
    };
    let instances = MultiMesh3dInstances::new(vec![multi_pose(-1.)]).unwrap();
    let group = world.spawn(MultiMesh3d::new(mesh.0, instances)).id();
    let before = render(&mut world, Some(Casters));
    assert!(before == render(&mut world, None));
    world
        .get_mut::<MultiMesh3d>(group)
        .unwrap()
        .instances
        .set_range(0, &[multi_pose(-0.5)])
        .unwrap();
    let after = render(&mut world, Some(Casters));
    assert!(before != after && after == render(&mut world, None));
    world.entity_mut(blocker).insert(nara_render_3d::ShaderMaterial3d::from_wgsl_with_options(
        "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement { return VertexDisplacement(vec3f(0.1 * sin(input.time_seconds),0.0,0.0),input.world_normal,input.world_tangent); }",
        nara_render_3d::Material3dOptions { vertex_bounds_padding: 0.1, ..Default::default() }).unwrap());
    render(&mut world, Some(Animated));
    render(&mut world, Some(Animated));
    world.despawn(blocker);
    render(&mut world, Some(Animated));
    render(&mut world, None);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn csm_feature_stability_compacts_dirty_layers_and_renders_far_shadow_proxy() {
    use nara_render_3d::{
        CascadeRedraw, GpuDrivenConfig, GpuDrivenMode, MultiMeshLod3d, ShadowStability,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    struct Caster {
        revision: Arc<AtomicU64>,
        calls: Arc<Mutex<[usize; 3]>>,
    }
    impl RenderFeature3d for Caster {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor {
                flags: nara_render_3d::FeatureFlags::CAST_SHADOWS,
                ..nara_render_3d::FeatureDescriptor::new(
                    nara_render_3d::RenderFeature3dStage::AfterOpaque,
                )
            }
        }
        fn shadow_stability(&self, layer: &RenderFeature3dShadowCasterView<'_>) -> ShadowStability {
            match layer.cascade_index {
                0 => ShadowStability::Dynamic,
                1 => ShadowStability::Inactive,
                _ => ShadowStability::Stable {
                    revision: self.revision.load(Ordering::Relaxed),
                    bounds: nara_core::Aabb3d::new(Vec3::splat(-16.), Vec3::ONE).unwrap(),
                },
            }
        }
        fn prepare_shadow_cascade(
            &mut self,
            layer: &RenderFeature3dShadowCasterView<'_>,
            _: &mut RenderFeature3dPrepare<'_, '_>,
            _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.calls.lock().unwrap()[layer.cascade_index] += 1;
            Ok(())
        }
        fn draw(
            &mut self,
            _: &mut wgpu::RenderPass<'_>,
            _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }
    let (mut world, _, mut view) = oblique_cascade_scene();
    let extent = Extent2d::new(256, 256).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    view.viewport = ViewportRect::from_extent(extent).unwrap();
    view.target = RenderTarget::Image(image.image());
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(4., 4., 0.1)).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 14.),
    ));
    let pose = |x| MultiMesh3dInstance {
        transform: Affine3A::from_translation(Vec3::new(x, 0.65, -12.8)),
        ..Default::default()
    };
    let mesh = geometry::cuboid(Vec3::splat(0.18)).unwrap();
    let levels = [1., 2.].map(|min_distance| MultiMeshLod3d {
        material: None,
        mesh: mesh.clone().into(),
        min_distance,
        max_screen_fraction: None,
    });
    let group = world
        .spawn(
            MultiMesh3d::from_mesh(mesh, MultiMesh3dInstances::new(vec![pose(0.3)]).unwrap())
                .with_lods(levels),
        )
        .id();
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    let gpu = crate::request_gpu();
    eprintln!("CSM adapter {:?}", gpu.adapter().get_info());
    let mut renderer = Renderer::new(gpu.clone());
    let pipeline = nara_render_core::ViewPipelineId::RENDER_3D;
    let mut pass = Gpu3dPass::default();
    let revision = Arc::new(AtomicU64::new(1));
    let calls = Arc::new(Mutex::new([0; 3]));
    pass.register_feature(Caster {
        revision: revision.clone(),
        calls: calls.clone(),
    });
    renderer
        .passes_mut()
        .register_view_pass(pipeline, pass)
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut frame = 0;
    let mut render = |world: &mut World, reason, commands: u32| {
        spatial.run(world);
        frame += 1;
        let packet = cascade_frame(image, view, generation, frame, Vec3::ZERO);
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        renderer.poll_gpu().unwrap();
        let stats = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap()
            .cascade_stats(view.id)
            .unwrap();
        eprintln!(
            "CSM feature frame {frame}: {stats:?} buffers={} textures={}",
            report.work.created_buffer_calls, report.work.created_texture_calls
        );
        assert_eq!(stats.reasons[2], reason);
        let redraw = u8::from(reason.is_some());
        assert_eq!(stats.reused_cascades, [0, 0, 1 - redraw]);
        assert_eq!(
            std::mem::take(&mut *calls.lock().unwrap()),
            [1, 0, redraw as usize]
        );
        if commands > 0 {
            assert_eq!(stats.prepared_layers, [1, 1, redraw]);
            let instances = world
                .get::<MultiMesh3d>(group)
                .unwrap()
                .visible_instances()
                .len() as u32;
            let work = [commands, 1 + instances, commands];
            assert_eq!(
                stats.cull_work,
                [work, work, if redraw == 1 { work } else { [0; 3] }]
            );
        } else {
            assert_eq!(stats.cull_work, [[0; 3]; 3]);
        }
        if frame == 2 {
            // The second transaction owns a distinct final page and copies the retained C2.
            assert!(reason.is_none());
            assert_eq!(report.work.created_buffer_calls, 0);
            assert!(stats.final_page_allocated);
            assert_eq!(report.work.created_texture_calls, 1);
            assert_eq!(
                stats.copy_bytes,
                [0, 0, u64::from(CASCADE_RESOLUTION).pow(2) * 4]
            );
        } else if reason.is_none() {
            assert!(!stats.final_page_allocated);
            assert_eq!(report.work.created_buffer_calls, 0);
            assert_eq!(report.work.created_texture_calls, 0);
        }
        pixels
    };
    let original = render(&mut world, Some(CascadeRedraw::Cold), 4);
    assert!(original == render(&mut world, None, 4));
    assert!(original == render(&mut world, None, 4));
    revision.store(2, Ordering::Relaxed);
    assert!(original == render(&mut world, Some(CascadeRedraw::Casters), 4));
    let proxy = geometry::cuboid(Vec3::new(0.85, 0.8, 0.2)).unwrap();
    world.get_mut::<MultiMesh3d>(group).unwrap().shadow_proxy = Some(proxy.into());
    let shadow = render(&mut world, Some(CascadeRedraw::Casters), 5);
    assert!(
        original
            .iter()
            .zip(&shadow)
            .filter(|(a, b)| a[0].saturating_sub(b[0]) > 20)
            .count()
            > 100
    );
    capture_pixels("csm-base", MsaaSamples::Off, extent, &original);
    capture_pixels("csm-proxy", MsaaSamples::Off, extent, &shadow);
    assert!(shadow == render(&mut world, None, 4));
    world
        .get_mut::<MultiMesh3d>(group)
        .unwrap()
        .instances
        .set_range(0, &[pose(0.85)])
        .unwrap();
    let moved = render(&mut world, Some(CascadeRedraw::Casters), 5);
    assert!(moved != shadow && moved == render(&mut world, None, 4));
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::CpuDirect));
    assert!(moved == render(&mut world, Some(CascadeRedraw::Settings), 0));
    assert!(moved == render(&mut world, None, 0));

    // The distant instance fits the ordinary mesh but overflows the wider proxy.
    // The visible instance must now cast exactly the original shadow in both paths.
    world.get_mut::<MultiMesh3d>(group).unwrap().instances =
        MultiMesh3dInstances::new(vec![pose(0.3), proxy_outlier()]).unwrap();
    assert!(original == render(&mut world, Some(CascadeRedraw::Casters), 0));
    world.insert_resource(GpuDrivenConfig::new(GpuDrivenMode::Indirect));
    assert!(original == render(&mut world, Some(CascadeRedraw::Settings), 4));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shadow_feature_receives_the_native_relative_cascade_projection() {
    use nara_render_data_3d::view_geometry::rebase_projection;
    use nara_scene::WorldOriginOffset3d;

    struct Sample {
        relative: Mat4,
        shifted: Mat4,
        reconstructed: Mat4,
    }

    struct Caster(Arc<Mutex<Vec<Sample>>>);

    impl RenderFeature3d for Caster {
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            nara_render_3d::FeatureDescriptor {
                flags: nara_render_3d::FeatureFlags::CAST_SHADOWS,
                ..nara_render_3d::FeatureDescriptor::new(
                    nara_render_3d::RenderFeature3dStage::AfterOpaque,
                )
            }
        }

        fn prepare_shadow_cascade(
            &mut self,
            cascade: &RenderFeature3dShadowCasterView<'_>,
            _: &mut RenderFeature3dPrepare<'_, '_>,
            _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            let origin = cascade.camera.raster_origin();
            let mut samples = self.0.lock().unwrap();
            assert_eq!(cascade.cascade_index, samples.len());
            samples.push(Sample {
                relative: cascade.clip_from_origin(origin),
                shifted: cascade.clip_from_origin(origin + Vec3::new(2.0, -0.25, 0.5)),
                reconstructed: rebase_projection(cascade.clip_from_origin(Vec3::ZERO), origin),
            });
            Ok(())
        }

        fn draw(
            &mut self,
            _: &mut wgpu::RenderPass<'_>,
            _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let (mut world, image, view) = oblique_cascade_scene();
    let gpu = crate::request_gpu();
    let mut renderer = Renderer::new(gpu);
    let samples = Arc::new(Mutex::new(Vec::new()));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(Caster(Arc::clone(&samples)));
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut render = |world: &World, frame, eye| {
        let packet = cascade_frame(image, view, generation, frame, eye);
        let input = RenderInput::capture(world, packet);
        renderer.render_to_image(world, &input).unwrap();
        let samples = std::mem::take(&mut *samples.lock().unwrap());
        assert_eq!(samples.len(), 3);
        samples
    };
    let eye = Vec3::X * 16_777_216.0;
    let far = render(&world, 1, eye);
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: eye.as_dvec3().to_array(),
        generation: 1,
        last_delta: eye,
    });
    let near = render(&world, 2, Vec3::ZERO);
    assert!(
        far.iter()
            .any(|sample| !sample.relative.abs_diff_eq(sample.reconstructed, 1e-3))
    );
    for (far, near) in far.into_iter().zip(near) {
        assert!(far.relative.abs_diff_eq(near.relative, 1e-6));
        assert!(far.shifted.abs_diff_eq(near.shifted, 1e-6));
    }
    renderer.check_errors().unwrap();
}
