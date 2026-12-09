use std::time::Duration;

use nara_app::{App, CoreStage, VirtualTime};
use nara_asset::AssetPlugin;
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource};
use nara_render_3d::Render3dPlugin;
use nara_scene::spatial::{GlobalTransform3d, Spatial3dPlugin, SpatialSet, Transform3d};
use nara_world_3d::{
    World3dPlugin, WorldInteractor3d, WorldInteractorState3d,
    interactors::WorldInteractorExtractSet,
};

#[derive(Default, Resource)]
struct PreviewState(WorldInteractorState3d);

fn sample_preview(
    time: Res<VirtualTime>,
    interactors: Query<(Entity, &WorldInteractor3d, &GlobalTransform3d)>,
    mut preview: ResMut<PreviewState>,
) {
    preview
        .0
        .extract(&[Vec3::ZERO], time.delta_seconds(), interactors.iter());
}

#[test]
fn preview_sampling_leaves_teleport_reset_for_world_extraction() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, Spatial3dPlugin, Render3dPlugin, World3dPlugin))
        .unwrap();
    app.init_resource::<PreviewState>()
        .unwrap()
        .add_systems(
            CoreStage::PostUpdate,
            sample_preview
                .after(SpatialSet::PostUpdate)
                .before(WorldInteractorExtractSet),
        )
        .unwrap();
    let world = app.world_mut().unwrap();
    let moving = world.spawn(WorldInteractor3d::default()).id();
    let disabled = world
        .spawn(WorldInteractor3d {
            enabled: false,
            reset_velocity: true,
            ..Default::default()
        })
        .id();
    let non_finite = world
        .spawn((
            WorldInteractor3d {
                reset_velocity: true,
                ..Default::default()
            },
            Transform3d::from_scale(Vec3::new(f32::NAN, 1.0, 1.0)),
        ))
        .id();
    let dt = Duration::from_millis(125);
    app.update_with_delta(dt).unwrap();

    let world = app.world_mut().unwrap();
    world.get_mut::<Transform3d>(moving).unwrap().translation.x = 64.0;
    world
        .get_mut::<WorldInteractor3d>(moving)
        .unwrap()
        .reset_velocity = true;
    app.update_with_delta(dt).unwrap();

    let world = app.world();
    let preview = &world.resource::<PreviewState>().0;
    let authoritative = world.resource::<WorldInteractorState3d>();
    for state in [preview, authoritative] {
        assert_eq!(state.rows().len(), 1);
        assert_eq!(state.rows()[0].position_radius[0], 64.0);
        assert_eq!(&state.rows()[0].velocity_strength[..3], &[0.0; 3]);
    }
    assert!(
        !world
            .get::<WorldInteractor3d>(moving)
            .unwrap()
            .reset_velocity
    );
    for entity in [disabled, non_finite] {
        assert!(
            world
                .get::<WorldInteractor3d>(entity)
                .unwrap()
                .reset_velocity
        );
    }

    app.world_mut()
        .unwrap()
        .get_mut::<Transform3d>(moving)
        .unwrap()
        .translation
        .x = 65.0;
    app.update_with_delta(dt).unwrap();
    let authoritative = app.world().resource::<WorldInteractorState3d>();
    assert_eq!(
        &authoritative.rows()[0].velocity_strength[..3],
        &[8.0, 0.0, 0.0]
    );
}
