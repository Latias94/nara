#[cfg(feature = "shader-reflect")]
use std::cell::Cell;
use std::sync::Arc;

use nara_core::{Color, Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform, Transform};

use crate::{
    Camera, CameraEntityExclusions3d, CameraProjection, Mesh3d, NotShadowCaster, ShadowConfig3d,
    geometry,
};

use super::scratch::{BatchKey, append_batches};
use super::*;

#[derive(Default)]
struct BatchFixture {
    state: crate::gpu::scene::SceneWorld,
    target: crate::gpu::scene::CapturedScene,
}

impl BatchFixture {
    fn capture(&mut self, world: &World, frame: &RenderFramePacket, outlines: bool) -> Scene<'_> {
        self.state.capture(
            &mut self.target,
            world,
            frame,
            outlines,
            &crate::gpu::LodViews::default(),
        );
        self.state.view(&self.target)
    }
}

#[test]
fn static_groups_batch_across_gaps_and_other_draws_keep_their_order() {
    let mut indices = vec![42];
    let mut batches = Vec::new();
    let mut scratch = BatchScratch::default();
    let key = |mesh| {
        Some(BatchKey {
            mesh,
            host: None,
            binding: crate::gpu::instances::MaterialBindingKey::StockSolid(
                crate::material::MaterialLayoutTier::LeanPbr,
            ),
            alpha: PsoAlphaMode::Opaque,
            uses_tier2: false,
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
            |_, _| Ok(()),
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
    let material = ShaderMaterial3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f { return input.shaded_color; }",
    )
    .unwrap();
    let visible = world
        .spawn((Mesh3d::from_mesh(Arc::clone(&mesh)), material.clone()))
        .id();
    world.spawn((
        Mesh3d::from_mesh(mesh),
        material,
        GlobalTransform::from_transform(Transform::from_translation(Vec3::X * 50.0)),
    ));
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    assert_eq!(scene.instances.draws.len(), 2);
    let mut draws = ViewDraws::default();
    for _ in 0..2 {
        draws.prepare(&scene, &frame, None, 0.0);
        assert_eq!(draws.instances.len(), 1);
        let selections = Cell::new(0);
        draws.select_materials(&scene, None, |entity, material| {
            selections.set(selections.get() + 1);
            if entity.0 == visible {
                FrameMaterial::Custom(material.material_gen())
            } else {
                FrameMaterial::Fallback(material.options().tier)
            }
        });
        assert_eq!(selections.get(), 1, "only the visible material is checked");
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn frozen_resource_plan_survives_material_rebatch() {
    use crate::gpu::schedule::{RasterSteps, chains::ChainInputs};
    let mut world = World::new();
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    let custom = ShaderMaterial3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f {return input.shaded_color;}",
    )
    .unwrap();
    for _ in 0..3 {
        world.spawn((Mesh3d::from_mesh(mesh.clone()), custom.clone()));
    }
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &frame, None, 0.0);
    let view = &frame.views()[0];
    let plan = |draws: &ViewDraws| {
        let batches = draws.view(view.id).unwrap();
        ChainInputs {
            extent: view.viewport.extent(),
            format: wgpu::TextureFormat::Rgba16Float,
            samples: crate::MsaaSamples::Off,
            transient_saves_memory: false,
            seed_prior: false,
            steps: RasterSteps {
                sorted: batches.has_sorted(),
                shading_normals: !batches.all_opaque().is_empty(),
                ..Default::default()
            },
            wants_scene_color: batches.uses_scene_color,
            needs_screen_depth: false,
            needs_final_depth: true,
            prior_depth: false,
            surface_depth: true,
            opaque_history: false,
            feature_needs_opaque_depth: false,
            fuse_surfaces: true,
        }
        .plan()
    };
    let frozen = plan(&draws);
    draws.select_materials(&scene, None, |_, m| {
        FrameMaterial::Fallback(m.options().tier)
    });
    draws.select_materials(&scene, None, |_, m| FrameMaterial::Custom(m.material_gen()));
    assert!(draws.rebatch_views > 0);
    assert_eq!(draws.instances.len(), 3);
    assert_eq!(plan(&draws), frozen);
    assert!(frozen.mrt.normal);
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
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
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
        let layers = layers.unwrap_or_default();
        let mut camera = world.spawn(Camera::pbr_3d().with_render_layers(layers));
        if let Some(excluded) = excluded {
            camera.insert(CameraEntityExclusions3d([excluded].into()));
        }
        let id = RenderViewId::try_acquire().unwrap();
        expected.push((id, entities));
        views.push(ExtractedView {
            view_layers: layers.mask(),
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
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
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
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 6.,
        near: 0.1,
        far: 60.,
    };
    let target = RenderTarget::Image(image.image());
    for (order, &z) in eyes.iter().enumerate() {
        let camera = world
            .spawn(Camera {
                projection,
                target,
                ..Camera::pbr_3d()
            })
            .id();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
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
fn shadow_maps_and_specialization_follow_each_camera() {
    use crate::gpu::pipeline::PbrSpecialization as Spec;
    use crate::{CameraShadows3d, DirectionalLight, PointLight, StandardMaterial};
    let mut world = World::new();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(32, 32).unwrap(),
    )
    .unwrap();
    let packet = shadow_packet(&mut world, image, &[3., 3., 3.]);
    let views = packet.views();
    world
        .entity_mut(views[1].camera_entity)
        .insert(CameraShadows3d::Disabled);
    world
        .entity_mut(views[2].camera_entity)
        .insert(CameraShadows3d::Reduced {
            max_cascade_resolution: 512,
            local_shadows: false,
        });
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 2048,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
    ));
    world.spawn((
        PointLight {
            shadows_enabled: true,
            range: 20.,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_translation(Vec3::Z)),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        GlobalTransform::IDENTITY,
        StandardMaterial::default(),
    ));
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &packet, false);
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &packet, None, 0.0);
    // A private camera keeps its own resolution. A common export respects both ceilings.
    draws.plan_shadows(&scene, views, [&[]; 4], 1024, |_| true);
    for (view, side) in views.iter().zip([Some(512), None, Some(512)]) {
        assert_eq!(
            draws
                .view(view.id)
                .unwrap()
                .shadows
                .cascades
                .as_ref()
                .map(|c| c.resolution),
            side
        );
    }
    draws.plan_shadows(&scene, views, [&[]; 4], 1024, |view| view.id == views[0].id);
    for (view, (side, local)) in
        views
            .iter()
            .zip([(Some(1024), true), (None, false), (Some(512), false)])
    {
        let batch = draws.view(view.id).unwrap();
        assert_eq!(batch.shadows.cascades.as_ref().map(|c| c.resolution), side);
        assert_eq!(batch.shadows.local.is_some(), local);
        let spec = scene.specialization(view.id, batch);
        assert_eq!(spec.contains(Spec::DIRECTIONAL_SHADOW), side.is_some());
        assert_eq!(spec.contains(Spec::LOCAL_SHADOWS), local);
    }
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
            material: None,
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
            GlobalTransform::from_transform(Transform::from_translation(Vec3::Z)),
        ));
        world.insert_resource(ShadowConfig3d {
            lod_distance_scale: scale,
            ..Default::default()
        });
        let mut fixture = BatchFixture::default();
        let scene = fixture.capture(&world, &packet, false);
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
fn shared_atlas_owner_respects_unadmitted_compound_replacement_cutoffs() {
    use crate::{
        MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d, PointLight,
    };

    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    for (eyes, share) in [(&[2., 12.][..], false), (&[2., 4.][..], true)] {
        let mut world = World::new();
        let packet = shadow_packet(&mut world, image, eyes);
        let quad = geometry::quad(Vec2::splat(0.5)).unwrap();
        let lod_mat = crate::StandardMaterial::from_color(nara_core::Color::rgb(0.0, 1.0, 0.0));
        let mut canopy = MultiMesh3d::from_mesh(
            Arc::clone(&quad),
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
        );
        canopy.lods.push(MultiMeshLod3d {
            mesh: nara_asset::AssetSlot::inline(Arc::clone(&quad)),
            material: Some(lod_mat.0.clone()),
            min_distance: 8.,
            max_screen_fraction: None,
        });
        let canopy_entity = world
            .spawn((canopy, crate::StandardMaterial::default()))
            .id();
        let trunk = MultiMesh3d::from_mesh(
            quad,
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap(),
        )
        .with_max_distance(8.);
        world.spawn((
            trunk,
            crate::MultiMeshDistanceLink(canopy_entity),
            crate::StandardMaterial::default(),
        ));
        world.spawn((
            PointLight {
                shadows_enabled: true,
                range: 20.,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_translation(Vec3::Z)),
        ));
        world.insert_resource(ShadowConfig3d {
            lod_distance_scale: 0.0,
            ..Default::default()
        });
        let mut fixture = BatchFixture::default();
        let scene = fixture.capture(&world, &packet, false);
        let mut draws = ViewDraws::default();
        draws.prepare(&scene, &packet, None, 0.0);
        draws.plan_shadows(&scene, packet.views(), [&[]; 4], 4096, |_| false);
        assert!(
            packet
                .views()
                .iter()
                .all(|v| draws.view(v.id).unwrap().shadows.local.is_some())
        );
        // Query before `admit_lods` populates `replacements`, matching graph planning order.
        assert_eq!(
            draws.shared_atlas_owner(&scene).is_some(),
            share,
            "compound replacement eyes={eyes:?}"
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
    let transform = |p| GlobalTransform::from_transform(Transform::from_translation(p));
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
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &packet, false);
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

    let ortho_clip = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 10.0,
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

    let persp_clip = CameraProjection::Perspective {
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
    batch_frame_for(world, RenderLayers::DEFAULT)
}
fn batch_frame_for(world: &mut World, layers: RenderLayers) -> RenderFramePacket {
    let camera = world
        .spawn(Camera::pbr_3d().with_render_layers(layers))
        .id();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mapping = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.1,
        far: 20.0,
    }
    .view_mapping(Mat4::from_translation(Vec3::Z * 2.0), viewport)
    .unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: layers.mask(),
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
        DetailLayer3d, Material3dAsset, Material3dDescriptor, SelectionMask3dPass, StandardMaterial,
    };
    use nara_render_core::{FrozenTargetOutcome, TargetInvalidationReason};

    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let view = frame.views()[0];
    let RenderTarget::Image(image) = view.target else {
        unreachable!()
    };
    let pose = |position| GlobalTransform::from_transform(Transform::from_translation(position));
    let camera_pose = pose(Vec3::new(1.0, 2.0, 5.0));
    world.entity_mut(view.camera_entity).insert(camera_pose);
    // A later ECS pose edit must not replace the packet's extracted camera.
    let mapping = view.mapping_3d().unwrap();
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
    let surface = DetailLayer3d {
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
            surface.clone(),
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
        DetailLayer3d::default(),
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
    assert_eq!(draw.surface.procedural_key(), surface.procedural_key());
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
    let shader = ShaderMaterial3d::from_parameters(source, &Tint { value: 0.5 }).unwrap();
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
        let mut fixture = BatchFixture::default();
        let scene = fixture.capture(&world, &frame, false);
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
            draws.select_materials(&scene, None, |entity, _| {
                assert_eq!(host, entity.0);
                selections.set(selections.get() + 1);
                FrameMaterial::Parameters(entity.clone())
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
        draws.select_materials(&scene, None, |_, material| {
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
        Default::default(),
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
    let multi = multi_quads(&[Affine3A::from_scale(Vec3::splat(0.01)), Affine3A::IDENTITY]);
    let revision = multi.instances.revision();
    let host = world.spawn(multi).id();
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let mut draws = ViewDraws::default();
    // Mutating the world after capture must not relabel the old draws.
    world
        .get_mut::<crate::MultiMesh3d>(host)
        .unwrap()
        .instances
        .set_range(0, &[crate::MultiMesh3dInstance::default()])
        .unwrap();
    assert_ne!(
        world
            .get::<crate::MultiMesh3d>(host)
            .unwrap()
            .instances
            .revision(),
        revision
    );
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
            scene.instances,
            Some((batches, &draws.instances)),
        );
        let mut snapshots = TargetPresentations::default();
        presentation.collect(&frame, &mut snapshots);
        let views = &snapshots.snapshot::<MeshSnapshot>().0;
        assert_eq!(views.contains_key(&id), enabled);
        assert_eq!(views.get(&id).map_or(0, Vec::len), expected);
        if expected == 1 {
            assert_eq!(views[&id][0].transform(), Affine3A::IDENTITY);
            assert_eq!(views[&id][0].instance_index(), Some(1));
            assert_eq!(views[&id][0].instance_revision(), Some(revision));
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
    world.spawn((
        multi_quads(&[Affine3A::from_scale(Vec3::splat(0.01))]),
        nara_render_data_3d::Lightmap3dSource {
            atlas: Some("00000000-0000-0000-0000-000000000001".parse().unwrap()),
            ..Default::default()
        },
    ));
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    assert!(
        scene
            .instances
            .draws
            .iter()
            .any(|draw| draw.multi.is_some() && draw.has_lightmap_request())
    );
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
    let shader = ShaderMaterial3d::from_wgsl(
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
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, true);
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
    let mut fixture = BatchFixture::default();
    let mut draws = ViewDraws::default();
    let mut pool = MeshPool::default();
    let mut prepare = |world: &World, frame: &RenderFramePacket, budget| {
        let scene = fixture.capture(world, frame, true);
        let mut limits = indirect_limits();
        limits.instances = budget;
        draws.prepare(
            &scene,
            frame,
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
    assert_eq!(prepare(&world, &frame, 8), (0, 0, vec![], 0));
    world.get_mut::<Camera>(camera).unwrap().render_layers = layer;
    assert_eq!(prepare(&world, &frame, 8), (0, 0, vec![], 0));
    let frame = batch_frame_for(&mut world, layer);
    let slots: Vec<_> = (0..8).collect();
    assert_eq!(prepare(&world, &frame, 8), (1, 8, slots.clone(), 0));
    assert_eq!(prepare(&world, &frame, 3), (8, 3, slots.clone(), 0));
    world.entity_mut(host).insert(crate::Outline3d::VISIBLE);
    assert_eq!(prepare(&world, &frame, 8), (1, 8, slots.clone(), 1));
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
    assert_eq!(prepare(&world, &frame, 8), (8, 8, slots, 2));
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
    let mut fixture = BatchFixture::default();
    let mut capture = |world: &World| {
        let scene = fixture.capture(world, &frame, true);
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

#[test]
fn dense_multi_lod_bounds_are_view_local_after_sparse_transform_updates() {
    use crate::gpu::gpu_driven::{ShadowInstanceBounds, append_bounds, instance_bounds};
    use nara_core::Affine3A;
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let mut multi = multi_quads(&[Affine3A::IDENTITY; 64]);
    for distance in [8., 16.] {
        multi.lods.push(crate::MultiMeshLod3d {
            material: None,
            mesh: nara_asset::AssetSlot::inline(geometry::quad(Vec2::splat(distance)).unwrap()),
            min_distance: distance,
            max_screen_fraction: None,
        });
    }
    let owner = world
        .spawn((multi, crate::StandardMaterial::default()))
        .id();
    let mut fixture = BatchFixture::default();
    let mut packed = Vec::new();
    for offset in [0., 3., -2.] {
        world
            .get_mut::<crate::MultiMesh3d>(owner)
            .unwrap()
            .instances
            .set_range(
                17,
                &[crate::MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::X * offset),
                    ..Default::default()
                }],
            )
            .unwrap();
        fixture.state.instances.begin_extraction();
        let scene = fixture.capture(&world, &frame, false);
        let (draw, slots) = scene.instances.host_spans().next().unwrap();
        assert_eq!(draw.multi.unwrap().lod_count, 2);
        assert_eq!(
            scene.instances.draws[slots[17]].transform.translation.x,
            offset
        );
        let indices: Vec<_> = slots.iter().map(|&slot| slot as u32).collect();
        let cached = scene.instances.dense_run(indices[0], &indices).unwrap();
        // Primary, reflection and a repeat of the primary with different argument bases.
        for group in [1, 37, 1, 0] {
            packed.clear();
            append_bounds(&mut packed, &scene, &indices, group, None).unwrap();
            assert_eq!(packed.len(), indices.len());
            for ((row, source), &slot) in packed.iter().zip(cached).zip(&indices) {
                let draw = &scene.instances.draws[slot as usize];
                let expected = instance_bounds(draw, slot, group).unwrap();
                assert_eq!(bytemuck::bytes_of(row), bytemuck::bytes_of(&expected));
                let shadow = ShadowInstanceBounds::new(draw.bounds.unwrap(), slot, group);
                assert_eq!(
                    bytemuck::bytes_of(&source.shadow(group)),
                    bytemuck::bytes_of(&shadow)
                );
            }
        }
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn oblique_view_rejects_cascades_before_caster_collection() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Caster(Arc<AtomicUsize>);
    impl RenderFeature3d for Caster {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor {
                flags: FeatureFlags::CAST_SHADOWS,
                ..crate::FeatureDescriptor::new(crate::RenderFeature3dStage::AfterOpaque)
            }
        }
        fn shadow_caster_bounds(&self, _: &ExtractedView, _: &mut dyn FnMut(Aabb3d)) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }
    let calls = Arc::new(AtomicUsize::new(0));
    let features: Vec<Box<dyn RenderFeature3d>> = vec![Box::new(Caster(calls.clone()))];
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let view = frame.views()[0];
    world.spawn(crate::DirectionalLight {
        shadows_enabled: true,
        ..Default::default()
    });
    world.spawn((
        multi_quads(&[nara_core::Affine3A::IDENTITY; 2]),
        ShaderMaterial3d::from_wgsl(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f {return vec3f(1.0);}",
        )
        .unwrap(),
    ));
    let perspective = CameraProjection::default()
        .view_mapping(Mat4::IDENTITY, view.viewport)
        .unwrap()
        .world_to_clip_matrix();
    let mut oblique = perspective;
    oblique.x_axis.z = 2.0;
    for (clip, valid) in [
        (oblique, false),
        (perspective, true),
        (view.mapping_3d().unwrap().world_to_clip_matrix(), true),
    ] {
        calls.store(0, Ordering::Relaxed);
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            mapping: nara_core::ViewMapping3d::new(clip).unwrap().into(),
            ..view
        });
        let RenderTarget::Image(handle) = view.target else {
            unreachable!()
        };
        let image = RenderImagePacket::new(handle, Extent2d::new(16, 16).unwrap()).unwrap();
        let frame = build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
            image,
        )
        .unwrap()
        .unwrap();
        let mut fixture = BatchFixture::default();
        let scene = fixture.capture(&world, &frame, false);
        let mut draws = ViewDraws::default();
        draws.prepare(&scene, &frame, None, 0.);
        draws.plan_shadows(
            &scene,
            frame.views(),
            [&features, &[], &[], &[]],
            128,
            |_| true,
        );
        let batches = draws.view(view.id).unwrap();
        assert_eq!(batches.shadows.cascades.is_some(), valid);
        assert_eq!(batches.shadow_materials.len(), usize::from(valid));
        assert_eq!(calls.load(Ordering::Relaxed), usize::from(valid));
    }
}

#[test]
#[cfg(feature = "shader-reflect")]
fn material_requests_reuse_sets_until_view_or_live_material_changes() {
    use crate::{
        MsaaSamples, Shader3dAsset,
        gpu::{MaterialRequests, pipeline::OpaqueMrt},
    };
    use nara_asset::{Assets, allocate_anonymous_handle};
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let camera = frame.views()[0].camera_entity;
    let handle = allocate_anonymous_handle().unwrap();
    let shader = |value| {
        let source = format!(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f {{ return vec3f({value}); }}"
        );
        let compiled =
            nara_pbr_shader::compile_material_3d(&source, None, Default::default()).unwrap();
        Shader3dAsset::from_compiled(compiled)
    };
    let mut assets = Assets::default();
    let mut states = nara_asset::AssetStates::default();
    let mut events = nara_asset::AssetEvents::default();
    assets
        .commit_loaded(handle, shader("1.0"), &mut states, &mut events)
        .unwrap();
    let live = ShaderMaterial3d::from_live_asset(handle, &assets).unwrap();
    world.insert_resource(assets);
    let entity = world
        .spawn((
            multi_quads(&[nara_core::Affine3A::IDENTITY; 2]),
            live,
            crate::Outline3d::VISIBLE,
        ))
        .id();
    let mut fixture = BatchFixture::default();
    let mut draws = ViewDraws::default();
    let mut requests = MaterialRequests::default();
    let mut update = |world: &World, outlines, cloud| {
        fixture.state.instances.begin_extraction();
        let scene = fixture.capture(world, &frame, outlines);
        draws.prepare(&scene, &frame, None, 0.);
        let view = draws.view(frame.views()[0].id).unwrap();
        requests.begin();
        requests.capture(
            &scene,
            view,
            (
                wgpu::TextureFormat::Rgba16Float,
                MsaaSamples::Off,
                OpaqueMrt::COLOR,
            ),
            (outlines, cloud),
        );
        (requests.finish(&scene), requests.capacities(entity))
    };
    let (changed, capacity) = update(&world, false, false);
    assert!(changed && capacity.1.is_some());
    assert_eq!(update(&world, false, false), (false, capacity));
    assert!(update(&world, true, false).0);
    assert!(!update(&world, true, false).0);
    assert!(update(&world, true, true).0);
    world
        .get_mut::<Camera>(camera)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .shading = CameraShading3d::Wireframe;
    assert!(update(&world, true, true).0);
    assert!(!update(&world, true, true).0);
    world
        .resource_mut::<Assets<Shader3dAsset>>()
        .record_reload_failure(handle, &mut states, &mut events, "rejected shader")
        .unwrap();
    world.insert_resource(states);
    assert!(update(&world, true, true).0);
    assert!(!update(&world, true, true).0);
    let mut states = world.remove_resource::<nara_asset::AssetStates>().unwrap();
    world
        .resource_mut::<Assets<Shader3dAsset>>()
        .commit_loaded(handle, shader("0.5"), &mut states, &mut events)
        .unwrap();
    world.insert_resource(states);
    assert!(update(&world, true, true).0);
    assert!(!update(&world, true, true).0);
    world.despawn(entity);
    assert_eq!(update(&world, true, true), (true, (capacity.0, None)));
    assert!(!update(&world, true, true).0);
}

#[test]
#[cfg(feature = "shader-reflect")]
fn material_request_cache_survives_frame_extraction_and_target_reordering() {
    use crate::{Gpu3dPass, MsaaSamples, gpu::pipeline::OpaqueMrt};
    use nara_render_core::gpu::RenderViewPass;
    let mut world = World::new();
    let primary = batch_frame(&mut world);
    let reflection = batch_frame(&mut world);
    let shader = ShaderMaterial3d::from_wgsl(
        "fn lighting_custom(input: LightingCustomInput) -> vec3f {return vec3f(1.0);}",
    )
    .unwrap();
    let host = world
        .spawn((multi_quads(&[nara_core::Affine3A::IDENTITY; 2]), shader))
        .id();
    let mut pass = Gpu3dPass::default();
    for (frame, packets) in [
        [&primary, &reflection],
        [&reflection, &primary],
        [&primary, &reflection],
    ]
    .into_iter()
    .enumerate()
    {
        if frame == 2 {
            pass.target_captures
                .invalidate_materials(|target| target == primary.target().logical_id());
        }
        pass.begin_frame_extraction(&world, &packets, true);
        for packet in packets {
            pass.extract(&world, packet, &|_, _| false);
            let view = pass
                .target_captures
                .active()
                .draws
                .view(packet.views()[0].id)
                .unwrap();
            let mut cache = pass.target_captures.active().material_requests.borrow_mut();
            let main = packet.target() == primary.target();
            cache.capture(
                &pass.scene.view(&pass.target_captures.active().scene),
                view,
                (
                    wgpu::TextureFormat::Rgba16Float,
                    MsaaSamples::Off,
                    OpaqueMrt::COLOR,
                ),
                (false, main),
            );
            assert_eq!(
                cache.finish(&pass.scene.view(&pass.target_captures.active().scene)),
                frame == 0 || (frame == 2 && main)
            );
            assert!(cache.capacities(host).1.is_some());
        }
        pass.finish_frame_extraction(true);
    }
}

#[test]
fn indirect_presentation_selects_each_instances_silhouette_by_distance_and_coverage() {
    use crate::{gpu::presentation::MeshPresentation, presented_meshes::MeshSnapshot};
    use nara_core::Affine3A;
    use nara_render_core::{PresentedMeshes3d, gpu::TargetPresentations};
    let mut world = World::new();
    world.init_resource::<PresentedMeshes3d>();
    let frame = batch_frame(&mut world);
    let view = frame.views()[0].id;
    let far = Affine3A::from_translation(-Vec3::Z * 12.);
    let mut multi = multi_quads(&[
        Affine3A::IDENTITY,
        far,
        far * Affine3A::from_scale(Vec3::splat(0.2)),
    ]);
    for (distance, fraction, width) in [(6., None, 0.5), (10., Some(0.3), 0.125)] {
        multi.lods.push(crate::MultiMeshLod3d {
            material: None,
            mesh: nara_asset::AssetSlot::inline(geometry::quad(Vec2::new(width, 1.)).unwrap()),
            min_distance: distance,
            max_screen_fraction: fraction,
        });
    }
    world.spawn(multi);
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let mut draws = ViewDraws::default();
    let mut presentation = MeshPresentation::default();
    presentation.set_enabled(&world);
    for indirect in [true, false] {
        let mut pool = MeshPool::default();
        draws.prepare(
            &scene,
            &frame,
            indirect.then_some(CullAdmission {
                limits: indirect_limits(),
                pool: &mut pool,
                frame: 1,
            }),
            0.,
        );
        let batches = draws.view(view).unwrap();
        assert_eq!(batches.opaque()[0].indirect.is_some(), indirect);
        presentation.record(
            &frame,
            view,
            scene.instances,
            Some((batches, &draws.instances)),
        );
        let mut snapshots = TargetPresentations::default();
        presentation.collect(&frame, &mut snapshots);
        let mut widths = [0.; 3];
        for draw in &snapshots.snapshot::<MeshSnapshot>().0[&view] {
            let bounds = draw.mesh().bounds();
            widths[draw.instance_index().unwrap() as usize] = bounds.max().x - bounds.min().x;
        }
        assert_eq!(widths, [1., 0.5, 0.125]);
    }
}

#[test]
fn prewarm_concrete_replays_motion_probe_oit_and_direct_exclusion_keys() {
    use crate::{
        MsaaSamples,
        gpu::{
            DrawPass, MaterialRequests,
            pipeline::{OpaqueMrt, PassPipeline, WarmCapacity},
            reflectance::SurfaceReplay,
        },
    };
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    world.spawn(multi_quads(&[nara_core::Affine3A::IDENTITY; 2]));
    let mut fixture = BatchFixture::default();
    fixture.state.instances.begin_extraction();
    fixture.capture(&world, &frame, false);
    fixture
        .target
        .bindless
        .plan(&fixture.state.instances.materials, Some((4096, 16)));
    let scene = fixture.state.view(&fixture.target);
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &frame, None, 0.);
    let view = draws.view(frame.views()[0].id).unwrap();
    let index = view.opaque()[0].draw;
    let mut requests = MaterialRequests::default();
    requests.concrete = Some(Default::default());
    let samples = MsaaSamples::X4;
    requests.capture(
        &scene,
        view,
        (wgpu::TextureFormat::Rgba16Float, samples, OpaqueMrt::COLOR),
        (false, false),
    );
    for output in [SurfaceReplay::Normals, SurfaceReplay::Reflectance] {
        requests.capture_opaque_replay(
            &scene,
            view,
            DrawPass::SurfaceReplay(samples, output),
            true,
        );
    }
    requests.capture_opaque_replay(&scene, view, DrawPass::Motion(samples, false), false);
    for pass in [
        DrawPass::Probe,
        DrawPass::Oit,
        DrawPass::Shadow,
        DrawPass::Depth(samples, false),
    ] {
        requests.add(&scene, index, pass, (false, false, false), true);
    }
    let mut queue = nara_render_core::gpu::PsoPrewarmQueue::default();
    let mut concrete = requests.concrete.unwrap();
    concrete.enqueue(&mut WarmCapacity::default(), &mut queue);
    let fallbacks = concrete.bindful_fallbacks().collect::<Vec<_>>();
    assert!(
        fallbacks
            .iter()
            .any(|fallback| matches!(fallback.0, PassPipeline::Mesh(_, _, MsaaSamples::X4, ..)))
    );
    assert!(fallbacks.iter().all(|fallback| {
        queue
            .begin()
            .iter()
            .any(|(key, kind)| *kind == fallback.0 && *key != fallback.1)
    }));
    let passes: Vec<_> = queue.begin().drain(..).map(|(_, kind)| kind).collect();
    for output in [SurfaceReplay::Normals, SurfaceReplay::Reflectance] {
        assert!(passes.iter().any(|pass| matches!(pass, PassPipeline::SurfaceReplay(_, MsaaSamples::X4, mode, true) if *mode == output)));
    }
    assert!(
        passes
            .iter()
            .any(|pass| matches!(pass, PassPipeline::Motion(_, MsaaSamples::X4, false)))
    );
    assert!(passes.iter().any(|pass| matches!(
        pass,
        PassPipeline::Mesh(_, _, MsaaSamples::Off, DrawLayer::Oit, ..)
    )));
    assert!(passes.iter().any(|pass| matches!(pass, PassPipeline::Mesh(mesh, wgpu::TextureFormat::Rgba16Float, MsaaSamples::Off, DrawLayer::SceneColorOpaque, ..) if !mesh.dithered)));
    for indirect in [false, true] {
        assert!(passes.iter().any(
            |pass| matches!(pass, PassPipeline::Depth(mesh, ..) if mesh.indirect == indirect)
        ));
        assert!(
            passes.iter().any(
                |pass| matches!(pass, PassPipeline::Shadow(mesh) if mesh.indirect == indirect)
            )
        );
    }
}

#[test]
fn mtoon_layers_outlines_z_write_and_render_queue_offset_sort_deterministically() {
    use crate::{
        Material3dAsset, Material3dDescriptor, MsaaSamples, StandardMaterial, TransparencyMode,
        gpu::{
            MaterialRequests,
            pipeline::{OpaqueMrt, PassPipeline, WarmCapacity},
        },
    };
    use nara_asset::{
        BlendMode,
        model::{AlphaMode, MToonDescriptor, MToonOutlineWidthMode, ShadingModel3d},
    };

    let make_mtoon = |alpha: AlphaMode, mtoon: MToonDescriptor| {
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                shading_model: ShadingModel3d::MToon,
                alpha_mode: alpha,
                mtoon: Some(Box::new(mtoon)),
                ..Default::default()
            })
            .unwrap(),
        ))
    };

    let mut world = World::new();
    world.insert_resource(TransparencyMode::WeightedBlendedOit);
    let frame = batch_frame(&mut world);
    let id = frame.views()[0].id;
    let quad = geometry::quad(Vec2::ONE).unwrap();
    let pose = |z: f32| GlobalTransform::from_transform(Transform::from_translation(Vec3::Z * z));

    // Opaque MToon with active WorldCoordinates outline -> included in mtoon_outlines.
    let outlined = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&quad)),
            pose(-2.0),
            make_mtoon(
                AlphaMode::Opaque,
                MToonDescriptor {
                    outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                    outline_width_factor: 0.03,
                    ..Default::default()
                },
            ),
        ))
        .id();
    // Opaque MToon with outline_width_factor == 0 -> excluded from mtoon_outlines.
    world.spawn((
        Mesh3d::from_mesh(Arc::clone(&quad)),
        pose(-2.5),
        make_mtoon(
            AlphaMode::Opaque,
            MToonDescriptor {
                outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                outline_width_factor: 0.0,
                ..Default::default()
            },
        ),
    ));
    // Opaque MToon with outline_width_mode == None -> excluded from mtoon_outlines.
    world.spawn((
        Mesh3d::from_mesh(Arc::clone(&quad)),
        pose(-2.6),
        make_mtoon(
            AlphaMode::Opaque,
            MToonDescriptor {
                outline_width_mode: MToonOutlineWidthMode::None,
                outline_width_factor: 0.05,
                ..Default::default()
            },
        ),
    ));
    // TransparentWithZWrite pair: nearer has offset -2, farther has offset +2.
    // Must stay in transparent_z_write() (excluded from OIT!) and sort ascending by offset.
    let zw_front_neg = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&quad)),
            pose(-3.0),
            make_mtoon(
                AlphaMode::Blend(BlendMode::Straight),
                MToonDescriptor {
                    transparent_with_z_write: true,
                    render_queue_offset: -2,
                    ..Default::default()
                },
            ),
        ))
        .id();
    let zw_back_pos = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&quad)),
            pose(-5.0),
            make_mtoon(
                AlphaMode::Blend(BlendMode::Straight),
                MToonDescriptor {
                    transparent_with_z_write: true,
                    render_queue_offset: 2,
                    ..Default::default()
                },
            ),
        ))
        .id();
    // Regular transparent MToon with outline enabled must NOT enter opaque mtoon_outlines
    // (it renders depth-write-free during the transparent/OIT phase instead).
    let sorted_near_neg = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&quad)),
            pose(-3.2),
            make_mtoon(
                AlphaMode::Blend(BlendMode::Straight),
                MToonDescriptor {
                    render_queue_offset: -4,
                    outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                    outline_width_factor: 0.03,
                    ..Default::default()
                },
            ),
        ))
        .id();
    let sorted_far_pos = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&quad)),
            pose(-6.0),
            make_mtoon(
                AlphaMode::Blend(BlendMode::Straight),
                MToonDescriptor {
                    render_queue_offset: 3,
                    ..Default::default()
                },
            ),
        ))
        .id();
    // Regular transparent MToon with render_queue_offset == 0 under WeightedBlendedOit -> OIT.
    let oit_entity = world
        .spawn((
            Mesh3d::from_mesh(Arc::clone(&quad)),
            pose(-4.0),
            make_mtoon(
                AlphaMode::Blend(BlendMode::Straight),
                MToonDescriptor {
                    outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                    outline_width_factor: 0.02,
                    ..Default::default()
                },
            ),
        ))
        .id();

    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &frame, None, 0.0);
    let view = draws.view(id).unwrap();

    // Only the opaque active outline entity enters opaque mtoon_outlines.
    assert_eq!(view.mtoon_outlines.len(), 1);
    assert_eq!(
        scene.instances.draws[view.mtoon_outlines[0].draw].entity,
        outlined
    );

    // TransparentWithZWrite is excluded from OIT and sorted ascending by render_queue_offset.
    let zw_entities: Vec<_> = view
        .transparent_z_write()
        .iter()
        .map(|b| scene.instances.draws[b.draw].entity)
        .collect();
    assert_eq!(zw_entities, vec![zw_front_neg, zw_back_pos]);

    // Under WeightedBlendedOit, negative offsets split before OIT and positive offsets after OIT.
    let pre_oit_entities: Vec<_> = view
        .pre_oit_transparent()
        .iter()
        .map(|b| scene.instances.draws[b.draw].entity)
        .collect();
    assert_eq!(pre_oit_entities, vec![sorted_near_neg]);

    let sorted_entities: Vec<_> = view
        .sorted_transparent()
        .iter()
        .map(|b| scene.instances.draws[b.draw].entity)
        .collect();
    assert_eq!(sorted_entities, vec![sorted_far_pos]);

    // Zero-offset non-z-write MToon Blend enters OIT under WeightedBlendedOit.
    let oit_entities: Vec<_> = view
        .oit()
        .iter()
        .map(|b| scene.instances.draws[b.draw].entity)
        .collect();
    assert_eq!(oit_entities, vec![oit_entity]);

    // Concrete prewarm captures opaque, transparent, and OIT MToonOutline + ZWrite pipelines.
    let mut requests = MaterialRequests::default();
    requests.concrete = Some(Default::default());
    requests.capture(
        &scene,
        view,
        (
            wgpu::TextureFormat::Rgba16Float,
            MsaaSamples::Off,
            OpaqueMrt::COLOR,
        ),
        (false, false),
    );
    let mut queue = nara_render_core::gpu::PsoPrewarmQueue::default();
    requests
        .concrete
        .unwrap()
        .enqueue(&mut WarmCapacity::default(), &mut queue);
    let passes: Vec<_> = queue.begin().drain(..).map(|(_, kind)| kind).collect();
    assert!(passes.iter().any(|pass| matches!(
        pass,
        PassPipeline::MToonOutline(_, _, MsaaSamples::Off, DrawLayer::Opaque, _)
    )));
    assert!(passes.iter().any(|pass| matches!(
        pass,
        PassPipeline::MToonOutline(_, _, MsaaSamples::Off, DrawLayer::Transparent, _)
    )));
    assert!(passes.iter().any(|pass| matches!(
        pass,
        PassPipeline::MToonOutline(_, _, MsaaSamples::Off, DrawLayer::Oit, _)
    )));
    assert!(passes.iter().any(|pass| matches!(
        pass,
        PassPipeline::Mesh(_, _, MsaaSamples::Off, DrawLayer::TransparentWithZWrite, ..)
    )));
    assert!(passes.iter().any(|pass| matches!(
        pass,
        PassPipeline::Mesh(_, _, MsaaSamples::Off, DrawLayer::Oit, ..)
    )));
}

#[test]
fn mtoon_outlines_skip_ambient_occlusion_and_preserve_indirect_batches() {
    use crate::{Material3dAsset, Material3dDescriptor, StandardMaterial};
    use nara_asset::model::{MToonDescriptor, MToonOutlineWidthMode, ShadingModel3d};

    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let id = frame.views()[0].id;
    let camera_entity = frame.views()[0].camera_entity;
    let quad = geometry::quad(Vec2::ONE).unwrap();
    let outlined = world
        .spawn((
            Mesh3d::from_mesh(quad),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 3.0)),
            StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    shading_model: ShadingModel3d::MToon,
                    mtoon: Some(Box::new(MToonDescriptor {
                        outline_width_mode: MToonOutlineWidthMode::WorldCoordinates,
                        outline_width_factor: 0.04,
                        ..Default::default()
                    })),
                    ..Default::default()
                })
                .unwrap(),
            )),
        ))
        .id();

    let mut fixture = BatchFixture::default();
    let mut draws = ViewDraws::default();
    let mut pool = MeshPool::default();
    let limits = CullLimits::new(
        &wgpu::Limits::default(),
        wgpu::DownlevelFlags::COMPUTE_SHADERS
            | wgpu::DownlevelFlags::INDIRECT_EXECUTION
            | wgpu::DownlevelFlags::BASE_VERTEX
            | wgpu::DownlevelFlags::VERTEX_STORAGE,
        nara_render_core::gpu::DepthPyramid::USAGE,
        Default::default(),
    )
    .expect("default limits support indirect culling");

    // Lit mode with indirect culling: MToonOutline preserves the body's indirect batch metadata.
    let scene = fixture.capture(&world, &frame, false);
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
    let view = draws.view(id).unwrap();
    assert_eq!(view.opaque().len(), 1);
    assert!(view.opaque()[0].indirect.is_some());
    assert_eq!(view.mtoon_outlines.len(), 1);
    assert_eq!(
        scene.instances.draws[view.mtoon_outlines[0].draw].entity,
        outlined
    );
    assert_eq!(
        view.mtoon_outlines[0]
            .indirect
            .map(|b| (b.argument, b.instance_base)),
        view.opaque()[0]
            .indirect
            .map(|b| (b.argument, b.instance_base)),
    );

    // AmbientOcclusion debug view skips artistic MToon outlines cleanly.
    world
        .get_mut::<Camera>(camera_entity)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .shading = CameraShading3d::AmbientOcclusion;
    let scene = fixture.capture(&world, &frame, false);
    draws.prepare(&scene, &frame, None, 0.0);
    assert!(draws.view(id).unwrap().mtoon_outlines.is_empty());
}

#[test]
fn mtoon_screen_coordinates_bounds_expand_conservatively_and_vfx_respects_queue_offset() {
    use crate::{Material3dAsset, Material3dDescriptor, StandardMaterial};
    use nara_asset::model::{MToonDescriptor, MToonOutlineWidthMode, ShadingModel3d};
    use nara_render_3d::gpu::gpu_driven::append_bounds;

    // 1. ScreenCoordinates bounds expand conservatively relative to viewport projection.
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let view_ref = &frame.views()[0];
    let camera = ViewGeometry::new(view_ref.mapping_3d().unwrap()).unwrap();
    let cull = RelativeViewCull::new(camera, view_ref.viewport, None, None).unwrap();
    let quad = geometry::quad(Vec2::splat(0.5)).unwrap();
    world.spawn((
        Mesh3d::from_mesh(quad),
        GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 5.0)),
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                shading_model: ShadingModel3d::MToon,
                mtoon: Some(Box::new(MToonDescriptor {
                    outline_width_mode: MToonOutlineWidthMode::ScreenCoordinates,
                    outline_width_factor: 0.05,
                    ..Default::default()
                })),
                ..Default::default()
            })
            .unwrap(),
        )),
    ));
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let draw = &scene.instances.draws[0];
    assert_eq!(draw.route.screen_outline_width, 0.05);
    let raw = draw.bounds.unwrap();
    let expanded = draw.world_bounds(&cull, camera.forward).unwrap();
    assert!(expanded.max().x > raw.max().x + 0.1);
    assert!(expanded.min().x < raw.min().x - 0.1);
    let mut gpu_bounds = Vec::new();
    append_bounds(
        &mut gpu_bounds,
        &scene,
        &[0],
        0,
        Some((&cull, camera.forward)),
    )
    .unwrap();
    assert_eq!(
        bytemuck::bytes_of(&gpu_bounds[0]),
        bytemuck::bytes_of(&crate::gpu::gpu_driven::InstanceBounds::from_aabb(
            expanded, 0, 0
        ))
    );

    // 2. VFX cursor skips negative render_queue_offset, interleaves at 0, and flushes once at > 0.
    let mut flushed = false;
    assert_eq!(
        crate::gpu::raster::transparent_vfx_cursor(-3, 2.0, &mut flushed),
        None
    );
    assert!(!flushed);
    assert_eq!(
        crate::gpu::raster::transparent_vfx_cursor(0, 7.5, &mut flushed),
        Some(7.5)
    );
    assert_eq!(
        crate::gpu::raster::transparent_vfx_cursor(0, 4.0, &mut flushed),
        Some(4.0)
    );
    assert!(!flushed);
    assert_eq!(
        crate::gpu::raster::transparent_vfx_cursor(2, 9.0, &mut flushed),
        Some(f32::NEG_INFINITY)
    );
    assert!(flushed);
    assert_eq!(
        crate::gpu::raster::transparent_vfx_cursor(5, 1.0, &mut flushed),
        None
    );
}

#[test]
fn mtoon_uv_animated_mask_flags_dynamic_shadow_and_slot_seven_invalidation() {
    use crate::{Material3dAsset, Material3dDescriptor, StandardMaterial};
    use nara_asset::{
        AssetProductRef, AssetServer, Assets, TextureRef,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
        model::{
            AlphaMode, MToonDescriptor, ShadingModel3d, TextureBinding3d, TextureUvSet,
            UvTransform2d,
        },
    };

    let mut world = World::new();
    let product = AssetProductRef::from_bytes([7; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(product)
        .unwrap();
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![255; 16],
        )
        .unwrap(),
    );
    let frame = batch_frame(&mut world);

    let quad = geometry::quad(Vec2::ONE).unwrap();
    let entity = world
        .spawn((
            Mesh3d::from_mesh(quad),
            GlobalTransform::from_transform(Transform::from_translation(Vec3::NEG_Z * 3.0)),
            StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    shading_model: ShadingModel3d::MToon,
                    alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
                    mtoon: Some(Box::new(MToonDescriptor {
                        uv_animation_scroll_x_speed: 0.25,
                        uv_animation_mask_texture: Some(TextureBinding3d {
                            texture: TextureRef::product(product),
                            sampler: SamplerDescriptor::LINEAR_CLAMP,
                            uv_set: TextureUvSet::Uv0,
                            uv_transform: UvTransform2d::IDENTITY,
                        }),
                        ..Default::default()
                    })),
                    ..Default::default()
                })
                .unwrap(),
            )),
        ))
        .id();

    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let draw = scene
        .instances
        .draws
        .iter()
        .find(|d| d.entity == entity)
        .unwrap();
    assert!(
        scene
            .instances
            .materials
            .get(draw.material)
            .has_animated_mtoon_uv()
    );

    // Replacing slot 7 (uv_animation_mask_texture) must invalidate caster_revision for Mask MToon.
    let rev_before = scene.instances.caster_revision;
    world.resource_mut::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![0; 16],
        )
        .unwrap(),
    );
    let scene = fixture.capture(&world, &frame, false);
    assert!(scene.instances.caster_revision > rev_before);
    world
        .entity_mut(entity)
        .insert(crate::ShadowMobility3d::Static);
    let revision = fixture
        .capture(&world, &frame, false)
        .instances
        .static_caster_revision;
    world
        .entity_mut(entity)
        .insert(GlobalTransform::from_transform(
            Transform::from_translation(Vec3::NEG_Z * 4.),
        ));
    let next = fixture.capture(&world, &frame, false);
    assert_eq!(next.instances.static_caster_revision, revision);
}

#[test]
fn projected_screen_extent_px_close_up_4k_wall_on_1080p_requests_mip_0() {
    let extent = Extent2d::new(1920, 1080).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let projection = CameraProjection::Perspective {
        fov_y: std::f32::consts::FRAC_PI_3,
        near: 0.1,
        far: Some(100.0),
    };
    let mapping = projection.view_mapping(Mat4::IDENTITY, viewport).unwrap();
    let clip = mapping.world_to_clip_matrix();
    // 6x6 wall at z = -1.0 extends well beyond the 1080p viewport edges (NDC ~[-5.2, 5.2]).
    let bounds = Aabb3d::new(Vec3::new(-3.0, -3.0, -1.05), Vec3::new(3.0, 3.0, -0.95)).unwrap();
    let screen_px = projected_screen_extent_px(bounds, clip, [1920.0, 1080.0]);
    assert!(
        screen_px >= 4096.0,
        "close-up wall extending beyond 1080p viewport must not clamp at 1920px, got {screen_px}"
    );
    let lod = (4096.0 / screen_px).max(1.0).log2().max(0.0);
    let dummy_hash = nara_asset::image::ImageAsset::new(
        nara_asset::image::ImageExtent::new(1, 1),
        nara_asset::image::ImageFormat::Rgba8,
        nara_asset::image::ImageColorSpace::Linear,
        vec![255; 4],
    )
    .unwrap()
    .content_hash();
    assert_eq!(
        ImageMipDemand::from_lod(dummy_hash, lod, 12, 100).desired_mip(),
        0
    );
}

#[test]
fn multimesh_mip_demand_uses_max_visible_instance_screen_extent() {
    for indirect in [false, true] {
        let reference = translated_scene(Vec3::ZERO, indirect);
        assert_eq!(
            reference,
            translated_scene(Vec3::splat(2_097_152.), indirect)
        );
    }
}

type PresentedWidths = Vec<(Option<u32>, f32)>;
fn translated_scene(origin: Vec3, indirect: bool) -> (Vec<u32>, PresentedWidths, [usize; 4], u32) {
    use crate::{Material3dAsset, Material3dDescriptor, StandardMaterial};
    use crate::{gpu::presentation::MeshPresentation, presented_meshes::MeshSnapshot};
    use nara_asset::model::{MToonDescriptor, MToonOutlineWidthMode, ShadingModel3d};
    use nara_asset::{
        AssetProductRef, AssetServer, Assets, TextureRef,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
        model::{TextureBinding3d, TextureUvSet, UvTransform2d},
    };
    use nara_core::Affine3A;
    use nara_render_core::{PresentedMeshes3d, gpu::TargetPresentations};
    use nara_render_data_3d::{MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances};
    use nara_scene::spatial::InheritedVisibility;

    let mut world = World::new();
    let extent_tex = ImageExtent::new(256, 256);
    let mips = extent_tex.mip_level_count();
    let mut bytes = Vec::new();
    for level in 0..mips {
        let ext = extent_tex.mip_extent(level).unwrap();
        bytes.extend_from_slice(&[200, 100, 50, 255].repeat(ext.pixel_count() as usize));
    }
    let tex = ImageAsset::with_mips(
        extent_tex,
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        mips,
        bytes,
    )
    .unwrap();
    let tex_hash = tex.content_hash();
    let product = AssetProductRef::from_bytes([19; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(product)
        .unwrap();
    world
        .get_resource_or_init::<Assets<ImageAsset>>()
        .insert(handle, tex);

    let camera = world.spawn(Camera::pbr_3d()).id();
    let extent = Extent2d::new(512, 512).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let projection = CameraProjection::Perspective {
        fov_y: std::f32::consts::FRAC_PI_3,
        near: 0.1,
        far: Some(200.0),
    };
    let mapping = projection
        .view_mapping(Mat4::from_translation(origin), viewport)
        .unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: RenderLayers::DEFAULT.mask(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        viewport,
        mapping: mapping.into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();

    let mesh = geometry::quad(Vec2::ONE).unwrap();
    // Instance 0 is very far away (z = -120 -> ~4px on screen -> would demand mip 6!).
    // Instance 1 is close up in frustum (z = -1.2 -> >360px on screen -> demands mip 0!).
    // Instance 2 is behind the camera (z = +2 -> frustum-culled).
    let instances = MultiMesh3dInstances::new(vec![
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::NEG_Z * 120.0),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::NEG_Z * 1.2),
            ..Default::default()
        },
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::Z * 2.0),
            ..Default::default()
        },
    ])
    .unwrap();
    let mut multi = MultiMesh3d::from_mesh(mesh, instances);
    multi.lods.push(crate::MultiMeshLod3d {
        material: None,
        mesh: geometry::quad(Vec2::new(0.5, 1.)).unwrap().into(),
        min_distance: 10.,
        max_screen_fraction: Some(0.1),
    });
    let pose = |p| GlobalTransform::from_transform(Transform::from_translation(origin + p));
    world.init_resource::<PresentedMeshes3d>();
    let center = Vec3::NEG_Z * 4.;
    world.spawn((
        crate::ReflectionProbe3d::dynamic(Vec3::ONE, Default::default()),
        pose(center),
    ));
    world.spawn((
        nara_render_data_3d::IrradianceProbe3d::default(),
        pose(center),
    ));
    world.spawn(nara_render_data_3d::AmbientCubeGrid3d {
        min: origin + center - Vec3::ONE,
        max: origin + center + Vec3::ONE,
        ..Default::default()
    });
    world.spawn((
        crate::SpotLight::default(),
        nara_render_data_3d::LightCookie3d {
            texture: Some(handle.into()),
            ..Default::default()
        },
        pose(Vec3::NEG_Z),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(0.5)).unwrap()),
        // Just outside the right plane without the screen-space outline.
        pose(Vec3::new(2.75, 0., -4.)),
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                shading_model: ShadingModel3d::MToon,
                mtoon: Some(Box::new(MToonDescriptor {
                    outline_width_mode: MToonOutlineWidthMode::ScreenCoordinates,
                    outline_width_factor: 0.05,
                    ..Default::default()
                })),
                ..Default::default()
            })
            .unwrap(),
        )),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(0.5)).unwrap()),
        pose(Vec3::NEG_Z * 100.),
    ));
    world.spawn((
        multi,
        pose(Vec3::ZERO),
        InheritedVisibility::VISIBLE,
        StandardMaterial::from_asset(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color_texture: Some(TextureBinding3d {
                    texture: TextureRef::product(product),
                    sampler: SamplerDescriptor::LINEAR_CLAMP,
                    uv_set: TextureUvSet::Uv0,
                    uv_transform: UvTransform2d::IDENTITY,
                }),
                ..Default::default()
            })
            .unwrap(),
        )),
    ));

    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let mut draws = ViewDraws::default();
    let mut pool = MeshPool::default();
    let admission = indirect.then_some(CullAdmission {
        limits: indirect_limits(),
        pool: &mut pool,
        frame: 1,
    });
    draws.prepare(&scene, &frame, admission, 2.5);

    let demand = draws
        .mip_demands
        .get(&tex_hash)
        .expect("MultiMesh3d must emit mip demand for its material texture");
    assert_eq!(
        demand.desired_mip(),
        0,
        "MultiMesh3d demand must use max visible instance extent (instance 1), not far instance 0"
    );
    let id = frame.views()[0].id;
    let batches = draws.view(id).unwrap();
    let mut presentation = MeshPresentation::default();
    presentation.set_enabled(&world);
    presentation.record(
        &frame,
        id,
        scene.instances,
        Some((batches, &draws.instances)),
    );
    let mut snapshots = TargetPresentations::default();
    presentation.collect(&frame, &mut snapshots);
    let widths: PresentedWidths = snapshots.snapshot::<MeshSnapshot>().0[&id]
        .iter()
        .map(|draw| {
            let b = draw.mesh().bounds();
            (draw.instance_index(), b.max().x - b.min().x)
        })
        .collect();
    fixture
        .state
        .capture_probes(&mut fixture.target, &world, &draws);
    let spec = fixture.target.specialization(id, batches);
    use crate::gpu::pipeline::PbrSpecialization as Spec;
    let probes = [
        fixture.target.ambient_cubes.len(),
        fixture.target.irradiance_probes.len(),
        usize::from(spec.contains(Spec::PROBES)),
        usize::from(spec.contains(Spec::COOKIES)),
    ];
    assert_eq!(probes, [1; 4]);
    assert!(!batches.mtoon_outlines.is_empty());
    assert!(widths.contains(&(Some(1), 1.)));
    assert!(widths.contains(&(Some(0), 0.5)));
    assert!(!widths.iter().any(|(index, _)| *index == Some(2)));
    (draws.instances, widths, probes, demand.desired_mip())
}

#[test]
#[cfg(feature = "shader-reflect")]
fn custom_material_emits_mip_demands_for_textures_and_image_arrays() {
    use nara_asset::image::{
        ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor,
    };

    let make_mipped = |val: u8| {
        let extent = ImageExtent::new(64, 64);
        let mips = extent.mip_level_count();
        let mut bytes = Vec::new();
        for level in 0..mips {
            let ext = extent.mip_extent(level).unwrap();
            bytes.extend_from_slice(&[val, 10, 20, 255].repeat(ext.pixel_count() as usize));
        }
        ImageAsset::with_mips(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            mips,
            bytes,
        )
        .unwrap()
    };

    let custom_tex = make_mipped(100);
    let custom_tex_hash = custom_tex.content_hash();
    let arr_l0 = make_mipped(150);
    let arr_l1 = make_mipped(200);
    let arr_h0 = arr_l0.content_hash();
    let arr_h1 = arr_l1.content_hash();

    let mut custom = ShaderMaterial3d::from_wgsl(
        r"
        @group(3) @binding(4) var custom_tex: texture_2d<f32>;
        @group(3) @binding(5) var custom_sampler: sampler;
        @group(3) @binding(6) var custom_arr: texture_2d_array<f32>;
        fn lighting_custom(input: LightingCustomInput) -> vec3f {
            let c0 = textureSample(custom_tex, custom_sampler, vec2f(0.5, 0.5));
            let c1 = textureSample(custom_arr, custom_sampler, vec2f(0.5, 0.5), 0);
            return c0.rgb * c1.rgb + input.shaded_color * 0.0;
        }
        ",
    )
    .unwrap();
    custom
        .set_custom_texture(4, nara_asset::TextureRef::inline(custom_tex))
        .unwrap();
    custom
        .set_custom_sampler(5, SamplerDescriptor::LINEAR_CLAMP)
        .unwrap();
    custom
        .set_custom_image_array(6, vec![arr_l0, arr_l1])
        .unwrap();

    let mut world = World::new();
    let mesh = geometry::quad(Vec2::ONE).unwrap();
    world.spawn((
        Mesh3d::from_mesh(mesh),
        GlobalTransform::IDENTITY,
        nara_scene::spatial::InheritedVisibility::VISIBLE,
        custom,
    ));
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &frame, None, 0.0);

    assert!(
        draws.mip_demands.contains_key(&custom_tex_hash),
        "custom texture_2d binding must emit ImageMipDemand"
    );
    assert!(
        draws.mip_demands.contains_key(&arr_h0) && draws.mip_demands.contains_key(&arr_h1),
        "custom texture_2d_array binding must emit ImageMipDemand for every layer"
    );
}

#[test]
fn decal_atlas_admission_uses_only_the_sorted_lit_receiver_prefix() {
    use nara_core::{Affine3A, BoundingSphere, Vec4};
    use nara_render_data_3d::LitDecalItem3d;
    let mut world = World::new();
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::ONE).unwrap()),
        crate::StandardMaterial::default(),
    ));
    let frame = batch_frame(&mut world);
    let view = &frame.views()[0];
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &frame, None, 0.);
    let batches = &mut draws.batches[0];
    assert!(batches.lit_decal_receiver);
    let item = LitDecalItem3d {
        entity: world.spawn_empty().id(),
        world: Affine3A::IDENTITY,
        bounds: BoundingSphere::new(Vec3::ZERO, 0.2).unwrap(),
        layers: RenderLayers::DEFAULT,
        half_extents: Vec3::ONE,
        color: Color::WHITE,
        coverage: Default::default(),
        order: 0,
        uv_rect: Vec4::new(0., 0., 1., 1.),
        angle_fade: None,
        distance_fade: None,
        albedo_texture: None,
        normal_texture: None,
        normal_rg: false,
        orm_texture: None,
        roughness: 1.,
        metallic: 0.,
        emissive_strength: 0.,
        normal_strength: 1.,
        affect_mask: Default::default(),
    };
    let mut items = vec![item; 2050];
    items[0].order = 100;
    items[1].order = -1;
    items[1].bounds = BoundingSphere::new(Vec3::Z * 100., 0.2).unwrap();
    let mut scratch = crate::gpu::frame::decals::DecalScratch::default();
    for (shading, receiver, limit, expected) in [
        (CameraShading3d::Lit, true, u64::MAX, 2048),
        (CameraShading3d::Lit, false, u64::MAX, 0),
        (CameraShading3d::Lit, true, 1, 0),
        (CameraShading3d::Normals, true, u64::MAX, 0),
        (CameraShading3d::Unlit, true, u64::MAX, 0),
        (CameraShading3d::AmbientOcclusion, true, u64::MAX, 0),
    ] {
        batches.shading = shading;
        batches.lit_decal_receiver = receiver;
        let mut count = 0;
        scratch.plan(batches, view, &items, limit, |item| {
            assert_eq!(item.order, 0);
            count += 1;
        });
        assert_eq!(count, expected);
    }
}

#[test]
fn dynamic_lighting_drives_stage_and_shadow_planning_per_view() {
    struct Receiver;
    impl RenderFeature3d for Receiver {
        fn descriptor(&self) -> crate::FeatureDescriptor {
            crate::FeatureDescriptor::new(crate::RenderFeature3dStage::AfterTransparent)
        }
        fn needs_scene_lighting_for_view(&self, view: &ExtractedView) -> bool {
            view.order == 1
        }
    }
    let mut world = World::new();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let packet = shadow_packet(&mut world, image, &[0., 0.]);
    // A caster outside the view can only schedule a local atlas through a receiver.
    let transform = |p| GlobalTransform::from_transform(Transform::from_translation(p));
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
        crate::StandardMaterial::default(),
    ));
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &packet, false);
    let features: Vec<Box<dyn RenderFeature3d>> = vec![Box::new(Receiver)];
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &packet, None, 0.0);
    draws.plan_shadows(
        &scene,
        packet.views(),
        [&features, &[], &[], &[]],
        4096,
        |_| false,
    );
    for view in packet.views() {
        let stage = crate::gpu::schedule::StageNeeds::new(&features, view, false);
        assert!(stage.active);
        assert_eq!(stage.scene_lighting, view.order == 1);
        let batch = draws.view(view.id).unwrap();
        assert_eq!(batch.needs_lighting(), view.order == 1);
        assert_eq!(batch.shadows.local.is_some(), view.order == 1);
    }
    // The aggregate stays lit as the two views exchange demand in either direction.
    for order in [0, 1, 0] {
        assert!(draws.update_effect_lighting(&packet, |view| view.order == order));
        draws.plan_shadows(&scene, packet.views(), [&[]; 4], 4096, |_| false);
        for view in packet.views() {
            let batch = draws.view(view.id).unwrap();
            assert_eq!(batch.needs_lighting(), view.order == order);
            assert_eq!(batch.shadows.local.is_some(), view.order == order);
        }
    }
}

#[path = "solid.rs"]
mod solid;

#[test]
fn indirect_state_and_page_runs_are_contiguous_after_admission_and_rebatch() {
    use crate::{Material3dAsset, Material3dDescriptor, StandardMaterial};
    use nara_render_core::gpu::mesh_asset::{PageCapacity, Vertex};
    let mut world = World::new();
    for i in 0..64 {
        let material = Material3dAsset::new(Material3dDescriptor {
            double_sided: i % 2 == 0,
            height_scale: if i % 4 < 2 { 0.01 } else { 0.0 },
            base_color: Color::rgba(i as f32 / 64., 0., 1., 1.),
            ..Default::default()
        })
        .unwrap();
        world.spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::splat(0.2 + i as f32 * 0.001)).unwrap()),
            StandardMaterial::from_asset(material),
            GlobalTransform::IDENTITY,
        ));
    }
    let frame = batch_frame(&mut world);
    let mut fixture = BatchFixture::default();
    fixture.capture(&world, &frame, false);
    let mut draws = ViewDraws::default();
    let mut pool = MeshPool::default();
    let mut limits = indirect_limits();
    limits.pool = PageCapacity::new(&wgpu::Limits {
        max_buffer_size: (32 * size_of::<Vertex>()) as u64,
        ..Default::default()
    });
    let input = &fixture.state.instances.draws;
    // Each page holds two runs of four interleaved states, separated in draw order.
    for chunk in input.as_chunks::<16>().0 {
        for start in [0, 4] {
            for group in [start, start + 8] {
                for draw in &chunk[group..group + 4] {
                    assert!(pool.admit(&draw.mesh, limits.pool, 1).unwrap());
                }
            }
        }
    }
    for bindless in [true, false] {
        fixture.target.bindless.plan(
            &fixture.state.instances.materials,
            bindless.then_some((4096, 16)),
        );
        fixture.target.bindless.rebatch = !bindless;
        let scene = fixture.state.view(&fixture.target);
        if bindless {
            draws.prepare(
                &scene,
                &frame,
                Some(CullAdmission {
                    limits,
                    pool: &mut pool,
                    frame: 1,
                }),
                0.,
            );
        } else {
            draws.select_materials(&scene, Some(&pool), FrameMaterial::requested);
        }
        let view = draws.view(frame.views()[0].id).unwrap();
        assert_eq!(view.indirect_arguments, 64);
        let mut runs = HashSet::new();
        let mut last = None;
        for (i, batch) in view.batches.iter().enumerate() {
            let id = batch.indirect.unwrap();
            assert_eq!((id.argument, id.instance_base), (i as u32, i as u32));
            assert_eq!(draws.instances[i] as usize, batch.draw);
            let draw = &input[batch.draw];
            let mat = scene.instances.materials.get(draw.material);
            let admitted = scene.bindless.contains(draw.material);
            assert_eq!(admitted, bindless && !mat.uses_tier2);
            let key = (
                draw.double_sided,
                mat.uses_tier2,
                mat.binding_key(draw.material, admitted),
                pool.resident_page_id(&draw.mesh).unwrap(),
            );
            if last != Some(key) {
                assert!(runs.insert(key), "split bucket {key:?}");
                last = Some(key);
            }
        }
        assert_eq!(runs.len(), 32);
    }
}

#[test]
fn debug_views_override_camera_raster_and_select_only_required_lighting() {
    use crate::{DirectionalLight, GtaoSettings, RenderDebugView3d as Debug};
    let mut world = World::new();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(32, 32).unwrap(),
    )
    .unwrap();
    let packet = shadow_packet(&mut world, image, &[3.; 5]);
    let modes = [
        Debug::None,
        Debug::ShadowCascades,
        Debug::ClusterDensity,
        Debug::LodLevel,
        Debug::None,
    ];
    for (i, view) in packet.views().iter().enumerate() {
        let mut entity = world.entity_mut(view.camera_entity);
        if i > 0 {
            let shading = if i == 4 {
                CameraShading3d::AmbientOcclusion
            } else {
                CameraShading3d::Wireframe
            };
            entity
                .get_mut::<Camera>()
                .unwrap()
                .pbr_mut()
                .unwrap()
                .shading = shading;
            entity.insert(modes[i]);
        }
        entity.insert(GtaoSettings {
            enabled: true,
            ..Default::default()
        });
    }
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        GlobalTransform::IDENTITY,
        crate::StandardMaterial::default(),
    ));
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &packet, false);
    let mut draws = ViewDraws::default();
    draws.prepare(&scene, &packet, None, 0.0);
    draws.plan_shadows(&scene, packet.views(), [&[]; 4], 1024, |_| false);
    for (view, code) in packet.views().iter().zip([0, 5, 6, 7, 3]) {
        let batch = draws.view(view.id).unwrap();
        let mode = batch.effective_shading();
        assert_eq!(scene.view_data(view, batch.camera).reflection_view[2], code);
        assert_eq!(batch.shading, mode.raster());
        assert_eq!(mode.is_lit(), code == 0);
        assert_eq!(mode.uses_clusters(), matches!(code, 0 | 6));
        assert_ne!(mode.raster(), CameraShading3d::Wireframe);
        assert_eq!(mode.uses_pbr_lit_layout(), matches!(code, 0 | 5 | 6));
        assert_eq!(batch.shadows.cascades.is_some(), matches!(code, 0 | 5));
        assert_eq!(batch.mesh_needs_lighting(), matches!(code, 0 | 5 | 6));
        assert_eq!(batch.needs_lighting(), matches!(code, 0 | 6));
        assert_eq!(scene.views[&view.id].gtao.is_some(), matches!(code, 0 | 3));
        assert_eq!(batch.has_decal_receivers(true), code == 0);
    }
}

#[test]
fn diagnostic_views_clear_missing_gi_feature_warnings_until_lit_again() {
    use crate::{Gi3dIssue, Gpu3dPass, RenderDebugView3d as Debug};
    use nara_render_core::gpu::RenderViewPass;
    use nara_render_data_3d::{DdgiVolume3d, SscsSettings};

    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let view = &frame.views()[0];
    world
        .entity_mut(view.camera_entity)
        .insert((DdgiVolume3d::default(), SscsSettings::default()));
    let mut pass = Gpu3dPass::default();
    for mode in [
        Debug::None,
        Debug::ShadowCascades,
        Debug::ClusterDensity,
        Debug::LodLevel,
        Debug::None,
    ] {
        world.entity_mut(view.camera_entity).insert(mode);
        pass.begin_frame_extraction(&world, &[&frame], true);
        pass.extract(&world, &frame, &|_, _| false);
        let issues = &pass.gi.pending[&view.id].issues;
        if mode == Debug::None {
            assert!(issues.contains(&Gi3dIssue::MissingContactShadowsFeature));
            assert!(issues.contains(&Gi3dIssue::MissingDiffuseProbesFeature));
        } else {
            assert!(issues.is_empty(), "{mode:?}");
        }
        pass.finish_frame_extraction(false);
    }
}

#[test]
fn lod_debug_flags_follow_both_halves_of_a_cpu_crossfade() {
    use crate::{LodGroup3d, LodLevel3d, LodSettings3d, RenderDebugView3d};
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    world.entity_mut(frame.views()[0].camera_entity).insert((
        RenderDebugView3d::LodLevel,
        GlobalTransform::from_transform(Transform::from_translation(Vec3::Z * 2.)),
    ));
    let mesh = geometry::cuboid(Vec3::ONE).unwrap();
    world.spawn((
        LodGroup3d {
            levels: [Some(2.), None]
                .map(|max_distance| LodLevel3d {
                    max_distance,
                    mesh: mesh.clone().into(),
                    material: None,
                })
                .to_vec(),
            hysteresis: 0.,
        },
        LodSettings3d {
            transition_width: 1.,
            ..Default::default()
        },
        GlobalTransform::IDENTITY,
        crate::StandardMaterial::default(),
        nara_render_data_3d::NotDecalReceiver,
    ));
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let mut fades: Vec<_> = scene
        .instances
        .data
        .iter()
        .filter(|data| data.lod_fade() != 0.)
        .map(|data| (data.lod_debug_bits(), data.lod_fade().is_sign_positive()))
        .collect();
    fades.sort_unstable();
    assert_eq!(fades, [(0, true), (1, false)]);
}

#[test]
fn toggling_lod_debug_preserves_multimesh_history_and_inherited_surface_slots() {
    use crate::RenderDebugView3d;
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    let camera = frame.views()[0].camera_entity;
    let mut multi = multi_quads(&[nara_core::Affine3A::IDENTITY; 2]);
    for distance in [4., 8., 12.] {
        multi.lods.push(crate::MultiMeshLod3d {
            mesh: geometry::quad(Vec2::ONE).unwrap().into(),
            material: None,
            min_distance: distance,
            max_screen_fraction: None,
        });
    }
    let owner = world
        .spawn((multi, crate::StandardMaterial::default()))
        .id();
    let mut fixture = BatchFixture::default();
    let mut generation = None;
    for enabled in [false, true, false] {
        if enabled {
            world.entity_mut(camera).insert(RenderDebugView3d::LodLevel);
        } else {
            world.entity_mut(camera).remove::<RenderDebugView3d>();
        }
        let scene = fixture.capture(&world, &frame, false);
        let current = scene.instances.multi_lod_params(owner).2;
        assert_eq!(*generation.get_or_insert(current), current);
        let slots: Vec<_> = scene
            .instances
            .multi_lods(owner)
            .map(|level| level.surface_override())
            .collect();
        assert_eq!(slots, [1, 2, 3].map(|level| level << 24));
    }
}

#[test]
fn inherited_impostor_lod_keeps_direct_shadows_during_lod_debug() {
    use crate::gpu::{
        MaterialRequests,
        draw::DrawPass,
        pipeline::{PassPipeline, WarmCapacity},
    };
    let mut world = World::new();
    let frame = batch_frame(&mut world);
    world
        .entity_mut(frame.views()[0].camera_entity)
        .insert(crate::RenderDebugView3d::LodLevel);
    let mut multi = multi_quads(&[nara_core::Affine3A::IDENTITY]);
    multi.lods.push(crate::MultiMeshLod3d {
        mesh: geometry::quad(Vec2::ONE).unwrap().into(),
        material: None,
        min_distance: 4.,
        max_screen_fraction: None,
    });
    let shader = nara_pbr_shader::builtin_octahedral_impostor_material().unwrap();
    let owner = world
        .spawn((multi, crate::ShaderMaterial3d::from_cooked(&shader)))
        .id();
    let mut fixture = BatchFixture::default();
    let scene = fixture.capture(&world, &frame, false);
    let level = scene.instances.multi_lods(owner).next().unwrap();
    assert!(level.material_id().is_none());
    assert_eq!(scene.instances.data[0].lod_debug_bits(), 4);
    assert_eq!(level.surface_override(), 5 << 24);

    let mut requests = MaterialRequests::default();
    requests.concrete = Some(Default::default());
    requests.add(&scene, 0, DrawPass::Shadow, (false, false, false), false);
    let mut queue = nara_render_core::gpu::PsoPrewarmQueue::default();
    requests
        .concrete
        .unwrap()
        .enqueue(&mut WarmCapacity::default(), &mut queue);
    let passes = queue.begin();
    assert!(
        passes
            .iter()
            .any(|(_, pass)| matches!(pass, PassPipeline::Shadow(key) if !key.indirect))
    );
    assert!(
        !passes
            .iter()
            .any(|(_, pass)| matches!(pass, PassPipeline::Shadow(key) if key.indirect))
    );
}
