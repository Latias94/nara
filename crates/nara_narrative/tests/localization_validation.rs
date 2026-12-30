#![cfg(feature = "localization")]

use std::collections::{BTreeMap, BTreeSet};

use nara_content::loc::{
    LocArg, LocEntry, LocaleId, Localization, LocalizationCatalog, PluralCategory,
};
use nara_core::{AssetId, source::AssetProductRef};
use nara_narrative::{
    BOOL_FALSE_TEXT, BOOL_TRUE_TEXT, DialogueChoiceOption, DialogueGraphAsset, DialogueNode,
    DialogueNodeKind, DialogueSession, FormattedDialogueOutput, NarrativeArgSource,
    NarrativeBlackboard, NarrativeBoolFormat, NarrativeLocIssueKind, NarrativeValue,
    QuestCatalogAsset, QuestDef, QuestObjectiveDef, QuestStageDef, format_dialogue_outcome,
    narrative_value_to_loc_arg, validate_dialogue_localization,
    validate_dialogue_localization_with_options, validate_quest_localization,
    validate_quest_localization_with_options,
};

fn locale(tag: &str) -> LocaleId {
    LocaleId::parse(tag).unwrap()
}

fn catalog(tag: &str, fallbacks: &[&str], entries: &[(&str, LocEntry)]) -> LocalizationCatalog {
    LocalizationCatalog::new(
        locale(tag),
        fallbacks.iter().map(|t| locale(t)).collect(),
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    )
    .unwrap()
}

fn asset_ref() -> AssetProductRef {
    let id: AssetId = "01950000-0000-7000-8000-000000000901".parse().unwrap();
    AssetProductRef::primary(id)
}

#[test]
fn strict_dialogue_formatting_tracks_fallback_and_signature_revisions() {
    let mut loc = Localization::new(locale("fr-CA"), locale("en"));
    loc.register_catalog(catalog(
        "en",
        &[],
        &[
            ("speaker", LocEntry::Text("Pilot".into())),
            ("line", LocEntry::Text("Hello {name}".into())),
        ],
    ));
    let line = nara_narrative::DialogueStepOutcome::Line {
        node_id: "intro".into(),
        speaker_key: Some("speaker".into()),
        text_key: "line".into(),
        resolved_args: BTreeMap::from([("name".into(), NarrativeValue::Text("Ada".into()))]),
        plural_count: None,
    };
    let render =
        |loc: &Localization| format_dialogue_outcome(loc, &line, &NarrativeBoolFormat::Literal);
    let original = render(&loc).unwrap();
    assert!(
        matches!(&original, Some(FormattedDialogueOutput::Line {text, ..}) if text == "Hello Ada")
    );
    loc.register_catalog(catalog(
        "fr",
        &[],
        &[("line", LocEntry::Text("Bonjour {other}".into()))],
    ));
    let expected_error = loc
        .validate_template_call("line", &[("name", LocArg::Str("Ada"))], None)
        .unwrap_err();
    assert_eq!(
        render(&loc),
        Err(nara_narrative::NarrativeLocError::Template(expected_error))
    );
    loc.register_catalog(catalog(
        "fr",
        &[],
        &[("line", LocEntry::Text("Bonjour {name}".into()))],
    ));
    assert!(
        matches!(render(&loc).unwrap(), Some(FormattedDialogueOutput::Line { speaker: Some(speaker), text, .. }) if speaker == "Pilot" && text == "Bonjour Ada")
    );
    assert!(loc.unload_locale(&locale("fr")));
    assert_eq!(render(&loc).unwrap(), original);
}

#[test]
fn catches_placeholder_mismatches_even_with_100_percent_key_coverage() {
    let graph = DialogueGraphAsset::new(
        "loc.test",
        "line_1",
        vec![
            DialogueNode {
                id: "line_1".into(),
                kind: DialogueNodeKind::Line {
                    speaker_key: Some("speaker.ai".into()),
                    text_key: "dlg.status".into(),
                    args: vec![
                        ("actor".into(), NarrativeArgSource::Literal("Ada".into())),
                        (
                            "online".into(),
                            NarrativeArgSource::Literal(NarrativeValue::Bool(true)),
                        ),
                    ],
                    plural_count: Some(NarrativeArgSource::Literal(NarrativeValue::Int(2))),
                    next: "choice_1".into(),
                },
            },
            DialogueNode {
                id: "choice_1".into(),
                kind: DialogueNodeKind::Choice {
                    prompt_key: Some("dlg.prompt".into()),
                    prompt_args: vec![],
                    prompt_plural_count: None,
                    options: vec![DialogueChoiceOption {
                        choice_id: "opt_a".into(),
                        text_key: "dlg.opt_a".into(),
                        args: vec![(
                            "wrong_arg".into(),
                            NarrativeArgSource::Literal(1_i64.into()),
                        )],
                        plural_count: None,
                        condition: None,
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

    // 100% key coverage: EVERY key exists in the catalog, YET placeholders mismatch!
    let mismatched_catalog = catalog(
        "en",
        &[],
        &[
            ("speaker.ai", LocEntry::Text("CORE-9".into())),
            (
                "dlg.status",
                LocEntry::Plural(BTreeMap::from([
                    (
                        PluralCategory::One,
                        "{actor} online={online}, {count} cell".into(),
                    ),
                    (
                        PluralCategory::Other,
                        "{actor} online={online}, {count} cells ({sector})".into(),
                    ),
                ])),
            ),
            ("dlg.prompt", LocEntry::Text("Choose an action".into())),
            ("dlg.opt_a", LocEntry::Text("Use key {expected_arg}".into())),
        ],
    );

    let report = validate_dialogue_localization(&graph, &mismatched_catalog);
    assert!(!report.is_ok());
    assert_eq!(report.diagnostics.len(), 2);

    // 1) dlg.status missing `{sector}` in PluralCategory::Other.
    assert!(report.diagnostics.iter().any(|diag| {
        diag.owner == "dialogue:loc.test/node:line_1/text"
            && matches!(
                &diag.kind,
                NarrativeLocIssueKind::PlaceholderMismatch {
                    key,
                    category: Some(PluralCategory::Other),
                    missing,
                    ..
                } if key == "dlg.status" && missing == &BTreeSet::from(["sector".to_owned()])
            )
    }));

    // 2) dlg.opt_a missing `{expected_arg}` AND unexpected `{wrong_arg}`.
    assert!(report.diagnostics.iter().any(|diag| {
        diag.owner == "dialogue:loc.test/node:choice_1/choice:opt_a"
            && matches!(
                &diag.kind,
                NarrativeLocIssueKind::PlaceholderMismatch {
                    key,
                    category: None,
                    missing,
                    unexpected,
                    ..
                } if key == "dlg.opt_a"
                    && missing == &BTreeSet::from(["expected_arg".to_owned()])
                    && unexpected == &BTreeSet::from(["wrong_arg".to_owned()])
            )
    }));
}

#[test]
fn validates_bool_mapping_plurals_missing_keys_and_quest_catalog_entries() {
    assert_eq!(
        narrative_value_to_loc_arg(&NarrativeValue::Bool(true)),
        LocArg::Str(BOOL_TRUE_TEXT)
    );
    assert_eq!(
        narrative_value_to_loc_arg(&NarrativeValue::Bool(false)),
        LocArg::Str(BOOL_FALSE_TEXT)
    );

    let graph = DialogueGraphAsset::new(
        "loc.ok",
        "line_1",
        vec![
            DialogueNode {
                id: "line_1".into(),
                kind: DialogueNodeKind::Line {
                    speaker_key: Some("speaker.ai".into()),
                    text_key: "dlg.flag_line".into(),
                    args: vec![(
                        "armed".into(),
                        NarrativeArgSource::BlackboardKey("reactor_armed".into()),
                    )],
                    plural_count: Some(NarrativeArgSource::BlackboardKey("cells".into())),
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

    let en = catalog(
        "en",
        &[],
        &[
            ("speaker.ai", LocEntry::Text("AI".into())),
            (
                "dlg.flag_line",
                LocEntry::Plural(BTreeMap::from([
                    (PluralCategory::One, "Armed={armed}, 1 cell".into()),
                    (PluralCategory::Other, "Armed={armed}, {count} cells".into()),
                ])),
            ),
            ("bool.yes", LocEntry::Text("YES".into())),
            ("bool.no", LocEntry::Text("NO".into())),
        ],
    );

    let mut loc = Localization::new(locale("en"), locale("en"));
    loc.register_catalog(en.clone());

    assert!(validate_dialogue_localization(&graph, &en).is_ok());

    let localized_bools = NarrativeBoolFormat::LocalizedKeys {
        true_key: "bool.yes".into(),
        false_key: "bool.no".into(),
    };
    assert!(validate_dialogue_localization_with_options(&graph, &loc, &localized_bools).is_ok());

    // Invalid localized bool key is reported clearly.
    let bad_bools = NarrativeBoolFormat::LocalizedKeys {
        true_key: "bool.missing".into(),
        false_key: "bool.no".into(),
    };
    let bad_report = validate_dialogue_localization_with_options(&graph, &loc, &bad_bools);
    assert!(!bad_report.is_ok());
    assert!(
        bad_report
            .diagnostics
            .iter()
            .any(|d| matches!(d.kind, NarrativeLocIssueKind::InvalidBoolKey { .. }))
    );

    // Runtime formatting renders both Literal ("true"/"false") and LocalizedKeys ("YES"/"NO")!
    let mut bb = NarrativeBlackboard::new();
    bb.set("reactor_armed", true).unwrap();
    bb.set("cells", 4_i64).unwrap();
    let mut session = DialogueSession::start(asset_ref(), &graph);
    let outcome = session.step(&graph, &mut bb).unwrap();

    assert_eq!(
        format_dialogue_outcome(&loc, &outcome, &NarrativeBoolFormat::Literal).unwrap(),
        Some(FormattedDialogueOutput::Line {
            node_id: "line_1".into(),
            speaker: Some("AI".into()),
            text: "Armed=true, 4 cells".into(),
        })
    );
    assert_eq!(
        format_dialogue_outcome(&loc, &outcome, &localized_bools).unwrap(),
        Some(FormattedDialogueOutput::Line {
            node_id: "line_1".into(),
            speaker: Some("AI".into()),
            text: "Armed=YES, 4 cells".into(),
        })
    );

    // Quest localization catches missing key AND missing plural count on plural objective key.
    let quests = QuestCatalogAsset::new(
        "loc.quests",
        vec![QuestDef {
            quest_id: "q_cells".into(),
            title_key: "q.title".into(),
            description_key: "q.desc.missing".into(),
            prerequisites: vec![],
            auto_start: false,
            start_condition: None,
            stages: vec![QuestStageDef {
                stage_id: "s1".into(),
                title_key: "q.s1".into(),
                objectives: vec![QuestObjectiveDef {
                    objective_id: "o1".into(),
                    description_key: "q.obj.plural".into(),
                    target_count: 3,
                    progress_key: None,
                    args: vec![],
                    plural_count: None, // missing plural count for a Plural entry!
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
    .unwrap();

    let quest_loc = catalog(
        "en",
        &[],
        &[
            ("q.title", LocEntry::Text("Power Up".into())),
            ("q.s1", LocEntry::Text("Stage 1".into())),
            (
                "q.obj.plural",
                LocEntry::Plural(BTreeMap::from([
                    (PluralCategory::One, "Collect {count} cell".into()),
                    (PluralCategory::Other, "Collect {count} cells".into()),
                ])),
            ),
        ],
    );
    let q_report = validate_quest_localization(&quests, &quest_loc);
    assert!(!q_report.is_ok());
    assert!(q_report.diagnostics.iter().any(|d| matches!(
        &d.kind,
        NarrativeLocIssueKind::MissingKey { key, .. } if key == "q.desc.missing"
    )));
    assert!(q_report.diagnostics.iter().any(|d| matches!(
        &d.kind,
        NarrativeLocIssueKind::MissingPluralCount { key, .. } if key == "q.obj.plural"
    )));

    // Russian `Few` plural form placeholder mismatch is caught even when `One` and `Other` match.
    let ru = catalog(
        "ru",
        &[],
        &[
            ("speaker.ai", LocEntry::Text("ИИ".into())),
            (
                "dlg.flag_line",
                LocEntry::Plural(BTreeMap::from([
                    (PluralCategory::One, "Флаг={armed}, {count} ячейка".into()),
                    (
                        PluralCategory::Few,
                        "Флаг={armed}, {count} ячейки ({missing_var})".into(),
                    ),
                    (PluralCategory::Other, "Флаг={armed}, {count} ячеек".into()),
                ])),
            ),
        ],
    );
    let ru_report = validate_dialogue_localization(&graph, &ru);
    assert!(!ru_report.is_ok());
    assert!(ru_report.diagnostics.iter().any(|d| matches!(
        &d.kind,
        NarrativeLocIssueKind::PlaceholderMismatch {
            category: Some(PluralCategory::Few),
            missing,
            ..
        } if missing == &BTreeSet::from(["missing_var".to_owned()])
    )));
}

#[test]
fn localized_bool_keys_validate_both_independently_and_preserve_reported_locale() {
    let graph = DialogueGraphAsset::new(
        "loc.bools",
        "line_1",
        vec![
            DialogueNode {
                id: "line_1".into(),
                kind: DialogueNodeKind::Line {
                    speaker_key: None,
                    text_key: "dlg.flag".into(),
                    args: vec![(
                        "armed".into(),
                        NarrativeArgSource::Literal(NarrativeValue::Bool(true)),
                    )],
                    plural_count: None,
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
        "loc.bools.quests",
        vec![QuestDef {
            quest_id: "q1".into(),
            title_key: "q.title".into(),
            description_key: "q.desc".into(),
            prerequisites: vec![],
            auto_start: false,
            start_condition: None,
            stages: vec![QuestStageDef {
                stage_id: "s1".into(),
                title_key: "q.s1".into(),
                objectives: vec![QuestObjectiveDef {
                    objective_id: "o1".into(),
                    description_key: "q.o1".into(),
                    target_count: 1,
                    progress_key: None,
                    args: vec![(
                        "armed".into(),
                        NarrativeArgSource::Literal(NarrativeValue::Bool(false)),
                    )],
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
        }],
    )
    .unwrap();

    // Active locale `fr` falls back to `en`.
    // `bool.true_broken` lives in `en` with an unexpected placeholder `{oops}` (reported locale: `en`).
    // `bool.false_missing` is missing from both `fr` and `en` (reported locale: `fr`).
    let en = catalog(
        "en",
        &[],
        &[
            ("dlg.flag", LocEntry::Text("Flag={armed}".into())),
            ("q.title", LocEntry::Text("Title".into())),
            ("q.desc", LocEntry::Text("Desc".into())),
            ("q.s1", LocEntry::Text("Stage".into())),
            ("q.o1", LocEntry::Text("Obj={armed}".into())),
            ("bool.true_broken", LocEntry::Text("YES {oops}".into())),
        ],
    );
    let fr = catalog("fr", &["en"], &[]);

    let mut loc = Localization::new(locale("fr"), locale("en"));
    loc.register_catalog(en);
    loc.register_catalog(fr);

    let bad_format = NarrativeBoolFormat::LocalizedKeys {
        true_key: "bool.true_broken".into(),
        false_key: "bool.false_missing".into(),
    };

    for report in [
        validate_dialogue_localization_with_options(&graph, &loc, &bad_format),
        validate_quest_localization_with_options(&quests, &loc, &bad_format),
    ] {
        assert_eq!(report.diagnostics.len(), 2);
        assert!(report.diagnostics.iter().any(|d| {
            d.owner == "bool_format/true_key"
                && matches!(
                    &d.kind,
                    NarrativeLocIssueKind::InvalidBoolKey {
                        locale: reported,
                        key,
                        ..
                    } if reported == &locale("en") && key == "bool.true_broken"
                )
        }));
        assert!(report.diagnostics.iter().any(|d| {
            d.owner == "bool_format/false_key"
                && matches!(
                    &d.kind,
                    NarrativeLocIssueKind::InvalidBoolKey {
                        locale: reported,
                        key,
                        ..
                    } if reported == &locale("fr") && key == "bool.false_missing"
                )
        }));
    }
}
