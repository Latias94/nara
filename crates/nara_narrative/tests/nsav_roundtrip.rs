#![cfg(feature = "cooked")]

use std::collections::BTreeMap;

use nara_core::{AssetId, source::AssetProductRef};
use nara_narrative::{
    CatalogReconcileOutcome, ContentDigest, ContentMismatchPolicy, DialogueChoiceOption,
    DialogueGraphAsset, DialogueNode, DialogueNodeKind, DialogueSession, DialogueStepOutcome,
    DialogueWaitState, MAX_SNAPSHOT_COLLECTION_ELEMENTS, NarrativeBlackboard, NarrativeCommand,
    NarrativeMutation, NarrativeRestoreError, NarrativeSnapshot, NarrativeSnapshotError,
    NarrativeValue, QuestCatalogAsset, QuestCatalogRecord, QuestDef, QuestObjectiveDef,
    QuestStageDef, QuestState, QuestTracker, ReconcileOutcome,
};
use nara_reflect::Schema;
use nara_save::{MemorySaveBackend, SaveStore, decode_typed_snapshot, round_trip_typed_snapshot};

#[derive(Debug, Clone, PartialEq, Eq, Schema)]
#[schema(crate = "nara_reflect", id = "game.CampaignSave", version = 1)]
struct CampaignSave {
    chapter: u32,
    play_ticks: u64,
    narrative: NarrativeSnapshot,
}

fn product_ref(suffix: u16) -> AssetProductRef {
    let id: AssetId = format!("01950000-0000-7000-8000-00000000{suffix:04x}")
        .parse()
        .unwrap();
    AssetProductRef::primary(id)
}

fn dialogue_v1() -> DialogueGraphAsset {
    DialogueGraphAsset::new(
        "airlock.talk",
        "intro",
        vec![
            DialogueNode {
                id: "intro".into(),
                kind: DialogueNodeKind::Line {
                    speaker_key: Some("npc.engineer".into()),
                    text_key: "dlg.airlock.intro".into(),
                    args: vec![],
                    plural_count: None,
                    next: "reactor_choice".into(),
                },
            },
            DialogueNode {
                id: "reactor_choice".into(),
                kind: DialogueNodeKind::Choice {
                    prompt_key: Some("dlg.airlock.prompt".into()),
                    prompt_args: vec![],
                    prompt_plural_count: None,
                    options: vec![
                        DialogueChoiceOption {
                            choice_id: "bypass".into(),
                            text_key: "dlg.airlock.bypass".into(),
                            args: vec![],
                            plural_count: None,
                            condition: None,
                            next: "cmd_open".into(),
                        },
                        DialogueChoiceOption {
                            choice_id: "abort".into(),
                            text_key: "dlg.airlock.abort".into(),
                            args: vec![],
                            plural_count: None,
                            condition: None,
                            next: "done".into(),
                        },
                    ],
                },
            },
            DialogueNode {
                id: "cmd_open".into(),
                kind: DialogueNodeKind::Command {
                    command: NarrativeCommand::new("unlock_airlock").with_arg("bay", 3_i64),
                    next: "done".into(),
                },
            },
            DialogueNode {
                id: "done".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap()
}

/// Inserts multiple nodes alphabetically BEFORE `reactor_choice` so any raw `Vec` index would have
/// shifted to the wrong node, proving stable `node_id` restoration works honestly.
fn dialogue_v2_shifted_indices() -> DialogueGraphAsset {
    let mut nodes = dialogue_v1().nodes().to_vec();
    for extra in ["aaa_prologue_0", "aaa_prologue_1", "aaa_prologue_2"] {
        nodes.push(DialogueNode {
            id: extra.into(),
            kind: DialogueNodeKind::Line {
                speaker_key: None,
                text_key: "dlg.extra".into(),
                args: vec![],
                plural_count: None,
                next: "done".into(),
            },
        });
    }
    DialogueGraphAsset::new("airlock.talk", "intro", nodes).unwrap()
}

fn dialogue_v3_deleted_node() -> DialogueGraphAsset {
    DialogueGraphAsset::new(
        "airlock.talk",
        "intro",
        vec![
            DialogueNode {
                id: "intro".into(),
                kind: DialogueNodeKind::Line {
                    speaker_key: None,
                    text_key: "dlg.airlock.intro".into(),
                    args: vec![],
                    plural_count: None,
                    next: "done".into(),
                },
            },
            DialogueNode {
                id: "done".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap()
}

fn quests_v1() -> QuestCatalogAsset {
    QuestCatalogAsset::new(
        "campaign.main",
        vec![QuestDef {
            quest_id: "restore_power".into(),
            title_key: "q.power.title".into(),
            description_key: "q.power.desc".into(),
            prerequisites: vec![],
            auto_start: true,
            start_condition: None,
            stages: vec![QuestStageDef {
                stage_id: "collect_cells".into(),
                title_key: "q.power.cells".into(),
                objectives: vec![
                    QuestObjectiveDef {
                        objective_id: "battery".into(),
                        description_key: "q.power.obj.battery".into(),
                        target_count: 3,
                        progress_key: None,
                        args: vec![],
                        plural_count: None,
                    },
                    QuestObjectiveDef {
                        objective_id: "fuse".into(),
                        description_key: "q.power.obj.fuse".into(),
                        target_count: 2,
                        progress_key: None,
                        args: vec![],
                        plural_count: None,
                    },
                ],
                completion_condition: None,
                failure_condition: None,
                on_enter: vec![],
                on_complete: vec![],
            }],
            completion_condition: None,
            failure_condition: None,
            on_complete: vec![NarrativeMutation::Set {
                key: "power_on".into(),
                value: NarrativeValue::Bool(true),
            }],
            on_fail: vec![],
            reward_commands: vec![],
        }],
    )
    .unwrap()
}

fn quests_v2_updated_stage() -> QuestCatalogAsset {
    QuestCatalogAsset::new(
        "campaign.main",
        vec![QuestDef {
            quest_id: "restore_power".into(),
            title_key: "q.power.title".into(),
            description_key: "q.power.desc".into(),
            prerequisites: vec![],
            auto_start: true,
            start_condition: None,
            stages: vec![
                // Inserted earlier stage shifts stage indices!
                QuestStageDef {
                    stage_id: "briefing".into(),
                    title_key: "q.power.briefing".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "read_log".into(),
                        description_key: "q.power.obj.log".into(),
                        target_count: 1,
                        progress_key: None,
                        args: vec![],
                        plural_count: None,
                    }],
                    completion_condition: None,
                    failure_condition: None,
                    on_enter: vec![],
                    on_complete: vec![],
                },
                QuestStageDef {
                    stage_id: "collect_cells".into(),
                    title_key: "q.power.cells".into(),
                    objectives: vec![
                        QuestObjectiveDef {
                            objective_id: "battery".into(),
                            description_key: "q.power.obj.battery".into(),
                            target_count: 2, // lowered from 3 -> saved progress 2 stays 2
                            progress_key: None,
                            args: vec![],
                            plural_count: None,
                        },
                        // "fuse" removed; "coolant" newly added (should initialize to 0)
                        QuestObjectiveDef {
                            objective_id: "coolant".into(),
                            description_key: "q.power.obj.coolant".into(),
                            target_count: 1,
                            progress_key: None,
                            args: vec![],
                            plural_count: None,
                        },
                    ],
                    completion_condition: None,
                    failure_condition: None,
                    on_enter: vec![],
                    on_complete: vec![],
                },
            ],
            completion_condition: None,
            failure_condition: None,
            on_complete: vec![],
            on_fail: vec![],
            reward_commands: vec![],
        }],
    )
    .unwrap()
}

#[test]
fn nsav_v1_round_trip_and_content_version_migration() {
    let graph_ref = product_ref(10);
    let quest_ref = product_ref(20);
    let graph_v1 = dialogue_v1();
    let catalog_v1 = quests_v1();

    let mut bb = NarrativeBlackboard::new();
    bb.set("hero", "Lin").unwrap();
    bb.set("cells_owned", 2_i64).unwrap();
    bb.set("alarm_armed", false).unwrap();

    let mut session = DialogueSession::start(graph_ref, &graph_v1);
    assert!(matches!(
        session.step(&graph_v1, &mut bb).unwrap(),
        DialogueStepOutcome::Line { .. }
    ));
    assert!(matches!(
        session.step(&graph_v1, &mut bb).unwrap(),
        DialogueStepOutcome::Choices { .. }
    ));
    assert_eq!(session.current_node_id(), "reactor_choice");

    let mut tracker = QuestTracker::new();
    tracker.evaluate(&catalog_v1, &mut bb).unwrap();
    tracker
        .record_progress(&catalog_v1, "restore_power", "battery", 2)
        .unwrap();
    tracker
        .record_progress(&catalog_v1, "restore_power", "fuse", 1)
        .unwrap();

    let snapshot = NarrativeSnapshot::capture(
        &bb,
        Some(&session),
        &tracker,
        vec![QuestCatalogRecord {
            catalog_id: catalog_v1.catalog_id().to_owned(),
            catalog: quest_ref,
            content_digest: catalog_v1.content_digest(),
        }],
    )
    .unwrap();

    let save = CampaignSave {
        chapter: 4,
        play_ticks: 12_345,
        narrative: snapshot,
    };

    // Real NSAV v1 save/load through SaveStore<MemorySaveBackend> AND typed snapshot helper.
    let store = SaveStore::with_backend(MemorySaveBackend::default());
    let encoded_nsav = SaveStore::<MemorySaveBackend>::encode_snapshot(&save).unwrap();
    assert_eq!(&encoded_nsav[..4], b"NSAV");
    store.save("slot_01", &save).unwrap();
    let loaded_from_store: CampaignSave = store.load("slot_01").unwrap();
    let loaded_typed: CampaignSave = decode_typed_snapshot(&encoded_nsav).unwrap();
    let round_tripped = round_trip_typed_snapshot(&save).unwrap();
    assert_eq!(loaded_from_store, save);
    assert_eq!(loaded_typed, save);
    assert_eq!(round_tripped, save);

    // Exact-match restore succeeds against v1 assets.
    let (restored_session, outcome) = loaded_from_store
        .narrative
        .restore_dialogue(&graph_v1, ContentMismatchPolicy::Error)
        .unwrap()
        .unwrap();
    assert_eq!(outcome, ReconcileOutcome::ExactMatch);
    assert_eq!(restored_session, session);

    let (restored_tracker, cat_outcomes) = loaded_from_store
        .narrative
        .restore_quest_tracker(&[&catalog_v1], ContentMismatchPolicy::Error)
        .unwrap();
    assert_eq!(
        cat_outcomes,
        vec![CatalogReconcileOutcome::ExactMatch {
            catalog_id: "campaign.main".into()
        }]
    );
    assert_eq!(restored_tracker, tracker);

    // Content-version migration: v2 inserts 3 nodes alphabetically BEFORE "reactor_choice"!
    let graph_v2 = dialogue_v2_shifted_indices();
    assert_ne!(graph_v1.content_digest(), graph_v2.content_digest());

    // Policy::Error detects content_digest change.
    assert!(matches!(
        loaded_from_store
            .narrative
            .restore_dialogue(&graph_v2, ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::ContentDigestMismatch { .. })
    ));

    // Policy::ResetToEntry resets cursor cleanly to entry_node.
    let (reset_session, reset_outcome) = loaded_from_store
        .narrative
        .restore_dialogue(&graph_v2, ContentMismatchPolicy::ResetToEntry)
        .unwrap()
        .unwrap();
    assert_eq!(reset_outcome, ReconcileOutcome::ResetToEntry);
    assert_eq!(reset_session.current_node_id(), "intro");
    assert_eq!(reset_session.wait_state(), &DialogueWaitState::Ready);
    assert_eq!(reset_session.content_digest(), graph_v2.content_digest());

    // Policy::ResumeIfNodeExists resolves exact stable "reactor_choice" despite shifted Vec index!
    let (mut resumed, resume_outcome) = loaded_from_store
        .narrative
        .restore_dialogue(&graph_v2, ContentMismatchPolicy::ResumeIfNodeExists)
        .unwrap()
        .unwrap();
    assert_eq!(
        resume_outcome,
        ReconcileOutcome::ResumedAtStableNode {
            node_id: "reactor_choice".into()
        }
    );
    assert_eq!(resumed.current_node_id(), "reactor_choice");
    assert_eq!(resumed.content_digest(), graph_v2.content_digest());
    // Can immediately select "bypass" and receive the unlock_airlock command on v2!
    resumed.select_choice(&graph_v2, "bypass").unwrap();
    let mut restored_bb = loaded_from_store.narrative.blackboard.clone();
    assert!(matches!(
        resumed.step(&graph_v2, &mut restored_bb).unwrap(),
        DialogueStepOutcome::Command { command, .. } if command.id == "unlock_airlock"
    ));

    // Policy::ResumeIfNodeExists reports MissingResumeNode when node was deleted in v3.
    let graph_v3 = dialogue_v3_deleted_node();
    assert_eq!(
        loaded_from_store
            .narrative
            .restore_dialogue(&graph_v3, ContentMismatchPolicy::ResumeIfNodeExists),
        Err(NarrativeRestoreError::MissingResumeNode {
            node_id: "reactor_choice".into()
        })
    );

    // Quest catalog v2 migration preserves surviving objective progress by stable objective_id.
    let catalog_v2 = quests_v2_updated_stage();
    assert!(matches!(
        loaded_from_store
            .narrative
            .restore_quest_tracker(&[&catalog_v2], ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::ContentDigestMismatch { .. })
    ));
    let (migrated_tracker, outcomes) = loaded_from_store
        .narrative
        .restore_quest_tracker(&[&catalog_v2], ContentMismatchPolicy::ResumeIfNodeExists)
        .unwrap();
    assert_eq!(
        outcomes,
        vec![CatalogReconcileOutcome::ResumedStableStages {
            catalog_id: "campaign.main".into()
        }]
    );
    assert_eq!(
        migrated_tracker.state("restore_power"),
        &QuestState::Active {
            stage_id: "collect_cells".into(),
            progress: BTreeMap::from([("battery".into(), 2), ("coolant".into(), 0)]),
        }
    );
}

#[test]
fn snapshot_enforces_unified_collection_budget_cap() {
    // Construct a snapshot whose nested quest objective entries push total elements > 65_536.
    // 2_048 quests * 32 objectives + 2_048 quest map entries = 67_584 > 65_536!
    let mut quests = BTreeMap::new();
    for q in 0..2_048_usize {
        let mut progress = BTreeMap::new();
        for o in 0..32_usize {
            progress.insert(format!("obj_{o}"), 0);
        }
        quests.insert(
            format!("quest_{q:04}"),
            QuestState::Active {
                stage_id: "s0".into(),
                progress,
            },
        );
    }
    let huge = NarrativeSnapshot {
        blackboard: NarrativeBlackboard::new(),
        active_dialogue: None,
        quests,
        quest_catalogs: vec![QuestCatalogRecord {
            catalog_id: "big".into(),
            catalog: product_ref(99),
            content_digest: ContentDigest::ZERO,
        }],
    };
    assert!(huge.total_collection_elements() > MAX_SNAPSHOT_COLLECTION_ELEMENTS);
    assert!(matches!(
        huge.validate(),
        Err(NarrativeSnapshotError::CollectionBudgetExceeded { .. })
    ));
}
