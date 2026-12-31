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
    gpu::{GpuContext, RenderInput, Renderer, WgpuRenderError, post_process::HdrSettings},
};
use nara_render_data::RenderLayers;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{Transform, propagate_spatial, register_spatial},
};

use crate::{
    CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples, MultiMesh3d,
    MultiMesh3dInstance, MultiMesh3dInstances, NotShadowCaster, NotShadowReceiver, PointLight,
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dShadowCasterView, ShadowConfig3d,
    SpotLight, StandardMaterial, geometry,
    gpu::{
        lod::LodViews,
        readback::{capture_pixels, read_image},
        scene::{SceneWorld, ViewGeometry, ViewVisibility},
    },
};

use super::{CASCADE_COUNT, Cascades};
use nara_render_data_3d::view_geometry::rebase_projection;

const CASCADE_RESOLUTION: u32 = 128;
const CASCADE_PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 3.2,
    near: 0.25,
    far: 16.0,
};

fn oblique_cascade_scene() -> (World, RenderImagePacket, ExtractedView) {
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: CASCADE_RESOLUTION,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(0.51) * Quat::from_rotation_x(-0.63),
            ..Default::default()
        },
    ));
    let extent = Extent2d::new(32, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        world.spawn(HdrSettings::linear()).id(),
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        CASCADE_PROJECTION
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap(),
        0,
        Some(Color::BLACK),
    );
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    (world, image, view)
}

fn cascade_frame(
    image: RenderImagePacket,
    view: ExtractedView,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    eye: Vec3,
) -> RenderFramePacket {
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        mapping: CASCADE_PROJECTION
            .view_mapping(Mat4::from_translation(eye), view.viewport)
            .unwrap()
            .into(),
        ..view
    });
    build_image_render_frame_packet(generation, frame, &views, image)
        .unwrap()
        .unwrap()
}

fn fit_scene(scene: &mut SceneWorld, world: &World, packet: &RenderFramePacket) -> Cascades {
    let mut target = Default::default();
    scene.capture(&mut target, world, packet, false, &LodViews::default());
    let scene = &scene.view(&target);
    let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
    Cascades::new(
        scene,
        camera,
        &super::CascadeProjection::new(camera, target.shadow_config).unwrap(),
        &ViewVisibility::default(),
        CASCADE_RESOLUTION,
        &[],
    )
    .unwrap()
}

fn proxy_outlier() -> MultiMesh3dInstance {
    MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(
            Vec3::new(1.0e38, 0.1, 0.1),
            Quat::IDENTITY,
            Vec3::X * 3.25e38,
        ),
        ..Default::default()
    }
}

#[test]
fn mixed_proxy_overflow_selects_and_fits_the_ordinary_mesh() {
    let (mut world, image, view) = oblique_cascade_scene();
    let packet = cascade_frame(
        image,
        view,
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Vec3::ZERO,
    );
    let mut scene = SceneWorld::default();
    let light = fit_scene(&mut scene, &world, &packet).toward_light();
    let normal = MultiMesh3dInstance {
        transform: Affine3A::from_translation(light * 48.0 - Vec3::Z * 13.0),
        ..Default::default()
    };
    let owner = world
        .spawn(MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::splat(0.18)).unwrap(),
            MultiMesh3dInstances::new(vec![normal, proxy_outlier()]).unwrap(),
        ))
        .id();
    let ordinary = fit_scene(&mut scene, &world, &packet);
    world.get_mut::<MultiMesh3d>(owner).unwrap().shadow_proxy =
        Some(geometry::cuboid(Vec3::ONE).unwrap().into());
    let fallback = fit_scene(&mut scene, &world, &packet);
    assert_eq!(scene.instances.proxy_padding(owner), f32::INFINITY);
    assert!(scene.instances.shadow_proxy(owner).is_none());
    assert_eq!(fallback.matrices[2].relative, ordinary.matrices[2].relative);
    world
        .get_mut::<MultiMesh3d>(owner)
        .unwrap()
        .instances
        .set_range(1, &[normal])
        .unwrap();
    let recovered = fit_scene(&mut scene, &world, &packet);
    assert!(scene.instances.shadow_proxy(owner).is_some());
    assert!(recovered.inverse_depth_spans[2] < ordinary.inverse_depth_spans[2]);
}

#[test]
fn bucket_overflow_preserves_cold_cascade_depth_for_normal_and_proxy_bounds() {
    use nara_core::Aabb3d;
    // A positive camera Y overflows the unpadded box during rebasing. With a
    // zero origin the box survives rebasing, but proxy expansion still overflows.
    for eye in [Vec3::Y * 8.0, Vec3::ZERO] {
        let (mut world, image, view) = oblique_cascade_scene();
        let packet = cascade_frame(
            image,
            view,
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            eye,
        );
        let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
        let fit = |scene: &mut SceneWorld, world: &World| fit_scene(scene, world, &packet);
        let mut scene = SceneWorld::default();
        let empty = fit(&mut scene, &world);
        let normal = eye - Vec3::Z * 13.0 + empty.toward_light() * 48.0;
        let at = |position| MultiMesh3dInstance {
            transform: Affine3A::from_translation(position),
            ..Default::default()
        };
        let mut records = vec![at(normal); 65];
        let anchor = |x| at(Vec3::new(normal.x - x, 0.0, normal.z));
        records[0] = anchor(100.0);
        records[1] = MultiMesh3dInstance {
            bounds: Aabb3d::new(Vec3::new(-0.5, -f32::MAX, -0.5), Vec3::splat(0.5)),
            ..anchor(11.0)
        };
        let mut host = MultiMesh3d::from_mesh(
            geometry::cuboid(Vec3::ONE).unwrap(),
            MultiMesh3dInstances::new(records).unwrap(),
        );
        if eye == Vec3::ZERO {
            host = host.with_shadow_proxy(geometry::cuboid(Vec3::splat(5.0)).unwrap());
        }
        let owner = world.spawn(host).id();
        fit(&mut scene, &world);
        // Shrinking the host pins the old grid. A cold grid separates the pair.
        world
            .get_mut::<MultiMesh3d>(owner)
            .unwrap()
            .instances
            .set_range(0, &[anchor(80.0)])
            .unwrap();
        let warm = fit(&mut scene, &world);
        let mut fresh = SceneWorld::default();
        let cold = fit(&mut fresh, &world);
        assert_eq!(
            scene.instances.multi_caster_buckets(owner).unwrap().len(),
            2
        );
        assert_eq!(
            fresh.instances.multi_caster_buckets(owner).unwrap().len(),
            3
        );
        let merged = scene.instances.multi_caster_buckets(owner).unwrap()[1];
        assert!(merged.contains(normal));
        if eye == Vec3::ZERO {
            let padding = scene.instances.shadow_proxy(owner).unwrap().padding;
            assert!(padding > 0.0 && super::pad_vertex_bounds(merged, padding).is_none());
        } else {
            assert!(
                merged
                    .transformed(Affine3A::from_translation(-camera.relative_origin(None)))
                    .is_none()
            );
        }
        assert!(cold.inverse_depth_spans[2] < empty.inverse_depth_spans[2]);
        assert_eq!(warm.inverse_depth_spans[2], cold.inverse_depth_spans[2]);
        assert_eq!(warm.matrices[2].relative, cold.matrices[2].relative);
        if eye != Vec3::ZERO {
            assert_eq!(warm.inverse_depth_spans, cold.inverse_depth_spans);
        }
    }
}

#[test]
fn cascade_texel_phase_survives_an_oblique_non_texel_rebase() {
    let (mut world, image, view) = oblique_cascade_scene();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let delta = Vec3::new(50_000.375, -202.5, 427.25);
    let mut origin = WorldOriginOffset3d {
        accumulated_offset: [8e9, -4e9, 6e9],
        ..Default::default()
    };
    let mut scene = SceneWorld::default();
    let mut sample = |frame, eye, origin| {
        world.insert_resource(origin);
        let packet = cascade_frame(image, view, generation, frame, eye);
        let mut target = Default::default();
        scene.capture(&mut target, &world, &packet, false, &LodViews::default());
        let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
        Cascades::new(
            &scene.view(&target),
            camera,
            &super::CascadeProjection::new(camera, target.shadow_config).unwrap(),
            &ViewVisibility::default(),
            CASCADE_RESOLUTION,
            &[],
        )
        .unwrap()
    };
    let before = sample(1, delta, origin);
    origin.accumulated_offset = origin.local_to_world_f64(delta);
    let after = sample(2, Vec3::ZERO, origin);
    let light_from_world = look_to_mat4(Vec3::ZERO, before.light_direction, Vec3::Y);
    let light_delta = light_from_world.transform_vector3(delta).truncate();
    assert!(before.light_direction.abs().min_element() > 0.1);
    assert_eq!(before.texel_sizes, after.texel_sizes);
    assert!(before.texel_sizes.iter().any(|texel| {
        let shift = light_delta / *texel;
        (shift - shift.round()).abs().max_element() > 0.2
    }));
    for (before, after) in before.matrices.into_iter().zip(after.matrices) {
        assert!(before.relative.abs_diff_eq(after.relative, 1e-6));
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn shadow_feature_receives_the_native_relative_cascade_projection() {
    struct Sample {
        relative: Mat4,
        shifted: Mat4,
        reconstructed: Mat4,
    }

    struct Caster(Arc<Mutex<Vec<Sample>>>);

    impl RenderFeature3d for Caster {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: crate::FeatureFlags::CAST_SHADOWS,
                ..crate::FeatureDescriptor::new(crate::RenderFeature3dStage::AfterOpaque)
            }
        }

        fn prepare_shadow_cascade(
            &mut self,
            cascade: &RenderFeature3dShadowCasterView<'_>,
            _: &mut RenderFeature3dPrepare<'_, '_>,
            _board: &mut crate::ViewBlackboard<'_, '_>,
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
            _board: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    let (mut world, image, view) = oblique_cascade_scene();
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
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
        assert_eq!(samples.len(), CASCADE_COUNT);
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
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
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
            world.insert_resource(crate::ShadowFilterMode::Pcss {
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
            world.entity_mut(receiver).insert(crate::DetailLayer3d {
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
            world.entity_mut(receiver).remove::<crate::DetailLayer3d>();
            world.remove_resource::<crate::ShadowFilterMode>();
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
        world.insert_resource(crate::GpuDrivenConfig::new(crate::GpuDrivenMode::CpuDirect));
        world
            .get_mut::<MultiMesh3d>(multi)
            .unwrap()
            .lods
            .push(crate::MultiMeshLod3d {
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
        world.remove_resource::<crate::GpuDrivenConfig>();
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
fn camera_layers_isolate_geometry_and_lights_with_overflowing_shadow_atlases() {
    let mut world = World::new();
    let config = ShadowConfig3d {
        cascade_resolution: 64,
        local_shadow_resolution: 32,
        ..Default::default()
    };
    world.insert_resource(config);
    let extent = Extent2d::new(128, 64).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    let mesh = geometry::quad(Vec2::new(0.6, 1.4)).unwrap();
    for (side, layers, x, color) in [
        (0, RenderLayers::DEFAULT, -0.5, Color::rgb(1.0, 0.0, 0.0)),
        (1, RenderLayers::layer(4), 0.5, Color::rgb(0.0, 1.0, 0.0)),
    ] {
        let camera = world
            .spawn((
                crate::Camera::pbr_3d().with_render_layers(layers),
                HdrSettings::linear(),
            ))
            .id();
        let receiver = world
            .spawn((
                Mesh3d::from_mesh(Arc::clone(&mesh)),
                Transform::from_translation(Vec3::X * x),
            ))
            .id();
        let sun = world
            .spawn(DirectionalLight {
                color,
                intensity: 0.2,
                shadows_enabled: true,
            })
            .id();
        if side != 0 {
            for entity in [receiver, sun] {
                world.entity_mut(entity).insert(layers);
            }
        }
        for _ in 0..if side == 0 { 70 } else { 1 } {
            world.spawn((
                SpotLight {
                    color,
                    intensity: if side == 0 { 0.04 } else { 2.8 },
                    shadows_enabled: true,
                    ..Default::default()
                },
                Transform::from_translation(Vec3::new(x, 0.0, 1.0)),
                layers,
            ));
        }
        let viewport = ViewportRect::new(side * 64, 0, 64, 64).unwrap();
        let mapping = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::from_translation(Vec3::Z * 3.0), viewport)
        .unwrap();
        views.push(ExtractedView {
            view_layers: layers.mask(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: mapping.into(),
            order: side as i32,
            load: if side == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
        });
    }
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut render = |world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, report) = renderer.render_to_image(world, &input).unwrap();
        assert_eq!(report.world_instances(input.packet().target()), 2);
        read_image(&gpu, &output)
    };
    let shadowed = render(&world, 1);
    world.insert_resource(ShadowConfig3d {
        local_shadow_budget: 0,
        ..config
    });
    let unshadowed = render(&world, 2);
    assert!(render(&world, 3) == unshadowed);
    world
        .entity_mut(views.as_slice()[0].camera_entity)
        .insert(crate::CameraLightingCut3d::default());
    assert!(render(&world, 4) == unshadowed);
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    let [a, b] = views.as_slice() else {
        unreachable!()
    };
    assert_eq!(
        pass.cascade_stats(a.id).unwrap().reasons[2],
        Some(crate::CascadeRedraw::Cut)
    );
    assert_eq!(pass.cascade_stats(b.id).unwrap().reused_cascades, [0, 0, 1]);
    assert_ne!(
        pass.csm.submitted(a.id).unwrap().depth.id.id(),
        pass.csm.submitted(b.id).unwrap().depth.id.id()
    );
    let pixel = |x: usize| 32 * 128 + x;
    let red = shadowed[pixel(16)];
    let green = shadowed[pixel(112)];
    assert!(red[0] > 100 && red[1..3] == [0, 0], "{red:?}");
    assert!(
        green[1] > 100 && green[0] == 0 && green[2] == 0,
        "{green:?}"
    );
    assert_eq!(shadowed[pixel(48)], [0, 0, 0, 255]);
    assert_eq!(shadowed[pixel(80)], [0, 0, 0, 255]);
    for (x, channel) in [(16, 0), (112, 1)] {
        assert!(shadowed[pixel(x)][channel].abs_diff(unshadowed[pixel(x)][channel]) <= 2);
    }
    renderer.check_errors().unwrap();

    capture_pixels("camera-layers", MsaaSamples::Off, extent, &shadowed);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn persistent_csm_reuses_far_depth_and_invalidates_on_cuts_sun_and_casters() {
    use crate::{CameraCut3d, CameraLightingCut3d, CascadeRedraw::*};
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
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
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
        if reason.is_none() {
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
    world.insert_resource(crate::RenderQualityTier::Low);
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
    world.entity_mut(blocker).insert(crate::ShaderMaterial3d::from_wgsl_with_options(
        "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement { return VertexDisplacement(vec3f(0.1 * sin(input.time_seconds),0.0,0.0),input.world_normal,input.world_tangent); }",
        crate::Material3dOptions { vertex_bounds_padding: 0.1, ..Default::default() }).unwrap());
    render(&mut world, Some(Animated));
    render(&mut world, Some(Animated));
    world.despawn(blocker);
    render(&mut world, Some(Animated));
    render(&mut world, None);
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn csm_idle_asset_plugin_preserves_textured_rows_and_retires_removed_camera() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetServer, Assets, RuntimeAssetSource, TextureRef,
        cooked::{NpakArchive, encode_npak},
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
        model::AlphaMode,
    };
    use nara_render_core::{ViewPipelineId, gpu::RenderViewPass};
    use nara_scene::spatial::SpatialPlugin;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin)).unwrap();
    let archive = NpakArchive::from_bytes(encode_npak(&[]).unwrap()).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(Arc::new(archive)))
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_anonymous::<ImageAsset>()
        .unwrap();
    let texel = |alpha| {
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255, 255, 255, alpha],
        )
        .unwrap()
    };
    world.init_resource::<Assets<ImageAsset>>();
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, texel(255));
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: CASCADE_RESOLUTION,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        Transform::default(),
    ));
    let (_, image, mut view) = oblique_cascade_scene();
    view.camera_entity = world
        .spawn((crate::Camera::pbr_3d(), HdrSettings::linear()))
        .id();
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 13.),
        StandardMaterial::default()
            .alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
            .base_color_texture(TextureRef::handle(handle)),
    ));
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    let pipeline = ViewPipelineId::RENDER_3D;
    renderer
        .passes_mut()
        .register_view_pass(pipeline, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut previous = std::sync::Weak::new();
    for frame in 1..=8 {
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        // Exercise the idle mutable borrow even if the loader later elides it.
        world.resource_mut::<AssetServer>().dependency_graph_mut();
        match frame {
            4 => {
                world
                    .resource_mut::<Assets<ImageAsset>>()
                    .insert(handle, texel(255));
            }
            5 => {
                world
                    .resource_mut::<Assets<ImageAsset>>()
                    .insert(handle, texel(0));
            }
            7 => world.resource_mut::<ShadowConfig3d>().cascade_resolution *= 2,
            _ => {}
        }
        let input = RenderInput::capture(
            world,
            cascade_frame(image, view, generation, frame, Vec3::ZERO),
        );
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        let pixels = read_image(&gpu, &output);
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap();
        let cache = pass.csm.submitted(view.id).unwrap();
        let reason = match frame {
            1 | 7 => Some(super::CascadeRedraw::Cold),
            5 => Some(super::CascadeRedraw::Casters),
            _ => None,
        };
        eprintln!(
            "idle asset frame {frame}, mesh calls {}, {:?}",
            pass.scene.instances.mesh_calls, cache.stats
        );
        assert_eq!(pass.scene.instances.mesh_calls, usize::from(frame == 1));
        assert_eq!(cache.stats.reasons[2], reason);
        assert_eq!(cache.stats.reused_cascades[2], u8::from(reason.is_none()));
        assert_eq!(pixels.iter().any(|p| p[0] > 0), frame < 5);
        if frame == 7 {
            assert!(previous.upgrade().is_none());
        }
        previous = Arc::downgrade(&cache.depth);
        assert!(pass.csm.take_recycled(view.id).is_none());
    }
    let world = app.world_mut().unwrap();
    world
        .entity_mut(view.camera_entity)
        .remove::<crate::Camera>();
    assert!(world.get_entity(view.camera_entity).is_ok());
    let pass = renderer
        .passes_mut()
        .view_pass_mut::<Gpu3dPass>(pipeline)
        .unwrap();
    for submitted in [false, true] {
        pass.begin_frame_extraction(world, &[], false);
        pass.finish_frame_extraction(submitted);
        assert_eq!(pass.cascade_stats(view.id).is_none(), submitted);
        assert_eq!(previous.upgrade().is_none(), submitted);
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn csm_pending_write_blocks_reuse_and_abort_releases_staged_depth() {
    use nara_render_core::{ViewPipelineId, gpu::RenderViewPass};
    let (mut world, image, view) = oblique_cascade_scene();
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        Transform::from_translation(Vec3::NEG_Z * 13.),
    ));
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    let pipeline = ViewPipelineId::RENDER_3D;
    renderer
        .passes_mut()
        .register_view_pass(pipeline, Gpu3dPass::default())
        .unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut held = None;
    for frame in 1..=4 {
        let packet = cascade_frame(image, view, generation, frame, Vec3::ZERO);
        let input = RenderInput::capture(&world, packet.clone());
        let (_output, _) = renderer.render_to_image(&world, &input).unwrap();
        let pass = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(pipeline)
            .unwrap();
        let mut sample = pass.csm.submitted(view.id).unwrap().clone();
        let reason = match frame {
            1 => Some(super::CascadeRedraw::Cold),
            2 => Some(super::CascadeRedraw::Unverified),
            _ => None,
        };
        assert_eq!(sample.stats.reasons[2], reason);
        let temporal = crate::ViewTemporalContext {
            prev_world_to_clip: Mat4::IDENTITY,
            prev_relative_world_to_clip: Mat4::IDENTITY,
            prev_origin: Vec3::ZERO,
            prev_forward: Vec3::NEG_Z,
            world_origin_offset: [0.; 3],
            time_seconds: 0.,
            delta_seconds: 0.,
            frame_index: frame as u32 - 1,
            reset_geometry: false,
            reset_lighting: false,
            target: packet.temporal_target(),
            target_sequence: frame,
        };
        if frame <= 2 {
            // Reproduce the WebGPU verification window on native by holding the write token.
            let token = Arc::new(());
            sample.pending = Arc::downgrade(&token);
            pass.csm.stage(&packet, &view, temporal, sample);
            pass.csm.finish(&packet, true);
            pass.csm.take_recycled(view.id);
            held = (frame == 1).then_some(token);
        } else if frame == 3 {
            assert!(held.is_none());
            let old = Arc::downgrade(&sample.depth);
            sample.depth = Arc::new(super::Depth {
                view: sample.depth.view.clone(),
                layers: sample.depth.layers.clone(),
                id: Default::default(),
            });
            let temporary = Arc::downgrade(&sample.depth);
            pass.csm.stage(&packet, &view, temporal, sample);
            pass.abort_frame();
            assert!(temporary.upgrade().is_none());
            assert!(old.upgrade().is_some());
            assert!(pass.csm.take_recycled(view.id).is_none());
        }
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn csm_feature_stability_compacts_dirty_layers_and_renders_far_shadow_proxy() {
    use crate::{CascadeRedraw, GpuDrivenConfig, GpuDrivenMode, MultiMeshLod3d, ShadowStability};
    use std::sync::atomic::{AtomicU64, Ordering};
    struct Caster {
        revision: Arc<AtomicU64>,
        calls: Arc<Mutex<[usize; 3]>>,
    }
    impl RenderFeature3d for Caster {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: crate::FeatureFlags::CAST_SHADOWS,
                ..crate::FeatureDescriptor::new(crate::RenderFeature3dStage::AfterOpaque)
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
            _: &mut crate::ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.calls.lock().unwrap()[layer.cascade_index] += 1;
            Ok(())
        }
        fn draw(
            &mut self,
            _: &mut wgpu::RenderPass<'_>,
            _: &mut crate::ViewBlackboard<'_, '_>,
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
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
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
        if reason.is_none() {
            assert_eq!(
                (
                    report.work.created_buffer_calls,
                    report.work.created_texture_calls
                ),
                (0, 0)
            );
        }
        pixels
    };
    let original = render(&mut world, Some(CascadeRedraw::Cold), 4);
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
fn directional_filter_round_trips_through_view_padding() {
    use crate::ShadowFilterMode;
    use bytemuck::Zeroable;
    let (mut world, image, view) = oblique_cascade_scene();
    let packet = cascade_frame(
        image,
        view,
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Vec3::ZERO,
    );
    let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
    let mut scene = SceneWorld::default();
    let mut data = super::ViewData::zeroed();
    assert_eq!(ShadowFilterMode::default(), ShadowFilterMode::Pcf);
    for (mode, expected) in [
        (None, [0.0; 2]),
        (
            Some(ShadowFilterMode::Pcss {
                light_angular_radius: 0.00465,
                pcss_penumbra_scale: 1.5,
            }),
            [0.00465, 1.5],
        ),
        (
            Some(ShadowFilterMode::Pcss {
                light_angular_radius: f32::NAN,
                pcss_penumbra_scale: 1.0,
            }),
            [0.0; 2],
        ),
        (Some(ShadowFilterMode::Pcf), [0.0; 2]),
    ] {
        if let Some(mode) = mode {
            world.insert_resource(mode);
        }
        let cascades = fit_scene(&mut scene, &world, &packet);
        cascades.write_view(&mut data, camera);
        let decoded: &super::ViewData = bytemuck::from_bytes(bytemuck::bytes_of(&data));
        assert_eq!(decoded.shadow_texel_sizes[..3], cascades.texel_sizes);
        assert_eq!(
            decoded.shadow_inverse_depth_spans[..3],
            cascades.inverse_depth_spans
        );
        assert_eq!(
            [
                decoded.shadow_texel_sizes[3],
                decoded.shadow_inverse_depth_spans[3]
            ],
            expected
        );
    }
}

#[test]
fn frozen_static_cascade_shadow_depth_axis_tracks_current_camera_and_matches_feature() {
    use bytemuck::Zeroable;

    let (mut world, image, view) = oblique_cascade_scene();
    let config = ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 24.0,
        static_cascade_cache: true,
        static_cascade_guard_band: 0.25,
        static_cascade_snap_texels: 4,
        ..Default::default()
    };
    world.insert_resource(config);
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let proj = CameraProjection::Perspective {
        fov_y: 0.85,
        near: 0.25,
        far: Some(48.0),
    };
    let make_pkt = |frame, eye: Vec3| {
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            mapping: proj
                .view_mapping(Mat4::from_translation(eye), view.viewport)
                .unwrap()
                .into(),
            ..view
        });
        build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap()
    };

    let mut scene = SceneWorld::default();
    let eye0 = Vec3::new(0.0, 2.0, 0.0);
    let pkt0 = make_pkt(1, eye0);
    let mut target = Default::default();
    scene.capture(&mut target, &world, &pkt0, false, &LodViews::default());
    let cam0 = ViewGeometry::new(pkt0.views()[0].mapping_3d().unwrap()).unwrap();
    let c0 = Cascades::new_with_cache(
        &scene.view(&target),
        (cam0, target.world_origin),
        &super::CascadeProjection::new(cam0, target.shadow_config).unwrap(),
        &ViewVisibility::default(),
        config.cascade_resolution,
        &[],
        None,
    )
    .unwrap();
    assert!(c0.frozen[0].is_some());
    assert_eq!(c0.matrices[0].origin, eye0);

    let hint = super::StaticPlanHint {
        resolution: config.cascade_resolution,
        config,
        light_entity: target.lighting(RenderLayers::DEFAULT).sun_entity(),
        light_direction: c0.light_direction,
        filter: c0.filter,
        pcss: c0.pcss,
        visibility: ViewVisibility::default(),
        frozen: c0.frozen,
    };

    // Walk camera forward along its view direction (-Z) strictly inside C0's guard band.
    let eye1 = eye0 + Vec3::new(0.0, 0.0, -0.35);
    let pkt1 = make_pkt(2, eye1);
    let mut target = Default::default();
    scene.capture(&mut target, &world, &pkt1, false, &LodViews::default());
    let cam1 = ViewGeometry::new(pkt1.views()[0].mapping_3d().unwrap()).unwrap();
    let c1 = Cascades::new_with_cache(
        &scene.view(&target),
        (cam1, target.world_origin),
        &super::CascadeProjection::new(cam1, target.shadow_config).unwrap(),
        &ViewVisibility::default(),
        config.cascade_resolution,
        &[],
        Some(&hint),
    )
    .unwrap();

    // Verify C0 projection stayed frozen at eye0 (!= eye1).
    assert_eq!(
        c1.matrices[0].origin, eye0,
        "C0 projection must remain frozen at eye0 inside guard band"
    );
    assert_ne!(eye0, eye1);

    // Write ViewData for current camera origin AND an offset origin, and verify receiver depth
    // computed from `shadow_depth_axis` matches current camera & RenderFeature3d identically!
    let feat_axis = cam1
        .depth_axis
        .extend(-cam1.near_center.dot(cam1.depth_axis));
    for data_origin in [eye1, eye1 + Vec3::new(3.0, -1.5, 2.25)] {
        let mut data = super::ViewData::zeroed();
        data.camera_world_origin = data_origin.extend(0.0).to_array();
        c1.write_view(&mut data, cam1);
        let axis = nara_core::Vec4::from_array(data.shadow_depth_axis);

        for sample_world in [
            eye1 + Vec3::new(0.0, 0.0, -1.0),
            eye1 + Vec3::new(0.5, -0.25, -5.0),
            eye1 + Vec3::new(-1.0, 0.75, -14.0),
            eye1 + Vec3::new(0.0, 0.0, -23.5),
        ] {
            let rel = sample_world - data_origin;
            let main_depth = rel.extend(1.0).dot(axis);
            let feat_depth = sample_world.extend(1.0).dot(feat_axis);
            let cam_depth = cam1.distance(sample_world);
            assert!(
                (main_depth - cam_depth).abs() < 1e-4,
                "main shadow_depth_axis drifted from current camera depth: main={main_depth} cam={cam_depth}"
            );
            assert!(
                (main_depth - feat_depth).abs() < 1e-4,
                "main shadow_depth_axis disagreed with RenderFeature3d depth_axis: main={main_depth} feat={feat_depth}"
            );
        }
    }
}

#[test]
fn exempt_camera_cascades_ignore_world_offset_for_snapping_and_cache() {
    let (mut world, image, view) = oblique_cascade_scene();
    world
        .entity_mut(view.camera_entity)
        .insert(nara_scene::spatial::OriginExempt);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut scene = SceneWorld::default();
    let mut sample = |frame, offset| {
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: offset,
            ..Default::default()
        });
        let packet = cascade_frame(image, view, source, frame, Vec3::ZERO);
        let mut target = Default::default();
        scene.capture(&mut target, &world, &packet, false, &LodViews::default());
        let camera = ViewGeometry::new(packet.views()[0].mapping_3d().unwrap()).unwrap();
        let basis = target.camera_origin(view.id);
        assert_eq!(basis.accumulated_offset, [0.; 3]);
        Cascades::new_with_cache(
            &scene.view(&target),
            (camera, basis),
            &super::CascadeProjection::new(camera, target.shadow_config).unwrap(),
            &ViewVisibility::default(),
            CASCADE_RESOLUTION,
            &[],
            None,
        )
        .unwrap()
    };
    let before = sample(1, [0.; 3]);
    let after = sample(2, [8192.375, -251.5, 114.]);
    for (a, b) in before.matrices.into_iter().zip(after.matrices) {
        assert_eq!(a.relative, b.relative);
    }
}
