#![cfg(feature = "scene-runtime")]

use std::{sync::Arc, time::Duration};

use nara_app::{App, FixedTime};
use nara_asset::{
    AssetAppExt, AssetPlugin, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak},
};
use nara_core::{AssetId, EntityUuid, Vec2, Vec3};
use nara_ecs::{Messages, bevy_ecs::message::MessageCursor};
use nara_physics2d::{
    Collider2d, ContactEvent2d, Physics2dPlugin, PhysicsWorld2d, RigidBody2d, Velocity2d,
};
use nara_reflect::ComponentRegistryPlugin;
use nara_scene::{
    FloatingOrigin3d, MigrationTarget, RegionId, SceneAsset, SceneLoadState, SceneManager,
    SceneMember, ScenePlugin, WorldOriginOffset3d,
    spatial::{SpatialPlugin, Transform},
};

const EMPTY_SCHEMA_DIGEST: [u8; 16] = [
    0xb6, 0x82, 0x47, 0x2c, 0xe1, 0xe7, 0x0b, 0x28, 0x89, 0x6e, 0xe6, 0xf7, 0x62, 0x15, 0xf6, 0xbe,
];

fn asset_id(tag: u8) -> AssetId {
    format!("0193fc00-1111-7000-8000-0000000000{tag:02x}")
        .parse()
        .unwrap()
}

fn entity_uuid(tag: u8, slot: u8) -> EntityUuid {
    format!("0193fc00-2222-7000-8000-00000000{tag:02x}{slot:02x}")
        .parse()
        .unwrap()
}

fn minimal_scene(entities: &[EntityUuid]) -> Vec<u8> {
    let mut sorted = entities.to_vec();
    sorted.sort();
    let mut out = Vec::new();
    out.extend_from_slice(b"NSCN");
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(sorted.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&EMPTY_SCHEMA_DIGEST);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for uuid in sorted {
        out.extend_from_slice(uuid.as_uuid().as_bytes());
        out.extend_from_slice(&(-1i32).to_le_bytes());
    }
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out
}

#[test]
fn cross_chunk_migration_and_same_tick_origin_rebase_preserve_2d_body_velocity_and_floor_contact() {
    let scene_a = asset_id(1);
    let scene_b = asset_id(2);
    let floor_a_uuid = entity_uuid(1, 1);
    let actor_uuid = entity_uuid(1, 2);
    let floor_b_uuid = entity_uuid(2, 1);

    let bytes_a = minimal_scene(&[floor_a_uuid, actor_uuid]);
    let bytes_b = minimal_scene(&[floor_b_uuid]);
    let source = RuntimeAssetSource::from_npak_archive(Arc::new(
        NpakArchive::from_bytes(
            encode_npak(&[
                NpakInput::new(
                    scene_a,
                    NpakEntryKind::Scene,
                    &bytes_a,
                    NpakCompression::None,
                ),
                NpakInput::new(
                    scene_b,
                    NpakEntryKind::Scene,
                    &bytes_b,
                    NpakCompression::None,
                ),
            ])
            .unwrap(),
        )
        .unwrap(),
    ));

    let mut app = App::new();
    app.add_plugins((
        ComponentRegistryPlugin,
        AssetPlugin,
        ScenePlugin,
        SpatialPlugin,
        Physics2dPlugin,
    ))
    .unwrap();
    app.set_asset_source(source).unwrap();
    let step = Duration::from_millis(16);
    app.insert_resource(FixedTime::new(step).unwrap()).unwrap();

    let (inst_a, inst_b) = {
        let world = app.world_mut().unwrap();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_a).unwrap();
        nara_asset::load_asset_sync::<SceneAsset>(world, scene_b).unwrap();
        let mut manager = world.resource_mut::<SceneManager>();
        (
            manager.load_region_scene(RegionId::new(scene_a, [0, 0, 0])),
            manager.load_region_scene(RegionId::new(scene_b, [1, 0, 0])),
        )
    };
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world().resource::<SceneManager>().state(inst_a),
        Some(&SceneLoadState::Ready)
    );
    assert_eq!(
        app.world().resource::<SceneManager>().state(inst_b),
        Some(&SceneLoadState::Ready)
    );

    // Attach static floors (A: x in [0, 10], B: x in [10, 40]) and dynamic actor resting/sliding on B!
    let (floor_a, actor, floor_b) = {
        let world = app.world_mut().unwrap();
        let m = world.resource::<SceneManager>();
        let floor_a = m.entities(inst_a).unwrap()[&floor_a_uuid];
        let actor = m.entities(inst_a).unwrap()[&actor_uuid];
        let floor_b = m.entities(inst_b).unwrap()[&floor_b_uuid];
        world.entity_mut(floor_a).insert((
            Collider2d::Box {
                half_extents: Vec2::new(5.0, 0.5),
            },
            Transform::from_xy(5.0, -0.5),
        ));
        world.entity_mut(floor_b).insert((
            Collider2d::Box {
                half_extents: Vec2::new(15.0, 0.5),
            },
            Transform::from_xy(25.0, -0.5),
        ));
        world.entity_mut(actor).insert((
            RigidBody2d::Dynamic,
            Collider2d::Circle { radius: 0.5 },
            Transform::from_xy(12.0, 0.48),
            Velocity2d {
                linear: Vec2::new(4.0, 0.0),
                angular: 0.0,
            },
        ));
        (floor_a, actor, floor_b)
    };

    // Settle steady ground contact on Region B's floor while still owned by Region A.
    for _ in 0..4 {
        app.step_fixed(step).unwrap();
    }
    let pre_vel = *app.world().get::<Velocity2d>(actor).unwrap();
    assert!(pre_vel.linear.x > 1.0, "actor must be sliding horizontally");
    assert!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .contacts_with(actor)
            .iter()
            .any(|c| (c.a == floor_b && c.b == actor) || (c.a == actor && c.b == floor_b)),
        "actor must be in steady floor contact with Region B before migration"
    );

    let mut contact_cursor = MessageCursor::<ContactEvent2d>::default();
    let _ = contact_cursor
        .read(app.world().resource::<Messages<ContactEvent2d>>())
        .count();

    // Same tick: migrate actor ownership Region A -> Region B AND trigger WorldOriginRebase AND unload Region A!
    {
        let world = app.world_mut().unwrap();
        let receipt =
            SceneManager::migrate_entity_ownership(world, actor, MigrationTarget::Scene(inst_b))
                .unwrap();
        assert_eq!(receipt.root, actor);
        let anchor = world
            .spawn((
                FloatingOrigin3d,
                Transform::from_translation(Vec3::new(50_000.0, 0.0, 0.0)),
            ))
            .id();
        world.resource_mut::<SceneManager>().despawn_scene(inst_a);
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        assert_eq!(world.resource::<WorldOriginOffset3d>().generation, 1);
        world.despawn(anchor);
    }

    // Region A floor is gone, actor survives with identical ECS Entity owned by Region B!
    assert!(app.world().get_entity(floor_a).is_err());
    assert!(app.world().get_entity(actor).is_ok());
    assert_eq!(
        app.world().get::<SceneMember>(actor),
        Some(&SceneMember(inst_b))
    );

    // Step fixed physics again: continuous contact (zero lost-contact churn!) and continuous velocity!
    for _ in 0..3 {
        app.step_fixed(step).unwrap();
    }
    let post_vel = *app.world().get::<Velocity2d>(actor).unwrap();
    assert!(
        post_vel.linear.x.is_finite() && post_vel.linear.x > 0.5,
        "velocity must remain continuous after cross-chunk migration + rebase: pre={pre_vel:?}, post={post_vel:?}"
    );
    assert!(
        app.world()
            .resource::<PhysicsWorld2d>()
            .contacts_with(actor)
            .iter()
            .any(|c| (c.a == floor_b && c.b == actor) || (c.a == actor && c.b == floor_b)),
        "floor contact must persist continuously after cross-chunk migration + rebase + Region A unload"
    );
    let churn: Vec<_> = contact_cursor
        .read(app.world().resource::<Messages<ContactEvent2d>>())
        .copied()
        .filter(|e| (e.a == floor_b && e.b == actor) || (e.a == actor && e.b == floor_b))
        .collect();
    assert!(
        churn.is_empty(),
        "expected ZERO contact-lost/re-entered churn across migration + rebase, got {churn:?}"
    );
}
