use std::collections::BTreeMap;

use nara_core::{AssetId, source::AssetProductRef};
use nara_narrative::{
    BlackboardError, CompareOp, DialogueChoiceOption, DialogueGraphAsset, DialogueNode,
    DialogueNodeKind, DialogueSession, DialogueStepOutcome, DialogueValidationError,
    DialogueWaitState, MAX_CONDITION_DEPTH, MAX_MUTATIONS_PER_NODE, MAX_NDLG_BYTES, MAX_NQST_BYTES,
    MAX_STRING_BYTES, NDLG_MAGIC, NQST_MAGIC, NarrativeArgSource, NarrativeBlackboard,
    NarrativeCodecError, NarrativeCommand, NarrativeCondition, NarrativeMutation,
    NarrativeStepError, NarrativeValidationError, NarrativeValue, QuestCatalogAsset, QuestDef,
    QuestError, QuestEvent, QuestObjectiveDef, QuestStageDef, QuestState, QuestTracker,
    QuestValidationError,
};

fn sample_asset_ref(suffix: u16) -> AssetProductRef {
    let text = format!("01950000-0000-7000-8000-00000000{suffix:04x}");
    let id: AssetId = text.parse().unwrap();
    AssetProductRef::primary(id)
}

fn sample_dialogue() -> DialogueGraphAsset {
    DialogueGraphAsset::new(
        "reactor.intro",
        "start",
        vec![
            DialogueNode {
                id: "end_node".into(),
                kind: DialogueNodeKind::End,
            },
            DialogueNode {
                id: "grant_item".into(),
                kind: DialogueNodeKind::Command {
                    command: NarrativeCommand::new("grant_item")
                        .with_arg("item", "cell_mk2")
                        .with_arg("qty", 2_i64),
                    next: "end_node".into(),
                },
            },
            DialogueNode {
                id: "mutate_trust".into(),
                kind: DialogueNodeKind::Mutate {
                    mutations: vec![
                        NarrativeMutation::Increment {
                            key: "trust".into(),
                            delta: 1,
                        },
                        NarrativeMutation::Set {
                            key: "spoke_to_chief".into(),
                            value: NarrativeValue::Bool(true),
                        },
                    ],
                    next: "grant_item".into(),
                },
            },
            DialogueNode {
                id: "choice_gate".into(),
                kind: DialogueNodeKind::Choice {
                    prompt_key: Some("dlg.reactor.prompt".into()),
                    prompt_args: vec![],
                    prompt_plural_count: None,
                    options: vec![
                        DialogueChoiceOption {
                            choice_id: "help".into(),
                            text_key: "dlg.reactor.help".into(),
                            args: vec![],
                            plural_count: None,
                            condition: None,
                            next: "mutate_trust".into(),
                        },
                        DialogueChoiceOption {
                            choice_id: "vip".into(),
                            text_key: "dlg.reactor.vip".into(),
                            args: vec![],
                            plural_count: None,
                            condition: Some(NarrativeCondition::FlagSet("has_vip".into())),
                            next: "end_node".into(),
                        },
                    ],
                },
            },
            DialogueNode {
                id: "start".into(),
                kind: DialogueNodeKind::Line {
                    speaker_key: Some("speaker.chief".into()),
                    text_key: "dlg.reactor.hello".into(),
                    args: vec![
                        (
                            "player".into(),
                            NarrativeArgSource::BlackboardKey("player_name".into()),
                        ),
                        (
                            "armed".into(),
                            NarrativeArgSource::Literal(NarrativeValue::Bool(true)),
                        ),
                    ],
                    plural_count: Some(NarrativeArgSource::Literal(NarrativeValue::Int(3))),
                    next: "choice_gate".into(),
                },
            },
        ],
    )
    .unwrap()
}

fn sample_quest_catalog() -> QuestCatalogAsset {
    QuestCatalogAsset::new(
        "campaign.reactor",
        vec![
            QuestDef {
                quest_id: "escape_facility".into(),
                title_key: "quest.escape.title".into(),
                description_key: "quest.escape.desc".into(),
                prerequisites: vec!["power_door".into()],
                auto_start: true,
                start_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "reach_airlock".into(),
                    title_key: "quest.escape.airlock".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "enter_airlock".into(),
                        description_key: "quest.escape.obj.airlock".into(),
                        target_count: 1,
                        progress_key: Some("airlock_reached".into()),
                        args: vec![],
                        plural_count: None,
                    }],
                    completion_condition: None,
                    failure_condition: None,
                    on_enter: vec![],
                    on_complete: vec![],
                }],
                completion_condition: None,
                failure_condition: Some(NarrativeCondition::FlagSet("reactor_melted".into())),
                on_complete: vec![NarrativeMutation::Set {
                    key: "escaped".into(),
                    value: NarrativeValue::Bool(true),
                }],
                on_fail: vec![NarrativeMutation::Set {
                    key: "escape_failed".into(),
                    value: NarrativeValue::Bool(true),
                }],
                reward_commands: vec![
                    NarrativeCommand::new("unlock_campaign").with_arg("chapter", 2_i64),
                ],
            },
            QuestDef {
                quest_id: "power_door".into(),
                title_key: "quest.power.title".into(),
                description_key: "quest.power.desc".into(),
                prerequisites: vec![],
                auto_start: true,
                start_condition: Some(NarrativeCondition::FlagSet("power_quest_ready".into())),
                stages: vec![
                    QuestStageDef {
                        stage_id: "collect_cells".into(),
                        title_key: "quest.power.stage.cells".into(),
                        objectives: vec![QuestObjectiveDef {
                            objective_id: "batteries".into(),
                            description_key: "quest.power.obj.batteries".into(),
                            target_count: 3,
                            progress_key: Some("batteries_collected".into()),
                            args: vec![],
                            plural_count: Some(NarrativeArgSource::Literal(NarrativeValue::Int(3))),
                        }],
                        completion_condition: None,
                        failure_condition: None,
                        on_enter: vec![NarrativeMutation::Set {
                            key: "cells_stage_entered".into(),
                            value: NarrativeValue::Bool(true),
                        }],
                        on_complete: vec![],
                    },
                    QuestStageDef {
                        stage_id: "open_blast_door".into(),
                        title_key: "quest.power.stage.door".into(),
                        objectives: vec![QuestObjectiveDef {
                            objective_id: "pull_lever".into(),
                            description_key: "quest.power.obj.lever".into(),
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
                ],
                completion_condition: None,
                failure_condition: None,
                on_complete: vec![NarrativeMutation::Set {
                    key: "door_open".into(),
                    value: NarrativeValue::Bool(true),
                }],
                on_fail: vec![],
                reward_commands: vec![NarrativeCommand::new("open_door_fx").with_arg("door", "B2")],
            },
        ],
    )
    .unwrap()
}

#[test]
fn blackboard_strict_typing_checked_arithmetic_depth_and_atomic_batch() {
    let mut bb = NarrativeBlackboard::new();
    bb.set("flag", true).unwrap();
    bb.set("count", 10_i64).unwrap();
    bb.set("label", "10").unwrap();

    // Strict typing: no silent coercion between Bool, Int, Text.
    assert!(NarrativeCondition::FlagSet("flag".into()).evaluate(&bb));
    assert!(!NarrativeCondition::FlagSet("count".into()).evaluate(&bb));
    assert!(
        NarrativeCondition::IntCompare {
            key: "count".into(),
            op: CompareOp::Ge,
            rhs: 10
        }
        .evaluate(&bb)
    );
    assert!(
        !NarrativeCondition::IntCompare {
            key: "label".into(),
            op: CompareOp::Eq,
            rhs: 10
        }
        .evaluate(&bb)
    );
    assert!(
        !NarrativeCondition::IntCompare {
            key: "flag".into(),
            op: CompareOp::Eq,
            rhs: 1
        }
        .evaluate(&bb)
    );

    // Increment on non-int fails with TypeMismatch.
    assert!(matches!(
        bb.increment("label", 1),
        Err(BlackboardError::TypeMismatch { .. })
    ));

    // Checked arithmetic overflow.
    bb.set("maxed", i64::MAX).unwrap();
    assert!(matches!(
        bb.increment("maxed", 1),
        Err(BlackboardError::IntegerOverflow { .. })
    ));

    // Atomic batch rolls back earlier mutations on failure.
    let before = bb.clone();
    let err = bb
        .apply_batch(&[
            NarrativeMutation::Set {
                key: "partial_write".into(),
                value: NarrativeValue::Bool(true),
            },
            NarrativeMutation::Increment {
                key: "maxed".into(),
                delta: 1,
            },
        ])
        .unwrap_err();
    assert!(matches!(err, BlackboardError::IntegerOverflow { .. }));
    assert_eq!(bb, before);

    // Condition depth limit = 16.
    let mut deep = NarrativeCondition::FlagSet("flag".into());
    for _ in 0..MAX_CONDITION_DEPTH {
        deep = NarrativeCondition::Not(Box::new(deep));
    }
    assert_eq!(
        deep.validate(),
        Err(NarrativeValidationError::ConditionTooDeep)
    );
}

#[test]
fn dialogue_stepping_choices_commands_and_dual_termination_guarantees() {
    let graph = sample_dialogue();
    let mut bb = NarrativeBlackboard::new();
    bb.set("player_name", "Ada").unwrap();

    let mut session = DialogueSession::start(sample_asset_ref(1), &graph);
    let line = session.step(&graph, &mut bb).unwrap();
    assert!(matches!(
        line,
        DialogueStepOutcome::Line {
            ref node_id,
            plural_count: Some(3),
            ..
        } if node_id == "start"
    ));

    let choices = session.step(&graph, &mut bb).unwrap();
    match choices {
        DialogueStepOutcome::Choices { options, .. } => {
            assert_eq!(options.len(), 1);
            assert_eq!(options[0].choice_id, "help");
        }
        other => panic!("expected choices, got {other:?}"),
    }

    // Unavailable choice rejected; stepping while awaiting choice rejected.
    assert!(matches!(
        session.select_choice(&graph, "vip"),
        Err(NarrativeStepError::InvalidChoice { .. })
    ));
    assert_eq!(
        session.step(&graph, &mut bb),
        Err(NarrativeStepError::AwaitingChoice)
    );

    // Valid choice accepted; duplicate choice rejected.
    session.select_choice(&graph, "help").unwrap();
    assert_eq!(
        session.select_choice(&graph, "help"),
        Err(NarrativeStepError::NotAwaitingChoice)
    );

    // Next step executes Mutate then yields Command.
    let cmd = session.step(&graph, &mut bb).unwrap();
    assert_eq!(bb.get_int("trust"), Some(1));
    assert_eq!(bb.get_bool("spoke_to_chief"), Some(true));
    let seq = match cmd {
        DialogueStepOutcome::Command {
            sequence, command, ..
        } => {
            assert_eq!(command.id, "grant_item");
            sequence
        }
        other => panic!("expected command, got {other:?}"),
    };
    assert_eq!(
        session.step(&graph, &mut bb),
        Err(NarrativeStepError::AwaitingCommandAck { sequence: seq })
    );
    assert!(matches!(
        session.ack_command(seq + 1),
        Err(NarrativeStepError::UnexpectedCommandAck { .. })
    ));
    let acked = session.ack_command(seq).unwrap();
    assert_eq!(acked.id, "grant_item");
    assert_eq!(
        session.ack_command(seq),
        Err(NarrativeStepError::NotAwaitingCommandAck)
    );

    assert_eq!(
        session.step(&graph, &mut bb).unwrap(),
        DialogueStepOutcome::Finished {
            node_id: "end_node".into()
        }
    );
    assert_eq!(session.wait_state(), &DialogueWaitState::Finished);
    assert_eq!(
        session.step(&graph, &mut bb),
        Err(NarrativeStepError::SessionFinished)
    );

    // Static pure-logic cycle with NO yielding/halting exit is rejected statically (P1-D3 #1).
    let static_cycle = DialogueGraphAsset::new(
        "bad.cycle",
        "a",
        vec![
            DialogueNode {
                id: "a".into(),
                kind: DialogueNodeKind::Jump { target: "b".into() },
            },
            DialogueNode {
                id: "b".into(),
                kind: DialogueNodeKind::Branch {
                    condition: NarrativeCondition::FlagSet("x".into()),
                    then_node: "a".into(),
                    else_node: "a".into(),
                },
            },
        ],
    );
    assert!(matches!(
        static_cycle,
        Err(DialogueValidationError::UnboundedLogicCycle { .. })
    ));

    // Conditional stateful loop passes static check (has an End exit) but is caught at runtime
    // by the deterministic work budget AND atomically rolls back uncommitted mutations (P1-D3 #2)!
    let stateful_loop = DialogueGraphAsset::new(
        "stateful.loop",
        "inc",
        vec![
            DialogueNode {
                id: "inc".into(),
                kind: DialogueNodeKind::Mutate {
                    mutations: vec![NarrativeMutation::Increment {
                        key: "spins".into(),
                        delta: 1,
                    }],
                    next: "check".into(),
                },
            },
            DialogueNode {
                id: "check".into(),
                kind: DialogueNodeKind::Branch {
                    condition: NarrativeCondition::FlagSet("keep_spinning".into()),
                    then_node: "inc".into(),
                    else_node: "done".into(),
                },
            },
            DialogueNode {
                id: "done".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap();

    let mut loop_bb = NarrativeBlackboard::new();
    loop_bb.set("keep_spinning", true).unwrap();
    loop_bb.set("spins", 5_i64).unwrap();
    let mut loop_session = DialogueSession::start(sample_asset_ref(2), &stateful_loop);
    let err = loop_session
        .step_with_budget(&stateful_loop, &mut loop_bb, 16)
        .unwrap_err();
    assert_eq!(err, NarrativeStepError::WorkBudgetExceeded { limit: 16 });
    // Crucial: spins MUST be rolled back to 5, and cursor MUST remain at "inc".
    assert_eq!(loop_bb.get_int("spins"), Some(5));
    assert_eq!(loop_session.current_node_id(), "inc");

    // NoAvailableChoices after a Mutate node rolls back uncommitted mutations atomically.
    let gated_choice_graph = DialogueGraphAsset::new(
        "gated.choice",
        "bump",
        vec![
            DialogueNode {
                id: "bump".into(),
                kind: DialogueNodeKind::Mutate {
                    mutations: vec![NarrativeMutation::Increment {
                        key: "attempts".into(),
                        delta: 1,
                    }],
                    next: "locked_choice".into(),
                },
            },
            DialogueNode {
                id: "locked_choice".into(),
                kind: DialogueNodeKind::Choice {
                    prompt_key: None,
                    prompt_args: vec![],
                    prompt_plural_count: None,
                    options: vec![DialogueChoiceOption {
                        choice_id: "secret".into(),
                        text_key: "dlg.secret".into(),
                        args: vec![],
                        plural_count: None,
                        condition: Some(NarrativeCondition::FlagSet("has_key".into())),
                        next: "end".into(),
                    }],
                },
            },
            DialogueNode {
                id: "end".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap();
    let mut gated_bb = NarrativeBlackboard::new();
    let mut gated_session = DialogueSession::start(sample_asset_ref(3), &gated_choice_graph);
    assert_eq!(
        gated_session.step(&gated_choice_graph, &mut gated_bb),
        Err(NarrativeStepError::NoAvailableChoices {
            node_id: "locked_choice".into()
        })
    );
    assert_eq!(gated_bb.get_int("attempts"), None);
    assert_eq!(gated_session.current_node_id(), "bump");
}

#[test]
fn quest_dag_cascade_terminal_immutability_and_failure_precedence() {
    // Reject prerequisite cycle statically.
    let cyclic = QuestCatalogAsset::new(
        "bad.dag",
        vec![
            QuestDef {
                quest_id: "q1".into(),
                title_key: "t1".into(),
                description_key: "d1".into(),
                prerequisites: vec!["q2".into()],
                auto_start: false,
                start_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "s1".into(),
                    title_key: "st1".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "o1".into(),
                        description_key: "od1".into(),
                        target_count: 1,
                        progress_key: None,
                        args: vec![],
                        plural_count: None,
                    }],
                    completion_condition: None,
                    failure_condition: None,
                    on_enter: vec![],
                    on_complete: vec![],
                }],
                completion_condition: None,
                failure_condition: None,
                on_complete: vec![],
                on_fail: vec![],
                reward_commands: vec![],
            },
            QuestDef {
                quest_id: "q2".into(),
                title_key: "t2".into(),
                description_key: "d2".into(),
                prerequisites: vec!["q1".into()],
                auto_start: false,
                start_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "s1".into(),
                    title_key: "st2".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "o1".into(),
                        description_key: "od2".into(),
                        target_count: 1,
                        progress_key: None,
                        args: vec![],
                        plural_count: None,
                    }],
                    completion_condition: None,
                    failure_condition: None,
                    on_enter: vec![],
                    on_complete: vec![],
                }],
                completion_condition: None,
                failure_condition: None,
                on_complete: vec![],
                on_fail: vec![],
                reward_commands: vec![],
            },
        ],
    );
    assert!(matches!(
        cyclic,
        Err(QuestValidationError::PrerequisiteCycle { .. })
    ));

    let catalog = sample_quest_catalog();
    let mut bb = NarrativeBlackboard::new();
    let mut tracker = QuestTracker::new();

    // Pre-flag: nothing auto-starts.
    assert!(tracker.evaluate(&catalog, &mut bb).unwrap().is_empty());

    // Satisfy start_condition + batteries -> cascades into open_blast_door stage!
    bb.set("power_quest_ready", true).unwrap();
    bb.set("batteries_collected", 3_i64).unwrap();
    let events = tracker.evaluate(&catalog, &mut bb).unwrap();
    assert!(
        matches!(events[0], QuestEvent::Started { ref quest_id, .. } if quest_id == "power_door")
    );
    assert!(events.iter().any(|e| matches!(
        e,
        QuestEvent::StageAdvanced {
            to_stage_id,
            ..
        } if to_stage_id == "open_blast_door"
    )));
    assert_eq!(bb.get_bool("cells_stage_entered"), Some(true));

    // Complete stage 2 -> completes power_door AND cascades auto-start of escape_facility!
    tracker
        .record_progress(&catalog, "power_door", "pull_lever", 1)
        .unwrap();
    let events = tracker.evaluate(&catalog, &mut bb).unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        QuestEvent::Completed { quest_id, reward_commands }
            if quest_id == "power_door" && reward_commands.len() == 1
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        QuestEvent::Started { quest_id, .. } if quest_id == "escape_facility"
    )));
    assert_eq!(tracker.state("power_door"), &QuestState::Completed);
    assert_eq!(bb.get_bool("door_open"), Some(true));

    // Terminal-state immutability: duplicate events after Completed are ignored.
    assert!(
        tracker
            .start_quest(&catalog, "power_door", &mut bb)
            .unwrap()
            .is_empty()
    );
    assert!(
        tracker
            .record_progress(&catalog, "power_door", "pull_lever", 1)
            .unwrap()
            .is_none()
    );

    // Conflict precedence: BOTH completion (airlock_reached=1) AND failure (reactor_melted=true)
    // hold simultaneously -> Failure MUST take deterministic precedence over Completion!
    bb.set("airlock_reached", 1_i64).unwrap();
    bb.set("reactor_melted", true).unwrap();
    let conflict_events = tracker.evaluate(&catalog, &mut bb).unwrap();
    assert_eq!(tracker.state("escape_facility"), &QuestState::Failed);
    assert_eq!(bb.get_bool("escape_failed"), Some(true));
    assert_eq!(bb.get_bool("escaped"), None);
    assert!(conflict_events.iter().any(|e| matches!(
        e,
        QuestEvent::Failed { quest_id } if quest_id == "escape_facility"
    )));
    assert!(!conflict_events.iter().any(
        |e| matches!(e, QuestEvent::Completed { quest_id, .. } if quest_id == "escape_facility")
    ));

    // Cascade work budget exceeded rolls back BOTH tracker and blackboard atomically!
    let mut fresh_bb = NarrativeBlackboard::new();
    fresh_bb.set("power_quest_ready", true).unwrap();
    fresh_bb.set("batteries_collected", 3_i64).unwrap();
    let mut fresh_tracker = QuestTracker::new();
    assert_eq!(
        fresh_tracker.evaluate_with_budget(&catalog, &mut fresh_bb, 1),
        Err(QuestError::CascadeBudgetExceeded { limit: 1 })
    );
    assert_eq!(fresh_tracker.state("power_door"), &QuestState::Inactive);
    assert_eq!(fresh_bb.get_bool("cells_stage_entered"), None);
}

#[test]
fn ndlg_and_nqst_canonical_wire_determinism_and_malformed_fuzzing() {
    let dialogue = sample_dialogue();
    let encoded_d = dialogue.encode_cooked().unwrap();
    assert_eq!(&encoded_d[..4], NDLG_MAGIC);
    let decoded_d = DialogueGraphAsset::from_cooked(&encoded_d).unwrap();
    assert_eq!(decoded_d, dialogue);
    assert_eq!(decoded_d.content_digest(), dialogue.content_digest());
    assert_eq!(decoded_d.encode_cooked().unwrap(), encoded_d);

    let quest_cat = sample_quest_catalog();
    let encoded_q = quest_cat.encode_cooked().unwrap();
    assert_eq!(&encoded_q[..4], NQST_MAGIC);
    let decoded_q = QuestCatalogAsset::from_cooked(&encoded_q).unwrap();
    assert_eq!(decoded_q, quest_cat);
    assert_eq!(decoded_q.content_digest(), quest_cat.content_digest());
    assert_eq!(decoded_q.encode_cooked().unwrap(), encoded_q);

    // Truncation fuzzing across EVERY single prefix for both NDLG v1 and NQST v1.
    for prefix_len in 0..encoded_d.len() {
        assert!(
            DialogueGraphAsset::from_cooked(&encoded_d[..prefix_len]).is_err(),
            "NDLG prefix len {prefix_len} must fail"
        );
    }
    for prefix_len in 0..encoded_q.len() {
        assert!(
            QuestCatalogAsset::from_cooked(&encoded_q[..prefix_len]).is_err(),
            "NQST prefix len {prefix_len} must fail"
        );
    }

    // Trailing byte rejection.
    let mut with_trailing = encoded_d.clone();
    with_trailing.push(0x00);
    assert!(DialogueGraphAsset::from_cooked(&with_trailing).is_err());

    let mut q_trailing = encoded_q.clone();
    q_trailing.push(0xFF);
    assert!(QuestCatalogAsset::from_cooked(&q_trailing).is_err());

    // Wrong magic, unsupported version, non-zero flags, non-zero reserved.
    let mut bad_magic = encoded_d.clone();
    bad_magic[0] = b'X';
    assert!(DialogueGraphAsset::from_cooked(&bad_magic).is_err());

    let mut bad_version = encoded_d.clone();
    bad_version[4..6].copy_from_slice(&2u16.to_le_bytes());
    assert!(DialogueGraphAsset::from_cooked(&bad_version).is_err());

    let mut bad_flags = encoded_d.clone();
    bad_flags[6..8].copy_from_slice(&1u16.to_le_bytes());
    assert_eq!(
        DialogueGraphAsset::from_cooked(&bad_flags),
        Err(NarrativeCodecError::UnsupportedFlags(1))
    );

    let mut bad_reserved = encoded_q.clone();
    bad_reserved[8..12].copy_from_slice(&1u32.to_le_bytes());
    assert_eq!(
        QuestCatalogAsset::from_cooked(&bad_reserved),
        Err(NarrativeCodecError::NonZeroReserved(1))
    );

    // OOM amplification payload (huge node_count with tiny remaining buffer).
    let mut oom = Vec::new();
    oom.extend_from_slice(NDLG_MAGIC);
    oom.extend_from_slice(&1u16.to_le_bytes());
    oom.extend_from_slice(&0u16.to_le_bytes());
    oom.extend_from_slice(&0u32.to_le_bytes());
    oom.extend_from_slice(&1u32.to_le_bytes());
    oom.push(b'g');
    oom.extend_from_slice(&1u32.to_le_bytes());
    oom.push(b'a');
    oom.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(DialogueGraphAsset::from_cooked(&oom).is_err());

    // Unsorted node IDs on wire rejected.
    let mut unsorted = Vec::new();
    unsorted.extend_from_slice(NDLG_MAGIC);
    unsorted.extend_from_slice(&1u16.to_le_bytes());
    unsorted.extend_from_slice(&0u16.to_le_bytes());
    unsorted.extend_from_slice(&0u32.to_le_bytes());
    unsorted.extend_from_slice(&1u32.to_le_bytes());
    unsorted.push(b'g');
    unsorted.extend_from_slice(&1u32.to_le_bytes());
    unsorted.push(b'z');
    unsorted.extend_from_slice(&2u32.to_le_bytes());
    unsorted.extend_from_slice(&1u32.to_le_bytes());
    unsorted.push(b'z');
    unsorted.push(6); // End
    unsorted.extend_from_slice(&1u32.to_le_bytes());
    unsorted.push(b'a');
    unsorted.push(6); // End
    assert!(matches!(
        DialogueGraphAsset::from_cooked(&unsorted),
        Err(NarrativeCodecError::Invalid(_))
    ));

    // Invalid UTF-8 rejected.
    let mut bad_utf8 = Vec::new();
    bad_utf8.extend_from_slice(NDLG_MAGIC);
    bad_utf8.extend_from_slice(&1u16.to_le_bytes());
    bad_utf8.extend_from_slice(&0u16.to_le_bytes());
    bad_utf8.extend_from_slice(&0u32.to_le_bytes());
    bad_utf8.extend_from_slice(&2u32.to_le_bytes());
    bad_utf8.extend_from_slice(&[0xFF, 0xFE]);
    assert!(DialogueGraphAsset::from_cooked(&bad_utf8).is_err());

    // Unknown node tag rejected.
    let mut bad_tag = Vec::new();
    bad_tag.extend_from_slice(NDLG_MAGIC);
    bad_tag.extend_from_slice(&1u16.to_le_bytes());
    bad_tag.extend_from_slice(&0u16.to_le_bytes());
    bad_tag.extend_from_slice(&0u32.to_le_bytes());
    bad_tag.extend_from_slice(&1u32.to_le_bytes());
    bad_tag.push(b'g');
    bad_tag.extend_from_slice(&1u32.to_le_bytes());
    bad_tag.push(b'a');
    bad_tag.extend_from_slice(&1u32.to_le_bytes());
    bad_tag.extend_from_slice(&1u32.to_le_bytes());
    bad_tag.push(b'a');
    bad_tag.push(99); // unknown DialogueNodeKind tag
    assert_eq!(
        DialogueGraphAsset::from_cooked(&bad_tag),
        Err(NarrativeCodecError::UnknownTag {
            kind: "DialogueNodeKind",
            tag: 99,
        })
    );

    // Wire-injected static pure-logic cycle (bypassing constructor) is rejected by from_cooked.
    let mut wire_cycle = Vec::new();
    wire_cycle.extend_from_slice(NDLG_MAGIC);
    wire_cycle.extend_from_slice(&1u16.to_le_bytes());
    wire_cycle.extend_from_slice(&0u16.to_le_bytes());
    wire_cycle.extend_from_slice(&0u32.to_le_bytes());
    wire_cycle.extend_from_slice(&1u32.to_le_bytes());
    wire_cycle.push(b'g');
    wire_cycle.extend_from_slice(&1u32.to_le_bytes());
    wire_cycle.push(b'a');
    wire_cycle.extend_from_slice(&1u32.to_le_bytes());
    wire_cycle.extend_from_slice(&1u32.to_le_bytes());
    wire_cycle.push(b'a');
    wire_cycle.push(5); // Jump
    wire_cycle.extend_from_slice(&1u32.to_le_bytes());
    wire_cycle.push(b'a');
    assert!(matches!(
        DialogueGraphAsset::from_cooked(&wire_cycle),
        Err(NarrativeCodecError::DialogueValidation(
            DialogueValidationError::UnboundedLogicCycle { .. }
        ))
    ));

    // Wire-injected excessive condition nesting (> MAX_CONDITION_DEPTH) rejected cleanly.
    let mut deep_wire = Vec::new();
    deep_wire.extend_from_slice(NDLG_MAGIC);
    deep_wire.extend_from_slice(&1u16.to_le_bytes());
    deep_wire.extend_from_slice(&0u16.to_le_bytes());
    deep_wire.extend_from_slice(&0u32.to_le_bytes());
    deep_wire.extend_from_slice(&1u32.to_le_bytes());
    deep_wire.push(b'g');
    deep_wire.extend_from_slice(&1u32.to_le_bytes());
    deep_wire.push(b'a');
    deep_wire.extend_from_slice(&2u32.to_le_bytes());
    deep_wire.extend_from_slice(&1u32.to_le_bytes());
    deep_wire.push(b'a');
    deep_wire.push(2); // Branch
    deep_wire.extend(std::iter::repeat_n(6u8, MAX_CONDITION_DEPTH + 1)); // Not
    deep_wire.push(0); // FlagSet
    deep_wire.extend_from_slice(&1u32.to_le_bytes());
    deep_wire.push(b'f');
    deep_wire.extend_from_slice(&1u32.to_le_bytes());
    deep_wire.push(b'b');
    deep_wire.extend_from_slice(&1u32.to_le_bytes());
    deep_wire.push(b'b');
    deep_wire.extend_from_slice(&1u32.to_le_bytes());
    deep_wire.push(b'b');
    deep_wire.push(6); // End
    assert!(matches!(
        DialogueGraphAsset::from_cooked(&deep_wire),
        Err(NarrativeCodecError::Invalid(_))
    ));

    // NQST OOM amplification payload rejected cleanly.
    let mut q_oom = Vec::new();
    q_oom.extend_from_slice(NQST_MAGIC);
    q_oom.extend_from_slice(&1u16.to_le_bytes());
    q_oom.extend_from_slice(&0u16.to_le_bytes());
    q_oom.extend_from_slice(&0u32.to_le_bytes());
    q_oom.extend_from_slice(&1u32.to_le_bytes());
    q_oom.push(b'c');
    q_oom.extend_from_slice(&u32::MAX.to_le_bytes());
    assert!(QuestCatalogAsset::from_cooked(&q_oom).is_err());

    // Deterministic canonical digest regardless of input node ordering.
    let mut reversed_nodes = dialogue.nodes().to_vec();
    reversed_nodes.reverse();
    let reordered =
        DialogueGraphAsset::new(dialogue.graph_id(), dialogue.entry_node(), reversed_nodes)
            .unwrap();
    assert_eq!(reordered.content_digest(), dialogue.content_digest());
    assert_eq!(reordered.encode_cooked().unwrap(), encoded_d);
    assert_eq!(BTreeMap::<String, NarrativeValue>::new().len(), 0);
}

#[cfg(feature = "authoring")]
#[test]
fn ron_authoring_matches_binary_validation_and_digest() {
    use nara_narrative::{DialogueGraphSource, QuestCatalogSource};

    let dialogue_ron = r#"
(
    version: 1,
    graph_id: "ron.intro",
    entry_node: "greet",
    nodes: [
        (
            id: "greet",
            kind: Line(
                speaker_key: Some("npc.guide"),
                text_key: "dlg.greet",
                args: [("name", Literal(Text("Nara")))],
                next: "done",
            ),
        ),
        (
            id: "done",
            kind: End,
        ),
    ],
)
"#;
    let parsed = DialogueGraphSource::from_ron(dialogue_ron)
        .unwrap()
        .into_asset();
    let cooked = parsed.encode_cooked().unwrap();
    let roundtrip = DialogueGraphAsset::from_cooked(&cooked).unwrap();
    assert_eq!(roundtrip.content_digest(), parsed.content_digest());

    let quest_ron = r#"
(
    version: 1,
    catalog_id: "ron.quests",
    quests: [
        (
            quest_id: "boot_reactor",
            title_key: "q.boot.title",
            description_key: "q.boot.desc",
            auto_start: true,
            stages: [
                (
                    stage_id: "flip_switch",
                    title_key: "q.boot.s1",
                    objectives: [
                        (
                            objective_id: "switch",
                            description_key: "q.boot.o1",
                            target_count: 1,
                        ),
                    ],
                ),
            ],
        ),
    ],
)
"#;
    let parsed_q = QuestCatalogSource::from_ron(quest_ron)
        .unwrap()
        .into_asset();
    let cooked_q = parsed_q.encode_cooked().unwrap();
    let roundtrip_q = QuestCatalogAsset::from_cooked(&cooked_q).unwrap();
    assert_eq!(roundtrip_q.content_digest(), parsed_q.content_digest());

    // Unknown field rejected.
    let bad_ron =
        r#"(version: 1, graph_id: "g", entry_node: "a", extra: 1, nodes: [(id: "a", kind: End)])"#;
    assert!(DialogueGraphSource::from_ron(bad_ron).is_err());

    // Duplicate command argument key in RON rejected (not silently overwritten).
    let dup_arg_ron = r#"
(
    version: 1,
    graph_id: "g",
    entry_node: "cmd",
    nodes: [
        (id: "cmd", kind: Command(command: (id: "give", args: {"qty": Int(1), "qty": Int(2)}), next: "end")),
        (id: "end", kind: End),
    ],
)
"#;
    assert!(DialogueGraphSource::from_ron(dup_arg_ron).is_err());
}

#[cfg(feature = "cook")]
#[test]
fn cook_importers_register_and_validate_cooked_payloads() {
    use nara_asset::{
        AssetMeta, DIALOGUE_EXTENSIONS, DIALOGUE_IMPORTER, ImportContext, ImporterRegistry,
        NpakEntryKind, QUEST_EXTENSIONS, QUEST_IMPORTER,
    };
    use nara_narrative::{
        DIALOGUE_IMPORTER_VERSION, QUEST_IMPORTER_VERSION, register_dialogue_importer,
        register_quest_importer, validate_cooked_dialogue, validate_cooked_quest,
    };

    let mut registry = ImporterRegistry::new();
    register_dialogue_importer(&mut registry).unwrap();
    register_quest_importer(&mut registry).unwrap();

    let dlg_imp = registry.get(DIALOGUE_IMPORTER).unwrap();
    assert_eq!(dlg_imp.extensions(), DIALOGUE_EXTENSIONS);
    assert_eq!(dlg_imp.version(), DIALOGUE_IMPORTER_VERSION);

    let q_imp = registry.get(QUEST_IMPORTER).unwrap();
    assert_eq!(q_imp.extensions(), QUEST_EXTENSIONS);
    assert_eq!(q_imp.version(), QUEST_IMPORTER_VERSION);

    let dlg_id: AssetId = "01950000-0000-7000-8000-000000000101".parse().unwrap();
    let dlg_meta = AssetMeta::generated(dlg_id, DIALOGUE_IMPORTER).unwrap();
    let dlg_ctx = ImportContext::new(&dlg_meta, "desktop");
    let dlg_ron = br#"(version: 1, graph_id: "cook.intro", entry_node: "end", nodes: [(id: "end", kind: End)])"#;
    let dlg_bundle = registry.import(dlg_ron, &dlg_ctx).unwrap();
    let dlg_product = dlg_bundle.primary();
    assert_eq!(dlg_product.kind, NpakEntryKind::Dialogue);
    validate_cooked_dialogue(&dlg_product.bytes).unwrap();

    let q_id: AssetId = "01950000-0000-7000-8000-000000000102".parse().unwrap();
    let q_meta = AssetMeta::generated(q_id, QUEST_IMPORTER).unwrap();
    let q_ctx = ImportContext::new(&q_meta, "desktop");
    let q_ron = br#"(version: 1, catalog_id: "cook.quests", quests: [])"#;
    let q_bundle = registry.import(q_ron, &q_ctx).unwrap();
    let q_product = q_bundle.primary();
    assert_eq!(q_product.kind, NpakEntryKind::Quest);
    validate_cooked_quest(&q_product.bytes).unwrap();
}

#[test]
fn static_constant_branch_conditions_cannot_bypass_termination_check() {
    assert_eq!(NarrativeCondition::All(vec![]).static_bool(), Some(true));
    assert_eq!(NarrativeCondition::Any(vec![]).static_bool(), Some(false));
    assert_eq!(
        NarrativeCondition::Not(Box::new(NarrativeCondition::All(vec![]))).static_bool(),
        Some(false)
    );
    assert_eq!(
        NarrativeCondition::All(vec![
            NarrativeCondition::FlagSet("x".into()),
            NarrativeCondition::Any(vec![]),
        ])
        .static_bool(),
        Some(false)
    );
    assert_eq!(
        NarrativeCondition::Any(vec![
            NarrativeCondition::FlagSet("x".into()),
            NarrativeCondition::All(vec![]),
        ])
        .static_bool(),
        Some(true)
    );
    assert_eq!(
        NarrativeCondition::All(vec![
            NarrativeCondition::FlagSet("x".into()),
            NarrativeCondition::All(vec![]),
        ])
        .static_bool(),
        None
    );

    let make_graph = |condition: NarrativeCondition, then_node: &str, else_node: &str| {
        DialogueGraphAsset::new(
            "const.branch",
            "branch",
            vec![
                DialogueNode {
                    id: "branch".into(),
                    kind: DialogueNodeKind::Branch {
                        condition,
                        then_node: then_node.into(),
                        else_node: else_node.into(),
                    },
                },
                DialogueNode {
                    id: "spin".into(),
                    kind: DialogueNodeKind::Jump {
                        target: "branch".into(),
                    },
                },
                DialogueNode {
                    id: "end".into(),
                    kind: DialogueNodeKind::End,
                },
            ],
        )
    };

    // Always-true branches into spin -> rejected.
    assert!(matches!(
        make_graph(NarrativeCondition::All(vec![]), "spin", "end"),
        Err(DialogueValidationError::UnboundedLogicCycle { .. })
    ));
    assert!(matches!(
        make_graph(
            NarrativeCondition::Any(vec![
                NarrativeCondition::FlagSet("x".into()),
                NarrativeCondition::All(vec![]),
            ]),
            "spin",
            "end",
        ),
        Err(DialogueValidationError::UnboundedLogicCycle { .. })
    ));

    // Always-false branches into spin -> rejected.
    assert!(matches!(
        make_graph(NarrativeCondition::Any(vec![]), "end", "spin"),
        Err(DialogueValidationError::UnboundedLogicCycle { .. })
    ));
    assert!(matches!(
        make_graph(
            NarrativeCondition::Not(Box::new(NarrativeCondition::All(vec![]))),
            "end",
            "spin",
        ),
        Err(DialogueValidationError::UnboundedLogicCycle { .. })
    ));
    assert!(matches!(
        make_graph(
            NarrativeCondition::All(vec![
                NarrativeCondition::FlagSet("x".into()),
                NarrativeCondition::Any(vec![]),
            ]),
            "end",
            "spin",
        ),
        Err(DialogueValidationError::UnboundedLogicCycle { .. })
    ));

    // Dynamic conditions with an exit path remain valid.
    assert!(make_graph(NarrativeCondition::FlagSet("x".into()), "spin", "end").is_ok());
    assert!(
        make_graph(
            NarrativeCondition::All(vec![
                NarrativeCondition::FlagSet("x".into()),
                NarrativeCondition::All(vec![]),
            ]),
            "spin",
            "end",
        )
        .is_ok()
    );
}

#[test]
fn loaded_catalogs_can_outnumber_saved_records() {
    let catalogs: Vec<_> = (0..=nara_narrative::MAX_CATALOG_RECORDS)
        .map(|i| QuestCatalogAsset::new(format!("catalog_{i}"), vec![]).unwrap())
        .collect();
    let (tracker, outcomes) = nara_narrative::NarrativeSnapshot::default()
        .restore_quest_tracker(
            &catalogs.iter().collect::<Vec<_>>(),
            nara_narrative::ContentMismatchPolicy::Error,
        )
        .unwrap();
    assert!(tracker.states().is_empty());
    assert_eq!(outcomes.len(), 257);
}

#[test]
fn short_circuited_prerequisites_leave_room_for_a_full_stage_cascade() {
    let mut template = sample_quest_catalog().quests()[0].clone();
    template.prerequisites.clear();
    let mut defs = Vec::new();
    for i in 0..32 {
        let mut gate = template.clone();
        gate.quest_id = format!("gate_{i}");
        gate.auto_start = false;
        defs.push(gate);
    }
    let prerequisites: Vec<_> = defs.iter().map(|q| q.quest_id.clone()).collect();
    for i in 0..128 {
        let mut blocked = template.clone();
        blocked.quest_id = format!("blocked_{i}");
        blocked.prerequisites = prerequisites.clone();
        defs.push(blocked);
    }
    let stage = template.stages[0].clone();
    template.stages = (0..64)
        .map(|i| QuestStageDef {
            stage_id: format!("stage_{i}"),
            ..stage.clone()
        })
        .collect();
    defs.push(template);
    let catalog = QuestCatalogAsset::new("scan", defs).unwrap();
    let mut tracker = QuestTracker::new();
    let mut bb = NarrativeBlackboard::new();
    bb.set("airlock_reached", 1_i64).unwrap();
    tracker.evaluate(&catalog, &mut bb).unwrap();
    assert!(tracker.is_completed("escape_facility"));
    assert_eq!(tracker.states().len(), 1);
}

#[test]
fn scan_budget_bounds_idle_quests_and_nested_conditions_and_rolls_back() {
    // Sorted quests depend on their successor, so only one more can start per cascade.
    let mut template = sample_quest_catalog().quests()[0].clone();
    template.stages[0].on_enter.push(NarrativeMutation::Set {
        key: "entered".into(),
        value: NarrativeValue::Bool(true),
    });
    for (chain_len, count, nested) in [(128, nara_narrative::MAX_QUESTS, false), (40, 104, true)] {
        let mut defs = Vec::new();
        for i in 0..count {
            let mut quest = template.clone();
            quest.quest_id = format!("q{i:04}");
            quest.prerequisites.clear();
            if i + 1 < chain_len {
                quest.prerequisites.push(format!("q{:04}", i + 1));
            } else if i >= chain_len {
                quest.auto_start = nested;
                if nested {
                    quest.start_condition = Some(NarrativeCondition::Any(vec![
                        NarrativeCondition::FlagSet("unset".into()); 64
                    ]));
                }
            }
            defs.push(quest);
        }
        let catalog = QuestCatalogAsset::new("scan", defs).unwrap();
        let mut tracker = QuestTracker::new();
        let mut bb = NarrativeBlackboard::new();
        bb.set("airlock_reached", 1_i64).unwrap();
        let before = bb.clone();
        assert_eq!(
            tracker.evaluate_with_budget(&catalog, &mut bb, u32::MAX),
            Err(QuestError::ScanBudgetExceeded)
        );
        assert_eq!(bb, before);
        assert!(tracker.states().is_empty());
    }
}

#[test]
fn work_budgets_handle_zero_and_u32_max_without_overflow() {
    let graph = sample_dialogue();
    let mut bb = NarrativeBlackboard::new();
    bb.set("player_name", "Ada").unwrap();

    let mut session = DialogueSession::start(sample_asset_ref(71), &graph);
    assert_eq!(
        session.step_with_budget(&graph, &mut bb, 0),
        Err(NarrativeStepError::WorkBudgetExceeded { limit: 0 })
    );
    assert_eq!(session.current_node_id(), "start");
    assert!(matches!(
        session.step_with_budget(&graph, &mut bb, u32::MAX).unwrap(),
        DialogueStepOutcome::Line { .. }
    ));

    let catalog = sample_quest_catalog();
    let mut tracker = QuestTracker::new();
    let mut q_bb = NarrativeBlackboard::new();
    // Zero budget succeeds when no transition occurs.
    assert!(
        tracker
            .evaluate_with_budget(&catalog, &mut q_bb, 0)
            .unwrap()
            .is_empty()
    );

    // Zero budget rejects and rolls back as soon as an auto-start would fire.
    q_bb.set("power_quest_ready", true).unwrap();
    assert_eq!(
        tracker.evaluate_with_budget(&catalog, &mut q_bb, 0),
        Err(QuestError::CascadeBudgetExceeded { limit: 0 })
    );
    assert_eq!(tracker.state("power_door"), &QuestState::Inactive);
    assert_eq!(q_bb.get_bool("cells_stage_entered"), None);

    // u32::MAX budget completes normally without overflow.
    assert!(
        !tracker
            .evaluate_with_budget(&catalog, &mut q_bb, u32::MAX)
            .unwrap()
            .is_empty()
    );
    assert!(tracker.state("power_door").is_active());
}

#[test]
fn quest_progress_without_transition_does_not_trigger_redundant_rescan() {
    use std::borrow::Cow;
    use std::cell::Cell;

    struct CountingContext {
        probe_reads: Cell<usize>,
    }

    impl nara_narrative::NarrativeContextView for CountingContext {
        fn get(&self, key: &str) -> Option<Cow<'_, NarrativeValue>> {
            if key == "probe_unlock" {
                self.probe_reads.set(self.probe_reads.get() + 1);
            }
            None
        }
    }

    let catalog = QuestCatalogAsset::new(
        "rescan_check",
        vec![
            QuestDef {
                quest_id: "q_follow".into(),
                title_key: "q.follow.title".into(),
                description_key: "q.follow.desc".into(),
                auto_start: true,
                prerequisites: vec!["q_main".into()],
                start_condition: Some(NarrativeCondition::FlagSet("probe_unlock".into())),
                failure_condition: None,
                completion_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "s1".into(),
                    title_key: "q.follow.s1".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "o1".into(),
                        description_key: "q.follow.o1".into(),
                        args: Vec::new(),
                        plural_count: None,
                        progress_key: None,
                        target_count: 1,
                    }],
                    on_enter: Vec::new(),
                    on_complete: Vec::new(),
                    completion_condition: None,
                    failure_condition: None,
                }],
                on_complete: Vec::new(),
                on_fail: Vec::new(),
                reward_commands: Vec::new(),
            },
            QuestDef {
                quest_id: "q_probe".into(),
                title_key: "q.probe.title".into(),
                description_key: "q.probe.desc".into(),
                auto_start: true,
                prerequisites: Vec::new(),
                start_condition: Some(NarrativeCondition::FlagSet("probe_unlock".into())),
                failure_condition: None,
                completion_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "s1".into(),
                    title_key: "q.probe.s1".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "o1".into(),
                        description_key: "q.probe.o1".into(),
                        args: Vec::new(),
                        plural_count: None,
                        progress_key: None,
                        target_count: 1,
                    }],
                    on_enter: Vec::new(),
                    on_complete: Vec::new(),
                    completion_condition: None,
                    failure_condition: None,
                }],
                on_complete: Vec::new(),
                on_fail: Vec::new(),
                reward_commands: Vec::new(),
            },
            QuestDef {
                quest_id: "q_main".into(),
                title_key: "q.main.title".into(),
                description_key: "q.main.desc".into(),
                auto_start: false,
                prerequisites: Vec::new(),
                start_condition: None,
                failure_condition: None,
                completion_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "collect".into(),
                    title_key: "q.main.collect".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "kills".into(),
                        description_key: "q.main.kills".into(),
                        args: Vec::new(),
                        plural_count: None,
                        progress_key: Some("kills".into()),
                        target_count: 10,
                    }],
                    on_enter: Vec::new(),
                    on_complete: Vec::new(),
                    completion_condition: None,
                    failure_condition: None,
                }],
                on_complete: vec![NarrativeMutation::Set {
                    key: "probe_unlock".into(),
                    value: NarrativeValue::Bool(true),
                }],
                on_fail: Vec::new(),
                reward_commands: Vec::new(),
            },
        ],
    )
    .unwrap();

    let mut tracker = QuestTracker::new();
    let mut bb = NarrativeBlackboard::new();
    tracker.start_quest(&catalog, "q_main", &mut bb).unwrap();

    // Partial progress (0 -> 3 < 10) emits ObjectiveProgressed without triggering a second pass.
    bb.set("kills", 3_i64).unwrap();
    let ctx = CountingContext {
        probe_reads: Cell::new(0),
    };
    let events = tracker
        .evaluate_with_context(&catalog, &mut bb, &ctx)
        .unwrap();
    assert_eq!(
        events,
        vec![QuestEvent::ObjectiveProgressed {
            quest_id: "q_main".into(),
            stage_id: "collect".into(),
            objective_id: "kills".into(),
            progress: 3,
            target: 10,
        }]
    );
    assert_eq!(
        ctx.probe_reads.get(),
        1,
        "non-transitioning progress update must not trigger a wasted catalog rescan"
    );

    // Reaching target (3 -> 10) completes q_main and cascades in the next pass to auto-start both
    // q_follow (earlier in catalog, prerequisite-gated) and q_probe (condition-gated).
    bb.set("kills", 10_i64).unwrap();
    let events = tracker
        .evaluate_with_context(&catalog, &mut bb, &ctx)
        .unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        QuestEvent::Completed { quest_id, .. } if quest_id == "q_main"
    )));
    assert!(tracker.is_completed("q_main"));
    assert!(tracker.state("q_follow").is_active());
    assert!(tracker.state("q_probe").is_active());
}

#[test]
fn oversized_dialogue_and_quest_assets_return_typed_error_instead_of_panicking() {
    let big_text = "x".repeat(MAX_STRING_BYTES);

    // 40 Mutate nodes * 64 mutations * 4096 bytes ~= 10 MiB > MAX_NDLG_BYTES (8 MiB).
    let mut dlg_nodes = Vec::with_capacity(41);
    for i in 0..40_usize {
        let next = if i + 1 == 40 {
            "end".to_owned()
        } else {
            format!("m_{:02}", i + 1)
        };
        let mutations = (0..MAX_MUTATIONS_PER_NODE)
            .map(|m| NarrativeMutation::Set {
                key: format!("k_{m}"),
                value: NarrativeValue::Text(big_text.clone()),
            })
            .collect();
        dlg_nodes.push(DialogueNode {
            id: format!("m_{i:02}"),
            kind: DialogueNodeKind::Mutate { mutations, next },
        });
    }
    dlg_nodes.push(DialogueNode {
        id: "end".into(),
        kind: DialogueNodeKind::End,
    });
    let dlg_err = DialogueGraphAsset::new("oversized.dlg", "m_00", dlg_nodes).unwrap_err();
    assert!(matches!(
        dlg_err,
        DialogueValidationError::PayloadTooLarge {
            limit: MAX_NDLG_BYTES,
            ..
        }
    ));

    // 40 QuestDefs * 64 on_complete mutations * 4096 bytes ~= 10 MiB > MAX_NQST_BYTES (8 MiB).
    let quests: Vec<QuestDef> = (0..40_usize)
        .map(|i| QuestDef {
            quest_id: format!("q_{i:02}"),
            title_key: "t".into(),
            description_key: "d".into(),
            prerequisites: vec![],
            auto_start: false,
            start_condition: None,
            stages: vec![QuestStageDef {
                stage_id: "s0".into(),
                title_key: "st".into(),
                objectives: vec![QuestObjectiveDef {
                    objective_id: "o0".into(),
                    description_key: "od".into(),
                    target_count: 1,
                    progress_key: None,
                    args: vec![],
                    plural_count: None,
                }],
                completion_condition: None,
                failure_condition: None,
                on_enter: vec![],
                on_complete: vec![],
            }],
            completion_condition: None,
            failure_condition: None,
            on_complete: (0..MAX_MUTATIONS_PER_NODE)
                .map(|m| NarrativeMutation::Set {
                    key: format!("k_{m}"),
                    value: NarrativeValue::Text(big_text.clone()),
                })
                .collect(),
            on_fail: vec![],
            reward_commands: vec![],
        })
        .collect();
    let q_err = QuestCatalogAsset::new("oversized.quests", quests).unwrap_err();
    assert!(matches!(
        q_err,
        QuestValidationError::PayloadTooLarge {
            limit: MAX_NQST_BYTES,
            ..
        }
    ));
}

#[test]
fn non_int_literal_plural_count_rejected_statically_in_dialogue_and_quests() {
    for (bad_val, expected_kind) in [
        (NarrativeValue::Bool(true), "Bool"),
        (NarrativeValue::Text("3".into()), "Text"),
    ] {
        // 1. Line plural_count
        let line_err = DialogueGraphAsset::new(
            "bad.line.plural",
            "n",
            vec![
                DialogueNode {
                    id: "n".into(),
                    kind: DialogueNodeKind::Line {
                        speaker_key: None,
                        text_key: "t".into(),
                        args: vec![],
                        plural_count: Some(NarrativeArgSource::Literal(bad_val.clone())),
                        next: "end".into(),
                    },
                },
                DialogueNode {
                    id: "end".into(),
                    kind: DialogueNodeKind::End,
                },
            ],
        )
        .unwrap_err();
        assert_eq!(
            line_err,
            DialogueValidationError::Validation(
                NarrativeValidationError::InvalidPluralCountLiteral {
                    found: expected_kind
                }
            )
        );

        // 2. Choice prompt_plural_count
        let prompt_err = DialogueGraphAsset::new(
            "bad.prompt.plural",
            "c",
            vec![
                DialogueNode {
                    id: "c".into(),
                    kind: DialogueNodeKind::Choice {
                        prompt_key: Some("p".into()),
                        prompt_args: vec![],
                        prompt_plural_count: Some(NarrativeArgSource::Literal(bad_val.clone())),
                        options: vec![DialogueChoiceOption {
                            choice_id: "o".into(),
                            text_key: "ot".into(),
                            args: vec![],
                            plural_count: None,
                            condition: None,
                            next: "end".into(),
                        }],
                    },
                },
                DialogueNode {
                    id: "end".into(),
                    kind: DialogueNodeKind::End,
                },
            ],
        )
        .unwrap_err();
        assert_eq!(
            prompt_err,
            DialogueValidationError::Validation(
                NarrativeValidationError::InvalidPluralCountLiteral {
                    found: expected_kind
                }
            )
        );

        // 3. Choice option plural_count
        let opt_err = DialogueGraphAsset::new(
            "bad.opt.plural",
            "c",
            vec![
                DialogueNode {
                    id: "c".into(),
                    kind: DialogueNodeKind::Choice {
                        prompt_key: None,
                        prompt_args: vec![],
                        prompt_plural_count: None,
                        options: vec![DialogueChoiceOption {
                            choice_id: "o".into(),
                            text_key: "ot".into(),
                            args: vec![],
                            plural_count: Some(NarrativeArgSource::Literal(bad_val.clone())),
                            condition: None,
                            next: "end".into(),
                        }],
                    },
                },
                DialogueNode {
                    id: "end".into(),
                    kind: DialogueNodeKind::End,
                },
            ],
        )
        .unwrap_err();
        assert_eq!(
            opt_err,
            DialogueValidationError::Validation(
                NarrativeValidationError::InvalidPluralCountLiteral {
                    found: expected_kind
                }
            )
        );

        // 4. Quest objective plural_count
        let quest_err = QuestCatalogAsset::new(
            "bad.quest.plural",
            vec![QuestDef {
                quest_id: "q".into(),
                title_key: "qt".into(),
                description_key: "qd".into(),
                prerequisites: vec![],
                auto_start: false,
                start_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "s".into(),
                    title_key: "st".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "o".into(),
                        description_key: "od".into(),
                        target_count: 1,
                        progress_key: None,
                        args: vec![],
                        plural_count: Some(NarrativeArgSource::Literal(bad_val)),
                    }],
                    completion_condition: None,
                    failure_condition: None,
                    on_enter: vec![],
                    on_complete: vec![],
                }],
                completion_condition: None,
                failure_condition: None,
                on_complete: vec![],
                on_fail: vec![],
                reward_commands: vec![],
            }],
        )
        .unwrap_err();
        assert_eq!(
            quest_err,
            QuestValidationError::Validation(NarrativeValidationError::InvalidPluralCountLiteral {
                found: expected_kind
            })
        );
    }
}

#[cfg(feature = "authoring")]
#[test]
fn ron_authoring_rejects_unknown_fields_in_nested_types() {
    use nara_narrative::{DialogueGraphSource, QuestCatalogSource};

    let bad_dialogues = [
        // Typo on DialogueNode
        r#"(version: 1, graph_id: "g", entry_node: "a", nodes: [(id: "a", extra_node_field: 1, kind: End)])"#,
        // Typo on DialogueNodeKind::Line
        r#"(version: 1, graph_id: "g", entry_node: "a", nodes: [(id: "a", kind: Line(text_key: "t", next: "a", typo_field: true))])"#,
        // Typo on DialogueChoiceOption
        r#"(version: 1, graph_id: "g", entry_node: "c", nodes: [(id: "c", kind: Choice(options: [(choice_id: "o", text_key: "t", next: "e", bogus: 1)])), (id: "e", kind: End)])"#,
        // Typo on NarrativeCommand
        r#"(version: 1, graph_id: "g", entry_node: "c", nodes: [(id: "c", kind: Command(command: (id: "cmd", unknown_arg: 1), next: "e")), (id: "e", kind: End)])"#,
        // Typo on NarrativeCondition
        r#"(version: 1, graph_id: "g", entry_node: "b", nodes: [(id: "b", kind: Branch(condition: Equals(key: "k", value: Bool(true), oops: 1), then_node: "e", else_node: "e")), (id: "e", kind: End)])"#,
        // Typo on NarrativeMutation
        r#"(version: 1, graph_id: "g", entry_node: "m", nodes: [(id: "m", kind: Mutate(mutations: [Set(key: "k", value: Int(1), typo: 2)], next: "e")), (id: "e", kind: End)])"#,
    ];
    for (idx, ron_src) in bad_dialogues.iter().enumerate() {
        assert!(
            DialogueGraphSource::from_ron(ron_src).is_err(),
            "dialogue typo case {idx} must be rejected"
        );
    }

    let bad_quests = [
        // Typo on QuestDef
        r#"(version: 1, catalog_id: "c", quests: [(quest_id: "q", title_key: "t", description_key: "d", bogus_quest: true, stages: [(stage_id: "s", title_key: "st", objectives: [(objective_id: "o", description_key: "od", target_count: 1)])])])"#,
        // Typo on QuestStageDef
        r#"(version: 1, catalog_id: "c", quests: [(quest_id: "q", title_key: "t", description_key: "d", stages: [(stage_id: "s", title_key: "st", bogus_stage: 1, objectives: [(objective_id: "o", description_key: "od", target_count: 1)])])])"#,
        // Typo on QuestObjectiveDef
        r#"(version: 1, catalog_id: "c", quests: [(quest_id: "q", title_key: "t", description_key: "d", stages: [(stage_id: "s", title_key: "st", objectives: [(objective_id: "o", description_key: "od", target_count: 1, bogus_obj: 1)])])])"#,
    ];
    for (idx, ron_src) in bad_quests.iter().enumerate() {
        assert!(
            QuestCatalogSource::from_ron(ron_src).is_err(),
            "quest typo case {idx} must be rejected"
        );
    }
}

#[test]
fn prerequisite_cycle_excludes_blocked_quests() {
    let catalog = sample_quest_catalog();
    let quests = [("a", "b"), ("b", "c"), ("c", "b")]
        .into_iter()
        .map(|(id, prerequisite)| {
            let mut quest = catalog.quests()[0].clone();
            quest.quest_id = id.into();
            quest.prerequisites = vec![prerequisite.into()];
            quest
        })
        .collect();
    assert_eq!(
        QuestCatalogAsset::new("cycle", quests).unwrap_err(),
        QuestValidationError::PrerequisiteCycle {
            quest_id: "b".into()
        }
    );
}

#[test]
fn external_view_resolves_line_choice_plural_and_reconciled_guards() {
    use nara_narrative::{ContentMismatchPolicy, NarrativeContextView, OverlayContextView};
    use std::borrow::Cow;

    let mut host = NarrativeBlackboard::new();
    host.set("player_name", "荀彧").unwrap();
    host.set("armed", true).unwrap();
    host.set("has_vip", true).unwrap();
    host.set("count", 8).unwrap();
    let mut board = NarrativeBlackboard::new();
    board.set("armed", false).unwrap();
    let view = OverlayContextView::new(&board, &host);
    assert!(
        matches!(view.get("player_name"), Some(Cow::Borrowed(v)) if std::ptr::eq(v, host.get("player_name").unwrap()))
    );
    assert_eq!(
        view.get("armed").as_deref(),
        Some(&NarrativeValue::Bool(false))
    );
    let mut nodes = sample_dialogue().nodes().to_vec();
    for node in &mut nodes {
        if let DialogueNodeKind::Line {
            args, plural_count, ..
        } = &mut node.kind
        {
            args[1].1 = NarrativeArgSource::BlackboardKey("armed".into());
            *plural_count = Some(NarrativeArgSource::BlackboardKey("count".into()));
        }
        if let DialogueNodeKind::Choice {
            options,
            prompt_plural_count,
            prompt_args,
            ..
        } = &mut node.kind
        {
            *prompt_plural_count = Some(NarrativeArgSource::BlackboardKey("count".into()));
            prompt_args.push((
                "name".into(),
                NarrativeArgSource::BlackboardKey("player_name".into()),
            ));
            options[1].args = prompt_args.clone();
            options[1].plural_count = prompt_plural_count.clone();
        }
    }
    let graph = DialogueGraphAsset::new("test", "start", nodes.clone()).unwrap();
    let mut session = DialogueSession::start(sample_asset_ref(1), &graph);
    let DialogueStepOutcome::Line {
        resolved_args,
        plural_count,
        ..
    } = session
        .step_with_context(&graph, &mut board, &host)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(plural_count, Some(8));
    assert_eq!(resolved_args["player"].as_text(), Some("荀彧"));
    assert_eq!(resolved_args["armed"].as_bool(), Some(false));
    let DialogueStepOutcome::Choices {
        options,
        prompt_args,
        prompt_plural_count,
        ..
    } = session
        .step_with_context(&graph, &mut board, &host)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(options.len(), 2);
    assert_eq!(prompt_args["name"].as_text(), Some("荀彧"));
    assert_eq!(options[1].resolved_args, prompt_args);
    assert_eq!(options[1].plural_count, Some(8));
    assert_eq!(prompt_plural_count, Some(8));
    let changed = DialogueGraphAsset::new("test.v2", "start", nodes).unwrap();
    let (restored, _) = DialogueSession::from_snapshot(
        &session.to_snapshot(),
        &changed,
        &OverlayContextView::new(&board, &host),
        ContentMismatchPolicy::ResumeIfNodeExists,
    )
    .unwrap();
    assert_eq!(restored.wait_state(), session.wait_state());
    assert_eq!(board.len(), 1);
}

#[test]
fn host_quest_counters_and_guards_obey_local_precedence_and_transaction_budgets() {
    let mut quests = sample_quest_catalog().quests().to_vec();
    let quest = quests
        .iter_mut()
        .find(|q| q.quest_id == "power_door")
        .unwrap();
    quest.stages[0].completion_condition =
        Some(NarrativeCondition::FlagSet("cells_stage_entered".into()));
    quest.stages[1].objectives[0].progress_key = Some("lever".into());
    quest.completion_condition = Some(NarrativeCondition::FlagSet("online".into()));
    let catalog = QuestCatalogAsset::new("campaign", quests).unwrap();
    let mut host = NarrativeBlackboard::new();
    host.set("power_quest_ready", true).unwrap();
    host.set("cells_stage_entered", false).unwrap();
    host.set("batteries_collected", 3).unwrap();
    host.set("lever", 1).unwrap();
    host.set("online", true).unwrap();
    host.set("reactor_melted", true).unwrap();
    let mut board = NarrativeBlackboard::new();
    let mut tracker = QuestTracker::new();
    assert!(matches!(
        tracker.evaluate_with_context_and_budget(&catalog, &mut board, &host, 1),
        Err(QuestError::CascadeBudgetExceeded { .. })
    ));
    assert!(board.is_empty());
    assert!(tracker.states().is_empty());
    tracker
        .start_quest_with_context(&catalog, "power_door", &mut board, &host)
        .unwrap();
    tracker
        .evaluate_with_context(&catalog, &mut board, &host)
        .unwrap();
    assert!(tracker.is_completed("power_door"));
    assert!(tracker.is_failed("escape_facility"));
    assert_eq!(board.get_bool("escape_failed"), Some(true));
    assert!(!board.contains_key("batteries_collected"));
    assert_eq!(host.get_bool("cells_stage_entered"), Some(false));
}

#[cfg(feature = "authoring")]
#[test]
fn quest_stage_maximum_depth_guard_round_trips_through_ron() {
    use nara_narrative::QuestCatalogSource;

    let mut quests = sample_quest_catalog().quests().to_vec();
    let leaf = NarrativeCondition::Equals {
        key: "rank".into(),
        value: 3.into(),
    };
    let guard =
        (1..MAX_CONDITION_DEPTH).fold(leaf, |inner, _| NarrativeCondition::All(vec![inner]));
    quests[0].stages[0].completion_condition = Some(guard);
    let expected = QuestCatalogAsset::new("campaign", quests).unwrap();
    let source = format!(
        r#"(version:1,catalog_id:"campaign",quests:{})"#,
        ron::to_string(expected.quests()).unwrap()
    );
    let actual = QuestCatalogSource::from_ron(&source).unwrap().into_asset();
    assert_eq!(actual.content_digest(), expected.content_digest());
    assert_eq!(actual, expected);
}

#[test]
fn choice_commit_rechecks_local_overrides_and_host_values_together() {
    let mut nodes = sample_dialogue().nodes().to_vec();
    for node in &mut nodes {
        if let DialogueNodeKind::Choice { options, .. } = &mut node.kind {
            options[1].condition = Some(NarrativeCondition::All(vec![
                NarrativeCondition::FlagSet("invited".into()),
                NarrativeCondition::FlagSet("has_vip".into()),
            ]));
        }
    }
    let graph = DialogueGraphAsset::new("entry", "choice_gate", nodes).unwrap();
    let mut session = DialogueSession::start(sample_asset_ref(1), &graph);
    let mut host = NarrativeBlackboard::new();
    host.set("has_vip", true).unwrap();
    let mut board = NarrativeBlackboard::new();
    board.set("invited", true).unwrap();
    session
        .step_with_context(&graph, &mut board, &host)
        .unwrap();
    let waiting = session.clone();
    board.set("has_vip", false).unwrap();
    assert!(matches!(
        session.select_choice_with_context(&graph, "vip", &board, &host),
        Err(NarrativeStepError::InvalidChoice { .. })
    ));
    assert_eq!(session, waiting);
    board.clear("has_vip");
    session
        .select_choice_with_context(&graph, "vip", &board, &host)
        .unwrap();
    assert_eq!(session.current_node_id(), "end_node");
}
