use crate::*;
use fret_core::{
    layout::ViewportMetrics,
    text::{RevealLimit, TextEffect, VisibleCharsMode},
};
fn panel() -> (UiDocument, fret_core::NodeId) {
    let doc = UiDocument::from_fretb(include_bytes!("../fixtures/panel.fretb"), "Panel").unwrap();
    let node = doc.tree().find_by_key(doc.root(), "panel").unwrap();
    (doc, node)
}
fn line(body: DialogueRichContent, motion: DialogueMotion) -> DialoguePresentation {
    DialoguePresentation {
        identity: DialoguePresentationId(1),
        speaker: None,
        body,
        choices: vec![],
        reveal: DialogueReveal::Steps(0),
        motion,
    }
}
#[test]
fn graphemes_joined_slot_and_warm_frame_shaping() {
    use nara_input::*;
    let text = "你好，👩🏽‍🚀！👨‍👩‍👧‍👦🇯🇵❤️é";
    let prompt = ResolvedPrompt {
        revision: BindingRevision::default(),
        family: PromptFamily::Xbox,
        parts: vec![PromptPart::GamepadButton {
            family: PromptFamily::Xbox,
            button: GamepadButton::South,
        }],
        alternatives: vec![],
    };
    let body = PromptCatalog::default()
        .assemble(&prompt, text, "日한aع7")
        .unwrap();
    let (mut doc, node) = panel();
    let mut binding = doc
        .begin_dialogue(node, &line(body, DialogueMotion::None))
        .unwrap();
    assert_eq!(binding.steps(), 15);
    let prepare = |d: &mut UiDocument| {
        d.prepare(ViewportMetrics::new([160., 90.]), 1., 0.)
            .unwrap()
    };
    // Warm the keycap caption as well as the surrounding paragraph.
    binding.update(&mut doc, DialogueReveal::All).unwrap();
    prepare(&mut doc);
    let count = doc.inner.text.shape_count();
    let bounds = doc.tree().bounds(node);
    for n in 0..=15 {
        binding.update(&mut doc, DialogueReveal::Steps(n)).unwrap();
        prepare(&mut doc);
        let s = doc.tree().text_style(node).unwrap();
        assert_eq!(s.reveal, RevealLimit::Chars(n as u32));
        assert_eq!(s.visible_chars_mode, VisibleCharsMode::AfterShaping);
        assert_eq!(doc.tree().bounds(node), bounds);
        assert_eq!(doc.inner.text.shape_count(), count, "step {n}");
    }
}
#[test]
fn independent_press_and_motion_restore() {
    for motion in [
        DialogueMotion::Wave {
            amplitude: 100.,
            frequency: 2.,
            speed: 3.,
        },
        DialogueMotion::Shake {
            amplitude: 2.,
            frequency: f32::NAN,
            speed: f32::INFINITY,
        },
    ] {
        let (mut doc, node) = panel();
        let mut style = doc.tree().text_style(node).cloned().unwrap_or_default();
        style.reveal = match motion {
            DialogueMotion::Wave { .. } => RevealLimit::Ratio(0.5),
            _ => RevealLimit::Chars(2),
        };
        doc.focus_tree()
            .node_mut(node)
            .unwrap()
            .set_text_style(Some(style.clone()))
            .unwrap();
        let mut binding = doc
            .begin_dialogue(
                node,
                &line(DialogueRichContent::plain("中文日本語한글"), motion),
            )
            .unwrap();
        assert!(matches!(
            doc.tree().text_style(node).unwrap().text_effect,
            Some(
                TextEffect::Wave { amplitude: 16., .. }
                    | TextEffect::Shake {
                        speed: 0.,
                        frequency: 0.,
                        ..
                    }
            )
        ));
        doc.set_reduced_motion(true);
        assert_eq!(
            binding.confirm(&mut doc, 5).unwrap(),
            Some(DialogueIntent::RevealAll)
        );
        let s = doc.tree().text_style(node).unwrap();
        assert!(s.text_effect.is_none());
        assert_eq!(s.reveal, RevealLimit::Chars(7));
        assert_eq!(binding.confirm(&mut doc, 5).unwrap(), None);
        assert_eq!(
            binding.confirm(&mut doc, 6).unwrap(),
            Some(DialogueIntent::Advance)
        );
        binding.finish(&mut doc).unwrap();
        assert_eq!(doc.tree().text_style(node), Some(&style));
    }
}

#[test]
fn dialogue_trigger_is_bound_to_enabled_choice_and_live_presentation() {
    let (doc, node) = panel();
    let mut ui = Ui::default();
    let id = ui.mount_overlay(doc);
    let mut doc = ui.document_mut(id).unwrap();
    let mut line = line(DialogueRichContent::plain("Talk"), DialogueMotion::None);
    line.choices.push(DialogueChoiceView {
        choice_id: 8,
        label: DialogueRichContent::plain("Yes"),
        enabled: true,
    });
    let mut binding = doc.begin_dialogue(node, &line).unwrap();
    let root = doc.root();
    let button = doc
        .focus_tree()
        .spawn_child(root, fret_core::NodeKind::Box, Default::default())
        .unwrap();
    let choose = DialogueIntent::SelectChoice { choice_id: 8 };
    for intent in [choose, DialogueIntent::RequestSkip] {
        binding.bind_action(&mut doc, button, intent).unwrap();
        assert!(doc.focus_tree().activate_semantic(root, button));
        let action = doc.drain_actions().pop().unwrap();
        let fret_core::UiAction::Trigger {
            action: trigger, ..
        } = action
        else {
            panic!()
        };
        let event = UiActionEvent {
            ui: id,
            name: doc
                .data()
                .action_interner()
                .resolve(trigger)
                .map(str::to_owned),
            action,
        };
        let command = if intent == choose {
            DialogueCommand::SelectChoice {
                presentation: line.identity,
                choice_id: 8,
            }
        } else {
            DialogueCommand::RequestSkip {
                presentation: line.identity,
            }
        };
        assert_eq!(binding.handle_action(&doc, &line, &event), Some(command));
        line.identity = DialoguePresentationId(2);
        assert_eq!(binding.handle_action(&doc, &line, &event), None);
        line.identity = DialoguePresentationId(1);
        line.choices[0].enabled = false;
        assert_eq!(
            binding.handle_action(&doc, &line, &event),
            (intent != choose).then_some(command)
        );
        line.choices[0].enabled = true;
        binding.bind_action(&mut doc, button, intent).unwrap();
        assert_eq!(binding.handle_action(&doc, &line, &event), None);
    }
}
