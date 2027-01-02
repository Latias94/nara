use nara_content::loc::{LocEntry, LocaleId, Localization, LocalizationCatalog};
use nara_core::source::AssetProductRef;
use nara_narrative::*;
use nara_ui::{
    DialoguePresentation,
    core::text::{RevealLimit, VisibleCharsMode},
    *,
};

const LINE: &str = "启航👩🏽‍🚀家👨‍👩‍👧‍👦！";

fn story() -> (DialogueGraphAsset, Localization) {
    let node = |id: &str, kind| DialogueNode {
        id: id.into(),
        kind,
    };
    let option = |id: &str, next: &str| DialogueChoiceOption {
        choice_id: id.into(),
        text_key: id.into(),
        args: vec![],
        plural_count: None,
        condition: None,
        next: next.into(),
    };
    let graph = DialogueGraphAsset::new(
        "launch",
        "intro",
        vec![
            node(
                "intro",
                DialogueNodeKind::Line {
                    speaker_key: Some("pilot".into()),
                    text_key: "greeting".into(),
                    args: vec![],
                    plural_count: None,
                    next: "route".into(),
                },
            ),
            node(
                "route",
                DialogueNodeKind::Choice {
                    prompt_key: Some("where".into()),
                    prompt_args: vec![],
                    prompt_plural_count: None,
                    options: vec![option("wait", "end"), option("fly", "engine")],
                },
            ),
            node(
                "engine",
                DialogueNodeKind::Command {
                    command: NarrativeCommand::new("ignite"),
                    next: "end".into(),
                },
            ),
            node("end", DialogueNodeKind::End),
        ],
    )
    .unwrap();
    let locale = LocaleId::parse("zh").unwrap();
    let mut loc = Localization::new(locale.clone(), locale.clone());
    let entries = [
        ("pilot", "领航员"),
        ("greeting", LINE),
        ("where", "去哪？"),
        ("fly", "出发"),
        ("wait", "等待"),
    ]
    .into_iter()
    .map(|(key, text)| (key.to_owned(), LocEntry::Text(text.into())))
    .collect();
    loc.register_catalog(LocalizationCatalog::new(locale, vec![], entries).unwrap());
    (graph, loc)
}

// Stable game IDs survive localization and presentation order changes.
const ROUTES: [(u64, &str); 2] = [(17, "wait"), (43, "fly")];
fn present(
    loc: &Localization,
    outcome: &DialogueStepOutcome,
    motion: DialogueMotion,
) -> DialoguePresentation {
    let formatted = format_dialogue_outcome(loc, outcome, &NarrativeBoolFormat::Literal)
        .unwrap()
        .unwrap();
    let (id, speaker, text, choices) = match formatted {
        FormattedDialogueOutput::Line { speaker, text, .. } => (1, speaker, text, vec![]),
        FormattedDialogueOutput::Choices {
            prompt, options, ..
        } => (
            2,
            None,
            prompt.unwrap(),
            options
                .into_iter()
                .rev()
                .map(|o| DialogueChoiceView {
                    choice_id: ROUTES
                        .iter()
                        .find(|(_, key)| *key == o.choice_id)
                        .unwrap()
                        .0,
                    label: DialogueRichContent::plain(&o.text),
                    enabled: true,
                })
                .collect(),
        ),
    };
    DialoguePresentation {
        identity: DialoguePresentationId(id),
        speaker,
        body: DialogueRichContent::plain(&text),
        choices,
        reveal: DialogueReveal::Steps(0),
        motion,
    }
}

#[test]
fn reveal_and_choice_compose_with_localization_and_command_restore() {
    let (graph, loc) = story();
    let mut state = NarrativeState::new();
    let mut effects = NarrativeConfirmedEffects::new();
    let asset = AssetProductRef::primary("01950000-0000-7000-8000-000000000901".parse().unwrap());
    state.start_dialogue(asset, &graph);
    let line = state.step_dialogue(1, &graph, &mut effects, None).unwrap();
    let before = state.capture_snapshot().unwrap();
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let node = doc.tree().find_by_key(doc.root(), "panel").unwrap();
    let view = present(
        &loc,
        &line,
        DialogueMotion::Wave {
            amplitude: 2.,
            frequency: 1.,
            speed: 1.,
        },
    );
    assert_eq!(view.speaker.as_deref(), Some("领航员"));
    assert_eq!(view.body.accessible_text(), LINE);
    let mut binding = doc.begin_dialogue(node, &view).unwrap();
    assert_eq!(binding.steps(), 6);
    for step in 0..6 {
        binding
            .update(&mut doc, DialogueReveal::Steps(step))
            .unwrap();
        doc.prepare(
            nara_ui::core::layout::ViewportMetrics::new([320., 180.]),
            1.,
            0.,
        )
        .unwrap();
        let style = doc.tree().text_style(node).unwrap();
        assert_eq!(style.visible_chars_mode, VisibleCharsMode::AfterShaping);
        assert_eq!(style.reveal, RevealLimit::Chars(step as u32));
        assert_eq!(
            binding.visible_steps() as f32 / binding.steps() as f32,
            step as f32 / 6.
        );
        assert!(style.text_effect.is_some());
    }
    doc.set_reduced_motion(true);
    assert_eq!(
        binding.confirm(&mut doc, 10).unwrap(),
        Some(DialogueIntent::RevealAll)
    );
    assert_eq!(binding.visible_steps(), 6);
    assert!(doc.tree().text_style(node).unwrap().text_effect.is_none());
    assert_eq!(binding.confirm(&mut doc, 10).unwrap(), None);
    assert_eq!(state.capture_snapshot().unwrap(), before);
    assert_eq!(
        binding.confirm(&mut doc, 11).unwrap(),
        Some(DialogueIntent::Advance)
    );
    binding.finish(&mut doc).unwrap();
    let choices = state.step_dialogue(2, &graph, &mut effects, None).unwrap();
    let menu = present(
        &loc,
        &choices,
        DialogueMotion::Shake {
            amplitude: 3.,
            frequency: 2.,
            speed: 1.,
        },
    );
    doc.set_reduced_motion(false);
    let mut binding = doc.begin_dialogue(node, &menu).unwrap();
    assert!(doc.tree().text_style(node).unwrap().text_effect.is_some());
    doc.set_reduced_motion(true);
    binding.update(&mut doc, DialogueReveal::All).unwrap();
    assert!(doc.tree().text_style(node).unwrap().text_effect.is_none());
    let selected = menu
        .choices
        .iter()
        .find(|c| c.enabled && c.choice_id == 43)
        .unwrap();
    assert_eq!(selected.label.accessible_text(), "出发");
    assert_eq!(binding.select_choice(&menu, 42), None);
    assert_eq!(binding.select_choice(&view, 43), None);
    assert_eq!(
        binding.request_skip(&menu),
        Some(DialogueCommand::RequestSkip {
            presentation: menu.identity,
        })
    );
    assert_eq!(binding.request_skip(&view), None);
    let command = binding.select_choice(&menu, selected.choice_id).unwrap();
    assert_eq!(
        command,
        DialogueCommand::SelectChoice {
            presentation: menu.identity,
            choice_id: 43,
        }
    );
    if let DialogueCommand::SelectChoice { choice_id, .. } = command {
        let (_, key) = ROUTES.iter().find(|(id, _)| *id == choice_id).unwrap();
        state.select_dialogue_choice(&graph, key).unwrap();
    }
    let DialogueStepOutcome::Command { sequence, .. } =
        state.step_dialogue(3, &graph, &mut effects, None).unwrap()
    else {
        panic!("expected ignition")
    };
    assert_eq!(
        state.ack_dialogue_command(sequence).unwrap(),
        NarrativeCommand::new("ignite")
    );
    assert_eq!(effects.confirm_through(3).len(), 1);
    let saved = state.capture_snapshot().unwrap();
    let mut restored = NarrativeState::new();
    restored
        .restore_snapshot(&saved, Some(&graph), &[], ContentMismatchPolicy::Error)
        .unwrap();
    let mut fresh = NarrativeConfirmedEffects::new();
    assert!(matches!(
        restored.step_dialogue(4, &graph, &mut fresh, None).unwrap(),
        DialogueStepOutcome::Finished { .. }
    ));
    assert!(fresh.confirm_through(4).is_empty());
}
