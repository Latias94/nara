use nara_ecs::{Entity, Mut};
use nara_render_core::{RenderTarget, RenderViewId, ViewLoadOp, ViewMapping3d, ViewportRect};
use nara_scene::spatial::{GlobalTransform, Transform};

use super::*;
use crate::{MAX_WORLD_INTERACTORS, WorldInteractor3d, WorldInteractorState3d};

fn view(clip: Mat4) -> ExtractedView {
    ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        order: 0,
        viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
        mapping: ViewMapping3d::new(clip).unwrap().into(),
        load: ViewLoadOp::Load,
    }
}

fn spawn_contact(world: &mut World, position: Vec3, layers: RenderLayers) -> Entity {
    world
        .spawn((
            WorldInteractor3d::default(),
            GlobalTransform::from_transform(Transform::from_translation(position)),
            layers,
        ))
        .id()
}

fn sample(world: &mut World, trail: &mut FootprintTrail, elapsed_ms: u64, delta_ms: u64) {
    world.init_resource::<WorldInteractorState3d>();
    let time = VirtualTime {
        elapsed: Duration::from_millis(elapsed_ms),
        delta: Duration::from_millis(delta_ms),
        ..Default::default()
    };
    world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
        let mut query = world.query::<(Entity, &WorldInteractor3d, &GlobalTransform)>();
        state.extract(time.delta_seconds(), Default::default(), query.iter(world));
    });
    trail.extract(world, time);
}

#[test]
fn live_contact_outranks_a_full_budget_of_closer_footprints() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    let layers = RenderLayers::DEFAULT;
    let history: Vec<_> = (0..MAX_WORLD_INTERACTORS)
        .map(|i| {
            let position = Vec3::new((i % 8) as f32 * 0.5, 0.0, 2.0 + (i / 8) as f32 * 0.5);
            spawn_contact(&mut world, position, layers)
        })
        .collect();
    sample(&mut world, &mut trail, 100, 100);
    for entity in history {
        assert!(world.despawn(entity));
    }
    let contact = Vec3::new(8.0, 0.0, 2.0);
    spawn_contact(&mut world, contact, layers);
    sample(&mut world, &mut trail, 150, 50);
    assert_eq!(trail.samples.len(), MAX_WORLD_INTERACTORS + 1);

    let view = view(Mat4::from_scale(Vec3::new(0.1, 1.0, 0.1)));
    let selection = trail.select(&view, layers, None, 0.0);
    assert_eq!(selection.rows().len(), MAX_WORLD_INTERACTORS);
    assert_eq!(
        &selection.rows()[0].position_radius[..3],
        &contact.to_array()
    );
}

#[test]
fn shadow_projection_selects_off_camera_contacts_on_the_view_mask() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    let mask = RenderLayers::DEFAULT;
    let origin = Vec3::X * 2_097_152.0;
    let contact = origin + Vec3::new(4.0, 0.0, 0.5);
    spawn_contact(&mut world, contact, mask);
    spawn_contact(&mut world, contact, RenderLayers::layer(1));
    spawn_contact(&mut world, origin - Vec3::X * 4.0, mask);
    sample(&mut world, &mut trail, 100, 100);

    let camera = view(Mat4::IDENTITY);
    assert!(trail.select(&camera, mask, None, 0.0).rows().is_empty());
    let cascade = Mat4::from_translation(Vec3::new(-4.0, 0.0, 0.0));
    let selection = trail.select(&camera, mask, Some((cascade, origin)), 0.0);
    assert_eq!(selection.rows().len(), 1);
    assert_eq!(
        &selection.rows()[0].position_radius[..3],
        &contact.to_array()
    );
}

#[test]
fn paused_updates_move_only_the_current_contact() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    let entity = spawn_contact(&mut world, Vec3::ZERO, RenderLayers::DEFAULT);
    sample(&mut world, &mut trail, 100, 100);

    for x in 1..=100 {
        world
            .entity_mut(entity)
            .insert(GlobalTransform::from_transform(Transform::from_xyz(
                x as f32, 0.0, 0.0,
            )));
        sample(&mut world, &mut trail, 100, 0);
        assert_eq!(trail.footprints.len(), 1);
        assert_eq!(trail.samples.len(), 1);
        assert_eq!(trail.samples[0].row.position_radius[0], x as f32);
    }

    sample(&mut world, &mut trail, 150, 50);
    assert_eq!(trail.footprints.len(), 2);
    assert_eq!(trail.footprints[0].sample.row.position_radius[0], 0.0);
    assert_eq!(trail.footprints[1].sample.row.position_radius[0], 100.0);
}

#[test]
fn coincident_contacts_keep_separate_layer_footprints() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    let masks = [RenderLayers::DEFAULT, RenderLayers::layer(1)];
    let position = Vec3::new(0.0, 0.0, 0.5);
    let entities = masks.map(|mask| spawn_contact(&mut world, position, mask));
    sample(&mut world, &mut trail, 100, 100);
    for entity in entities {
        assert!(world.despawn(entity));
    }
    sample(&mut world, &mut trail, 150, 50);

    let view = view(Mat4::IDENTITY);
    for mask in masks {
        let selection = trail.select(&view, mask, None, 0.0);
        assert_eq!(selection.rows().len(), 1);
        let strength = selection.rows()[0].velocity_strength[3];
        assert!(strength > 0.0 && strength < 1.0);
    }
}

#[test]
fn movable_footprints_keep_small_residuals_at_large_origin_offsets() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    let initial_offset = 1.0e20;
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: [initial_offset, 0.0, 0.0],
        ..Default::default()
    });
    let entity = spawn_contact(&mut world, Vec3::new(0.25, 0.0, 0.5), RenderLayers::DEFAULT);
    sample(&mut world, &mut trail, 100, 100);
    assert!(world.despawn(entity));
    world
        .resource_mut::<WorldOriginOffset3d>()
        .accumulated_offset[0] += 65_536.0;
    sample(&mut world, &mut trail, 150, 0);
    assert_eq!(trail.active_count, 0);
    assert_eq!(trail.samples.len(), 1);
    assert_eq!(trail.samples[0].row.position_radius[0], -65_535.75);
}

#[test]
fn coincident_contacts_in_one_domain_still_merge() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    for _ in 0..2 {
        spawn_contact(&mut world, Vec3::ZERO, RenderLayers::DEFAULT);
    }
    sample(&mut world, &mut trail, 100, 100);
    assert_eq!(trail.active_count, 2);
    assert_eq!(trail.footprints.len(), 1);
}

#[test]
fn retained_footprints_follow_their_contact_domains_through_paused_rebases() {
    use nara_app::{App, RuntimeTimeSettings};
    use nara_ecs::{ChildOf, Disabled};
    use nara_scene::{FloatingOrigin3d, FloatingOriginSettings3d, spatial::SpatialPlugin};

    let mut app = App::new();
    app.add_plugins((
        nara_asset::AssetPlugin,
        SpatialPlugin,
        crate::World3dSimulationPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<FloatingOriginSettings3d>()
        .rebase_threshold = 8.0;
    let anchor = world.spawn(FloatingOrigin3d).id();
    let position = Transform::from_xyz(0.0, 0.0, 0.5);
    let layers = RenderLayers::DEFAULT;
    let movable = world
        .spawn((WorldInteractor3d::default(), position, layers))
        .id();
    let [left, right] = [(); 2].map(|()| {
        let root = world.spawn((OriginExempt, Disabled)).id();
        let relay = world.spawn(ChildOf(root)).id();
        world
            .spawn((
                WorldInteractor3d::default(),
                position,
                layers,
                ChildOf(relay),
            ))
            .id()
    });

    let mut trail = FootprintTrail::default();
    let extract = |trail: &mut FootprintTrail, app: &App| {
        let world = app.world();
        trail.extract(world, *world.resource::<VirtualTime>());
    };
    app.update_with_delta(Duration::from_millis(100)).unwrap();
    extract(&mut trail, &app);
    assert_eq!(trail.active_count, 3);
    assert_eq!(
        trail.footprints.len(),
        3,
        "coincident domains must stay distinct"
    );

    let world = app.world_mut().unwrap();
    assert!(world.despawn(movable));
    assert!(world.despawn(right));
    world.get_mut::<Transform>(left).unwrap().translation.x = 4.0;
    let step = Duration::from_millis(50);
    app.update_with_delta(step).unwrap();
    extract(&mut trail, &app);
    assert_eq!(trail.active_count, 1);
    assert_eq!(trail.footprints.len(), 4);

    let world = app.world_mut().unwrap();
    world
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(0.0)
        .unwrap();
    world.get_mut::<Transform>(left).unwrap().translation.x = 6.0;
    let camera = view(Mat4::IDENTITY);
    let strength_before_pause = trail.samples[trail.active_count].row.velocity_strength[3];
    for (generation, delta, offset) in [(1, 64.0, 64.0), (2, -24.0, 40.0)] {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(anchor)
            .unwrap()
            .translation
            .x = delta;
        app.update_with_delta(step).unwrap();
        let origin = app.world().resource::<WorldOriginOffset3d>();
        assert_eq!(origin.generation, generation);
        assert_eq!(origin.accumulated_offset, [offset, 0.0, 0.0]);

        for _ in 0..2 {
            extract(&mut trail, &app);
            assert_eq!(trail.active_count, 1);
            assert_eq!(trail.samples[0].row.position_radius[0], 6.0);
            assert_eq!(trail.footprints.len(), 4);
            let x = |entity| {
                trail.samples[trail.active_count..]
                    .iter()
                    .find(|sample| sample.entity == entity)
                    .unwrap()
                    .row
                    .position_radius[0]
            };
            assert_eq!(x(movable), -offset as f32);
            assert_eq!(x(left), 0.0);
            assert_eq!(x(right), 0.0);
            let selection = trail.select(&camera, layers, None, 0.0);
            assert_eq!(selection.rows().len(), 2);
            assert!(selection.rows().iter().all(|row| {
                row.position_radius[0] == 0.0 && row.velocity_strength[3] == strength_before_pause
            }));
        }
    }

    app.world_mut()
        .unwrap()
        .resource_mut::<RuntimeTimeSettings>()
        .set_time_scale(1.0)
        .unwrap();
    app.update_with_delta(step).unwrap();
    extract(&mut trail, &app);
    assert_eq!(trail.footprints.len(), 5);
    let selection = trail.select(&camera, layers, None, 0.0);
    assert_eq!(selection.rows().len(), 2);
    assert!(selection.rows().iter().all(|row| {
        let strength = row.velocity_strength[3];
        strength > 0.0 && strength < strength_before_pause
    }));
}

#[test]
fn stacked_history_is_bounded_and_live_only_skips_history() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    for y in 0..(MAX_HISTORY + 64) {
        spawn_contact(&mut world, Vec3::Y * (2 * y) as f32, RenderLayers::layer(1));
    }
    sample(&mut world, &mut trail, 100, 100);
    assert!(!trail.footprints.is_empty());
    assert!(trail.footprints.len() <= MAX_HISTORY);
    assert_eq!(trail.cells.len(), trail.footprints.len());
    let committed = (trail.footprints.len(), trail.cells.len(), trail.last_sample);
    trail.extract_live(&world);
    assert_eq!(
        (trail.footprints.len(), trail.cells.len(), trail.last_sample),
        committed
    );
    assert_eq!(trail.samples.len(), trail.active_count);
    assert!(trail.active_count > 0);
    let field = super::super::interaction_layers(RenderLayers::ALL, RenderLayers::layer(0));
    for sample in &mut trail.samples {
        sample.render_layers = Some(RenderLayers::layer(1));
    }
    let camera = view(Mat4::IDENTITY);
    for projection in [None, Some((Mat4::IDENTITY, Vec3::ZERO))] {
        assert!(
            trail
                .select_live_only(&camera, field, projection, 0.)
                .rows()
                .is_empty()
        );
        assert!(
            !trail
                .select_live_only(&camera, RenderLayers::ALL, projection, 0.)
                .rows()
                .is_empty()
        );
    }
}

#[test]
fn dense_stationary_contacts_survive_gpu_only_frames_until_expiry() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    let contacts: Vec<_> = (0..17)
        .map(|layer| spawn_contact(&mut world, Vec3::ZERO, RenderLayers::layer(layer)))
        .collect();
    for tick in 1..=5 {
        sample(&mut world, &mut trail, 100 * tick, 100);
        assert_eq!(trail.footprints.len(), 17);
        assert!(
            trail
                .footprints
                .iter()
                .all(|fp| fp.last_contact == Duration::from_millis(100 * tick))
        );
    }
    for entity in contacts {
        world.despawn(entity);
    }
    trail.extract_live(&world);
    sample(&mut world, &mut trail, 900, 100);
    assert_eq!(trail.samples.len(), 17);
    assert!(
        trail
            .samples
            .iter()
            .all(|sample| sample.row.velocity_strength[3] > 0.)
    );
    trail.extract_live(&world);
    sample(&mut world, &mut trail, 2700, 100);
    assert!(trail.samples.is_empty() && trail.footprints.is_empty() && trail.cells.is_empty());
}

#[test]
fn patch_contact_precedes_the_cap_for_camera_and_shadow() {
    let mut world = World::new();
    let mut trail = FootprintTrail::default();
    for _ in 0..MAX_WORLD_INTERACTORS {
        spawn_contact(&mut world, Vec3::Z, RenderLayers::DEFAULT);
    }
    let contact = Vec3::new(8., 0., 2.);
    spawn_contact(&mut world, contact, RenderLayers::DEFAULT);
    sample(&mut world, &mut trail, 100, 100);
    let clip = Mat4::from_scale(Vec3::splat(0.1));
    let bounds = nara_core::Aabb3d::new(contact - Vec3::ONE, contact + Vec3::ONE).unwrap();
    for projection in [None, Some((clip, Vec3::ZERO))] {
        for history in [true, false] {
            let selection = trail.select_mode(
                &view(clip),
                RenderLayers::DEFAULT,
                projection,
                0.5,
                history,
                Some(bounds),
            );
            assert_eq!(selection.rows().len(), 1);
            assert_eq!(selection.rows()[0].position_radius[..3], contact.to_array());
        }
    }
}
