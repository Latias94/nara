use std::sync::Arc;

use fret_core::{
    ChangeSource, EditMode, EditPhase, InputEvent, KeyCode, KeyStroke, NavDirection, PointerButton,
    PointerId, Utf16Range, text::Blob,
};
use fret_data::{BlueprintError, UiAction, UiValue};
use nara_ui::{UiDocument, parse_blueprint};

#[path = "../support/document.rs"]
mod support;
use support::{CALLSIGN_FONT, SOURCE, blueprint, center, metrics};

fn press(key: KeyCode) -> InputEvent {
    InputEvent::KeyDown {
        stroke: KeyStroke::logical(key, Default::default()),
        repeat: false,
    }
}

#[test]
fn unclaimed_secondary_click_keeps_mouse_hover() -> Result<(), BlueprintError> {
    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let panel = document.tree().children(document.root())[0];
    let button = document.tree().children(panel)[2];
    let point = center(&document, button);
    let id = PointerId::Mouse;
    document.dispatch(InputEvent::PointerMove {
        id,
        point,
        delta: [8.0, 0.0],
    });
    assert!(
        document
            .tree()
            .pseudo_state(button)
            .contains(fret_core::PseudoState::HOVERED)
    );
    assert!(
        !document
            .dispatch(InputEvent::PointerDown {
                id,
                point,
                button: PointerButton::Secondary,
            })
            .consumed
    );
    assert!(
        document
            .tree()
            .pseudo_state(button)
            .contains(fret_core::PseudoState::HOVERED)
    );
    Ok(())
}

#[test]
fn patch_retains_caret_and_preedit_and_rolls_back_an_invalid_blueprint()
-> Result<(), BlueprintError> {
    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.register_font(Blob::new(Arc::new(CALLSIGN_FONT)));
    let path = document.data_mut().path("callsign");
    assert!(document.data_mut().set(path, UiValue::Str("Beacon".into())));
    document.prepare(metrics(), 1.0, 0.0)?;

    let input = document.dispatch(press(KeyCode::Tab)).target.unwrap();
    assert_eq!(document.tree().key(input), Some("callsign"));
    assert!(
        document
            .dispatch(press(KeyCode::Arrow(NavDirection::Left)))
            .consumed
    );
    assert_eq!(
        document.tree().selected_range_utf16(input),
        Some(Utf16Range::new(5, 5))
    );
    assert!(
        document
            .dispatch(InputEvent::ImePreedit {
                text: "中继".into(),
                selection_utf16: Some(Utf16Range::new(1, 1)),
            })
            .consumed
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    let ime = document.ime_query().unwrap();
    assert_eq!(ime.marked_range_utf16, Some(Utf16Range::new(5, 7)));
    assert!(ime.cursor_area.width > 0.0);
    assert_eq!(
        document.tree().selected_range_utf16(input),
        Some(Utf16Range::new(6, 6))
    );
    let initial = document.draw_list().cache_key();

    let changed = SOURCE.replace("Relay", "Flight controls");
    document.patch(blueprint(&changed)?)?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let current = document.draw_list().cache_key();
    assert_ne!(current, initial);
    assert_eq!(document.tree().focused(), Some(input));
    assert_eq!(document.ime_query(), Some(ime.clone()));
    assert_eq!(
        document.tree().selected_range_utf16(input),
        Some(Utf16Range::new(6, 6))
    );

    assert!(
        document
            .patch(parse_blueprint(
                "@fret(1)\nexport component Wrong() { frame }"
            )?)
            .is_err()
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    assert_eq!(document.draw_list().cache_key(), current);
    assert_eq!(document.ime_query(), Some(ime));
    assert_eq!(
        document.tree().selected_range_utf16(input),
        Some(Utf16Range::new(6, 6))
    );

    assert!(
        document
            .dispatch(InputEvent::TextCommit("航路".into()))
            .consumed
    );
    assert!(matches!(
        document.drain_actions().as_slice(),
        [UiAction::SetPath {
            source,
            path: edited_path,
            mode: EditMode::Absolute(UiValue::Str(value)),
            phase: EditPhase::Commit,
            source_kind: ChangeSource::Keyboard,
            ..
        }] if *source == input && *edited_path == path && value.as_ref() == "Beaco航路n"
    ));
    assert_eq!(
        document.data().get(path),
        Some(&UiValue::Str("Beacon".into()))
    );
    Ok(())
}

#[cfg(feature = "a11y")]
#[test]
fn accesskit_projects_and_activates_a_base_button() -> Result<(), BlueprintError> {
    use fret_a11y::{
        Accessibility, GraftTarget,
        accesskit::{Action, ActionRequest, Role, TreeId},
    };

    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let button = document
        .tree()
        .find_by_key(document.root(), "pulse")
        .unwrap();
    let mut accessibility = Accessibility::default();
    accessibility.set_active(true);
    let updates = document.accessibility_updates(
        &mut accessibility,
        GraftTarget {
            tree_id: TreeId::ROOT,
            scale: 1.0,
        },
    );
    let target = accessibility.published_id(button).unwrap();
    assert!(
        updates
            .iter()
            .flat_map(|update| &update.nodes)
            .any(|(id, node)| *id == target && node.role() == Role::Button)
    );
    assert!(document.accessibility_action(
        &accessibility,
        ActionRequest {
            action: Action::Click,
            target_tree: TreeId::ROOT,
            target_node: target,
            data: None,
        }
    ));
    assert!(
        matches!(document.drain_actions().as_slice(), [UiAction::Trigger { source, action, .. }]
        if *source == button && document.data().action_interner().resolve(*action) == Some("hud.pulse"))
    );
    Ok(())
}

#[test]
fn patch_leaves_live_nodes_in_place_when_control_settlement_fails() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

export component Hud() {
    button(key: "previous", label: "Previous")
}"#;
    let candidate = parse_blueprint(
        r#"@fret(1)

extern readonly rows: List<Int>

export component Hud() {
    row {
        split_pane &divider {
            frame as part first
            frame as part handle
            frame as part second
        }
        frame(key: "candidate")
        if (&divider.value == 0.5) {
            for group in [0] key group {
                for row in rows key row @bounded(max: 1) { text(f"{row}") }
            }
        }
    }
}"#,
    )?;

    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let rows = document.data_mut().path("rows");
    assert!(
        document
            .data_mut()
            .set(rows, vec![1_i64.into(), 2_i64.into()].into())
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    let previous = document
        .tree()
        .find_by_key(document.root(), "previous")
        .unwrap();
    document.set_focus(Some(previous));
    let error = document.patch(candidate).unwrap_err();
    assert!(error.to_string().contains("@bounded maximum"), "{error}");
    assert_eq!(
        document.tree().find_by_key(document.root(), "previous"),
        Some(previous)
    );
    assert_eq!(document.tree().focused(), Some(previous));
    assert!(
        document
            .tree()
            .find_by_key(document.root(), "candidate")
            .is_none()
    );
    Ok(())
}

#[test]
fn queued_actions_survive_control_output_settlement_failure() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

extern readonly show: Bool?
extern readonly rows: List<Int>

action pulse() = "hud.pulse"

export component Hud() {
    row {
        button(key: "pulse", w: 80px, h: 30px) {
            on click => emit pulse()
        }
        if (show == true) {
            split_pane &divider {
                frame as part first
                frame as part handle
                frame as part second
            }
            if (&divider.value == 0.5) {
                for group in [0] key group {
                    for row in rows key row @bounded(max: 1) { text(f"{row}") }
                }
            }
        }
    }
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let rows = document.data_mut().path("rows");
    assert!(
        document
            .data_mut()
            .set(rows, vec![1_i64.into(), 2_i64.into()].into())
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    let root = document.root();
    let button = document.tree().find_by_key(root, "pulse").unwrap();
    document.set_focus(Some(button));
    document.dispatch(press(KeyCode::Enter));
    let show = document.data_mut().path("show");
    assert!(document.data_mut().set(show, UiValue::Bool(true)));
    let error = document.publish_actions().unwrap_err();
    assert!(error.to_string().contains("@bounded maximum"), "{error}");
    assert!(document.data_mut().set(show, UiValue::Bool(false)));
    assert!(
        matches!(document.drain_actions().as_slice(), [UiAction::Trigger { source, .. }] if *source == button)
    );
    assert!(document.drain_actions().is_empty());
    Ok(())
}

#[test]
fn prepare_advances_running_motion_and_keeps_the_finished_list() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

keyframes pulse {
    from { opacity: 0.25 }
    to { opacity: 1 }
}

skin PulseSkin {
    @animation(track: "pulse", frames: pulse, duration: 1s, curve: .linear)
}

export component Hud() {
    frame(skin: PulseSkin, w: 64px, h: 24px, bg: #334455)
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let initial = document.draw_list().cache_key();
    assert!(document.tree().has_active_animations());
    document.prepare(metrics(), 1.0, 0.5)?;
    assert_ne!(document.draw_list().cache_key(), initial);
    document.prepare(metrics(), 1.0, 0.5)?;
    assert!(!document.tree().has_active_animations());
    let finished = document.draw_list().cache_key();
    document.prepare(metrics(), 1.0, 0.5)?;
    assert_eq!(document.draw_list().cache_key(), finished);
    Ok(())
}
