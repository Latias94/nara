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
    ContentMismatchPolicy, DialogueChoiceOption, DialogueGraphAsset, DialogueNode,
    DialogueNodeKind, DialogueStepOutcome, DialogueWaitState, NARRATIVE_PLUGIN_ID,
    NarrativeAssetLibrary, NarrativeCommand, NarrativeCommandEvent, NarrativeCondition,
    NarrativeConfirmedEffects, NarrativeEffectSource, NarrativeMutation, NarrativePlugin,
    NarrativeSnapshot, NarrativeState, NarrativeValue, QuestCatalogAsset, QuestDef, QuestEvent,
    QuestObjectiveDef, QuestStageDef, QuestState,
};
use nara_net::{
    nara_input::FixedActionState,
    rollback::{CanonicalDigest, RollbackPlan},
};
use nara_reflect::Schema;
use nara_save::round_trip_typed_snapshot;

#[path = "rollback_parity/arena.rs"]
mod arena;

#[path = "rollback_parity/boundaries.rs"]
mod boundaries;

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
    (schedule, input): (Res<ChoiceSchedule>, Option<Res<FixedActionState>>),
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
            .set_blackboard("batteries", 2_i64)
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
        let choice_id = if input
            .as_ref()
            .is_some_and(|actions| actions.just_pressed("stabilize"))
        {
            "choice_stabilize"
        } else {
            choice_id.as_str()
        };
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
        if narrative
            .quests()
            .state("quest_override_escape")
            .is_active()
        {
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
            narrative.quests().state("quest_stabilize_escape").clone()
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

fn reactor_app(choice_at_100: &str) -> App {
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
    app
}

fn build_rollback_app(choice_at_100: &str) -> App {
    let mut app = reactor_app(choice_at_100);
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
    assert_eq!(audit.covered_checkpointable_plugins, [NARRATIVE_PLUGIN_ID]);
    assert!(audit.uncovered_checkpointable_plugins.is_empty());
    assert!(run_a.rollback_admission().admitted);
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
        assert_eq!(state.blackboard().get_bool("branch_a_selected"), Some(true));
        assert_eq!(state.blackboard().get_bool("alpha_escaped"), Some(true));
        assert_eq!(
            state.quests().state("quest_override_escape"),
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
    assert_eq!(state_a.blackboard(), state_b.blackboard());
    assert_eq!(state_a.active_dialogue(), state_b.active_dialogue());
    assert_eq!(state_a.quests(), state_b.quests());
    assert_eq!(state_a, state_b);
    assert_eq!(state_a.canonical_digest(), state_b.canonical_digest());
    assert_eq!(
        canonical_rollback_digest(&run_a),
        canonical_rollback_digest(&run_b)
    );

    // Verify exact final Branch B gameplay state (and ZERO Branch A leftovers!).
    assert_eq!(state_a.blackboard().get_bool("branch_a_selected"), None);
    assert_eq!(state_a.blackboard().get_bool("alpha_escaped"), None);
    assert_eq!(
        state_a.blackboard().get_bool("branch_b_selected"),
        Some(true)
    );
    assert_eq!(state_a.blackboard().get_bool("core_aligned"), Some(true));
    assert_eq!(state_a.blackboard().get_bool("beta_escaped"), Some(true));
    assert_eq!(
        state_a.quests().state("quest_override_escape"),
        &QuestState::Inactive
    );
    assert_eq!(
        state_a.quests().state("quest_stabilize_escape"),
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

#[test]
fn restore_fixed_timeline_automatically_rolls_back_speculative_effects_without_manual_cleanup() {
    let mut app = build_rollback_app("choice_override");
    let dialogue_ref = product_ref(500);

    // Advance to tick 50 and enqueue + confirm an early effect to verify `delivered` survives rollback.
    for _ in 1..=50 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    {
        let world = app.world_mut().unwrap();
        let mut effects = world
            .remove_resource::<NarrativeConfirmedEffects>()
            .unwrap();
        let mut state = world.resource_mut::<NarrativeState>();
        state
            .enqueue_effect(
                50,
                NarrativeEffectSource::DialogueCommand {
                    graph: dialogue_ref,
                    node_id: "early_ping".into(),
                },
                NarrativeCommand::new("pre_checkpoint_confirmed"),
                &mut effects,
            )
            .unwrap();
        let confirmed = effects.confirm_through(50);
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].payload.command.id, "pre_checkpoint_confirmed");
        world.insert_resource(effects);
    }

    // Advance to tick 90 and enqueue an unconfirmed pre-checkpoint effect (must survive rollback to tick 99).
    for _ in 51..=90 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    {
        let world = app.world_mut().unwrap();
        let mut effects = world
            .remove_resource::<NarrativeConfirmedEffects>()
            .unwrap();
        let mut state = world.resource_mut::<NarrativeState>();
        state
            .enqueue_effect(
                90,
                NarrativeEffectSource::DialogueCommand {
                    graph: dialogue_ref,
                    node_id: "pre_pending".into(),
                },
                NarrativeCommand::new("pre_checkpoint_pending"),
                &mut effects,
            )
            .unwrap();
        world.insert_resource(effects);
    }

    for _ in 91..=99 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    assert_eq!(app.capture_fixed_clock().unwrap().time().tick(), 99);
    let checkpoint_99 = app.capture_fixed_timeline().unwrap();

    // Speculatively execute Branch A (ticks 100..=105), enqueuing grant_override_key + unlock_campaign_alpha.
    for _ in 100..=105 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    {
        let effects = app.world().resource::<NarrativeConfirmedEffects>();
        assert_eq!(effects.pending_count(), 3);
        assert_eq!(effects.confirmed_count(), 1);
    }

    // Restore ONLY via App::restore_fixed_timeline — NO manual `effects.rollback_from(...)` call!
    app.restore_fixed_timeline(&checkpoint_99).unwrap();
    {
        let world = app.world_mut().unwrap();
        let effects = world.resource::<NarrativeConfirmedEffects>();
        // Branch A's speculative effects (>= tick 100) were automatically purged; tick 90 and delivered survive!
        assert_eq!(effects.pending_count(), 1);
        assert_eq!(effects.confirmed_count(), 1);
        world
            .resource_mut::<ChoiceSchedule>()
            .choices_by_tick
            .insert(100, "choice_stabilize".into());
    }

    // Replay authoritative Branch B (ticks 100..=110) and confirm through tick 110.
    for _ in 100..=110 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    let delivered = app
        .world_mut()
        .unwrap()
        .resource_mut::<NarrativeConfirmedEffects>()
        .confirm_through(110);
    let ids: Vec<&str> = delivered
        .iter()
        .map(|rec| rec.payload.command.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec![
            "pre_checkpoint_pending",
            "grant_stabilizer_cell",
            "unlock_campaign_beta",
        ]
    );
    assert!(!ids.contains(&"grant_override_key"));
    assert!(!ids.contains(&"unlock_campaign_alpha"));
    assert!(!ids.contains(&"pre_checkpoint_confirmed"));
}

#[test]
fn temporary_restore_recovers_later_pending_rewards_without_reopening_delivered_ticks() {
    let mut app = build_rollback_app("choice_override");
    for _ in 1..=99 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    let anchor = app.capture_fixed_timeline().unwrap();
    for _ in 100..=105 {
        app.step_fixed_simulation(STEP).unwrap();
    }
    let live = app.capture_fixed_timeline().unwrap();
    let digest = canonical_rollback_digest(&app);
    {
        let mut queue = app
            .world_mut()
            .unwrap()
            .resource_mut::<NarrativeConfirmedEffects>();
        let first = queue.confirm_through(100);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].payload.command.id, "grant_override_key");
        assert_eq!(first[0].delivery_sequence, 1);
        queue.retain_confirmed_window(101);
        assert_eq!(queue.confirmed_count(), 0);
    }
    // A temporary inspection of an earlier boundary must not destroy the live branch.
    app.restore_fixed_timeline(&anchor).unwrap();
    assert_eq!(
        app.world()
            .resource::<NarrativeConfirmedEffects>()
            .pending_count(),
        0
    );
    app.restore_fixed_timeline(&live).unwrap();
    assert_eq!(canonical_rollback_digest(&app), digest);
    {
        let mut queue = app
            .world_mut()
            .unwrap()
            .resource_mut::<NarrativeConfirmedEffects>();
        assert_eq!(queue.pending_count(), 1);
        let second = queue.confirm_through(105);
        assert_eq!(second.len(), 1);
        assert_eq!(second[0].payload.command.id, "unlock_campaign_alpha");
        assert_eq!(second[0].delivery_sequence, 2);
    }
    app.restore_fixed_timeline(&live).unwrap();
    let mut queue = app
        .world_mut()
        .unwrap()
        .resource_mut::<NarrativeConfirmedEffects>();
    assert_eq!(queue.pending_count(), 0);
    assert!(queue.confirm_through(106).is_empty());
}

#[test]
fn replacing_the_delivery_ledger_rejects_old_checkpoints_before_any_mutation() {
    let mut app = build_rollback_app("choice_override");
    let checkpoint = app.capture_fixed_timeline().unwrap();
    app.step_fixed_simulation(STEP).unwrap();
    let digest = canonical_rollback_digest(&app);
    let mut queue = app
        .world_mut()
        .unwrap()
        .remove_resource::<NarrativeConfirmedEffects>()
        .unwrap();
    assert!(matches!(
        app.capture_fixed_timeline(),
        Err(nara_app::FixedCheckpointError::CaptureFailed { .. })
    ));
    assert!(app.restore_fixed_timeline(&checkpoint).is_err());
    queue.reset();
    app.world_mut().unwrap().insert_resource(queue);
    assert!(matches!(
        app.restore_fixed_timeline(&checkpoint),
        Err(nara_app::FixedCheckpointError::ComponentRestoreMismatch { .. })
    ));
    assert!(!app.is_checkpoint_tainted());
    assert_eq!(canonical_rollback_digest(&app), digest);
}

#[test]
fn dialogue_and_quest_command_sequences_stay_aligned_across_quests_and_sequential_dialogues() {
    let dlg_ref_1 = product_ref(601);
    let dlg_ref_2 = product_ref(602);
    let quest_ref = product_ref(603);

    let dlg_1 = DialogueGraphAsset::new(
        "seq.dlg1",
        "cmd1",
        vec![
            DialogueNode {
                id: "cmd1".into(),
                kind: DialogueNodeKind::Command {
                    command: NarrativeCommand::new("dlg1_cmd"),
                    next: "end".into(),
                },
            },
            DialogueNode {
                id: "end".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap();
    let dlg_2 = DialogueGraphAsset::new(
        "seq.dlg2",
        "cmd2a",
        vec![
            DialogueNode {
                id: "cmd2a".into(),
                kind: DialogueNodeKind::Command {
                    command: NarrativeCommand::new("dlg2_cmd_a"),
                    next: "cmd2b".into(),
                },
            },
            DialogueNode {
                id: "cmd2b".into(),
                kind: DialogueNodeKind::Command {
                    command: NarrativeCommand::new("dlg2_cmd_b"),
                    next: "end".into(),
                },
            },
            DialogueNode {
                id: "end".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap();
    let quests = QuestCatalogAsset::new(
        "seq.quests",
        vec![
            QuestDef {
                quest_id: "q_first".into(),
                title_key: "t".into(),
                description_key: "d".into(),
                prerequisites: vec![],
                auto_start: true,
                start_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "s1".into(),
                    title_key: "st".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "o1".into(),
                        description_key: "od".into(),
                        target_count: 1,
                        progress_key: Some("q1_done".into()),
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
                reward_commands: vec![
                    NarrativeCommand::new("quest_reward_1"),
                    NarrativeCommand::new("quest_reward_2"),
                ],
            },
            QuestDef {
                quest_id: "q_second".into(),
                title_key: "t2".into(),
                description_key: "d2".into(),
                prerequisites: vec!["q_first".into()],
                auto_start: true,
                start_condition: None,
                stages: vec![QuestStageDef {
                    stage_id: "s1".into(),
                    title_key: "st2".into(),
                    objectives: vec![QuestObjectiveDef {
                        objective_id: "o1".into(),
                        description_key: "od2".into(),
                        target_count: 1,
                        progress_key: Some("q2_done".into()),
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
                reward_commands: vec![NarrativeCommand::new("quest_reward_3")],
            },
        ],
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugins(NarrativePlugin).unwrap();
    {
        let mut library = app
            .world_mut()
            .unwrap()
            .resource_mut::<NarrativeAssetLibrary>();
        library.insert_dialogue(dlg_ref_1, dlg_1);
        library.insert_dialogue(dlg_ref_2, dlg_2);
        library.insert_quest_catalog(quest_ref, quests);
    }

    fn drive_sequence_check(
        time: Res<FixedTime>,
        library: Res<NarrativeAssetLibrary>,
        mut state: ResMut<NarrativeState>,
        mut effects: ResMut<NarrativeConfirmedEffects>,
        mut cmd_events: MessageWriter<NarrativeCommandEvent>,
        mut quest_events: MessageWriter<QuestEvent>,
    ) {
        let tick = time.tick();
        let dlg1 = library.dialogue(product_ref(601)).unwrap();
        let dlg2 = library.dialogue(product_ref(602)).unwrap();
        let catalog = library.quest_catalog(product_ref(603)).unwrap();

        if tick == 1 {
            // (a) Quest completes with 2 reward commands (seq 1, 2) THEN dialogue 1 hits Command (seq 3).
            state.set_blackboard("q1_done", 1_i64).unwrap();
            state
                .evaluate_quests(
                    tick,
                    product_ref(603),
                    catalog,
                    &mut effects,
                    Some(&mut cmd_events),
                    Some(&mut quest_events),
                )
                .unwrap();
            assert_eq!(state.committed_effect_sequence, 2);

            state.start_dialogue(product_ref(601), dlg1);
            let out = state
                .step_dialogue(tick, dlg1, &mut effects, Some(&mut cmd_events))
                .unwrap();
            assert!(matches!(
                out,
                DialogueStepOutcome::Command { sequence: 3, .. }
            ));
            assert_eq!(
                state.active_dialogue().as_ref().unwrap().wait_state(),
                &DialogueWaitState::WaitingCommandAck { sequence: 3 }
            );
            assert_eq!(state.committed_effect_sequence, 3);
        }
        if tick == 2 {
            // Ack dialogue 1 using sequence 3, finish dialogue 1, then start dialogue 2 & hit Command (seq 4).
            let acked = state.ack_dialogue_command(3).unwrap();
            assert_eq!(acked.id, "dlg1_cmd");
            assert!(matches!(
                state
                    .step_dialogue(tick, dlg1, &mut effects, Some(&mut cmd_events))
                    .unwrap(),
                DialogueStepOutcome::Finished { .. }
            ));

            // (b) Dialogue 2 starts and hits Command -> must get sequence 4!
            state.start_dialogue(product_ref(602), dlg2);
            let out = state
                .step_dialogue(tick, dlg2, &mut effects, Some(&mut cmd_events))
                .unwrap();
            assert!(matches!(
                out,
                DialogueStepOutcome::Command { sequence: 4, .. }
            ));
            assert_eq!(
                state.active_dialogue().as_ref().unwrap().wait_state(),
                &DialogueWaitState::WaitingCommandAck { sequence: 4 }
            );
            assert_eq!(state.committed_effect_sequence, 4);
        }
        if tick == 3 {
            // Complete quest 2 (seq 5) BEFORE acking dialogue 2 (seq 4) and stepping to second Command (seq 6)!
            state.set_blackboard("q2_done", 1_i64).unwrap();
            state
                .evaluate_quests(
                    tick,
                    product_ref(603),
                    catalog,
                    &mut effects,
                    Some(&mut cmd_events),
                    Some(&mut quest_events),
                )
                .unwrap();
            assert_eq!(state.committed_effect_sequence, 5);

            // Ack sequence 4 (from tick 2), then step to cmd2b (seq 6)!
            assert_eq!(state.ack_dialogue_command(4).unwrap().id, "dlg2_cmd_a");
            let out = state
                .step_dialogue(tick, dlg2, &mut effects, Some(&mut cmd_events))
                .unwrap();
            assert!(matches!(
                out,
                DialogueStepOutcome::Command { sequence: 6, .. }
            ));
            assert_eq!(state.ack_dialogue_command(6).unwrap().id, "dlg2_cmd_b");
        }
    }

    app.add_systems(CoreStage::FixedUpdate, drive_sequence_check)
        .unwrap();
    app.initialize_simulation().unwrap();

    // Tick 1: verify NarrativeCommandEvent for dlg1_cmd carries sequence == 3.
    app.step_fixed_simulation(STEP).unwrap();
    let tick1_events = app
        .world()
        .resource::<FixedEventLog<NarrativeCommandEvent>>()
        .at(1)
        .to_vec();
    assert_eq!(tick1_events.len(), 3);
    assert_eq!(tick1_events[0].sequence, 1);
    assert_eq!(tick1_events[1].sequence, 2);
    assert_eq!(tick1_events[2].sequence, 3);
    assert_eq!(tick1_events[2].command.id, "dlg1_cmd");

    // Tick 2: verify NarrativeCommandEvent for dlg2_cmd_a carries sequence == 4.
    app.step_fixed_simulation(STEP).unwrap();
    let tick2_events = app
        .world()
        .resource::<FixedEventLog<NarrativeCommandEvent>>()
        .at(2)
        .to_vec();
    assert_eq!(tick2_events.len(), 1);
    assert_eq!(tick2_events[0].sequence, 4);
    assert_eq!(tick2_events[0].command.id, "dlg2_cmd_a");

    // Tick 3: verify quest reward (5) and second dialogue command (6).
    app.step_fixed_simulation(STEP).unwrap();
    let tick3_events = app
        .world()
        .resource::<FixedEventLog<NarrativeCommandEvent>>()
        .at(3)
        .to_vec();
    assert_eq!(tick3_events.len(), 2);
    assert_eq!(tick3_events[0].sequence, 5);
    assert_eq!(tick3_events[0].command.id, "quest_reward_3");
    assert_eq!(tick3_events[1].sequence, 6);
    assert_eq!(tick3_events[1].command.id, "dlg2_cmd_b");

    // Confirm all 6 effects and verify exact sequence parity on NarrativeEffect too!
    let delivered = app
        .world_mut()
        .unwrap()
        .resource_mut::<NarrativeConfirmedEffects>()
        .confirm_through(3);
    let pairs: Vec<(u64, &str)> = delivered
        .iter()
        .map(|rec| (rec.payload.sequence, rec.payload.command.id.as_str()))
        .collect();
    assert_eq!(
        pairs,
        vec![
            (1, "quest_reward_1"),
            (2, "quest_reward_2"),
            (3, "dlg1_cmd"),
            (4, "dlg2_cmd_a"),
            (5, "quest_reward_3"),
            (6, "dlg2_cmd_b"),
        ]
    );
}

#[derive(Debug, Clone, PartialEq, Eq, Schema)]
#[schema(crate = "nara_reflect", id = "test.PeerSaveRoot", version = 1)]
struct PeerSaveRoot {
    narrative: NarrativeSnapshot,
}

#[test]
fn snapshot_restore_preserves_committed_effect_sequence_and_peer_digest_parity() {
    let dialogue_ref = product_ref(701);
    let quest_ref = product_ref(702);
    let graph = DialogueGraphAsset::new(
        "peer.dlg",
        "cmd_node",
        vec![
            DialogueNode {
                id: "cmd_node".into(),
                kind: DialogueNodeKind::Command {
                    command: NarrativeCommand::new("grant_badge"),
                    next: "end".into(),
                },
            },
            DialogueNode {
                id: "end".into(),
                kind: DialogueNodeKind::End,
            },
        ],
    )
    .unwrap();
    let catalog = reactor_quests();

    // Source state with 5 prior committed effects and active dialogue ready at `cmd_node`.
    let mut source = NarrativeState::new();
    let mut source_effects = NarrativeConfirmedEffects::new();
    source.register_quest_catalog(quest_ref, &catalog).unwrap();
    for i in 0..5_u64 {
        source
            .enqueue_effect(
                i + 1,
                NarrativeEffectSource::QuestReward {
                    quest_id: format!("prior_{i}"),
                },
                NarrativeCommand::new("prior_reward"),
                &mut source_effects,
            )
            .unwrap();
    }
    assert_eq!(source.committed_effect_sequence, 5);
    source.start_dialogue(dialogue_ref, &graph);

    // Persist and round-trip through real NSAV v1.
    let saved_root = PeerSaveRoot {
        narrative: source.capture_snapshot().unwrap(),
    };
    assert_eq!(saved_root.narrative.committed_effect_sequence, 5);
    let loaded_root = round_trip_typed_snapshot(&saved_root).unwrap();
    assert_eq!(loaded_root.narrative.committed_effect_sequence, 5);

    // Peer A: completely fresh state & effect queue.
    let mut peer_a = NarrativeState::new();
    let mut effects_a = NarrativeConfirmedEffects::new();

    // Peer B: dirty state with 12 prior effects (some delivered, some pending).
    let mut peer_b = NarrativeState::new();
    let mut effects_b = NarrativeConfirmedEffects::new();
    for i in 0..12_u64 {
        peer_b
            .enqueue_effect(
                i + 1,
                NarrativeEffectSource::DialogueCommand {
                    graph: dialogue_ref,
                    node_id: "cmd_node".into(),
                },
                NarrativeCommand::new("grant_badge"),
                &mut effects_b,
            )
            .unwrap();
    }
    let _ = effects_b.confirm_through(6);
    assert_eq!(peer_b.committed_effect_sequence, 12);
    assert_eq!(effects_b.confirmed_count(), 6);
    assert_eq!(effects_b.pending_count(), 6);

    // Both peers load the same snapshot and reset their confirmed effect queues.
    peer_a
        .restore_snapshot(
            &loaded_root.narrative,
            Some(&graph),
            &[&catalog],
            ContentMismatchPolicy::Error,
        )
        .unwrap();
    effects_a.reset();

    peer_b
        .restore_snapshot(
            &loaded_root.narrative,
            Some(&graph),
            &[&catalog],
            ContentMismatchPolicy::Error,
        )
        .unwrap();
    effects_b.reset();

    assert_eq!(peer_a.committed_effect_sequence, 5);
    assert_eq!(peer_b.committed_effect_sequence, 5);
    assert_eq!(effects_b.pending_count(), 0);
    assert_eq!(effects_b.confirmed_count(), 0);
    assert_eq!(peer_a.canonical_digest(), peer_b.canonical_digest());

    // Next dialogue command produces identical sequence (6), identical effect delivery, and identical digest!
    let out_a = peer_a
        .step_dialogue(10, &graph, &mut effects_a, None)
        .unwrap();
    let out_b = peer_b
        .step_dialogue(10, &graph, &mut effects_b, None)
        .unwrap();
    assert_eq!(out_a, out_b);
    assert!(matches!(
        out_a,
        DialogueStepOutcome::Command { sequence: 6, .. }
    ));
    assert_eq!(peer_a.canonical_digest(), peer_b.canonical_digest());

    let delivered_a = effects_a.confirm_through(10);
    let delivered_b = effects_b.confirm_through(10);
    assert_eq!(delivered_a.len(), 1);
    assert_eq!(delivered_a, delivered_b);
    assert_eq!(delivered_a[0].payload.sequence, 6);
    assert_eq!(delivered_a[0].payload.command.id, "grant_badge");
}
