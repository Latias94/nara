#![cfg(feature = "runtime")]

use std::{collections::BTreeMap, time::Duration};

use nara_app::{App, CoreStage, FixedBytes, FixedEventLog, FixedTime, RollbackCompatibility};
use nara_asset::{
    AssetAppExt, AssetPlugin, AssetProductRef, AssetServer, Assets, NpakEntryKind,
    RuntimeAssetMode, RuntimeAssetSource, load_asset_sync,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::AssetId;
use nara_ecs::{MessageWriter, Res, ResMut, Resource};
use nara_narrative::{
    DialogueChoiceOption, DialogueGraphAsset, DialogueNode, DialogueNodeKind, DialogueStepOutcome,
    NARRATIVE_PLUGIN_ID, NarrativeAssetLibrary, NarrativeCommand, NarrativeCommandEvent,
    NarrativeCondition, NarrativeConfirmedEffects, NarrativeMutation, NarrativePlugin,
    NarrativeState, NarrativeValue, QuestCatalogAsset, QuestDef, QuestEvent, QuestObjectiveDef,
    QuestStageDef, QuestState,
};
use nara_net::rollback::{CanonicalDigest, RollbackPlan};

const STEP: Duration = Duration::from_millis(16);

fn product_ref(suffix: u16) -> AssetProductRef {
    let id: AssetId = format!("01950000-0000-7000-8000-00000000{suffix:04x}")
        .parse()
        .unwrap();
    AssetProductRef::primary(id)
}

/// Real game-loop dialogue inspired by `reference-game-3d` reactor/battery/door escape &
/// `reference-game` campaign unlock:
/// - Entry line -> `reactor_choice` with Choice A (`choice_override`) vs Choice B (`choice_stabilize`).
/// - Choice A mutates `branch_a_selected = true`, emits irreversible reward `grant_override_key`,
///   and unlocks Quest Branch A (`quest_override_escape`, reward `unlock_campaign_alpha`).
/// - Choice B mutates `branch_b_selected = true`, emits irreversible reward `grant_stabilizer_cell`,
///   and unlocks Quest Branch B (`quest_stabilize_escape`, reward `unlock_campaign_beta`).
fn reactor_dialogue() -> DialogueGraphAsset {
    DialogueGraphAsset::new(
        "reactor.console",
        "briefing",
        vec![
            DialogueNode {
                id: "briefing".into(),
                kind: DialogueNodeKind::Line {
                    speaker_key: Some("npc.control".into()),
                    text_key: "dlg.reactor.briefing".into(),
                    args: vec![],
                    plural_count: None,
                    next: "reactor_choice".into(),
                },
            },
            DialogueNode {
                id: "reactor_choice".into(),
                kind: DialogueNodeKind::Choice {
                    prompt_key: Some("dlg.reactor.prompt".into()),
                    prompt_args: vec![],
                    prompt_plural_count: None,
                    options: vec![
                        DialogueChoiceOption {
                            choice_id: "choice_override".into(),
                            text_key: "dlg.reactor.choice_override".into(),
                            args: vec![],
                            plural_count: None,
                            condition: None,
                            next: "mutate_a".into(),
                        },
                        DialogueChoiceOption {
                            choice_id: "choice_stabilize".into(),
                            text_key: "dlg.reactor.choice_stabilize".into(),
                            args: vec![],
                            plural_count: None,
                            condition: None,
                            next: "mutate_b".into(),
                        },
                    ],
                },
            },
            DialogueNode {
                id: "mutate_a".into(),
                kind: DialogueNodeKind::Mutate {
                    mutations: vec![
                        NarrativeMutation::Set {
                            key: "branch_a_selected".into(),
                            value: NarrativeValue::Bool(true),
                        },
                        NarrativeMutation::Increment {
                            key: "reactor_decisions".into(),
                            delta: 1,
                        },
                    ],
                    next: "reward_a".into(),
                },
            },
            DialogueNode {
                id: "reward_a".into(),
                kind: DialogueNodeKind::Command {
                    command: NarrativeCommand::new("grant_override_key")
                        .with_arg("clearance", "red"),
                    next: "done".into(),
                },
            },
            DialogueNode {
                id: "mutate_b".into(),
                kind: DialogueNodeKind::Mutate {
                    mutations: vec![
                        NarrativeMutation::Set {
                            key: "branch_b_selected".into(),
                            value: NarrativeValue::Bool(true),
                        },
                        NarrativeMutation::Increment {
                            key: "reactor_decisions".into(),
                            delta: 1,
                        },
                    ],
                    next: "reward_b".into(),
                },
            },
            DialogueNode {
                id: "reward_b".into(),
                kind: DialogueNodeKind::Command {
                    command: NarrativeCommand::new("grant_stabilizer_cell")
                        .with_arg("charge", 100_i64),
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

fn reactor_quests() -> QuestCatalogAsset {
    QuestCatalogAsset::new(
        "reactor.escape_catalog",
        vec![
            QuestDef {
                quest_id: "quest_override_escape".into(),
                title_key: "q.override.title".into(),
                description_key: "q.override.desc".into(),
                prerequisites: vec![],
                auto_start: true,
                start_condition: Some(NarrativeCondition::FlagSet("branch_a_selected".into())),
                stages: vec![QuestStageDef {
                    stage_id: "charge_override".into(),
                    title_key: "q.override.stage".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "ticks_powered".into(),
                        description_key: "q.override.obj".into(),
                        target_count: 3,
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
                on_complete: vec![NarrativeMutation::Set {
                    key: "alpha_escaped".into(),
                    value: NarrativeValue::Bool(true),
                }],
                on_fail: vec![],
                reward_commands: vec![
                    NarrativeCommand::new("unlock_campaign_alpha").with_arg("tier", 1_i64),
                ],
            },
            QuestDef {
                quest_id: "quest_stabilize_escape".into(),
                title_key: "q.stabilize.title".into(),
                description_key: "q.stabilize.desc".into(),
                prerequisites: vec![],
                auto_start: true,
                start_condition: Some(NarrativeCondition::FlagSet("branch_b_selected".into())),
                stages: vec![
                    QuestStageDef {
                        stage_id: "align_core".into(),
                        title_key: "q.stabilize.stage1".into(),
                        objectives: vec![QuestObjectiveDef {
                            objective_id: "core_pulses".into(),
                            description_key: "q.stabilize.obj1".into(),
                            target_count: 3,
                            progress_key: None,
                            args: vec![],
                            plural_count: None,
                        }],
                        completion_condition: None,
                        failure_condition: None,
                        on_enter: vec![],
                        on_complete: vec![NarrativeMutation::Set {
                            key: "core_aligned".into(),
                            value: NarrativeValue::Bool(true),
                        }],
                    },
                    QuestStageDef {
                        stage_id: "open_escape_bay".into(),
                        title_key: "q.stabilize.stage2".into(),
                        objectives: vec![QuestObjectiveDef {
                            objective_id: "bay_seal".into(),
                            description_key: "q.stabilize.obj2".into(),
                            target_count: 2,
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
                    key: "beta_escaped".into(),
                    value: NarrativeValue::Bool(true),
                }],
                on_fail: vec![],
                reward_commands: vec![
                    NarrativeCommand::new("unlock_campaign_beta").with_arg("tier", 2_i64),
                ],
            },
        ],
    )
    .unwrap()
}

/// Deterministic per-tick choice input schedule (represents predicted vs authoritative net input).
#[derive(Debug, Default, Resource)]
struct ChoiceSchedule {
    choices_by_tick: BTreeMap<u64, String>,
    dialogue_ref: Option<AssetProductRef>,
    quest_ref: Option<AssetProductRef>,
}

fn fixed_narrative_game_system(
    time: Res<FixedTime>,
    schedule: Res<ChoiceSchedule>,
    library: Res<NarrativeAssetLibrary>,
    mut narrative: ResMut<NarrativeState>,
    mut effects: ResMut<NarrativeConfirmedEffects>,
    mut cmd_events: MessageWriter<NarrativeCommandEvent>,
    mut quest_events: MessageWriter<QuestEvent>,
) {
    let tick = time.tick();
    let dialogue_ref = schedule.dialogue_ref.expect("dialogue_ref");
    let quest_ref = schedule.quest_ref.expect("quest_ref");
    let graph = library.dialogue(dialogue_ref).expect("loaded dialogue");
    let catalog = library.quest_catalog(quest_ref).expect("loaded catalog");

    // Tick 1: collect battery & start reactor dialogue.
    if tick == 1 {
        narrative
            .blackboard
            .set("batteries", 2_i64)
            .expect("set batteries");
        narrative.start_dialogue(dialogue_ref, graph);
        let outcome = narrative
            .step_dialogue(tick, graph, &mut effects, Some(&mut cmd_events))
            .expect("briefing line");
        assert!(matches!(outcome, DialogueStepOutcome::Line { .. }));
    }

    // Tick 50: advance to reactor choice node (waiting for player choice at tick 100).
    if tick == 50 {
        let outcome = narrative
            .step_dialogue(tick, graph, &mut effects, Some(&mut cmd_events))
            .expect("reactor choice");
        assert!(matches!(outcome, DialogueStepOutcome::Choices { .. }));
    }

    // Tick 100 (or any tick with a scheduled choice): apply predicted or authoritative choice.
    if let Some(choice_id) = schedule.choices_by_tick.get(&tick) {
        narrative
            .select_dialogue_choice(graph, choice_id)
            .expect("select choice");
        let cmd_outcome = narrative
            .step_dialogue(tick, graph, &mut effects, Some(&mut cmd_events))
            .expect("emit branch command");
        if let DialogueStepOutcome::Command { sequence, .. } = cmd_outcome {
            narrative
                .ack_dialogue_command(sequence)
                .expect("ack branch command");
        }
        let finished = narrative
            .step_dialogue(tick, graph, &mut effects, Some(&mut cmd_events))
            .expect("finish dialogue");
        assert!(matches!(finished, DialogueStepOutcome::Finished { .. }));
    }

    // Evaluate auto-starts first so newly unlocked branch starts on tick 100.
    narrative
        .evaluate_quests(
            tick,
            quest_ref,
            catalog,
            &mut effects,
            Some(&mut cmd_events),
            Some(&mut quest_events),
        )
        .expect("evaluate start");

    // Ticks 101..=108: progress whichever quest branch is currently active!
    if (101..=108).contains(&tick) {
        if narrative.quests.state("quest_override_escape").is_active() {
            narrative
                .record_quest_progress(
                    catalog,
                    "quest_override_escape",
                    "ticks_powered",
                    1,
                    Some(&mut quest_events),
                )
                .expect("progress override");
        }
        if let QuestState::Active { stage_id, .. } =
            narrative.quests.state("quest_stabilize_escape").clone()
        {
            let obj = if stage_id == "align_core" {
                "core_pulses"
            } else {
                "bay_seal"
            };
            narrative
                .record_quest_progress(
                    catalog,
                    "quest_stabilize_escape",
                    obj,
                    1,
                    Some(&mut quest_events),
                )
                .expect("progress stabilize");
        }
        narrative
            .evaluate_quests(
                tick,
                quest_ref,
                catalog,
                &mut effects,
                Some(&mut cmd_events),
                Some(&mut quest_events),
            )
            .expect("evaluate progress");
    }
}

fn build_rollback_app(choice_at_100: &str) -> App {
    let dialogue_ref = product_ref(500);
    let quest_ref = product_ref(501);
    let mut app = App::new();
    app.add_plugins(NarrativePlugin).unwrap();

    // Pre-load cooked narrative assets into the deterministic library before tick 0.
    let cooked_d = reactor_dialogue().encode_cooked().unwrap();
    let cooked_q = reactor_quests().encode_cooked().unwrap();
    {
        let mut library = app
            .world_mut()
            .unwrap()
            .resource_mut::<NarrativeAssetLibrary>();
        library.insert_dialogue(
            dialogue_ref,
            DialogueGraphAsset::from_cooked(&cooked_d).unwrap(),
        );
        library.insert_quest_catalog(
            quest_ref,
            QuestCatalogAsset::from_cooked(&cooked_q).unwrap(),
        );
    }

    let mut schedule = ChoiceSchedule {
        choices_by_tick: BTreeMap::new(),
        dialogue_ref: Some(dialogue_ref),
        quest_ref: Some(quest_ref),
    };
    schedule
        .choices_by_tick
        .insert(100, choice_at_100.to_owned());
    app.insert_resource(schedule).unwrap();
    app.add_systems(CoreStage::FixedUpdate, fixed_narrative_game_system)
        .unwrap();
    app.initialize_simulation().unwrap();
    app
}

fn canonical_rollback_digest(app: &App) -> [u8; 32] {
    let clock = app.capture_fixed_clock().unwrap();
    let mut fixed = FixedBytes::new(&|_| None);
    app.encode_fixed_checkpoints(&[], &mut fixed);
    let checkpoint_bytes = fixed.try_finish().unwrap();

    let mut digest = CanonicalDigest::new("nara.narrative.rollback.v1");
    digest.push_u64(clock.time().tick());
    digest.push_bytes(&checkpoint_bytes);
    digest.finish()
}

#[test]
fn rollback_mispredicted_choice_a_to_authoritative_choice_b_matches_clean_run_and_delivers_effects_once()
 {
    // 1. Audit plugin rollback declaration via nara_net::rollback::RollbackPlan.
    let mut run_a = build_rollback_app("choice_override");
    let audit = RollbackPlan::audit_app(&run_a);
    assert!(audit.is_ready(), "unexpected rollback audit: {audit}");
    assert_eq!(audit.checkpointable_plugins, vec![NARRATIVE_PLUGIN_ID]);
    assert!(audit.unknown_plugins.is_empty());
    assert!(audit.incompatible_plugins.is_empty());
    assert_eq!(
        run_a
            .rollback_compatibility_report()
            .checkpointable_plugins()
            .collect::<Vec<_>>(),
        vec![NARRATIVE_PLUGIN_ID]
    );
    assert_eq!(
        <NarrativePlugin as nara_app::Plugin>::declaration().rollback_compatibility,
        RollbackCompatibility::Checkpointable
    );

    // 2. Run A: advance ticks 1..=99, capture checkpoint before tick 100.
    for _ in 1..=99 {
        run_a.step_fixed_simulation(STEP).unwrap();
    }
    assert_eq!(run_a.capture_fixed_clock().unwrap().time().tick(), 99);
    let checkpoint_99 = run_a.capture_fixed_timeline().unwrap();
    let digest_99_a = canonical_rollback_digest(&run_a);

    // Confirm ticks through 99 (nothing pending yet).
    assert!(
        run_a
            .world_mut()
            .unwrap()
            .resource_mut::<NarrativeConfirmedEffects>()
            .confirm_through(99)
            .is_empty()
    );

    // Ticks 100..=105: predict Choice A ("choice_override") -> speculative reward A & Branch A!
    for _ in 100..=105 {
        run_a.step_fixed_simulation(STEP).unwrap();
    }
    {
        let world = run_a.world();
        let state = world.resource::<NarrativeState>();
        assert_eq!(state.blackboard.get_bool("branch_a_selected"), Some(true));
        assert_eq!(state.blackboard.get_bool("alpha_escaped"), Some(true));
        assert_eq!(
            state.quests.state("quest_override_escape"),
            &QuestState::Completed
        );
        // Both Branch A speculative effects (grant_override_key + unlock_campaign_alpha) are pending.
        let effects = world.resource::<NarrativeConfirmedEffects>();
        assert_eq!(effects.pending_count(), 2);
        assert_eq!(effects.confirmed_count(), 0);
    }

    // Tick 105: authoritative Choice B ("choice_stabilize") arrives for tick 100!
    // Roll back fixed timeline to tick 99, discard speculative effects >= tick 100, and replay 100..=110.
    run_a.restore_fixed_timeline(&checkpoint_99).unwrap();
    assert_eq!(canonical_rollback_digest(&run_a), digest_99_a);
    {
        let world = run_a.world_mut().unwrap();
        world
            .resource_mut::<NarrativeConfirmedEffects>()
            .rollback_from(100);
        assert_eq!(
            world
                .resource::<NarrativeConfirmedEffects>()
                .pending_count(),
            0
        );
        world
            .resource_mut::<ChoiceSchedule>()
            .choices_by_tick
            .insert(100, "choice_stabilize".into());
    }
    for _ in 100..=110 {
        run_a.step_fixed_simulation(STEP).unwrap();
    }
    let delivered_a = run_a
        .world_mut()
        .unwrap()
        .resource_mut::<NarrativeConfirmedEffects>()
        .confirm_through(110);
    // Confirming again or re-confirming past ticks delivers 0 duplicates!
    assert!(
        run_a
            .world_mut()
            .unwrap()
            .resource_mut::<NarrativeConfirmedEffects>()
            .confirm_through(110)
            .is_empty()
    );

    // 3. Run B: directly receives authoritative Choice B at tick 100 and runs ticks 1..=110.
    let mut run_b = build_rollback_app("choice_stabilize");
    for _ in 1..=110 {
        run_b.step_fixed_simulation(STEP).unwrap();
    }
    let delivered_b = run_b
        .world_mut()
        .unwrap()
        .resource_mut::<NarrativeConfirmedEffects>()
        .confirm_through(110);

    // 4. Parity assertions: Run A == Run B on EVERY state field and canonical BLAKE3 digest!
    let state_a = run_a.world().resource::<NarrativeState>();
    let state_b = run_b.world().resource::<NarrativeState>();
    assert_eq!(state_a.blackboard, state_b.blackboard);
    assert_eq!(state_a.active_dialogue, state_b.active_dialogue);
    assert_eq!(state_a.quests, state_b.quests);
    assert_eq!(state_a, state_b);
    assert_eq!(state_a.canonical_digest(), state_b.canonical_digest());
    assert_eq!(
        canonical_rollback_digest(&run_a),
        canonical_rollback_digest(&run_b)
    );

    // Verify exact final Branch B gameplay state (and ZERO Branch A leftovers!).
    assert_eq!(state_a.blackboard.get_bool("branch_a_selected"), None);
    assert_eq!(state_a.blackboard.get_bool("alpha_escaped"), None);
    assert_eq!(state_a.blackboard.get_bool("branch_b_selected"), Some(true));
    assert_eq!(state_a.blackboard.get_bool("core_aligned"), Some(true));
    assert_eq!(state_a.blackboard.get_bool("beta_escaped"), Some(true));
    assert_eq!(
        state_a.quests.state("quest_override_escape"),
        &QuestState::Inactive
    );
    assert_eq!(
        state_a.quests.state("quest_stabilize_escape"),
        &QuestState::Completed
    );

    // FixedEventLog parity at tick 110.
    assert_eq!(
        run_a
            .world()
            .resource::<FixedEventLog<NarrativeCommandEvent>>()
            .at(110),
        run_b
            .world()
            .resource::<FixedEventLog<NarrativeCommandEvent>>()
            .at(110)
    );
    assert_eq!(
        run_a
            .world()
            .resource::<FixedEventLog<QuestEvent>>()
            .at(110),
        run_b
            .world()
            .resource::<FixedEventLog<QuestEvent>>()
            .at(110)
    );

    // Irreversible effects parity:
    // - Undone Branch A rewards delivered 0 times.
    // - Confirmed Branch B rewards delivered EXACTLY 1 time each.
    let ids_a: Vec<&str> = delivered_a
        .iter()
        .map(|rec| rec.payload.command.id.as_str())
        .collect();
    let ids_b: Vec<&str> = delivered_b
        .iter()
        .map(|rec| rec.payload.command.id.as_str())
        .collect();
    assert_eq!(ids_a, ids_b);
    assert_eq!(ids_a, vec!["grant_stabilizer_cell", "unlock_campaign_beta"]);
    assert!(!ids_a.contains(&"grant_override_key"));
    assert!(!ids_a.contains(&"unlock_campaign_alpha"));
}

#[test]
fn cooked_asset_loaders_load_dialogue_and_quest_products_separately_from_fixed_sim() {
    let dialogue = reactor_dialogue();
    let quests = reactor_quests();
    let dlg_bytes = dialogue.encode_cooked().unwrap();
    let qst_bytes = quests.encode_cooked().unwrap();

    let dlg_id: AssetId = "01950000-0000-7000-8000-000000000701".parse().unwrap();
    let qst_id: AssetId = "01950000-0000-7000-8000-000000000702".parse().unwrap();

    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(dlg_id), dlg_bytes).unwrap();
    files.insert(&asset_id_path(qst_id), qst_bytes).unwrap();
    let source = RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [
            (dlg_id, NpakEntryKind::Dialogue),
            (qst_id, NpakEntryKind::Quest),
        ],
    );

    let mut app = App::new();
    app.add_plugins((AssetPlugin, NarrativePlugin)).unwrap();
    app.set_asset_source(source).unwrap();
    app.initialize_simulation().unwrap();

    let world = app.world_mut().unwrap();
    let dlg_handle = load_asset_sync::<DialogueGraphAsset>(world, dlg_id).unwrap();
    let qst_handle = load_asset_sync::<QuestCatalogAsset>(world, qst_id).unwrap();

    assert_eq!(
        app.world()
            .resource::<Assets<DialogueGraphAsset>>()
            .get(dlg_handle)
            .unwrap()
            .content_digest(),
        dialogue.content_digest()
    );
    assert_eq!(
        app.world()
            .resource::<Assets<QuestCatalogAsset>>()
            .get(qst_handle)
            .unwrap()
            .content_digest(),
        quests.content_digest()
    );
    assert!(
        app.world()
            .resource::<AssetServer>()
            .loader_registry()
            .contains::<DialogueGraphAsset>()
    );
    assert!(
        app.world()
            .resource::<AssetServer>()
            .loader_registry()
            .contains::<QuestCatalogAsset>()
    );

    // Mounting handles into NarrativeAssetLibrary syncs them on TaskUpdate outside FixedSimulation.
    let dlg_ref = AssetProductRef::primary(dlg_id);
    let qst_ref = AssetProductRef::primary(qst_id);
    {
        let mut library = app
            .world_mut()
            .unwrap()
            .resource_mut::<NarrativeAssetLibrary>();
        library.mount_dialogue(dlg_ref, dlg_handle);
        library.mount_quest_catalog(qst_ref, qst_handle);
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let library = app.world().resource::<NarrativeAssetLibrary>();
    assert_eq!(
        library.dialogue(dlg_ref).unwrap().content_digest(),
        dialogue.content_digest()
    );
    assert_eq!(
        library.quest_catalog(qst_ref).unwrap().content_digest(),
        quests.content_digest()
    );
}
