use super::*;
use crate::{
    DialogueGraphSource, DialogueSession, DialogueStepOutcome, MAX_COMMAND_ARGS,
    MAX_CONDITION_CHILDREN, MAX_CONDITION_DEPTH, MAX_STRING_BYTES, NarrativeBlackboard,
    NarrativeContextView, NarrativeStepError, NarrativeValue,
};
use nara_core::source::AssetProductRef;
use std::borrow::Cow;

const SCRIPT: &str = r#"---
id: hefei
entry: council
author: 陈寿
---
<!-- alternate ending
## ignored -->
## retreat
荀彧：毌、蒯、笮、郯、邳、鄄。
-> END
## council
// A line with markup and continuation
张辽 [angry] @portrait(zhangliao) @key(battle.zhangliao.01): 某虽不才，愿领精骑八百破阵。
  [[火烧连营]]与<b>[[伏兵]]</b>。
  | 军令：出击！
[if: (loyalty >= 80 && !city_starving) || override] -> offer
-> retreat
## offer
* [if: gold >= 500] [重金收买] -> bribe
* [撤至[[下邳]]] -> retreat
## bribe
~ set loyalty = 90
~ add morale 10
[if: loyalty == 90 && morale > 11] -> ambush
-> retreat
## ambush
~ emit start_ambush(north_gate, troops=800, silent=true, note="甲,乙")
-> END"#;

fn graph_ref() -> AssetProductRef {
    AssetProductRef::primary("01950000-0000-7000-8000-000000000001".parse().unwrap())
}

struct CampaignState {
    loyalty: i64,
    gold: i64,
}

impl NarrativeContextView for CampaignState {
    fn get(&self, key: &str) -> Option<Cow<'_, NarrativeValue>> {
        Some(Cow::Owned(match key {
            "loyalty" => self.loyalty.into(),
            "gold" => self.gold.into(),
            "morale" => 2.into(),
            "city_starving" => false.into(),
            _ => return None,
        }))
    }
}

#[test]
fn unicode_text_presentation_and_canonical_round_trip() {
    let script = compile_dialogue_markdown(SCRIPT).unwrap();
    let graph = &script.asset;
    assert_eq!(graph.graph_id(), "hefei");
    assert_eq!(graph.entry_node(), "council");
    assert_eq!(script.metadata["author"], "陈寿");
    let line = &script.texts["battle.zhangliao.01"];
    assert_eq!(
        line,
        "某虽不才，愿领精骑八百破阵。\n[[火烧连营]]与<b>[[伏兵]]</b>。\n军令：出击！"
    );
    assert_eq!(
        glossary_terms(line).collect::<Vec<_>>(),
        ["火烧连营", "伏兵"]
    );
    assert_eq!(script.texts["hefei.retreat"], "毌、蒯、笮、郯、邳、鄄。");
    assert_eq!(script.texts["hefei.offer.choice2"], "撤至[[下邳]]");
    assert_eq!(
        script.presentation["council"].emotion.as_deref(),
        Some("angry")
    );
    assert_eq!(
        script.presentation["council"].portrait.as_deref(),
        Some("zhangliao")
    );
    assert!(
        matches!(&graph.node("retreat").unwrap().kind, Kind::Line { speaker_key: Some(s), .. } if s == "荀彧")
    );
    let ron = compile_dialogue_markdown_to_ron(SCRIPT).unwrap();
    let windows = SCRIPT.replace('\n', "\r\n");
    assert_eq!(compile_dialogue_markdown(&windows).unwrap(), script);
    assert_eq!(compile_dialogue_markdown_to_ron(&windows).unwrap(), ron);
    let decoded = DialogueGraphSource::from_ron(&ron).unwrap().into_asset();
    assert_eq!(decoded.content_digest(), graph.content_digest());
    assert_eq!(&decoded, graph);
    #[cfg(feature = "cooked")]
    assert_eq!(
        DialogueGraphAsset::from_cooked(&decoded.encode_cooked().unwrap()).unwrap(),
        decoded
    );
}

#[test]
fn live_campaign_choices_transactions_and_command_ack() {
    let graph = compile_dialogue_markdown(SCRIPT).unwrap().asset;
    let mut campaign = CampaignState {
        loyalty: 80,
        gold: 500,
    };
    let mut board = NarrativeBlackboard::new();
    let mut session = DialogueSession::start(graph_ref(), &graph);
    assert!(matches!(
        session
            .step_with_context(&graph, &mut board, &campaign)
            .unwrap(),
        DialogueStepOutcome::Line { .. }
    ));
    let DialogueStepOutcome::Choices { options, .. } = session
        .step_with_context(&graph, &mut board, &campaign)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(options.len(), 2);
    let choice = &options[0].choice_id;
    campaign.gold = 499;
    assert!(matches!(
        session.select_choice_with_context(&graph, choice, &board, &campaign),
        Err(NarrativeStepError::InvalidChoice { .. })
    ));
    campaign.gold += 1;
    session
        .select_choice_with_context(&graph, choice, &board, &campaign)
        .unwrap();
    let before = session.clone();
    assert!(matches!(
        session.step_with_context_and_budget(&graph, &mut board, &campaign, 2),
        Err(NarrativeStepError::WorkBudgetExceeded { .. })
    ));
    assert_eq!(before, session);
    assert!(board.is_empty());
    let DialogueStepOutcome::Command {
        command, sequence, ..
    } = session
        .step_with_context(&graph, &mut board, &campaign)
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(command.id, "start_ambush");
    assert_eq!(command.args["arg0"].as_text(), Some("north_gate"));
    assert_eq!(command.args["troops"].as_int(), Some(800));
    assert_eq!(command.args["silent"].as_bool(), Some(true));
    assert_eq!(command.args["note"].as_text(), Some("甲,乙"));
    assert_eq!(session.ack_command(sequence).unwrap(), command);
    assert!(matches!(
        session
            .step_with_context(&graph, &mut board, &campaign)
            .unwrap(),
        DialogueStepOutcome::Finished { .. }
    ));
    assert_eq!(board.len(), 2);
    assert_eq!(board.get_int("morale"), Some(12));
    assert_eq!(board.get_int("loyalty"), Some(90));
    assert_eq!(campaign.loyalty, 80);
}

#[test]
fn default_entry_clear_fallback_and_boolean_precedence() {
    let graph = compile_dialogue_markdown(
        r#"## 邳
~ set loyalty = 0
~ clear loyalty
~ set title = "都督"
[if: title != "都督" || !false && loyalty >= 80] -> 胜
-> END
## 胜
张辽：善！"#,
    )
    .unwrap()
    .asset;
    assert_eq!(graph.entry_node(), "邳");
    let host = CampaignState {
        loyalty: 80,
        gold: 0,
    };
    let mut board = NarrativeBlackboard::new();
    let mut session = DialogueSession::start(graph_ref(), &graph);
    assert!(
        matches!(session.step_with_context(&graph, &mut board, &&host).unwrap(), DialogueStepOutcome::Line { node_id, .. } if node_id == "胜")
    );
    assert!(!board.contains_key("loyalty"));
    assert_eq!(board.get_text("title"), Some("都督"));
    assert!(matches!(
        session.step(&graph, &mut board).unwrap(),
        DialogueStepOutcome::Finished { .. }
    ));
}

#[test]
fn diagnostics_are_one_based_and_count_unicode_scalars() {
    for (source, line, column) in [
        ("", 1, 1),
        ("  张辽：出击", 1, 3),
        ("## x\n  -> 未知", 2, 6),
        ("## x\n-> END\n## x", 3, 4),
        ("## x\n  [if: 金 >= ] -> x", 2, 13),
        ("## x\n~ set 忠诚 = ", 2, 12),
        ("## x\n* [出击] => y", 2, 8),
        ("## x\r\n  张辽 @bad(id): 错", 2, 6),
        ("## x\n-> x", 2, 1),
        ("---\nentry: missing\n---\n## x\n-> END", 2, 8),
        ("## x\n~ emit f(a=1,a=2)", 2, 14),
        ("## x\n-> END\n张辽：错", 3, 1),
        ("## x\n  <!-- unfinished", 2, 3),
        ("---\nid: foo", 1, 1),
    ] {
        let error = compile_dialogue_markdown(source).unwrap_err();
        assert_eq!(
            (error.line, error.column),
            (line, column),
            "{source:?} {error}"
        );
    }
}

#[test]
fn limits_are_enforced_before_unbounded_descent_or_graph_construction() {
    for body in [
        format!("[if: {}a] -> END", "!".repeat(100_000)),
        format!("[if: {}a] -> END", "(".repeat(100_000)),
        format!("[if: {}a] -> END", "a && ".repeat(MAX_CONDITION_CHILDREN)),
        format!("~ emit f({}a)", "a,".repeat(MAX_COMMAND_ARGS)),
        "* [go] -> END\n".repeat(MAX_NODE_CHOICES + 1),
        format!("张辽: {}", "x".repeat(MAX_STRING_BYTES + 1)),
        "~ set x = 9223372036854775808".into(),
        "~ add x 1\n".repeat(MAX_DIALOGUE_NODES + 1),
    ] {
        assert!(compile_dialogue_markdown(&format!("## x\n{body}")).is_err());
    }
    let error = compile_dialogue_markdown(&"a".repeat(MAX_NARRATIVE_SOURCE_BYTES + 1)).unwrap_err();
    assert!(matches!(
        error.kind,
        DialogueDslErrorKind::SourceTooLarge(_)
    ));
}

#[test]
fn maximum_depth_guard_round_trips_through_authoring() {
    let nested =
        (1..MAX_CONDITION_DEPTH).fold(String::from("a == 5"), |inner, _| format!("a && ({inner})"));
    for expression in [format!("{}a", "!".repeat(MAX_CONDITION_DEPTH - 1)), nested] {
        let source = format!("## x\n* [if: {expression}] [ok] -> END");
        let ron = compile_dialogue_markdown_to_ron(&source).unwrap();
        assert_eq!(
            DialogueGraphSource::from_ron(&ron).unwrap().into_asset(),
            compile_dialogue_markdown(&source).unwrap().asset
        );
    }
}

#[test]
fn glossary_ignores_incomplete_links_and_preserves_repetitions() {
    assert_eq!(
        glossary_terms("[[bad [[兵]] [[]] [[兵]] [[郯]] [[").collect::<Vec<_>>(),
        ["兵", "兵", "郯"]
    );
}

#[cfg(feature = "runtime")]
#[test]
fn restored_runtime_uses_host_for_reconciliation_even_with_a_full_board() {
    use crate::{
        ContentMismatchPolicy, MAX_BLACKBOARD_ENTRIES, NarrativeConfirmedEffects, NarrativeState,
    };
    let old = compile_dialogue_markdown("## start\n* [wait] -> END")
        .unwrap()
        .asset;
    let new =
        compile_dialogue_markdown("## start\n* [wait] -> END\n* [if: gold >= 500] [pay] -> END")
            .unwrap()
            .asset;
    let host = CampaignState {
        loyalty: 0,
        gold: 501,
    };
    let mut state = NarrativeState::new();
    let mut effects = NarrativeConfirmedEffects::default();
    for index in 0..MAX_BLACKBOARD_ENTRIES {
        state.set_blackboard(format!("local{index}"), true).unwrap();
    }
    state.start_dialogue(graph_ref(), &old);
    state.step_dialogue(0, &old, &mut effects, None).unwrap();
    let snapshot = state.capture_snapshot().unwrap();
    state
        .restore_snapshot_with_context(
            &snapshot,
            Some(&new),
            &[],
            ContentMismatchPolicy::ResumeIfNodeExists,
            &host,
        )
        .unwrap();
    state
        .select_dialogue_choice_with_context(&new, "choice2", &host)
        .unwrap();
    assert!(matches!(
        state
            .step_dialogue_with_context(1, &new, &mut effects, None, &host)
            .unwrap(),
        DialogueStepOutcome::Finished { .. }
    ));
    assert_eq!(
        state.capture_snapshot().unwrap().blackboard,
        snapshot.blackboard
    );
    assert!(!state.blackboard().contains_key("gold"));
}

#[test]
fn explicit_end_halts_in_one_operation() {
    let graph = compile_dialogue_markdown("## halt\n-> END").unwrap().asset;
    let mut board = NarrativeBlackboard::new();
    let mut session = DialogueSession::start(graph_ref(), &graph);
    assert!(matches!(
        session.step_with_budget(&graph, &mut board, 1).unwrap(),
        DialogueStepOutcome::Finished { .. }
    ));
}

#[test]
fn oversized_host_arguments_roll_back_the_step() {
    let mut board = NarrativeBlackboard::new();
    struct Host(NarrativeValue);
    impl NarrativeContextView for Host {
        fn get(&self, _: &str) -> Option<Cow<'_, NarrativeValue>> {
            Some(Cow::Borrowed(&self.0))
        }
    }
    let host = Host(NarrativeValue::Text("x".repeat(MAX_STRING_BYTES + 1)));
    let mut nodes = compile_dialogue_markdown("## a\n~ set visited = true\n张辽：{name}")
        .unwrap()
        .asset
        .nodes()
        .to_vec();
    for node in &mut nodes {
        if let Kind::Line { args, .. } = &mut node.kind {
            args.push((
                "name".into(),
                crate::NarrativeArgSource::BlackboardKey("name".into()),
            ));
        }
    }
    let graph = DialogueGraphAsset::new("a", "a", nodes).unwrap();
    let mut session = DialogueSession::start(graph_ref(), &graph);
    assert!(matches!(
        session.step_with_context(&graph, &mut board, &host),
        Err(NarrativeStepError::Blackboard(
            crate::BlackboardError::Validation(NarrativeValidationError::TextTooLong { .. })
        ))
    ));
    assert!(board.is_empty());
    assert_eq!(session.current_node_id(), "a");
}

#[test]
fn leading_bom_is_ignored_after_the_source_byte_limit() {
    for source in [SCRIPT, "## 开场\n张辽：起兵！"] {
        assert_eq!(
            compile_dialogue_markdown(&format!("\u{FEFF}{source}")).unwrap(),
            compile_dialogue_markdown(source).unwrap()
        );
    }
    let source = format!("\u{FEFF}{}", " ".repeat(MAX_NARRATIVE_SOURCE_BYTES));
    assert!(matches!(
        compile_dialogue_markdown(&source).unwrap_err().kind,
        DialogueDslErrorKind::SourceTooLarge(_)
    ));
}

#[test]
fn command_arguments_classify_complete_tokens_before_parsing_integers() {
    let graph = compile_dialogue_markdown("## x\n~ emit send(3rd_cavalry, music=01_battle_theme, -north, 1.5, 10abc, +42, -17, 007, 0, -9223372036854775808)").unwrap().asset;
    let Kind::Command { command, .. } = &graph.node("x").unwrap().kind else {
        panic!()
    };
    for (key, value) in [
        ("arg0", "3rd_cavalry"),
        ("music", "01_battle_theme"),
        ("arg2", "-north"),
        ("arg3", "1.5"),
        ("arg4", "10abc"),
    ] {
        assert_eq!(command.args[key].as_text(), Some(value));
    }
    for (key, value) in [
        ("arg5", 42),
        ("arg6", -17),
        ("arg7", 7),
        ("arg8", 0),
        ("arg9", i64::MIN),
    ] {
        assert_eq!(command.args[key].as_int(), Some(value));
    }
}

#[test]
fn malformed_and_overflowing_numbers_report_the_token_start() {
    for (statement, column) in [
        ("~ set x = 1.5", 11),
        ("~ set x = 10abc", 11),
        ("~ add x -7.2", 9),
        ("[if: x == 1.5] -> END", 11),
        ("[if: x >= 10abc] -> END", 11),
        ("~ emit f(9223372036854775808)", 10),
    ] {
        let error = compile_dialogue_markdown(&format!("## x\n{statement}")).unwrap_err();
        assert_eq!((error.line, error.column), (2, column), "{statement}");
        assert_eq!(error.kind.to_string(), "expected signed 64-bit integer");
    }
}

#[test]
fn html_comment_delimiters_cannot_overlap() {
    for opener in ["<!-->", "<!--->"] {
        let error = compile_dialogue_markdown(&format!("  {opener}\n## x\n-> END")).unwrap_err();
        assert_eq!((error.line, error.column), (1, 3));
        assert_eq!(error.kind.to_string(), "unterminated HTML comment");
    }
    compile_dialogue_markdown("<!---->\n<!-->\n-->\n## x\n-> END").unwrap();
}

#[test]
fn glossary_handles_overlapping_openers_and_validates_aliases() {
    let text = "[[[火攻]]] [[hefei|合肥]] [[ |空]] [[x| ]] [[|城]] [[bad|]] [[ foo | 城 ]] [[ok]]";
    assert_eq!(
        glossary_terms(text).collect::<Vec<_>>(),
        ["火攻", "hefei", "foo", "ok"]
    );
}

#[test]
fn parenthesis_budget_is_independent_of_condition_tree_depth() {
    for depth in 9..=MAX_CONDITION_DEPTH {
        let expr = (1..depth).fold(String::from("ready"), |expr, _| format!("(!({expr}))"));
        compile_dialogue_markdown(&format!("## x\n[if: {expr}] -> END")).unwrap();
    }
    let too_deep = format!(
        "## x\n[if: {}ready] -> END",
        "!".repeat(MAX_CONDITION_DEPTH)
    );
    assert!(matches!(
        compile_dialogue_markdown(&too_deep).unwrap_err().kind,
        DialogueDslErrorKind::Validation(NarrativeValidationError::ConditionTooDeep)
    ));
    let nested = |n| format!("## x\n[if: {}ready{}] -> END", "(".repeat(n), ")".repeat(n));
    compile_dialogue_markdown(&nested(MAX_CONDITION_DEPTH * 4)).unwrap();
    assert!(compile_dialogue_markdown(&nested(MAX_CONDITION_DEPTH * 4 + 1)).is_err());
}

#[test]
fn choice_labels_reject_broken_guards_but_preserve_prose_and_links() {
    let error =
        compile_dialogue_markdown("## x\n* [if gold >= 500] [重金收买] -> bribe\n## bribe\n-> END")
            .unwrap_err();
    assert_eq!((error.line, error.column), (2, 20));
    assert!(error.kind.to_string().contains("[if: condition]"));
    for label in ["[go] now]", "[go]]", "[go [[hefei] now]"] {
        assert!(compile_dialogue_markdown(&format!("## x\n* {label} -> END")).is_err());
    }
    let script = compile_dialogue_markdown(
        "## x\n* [if you insist] -> next\n* [去[[hefei|合肥]]与[[下邳]]] -> END\n## next\n-> END",
    )
    .unwrap();
    assert_eq!(script.texts["x.x.choice1"], "if you insist");
    assert_eq!(script.texts["x.x.choice2"], "去[[hefei|合肥]]与[[下邳]]");
}
