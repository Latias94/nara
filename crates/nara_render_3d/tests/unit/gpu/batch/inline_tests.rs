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
                .map(|(draw, key)| (draw, DrawLayer::Opaque, key)),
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
    assert_eq!(scene.instances.draws.len(), 2);
    let mut draws = ViewDraws::default();
    for _ in 0..2 {
        draws.prepare(&scene, &frame, None);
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
    draws.prepare(&scene, &frame, None);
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
        let cascades = view.cascades(&scene, 128);
        assert_eq!(cascades.is_some(), entities.contains(&first));
        if let Some(cascades) = cascades {
            let extracted = views.as_slice().iter().find(|view| view.id == id).unwrap();
            let mut gpu = scene.view_data(extracted, view.camera);
            cascades.write_view(&mut gpu, view.camera);
            assert_eq!(gpu.shadow_splits, [3.0, 6.0, 9.0, 0.25]);
        }
    }
}
