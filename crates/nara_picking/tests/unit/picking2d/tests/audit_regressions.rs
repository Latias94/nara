use nara_app::RealTime;
use nara_core::{Affine3A, Vec3};
use nara_ecs::Disabled;
use nara_render_2d::{Camera, FlatViewPlugin};
use nara_render_frame::{RenderFramePacket, RenderPlugin};
use nara_scene::{
    FloatingOrigin3d, WorldOriginOffset3d, WorldOriginRebase,
    spatial::{
        DAffine3, OriginExempt, OriginRebaseRefreshAttachments, SpatialAffineOverride,
        propagate_dirty_entities,
    },
};
use nara_window::PrimaryWindowId;

use super::*;

const REBASE: f32 = 4096.0;
const CENTER: Vec2 = Vec2::splat(50.0);

fn app(camera_center: Vec2) -> (App, Window) {
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        InputPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        RayPick2dPlugin,
    ))
    .unwrap();
    let window = Window {
        resolution: WindowResolution::new(100, 100),
        focused: true,
        ..Default::default()
    };
    app.insert_resource(PrimaryWindowId(window.id)).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    world.spawn((
        Camera {
            projection: nara_render_data::CameraProjection::Orthographic {
                height: 100.,
                zoom: 1.,
                near: 0.1,
                far: 1000.,
            },
            ..Default::default()
        },
        Transform::from_translation(camera_center.extend(0.0)),
    ));
    (app, window)
}

fn capture(app: &mut App, window: &Window) -> RenderFramePacket {
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let generation = runtime.generation();
    runtime.finish().unwrap();
    app.update_display_boundary(false).unwrap();
    let world = app.world();
    build_render_frame_packet_with_world_canvas(
        generation,
        world.resource::<RealTime>().frame,
        Some(window.id),
        [window],
        world.resource::<ExtractedViews>(),
        None,
    )
    .unwrap()
    .unwrap()
}

fn publish(app: &mut App, packet: &RenderFramePacket) {
    publish_presented_world_frame(
        app.world_mut().unwrap(),
        packet,
        Some(WorldInputMapping2d::identity()),
    );
}

fn click(app: &mut App) -> Option<RayPickHit2d> {
    send(app, true, [press(CENTER), release(CENTER)])
        .into_iter()
        .find_map(|event| match event {
            PointerPickEvent2d::Click { pick, .. } => Some(pick.hit),
            _ => None,
        })
}

fn sprite() -> Sprite {
    Sprite::from_color(Vec2::splat(8.0), Color::WHITE)
}

#[test]
fn presented_2d_hit_uses_the_actual_cross_domain_attachment_displacement() {
    use std::{num::NonZeroU64, sync::Arc};

    use nara_render_frame::{
        PresentedSpriteGeometry2d, SpritePickPosition2d, frame::PresentationEpoch,
    };

    struct SubmittedHit(RayPickHit2d);

    impl PresentedSpriteGeometry2d for SubmittedHit {
        fn is_live(&self) -> bool {
            true
        }

        fn pick_filtered(
            &self,
            view: RenderViewId,
            position: SpritePickPosition2d,
            eligible: &dyn Fn(Entity) -> bool,
        ) -> Option<RayPickHit2d> {
            (view == self.0.view
                && matches!(position, SpritePickPosition2d::Raster(pixel) if pixel == CENTER)
                && eligible(self.0.entity))
            .then_some(self.0)
        }
    }

    let point = Vec2::X * (REBASE + 3.0);
    let (mut app, window) = app(point);
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xy(REBASE, 0.0)).id();
    let target = world
        .spawn((Transform::from_translation(point.extend(0.0)), OriginExempt))
        .id();
    let attached = world
        .spawn((
            ChildOf(parent),
            Transform::from_xy(3.0, 0.0),
            sprite(),
            Pickable2d,
        ))
        .id();
    app.add_systems(
        WorldOriginRebase,
        (move |world: &mut World| -> nara_ecs::SystemResult {
            let parent = world.get::<GlobalTransform>(parent).unwrap().translation();
            let target = world.get::<GlobalTransform>(target).unwrap().translation();
            world
                .entity_mut(attached)
                .insert(SpatialAffineOverride(DAffine3::from_translation(
                    (target - parent).as_dvec3(),
                )));
            propagate_dirty_entities(world, &[attached])
        })
        .in_set(OriginRebaseRefreshAttachments),
    )
    .unwrap();
    let mut packet = capture(&mut app, &window);
    publish(&mut app, &packet);
    let before = click(&mut app).unwrap();
    assert_eq!((before.entity, before.world_position), (attached, point));

    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(REBASE, 0.0)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(parent)
            .unwrap()
            .translation(),
        Vec3::ZERO
    );
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(attached)
            .unwrap()
            .translation()
            .truncate(),
        point
    );
    assert_eq!(click(&mut app), Some(before));

    let epoch = Arc::default();
    packet.set_submission(
        NonZeroU64::MIN,
        PresentationEpoch::new(Arc::downgrade(&epoch)),
    );
    app.world()
        .resource::<PresentedSpritePicks2d>()
        .publish(&packet, Some(Box::new(SubmittedHit(before))));
    publish(&mut app, &packet);
    assert_eq!(click(&mut app), Some(before));
}

#[derive(Component)]
struct HiddenRelay;

#[test]
fn presentation_fallback_finds_origin_exemption_through_a_custom_disabled_relay() {
    let point = Vec2::X * REBASE;
    let (mut app, window) = app(point);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<HiddenRelay>();
    let marked = world.spawn((HiddenRelay, OriginExempt)).id();
    let relay = world.spawn((HiddenRelay, ChildOf(marked))).id();
    let packet = capture(&mut app, &window);
    publish(&mut app, &packet);
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(REBASE, 0.0)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 1);

    let child = app
        .world_mut()
        .unwrap()
        .spawn((
            ChildOf(relay),
            Transform::from_translation(point.extend(0.0)),
            sprite(),
            Pickable2d,
        ))
        .id();
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let hit = click(&mut app).unwrap();
    assert_eq!((hit.entity, hit.world_position), (child, point));
}

#[test]
fn packet_first_published_after_multiple_rebases_corrects_fresh_2d_clicks() {
    let point = Vec2::X * REBASE;
    let (mut app, window) = app(point);
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((
            sprite(),
            Transform::from_translation(point.extend(0.0)),
            Pickable2d,
        ))
        .id();
    let packet = capture(&mut app, &window);
    assert_eq!(packet.world_origin_offset(), [0.0; 3]);
    let anchor = app.world_mut().unwrap().spawn(FloatingOrigin3d).id();
    for _ in 0..2 {
        app.world_mut()
            .unwrap()
            .entity_mut(anchor)
            .insert(Transform::from_xy(REBASE, 0.0));
        app.step_fixed(Duration::from_millis(20)).unwrap();
    }
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 2);

    publish(&mut app, &packet);
    let hit = click(&mut app).unwrap();
    assert_eq!((hit.entity, hit.world_position), (entity, -point));
}

#[test]
fn live_pick_inherits_sort_only_from_enabled_parent_sprites() {
    let (mut app, window) = app(Vec2::ZERO);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<HiddenRelay>();
    let parent = world.spawn(sprite().with_layer(10)).id();
    let mut inherited = sprite();
    inherited.inherit_sort = true;
    let child = world.spawn((ChildOf(parent), inherited, Pickable2d)).id();
    let other = world.spawn((sprite().with_layer(5), Pickable2d)).id();
    let packet = capture(&mut app, &window);
    publish(&mut app, &packet);
    assert_eq!(click(&mut app).unwrap().entity, child);
    for custom in [false, true] {
        let mut parent = app.world_mut().unwrap().entity_mut(parent);
        if custom {
            parent.remove::<Disabled>().insert(HiddenRelay);
        } else {
            parent.insert(Disabled);
        }
        assert_eq!(
            pick_2d(app.world(), Vec2::ZERO, RenderLayers::DEFAULT),
            Some(other)
        );
        assert_eq!(click(&mut app).unwrap().entity, other);
    }
}

#[test]
fn inverted_masks_with_invalid_xy_projections_reject_live_hits() {
    let (mut app, window) = app(Vec2::ZERO);
    let world = app.world_mut().unwrap();
    let edge_on = Affine3A::from_cols(
        Vec3::X.into(),
        Vec3::Z.into(),
        Vec3::NEG_Y.into(),
        Vec3::ZERO.into(),
    );
    let mask = ClipMask2d {
        inverted: true,
        size: Vec2::splat(4.0),
        ..Default::default()
    };
    let parent = world
        .spawn((
            Transform::IDENTITY,
            SpatialAffineOverride(edge_on.as_daffine3()),
        ))
        .id();
    let child = world
        .spawn((
            ChildOf(parent),
            sprite(),
            SpatialAffineOverride(edge_on.inverse().as_daffine3()),
            Pickable2d,
        ))
        .id();
    let packet = capture(&mut app, &window);
    publish(&mut app, &packet);
    assert_eq!(click(&mut app).unwrap().entity, child);
    app.world_mut().unwrap().entity_mut(parent).insert(mask);

    assert_eq!(
        pick_2d(app.world(), Vec2::ZERO, RenderLayers::DEFAULT),
        None
    );
    assert!(click(&mut app).is_none());

    let mut invalid = edge_on;
    invalid.matrix3.y_axis.y = f32::INFINITY;
    app.world_mut()
        .unwrap()
        .entity_mut(parent)
        .insert(GlobalTransform::from_affine(invalid));
    assert_eq!(
        pick_2d(app.world(), Vec2::ZERO, RenderLayers::DEFAULT),
        None
    );
    assert!(click(&mut app).is_none());
}

#[test]
fn retained_2d_presentation_keeps_the_same_painter_winner_across_origin_domains() {
    let (mut app, window) = app(Vec2::Y * REBASE);
    let world = app.world_mut().unwrap();
    let painter = sprite().with_y_sort_anchor(Vec2::ZERO);
    let exempt = world
        .spawn((
            painter.clone(),
            Transform::from_xy(0.0, REBASE),
            OriginExempt,
            Pickable2d,
        ))
        .id();
    let movable = world
        .spawn((painter, Transform::from_xy(0.0, REBASE + 1.0), Pickable2d))
        .id();
    let packet = capture(&mut app, &window);
    assert!(packet.presentation_stamp().submission_id.is_none());
    publish(&mut app, &packet);
    assert_eq!(click(&mut app).unwrap().entity, exempt);

    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(0.0, REBASE)));
    app.step_fixed(Duration::from_millis(20)).unwrap();
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(movable)
            .unwrap()
            .translation(),
        Vec3::Y
    );

    let hit = click(&mut app).unwrap();
    assert_eq!((hit.entity, hit.world_position), (exempt, Vec2::Y * REBASE));
}

#[test]
fn pixel_canvas_picks_only_inside_the_presented_half_open_rect() {
    use nara_render_data::PixelArtPreset2d;
    for (dpi, left, top, right, bottom) in [
        (1.0, 80., 120., 720., 480.),
        (1.25, 20., 105., 980., 645.),
        (1.5, 120., 180., 1080., 720.),
        (2.0, 0., 150., 1600., 1050.),
    ] {
        let mut app = App::new();
        app.add_plugins((
            SpatialPlugin,
            InputPlugin,
            RenderPlugin::default(),
            FlatViewPlugin,
            RayPick2dPlugin,
        ))
        .unwrap();
        let window = Window {
            resolution: WindowResolution::new((800. * dpi) as u32, (600. * dpi) as u32)
                .with_scale_factor(dpi),
            focused: true,
            ..Default::default()
        };
        app.insert_resource(PrimaryWindowId(window.id)).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn(window.clone());
        let layers = RenderLayers::layer(5);
        let camera = world
            .spawn((
                Camera::pixel_art(PixelArtPreset2d::new(nara_core::UVec2::new(320, 180)))
                    .unwrap()
                    .with_render_layers(layers),
                Transform::from_xy(-0.5, 0.5),
            ))
            .id();
        // Cover the bars as well, so only presentation clipping can reject them.
        let object = world
            .spawn((
                Sprite::from_color(Vec2::splat(2000.), Color::WHITE),
                Pickable2d,
                layers,
                Transform::IDENTITY,
            ))
            .id();
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let generation = runtime.generation();
        runtime.finish().unwrap();
        app.update_display_boundary(false).unwrap();
        let views = app.world().resource::<ExtractedViews>();
        let view = views.as_slice()[0];
        assert_eq!(view.viewport, ViewportRect::new(0, 0, 320, 180).unwrap());
        assert_eq!(view.view_layers, layers.mask());
        let packet = build_render_frame_packet_with_world_canvas(
            generation,
            1,
            Some(window.id),
            [&window],
            views,
            views.world_canvas(),
        )
        .unwrap()
        .unwrap();
        publish(&mut app, &packet);
        app.world_mut()
            .unwrap()
            .get_mut::<Camera>(camera)
            .unwrap()
            .render_layers = RenderLayers::NONE;
        let center = Vec2::new(400., 300.);
        let mut probe = |point| {
            send(&mut app, true, [press(point), release(point)])
                .into_iter()
                .find_map(|event| match event {
                    PointerPickEvent2d::Click { pick, .. } => Some(pick.hit),
                    _ => None,
                })
        };
        let hit = probe(center).unwrap();
        assert_eq!(hit.entity, object);
        assert_eq!(hit.world_position, Vec2::new(-1., 1.));
        for (axis, low, high) in [(0, left, right), (1, top, bottom)] {
            let low = (low / dpi) as f32;
            let high = (high / dpi) as f32;
            for (edge, inside) in [
                (low.next_down(), false),
                (low, true),
                (low.next_up(), true),
                (high.next_down(), true),
                (high, false),
                (high.next_up(), false),
            ] {
                let mut point = center;
                point[axis] = edge;
                assert_eq!(
                    probe(point).map(|hit| hit.entity),
                    inside.then_some(object),
                    "dpi={dpi}, point={point:?}"
                );
            }
        }

        // Removing the last declaration retires the previous automatic canvas.
        let world = app.world_mut().unwrap();
        *world.get_mut::<Camera>(camera).unwrap() = Camera::flat_2d();
        app.update_display_boundary(false).unwrap();
        let views = app.world().resource::<ExtractedViews>();
        assert!(views.world_canvas().is_none());
        assert_eq!(
            views.as_slice()[0].viewport.physical_width,
            window.resolution.physical_width
        );
        let explicit = nara_render_frame::WorldCanvas::new(480, 270).unwrap();
        app.insert_resource(explicit).unwrap();
        app.update_display_boundary(false).unwrap();
        let views = app.world().resource::<ExtractedViews>();
        assert_eq!(views.world_canvas(), Some(explicit));
        assert_eq!(views.as_slice()[0].viewport.extent(), explicit.extent());
    }
}

#[test]
fn orthographic_pbr_drawable_keeps_its_flat_parallax_role_without_adding_a_view() {
    use nara_render_data::{CameraPipelines, ParallaxLayer2d};
    use nara_scene::components::CameraKind;

    let (mut app, window) = app(Vec2::X * 20.0);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<CameraPipelines>()
        .register(CameraKind::Pbr3d);
    let object = world
        .spawn((
            Camera::pbr_3d()
                .try_with_projection(Camera::flat_2d().projection)
                .unwrap(),
            sprite(),
            Pickable2d,
            Transform::IDENTITY,
            ParallaxLayer2d {
                offset: Vec2::ZERO,
                factor: Vec2::ONE,
            },
        ))
        .id();
    let packet = capture(&mut app, &window);
    let [view] = packet.views() else {
        panic!("expected only the flat view")
    };
    assert_ne!(view.camera_entity, object);
    assert_eq!(
        RayPickQuery2d::pick_pointer(app.world(), view, CENTER)
            .unwrap()
            .entity,
        object
    );
    publish(&mut app, &packet);
    assert_eq!(click(&mut app).unwrap().entity, object);
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(view.camera_entity)
        .unwrap()
        .flat_mut()
        .unwrap()
        .parallax = false;
    let packet = capture(&mut app, &window);
    publish(&mut app, &packet);
    assert!(click(&mut app).is_none());
    let hit =
        RayPickQuery2d::pick_pointer(app.world(), &packet.views()[0], CENTER - Vec2::X * 20.0)
            .unwrap();
    assert_eq!(hit.entity, object);
}

#[test]
fn mesh_draw_transform_direct_query_and_cpu_edges_agree_with_and_without_parallax() {
    use nara_render_frame::runtime_integration::ViewEntityTransform2d;
    for enabled in [false, true] {
        let center = Vec2::X * 20.;
        let (mut app, window) = app(center);
        let world = app.world_mut().unwrap();
        world
            .query::<&mut Camera>()
            .single_mut(world)
            .unwrap()
            .flat_mut()
            .unwrap()
            .parallax = enabled;
        let mesh = triangle_mesh(world);
        let entity = world
            .spawn((
                mesh,
                Transform::IDENTITY,
                Pickable2d,
                nara_render_data::ParallaxLayer2d {
                    factor: Vec2::ONE,
                    offset: Vec2::ZERO,
                },
            ))
            .id();
        let packet = capture(&mut app, &window);
        let view = &packet.views()[0];
        publish(&mut app, &packet);
        let draw =
            (app.world().resource::<ViewEntityTransform2d>().0)(app.world(), entity, view).unwrap();
        assert_eq!(draw.translation, if enabled { center } else { Vec2::ZERO });
        for position in [center, Vec2::ZERO] {
            let point = view
                .world_to_viewport(position + Vec2::splat(0.25))
                .unwrap();
            let expected = (position == draw.translation).then_some(entity);
            assert_eq!(pick_mesh_pointer_2d(app.world(), view, point), expected);
            let click = send(&mut app, true, [press(point), release(point)])
                .into_iter()
                .find_map(|event| match event {
                    PointerPickEvent2d::Click { pick, .. } => Some(pick.hit.entity),
                    _ => None,
                });
            assert_eq!(click, expected);
        }
    }
}

#[test]
fn extracted_parallax_survives_camera_mutation_and_unpresented_replacement() {
    use nara_render_frame::runtime_integration::ViewEntityTransform2d;
    let (mut app, window) = app(Vec2::X * 20.);
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn((
            sprite(),
            Transform::IDENTITY,
            Pickable2d,
            nara_render_data::ParallaxLayer2d {
                factor: Vec2::ONE,
                offset: Vec2::ZERO,
            },
        ))
        .id();
    let packet = capture(&mut app, &window);
    let view = &packet.views()[0];
    app.world_mut()
        .unwrap()
        .get_mut::<Camera>(view.camera_entity)
        .unwrap()
        .flat_mut()
        .unwrap()
        .parallax = false;
    let world = app.world();
    assert_eq!(
        (world.resource::<ViewEntityTransform2d>().0)(world, entity, view)
            .unwrap()
            .translation,
        Vec2::X * 20.
    );
    assert_eq!(
        RayPickQuery2d::pick_pointer(world, view, CENTER)
            .unwrap()
            .entity,
        entity
    );
    publish(&mut app, &packet);
    assert_eq!(click(&mut app).unwrap().entity, entity);
    let next = capture(&mut app, &window);
    assert_eq!(click(&mut app).unwrap().entity, entity);
    publish(&mut app, &next);
    assert!(click(&mut app).is_none());
}

#[test]
fn submitted_tiles_share_frozen_painter_order_and_live_eligibility_with_sprites() {
    use nara_render_frame::{
        PresentedSpriteGeometry2d, SpritePickPosition2d, frame::PresentationEpoch,
    };
    use std::{num::NonZeroU64, sync::Arc};
    struct Draw(RayPickHit2d);
    impl PresentedSpriteGeometry2d for Draw {
        fn is_live(&self) -> bool {
            true
        }
        fn pick_filtered(
            &self,
            view: RenderViewId,
            _: SpritePickPosition2d,
            eligible: &dyn Fn(Entity) -> bool,
        ) -> Option<RayPickHit2d> {
            (view == self.0.view && eligible(self.0.entity)).then_some(self.0)
        }
    }
    for (sort, front, exempt) in [
        (3, true, false),
        (-3, false, false),
        (3, true, true),
        (-3, false, true),
    ] {
        let (mut app, window) = app(Vec2::ONE);
        let world = app.world_mut().unwrap();
        let sprite = world
            .spawn((sprite(), Pickable2d, Transform::IDENTITY))
            .id();
        let mask = world
            .spawn((
                Transform::IDENTITY,
                ClipMask2d {
                    size: Vec2::splat(8.),
                    ..Default::default()
                },
            ))
            .id();
        let tile = world
            .spawn((
                PickTileLayer2d::new(Vec2::splat(4.), 1, 1, 0, vec![1]).with_sort_key(sort),
                Pickable2d,
                Transform::IDENTITY,
                ChildOf(mask),
            ))
            .id();
        if exempt {
            world.entity_mut(mask).insert(OriginExempt);
            world.entity_mut(sprite).insert(OriginExempt);
        }
        app.update_display_boundary(false).unwrap();
        let world = app.world();
        let mut packet = build_render_frame_packet_with_world_canvas(
            *world.resource::<nara_app::RuntimeGeneration>(),
            world.resource::<RealTime>().frame,
            Some(window.id),
            [&window],
            world.resource::<ExtractedViews>(),
            None,
        )
        .unwrap()
        .unwrap();
        let live = Arc::default();
        packet.set_submission(
            NonZeroU64::MIN,
            PresentationEpoch::new(Arc::downgrade(&live)),
        );
        let view = packet.views()[0];
        let world = app.world_mut().unwrap();
        world.resource::<PresentedSpritePicks2d>().publish(
            &packet,
            Some(Box::new(Draw(RayPickHit2d {
                entity: sprite,
                camera: view.camera_entity,
                view: view.id,
                screen_position: CENTER,
                world_position: Vec2::ONE,
            }))),
        );
        // Mutate everything before even the first dispatch of the extracted packet.
        world.get_mut::<Sprite>(sprite).unwrap().sort_key = 99;
        world.get_mut::<PickTileLayer2d>(tile).unwrap().cells[0] = 0;
        world.get_mut::<Transform>(tile).unwrap().translation.x = 100.;
        world.get_mut::<ClipMask2d>(mask).unwrap().size = Vec2::ZERO;
        world.spawn((FloatingOrigin3d, Transform::from_xy(REBASE, 0.)));
        app.step_fixed(Duration::from_millis(17)).unwrap();
        let position = if exempt {
            Vec2::ONE
        } else {
            Vec2::new(1. - REBASE, 1.)
        };
        // Only the renderer has confirmed the sprite. Tiles await an exact receipt.
        let fallback = RayPickQuery2d::pick_presented_pointer(
            app.world(),
            packet.presentation_target(),
            packet.presentation_stamp(),
            view.id,
            CENTER,
        )
        .unwrap();
        assert_eq!(
            (fallback.entity, fallback.world_position),
            (sprite, position)
        );
        publish(&mut app, &packet);
        let pick = |app: &App| {
            RayPickQuery2d::pick_presented_pointer(
                app.world(),
                packet.presentation_target(),
                packet.presentation_stamp(),
                view.id,
                CENTER,
            )
            .map(|h| h.entity)
        };
        let expected = if front { tile } else { sprite };
        let hit = RayPickQuery2d::try_pick_presented_pointer(
            app.world(),
            packet.presentation_target(),
            packet.presentation_stamp(),
            view.id,
            CENTER,
            0,
        )
        .unwrap()
        .unwrap();
        assert_eq!(hit.entity, expected);
        assert_eq!(hit.world_position, position);
        assert_eq!(pick(&app), Some(expected));
        assert_eq!(click(&mut app).unwrap().entity, expected);
        app.world_mut()
            .unwrap()
            .entity_mut(expected)
            .insert(Disabled);
        let other = if front { sprite } else { tile };
        assert_eq!(pick(&app), Some(other));
        assert_eq!(click(&mut app).unwrap().entity, other);
        app.world_mut()
            .unwrap()
            .entity_mut(other)
            .insert(PickLocked2d);
        assert_eq!(pick(&app), None);
        assert!(click(&mut app).is_none());
    }
}

#[test]
fn large_parent_rebase_keeps_child_residual_for_pressed_and_fresh_hits() {
    use nara_render_frame::frame::PresentationEpoch;
    use std::{num::NonZeroU64, sync::Arc};
    let far = 16_777_216.;
    let (mut app, window) = app(Vec2::new(far, 0.));
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xy(far, 0.)).id();
    let child = world
        .spawn((
            ChildOf(parent),
            Transform::from_xy(0.25, -1.),
            Pickable2d,
            PickTileLayer2d::new(Vec2::splat(4.), 1, 1, 0, vec![1]),
        ))
        .id();
    let mut packet = capture(&mut app, &window);
    let live = Arc::default();
    packet.set_submission(
        NonZeroU64::MIN,
        PresentationEpoch::new(Arc::downgrade(&live)),
    );
    publish(&mut app, &packet);
    let events = send(&mut app, true, [press(CENTER)]);
    assert!(
        events.iter().any(
            |event| matches!(event,PointerPickEvent2d::Down{pick,..} if pick.hit.entity==child)
        )
    );
    app.world_mut()
        .unwrap()
        .spawn((FloatingOrigin3d, Transform::from_xy(far, 0.)));
    app.step_fixed(Duration::from_millis(17)).unwrap();
    let events = send(&mut app, true, [release(CENTER)]);
    assert!(events.iter().any(|event| matches!(event,PointerPickEvent2d::Up{pick,..} if pick.hit.world_position.x==0.25)),"{events:?}");
    let hit = click(&mut app).unwrap();
    assert_eq!((hit.entity, hit.world_position.x), (child, 0.25));
}

#[test]
fn singular_clip_has_empty_coverage_even_when_inverted() {
    let zero = GlobalTransform::from_affine(Affine3A::from_scale(Vec3::new(1., 0., 1.)));
    for inverted in [true, false] {
        let clip = ClipMask2d {
            size: Vec2::ONE,
            inverted,
            ..Default::default()
        };
        assert_eq!(mask_contains_point(clip, &zero, Vec2::ZERO, None), inverted);
        assert!(!mask_contains_point(clip, &zero, Vec2::NAN, None));
    }
}

#[test]
fn manual_submission_freezes_sparse_occupancy_until_the_next_stamp() {
    use nara_asset::tilemap::{LogicalTile, TileIndex, TilemapMutationLog};
    use nara_render_frame::frame::PresentationEpoch;
    use std::sync::Arc;
    let (mut app, window) = app(Vec2::ZERO);
    let log = TilemapMutationLog::new(Vec2::ONE);
    for x in [0, 2_000_000] {
        log.snapshot().set_logical_cell(
            (x, 0),
            Some(LogicalTile::Manual {
                tile: TileIndex(0),
                transform: Default::default(),
                color: nara_core::Color::WHITE,
            }),
            Default::default(),
        );
    }
    let world = app.world_mut().unwrap();
    let entity = world
        .spawn((
            Transform::IDENTITY,
            log.clone(),
            PickTilemapLayer2d::default(),
        ))
        .id();
    let camera_entity = world.spawn_empty().id();
    app.step_fixed(Duration::from_millis(17)).unwrap();
    assert!(
        app.world()
            .get::<PickTileLayer2d>(entity)
            .unwrap()
            .cells
            .is_empty()
    );
    let runtime = RuntimeInstance::start(App::new()).unwrap();
    let generation = runtime.generation();
    runtime.finish().unwrap();
    let mut views = ExtractedViews::default();
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    let id = RenderViewId::try_acquire().unwrap();
    views.push(ExtractedView {
        id,
        camera_entity,
        target: RenderTarget::PrimaryWindow,
        view_layers: nara_core::RenderLayerMask::DEFAULT,
        viewport,
        order: 0,
        mapping: mapping_2d(Vec2::splat(0.5), viewport).into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let live = Arc::default();
    for frame in [1u64, 2] {
        let mut packet = build_render_frame_packet_with_world_canvas(
            generation,
            frame,
            Some(window.id),
            [&window],
            &views,
            None,
        )
        .unwrap()
        .unwrap();
        packet.set_submission(
            frame.try_into().unwrap(),
            PresentationEpoch::new(Arc::downgrade(&live)),
        );
        publish(&mut app, &packet);
        let pick = |app: &App| {
            RayPickQuery2d::pick_presented_pointer(
                app.world(),
                packet.presentation_target(),
                packet.presentation_stamp(),
                id,
                CENTER,
            )
            .map(|h| h.entity)
        };
        let expected = (frame == 1).then_some(entity);
        assert_eq!(pick(&app), expected);
        log.snapshot()
            .set_logical_cell((0, 0), None, Default::default());
        assert_eq!(click(&mut app).map(|hit| hit.entity), expected);
        assert_eq!(pick(&app), expected);
    }
}

#[test]
fn custom_disabled_relay_preserves_ancestor_clipping() {
    let (mut app, window) = app(Vec2::ZERO);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<HiddenRelay>();
    let root = world
        .spawn((
            Transform::IDENTITY,
            ClipMask2d {
                size: Vec2::splat(4.),
                inverted: true,
                ..Default::default()
            },
        ))
        .id();
    let relay = world.spawn((ChildOf(root), HiddenRelay)).id();
    world.spawn((ChildOf(relay), sprite(), Pickable2d));
    let packet = capture(&mut app, &window);
    publish(&mut app, &packet);
    assert_eq!(
        pick_2d(app.world(), Vec2::ZERO, RenderLayers::DEFAULT),
        None
    );
    assert_eq!(click(&mut app), None);
}

#[cfg(feature = "physics-2d")]
#[test]
fn stale_fixed_colliders_obey_current_disabling_filters_and_generations() {
    use nara_physics2d::{Collider2d, Physics2dPlugin};
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Physics2dPlugin)).unwrap();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<HiddenRelay>();
    let entity = world
        .spawn((Collider2d::circle(1.), Transform::IDENTITY))
        .id();
    app.step_fixed(Duration::from_millis(20)).unwrap();
    let world = app.world_mut().unwrap();
    let query = RayPickQuery2d {
        world_position: Vec2::ZERO,
        layers: RenderLayers::DEFAULT,
    };
    let cast = |world: &World| query.cast_colliders(world, Default::default());
    assert_eq!(cast(world), Some(entity));
    world.entity_mut(entity).insert(HiddenRelay);
    assert_eq!(cast(world), None);
    world
        .entity_mut(entity)
        .remove::<HiddenRelay>()
        .insert(Disabled);
    assert_eq!(cast(world), None);
    world.despawn(entity);
    let replacement = world.spawn_empty().id();
    assert_ne!(entity, replacement);
    assert_eq!(cast(world), None);
}

#[test]
fn manual_capture_excludes_tiles_disabled_by_filters_registered_after_plugin_build() {
    use nara_render_frame::SpritePickPosition2d;
    let (mut app, _) = app(Vec2::ONE);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<HiddenRelay>();
    let tile = world
        .spawn((
            HiddenRelay,
            Pickable2d,
            GlobalTransform::IDENTITY,
            PickTileLayer2d::new(Vec2::splat(4.), 1, 1, 0, vec![1]),
        ))
        .id();
    let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
    let view = ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: world.spawn_empty().id(),
        target: RenderTarget::PrimaryWindow,
        view_layers: RenderLayers::DEFAULT.mask(),
        viewport,
        order: 0,
        mapping: mapping_2d(Vec2::ONE, viewport).into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    };
    let freeze = |world: &World| {
        let frame = presented::FlatFrame::new(view, false);
        frame.observe(world);
        frame
    };
    let hidden = freeze(world);
    world.entity_mut(tile).remove::<HiddenRelay>();
    let pick = |frame: &presented::FlatFrame| {
        frame
            .pick(
                None,
                SpritePickPosition2d::Raster(CENTER),
                Pick2dPolicy::default(),
                None,
                |_| true,
            )
            .map(|h| h.entity)
    };
    assert_eq!(pick(&freeze(world)), Some(tile));
    assert_eq!(pick(&hidden), None);
}

#[test]
fn custom_disabled_relay_preserves_draw_order_for_live_and_frozen_tiles() {
    use nara_render_frame::frame::PresentationEpoch;
    use std::{num::NonZeroU64, sync::Arc};
    let (mut app, window) = app(Vec2::ONE);
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<HiddenRelay>();
    let order = |sub_order| RenderOrder2d {
        sub_order,
        ..Default::default()
    };
    let tile = || {
        (
            PickTileLayer2d::new(Vec2::splat(4.), 1, 1, 0, vec![1]),
            Transform::IDENTITY,
            Pickable2d,
        )
    };
    let group = world.spawn(order(2.)).id();
    let relay = world.spawn((HiddenRelay, ChildOf(group))).id();
    let child = world.spawn((ChildOf(relay), tile())).id();
    let other = world.spawn((tile(), order(1.))).id();
    let mut packet = capture(&mut app, &window);
    publish(&mut app, &packet);
    assert_eq!(
        pick_2d(app.world(), Vec2::ONE, RenderLayers::DEFAULT),
        Some(child)
    );
    assert_eq!(click(&mut app).unwrap().entity, child);
    let live = Arc::default();
    packet.set_submission(
        NonZeroU64::MIN,
        PresentationEpoch::new(Arc::downgrade(&live)),
    );
    publish(&mut app, &packet);
    let pick = |app: &App| {
        RayPickQuery2d::pick_presented_pointer(
            app.world(),
            packet.presentation_target(),
            packet.presentation_stamp(),
            packet.views()[0].id,
            CENTER,
        )
        .map(|h| h.entity)
    };
    assert_eq!(pick(&app), Some(child));
    app.world_mut()
        .unwrap()
        .entity_mut(child)
        .insert(HiddenRelay);
    assert_eq!(pick(&app), Some(other));
    assert_eq!(click(&mut app).unwrap().entity, other);
}
