use nara_app::RealTime;
use nara_core::{Affine3A, Vec3};
use nara_ecs::Disabled;
use nara_render_2d::{Camera2d, Camera2dPlugin};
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
        Camera2dPlugin,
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
        Camera2d {
            viewport_height: 100.0,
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
