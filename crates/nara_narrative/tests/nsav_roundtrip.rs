#![cfg(feature = "cooked")]

use std::collections::BTreeMap;

use nara_core::{AssetId, source::AssetProductRef};
use nara_narrative::{
    CatalogReconcileOutcome, ContentDigest, ContentMismatchPolicy, DialogueChoiceOption,
    DialogueGraphAsset, DialogueNode, DialogueNodeKind, DialogueSession, DialogueSessionSnapshot,
    DialogueStepOutcome, DialogueWaitState, MAX_NODE_CHOICES, MAX_OBJECTIVE_TARGET,
    MAX_SNAPSHOT_COLLECTION_ELEMENTS, NarrativeBlackboard, NarrativeCommand, NarrativeCondition,
    NarrativeMutation, NarrativeRestoreError, NarrativeSnapshot, NarrativeSnapshotError,
    NarrativeValue, PendingNarrativeCommand, QuestCatalogAsset, QuestCatalogRecord, QuestDef,
    QuestObjectiveDef, QuestStageDef, QuestState, QuestTracker, ReconcileOutcome,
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
        committed_effect_sequence: 0,
    };
    assert!(huge.total_collection_elements() > MAX_SNAPSHOT_COLLECTION_ELEMENTS);
    assert!(matches!(
        huge.validate(),
        Err(NarrativeSnapshotError::CollectionBudgetExceeded { .. })
    ));
}

#[test]
fn corrupt_snapshots_rejected_by_validate_reconcile_and_quest_restore() {
    let graph = dialogue_v1();
    let catalog = quests_v1();
    let graph_ref = product_ref(30);
    let catalog_ref = product_ref(31);

    let make_dialogue_snap =
        |node_id: &str,
         wait_state: DialogueWaitState,
         committed_sequence: u64,
         pending_commands: Vec<PendingNarrativeCommand>| NarrativeSnapshot {
            blackboard: NarrativeBlackboard::new(),
            active_dialogue: Some(DialogueSessionSnapshot {
                graph: graph_ref,
                content_digest: graph.content_digest(),
                current_node_id: node_id.to_owned(),
                wait_state,
                committed_sequence,
                pending_commands,
            }),
            quests: BTreeMap::new(),
            quest_catalogs: vec![],
            committed_effect_sequence: committed_sequence,
        };

    let sample_cmd = PendingNarrativeCommand {
        sequence: 1,
        command: NarrativeCommand::new("unlock_airlock").with_arg("bay", 3_i64),
    };

    // 6a. NarrativeSnapshot::validate() rejects inconsistent wait states, bad choices, bad progress.
    assert!(matches!(
        make_dialogue_snap(
            "done",
            DialogueWaitState::WaitingCommandAck { sequence: 0 },
            1,
            vec![sample_cmd.clone()],
        )
        .validate(),
        Err(NarrativeSnapshotError::InvalidPendingCommandSequence)
    ));
    assert!(matches!(
        make_dialogue_snap(
            "done",
            DialogueWaitState::WaitingCommandAck { sequence: 2 },
            1,
            vec![sample_cmd.clone()],
        )
        .validate(),
        Err(NarrativeSnapshotError::InvalidPendingCommandSequence)
    ));
    assert!(matches!(
        make_dialogue_snap(
            "done",
            DialogueWaitState::WaitingCommandAck { sequence: 1 },
            1,
            vec![],
        )
        .validate(),
        Err(NarrativeSnapshotError::InvalidWaitState { .. })
    ));
    assert!(matches!(
        make_dialogue_snap(
            "intro",
            DialogueWaitState::Ready,
            1,
            vec![sample_cmd.clone()],
        )
        .validate(),
        Err(NarrativeSnapshotError::InvalidWaitState { .. })
    ));
    assert!(matches!(
        make_dialogue_snap(
            "done",
            DialogueWaitState::Finished,
            1,
            vec![sample_cmd.clone()],
        )
        .validate(),
        Err(NarrativeSnapshotError::InvalidWaitState { .. })
    ));
    assert!(matches!(
        make_dialogue_snap(
            "reactor_choice",
            DialogueWaitState::WaitingChoice {
                available_choice_ids: vec![],
            },
            0,
            vec![],
        )
        .validate(),
        Err(NarrativeSnapshotError::InvalidAvailableChoices { .. })
    ));
    assert!(matches!(
        make_dialogue_snap(
            "reactor_choice",
            DialogueWaitState::WaitingChoice {
                available_choice_ids: vec!["bypass".into(), "bypass".into()],
            },
            0,
            vec![],
        )
        .validate(),
        Err(NarrativeSnapshotError::InvalidAvailableChoices { .. })
    ));
    assert!(matches!(
        make_dialogue_snap(
            "reactor_choice",
            DialogueWaitState::WaitingChoice {
                available_choice_ids: (0..=MAX_NODE_CHOICES).map(|i| format!("c_{i}")).collect(),
            },
            0,
            vec![],
        )
        .validate(),
        Err(NarrativeSnapshotError::InvalidAvailableChoices { .. })
    ));

    // Negative and out-of-range objective progress rejected by validate().
    for bad_progress in [-1_i64, MAX_OBJECTIVE_TARGET + 1] {
        let bad_quest_snap = NarrativeSnapshot {
            blackboard: NarrativeBlackboard::new(),
            active_dialogue: None,
            quests: BTreeMap::from([(
                "restore_power".into(),
                QuestState::Active {
                    stage_id: "collect_cells".into(),
                    progress: BTreeMap::from([("battery".into(), bad_progress)]),
                },
            )]),
            quest_catalogs: vec![],
            committed_effect_sequence: 0,
        };
        assert!(matches!(
            bad_quest_snap.validate(),
            Err(NarrativeSnapshotError::InvalidObjectiveProgress { .. })
        ));
    }

    // 6b. DialogueSession::reconcile_graph() validates wait_state vs node.kind under ExactMatch.
    // WaitingChoice on a Line node -> rejected.
    assert!(matches!(
        make_dialogue_snap(
            "intro",
            DialogueWaitState::WaitingChoice {
                available_choice_ids: vec!["bypass".into()],
            },
            0,
            vec![],
        )
        .restore_dialogue(&graph, ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::IncompatibleWaitState { .. })
    ));
    // WaitingChoice referencing an unknown choice_id on a Choice node -> rejected.
    assert!(matches!(
        make_dialogue_snap(
            "reactor_choice",
            DialogueWaitState::WaitingChoice {
                available_choice_ids: vec!["ghost_choice".into()],
            },
            0,
            vec![],
        )
        .restore_dialogue(&graph, ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::IncompatibleWaitState { .. })
    ));
    // WaitingCommandAck at a node not targeted by any matching Command node -> rejected.
    assert!(matches!(
        make_dialogue_snap(
            "intro",
            DialogueWaitState::WaitingCommandAck { sequence: 1 },
            1,
            vec![sample_cmd.clone()],
        )
        .restore_dialogue(&graph, ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::IncompatibleWaitState { .. })
    ));
    // WaitingCommandAck with forged command payload -> rejected.
    assert!(matches!(
        make_dialogue_snap(
            "done",
            DialogueWaitState::WaitingCommandAck { sequence: 1 },
            1,
            vec![PendingNarrativeCommand {
                sequence: 1,
                command: NarrativeCommand::new("forged_cheat_cmd"),
            }],
        )
        .restore_dialogue(&graph, ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::IncompatibleWaitState { .. })
    ));
    // Finished on a non-End node -> rejected.
    assert!(matches!(
        make_dialogue_snap("intro", DialogueWaitState::Finished, 0, vec![])
            .restore_dialogue(&graph, ContentMismatchPolicy::Error),
        Err(NarrativeRestoreError::IncompatibleWaitState { .. })
    ));

    // Legitimate WaitingCommandAck session round-trips through NSAV v1 and restores under ExactMatch.
    let mut live_bb = NarrativeBlackboard::new();
    let mut live_session = DialogueSession::start(graph_ref, &graph);
    live_session.step(&graph, &mut live_bb).unwrap();
    live_session.step(&graph, &mut live_bb).unwrap();
    live_session.select_choice(&graph, "bypass").unwrap();
    let cmd_out = live_session.step(&graph, &mut live_bb).unwrap();
    let seq = match cmd_out {
        DialogueStepOutcome::Command { sequence, .. } => sequence,
        other => panic!("expected command, got {other:?}"),
    };
    let pending_snap =
        NarrativeSnapshot::capture(&live_bb, Some(&live_session), &QuestTracker::new(), vec![])
            .unwrap();
    let save_root = CampaignSave {
        chapter: 1,
        play_ticks: 42,
        narrative: pending_snap,
    };
    let roundtripped = round_trip_typed_snapshot(&save_root).unwrap();
    let (mut restored_cmd_session, outcome) = roundtripped
        .narrative
        .restore_dialogue(&graph, ContentMismatchPolicy::Error)
        .unwrap()
        .unwrap();
    assert_eq!(outcome, ReconcileOutcome::ExactMatch);
    assert_eq!(
        restored_cmd_session.ack_command(seq).unwrap().id,
        "unlock_airlock"
    );
    assert!(matches!(
        restored_cmd_session.step(&graph, &mut live_bb).unwrap(),
        DialogueStepOutcome::Finished { .. }
    ));

    // 6c. restore_quest_tracker() validates active quests under BOTH ExactMatch and NewCatalog.
    let exact_record = vec![QuestCatalogRecord {
        catalog_id: catalog.catalog_id().to_owned(),
        catalog: catalog_ref,
        content_digest: catalog.content_digest(),
    }];
    for records in [exact_record, vec![]] {
        // Invalid stage_id -> MissingResumeStage
        let bad_stage = NarrativeSnapshot {
            blackboard: NarrativeBlackboard::new(),
            active_dialogue: None,
            quests: BTreeMap::from([(
                "restore_power".into(),
                QuestState::Active {
                    stage_id: "nonexistent_stage".into(),
                    progress: BTreeMap::new(),
                },
            )]),
            quest_catalogs: records.clone(),
            committed_effect_sequence: 0,
        };
        assert!(matches!(
            bad_stage.restore_quest_tracker(&[&catalog], ContentMismatchPolicy::Error),
            Err(NarrativeRestoreError::MissingResumeStage { .. })
        ));

        // Unknown objective_id -> InvalidQuestProgress
        let bad_obj = NarrativeSnapshot {
            blackboard: NarrativeBlackboard::new(),
            active_dialogue: None,
            quests: BTreeMap::from([(
                "restore_power".into(),
                QuestState::Active {
                    stage_id: "collect_cells".into(),
                    progress: BTreeMap::from([("ghost_objective".into(), 1)]),
                },
            )]),
            quest_catalogs: records.clone(),
            committed_effect_sequence: 0,
        };
        assert!(matches!(
            bad_obj.restore_quest_tracker(&[&catalog], ContentMismatchPolicy::Error),
            Err(NarrativeRestoreError::InvalidQuestProgress { .. })
        ));

        // Progress exceeding stage objective target_count (3) -> InvalidQuestProgress
        let over_target = NarrativeSnapshot {
            blackboard: NarrativeBlackboard::new(),
            active_dialogue: None,
            quests: BTreeMap::from([(
                "restore_power".into(),
                QuestState::Active {
                    stage_id: "collect_cells".into(),
                    progress: BTreeMap::from([("battery".into(), 99)]),
                },
            )]),
            quest_catalogs: records,
            committed_effect_sequence: 0,
        };
        assert!(matches!(
            over_target.restore_quest_tracker(&[&catalog], ContentMismatchPolicy::Error),
            Err(NarrativeRestoreError::InvalidQuestProgress { .. })
        ));
    }
}

#[test]
fn pending_command_migration_requires_the_same_payload_and_destination() {
    let graph = dialogue_v1();
    let mut bb = NarrativeBlackboard::new();
    let mut session = DialogueSession::start(product_ref(91), &graph);
    session.step(&graph, &mut bb).unwrap();
    session.step(&graph, &mut bb).unwrap();
    session.select_choice(&graph, "bypass").unwrap();
    session.step(&graph, &mut bb).unwrap();
    let original = session.to_snapshot();
    let mut nodes = graph.nodes().to_vec();
    for node in &mut nodes {
        if let DialogueNodeKind::Command { command, .. } = &mut node.kind {
            *command = NarrativeCommand::new("unlock_airlock").with_arg("bay", 4_i64);
        }
    }
    let changed = DialogueGraphAsset::new("airlock.talk", "intro", nodes).unwrap();
    for incompatible in [changed, dialogue_v3_deleted_node()] {
        assert!(matches!(
            session.reconcile_graph(
                &incompatible,
                &bb,
                ContentMismatchPolicy::ResumeIfNodeExists
            ),
            Err(NarrativeRestoreError::IncompatibleWaitState { .. })
        ));
        assert_eq!(session.to_snapshot(), original);
    }

    let compatible = dialogue_v2_shifted_indices();
    let (migrated, _) = DialogueSession::from_snapshot(
        &original,
        &compatible,
        &bb,
        ContentMismatchPolicy::ResumeIfNodeExists,
    )
    .unwrap();
    let saved =
        NarrativeSnapshot::capture(&bb, Some(&migrated), &QuestTracker::new(), vec![]).unwrap();
    let (restored, outcome) = saved
        .restore_dialogue(&compatible, ContentMismatchPolicy::Error)
        .unwrap()
        .unwrap();
    assert_eq!(outcome, ReconcileOutcome::ExactMatch);
    assert_eq!(restored, migrated);
    assert_eq!(restored.pending_commands(), session.pending_commands());
}

#[test]
fn resume_if_node_exists_reevaluates_choice_conditions_against_blackboard() {
    let graph_ref = product_ref(40);
    let graph_v1 = dialogue_v1();

    let mut bb = NarrativeBlackboard::new();
    bb.set("has_master_key", false).unwrap();
    bb.set("has_vent_code", true).unwrap();

    let mut session = DialogueSession::start(graph_ref, &graph_v1);
    session.step(&graph_v1, &mut bb).unwrap();
    session.step(&graph_v1, &mut bb).unwrap();
    assert_eq!(
        session.wait_state(),
        &DialogueWaitState::WaitingChoice {
            available_choice_ids: vec!["bypass".into(), "abort".into()],
        }
    );

    let snapshot =
        NarrativeSnapshot::capture(&bb, Some(&session), &QuestTracker::new(), vec![]).unwrap();

    // v2 updates `reactor_choice`:
    // - adds a FALSE condition to old option "bypass" (must now be blocked!)
    // - keeps "abort" unconditional
    // - adds new eligible option "vent" (condition true -> must appear!)
    // - adds new locked option "secret" (condition false -> must stay hidden!)
    let graph_v2 = DialogueGraphAsset::new(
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
                            condition: Some(NarrativeCondition::FlagSet("has_master_key".into())),
                            next: "done".into(),
                        },
                        DialogueChoiceOption {
                            choice_id: "abort".into(),
                            text_key: "dlg.airlock.abort".into(),
                            args: vec![],
                            plural_count: None,
                            condition: None,
                            next: "done".into(),
                        },
                        DialogueChoiceOption {
                            choice_id: "vent".into(),
                            text_key: "dlg.airlock.vent".into(),
                            args: vec![],
                            plural_count: None,
                            condition: Some(NarrativeCondition::FlagSet("has_vent_code".into())),
                            next: "done".into(),
                        },
                        DialogueChoiceOption {
                            choice_id: "secret".into(),
                            text_key: "dlg.airlock.secret".into(),
                            args: vec![],
                            plural_count: None,
                            condition: Some(NarrativeCondition::FlagSet("has_secret".into())),
                            next: "done".into(),
                        },
                    ],
                },
            },
            DialogueNode {
                id: "done".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap();

    let (mut resumed, outcome) = snapshot
        .restore_dialogue(&graph_v2, ContentMismatchPolicy::ResumeIfNodeExists)
        .unwrap()
        .unwrap();
    assert_eq!(
        outcome,
        ReconcileOutcome::ResumedAtStableNode {
            node_id: "reactor_choice".into()
        }
    );
    assert_eq!(
        resumed.wait_state(),
        &DialogueWaitState::WaitingChoice {
            available_choice_ids: vec!["abort".into(), "vent".into()],
        }
    );
    // Newly false condition blocks old "bypass" choice!
    assert!(resumed.select_choice(&graph_v2, "bypass").is_err());
    assert!(resumed.select_choice(&graph_v2, "secret").is_err());
    // Newly added eligible "vent" option is selectable!
    resumed.select_choice(&graph_v2, "vent").unwrap();

    // v3 gates ALL choices behind false conditions -> falls back to Ready.
    let graph_v3_all_false = DialogueGraphAsset::new(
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
                    next: "reactor_choice".into(),
                },
            },
            DialogueNode {
                id: "reactor_choice".into(),
                kind: DialogueNodeKind::Choice {
                    prompt_key: None,
                    prompt_args: vec![],
                    prompt_plural_count: None,
                    options: vec![DialogueChoiceOption {
                        choice_id: "bypass".into(),
                        text_key: "dlg.airlock.bypass".into(),
                        args: vec![],
                        plural_count: None,
                        condition: Some(NarrativeCondition::FlagSet("has_master_key".into())),
                        next: "done".into(),
                    }],
                },
            },
            DialogueNode {
                id: "done".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap();
    let (resumed_empty, _) = snapshot
        .restore_dialogue(
            &graph_v3_all_false,
            ContentMismatchPolicy::ResumeIfNodeExists,
        )
        .unwrap()
        .unwrap();
    assert_eq!(resumed_empty.wait_state(), &DialogueWaitState::Ready);
}

#[test]
fn standalone_tracker_restores_active_and_terminal_states_without_product_records() {
    let catalog = quests_v1();
    let mut tracker = QuestTracker::new();
    let mut board = NarrativeBlackboard::new();
    tracker
        .start_quest(&catalog, "restore_power", &mut board)
        .unwrap();
    tracker
        .record_progress(&catalog, "restore_power", "battery", 2)
        .unwrap();
    let mut saved = NarrativeSnapshot::capture(&board, None, &tracker, vec![]).unwrap();
    for state in [
        tracker.state("restore_power").clone(),
        QuestState::Completed,
        QuestState::Failed,
    ] {
        saved.quests.insert("restore_power".into(), state);
        for policy in [
            ContentMismatchPolicy::Error,
            ContentMismatchPolicy::ResumeIfNodeExists,
            ContentMismatchPolicy::ResetToEntry,
        ] {
            let (tracker, _) = saved.restore_quest_tracker(&[&catalog], policy).unwrap();
            assert_eq!(tracker.states(), &saved.quests);
        }
    }
}

#[test]
fn standalone_objectives_cannot_mix_stage_definitions() {
    for count in [2, 32] {
        let mut quest = quests_v1().quests()[0].clone();
        let template = quest.stages[0].objectives[0].clone();
        quest.stages[0].objectives = (0..count)
            .map(|i| QuestObjectiveDef {
                objective_id: format!("o{i}"),
                ..template.clone()
            })
            .collect();
        let original = QuestCatalogAsset::new("catalog", vec![quest.clone()]).unwrap();
        quest.stages[0].objectives[0].objective_id = "new".into();
        quest.stages[0].objectives[0].progress_key = Some("counter".into());
        let changed = QuestCatalogAsset::new("catalog", vec![quest]).unwrap();
        let mut board = NarrativeBlackboard::new();
        board.set("counter", 1_i64).unwrap();
        let mut tracker = QuestTracker::new();
        tracker
            .start_quest(&original, "restore_power", &mut board)
            .unwrap();
        let before = tracker.clone();
        assert!(matches!(
            tracker.record_progress(&changed, "restore_power", "new", 1),
            Err(nara_narrative::QuestError::CatalogMismatch { .. })
        ));
        assert_eq!(tracker, before);
        assert!(matches!(
            tracker.evaluate(&changed, &mut board),
            Err(nara_narrative::QuestError::CatalogMismatch { .. })
        ));
        assert_eq!(tracker, before);
        NarrativeSnapshot::capture(&board, None, &tracker, vec![]).unwrap();
    }
}
