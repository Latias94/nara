use std::convert::Infallible;

use nara::{
    asset::cooked::{NpakCompression, NpakInput, encode_npak},
    input::{
        ActionState,
        replay::{
            HeadlessReplayStep, RecordedActions, ReplayDivergenceDetail, ReplayDivergenceKind,
            ReplayQuantityMismatch, ReplayQuantityValue, run_headless_replay,
        },
    },
    reflect::component_registry,
    scene::{authoring::SceneDocument, cook::cook_scene},
};

use super::*;

pub(super) fn cooked_arena(extra: &[u8]) -> GameResult<(RuntimeAssetSource, ReplayMetadata)> {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::headless())?;
    register_scene_roles(&mut app)?;
    let schemas = component_registry(app.world()).ok_or("missing game schema")?;
    let mut scene = SceneDocument::parse_with(
        include_str!("../../assets/night-relay.scene.ron"),
        schemas.components(),
    )?;
    let mut prefab = SceneDocument::parse(include_str!("../../assets/power-cell.prefab.ron"))?;
    for entity in scene.entities.iter_mut().chain(&mut prefab.entities) {
        entity.components.retain(|id, _| {
            matches!(
                id.as_str(),
                "nara.Transform" | "nara.ColliderSource" | "nara.Visibility"
            ) || id.as_str().starts_with("night-relay.")
        });
    }
    let cooked = cook_scene(&scene, schemas, |_| Ok::<_, Infallible>(prefab.clone()))?;
    let id = Sector::One.asset()?;
    let bytes = encode_npak(&[
        NpakInput::new(
            id,
            NpakEntryKind::Scene,
            &cooked.bytes,
            NpakCompression::None,
        ),
        NpakInput::new(
            "84b68638-d79f-46b6-a003-e8741df304e8".parse()?,
            NpakEntryKind::Raw,
            extra,
            NpakCompression::None,
        ),
    ])?;
    let archive = tempfile::NamedTempFile::new()?;
    std::fs::write(archive.path(), bytes)?;
    open_archive(archive.path())
}

#[test]
fn fixed_route_replays_both_tiers_and_detects_changed_observations() -> GameResult<()> {
    let (source, metadata) = cooked_arena(b"extra product")?;
    let (expected, _) = record_route(&source, &metadata)?;
    let (actual, _) = play(&source, &expected, &metadata)?;
    let rules = tolerance();
    assert_eq!(expected.ticks().len(), 1_165);
    assert_eq!(
        expected.metadata().physics_version.as_deref(),
        Some("0.36.1")
    );
    assert!(!expected.metadata().asset_fingerprints.is_empty());
    let wall_ticks = expected
        .ticks()
        .iter()
        .filter_map(|entry| {
            let events = &entry.sample.as_ref()?.events;
            let mut walls = events.iter().filter(|event| event.kind == "wall-contact");
            let wall = walls.next()?;
            assert!(wall.payload.is_empty() && walls.next().is_none());
            Some(entry.tick)
        })
        .count();
    assert!(wall_ticks > 0);
    assert_eq!(
        expected.compare(&actual).status,
        ReplayVerificationStatus::Matched
    );
    assert_eq!(
        expected.compare_with(&actual, &rules).status,
        ReplayVerificationStatus::Matched
    );
    let change = |event| {
        run_headless_replay(&actual, actual.metadata().clone(), |entry| {
            let mut state = ActionState::default();
            entry.load_input(&mut state);
            let mut sample = entry.sample.clone().unwrap();
            if entry.tick == 1 {
                if event {
                    sample.events.clear();
                } else {
                    sample.quantities[0].value = ReplayQuantityValue::Vec2([0.0; 2]);
                }
            }
            Ok::<_, Infallible>(HeadlessReplayStep {
                tick: entry.tick,
                delta: entry.delta,
                actions: RecordedActions::from_state(&state),
                observation: ReplayObservation::new(entry.digest, sample),
            })
        })
    };
    let event = change(true)?;
    assert_eq!(
        expected.compare(&event).divergence.unwrap().kind,
        ReplayDivergenceKind::CausalEvent
    );
    assert_eq!(
        expected
            .compare_with(&event, &rules)
            .divergence
            .unwrap()
            .kind,
        ReplayDivergenceKind::CausalEvent
    );
    let quantity = change(false)?;
    assert!(matches!(
        expected
            .compare_with(&quantity, &rules)
            .divergence
            .unwrap()
            .detail,
        Some(ReplayDivergenceDetail::Quantity {
            reason: ReplayQuantityMismatch::ToleranceExceeded,
            ..
        })
    ));
    Ok(())
}

#[test]
fn replay_consumes_restart_edges_once_and_applies_the_desktop_deadzone() -> GameResult<()> {
    let (source, metadata) = cooked_arena(b"probe")?;
    let mut log = ReplayLog::default();
    let mut actions = ActionState::default();
    let mut desktop = PilotInput::default();
    for tick in 1..=3 {
        let resolved = script_actions(Vec2::new(0.08, 0.08), true, tick != 1)?;
        resolved.load_input(&mut actions);
        assert!(actions.button(PilotInput::RESTART));
        desktop.read_actions(&actions);
        assert_eq!(desktop.movement, Vec2::ZERO);
        assert_eq!(std::mem::take(&mut desktop.restart), tick == 1);
        log.push_tick(
            tick,
            STEP,
            resolved,
            ReplayObservation::digest_only([0; 32]),
        )?;
    }
    let (played, _) = play(&source, &log, &metadata)?;
    for tick in played.ticks() {
        let sample = tick.sample.as_ref().unwrap();
        assert_eq!(sample.events.len(), usize::from(tick.tick == 1));
        if tick.tick == 1 {
            assert_eq!(sample.events[0].kind, "restart");
        }
        assert_eq!(sample.quantities[0].value, Vec2::new(-256.0, 96.0).into());
        assert_eq!(sample.quantities[1].value, Vec2::ZERO.into());
    }
    Ok(())
}

#[test]
fn cook_fingerprint_includes_products_outside_the_scene_dependency_list() -> GameResult<()> {
    let (_, original) = cooked_arena(b"first")?;
    let (_, changed) = cooked_arena(b"second")?;
    assert_eq!(original.mismatches(&changed), ["cook_fingerprint"]);
    Ok(())
}
