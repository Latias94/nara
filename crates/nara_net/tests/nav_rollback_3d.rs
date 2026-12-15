#![cfg(all(feature = "rollback", feature = "nav-3d"))]

use std::{sync::Arc, time::Duration};

use nara_app::{App, CoreStage, FixedSimSet};
use nara_asset::AssetPlugin;
use nara_core::Vec3;
use nara_ecs::{IntoScheduleConfigs, World};
use nara_input::{
    ActionContext, ActionId, ActionValue, FixedActionState, InputPlugin, InputSeatId,
    RecordedActions,
};
use nara_nav::{
    Nav3dPlugin, NavAgent3d, NavAreaId, NavMesh3dAsset, NavMesh3dQuery, NavMeshTile3d,
    NavTileBakeError, NavTileBakeRequest, NavTileBaker, NavTileConfig, NavTileCoord,
    TiledNavMesh3d, TiledNavMesh3dPlugin,
};
use nara_net::{
    NetError, NetTick,
    rollback::{RollbackConfig, RollbackSession, RollbackWorldRunner},
};
use nara_scene_data::spatial::Transform3d;

const SEAT: InputSeatId = InputSeatId::PRIMARY;
const REBUILT_TILE: NavTileCoord = NavTileCoord::new(1, 0);

fn floor(min: Vec3, max: Vec3) -> NavMesh3dAsset {
    NavMesh3dAsset::new(
        vec![
            min,
            Vec3::new(max.x, min.y, min.z),
            max,
            Vec3::new(min.x, max.y, max.z),
        ],
        vec![[0, 1, 2], [0, 2, 3]],
    )
    .unwrap()
}

struct FlatBaker;

impl NavTileBaker for FlatBaker {
    fn bake(
        &self,
        _: NavTileCoord,
        request: NavTileBakeRequest,
    ) -> Result<Option<NavMeshTile3d>, NavTileBakeError> {
        let min = request.bounds.min;
        let max = request.bounds.max;
        Ok(Some(NavMeshTile3d::new(floor(
            Vec3::new(min.x, 0., min.y),
            Vec3::new(max.x, 0., max.y),
        ))))
    }
}

fn input(tick: u64) -> RecordedActions {
    if tick != 3 {
        return RecordedActions::default();
    }
    RecordedActions::from_parts(
        [(
            SEAT,
            ActionId::new("retarget").unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap()
}

#[derive(Debug, PartialEq, Eq)]
struct ResultState {
    pose: [u32; 3],
    velocity: [u32; 3],
    digests: Vec<[u8; 32]>,
    tile_generation: Option<u64>,
}

fn run(tiled: bool, late: bool) -> ResultState {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, Nav3dPlugin))
        .unwrap();
    let mesh = floor(Vec3::ZERO, Vec3::new(8., 0., 4.));
    if tiled {
        app.add_plugin(TiledNavMesh3dPlugin::default().with_deterministic_bakes(true))
            .unwrap();
        app.insert_resource(
            TiledNavMesh3d::from_mesh(
                NavTileConfig {
                    tile_size: 4.,
                    ..Default::default()
                },
                &mesh,
            )
            .unwrap()
            .with_baker(FlatBaker),
        )
        .unwrap();
    } else {
        app.insert_resource(NavMesh3dQuery::new(Arc::new(mesh)).unwrap())
            .unwrap();
    }
    let actor = app
        .world_mut()
        .unwrap()
        .spawn((
            Transform3d::from_xyz(0.5, 0., 1.),
            NavAgent3d::autonomous(Vec3::new(7., 0., 1.))
                .with_acceleration(5.)
                .with_speed(3.)
                .with_radius(0.),
        ))
        .id();
    app.add_systems(
        CoreStage::FixedUpdate,
        (move |world: &mut World| {
            if world
                .resource::<FixedActionState>()
                .for_seat(SEAT)
                .pressed("retarget")
            {
                world
                    .get_mut::<NavAgent3d>(actor)
                    .unwrap()
                    .set_destination(Vec3::new(7., 0., 3.));
                if let Some(mut tiled) = world.get_resource_mut::<TiledNavMesh3d>() {
                    tiled.mark_dirty(REBUILT_TILE).unwrap();
                } else {
                    world
                        .resource_mut::<NavMesh3dQuery>()
                        .set_triangle_area(0, NavAreaId(7))
                        .unwrap();
                }
            }
        })
        .in_set(FixedSimSet::GameplayIntent),
    )
    .unwrap();
    let runner = RollbackWorldRunner::new(app).unwrap();
    let generation = |world: &World| {
        world
            .get_resource::<TiledNavMesh3d>()
            .and_then(|grid| grid.tile_generation(REBUILT_TILE))
    };
    let initial_generation = generation(runner.app().world());
    let config = RollbackConfig {
        fixed_dt: Duration::from_millis(100),
        max_rollback_ticks: 16,
        input_delay_ticks: 0,
        seat_count: 1,
    };
    let mut session = RollbackSession::new(config, runner).unwrap();
    for tick in 1..=12 {
        if !late || tick != 3 {
            session
                .submit_input(SEAT, NetTick(tick), input(tick))
                .unwrap();
        }
        session.advance().unwrap();
    }
    if late {
        assert_eq!(generation(session.app().world()), initial_generation);
        assert_eq!(
            session.submit_input(SEAT, NetTick(3), input(3)).unwrap(),
            Some(NetTick(3))
        );
    }
    let world = session.app().world();
    let pose = world.get::<Transform3d>(actor).unwrap().translation;
    assert!(pose.x > 1. && pose.z > 1.5, "{pose:?}");
    let tile_generation = generation(world);
    if tiled {
        assert!(tile_generation.unwrap() > initial_generation.unwrap());
        assert!(
            !world
                .get::<NavAgent3d>(actor)
                .unwrap()
                .tile_corridor()
                .is_empty()
        );
    }
    ResultState {
        pose: pose.to_array().map(f32::to_bits),
        velocity: world
            .get::<NavAgent3d>(actor)
            .unwrap()
            .velocity()
            .to_array()
            .map(f32::to_bits),
        digests: (1..=12)
            .map(|tick| {
                session
                    .digest_record(NetTick(tick))
                    .unwrap()
                    .confirmed
                    .unwrap()
            })
            .collect(),
        tile_generation,
    }
}

#[test]
fn standalone_3d_replays_query_edits_and_acceleration() {
    assert_eq!(run(false, true), run(false, false));
}

#[test]
fn tiled_3d_replays_inline_tile_publication_and_corridor_progress() {
    assert_eq!(run(true, true), run(true, false));
}

#[test]
fn host_timed_tile_baking_is_refused_at_startup() {
    let mut app = App::new();
    app.add_plugins((
        InputPlugin,
        TiledNavMesh3dPlugin::default().with_baker(FlatBaker),
    ))
    .unwrap();
    let error = RollbackWorldRunner::new(app)
        .err()
        .expect("reject host-timed tile baking");
    assert!(matches!(
        &error,
        NetError::UnsupportedRollbackResource("TiledNavMesh3d asynchronous baking")
    ));
    assert!(
        error
            .to_string()
            .contains("TiledNavMesh3dPlugin::with_deterministic_bakes(true)")
    );
}
