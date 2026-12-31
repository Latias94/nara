use nara_asset::{allocate_anonymous_handle, model::MeshAttributes};
use nara_core::{Color, Mat4};
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, ViewMapping3d, ViewportRect,
};
use nara_scene::spatial::Transform;
use nara_window::{Window, WindowResolution};

use crate::camera::CameraProjection;
use crate::lod::LodLevel3d;

use super::*;
use nara_asset::{Assets, Handle, model::MeshAsset};
use std::sync::Arc;

const VIEWPORT: ViewportRect = match ViewportRect::new(0, 0, 8, 8) {
    Some(viewport) => viewport,
    None => panic!("invalid test viewport"),
};
const PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 4.0,
    near: 2.0,
    far: 40.0,
};

fn mesh(world: &mut World) -> Handle<MeshAsset> {
    let handle = allocate_anonymous_handle().unwrap();
    install_mesh(world, handle);
    handle
}

fn publish_asset<T: nara_asset::Asset>(world: &mut World, handle: Handle<T>, value: T) {
    if world.contains_resource::<nara_asset::AssetStates>() {
        let mut events = nara_asset::AssetEvents::new();
        world.resource_scope(
            |world, mut states: nara_ecs::Mut<nara_asset::AssetStates>| {
                world
                    .get_resource_or_init::<Assets<T>>()
                    .commit_loaded(handle, value, &mut states, &mut events)
                    .unwrap();
            },
        );
    } else {
        world
            .get_resource_or_init::<Assets<T>>()
            .insert(handle, value);
    }
}

fn install_mesh(world: &mut World, handle: Handle<MeshAsset>) {
    publish_asset(
        world,
        handle,
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes::default(),
        )
        .unwrap(),
    );
}

fn group(world: &mut World, meshes: [Handle<MeshAsset>; 2]) -> Entity {
    world
        .spawn((
            LodSettings3d {
                shadow_lod: ShadowLodPolicy::PrimaryView,
                ..Default::default()
            },
            LodGroup3d {
                levels: [Some(5.0), None]
                    .into_iter()
                    .zip(meshes)
                    .map(|(max_distance, mesh)| LodLevel3d {
                        mesh: mesh.into(),
                        max_distance,
                        material: None,
                    })
                    .collect(),
                hysteresis: 1.0,
            },
        ))
        .id()
}

fn window(id: WindowId) -> Window {
    Window {
        id,
        resolution: WindowResolution::new(8, 8),
        ..Default::default()
    }
}

fn view(id: RenderViewId, camera: Entity, window: WindowId, distance: f32) -> ExtractedView {
    ExtractedView::from_camera(
        id,
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        RenderTarget::Window(window),
        VIEWPORT,
        PROJECTION
            .view_mapping(Mat4::from_translation(Vec3::Z * distance), VIEWPORT)
            .unwrap(),
        0,
        Some(Color::BLACK),
    )
}

fn packet(window: &Window, views: impl IntoIterator<Item = ExtractedView>) -> RenderFramePacket {
    let mut extracted = ExtractedViews::default();
    for view in views {
        extracted.push(view);
    }
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &extracted,
    );
    builder.primary_window(Some(WindowId::PRIMARY));
    builder.add_window(window, true);
    builder.build().unwrap().packets()[0].clone()
}

fn prepare(frame: &mut LodFrame, world: &World, group: Entity, views: &LodViews) {
    frame.prune(world, views);
    frame.begin();
    let entity = world.entity(group);
    frame.prepare_group(
        world,
        views,
        entity,
        entity.get_ref().unwrap(),
        &GlobalTransform::IDENTITY,
        RenderLayers::DEFAULT,
    );
}

#[test]
fn single_target_submissions_preserve_other_windows_and_retire_absent_views() {
    let mut world = World::new();
    let mesh = mesh(&mut world);
    let entity = group(&mut world, [mesh; 2]);
    let cameras = [world.spawn_empty().id(), world.spawn_empty().id()];
    let [first, second] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
    let left = window(WindowId::PRIMARY);
    let right = window(WindowId::new(2));
    let mut views = LodViews::default();
    let mut lods = LodFrame::default();
    for (window, id, camera, eye, level) in [
        (&left, first, cameras[0], 4.0, 0),
        (&right, second, cameras[1], 7.0, 1),
        (&left, first, cameras[0], 5.5, 0),
    ] {
        let packet = packet(window, [view(id, camera, window.id, eye)]);
        views.capture(&world, &[&packet], false);
        prepare(&mut lods, &world, entity, &views);
        lods.finish_prepare();
        assert!(lods.shows(
            packet.target().logical_id(),
            id,
            entity,
            Variant::Level(level)
        ));
        lods.finish_target(packet.target().logical_id(), true);
    }
    let left_target = RenderTarget::Window(left.id);
    let right_target = RenderTarget::Window(right.id);
    assert_eq!(
        lods.selections[&right_target][&(second, entity)].applied,
        Selection::Level(1)
    );
    let removed = packet(&right, []);
    views.capture(&world, &[&removed], false);
    lods.prune(&world, &views);
    assert!(lods.selections.contains_key(&right_target));
    lods.finish_target(right_target, true);
    assert!(!lods.selections.contains_key(&right_target));
    assert!(lods.selections[&left_target].contains_key(&(first, entity)));
    world.despawn(entity);
    lods.prune(&world, &views);
    lods.begin();
    lods.finish_prepare();
    assert!(lods.selections.is_empty());
    assert!(lods.snapshots.is_empty());
}

#[test]
fn lod_hysteresis_follows_the_physical_destination_of_a_reused_view() {
    let mut world = World::new();
    let mesh = mesh(&mut world);
    let entity = group(&mut world, [mesh; 2]);
    let camera = world.spawn_empty().id();
    let id = RenderViewId::try_acquire().unwrap();
    let window = window(WindowId::PRIMARY);
    let image =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), VIEWPORT.extent())
            .unwrap();
    let first = packet(&window, [view(id, camera, window.id, 4.0)]);
    let later = packet(&window, [view(id, camera, window.id, 5.5)]);
    let offscreen = later.with_image_target(image).unwrap();
    let mut views = LodViews::default();
    let mut lods = LodFrame::default();
    for (packet, level) in [(&first, 0), (&offscreen, 1), (&later, 0)] {
        views.capture(&world, &[packet], false);
        prepare(&mut lods, &world, entity, &views);
        lods.finish_prepare();
        assert!(lods.shows(
            packet.target().logical_id(),
            id,
            entity,
            Variant::Level(level)
        ));
        lods.finish_target(packet.target().logical_id(), true);
    }
}

#[test]
fn rejected_plans_and_targets_do_not_advance_hysteresis() {
    let mut world = World::new();
    let handle = mesh(&mut world);
    let entity = group(&mut world, [handle; 2]);
    let camera = world.spawn_empty().id();
    let id = RenderViewId::try_acquire().unwrap();
    let primary = window(WindowId::PRIMARY);
    let target = RenderTarget::Window(primary.id);
    let mut views = LodViews::default();
    let mut lods = LodFrame::default();
    for (distance, level, submitted) in [
        (4.0, 0, Some(true)),
        (7.0, 1, None),
        (5.5, 0, Some(true)),
        (7.0, 1, Some(false)),
        (5.5, 0, Some(true)),
    ] {
        let packet = packet(&primary, [view(id, camera, primary.id, distance)]);
        views.capture(&world, &[&packet], false);
        prepare(&mut lods, &world, entity, &views);
        assert!(lods.shows(target, id, entity, Variant::Level(level)));
        if let Some(submitted) = submitted {
            lods.finish_target(target, submitted);
            lods.finish_extraction(true);
        } else {
            lods.finish_extraction(false);
        }
        assert!(lods.pending.is_empty());
        assert_eq!(
            lods.selections[&target][&(id, entity)].applied,
            Selection::Level(0)
        );
    }
}

#[test]
fn instance_history_keeps_lod_selection_without_retaining_mesh_assets() {
    let mut world = World::new();
    let handle = mesh(&mut world);
    let entity = group(&mut world, [handle; 2]);
    let camera = world.spawn_empty().id();
    let id = RenderViewId::try_acquire().unwrap();
    let window = window(WindowId::PRIMARY);
    let packet = packet(&window, [view(id, camera, window.id, 4.0)]);
    let mut views = LodViews::default();
    views.capture(&world, &[&packet], false);
    let mut instances = crate::gpu::instances::InstanceTable::default();
    prepare(&mut instances.lods, &world, entity, &views);
    let mesh = Arc::downgrade(&instances.lods.draw(Variant::Level(0)).unwrap().mesh);
    instances.lods.finish_prepare();
    instances
        .lods
        .finish_target(packet.target().logical_id(), true);
    assert!(mesh.upgrade().is_some());
    world.resource_mut::<Assets<MeshAsset>>().remove(handle);

    let history = instances.take_history();
    drop(instances);
    assert!(mesh.upgrade().is_none());
    assert_eq!(
        history.lods.selections[&packet.target().logical_id()][&(id, entity)].applied,
        Selection::Level(0)
    );
}

#[test]
fn primary_shadow_policy_preserves_the_packet_order_of_tied_cameras() {
    let mut world = World::new();
    let mesh = mesh(&mut world);
    let entity = group(&mut world, [mesh; 2]);
    let mut cameras = [world.spawn_empty().id(), world.spawn_empty().id()];
    cameras.sort_by_key(|entity| entity.to_bits());
    let mut ids = std::array::from_fn::<_, 2, _>(|_| RenderViewId::try_acquire().unwrap());
    ids.sort();
    let primary = window(WindowId::PRIMARY);
    let packet = packet(
        &primary,
        [
            view(ids[1], cameras[0], primary.id, 4.0),
            view(ids[0], cameras[1], primary.id, 8.0),
        ],
    );
    assert_eq!(packet.views()[0].id, ids[1]);
    let mut views = LodViews::default();
    views.capture(&world, &[&packet], true);
    let mut lods = LodFrame::default();
    prepare(&mut lods, &world, entity, &views);
    let casters: Vec<_> = lods
        .requests()
        .iter()
        .filter(|request| request.shadow)
        .map(|request| request.variant)
        .collect();
    assert_eq!(casters, [Variant::Level(0)]);
}

#[test]
fn combined_orthographic_matrix_uses_the_camera_pose_not_the_near_plane() {
    let mut world = World::new();
    let mesh = mesh(&mut world);
    let entity = group(&mut world, [mesh; 2]);
    let eye = Vec3::Z * 6.0;
    let camera = world
        .spawn(GlobalTransform::from_transform(
            Transform::from_translation(eye),
        ))
        .id();
    let primary = window(WindowId::PRIMARY);
    let mut view = view(
        RenderViewId::try_acquire().unwrap(),
        camera,
        primary.id,
        6.0,
    );
    view.mapping = ViewMapping3d::new(view.mapping_3d().unwrap().world_to_clip_matrix())
        .unwrap()
        .into();
    let packet = packet(&primary, [view]);
    let mut views = LodViews::default();
    views.capture(&world, &[&packet], true);
    assert_eq!(views.active[0].eye, eye);
    let mut lods = LodFrame::default();
    prepare(&mut lods, &world, entity, &views);
    assert!(lods.shows(
        packet.target().logical_id(),
        view.id,
        entity,
        Variant::Level(1)
    ));
}

#[test]
fn hysteresis_follows_the_resident_level_during_an_unready_transition() {
    let mut world = World::new();
    let near = mesh(&mut world);
    let far = allocate_anonymous_handle().unwrap();
    let entity = group(&mut world, [near, far]);
    let camera = world.spawn_empty().id();
    let id = RenderViewId::try_acquire().unwrap();
    let primary = window(WindowId::PRIMARY);
    let mut views = LodViews::default();
    let mut lods = LodFrame::default();
    for (distance, expected) in [(4.0, 0), (7.0, 0), (5.5, 0), (7.0, 1)] {
        if distance == 5.5 {
            install_mesh(&mut world, far);
        }
        let packet = packet(&primary, [view(id, camera, primary.id, distance)]);
        views.capture(&world, &[&packet], false);
        prepare(&mut lods, &world, entity, &views);
        lods.finish_prepare();
        assert!(
            lods.shows(
                packet.target().logical_id(),
                id,
                entity,
                Variant::Level(expected)
            ),
            "distance {distance}"
        );
        lods.finish_target(packet.target().logical_id(), true);
    }
}

#[test]
fn automatic_bands_select_resident_products_for_independent_views_and_shadows() {
    use nara_app::App;
    use nara_asset::{
        AssetPlugin, AssetProductRef, AssetServer,
        model::{ModelAsset, ModelNode, ModelPrimitive, ModelPrimitiveLod},
    };
    use nara_geometry_gen::quad;
    use nara_render_data_3d::model_scene::{ModelScene3dPlugin, Render3dPrepStats};
    use nara_scene::{components::ModelScene3dSource, spatial::SpatialPlugin};
    use std::time::Duration;
    let mut app = App::new();
    app.add_plugins((AssetPlugin, SpatialPlugin, ModelScene3dPlugin))
        .unwrap();
    crate::lod::install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let source = "0193f601-2100-7000-8000-000000000017".parse().unwrap();
    let reference = AssetProductRef::primary(source);
    let [base, far] = ["base", "far"].map(|s| AssetProductRef::named(source, s).unwrap());
    let model = ModelAsset::new(vec![ModelNode {
        id: "0193f601-2100-7000-8000-000000000018".parse().unwrap(),
        name: "quad".into(),
        parent: None,
        local_transform: nara_core::Affine3A::IDENTITY,
        primitives: vec![ModelPrimitive {
            mesh: base,
            material: None,
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }])
    .unwrap()
    .with_primitive_lods(vec![vec![
        ModelPrimitiveLod {
            mesh: base,
            triangle_count: 2,
            max_distance: Some(5.),
            bounds: None,
            geometric_error: 0.,
        },
        ModelPrimitiveLod {
            mesh: far,
            triangle_count: 1,
            max_distance: None,
            bounds: None,
            geometric_error: 0.01,
        },
    ]])
    .unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ModelAsset>(reference)
        .unwrap();
    publish_asset(world, handle, model);
    let [high, low] = [base, far].map(|product| {
        world
            .resource_mut::<AssetServer>()
            .reserve_product::<MeshAsset>(product)
            .unwrap()
    });
    let quad = quad(nara_core::Vec2::ONE).unwrap();
    publish_asset(world, high, (*quad).clone());
    let roots: Vec<_> = (0..1000)
        .map(|_| {
            world
                .spawn((
                    ModelScene3dSource {
                        model: reference,
                        material: None,
                        animation_root: None,
                        enable_cameras: false,
                        enable_shadows: false,
                        collider: "none".into(),
                    },
                    LodSettings3d {
                        shadow_lod: ShadowLodPolicy::Coarsest,
                        ..Default::default()
                    },
                ))
                .id()
        })
        .collect();
    let cameras = [world.spawn_empty().id(), world.spawn_empty().id()];
    let [a, b] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
    let mut primary = window(WindowId::PRIMARY);
    let mut views = LodViews::default();
    let mut lods = LodFrame::default();
    let step = |app: &mut App| {
        app.update_with_delta(Duration::ZERO).unwrap();
        *app.world().resource::<Render3dPrepStats>()
    };
    let initial = step(&mut app);
    assert_eq!(initial.model_sources_rebuilt, 1000);
    assert_eq!(initial.lod_levels_requested, 2);
    let entity = app
        .world()
        .get::<nara_animation::ModelInstance3d>(roots[0])
        .unwrap()
        .skin_entities()
        .last()
        .unwrap();
    for (width, height, projection, expected) in [
        (1920, 1080, PROJECTION, 0),
        (1920, 1080, PROJECTION, 1),
        (
            1920,
            1080,
            CameraProjection::Perspective {
                fov_y: 0.6,
                near: 0.1,
                far: None,
            },
            1,
        ),
        (
            3840,
            2160,
            CameraProjection::Perspective {
                fov_y: 1.4,
                near: 0.1,
                far: None,
            },
            1,
        ),
    ] {
        let viewport = ViewportRect::new(0, 0, width, height).unwrap();
        primary.resolution = WindowResolution::new(width, height);
        let make = |id, camera, distance| {
            ExtractedView::from_camera(
                id,
                camera,
                nara_render_core::RenderLayerMask::DEFAULT,
                RenderTarget::Window(primary.id),
                viewport,
                projection
                    .view_mapping(Mat4::from_translation(Vec3::Z * distance), viewport)
                    .unwrap(),
                i32::from(id == b),
                Some(Color::BLACK),
            )
        };
        let frame = packet(
            &primary,
            [make(a, cameras[0], 3.), make(b, cameras[1], 30.)],
        );
        views.capture(app.world(), &[&frame], true);
        prepare(&mut lods, app.world(), entity, &views);
        let group = app.world().get::<LodGroup3d>(entity).unwrap();
        for (id, index) in [(a, 0), (b, expected)] {
            let variant = Variant::Level(index);
            assert!(lods.shows(frame.target().logical_id(), id, entity, variant));
            assert_eq!(
                group.levels[index].mesh.product_ref(),
                Some([base, far][index])
            );
            assert_eq!(
                lods.draw(variant).unwrap().mesh.draw_triangles().count(),
                [2, 1][index]
            );
        }
        assert!(
            lods.requests()
                .iter()
                .any(|r| r.shadow && r.variant == Variant::Level(expected))
        );
        lods.finish_prepare();
        lods.finish_target(frame.target().logical_id(), true);
        if expected == 0 {
            install_mesh(app.world_mut().unwrap(), low);
        }
        step(&mut app);
    }
    assert_eq!(step(&mut app), Render3dPrepStats::default());
    let last = app
        .world()
        .get::<nara_animation::ModelInstance3d>(roots[999])
        .unwrap()
        .skin_entities()
        .last()
        .unwrap();
    for index in 0..2 {
        let resident = |e| {
            app.world()
                .get::<LodState>(e)
                .unwrap()
                .resident_mesh(index)
                .unwrap()
        };
        assert!(std::ptr::eq(resident(entity), resident(last)));
    }
    for root in &roots[..10] {
        app.world_mut()
            .unwrap()
            .get_mut::<ModelScene3dSource>(*root)
            .unwrap()
            .enable_shadows = true;
    }
    let edited = step(&mut app);
    assert_eq!(
        (edited.model_sources_visited, edited.model_sources_rebuilt),
        (10, 10)
    );
    step(&mut app);
    assert_eq!(step(&mut app), Render3dPrepStats::default());
}

#[test]
fn blend_only_fades_keep_shadow_cache_and_atlas_shared() {
    use crate::gpu::instances::{InstanceTable, caster_geometry};
    use nara_asset::{BlendMode, model::AlphaMode};
    use nara_render_data_3d::{CameraOcclusionFade3d, StandardMaterial, ViewOcclusionFades3d};

    let mut world = World::new();
    let handle = mesh(&mut world);
    let wall = group(&mut world, [handle; 2]);
    world.entity_mut(wall).insert((
        GlobalTransform::IDENTITY,
        nara_scene::spatial::InheritedVisibility::VISIBLE,
        StandardMaterial::unlit(Color::WHITE)
            .alpha_mode(AlphaMode::Blend(BlendMode::Premultiplied)),
    ));
    let camera = world
        .spawn(CameraOcclusionFade3d {
            affect_shadows: true,
            ..Default::default()
        })
        .id();
    let id = RenderViewId::try_acquire().unwrap();
    let window = window(WindowId::PRIMARY);
    let packet = packet(&window, [view(id, camera, window.id, 3.0)]);
    let mut views = LodViews::default();
    views.capture(&world, &[&packet], true);
    let mut fades = ViewOcclusionFades3d::default();
    fades.set_camera_fade(camera, wall, 0.25);
    world.insert_resource(fades);
    let mut table = InstanceTable::default();
    table.begin_extraction();
    table.sync(&world, &views);
    let (_, slots) = table
        .host_spans()
        .find(|(draw, _)| caster_geometry(draw))
        .unwrap();
    assert_ne!(table.view_slots(id, slots, false), slots);
    assert_eq!(table.view_slots(id, slots, true), slots);
    assert!(!table.has_shadow_fades(id));
}

#[test]
fn occlusion_preserves_lod_and_resolves_each_view_and_secondary_policy() {
    use crate::gpu::instances::InstanceTable;
    use nara_render_data_3d::{
        CameraOcclusionFade3d, OcclusionFadeViewPolicy, ViewOcclusionFades3d,
    };
    let mut world = World::new();
    let handles = std::array::from_fn(|_| mesh(&mut world));
    let wall = group(&mut world, handles);
    world.entity_mut(wall).insert((
        GlobalTransform::IDENTITY,
        nara_scene::spatial::InheritedVisibility::VISIBLE,
        LodSettings3d {
            transition_width: 2.0,
            ..Default::default()
        },
    ));
    let camera = world.spawn(CameraOcclusionFade3d::default()).id();
    let other = world.spawn_empty().id();
    let mirror = world.spawn_empty().id();
    let [a, b, c] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
    let window = window(WindowId::PRIMARY);
    let packet = packet(
        &window,
        [
            view(a, camera, window.id, 5.0),
            ExtractedView {
                order: 1,
                ..view(b, other, window.id, 3.0)
            },
            ExtractedView {
                order: 2,
                ..view(c, mirror, window.id, 3.0)
            },
        ],
    );
    let mut views = LodViews::default();
    views.capture(&world, &[&packet], true);
    let mut table = InstanceTable::default();
    for (shadows, reflections) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut fades = ViewOcclusionFades3d::default();
        fades.set_camera_fade(camera, wall, 0.8);
        fades.set_view_fade(a, wall, 0.25);
        fades.set_view_policy(
            a,
            OcclusionFadeViewPolicy {
                affect_shadows: shadows,
                affect_planar_reflections: reflections,
            },
        );
        world.insert_resource(fades);
        table.begin_extraction();
        table.sync_with_inheritance(&world, &views, |e| (e == mirror).then_some((a, camera)));
        let mut levels = 0;
        let mut casters = 0;
        for (draw, slots) in table.host_spans() {
            assert_eq!(table.view_slots(b, slots, false), slots);
            let visible = |id| table.shows(packet.target().logical_id(), id, draw);
            if visible(a) {
                let faded = table.view_slots(a, slots, false)[0];
                assert!(table.draws[faded].dithered);
                assert_ne!(table.data[faded].lod_fade(), 0.0);
                assert_eq!(table.data[faded].morph, table.data[slots[0]].morph);
                assert_eq!(table.data[faded].occlusion_loss(), 49151);
                levels += 1;
            }
            if visible(c) {
                assert_eq!(table.view_slots(c, slots, false) != slots, reflections);
            }
            if crate::gpu::instances::caster_geometry(draw) {
                assert_eq!(table.view_slots(a, slots, true) != slots, shadows);
                assert_eq!(
                    table.view_slots(c, slots, true) != slots,
                    shadows && reflections
                );
                casters += 1;
            }
        }
        assert_eq!((levels, casters), (2, 1));
    }
    world.resource_mut::<ViewOcclusionFades3d>().clear();
    table.begin_extraction();
    table.sync(&world, &views);
    assert_eq!(table.draws.len(), table.order.len());
}

#[test]
fn simultaneous_lod_draws_keep_descriptor_shader_and_parameter_identity() {
    use crate::{Shader3dAsset, gpu::instances::InstanceTable};
    use nara_asset::{
        AssetProductRef, AssetServer, AssetSlot,
        model::{
            CustomShaderBinding3d, CustomShaderParamValue3d, CustomShaderTexture3d,
            Material3dAsset, Material3dDescriptor,
        },
    };
    let mut world = World::new();
    let handles = std::array::from_fn(|_| mesh(&mut world));
    let wall = group(&mut world, handles);
    let mut server = AssetServer::default();
    let mut assets = Assets::<Shader3dAsset>::default();
    let mut expected = Vec::new();
    for (i, level) in world
        .get_mut::<LodGroup3d>(wall)
        .unwrap()
        .levels
        .iter_mut()
        .enumerate()
    {
        let product = AssetProductRef::from_bytes([31 + i as u8; 32]).unwrap();
        let handle = server.reserve_product::<Shader3dAsset>(product).unwrap();
        assets.insert(
            handle,
            Shader3dAsset::from_cooked(include_bytes!("../../../../fixtures/tint.nm3s")).unwrap(),
        );
        let tint = [0.25 + i as f32 * 0.5; 4];
        let image = AssetProductRef::from_bytes([41 + i as u8; 32]).unwrap();
        expected.push((handle, tint));
        let binding = CustomShaderBinding3d {
            shader: product,
            interface_digest: None,
            parameters: [("tint".into(), CustomShaderParamValue3d::Vec4(tint))].into(),
            textures: vec![CustomShaderTexture3d {
                slot: 0,
                texture: image.into(),
                sampler: Default::default(),
            }],
        };
        level.material = Some(AssetSlot::Inline(Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                custom_shader: Some(Box::new(binding)),
                ..Default::default()
            })
            .unwrap(),
        )));
    }
    world.insert_resource(server);
    world.insert_resource(assets);
    world.entity_mut(wall).insert((
        GlobalTransform::IDENTITY,
        nara_scene::spatial::InheritedVisibility::VISIBLE,
        LodSettings3d {
            transition_width: 2.,
            ..Default::default()
        },
    ));
    let window = window(WindowId::PRIMARY);
    let cameras = [world.spawn_empty().id(), world.spawn_empty().id()];
    let frame = packet(
        &window,
        [5., 9.]
            .into_iter()
            .enumerate()
            .map(|(i, d)| ExtractedView {
                order: i as _,
                ..view(
                    RenderViewId::try_acquire().unwrap(),
                    cameras[i],
                    window.id,
                    d,
                )
            }),
    );
    let mut views = LodViews::default();
    views.capture(&world, &[&frame], true);
    let mut table = InstanceTable::default();
    table.begin_extraction();
    table.sync(&world, &views);
    let mut ids = std::collections::HashMap::new();
    for draw in &table.draws {
        let shader = table.materials.get(draw.material).custom.as_ref().unwrap();
        let handle = shader.shader_asset().unwrap();
        let (_, tint) = expected.iter().find(|(h, _)| *h == handle).unwrap();
        assert_eq!(
            shader.uniform_data().unwrap().as_ref(),
            bytemuck::bytes_of(tint)
        );
        if let Some(old) = ids.insert(draw.material_id.clone(), handle) {
            assert_eq!(old, handle);
        }
    }
    assert_eq!(ids.len(), 2);
    assert_eq!(table.draws.iter().filter(|d| d.dithered).count(), 2);
    let mut scene = crate::gpu::scene::SceneWorld::default();
    scene.instances = table;
    let target = Default::default();
    let scene = scene.view(&target);
    let mut requests = crate::gpu::MaterialRequests::default();
    requests.begin();
    for index in 0..scene.instances.draws.len() {
        requests.add(
            &scene,
            index,
            crate::gpu::DrawPass::Depth(crate::MsaaSamples::Off, false),
            (false, false, false),
            false,
        );
    }
    assert!(requests.finish(&scene));
    for (id, handle) in ids {
        assert_eq!(
            requests.requested_shader(id).unwrap().shader_asset(),
            Some(handle)
        );
    }
}
