use std::{cell::Cell, sync::Arc};

use nara_core::{Color, Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, Transform3d};

use crate::{
    Camera3d, CameraEntityExclusions3d, Mesh3d, NotShadowCaster, Projection3d, ShadowConfig3d,
    geometry,
};

use super::scratch::{BatchKey, append_batches};
use super::*;

#[test]
fn static_groups_batch_across_gaps_and_other_draws_keep_their_order() {
    let mut indices = vec![42];
    let mut batches = Vec::new();
    let mut scratch = BatchScratch::default();
    let key = |mesh| {
        Some(BatchKey {
            mesh,
            host: None,
            surface: None,
            material: FrameMaterial::Stock,
            layer: DrawLayer::Opaque,
            double_sided: false,
            reflected: false,
            dithered: false,
            indirect: false,
        })
    };
    let mut allocation = None;
    for _ in 0..3 {
        indices.truncate(1);
        append_batches(
            [(7, key(1)), (9, key(2)), (3, key(1)), (6, None), (4, None)]
                .into_iter()
                .map(|(draw, key)| (draw, DrawLayer::Opaque, key, 1)),
            1,
            &mut indices,
            &mut batches,
            &mut scratch.groups,
            &mut scratch.members,
        )
        .unwrap();
        let pointers = (batches.as_ptr(), scratch.members.as_ptr(), indices.as_ptr());
        assert_eq!(*allocation.get_or_insert(pointers), pointers);
        assert_eq!(indices, [42, 7, 3, 9, 6, 4]);
        let commands: Vec<_> = batches
            .iter()
            .map(|batch| (batch.draw, batch.instances.clone()))
            .collect();
        assert_eq!(commands, [(7, 1..3), (9, 3..4), (6, 4..5), (4, 5..6)]);
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn steady_state_does_not_rebatch_for_a_frustum_culled_custom_material() {
    let mut world = World::new();
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    let material = Material3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
    )
    .unwrap();
    let visible = world
        .spawn((Mesh3d::from_mesh(Arc::clone(&mesh)), material.clone()))
        .id();
    world.spawn((
        Mesh3d::from_mesh(mesh),
        material,
        GlobalTransform3d::from_transform(Transform3d::from_translation(Vec3::X * 50.0)),
    ));
    let frame = batch_frame(&mut world);
    let mut scene = Scene::default();
    scene.capture(&world, &frame, false, &crate::gpu::LodViews::default());
    assert_eq!(scene.instances.draws.len(), 2);
    let mut draws = ViewDraws::default();
    for _ in 0..2 {
        draws.prepare(&scene, &frame, None, 0.0);
        assert_eq!(draws.instances.len(), 1);
        let selections = Cell::new(0);
        draws.select_materials(&scene, |entity, material| {
            selections.set(selections.get() + 1);
            if entity == visible {
                FrameMaterial::Custom(material.material_gen())
            } else {
                FrameMaterial::Fallback(material.options().tier)
            }
        });
        assert_eq!(selections.get(), 1, "only the visible material is checked");
    }
}

#[test]
fn camera_visibility_filters_draws_and_shadow_casters_before_batching() {
    let mut world = World::new();
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    let first = world.spawn(Mesh3d::from_mesh(Arc::clone(&mesh))).id();
    let second = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&mesh)),
            RenderLayers::layer(2),
            NotShadowCaster,
        ))
        .id();
    let terrain = world.spawn((Mesh3d::from_mesh(mesh), NotShadowCaster)).id();
    let mut views = ExtractedViews::default();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let projection = Projection3d::Orthographic {
        viewport_height: 2.0,
        near: 0.1,
        far: 20.0,
    };
    let mapping = projection
        .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
        .unwrap();
    let sun = crate::DirectionalLight {
        shadows_enabled: true,
        ..Default::default()
    };
    world.spawn(sun);
    world.spawn((sun, RenderLayers::layer(2)));
    world.insert_resource(ShadowConfig3d {
        shadow_distance: 9.0,
        cascade_overlap: 0.25,
        ..Default::default()
    });
    let cases = [
        (None, None, vec![first, terrain]),
        (Some(RenderLayers::layer(2)), None, vec![second]),
        (Some(RenderLayers::ALL), None, vec![first, second, terrain]),
        (Some(RenderLayers::NONE), None, vec![]),
        (None, Some(first), vec![terrain]),
    ];
    let mut expected = Vec::new();
    for (order, (layers, excluded, entities)) in cases.into_iter().enumerate() {
        let mut camera = world.spawn(Camera3d::default());
        if let Some(layers) = layers {
            camera.insert(layers);
        }
        if let Some(excluded) = excluded {
            camera.insert(CameraEntityExclusions3d([excluded].into()));
        }
        let id = RenderViewId::try_acquire().unwrap();
        expected.push((id, entities));
        views.push(ExtractedView {
            id,
            camera_entity: camera.id(),
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: mapping.into(),
            order: order as i32,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
    }
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let mut scene = Scene::default();
    scene.capture(&world, &frame, false, &crate::gpu::LodViews::default());
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &frame, None, 0.0);
    draws.plan_shadows(&scene, frame.views(), [&[]; 4], 128, |_| false);
    for (id, entities) in expected {
        let view = draws.view(id).unwrap();
        let mut drawn: Vec<_> = view
            .opaque()
            .iter()
            .flat_map(|batch| batch.instances.clone())
            .map(|index| scene.instances.draws[draws.instances[index as usize] as usize].entity)
            .collect();
        let mut expected = entities.clone();
        drawn.sort_unstable();
        expected.sort_unstable();
        assert_eq!(drawn, expected);
        let cascades = view.shadows.cascades.as_ref();
        assert_eq!(cascades.is_some(), entities.contains(&first));
        if let Some(cascades) = cascades {
            let extracted = views.as_slice().iter().find(|view| view.id == id).unwrap();
            let mut gpu = scene.view_data(extracted, view.camera);
            cascades.write_view(&mut gpu, view.camera);
            assert_eq!(gpu.shadow_splits, [3.0, 6.0, 9.0, 0.25]);
        }
    }
}

fn shadow_packet(world: &mut World, image: RenderImagePacket, eyes: &[f32]) -> RenderFramePacket {
    let mut views = ExtractedViews::default();
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let projection = Projection3d::Orthographic {
        viewport_height: 6.,
        near: 0.1,
        far: 60.,
    };
    let target = RenderTarget::Image(image.image());
    for (order, &z) in eyes.iter().enumerate() {
        let camera = world
            .spawn(Camera3d {
                projection,
                target,
                ..Default::default()
            })
            .id();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            target,
            viewport,
            projection
                .view_mapping(Mat4::from_translation(Vec3::Z * z), viewport)
                .unwrap(),
            order as i32,
            Some(Color::BLACK),
        ));
    }
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap()
}
#[test]
fn local_atlas_sharing_compares_effective_caster_lods() {
    use crate::{
        MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d, PointLight,
    };
    for (eyes, scale, share) in [
        ([2., 4.], 1., true),
        ([2., 15.], 1., false),
        ([2., 15.], 0., true),
    ] {
        let mut world = World::new();
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(16, 16).unwrap(),
        )
        .unwrap();
        let packet = shadow_packet(&mut world, image, &eyes);
        let mut multi = MultiMesh3d::from_mesh(
            geometry::quad(Vec2::ONE).unwrap(),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
        );
        multi.lods.push(MultiMeshLod3d {
            mesh: nara_asset::AssetSlot::inline(geometry::quad(Vec2::splat(0.2)).unwrap()),
            min_distance: 8.,
            max_screen_fraction: None,
        });
        world.spawn((multi, crate::StandardMaterial::default()));
        world.spawn((
            PointLight {
                shadows_enabled: true,
                range: 20.,
                ..Default::default()
            },
            GlobalTransform3d::from_transform(Transform3d::from_translation(Vec3::Z)),
        ));
        world.insert_resource(ShadowConfig3d {
            lod_distance_scale: scale,
            ..Default::default()
        });
        let mut scene = Scene::default();
        scene.capture(&world, &packet, false, &crate::gpu::LodViews::default());
        let mut draws = ViewDraws::default();
        draws.prepare(&scene, &packet, None, 0.0);
        draws.plan_shadows(&scene, packet.views(), [&[]; 4], 4096, |_| false);
        assert!(
            packet
                .views()
                .iter()
                .all(|v| draws.view(v.id).unwrap().shadows.local.is_some())
        );
        assert_eq!(
            draws.shared_atlas_owner(&scene).is_some(),
            share,
            "{eyes:?} scale={scale}"
        );
    }
}
#[test]
fn feature_only_lighting_updates_transmission_rtt_when_demand_changes() {
    struct Receiver;
    impl RenderFeature3d for Receiver {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: crate::FeatureFlags::SCENE_LIGHTING,
                ..crate::FeatureDescriptor::new(crate::RenderFeature3dStage::AfterOpaque)
            }
        }
    }
    let mut world = World::new();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let packet = shadow_packet(&mut world, image, &[0.]);
    let transform = |p| GlobalTransform3d::from_transform(Transform3d::from_translation(p));
    world.spawn((
        crate::SpotLight {
            shadows_enabled: true,
            range: 12.,
            ..Default::default()
        },
        transform(Vec3::X * 5.),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        transform(Vec3::new(5., 0., -4.)),
        crate::StandardMaterial::default()
            .transmission(0.7)
            .base_color_texture(nara_asset::TextureRef::render_target(image.image())),
    ));
    let mut scene = Scene::default();
    scene.capture(&world, &packet, false, &crate::gpu::LodViews::default());
    let features: Vec<Box<dyn RenderFeature3d>> = vec![Box::new(Receiver)];
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &packet, None, 0.0);
    for enabled in [false, true, false] {
        draws.plan_shadows(
            &scene,
            packet.views(),
            [if enabled { &features } else { &[] }, &[], &[], &[]],
            4096,
            |_| false,
        );
        let mut reads = Vec::new();
        super::super::frame_images::declare(&scene, &draws, &mut |t| reads.push(t)).unwrap();
        assert_eq!(reads, if enabled { vec![image.image()] } else { vec![] });
    }
}

#[test]
fn too_small_projected_handles_perspective_ortho_near_plane_and_zero_threshold() {
    let extent = Extent2d::new(1000, 1000).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let size = [1000.0, 1000.0];

    let ortho_clip = Projection3d::Orthographic {
        viewport_height: 10.0,
        near: 0.1,
        far: 100.0,
    }
    .view_mapping(Mat4::IDENTITY, viewport)
    .unwrap()
    .world_to_clip_matrix();
    // Tiny box (~0.004 world diameter => ~0.69px sphere diameter at 100px/unit)
    let tiny = nara_core::Aabb3d::new(
        Vec3::new(-0.002, -0.002, -5.002),
        Vec3::new(0.002, 0.002, -4.998),
    )
    .unwrap();
    // Large box (~1.0 world diameter => >100px)
    let large =
        nara_core::Aabb3d::new(Vec3::new(-0.5, -0.5, -5.5), Vec3::new(0.5, 0.5, -4.5)).unwrap();
    assert!(!too_small_projected(tiny, ortho_clip, size, 0.0));
    assert!(too_small_projected(tiny, ortho_clip, size, 2.0));
    assert!(!too_small_projected(large, ortho_clip, size, 2.0));

    let persp_clip = Projection3d::Perspective {
        fov_y: std::f32::consts::FRAC_PI_2,
        near: 0.1,
        far: Some(1000.0),
    }
    .view_mapping(Mat4::IDENTITY, viewport)
    .unwrap()
    .world_to_clip_matrix();
    let far_tiny = nara_core::Aabb3d::new(
        Vec3::new(-0.01, -0.01, -500.01),
        Vec3::new(0.01, 0.01, -499.99),
    )
    .unwrap();
    let near_small =
        nara_core::Aabb3d::new(Vec3::new(-0.01, -0.01, -0.21), Vec3::new(0.01, 0.01, -0.19))
            .unwrap();
    // Straddling the camera / near plane: near_w <= 1e-5 must NEVER cull.
    let straddling =
        nara_core::Aabb3d::new(Vec3::new(-0.5, -0.5, -0.4), Vec3::new(0.5, 0.5, 0.4)).unwrap();
    // Off-axis perspective counterexample: actual projected width is ~1.52px (>= 1.25px),
    // which a bounding-sphere radius / near_w approximation would underestimate (~1.14px).
    let off_axis = nara_core::Aabb3d::new(
        Vec3::new(9.0 - 0.008, -0.001, -10.0 - 0.008),
        Vec3::new(9.0 + 0.008, 0.001, -10.0 + 0.008),
    )
    .unwrap();
    assert!(too_small_projected(far_tiny, persp_clip, size, 2.0));
    assert!(!too_small_projected(near_small, persp_clip, size, 2.0));
    assert!(!too_small_projected(straddling, persp_clip, size, 1000.0));
    assert!(!too_small_projected(off_axis, persp_clip, size, 1.25));
    assert!(too_small_projected(off_axis, persp_clip, size, 1.6));
}

fn batch_frame(world: &mut World) -> RenderFramePacket {
    let camera = world.spawn(Camera3d::default()).id();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mapping = Projection3d::Orthographic {
        viewport_height: 2.0,
        near: 0.1,
        far: 20.0,
    }
    .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
    .unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        viewport,
        mapping: mapping.into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap()
}

#[test]
fn frozen_selection_keeps_material_mesh_and_camera_after_world_edits() {
    use crate::{
        Material3dAsset, Material3dDescriptor, SelectionMask3dPass, StandardMaterial,
        StandardMaterial3d,
    };
    use nara_render_core::{FrozenTargetOutcome, TargetInvalidationReason};

    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let view = frame.views()[0];
    let RenderTarget::Image(image) = view.target else {
        unreachable!()
    };
    let pose =
        |position| GlobalTransform3d::from_transform(Transform3d::from_translation(position));
    let camera_pose = pose(Vec3::new(1.0, 2.0, 5.0));
    world.entity_mut(view.camera_entity).insert(camera_pose);
    let mapping = world
        .get::<Camera3d>(view.camera_entity)
        .unwrap()
        .view_mapping(camera_pose.matrix(), view.viewport)
        .unwrap();
    let material = |base_color, roughness| {
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color,
                roughness,
                ..Default::default()
            })
            .unwrap(),
        ))
    };
    let color = Color::rgba(0.125, 0.375, 0.75, 1.0);
    let roughness = 0.4375_f32;
    let surface = StandardMaterial3d {
        detail_uv_scale: 2.5,
        detail_roughness_strength: 0.625,
        ..Default::default()
    };
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    let transform = pose(Vec3::new(-0.75, 0.5, 1.25));
    let entity = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&mesh)),
            transform,
            material(color, roughness),
            surface,
        ))
        .id();
    let mut pass = SelectionMask3dPass::from_materials(image, view.camera_entity, |draw| {
        draw.material
            .as_ref()
            .is_some_and(|base| base.descriptor().roughness < 0.5)
            && draw.surface.detail_roughness_strength > 0.5
    });
    let frozen = pass.extract(&world, &frame, 31);
    world.entity_mut(entity).insert((
        material(Color::BLACK, 0.95),
        StandardMaterial3d::default(),
        pose(Vec3::splat(10.0)),
    ));
    world
        .entity_mut(view.camera_entity)
        .insert(pose(Vec3::NEG_Z));
    assert!(world.despawn(entity));
    assert!(world.despawn(view.camera_entity));

    pass.prepare_frozen(frozen.clone());
    let snapshot = frozen.snapshot();
    let mut plan = snapshot.plan();
    assert_eq!(plan.len(), 1);
    let (draw, selected) = plan.next().unwrap();
    assert!(selected);
    assert_eq!(draw.entity, entity);
    assert!(Arc::ptr_eq(&draw.mesh, &mesh));
    let base = draw.material.as_ref().unwrap().descriptor();
    let channels = |color: Color| [color.r, color.g, color.b, color.a].map(f32::to_bits);
    assert_eq!(channels(base.base_color), channels(color));
    assert_eq!(base.roughness.to_bits(), roughness.to_bits());
    assert_eq!(draw.surface.key(), surface.key());
    let bits = |matrix: Mat4| matrix.to_cols_array().map(f32::to_bits);
    assert_eq!(bits(draw.transform), bits(transform.matrix()));
    assert_eq!(snapshot.camera_entity, view.camera_entity);
    let camera = snapshot.camera.unwrap();
    assert_eq!(
        bits(camera.world_to_clip_matrix()),
        bits(mapping.world_to_clip_matrix())
    );
    assert_eq!(
        bits(camera.clip_to_world_matrix()),
        bits(mapping.clip_to_world_matrix())
    );
    assert_eq!(
        frozen.target_outcome([16, 16], 31),
        FrozenTargetOutcome::Valid
    );
    assert_eq!(
        frozen.target_outcome([16, 32], 31),
        FrozenTargetOutcome::Cancelled(TargetInvalidationReason::SizeChanged {
            extracted: [16, 16],
            current: [16, 32]
        })
    );
    assert_eq!(
        frozen.target_outcome([16, 16], 32),
        FrozenTargetOutcome::Cancelled(TargetInvalidationReason::DeviceEpochMismatch {
            extracted: 31,
            current: 32
        })
    );
}

#[test]
#[cfg(feature = "shader-reflect")]
fn parameterized_batch_admission_and_requests_scale_with_hosts() {
    use crate::{
        MsaaSamples, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
        gpu::{DrawPass, MaterialRequests, reflectance::SurfaceReplay},
        material::MaterialParameters,
    };
    #[derive(MaterialParameters)]
    struct Tint {
        #[material(id = "surface.tint")]
        value: f32,
    }
    let source = "fn lighting_custom(input: LightingCustomInput) -> vec3f {
        return vec3f(material_parameters.value);
    }";
    let shader = Material3d::from_parameters(source, &Tint { value: 0.5 }).unwrap();
    for count in [1, 5000] {
        let mut world = World::new();
        let frame = batch_frame(&mut world);
        let records =
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); count]).unwrap();
        let host = world
            .spawn((
                MultiMesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap(), records),
                shader.clone(),
            ))
            .id();
        world.spawn(crate::DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        });
        let mut scene = Scene::default();
        scene.capture(&world, &frame, false, &crate::gpu::LodViews::default());
        let mut draws = ViewDraws::default();
        let mut pool = MeshPool::default();
        let mut limits = indirect_limits();
        for _ in 0..2 {
            draws.prepare(
                &scene,
                &frame,
                Some(CullAdmission {
                    limits,
                    pool: &mut pool,
                    frame: 1,
                }),
                1.0,
            );
            draws.plan_shadows(&scene, frame.views(), [&[]; 4], 128, |_| false);
            let selections = Cell::new(0);
            draws.select_materials(&scene, |entity, _| {
                assert_eq!(host, entity);
                selections.set(selections.get() + 1);
                FrameMaterial::Parameters(entity)
            });
            assert_eq!(selections.get(), 1);
            assert_eq!(draws.rebatch_views, 0);
            assert_eq!(draws.scratch.host_admissions, 1);
            assert_eq!(draws.scratch.projected_checks, 0);
            let view = draws.view(frame.views()[0].id).unwrap();
            assert_eq!(view.opaque().len(), 1);
            assert_eq!(view.opaque()[0].instances.len(), count);
            assert!(view.opaque()[0].indirect.is_some());
            let mut requests = MaterialRequests::default();
            let samples = MsaaSamples::Off;
            requests.capture_opaque_replay(&scene, view, DrawPass::Motion(samples, false), false);
            requests.capture_opaque_replay(
                &scene,
                view,
                DrawPass::SurfaceReplay(samples, SurfaceReplay::Normals),
                false,
            );
            requests.capture(
                &scene,
                view,
                (
                    wgpu::TextureFormat::Rgba16Float,
                    samples,
                    crate::gpu::pipeline::OpaqueMrt::COLOR,
                ),
                (false, false),
            );
            assert_eq!(requests.insertions, 5);
            eprintln!(
                "instances={count} rebatch_views={} material_requests={} host_admissions={} cpu_size_tests={}",
                draws.rebatch_views,
                requests.insertions,
                draws.scratch.host_admissions,
                draws.scratch.projected_checks
            );
        }
        draws.select_materials(&scene, |_, material| {
            FrameMaterial::Fallback(material.options().tier)
        });
        assert_eq!(draws.rebatch_views, 1);
        limits.instances = 1;
        draws.prepare(
            &scene,
            &frame,
            Some(CullAdmission {
                limits,
                pool: &mut pool,
                frame: 2,
            }),
            100.0,
        );
        assert_eq!(draws.scratch.projected_checks, count - 1);
        assert_eq!(draws.instances.len(), 1);
        draws.prepare(&scene, &frame, None, 100.0);
        assert_eq!(draws.scratch.projected_checks, count);
        assert!(draws.instances.is_empty());
    }
}

fn indirect_limits() -> CullLimits {
    CullLimits::new(
        &wgpu::Limits::default(),
        wgpu::DownlevelFlags::all(),
        wgpu::TextureUsages::all(),
    )
    .unwrap()
}

fn multi_quads(transforms: &[nara_core::Affine3A]) -> crate::MultiMesh3d {
    let records: Vec<_> = transforms
        .iter()
        .map(|&transform| crate::MultiMesh3dInstance {
            transform,
            ..Default::default()
        })
        .collect();
    crate::MultiMesh3d::from_mesh(
        geometry::quad(Vec2::ONE).unwrap(),
        crate::MultiMesh3dInstances::new(records).unwrap(),
    )
}

#[test]
fn indirect_presentation_excludes_subpixel_instances_only_when_enabled() {
    use crate::{gpu::presentation::MeshPresentation, presented_meshes::MeshSnapshot};
    use nara_core::Affine3A;
    use nara_render_core::{PresentedMeshes3d, gpu::TargetPresentations};
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let id = frame.views()[0].id;
    world.spawn(multi_quads(&[
        Affine3A::from_scale(Vec3::splat(0.01)),
        Affine3A::IDENTITY,
    ]));
    let mut scene = Scene::default();
    scene.capture(&world, &frame, false, &crate::gpu::LodViews::default());
    let mut draws = ViewDraws::default();
    let mut presentation = MeshPresentation::default();
    for (enabled, threshold, expected) in [(false, 1., 0), (true, 1., 1), (true, 0., 2)] {
        if enabled {
            world.init_resource::<PresentedMeshes3d>();
        }
        presentation.set_enabled(&world);
        draws.prepare(
            &scene,
            &frame,
            Some(CullAdmission {
                limits: indirect_limits(),
                pool: &mut MeshPool::default(),
                frame: 1,
            }),
            threshold,
        );
        let batches = draws.view(id).unwrap();
        assert!(batches.opaque()[0].indirect.is_some());
        assert_eq!(draws.instances.len(), 2);
        assert_eq!(draws.scratch.projected_checks, 0);
        presentation.record(
            &frame,
            id,
            &scene.instances,
            Some((batches, &draws.instances)),
        );
        let mut snapshots = TargetPresentations::default();
        presentation.collect(&frame, &mut snapshots);
        let views = &snapshots.snapshot::<MeshSnapshot>().0;
        assert_eq!(views.contains_key(&id), enabled);
        assert_eq!(views.get(&id).map_or(0, Vec::len), expected);
        if expected == 1 {
            assert_eq!(views[&id][0].transform(), Affine3A::IDENTITY);
        }
    }
}

#[test]
fn subpixel_draws_do_not_reserve_pool_or_lightmap_capacity() {
    use nara_core::Affine3A;
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    // More distinct tiny meshes than a small pool can hold.
    for _ in 0..128 {
        world.spawn(Mesh3d::from_mesh(
            geometry::quad(Vec2::splat(0.01)).unwrap(),
        ));
    }
    let visible = world
        .spawn(Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()))
        .id();
    world.spawn(multi_quads(&[Affine3A::from_scale(Vec3::splat(0.01))]));
    let mut scene = Scene::default();
    scene.capture(&world, &frame, false, &crate::gpu::LodViews::default());
    for draw in &mut scene.instances.draws {
        draw.unresolved_lightmap = draw.multi.is_some();
    }
    let mut limits = indirect_limits();
    limits.pool = nara_render_core::gpu::mesh_asset::PageCapacity::new(&wgpu::Limits {
        max_buffer_size: 512,
        ..Default::default()
    });
    let mut draws = ViewDraws::default();
    draws.prepare(
        &scene,
        &frame,
        Some(CullAdmission {
            limits,
            pool: &mut MeshPool::default(),
            frame: 1,
        }),
        1.,
    );
    assert_eq!(draws.scratch.projected_checks, 130);
    assert_eq!(draws.scratch.host_admissions, 1);
    assert_eq!(draws.instances.len(), 1);
    let batch = &draws.view(frame.views()[0].id).unwrap().opaque()[0];
    assert_eq!(scene.instances.draws[batch.draw].entity, visible);
    assert!(batch.indirect.is_some());
}

#[test]
#[cfg(feature = "shader-reflect")]
fn indirect_outline_requests_only_sample_visible_host_variants() {
    use nara_core::Affine3A;
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let shader = Material3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f {return vec3f(1.0);}",
    )
    .unwrap();
    let offscreen = Affine3A::from_translation(Vec3::X * 10.0);
    let visible = world
        .spawn((
            multi_quads(&[offscreen, Affine3A::IDENTITY, offscreen, Affine3A::IDENTITY]),
            shader.clone(),
            crate::Outline3d::VISIBLE,
        ))
        .id();
    world.spawn((multi_quads(&[offscreen]), shader, crate::Outline3d::VISIBLE));
    let mut scene = Scene::default();
    scene.capture(&world, &frame, true, &crate::gpu::LodViews::default());
    let mut draws = ViewDraws::default();
    draws.prepare(
        &scene,
        &frame,
        Some(CullAdmission {
            limits: indirect_limits(),
            pool: &mut MeshPool::default(),
            frame: 1,
        }),
        1.,
    );
    let view = draws.view(frame.views()[0].id).unwrap();
    assert_eq!(view.materials.len(), 2);
    assert_eq!(view.outline_materials.len(), 1);
    let sample = &scene.instances.draws[*view.outline_materials.values().next().unwrap()];
    assert_eq!(sample.entity, visible);
    assert_eq!(sample.transform, Affine3A::IDENTITY);
    let mut requests = crate::gpu::MaterialRequests::default();
    requests.capture(
        &scene,
        view,
        (
            wgpu::TextureFormat::Rgba16Float,
            crate::MsaaSamples::Off,
            crate::gpu::pipeline::OpaqueMrt::COLOR,
        ),
        (true, false),
    );
    assert_eq!(requests.insertions, 5);
}

#[test]
fn multi_mesh_dense_runs_obey_layers_winding_and_indirect_budget() {
    use nara_core::Affine3A;
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let camera = frame.views()[0].camera_entity;
    let layer = RenderLayers::layer(3);
    let host = world
        .spawn((
            multi_quads(&[Affine3A::IDENTITY; 8]),
            crate::StandardMaterial::unlit(Color::WHITE),
            layer,
        ))
        .id();
    let mut scene = Scene::default();
    let mut draws = ViewDraws::default();
    let mut pool = MeshPool::default();
    let mut prepare = |world: &World, budget| {
        scene.capture(world, &frame, true, &crate::gpu::LodViews::default());
        let mut limits = indirect_limits();
        limits.instances = budget;
        draws.prepare(
            &scene,
            &frame,
            Some(CullAdmission {
                limits,
                pool: &mut pool,
                frame: 1,
            }),
            0.0,
        );
        let view = draws.view(frame.views()[0].id).unwrap();
        let indirect: usize = view
            .opaque()
            .iter()
            .filter(|b| b.indirect.is_some())
            .map(|b| b.instances.len())
            .sum();
        let mut slots = draws.instances.clone();
        slots.sort_unstable();
        (
            draws.scratch.visible.len(),
            indirect,
            slots,
            view.outlines.len(),
        )
    };
    assert_eq!(prepare(&world, 8), (0, 0, vec![], 0));
    world.entity_mut(camera).insert(layer);
    let slots: Vec<_> = (0..8).collect();
    assert_eq!(prepare(&world, 8), (1, 8, slots.clone(), 0));
    assert_eq!(prepare(&world, 3), (8, 3, slots.clone(), 0));
    world.entity_mut(host).insert(crate::Outline3d::VISIBLE);
    assert_eq!(prepare(&world, 8), (1, 8, slots.clone(), 1));
    world
        .get_mut::<crate::MultiMesh3d>(host)
        .unwrap()
        .instances
        .set_range(
            0,
            &[crate::MultiMesh3dInstance {
                transform: Affine3A::from_scale(Vec3::new(-1., 1., 1.)),
                ..Default::default()
            }],
        )
        .unwrap();
    assert_eq!(prepare(&world, 8), (8, 8, slots, 2));
}

#[test]
fn multi_mesh_dense_bounds_track_sparse_edits_and_swap_removal() {
    use nara_core::Affine3A;
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let prefix = world
        .spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
            crate::StandardMaterial::unlit(Color::WHITE),
        ))
        .id();
    let host = world
        .spawn((
            multi_quads(&[Affine3A::IDENTITY; 4]),
            crate::StandardMaterial::unlit(Color::WHITE),
        ))
        .id();
    let mut scene = Scene::default();
    let mut capture = |world: &World| {
        scene.capture(world, &frame, true, &crate::gpu::LodViews::default());
        let (draw, slots) = scene
            .instances
            .host_spans()
            .find(|(draw, _)| draw.entity == host)
            .unwrap();
        let indices: Vec<_> = slots.iter().map(|&slot| slot as u32).collect();
        if let Some(run) = scene.instances.dense_run(indices[0], &indices) {
            for (row, &slot) in run.iter().zip(&indices) {
                let expected = crate::gpu::gpu_driven::instance_bounds(
                    &scene.instances.draws[slot as usize],
                    slot,
                    0,
                )
                .unwrap();
                assert_eq!(bytemuck::bytes_of(row), bytemuck::bytes_of(&expected));
            }
        }
        (indices, scene.instances.dense_bounds(draw).is_some())
    };
    assert_eq!(capture(&world), (vec![1, 2, 3, 4], true));
    world
        .get_mut::<crate::MultiMesh3d>(host)
        .unwrap()
        .instances
        .set_range(
            2,
            &[crate::MultiMesh3dInstance {
                transform: Affine3A::from_translation(Vec3::X),
                ..Default::default()
            }],
        )
        .unwrap();
    assert_eq!(capture(&world), (vec![1, 2, 3, 4], true));
    world.despawn(prefix);
    assert_eq!(capture(&world), (vec![1, 2, 3, 0], false));
}
