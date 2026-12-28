#![forbid(unsafe_code)]
#![cfg(all(
    feature = "gameplay",
    any(target_os = "linux", target_os = "macos", windows)
))]
use nara_app::{App, CoreStage, FixedTime};
use nara_ecs::{IntoScheduleConfigs, Res, ResMut, World};
use nara_gameplay::{fixture::*, *};

#[path = "gameplay_cross_track/input.rs"]
mod input;
#[path = "gameplay_cross_track/observe.rs"]
mod observe;
#[path = "gameplay_cross_track/rollback.rs"]
mod rollback;

fn actor(id: u8) -> ActorKey {
    ActorKey {
        entity: GameplayEntityKey::Authored(EntityUuid::try_from_bytes([id; 16]).unwrap()),
        incarnation: 1,
    }
}
fn value(n: i64) -> GameplayValue {
    GameplayValue::from_int_checked(n).unwrap()
}
fn transition(actor: ActorKey, ability: &str, input_token: Option<InputToken>) -> GameplayCommand {
    GameplayCommand::Transition(TransitionRequest {
        actor,
        ability_id: ability.into(),
        input_token,
    })
}
fn hurt(actor: ActorKey) -> HurtboxProjection {
    HurtboxProjection {
        actor,
        shape: HitShape::TwoD(HitShape2d::Circle {
            center: Position2::default(),
            radius: SpatialUnits::new(1024).unwrap(),
        }),
        mask: CollisionMask::ALL,
    }
}
fn catalog(spec: &GameplayCatalogSpec) -> GameplayCatalogAsset {
    compile_catalog(spec).unwrap()
}
fn tick(state: &GameplayState) -> GameplayTickInput {
    GameplayTickInput {
        sim_tick: state.sim_tick,
        ..Default::default()
    }
}
fn sword() -> GameplayCatalogSpec {
    let mut spec = sample_catalog_spec();
    let strike = &mut spec.abilities[0];
    // Both parts of the arc share a pulse. Cursor 1 samples pulse zero,
    // cursors 2 and 3 sample the same second pulse.
    let arc = &mut strike.windows[0];
    arc.start = ActionTick(0);
    let WindowKind::Hitbox(h) = &mut arc.kind else {
        unreachable!()
    };
    h.damage.attacker_hitstop = TickSpan(2);
    h.damage.target_hitstop = TickSpan(2);
    h.damage.stagger = TickSpan(0);
    let mut tip = arc.clone();
    tip.id = "tip".into();
    tip.ordinal = 2;
    let WindowKind::Hitbox(h) = &mut tip.kind else {
        unreachable!()
    };
    h.shape = h
        .shape
        .translated(Position3 {
            x: SpatialUnits::new(512).unwrap(),
            ..Default::default()
        })
        .unwrap();
    strike.windows.push(tip);
    strike.windows.push(ActionWindow {
        id: "cancel".into(),
        start: ActionTick(2),
        end: ActionTick(4),
        ordinal: 3,
        kind: WindowKind::Cancel {
            abilities: vec!["dash".into()],
        },
    });
    strike.events.extend([
        PointEvent {
            tick: ActionTick(0),
            ordinal: 4,
            kind: PointEventKind::Settle("start".into()),
        },
        PointEvent {
            tick: ActionTick(2),
            ordinal: 5,
            kind: PointEventKind::Present("follow".into()),
        },
        PointEvent {
            tick: ActionTick(2),
            ordinal: 6,
            kind: PointEventKind::Settle("reward".into()),
        },
    ]);
    spec.abilities.push(AbilitySpec {
        id: "dash".into(),
        action_id: "dash".into(),
        duration: ActionTick(3),
        cooldown: TickSpan(0),
        requires: None,
        costs: vec![],
        combos: vec![],
        windows: vec![ActionWindow {
            id: "dodge".into(),
            start: ActionTick(0),
            end: ActionTick(1),
            ordinal: 0,
            kind: WindowKind::Invuln,
        }],
        events: vec![PointEvent {
            tick: ActionTick(0),
            ordinal: 1,
            kind: PointEventKind::Present("dash".into()),
        }],
    });
    spec
}

#[test]
fn cold_and_warm_cook_feed_the_runtime_loader_and_combat() {
    use nara_asset::{
        AssetAppExt, AssetPlugin, Assets, NpakEntryKind, RuntimeAssetSource, cook::hash,
        load_asset_sync,
    };
    use nara_cook::{
        delivery::{cook_project, verify_bake_archive},
        process::ProjectTrust,
    };
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    let id = "0193a100-1111-7000-8000-000000000001";
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname='Relay'\nversion='1.0.0'\n[delivery]\nassets=['{id}']\n"),
    )
    .unwrap();
    let source = ron::to_string(&sword()).unwrap();
    fs::write(assets.join("relay.gameplay.ron"), &source).unwrap();
    fs::write(
        assets.join("relay.gameplay.ron.meta"),
        format!(r#"AssetMeta(id:"{id}",importer:"nara.gameplay",settings:())"#),
    )
    .unwrap();
    let cook = || cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let cold = cook();
    assert_eq!((cold.cache_hits, cold.cache_misses), (0, 1));
    let first = fs::read(cold.archive).unwrap();
    let warm = cook();
    assert_eq!((warm.cache_hits, warm.cache_misses), (1, 0));
    let bytes = fs::read(warm.archive).unwrap();
    assert_eq!(first, bytes);
    let archive = verify_bake_archive(root, &assets).unwrap();
    let id = id.parse().unwrap();
    assert_eq!(NpakEntryKind::Gameplay.to_wire(), 38);
    let product = archive.read_kind(id, NpakEntryKind::Gameplay).unwrap();
    assert_eq!(product, compile_ron(&source).unwrap());
    let catalog_digest = CatalogDigest(*hash::hash_bytes(&product).as_bytes());
    let mut app = App::new();
    app.add_plugins((AssetPlugin, GameplayPlugin)).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_bytes(bytes).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<GameplayCatalogAsset>(world, id).unwrap();
    let loaded = world
        .resource::<Assets<GameplayCatalogAsset>>()
        .get(handle)
        .unwrap();
    assert_eq!(loaded.digest(), catalog_digest);
    let mut state = GameplayState::new(loaded.binding());
    let runtime = GameplayRuntime::new(loaded.clone());
    let mut start = tick(&state);
    start.commands = vec![
        GameplayCommand::Spawn(actor(1)),
        GameplayCommand::Spawn(actor(2)),
        transition(actor(1), "strike", None),
    ];
    runtime.step(&mut state, &start).unwrap();
    let mut swing = tick(&state);
    swing.combat.hurtboxes.push(hurt(actor(2)));
    let result = runtime.step(&mut state, &swing).unwrap();
    assert_eq!(result.hits.hits.len(), 1);
    assert_eq!(result.presentation[0].cue, "swing".into());
    assert_eq!(
        state.actors[&actor(2)].attributes.current[&"health".into()],
        value(90)
    );
}
