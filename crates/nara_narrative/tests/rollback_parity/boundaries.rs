use super::{product_ref, reactor_dialogue, reactor_quests};
use nara_app::App;
use nara_asset::{AssetPlugin, Assets, allocate_anonymous_handle};
use nara_ecs::DetectChanges;
use nara_narrative::{
    ContentMismatchPolicy, DialogueGraphAsset, MAX_CATALOG_RECORDS, NarrativeAssetLibrary,
    NarrativeCommand, NarrativeConfirmedEffects, NarrativeEffectSource, NarrativePlugin,
    NarrativeRestoreError, NarrativeSnapshot, NarrativeState, QuestCatalogAsset, QuestError,
};
use std::time::Duration;

#[test]
fn restored_sequence_checks_the_whole_reward_batch_before_commit() {
    let mut quest = reactor_quests().quests()[0].clone();
    quest.start_condition = None;
    quest.stages[0].objectives[0].progress_key = Some("power".into());
    quest.reward_commands.push(NarrativeCommand::new("second"));
    let catalog = QuestCatalogAsset::new("overflow", vec![quest]).unwrap();
    for remaining in [0, 1, 2] {
        let mut saved = NarrativeSnapshot {
            committed_effect_sequence: u64::MAX - remaining,
            ..Default::default()
        };
        saved.blackboard.set("power", 3_i64).unwrap();
        let mut state = NarrativeState::new();
        state
            .restore_snapshot(&saved, None, &[], ContentMismatchPolicy::Error)
            .unwrap();
        let mut effects = NarrativeConfirmedEffects::new();
        let before = state.clone();
        let result = state.evaluate_quests(1, product_ref(1), &catalog, &mut effects, None, None);
        if remaining < 2 {
            assert_eq!(result, Err(QuestError::SequenceOverflow));
            assert_eq!(state, before);
            assert_eq!(state.capture_snapshot().unwrap(), saved);
            assert_eq!(effects.pending_count(), 0);
        } else {
            result.unwrap();
            assert_eq!(state.blackboard.get_bool("alpha_escaped"), Some(true));
            assert_eq!(state.committed_effect_sequence, u64::MAX);
            assert_eq!(effects.pending_count(), 2);
            assert_eq!(
                state.enqueue_effect(
                    2,
                    NarrativeEffectSource::QuestReward {
                        quest_id: "extra".into()
                    },
                    NarrativeCommand::new("extra"),
                    &mut effects,
                ),
                Err(QuestError::SequenceOverflow)
            );
            assert_eq!(effects.pending_count(), 2);
        }
    }
}

#[test]
fn catalog_binding_is_transactional_and_quest_ids_are_global() {
    let mut state = NarrativeState::new();
    let mut effects = NarrativeConfirmedEffects::new();
    let catalog = reactor_quests();
    let first = product_ref(1);
    let second = product_ref(2);
    let before = state.canonical_digest();
    assert!(matches!(
        state.start_quest(first, &catalog, "missing", None),
        Err(QuestError::UnknownQuest { .. })
    ));
    assert_eq!(state.canonical_digest(), before);
    let mut broken = catalog.quests()[0].clone();
    broken.start_condition = None;
    broken.stages[0]
        .on_enter
        .push(nara_narrative::NarrativeMutation::Increment {
            key: "broken".into(),
            delta: 1,
        });
    let broken = QuestCatalogAsset::new("broken", vec![broken]).unwrap();
    state.blackboard.set("broken", true).unwrap();
    let before = state.clone();
    assert!(matches!(
        state.evaluate_quests(1, first, &broken, &mut effects, None, None),
        Err(QuestError::Blackboard(_))
    ));
    assert_eq!(state, before);

    state.register_quest_catalog(first, &catalog).unwrap();
    let bound = state.clone();
    let changed = QuestCatalogAsset::new(catalog.catalog_id(), vec![]).unwrap();
    let conflict = QuestCatalogAsset::new("another", catalog.quests().to_vec()).unwrap();
    assert!(matches!(
        state.register_quest_catalog(second, &catalog),
        Err(QuestError::CatalogMismatch { .. })
    ));
    assert!(matches!(
        state.evaluate_quests(2, first, &changed, &mut effects, None, None),
        Err(QuestError::CatalogMismatch { .. })
    ));
    assert!(matches!(
        state.register_quest_catalog(second, &conflict),
        Err(QuestError::QuestIdConflict { .. })
    ));
    assert_eq!(state, bound);
    let saved = state.capture_snapshot().unwrap();
    let mut restored = NarrativeState::new();
    assert!(matches!(
        restored.restore_snapshot(
            &saved,
            None,
            &[&catalog, &conflict],
            ContentMismatchPolicy::Error
        ),
        Err(NarrativeRestoreError::QuestIdConflict { .. })
    ));
    assert!(matches!(
        restored.restore_snapshot(&saved, None, &[], ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::MissingQuestCatalog { .. })
    ));
    assert_eq!(restored, NarrativeState::new());
    restored
        .restore_snapshot(&saved, None, &[&catalog], ContentMismatchPolicy::Error)
        .unwrap();
    assert_eq!(restored, bound);
    assert!(matches!(
        restored.register_quest_catalog(second, &conflict),
        Err(QuestError::QuestIdConflict { .. })
    ));
}

#[test]
fn renaming_a_bound_product_cannot_corrupt_a_snapshot() {
    let mut state = NarrativeState::new();
    let product = product_ref(1);
    let catalog = reactor_quests();
    state.register_quest_catalog(product, &catalog).unwrap();
    let mut saved = state.capture_snapshot().unwrap();
    let renamed = QuestCatalogAsset::new("renamed", vec![]).unwrap();
    assert!(matches!(
        state.register_quest_catalog(product, &renamed),
        Err(QuestError::CatalogMismatch { .. })
    ));
    assert_eq!(state.capture_snapshot().unwrap(), saved);
    let mut restored = NarrativeState::new();
    restored
        .restore_snapshot(&saved, None, &[&catalog], ContentMismatchPolicy::Error)
        .unwrap();
    assert_eq!(restored, state);
    saved
        .quest_catalogs
        .push(nara_narrative::QuestCatalogRecord {
            catalog_id: renamed.catalog_id().into(),
            catalog: product,
            content_digest: renamed.content_digest(),
        });
    assert!(matches!(
        saved.validate(),
        Err(nara_narrative::NarrativeSnapshotError::DuplicateCatalogRecord { .. })
    ));
}

#[test]
fn catalog_limit_allows_idempotent_registration_and_preserves_a_valid_save() {
    let mut state = NarrativeState::new();
    for i in 0..MAX_CATALOG_RECORDS {
        let catalog = QuestCatalogAsset::new(format!("catalog_{i}"), vec![]).unwrap();
        state
            .register_quest_catalog(product_ref(i as u16 + 1), &catalog)
            .unwrap();
    }
    let saved = state.capture_snapshot().unwrap();
    assert_eq!(saved.quest_catalogs.len(), MAX_CATALOG_RECORDS);
    let existing = QuestCatalogAsset::new("catalog_0", vec![]).unwrap();
    state
        .register_quest_catalog(product_ref(1), &existing)
        .unwrap();
    assert_eq!(
        state.register_quest_catalog(product_ref(999), &reactor_quests()),
        Err(QuestError::CatalogCapacityExceeded)
    );
    assert_eq!(state.capture_snapshot().unwrap(), saved);
}

#[test]
fn mounted_assets_follow_eviction_remount_and_explicit_unmount() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, NarrativePlugin)).unwrap();
    app.initialize_simulation().unwrap();
    let graph = allocate_anonymous_handle().unwrap();
    let other = allocate_anonymous_handle().unwrap();
    let quests = allocate_anonymous_handle().unwrap();
    let d = product_ref(10);
    let q = product_ref(11);
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<Assets<DialogueGraphAsset>>()
        .insert(graph, reactor_dialogue());
    world
        .resource_mut::<Assets<QuestCatalogAsset>>()
        .insert(quests, reactor_quests());
    let mut library = world.resource_mut::<NarrativeAssetLibrary>();
    library.mount_dialogue(d, graph);
    library.mount_quest_catalog(q, quests);
    app.update_with_delta(Duration::ZERO).unwrap();
    let last_sync = |app: &App| {
        app.world()
            .get_resource_ref::<NarrativeAssetLibrary>()
            .unwrap()
            .last_changed()
    };
    let initial = last_sync(&app);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(last_sync(&app), initial);
    let world = app.world_mut().unwrap();
    let mut library = world.resource_mut::<NarrativeAssetLibrary>();
    assert!(library.dialogue(d).is_some());
    assert!(library.quest_catalog(q).is_some());
    library.mount_dialogue(d, other);
    assert!(library.dialogue(d).is_none());
    world
        .resource_mut::<Assets<QuestCatalogAsset>>()
        .remove(quests);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    assert!(
        world
            .resource::<NarrativeAssetLibrary>()
            .quest_catalog(q)
            .is_none()
    );
    world
        .resource_mut::<Assets<QuestCatalogAsset>>()
        .insert(quests, reactor_quests());
    world
        .resource_mut::<NarrativeAssetLibrary>()
        .mount_dialogue(d, graph);
    app.update_with_delta(Duration::ZERO).unwrap();
    let mut library = app
        .world_mut()
        .unwrap()
        .resource_mut::<NarrativeAssetLibrary>();
    assert!(library.dialogue(d).is_some());
    assert!(library.quest_catalog(q).is_some());
    assert!(library.unmount_dialogue(d));
    assert!(library.unmount_quest_catalog(q));
    app.update_with_delta(Duration::ZERO).unwrap();
    let library = app.world().resource::<NarrativeAssetLibrary>();
    assert!(library.dialogue(d).is_none());
    assert!(library.quest_catalog(q).is_none());
}
