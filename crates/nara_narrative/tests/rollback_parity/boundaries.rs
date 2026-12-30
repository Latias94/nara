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
            assert_eq!(state.blackboard().get_bool("alpha_escaped"), Some(true));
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
    state.set_blackboard("broken", true).unwrap();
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

#[test]
fn removed_quests_cannot_leak_into_a_later_binding() {
    use nara_narrative::QuestState;
    let mut quest = reactor_quests().quests()[0].clone();
    quest.start_condition = None;
    let id = quest.quest_id.clone();
    let original = QuestCatalogAsset::new("original", vec![quest.clone()]).unwrap();
    let updated = QuestCatalogAsset::new("original", vec![]).unwrap();
    let unrelated = QuestCatalogAsset::new("unrelated", vec![quest]).unwrap();
    let mut state = NarrativeState::new();
    state
        .start_quest(product_ref(1), &original, &id, None)
        .unwrap();
    let mut saved = state.capture_snapshot().unwrap();
    let before = state.clone();
    assert_eq!(
        state.restore_snapshot(
            &saved,
            None,
            &[&updated],
            ContentMismatchPolicy::ResumeIfNodeExists
        ),
        Err(NarrativeRestoreError::MissingQuest {
            quest_id: id.clone()
        })
    );
    assert_eq!(state, before);
    state
        .restore_snapshot(
            &saved,
            None,
            &[&updated, &unrelated],
            ContentMismatchPolicy::ResetToEntry,
        )
        .unwrap();
    assert!(state.quests().states().is_empty());
    assert_eq!(
        state
            .start_quest(product_ref(2), &unrelated, &id, None)
            .unwrap()
            .len(),
        1
    );
    for terminal in [QuestState::Completed, QuestState::Failed] {
        saved.quests.insert(id.clone(), terminal.clone());
        state
            .restore_snapshot(&saved, None, &[&original], ContentMismatchPolicy::Error)
            .unwrap();
        assert_eq!(state.quests().state(&id), &terminal);
        state
            .restore_snapshot(
                &saved,
                None,
                &[&updated],
                ContentMismatchPolicy::ResumeIfNodeExists,
            )
            .unwrap();
        assert!(state.quests().states().is_empty());
        assert_eq!(
            state
                .start_quest(product_ref(2), &unrelated, &id, None)
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn quest_growth_stops_before_it_can_break_a_persistent_snapshot() {
    let mut template = reactor_quests().quests()[0].clone();
    template.start_condition = None;
    template.auto_start = false;
    let objective = template.stages[0].objectives[0].clone();
    template.stages[0].objectives = (0..32)
        .map(|i| {
            let mut obj = objective.clone();
            obj.objective_id = format!("o{i}");
            obj
        })
        .collect();
    let mut state = NarrativeState::new();
    // Leave one board entry for the stage hook during the rejected transition.
    for i in 0..nara_narrative::MAX_BLACKBOARD_ENTRIES - 1 {
        state.set_blackboard(format!("k{i}"), true).unwrap();
    }
    let mut rejected = false;
    for batch in 0..2 {
        let quests = (0..1000)
            .map(|i| {
                let mut q = template.clone();
                q.quest_id = format!("q{batch}_{i}");
                q
            })
            .collect();
        let catalog = QuestCatalogAsset::new(format!("batch_{batch}"), quests).unwrap();
        for quest in catalog.quests() {
            let result = state.start_quest(product_ref(batch + 1), &catalog, &quest.quest_id, None);
            if let Err(QuestError::CollectionBudgetExceeded { actual }) = result {
                assert!(actual > nara_narrative::MAX_SNAPSHOT_COLLECTION_ELEMENTS);
                assert!(!state.quests().states().contains_key(&quest.quest_id));
                let before = state.clone();
                assert_eq!(
                    state.start_quest(product_ref(batch + 1), &catalog, &quest.quest_id, None),
                    result
                );
                assert_eq!(state, before);
                rejected = true;
                break;
            }
            result.unwrap();
        }
    }
    assert!(rejected);
    // A narrow first stage still fits. A wide second stage must leave the
    // completed objective, lifecycle hooks and effect queue untouched on failure.
    template.quest_id = "staged".into();
    let mut narrow = template.stages[0].clone();
    narrow.stage_id = "narrow".into();
    narrow.objectives.truncate(1);
    narrow
        .on_complete
        .push(nara_narrative::NarrativeMutation::Set {
            key: "advanced".into(),
            value: true.into(),
        });
    template.stages.insert(0, narrow);
    let staged = QuestCatalogAsset::new("staged", vec![template]).unwrap();
    state
        .start_quest(product_ref(3), &staged, "staged", None)
        .unwrap();
    state
        .record_quest_progress(&staged, "staged", "o0", 3, None)
        .unwrap();
    let before = state.clone();
    let mut effects = NarrativeConfirmedEffects::new();
    assert!(matches!(
        state.evaluate_quests(1, product_ref(3), &staged, &mut effects, None, None),
        Err(QuestError::CollectionBudgetExceeded { .. })
    ));
    assert_eq!(state, before);
    assert_eq!(effects.pending_count(), 0);
    for i in 0..nara_narrative::MAX_BLACKBOARD_ENTRIES {
        state.set_blackboard(format!("k{i}"), true).unwrap();
    }
    let root = super::PeerSaveRoot {
        narrative: state.capture_snapshot().unwrap(),
    };
    assert!(root.narrative.total_collection_elements() > 65000);
    assert_eq!(nara_save::round_trip_typed_snapshot(&root).unwrap(), root);
}

#[test]
fn live_capacity_is_shared_across_quests_board_catalogs_and_dialogue() {
    let mut template = reactor_quests().quests()[0].clone();
    template.start_condition = None;
    let objective = template.stages[0].objectives[0].clone();
    template.stages[0].objectives = (0..32)
        .map(|i| nara_narrative::QuestObjectiveDef {
            objective_id: format!("o{i}"),
            ..objective.clone()
        })
        .collect();
    let catalogs = [0, 1].map(|batch| {
        QuestCatalogAsset::new(
            format!("batch{batch}"),
            (0..950)
                .map(|i| {
                    let mut quest = template.clone();
                    quest.quest_id = format!("q{batch}_{i}");
                    quest
                })
                .collect(),
        )
        .unwrap()
    });
    let mut state = NarrativeState::new();
    for (i, catalog) in catalogs.iter().enumerate() {
        for quest in catalog.quests() {
            state
                .start_quest(product_ref(i as u16 + 1), catalog, &quest.quest_id, None)
                .unwrap();
        }
    }
    let saved = state.capture_snapshot().unwrap();
    assert_eq!(saved.total_collection_elements(), 62_702);
    let loaded = [&catalogs[0], &catalogs[1]];
    let mut restored = NarrativeState::new();
    restored
        .restore_snapshot(&saved, None, &loaded, ContentMismatchPolicy::Error)
        .unwrap();
    assert_eq!(restored, state);
    let mut unbound = saved.clone();
    unbound.quest_catalogs.clear();
    assert!(matches!(
        restored.restore_snapshot(&unbound, None, &loaded, ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::MissingQuest { .. })
    ));
    assert_eq!(restored, state);
    for i in 0..2834 {
        state.set_blackboard(format!("k{i}"), true).unwrap();
    }
    let mut full = state.capture_snapshot().unwrap();
    assert_eq!(full.total_collection_elements(), 65_536);
    restored
        .restore_snapshot(&full, None, &loaded, ContentMismatchPolicy::Error)
        .unwrap();
    assert_eq!(restored, state);
    full.blackboard.set("overflow", true).unwrap();
    assert_eq!(full.total_collection_elements(), 65_537);
    assert!(
        restored
            .restore_snapshot(&full, None, &loaded, ContentMismatchPolicy::Error)
            .is_err()
    );
    assert_eq!(restored, state);
    assert_eq!(
        state.set_blackboard("overflow", true),
        Err(QuestError::CollectionBudgetExceeded { actual: 65_537 })
    );
    assert_eq!(
        state.register_quest_catalog(product_ref(3), &reactor_quests()),
        Err(QuestError::CollectionBudgetExceeded { actual: 65_537 })
    );
    assert_eq!(restored, state);
    state.clear_blackboard("k0").unwrap();
    state.set_blackboard("replacement", true).unwrap();
    let graph = reactor_dialogue();
    let mut effects = NarrativeConfirmedEffects::new();
    state.start_dialogue(product_ref(4), &graph);
    state.step_dialogue(1, &graph, &mut effects, None).unwrap();
    state.clear_blackboard("k1").unwrap();
    let before = state.clone();
    assert!(matches!(
        state.step_dialogue(2, &graph, &mut effects, None),
        Err(nara_narrative::NarrativeStepError::CollectionBudgetExceeded { actual: 65_537 })
    ));
    assert_eq!(state, before);
    state.clear_blackboard("k2").unwrap();
    state.step_dialogue(2, &graph, &mut effects, None).unwrap();
    assert_eq!(
        state
            .capture_snapshot()
            .unwrap()
            .total_collection_elements(),
        65_536
    );
    state
        .select_dialogue_choice(&graph, "choice_override")
        .unwrap();
    let before = state.clone();
    assert!(matches!(
        state.step_dialogue(3, &graph, &mut effects, None),
        Err(nara_narrative::NarrativeStepError::CollectionBudgetExceeded { actual: 65_538 })
    ));
    assert_eq!(state, before);
    assert_eq!(effects.pending_count(), 0);
    state.clear_blackboard("k3").unwrap();
    state.clear_blackboard("k4").unwrap();
    state.step_dialogue(3, &graph, &mut effects, None).unwrap();
    assert_eq!(
        state
            .capture_snapshot()
            .unwrap()
            .total_collection_elements(),
        65_536
    );
    state.ack_dialogue_command(1).unwrap();
    state
        .register_quest_catalog(product_ref(3), &reactor_quests())
        .unwrap();
}
