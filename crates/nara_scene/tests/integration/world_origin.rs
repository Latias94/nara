use std::time::Duration;

use nara_app::{App, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_core::Vec3;
use nara_ecs::IntoScheduleConfigs;
use nara_ecs::{Component, Disabled, Messages, Query, Res};
use nara_scene::{
    EntityIdentity, FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebaseSet,
    spatial::{ChildOf, GlobalTransform, SpatialPlugin, Transform},
};

#[test]
fn exempt_relay_domains_include_disabled_descendants_and_never_shift() {
    use nara_scene::spatial::{OriginExempt, SpatialRoots, WorldOriginRebasePoses3d};

    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((FloatingOrigin3d, Transform::from_xyz(8000.0, 0.0, 0.0)));
    let relay = world.spawn(OriginExempt).id();
    let child = world
        .spawn((
            ChildOf(relay),
            Transform::from_xyz(7.0, 9.0, 11.0),
            Disabled,
        ))
        .id();
    let bare = world.spawn((ChildOf(child), Disabled)).id();
    let movable_relay = world.spawn(Disabled).id();
    let movable = world
        .spawn((ChildOf(movable_relay), Transform::IDENTITY))
        .id();
    let enabled = world.spawn((ChildOf(bare), Transform::IDENTITY)).id();
    app.add_systems(
        nara_app::CoreStage::PostUpdate,
        (move |mut roots: SpatialRoots| {
            assert!(roots.is_exempt(enabled));
            assert!(!roots.contains(enabled));
            assert!(roots.contains(movable));
            assert!(!roots.is_exempt(movable));
        })
        .in_set(nara_scene::spatial::SpatialSet::PostRebaseRefresh),
    )
    .unwrap();
    app.add_systems(
        WorldOriginRebase,
        (move |mut roots: SpatialRoots, poses: nara_ecs::Res<WorldOriginRebasePoses3d>| {
            assert!(roots.is_exempt(child));
            assert!(roots.is_exempt(bare));
            assert!(!roots.contains(child));
            assert_eq!(
                poses.translate_position(bare, Vec3::ONE, -Vec3::X * 8000.0),
                Vec3::ONE
            );
        })
        .in_set(WorldOriginRebaseSet),
    )
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(app.world().resource::<WorldOriginOffset3d>().generation, 1);
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(child)
            .unwrap()
            .translation(),
        Vec3::new(7.0, 9.0, 11.0)
    );
}

#[test]
fn an_exempt_marker_beneath_a_movable_transform_rejects_the_whole_rebase() {
    use nara_scene::spatial::OriginExempt;

    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_xyz(8000.0, 0.0, 0.0)))
        .id();
    let singular = world.spawn(Transform::from_scale(Vec3::ZERO)).id();
    let relay = world.spawn((ChildOf(singular), Disabled)).id();
    world.spawn((ChildOf(relay), OriginExempt, Disabled));
    let before = *world.resource::<WorldOriginOffset3d>();
    let mut cursor = world
        .resource::<Messages<WorldOriginRebaseEvent>>()
        .get_cursor_current();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(*app.world().resource::<WorldOriginOffset3d>(), before);
    assert_eq!(
        app.world().get::<Transform>(anchor).unwrap().translation.x,
        8000.0
    );
    assert!(
        cursor
            .read(app.world().resource::<Messages<WorldOriginRebaseEvent>>())
            .next()
            .is_none()
    );
}

#[test]
fn repeated_rebases_propagate_roots_and_keep_absolute_child_positions() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(FloatingOriginSettings3d {
        grid_snap: 100.0,
        axis_mask: [true, false, true],
        ..Default::default()
    });
    let anchor = world.spawn(FloatingOrigin3d).id();
    let root = world.spawn(Transform::from_xyz(50_016.0, 2.0, -8.0)).id();
    let intermediate = world.spawn(ChildOf(root)).id();
    let child = world
        .spawn((ChildOf(intermediate), Transform::from_xyz(1.0, 4.0, 2.0)))
        .id();
    let orphan_root = world.spawn_empty().id();
    let branch = world
        .spawn((
            ChildOf(orphan_root),
            Transform::from_xyz(50_001.0, 0.0, 0.0),
        ))
        .id();
    let mut events = app
        .world()
        .resource::<Messages<WorldOriginRebaseEvent>>()
        .get_cursor();

    for (index, delta) in [10_000.0, 15_000.0, 25_000.0].into_iter().enumerate() {
        app.world_mut()
            .unwrap()
            .get_mut::<Transform>(anchor)
            .unwrap()
            .translation = Vec3::new(delta + 4.0, 2800.0, 0.0);
        if index % 2 == 0 {
            app.update_with_delta(Duration::ZERO).unwrap();
        } else {
            app.step_fixed(Duration::from_millis(16)).unwrap();
        }
        let world = app.world();
        let origin = *world.resource::<WorldOriginOffset3d>();
        assert_eq!(origin.generation, index as u64 + 1);
        assert_eq!(origin.last_delta, Vec3::X * delta);
        assert_eq!(
            world.get::<GlobalTransform>(anchor).unwrap().translation(),
            Vec3::new(4.0, 2800.0, 0.0)
        );
        assert_eq!(
            world.get::<Transform>(child).unwrap().translation,
            Vec3::new(1.0, 4.0, 2.0)
        );
        let child_local = world.get::<GlobalTransform>(child).unwrap().translation();
        assert_eq!(
            origin.local_to_world_f64(child_local),
            [50_017.0, 6.0, -6.0]
        );
        assert_eq!(
            origin.world_f64_to_local([50_017.0, 6.0, -6.0]),
            child_local
        );
        let branch_local = world.get::<GlobalTransform>(branch).unwrap().translation();
        assert_eq!(
            origin.local_to_world_f64(branch_local),
            [50_001.0, 0.0, 0.0]
        );
        assert_eq!(
            events
                .read(world.resource::<Messages<WorldOriginRebaseEvent>>())
                .copied()
                .collect::<Vec<_>>(),
            [WorldOriginRebaseEvent {
                delta: Vec3::X * delta,
                accumulated_offset: origin.accumulated_offset,
                generation: origin.generation,
            }]
        );
    }
    assert_eq!(
        app.world()
            .resource::<WorldOriginOffset3d>()
            .accumulated_offset,
        [50_000.0, 0.0, 0.0]
    );
}

#[test]
fn origin_anchor_follows_uuid_across_spawn_orders() {
    let low = EntityIdentity("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let high = EntityIdentity("0193a100-1111-7000-8000-000000000002".parse().unwrap());
    for (reverse, extra) in [(false, false), (true, false), (true, true)] {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let world = app.world_mut().unwrap();
        world.spawn((FloatingOrigin3d, Transform::from_xyz(-12_000.0, 0.0, 0.0)));
        let mut anchors = [(low, 4000.0), (high, 8000.0)];
        if reverse {
            anchors.reverse();
        }
        for (id, x) in anchors {
            if extra {
                world.spawn(Transform::from_xyz(16_000.0, 0.0, 0.0));
            }
            world.spawn((id, FloatingOrigin3d, Transform::from_xyz(x, 0.0, 0.0)));
        }
        app.step_fixed(Duration::from_millis(10)).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let origin = app.world().resource::<WorldOriginOffset3d>();
        assert_eq!(origin.accumulated_offset, [4000.0, 0.0, 0.0]);
        assert_eq!(origin.generation, 1);
    }
}

#[test]
fn a_stale_anchor_below_a_cycle_yields_to_the_next_valid_anchor() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    let mut anchors = [
        world.spawn(FloatingOrigin3d).id(),
        world.spawn(FloatingOrigin3d).id(),
    ];
    anchors.sort_by_key(|entity| entity.to_bits());
    let [invalid, valid] = anchors;
    let parent = world.spawn(Transform::from_xyz(4000.0, 0.0, 0.0)).id();
    let middle = world.spawn(ChildOf(parent)).id();
    world.entity_mut(invalid).insert(ChildOf(middle));
    world
        .entity_mut(valid)
        .insert(Transform::from_xyz(8000.0, 0.0, 0.0));
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(invalid)
            .unwrap()
            .translation()
            .x,
        4000.0
    );

    let world = app.world_mut().unwrap();
    world.entity_mut(parent).insert(ChildOf(middle));
    world.resource_mut::<FloatingOriginSettings3d>().enabled = true;
    app.update_with_delta(Duration::ZERO).unwrap();
    app.step_fixed(Duration::from_millis(10)).unwrap();
    let origin = app.world().resource::<WorldOriginOffset3d>();
    assert_eq!(origin.accumulated_offset, [8000.0, 0.0, 0.0]);
    assert_eq!(origin.generation, 1);
    assert_eq!(
        app.world()
            .get::<GlobalTransform>(valid)
            .unwrap()
            .translation(),
        Vec3::ZERO
    );

    app.world_mut()
        .unwrap()
        .entity_mut(parent)
        .remove::<ChildOf>();
    app.update_with_delta(Duration::ZERO).unwrap();
    let origin = app.world().resource::<WorldOriginOffset3d>();
    assert_eq!(origin.generation, 2);
    assert_eq!(origin.last_delta.x, 4000.0);
}

#[derive(Component)]
struct HiddenRoot;

#[derive(Component)]
#[component(storage = "SparseSet")]
struct HiddenBranch;

#[derive(Component)]
struct RetainedEffectPoint(Vec3);

#[test]
fn finish_registered_rebase_systems_include_disabled_entities() {
    struct RetainedEffectPlugin;

    impl Plugin for RetainedEffectPlugin {
        fn declaration() -> &'static PluginDeclaration {
            const DECLARATION: PluginDeclaration = PluginDeclaration::new(
                PluginId::new("test.retained-effect"),
                PluginCategory::Runtime,
            );
            &DECLARATION
        }

        fn build(&self, _: &mut App) -> Result<(), PluginError> {
            Ok(())
        }

        fn finish(&self, app: &mut App) -> Result<(), PluginError> {
            app.add_systems(
                WorldOriginRebase,
                (|event: Res<WorldOriginRebaseEvent>,
                  mut points: Query<&mut RetainedEffectPoint>| {
                    for mut point in &mut points {
                        point.0 -= event.delta;
                    }
                })
                .in_set(WorldOriginRebaseSet),
            )?;
            Ok(())
        }
    }

    let mut app = App::new();
    app.add_plugins((SpatialPlugin, RetainedEffectPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.spawn((FloatingOrigin3d, Transform::from_xyz(50_000.0, 0.0, 0.0)));
    let effect = world
        .spawn((Disabled, RetainedEffectPoint(Vec3::new(50_002.0, 3.0, 0.0))))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<RetainedEffectPoint>(effect).unwrap().0,
        Vec3::new(2.0, 3.0, 0.0)
    );
}

#[test]
fn rebase_updates_disabled_hierarchy_and_handlers_without_enabling_normal_queries() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<HiddenRoot>();
    world.register_disabling_component::<HiddenBranch>();
    let root = world
        .spawn((HiddenRoot, Transform::from_xyz(50_000.0, 0.0, 0.0)))
        .id();
    let middle = world.spawn((ChildOf(root), HiddenBranch)).id();
    let child = world
        .spawn((
            ChildOf(middle),
            HiddenBranch,
            Transform::from_xyz(0.0018, 3.0, 0.0),
            RetainedEffectPoint(Vec3::new(50_002.0, 3.0, 0.0)),
        ))
        .id();
    world.spawn((FloatingOrigin3d, Transform::from_xyz(50_000.0, 0.0, 0.0)));
    app.add_systems(
        WorldOriginRebase,
        (|event: Res<WorldOriginRebaseEvent>, mut points: Query<&mut RetainedEffectPoint>| {
            for mut point in &mut points {
                point.0 -= event.delta;
            }
        })
        .run_if(|points: Query<&RetainedEffectPoint>| !points.is_empty())
        .in_set(WorldOriginRebaseSet),
    )
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert_eq!(
        world.get::<Transform>(root).unwrap().translation,
        Vec3::ZERO
    );
    assert_eq!(
        world.get::<Transform>(child).unwrap().translation,
        Vec3::new(0.0018, 3.0, 0.0)
    );
    assert_eq!(
        world.get::<GlobalTransform>(child).unwrap().translation(),
        Vec3::new(0.0018, 3.0, 0.0)
    );
    assert_eq!(
        world.get::<RetainedEffectPoint>(child).unwrap().0,
        Vec3::new(2.0, 3.0, 0.0)
    );
    let mut ordinary = world.query::<&RetainedEffectPoint>();
    assert_eq!(ordinary.iter(world).count(), 0);
    world.entity_mut(child).remove::<HiddenBranch>();
    assert_eq!(ordinary.iter(world).count(), 1);
}

#[test]
fn rebase_initializes_handlers_added_to_the_world_after_startup() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world_mut().unwrap();
    world.register_disabling_component::<HiddenRoot>();
    let delta = Vec3::new(50_000.0, 0.0, 0.0);
    let entity = world
        .spawn((HiddenRoot, RetainedEffectPoint(delta + Vec3::Y)))
        .id();
    world.spawn((FloatingOrigin3d, Transform::from_translation(delta)));
    world
        .resource_mut::<nara_ecs::bevy_ecs::schedule::Schedules>()
        .add_systems(
            WorldOriginRebase,
            (|event: Res<WorldOriginRebaseEvent>, mut points: Query<&mut RetainedEffectPoint>| {
                for mut point in &mut points {
                    point.0 -= event.delta;
                }
            })
            .in_set(WorldOriginRebaseSet),
        );

    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().get::<RetainedEffectPoint>(entity).unwrap().0,
        Vec3::Y
    );
}

#[cfg(feature = "runtime")]
#[test]
fn world_partition_requires_the_shared_spatial_plugin() {
    use nara_app::{AddPluginsError, Plugin, PluginPlanError};
    use nara_asset::AssetPlugin;
    use nara_reflect::ComponentRegistryPlugin;
    use nara_scene::{ScenePlugin, WorldPartitionPlugin, spatial::SPATIAL_PLUGIN_ID};

    let mut app = App::new();
    app.add_plugins((AssetPlugin, ComponentRegistryPlugin, ScenePlugin))
        .unwrap();
    let result = app.add_plugin(WorldPartitionPlugin);
    assert!(matches!(
        result,
        Err(AddPluginsError::Plan(PluginPlanError::MissingPlugin { plugin, required }))
            if plugin == WorldPartitionPlugin::declaration().id && required == SPATIAL_PLUGIN_ID
    ));
    assert_eq!(SpatialPlugin::declaration().id, SPATIAL_PLUGIN_ID);
    app.add_plugins((
        nara_scene_data::spatial::SpatialPlugin,
        WorldPartitionPlugin,
    ))
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.has_plugin(SPATIAL_PLUGIN_ID));
}
