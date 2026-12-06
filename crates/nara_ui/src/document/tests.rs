use fret_core::{
    ChangeSource, EditMode, EditPhase, HapticKind, KeyCode, KeyStroke, NavDirection, Utf16Range,
};
use fret_data::{UiValue, parse_blueprint};
#[cfg(feature = "wgpu")]
use fret_render::DrawCmd;

use super::*;

const CALLSIGN_FONT: &[u8] =
    include_bytes!("../../../../reference-game/assets/fonts/NotoSansSC-Callsign.otf");
const SOURCE: &str = r#"
@fret(1)
extern callsign: String?
action pulse() = "hud.pulse"

style (button:hover) { bg: #334455 }

template Hud {
    box {
        key: "panel"
        width: 200px
        height: 120px
        flex-direction: "column"
        text("Relay") { key: "title"; width: 160px; height: 26px }
        text_input { key: "callsign"; width: 140px; height: 34px; value <=> callsign }
        button @cue(click, "audio/click.wav", haptic: "light") {
            key: "pulse"
            width: 120px
            height: 34px
            label: "Pulse"
            on click => emit pulse()
        }
    }
}
"#;

fn metrics() -> ViewportMetrics {
    ViewportMetrics::new([360.0, 240.0])
}

fn press(key: KeyCode) -> InputEvent {
    InputEvent::KeyDown {
        stroke: KeyStroke::logical(key, Default::default()),
        repeat: false,
    }
}

fn center(document: &UiDocument, node: NodeId) -> [f32; 2] {
    let bounds = document.tree().bounds(node).unwrap();
    [
        bounds.x + bounds.width * 0.5,
        bounds.y + bounds.height * 0.5,
    ]
}

#[test]
fn unclaimed_secondary_click_keeps_mouse_hover() -> Result<(), BlueprintError> {
    let mut document = UiDocument::new(parse_blueprint(SOURCE)?, "Hud")?;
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
fn concurrent_transfers_keep_ownership_until_each_pointer_releases() -> Result<(), BlueprintError> {
    use fret_core::input::{DragKindId, DragPayload};

    let source = r#"@fret(1)
template Hud {
    box {
        gap: 16px
        button { key: "first"; label: "First"; width: 100px; height: 44px }
        button { key: "second"; label: "Second"; width: 100px; height: 44px }
    }
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let pointers = [PointerId::Mouse, PointerId::Touch(2)];
    let mut points = [[0.0; 2]; 2];
    for (index, (id, key)) in pointers.into_iter().zip(["first", "second"]).enumerate() {
        let node = document.tree.find_by_key(document.root(), key).unwrap();
        document
            .tree
            .set_drag_source(node, Some(DragPayload::new(DragKindId(1), index as u64)));
        let point = center(&document, node);
        document.dispatch(InputEvent::PointerDown {
            id,
            point,
            button: PointerButton::Primary,
        });
        points[index] = [point[0] + 24.0, point[1]];
        document.dispatch(InputEvent::PointerMove {
            id,
            point: points[index],
            delta: [24.0, 0.0],
        });
    }
    for id in pointers {
        assert!(document.has_transfer(id), "{id:?} lost its transfer");
        assert!(document.captures_pointer(id));
    }
    assert_eq!(
        document.mouse_capture_button(),
        Some(PointerButton::Primary)
    );
    document.dispatch(InputEvent::PointerUp {
        id: pointers[0],
        point: points[0],
        button: PointerButton::Primary,
    });
    assert!(!document.captures_pointer(pointers[0]));
    assert!(document.captures_pointer(pointers[1]));
    document.dispatch(InputEvent::PointerUp {
        id: pointers[1],
        point: points[1],
        button: PointerButton::Primary,
    });
    assert!(!document.captures_pointer(pointers[1]));
    Ok(())
}

#[test]
fn redundant_paint_keeps_the_draw_list_cache_key() -> Result<(), BlueprintError> {
    let mut document = UiDocument::new(parse_blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let initial = document.draw_list().cache_key();
    let root = document.root();
    let panel = document.tree().children(root)[0];
    let [title, _, button] = document.tree().children(panel).try_into().unwrap();
    assert_eq!(document.tree().hit_test(root, [340.0, 200.0]), None);
    let glyph = document.draw_list().glyphs()[0];
    assert_eq!(
        document
            .text
            .font(glyph.key.font_id)
            .unwrap()
            .face
            .data
            .data(),
        FIRA_SANS
    );

    let point = center(&document, title);
    let hover = document.dispatch(InputEvent::PointerMove {
        id: PointerId::Mouse,
        point,
        delta: [8.0, 0.0],
    });
    assert_eq!(hover.target, Some(title));
    assert!(document.tree().has_dirty_visuals());
    document.prepare(metrics(), 1.0, 0.016)?;
    assert_eq!(document.draw_list().cache_key(), initial);

    let point = center(&document, button);
    let hover = document.dispatch(InputEvent::PointerMove {
        id: PointerId::Mouse,
        point,
        delta: [0.0, 8.0],
    });
    assert_eq!(hover.target, Some(button));
    document.prepare(metrics(), 1.0, 0.016)?;
    let hovered = document.draw_list().cache_key();
    assert_ne!(hovered, initial);
    document.prepare(metrics(), 1.0, 0.016)?;
    assert_eq!(document.draw_list().cache_key(), hovered);

    assert!(
        document
            .dispatch(InputEvent::PointerDown {
                id: PointerId::Mouse,
                point,
                button: PointerButton::Primary,
            })
            .consumed
    );
    assert_eq!(
        document.mouse_capture_button(),
        Some(PointerButton::Primary)
    );
    assert!(
        document
            .dispatch(InputEvent::PointerUp {
                id: PointerId::Mouse,
                point,
                button: PointerButton::Primary,
            })
            .consumed
    );
    assert_eq!(document.mouse_capture_button(), None);
    let actions = document.drain_actions();
    assert!(
        matches!(&actions[..], [UiAction::Trigger { source, action, .. }]
        if *source == button && document.data().action_interner().resolve(*action) == Some("hud.pulse"))
    );
    let cues = document.drain_cues();
    assert!(matches!(&cues[..], [cue] if cue.source == button
        && cue.cue.0.as_str() == "audio/click.wav" && cue.haptic == HapticKind::Light));
    Ok(())
}

#[cfg(feature = "a11y")]
#[test]
fn accesskit_projects_and_activates_a_base_button() -> Result<(), BlueprintError> {
    use fret_a11y::{
        Accessibility, GraftTarget,
        accesskit::{Action, ActionRequest, NodeId, Role, TreeId},
    };

    let mut document = UiDocument::new(parse_blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let button = document.tree.find_by_key(document.root(), "pulse").unwrap();
    let target = NodeId(document.tree.semantics_id(button));
    let mut accessibility = Accessibility::default();
    accessibility.set_active(true);
    let updates = document.accessibility_updates(
        &mut accessibility,
        GraftTarget {
            tree_id: TreeId::ROOT,
            scale: 1.0,
        },
    );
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
        if *source == button && document.data.action_interner().resolve(*action) == Some("hud.pulse"))
    );
    Ok(())
}

#[test]
fn patch_leaves_live_nodes_in_place_when_control_settlement_fails() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)
template Hud { button { key: "previous"; label: "Previous" } }"#;
    let candidate = parse_blueprint(
        r#"@fret(1)
template Hud {
    box {
        split_pane &divider {
            box @part(first)
            box @part(handle)
            box @part(second)
        }
        box { key: "candidate" }
        if (&divider.value == 0.5) {
            for row in ([1, 1]) key (row.self) { text(f"{row}") }
        }
    }
}"#,
    )?;

    let mut unguarded = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let error = unguarded
        .controls
        .reload(
            &mut unguarded.tree,
            &mut unguarded.data,
            &mut unguarded.mounted,
            candidate.clone(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("duplicate row key"), "{error}");
    assert!(
        unguarded
            .tree
            .find_by_key(unguarded.root(), "candidate")
            .is_some()
    );

    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let previous = document
        .tree
        .find_by_key(document.root(), "previous")
        .unwrap();
    document.set_focus(Some(previous));
    let error = document.patch(candidate).unwrap_err();
    assert!(error.to_string().contains("duplicate row key"), "{error}");
    assert_eq!(
        document.tree.find_by_key(document.root(), "previous"),
        Some(previous)
    );
    assert_eq!(document.tree.focused(), Some(previous));
    assert!(
        document
            .tree
            .find_by_key(document.root(), "candidate")
            .is_none()
    );
    Ok(())
}

#[test]
fn patch_retains_caret_and_preedit_and_rolls_back_an_invalid_blueprint()
-> Result<(), BlueprintError> {
    let mut document = UiDocument::new(parse_blueprint(SOURCE)?, "Hud")?;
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
    document.patch(parse_blueprint(&changed)?)?;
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
            .patch(parse_blueprint("@fret(1)\ntemplate Wrong { box }")?)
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

#[test]
fn registered_fallback_and_dpi_changes_refresh_existing_glyphs() -> Result<(), BlueprintError> {
    let source = r#"
@fret(1)
template Hud {
    text { value: "航路"; font-size: 16px }
}
"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let initial = document.draw_list().cache_key();

    document.register_font(Blob::new(Arc::new(CALLSIGN_FONT)));
    document.prepare(metrics(), 1.0, 0.0)?;
    let updated = document.draw_list().cache_key();
    assert_ne!(updated, initial);
    let glyphs = document.draw_list().glyphs();
    assert_eq!(glyphs.len(), 2);
    for glyph in glyphs {
        assert_ne!(glyph.key.glyph_id, 0);
        let id = glyph.key.font_id;
        assert_eq!(
            document.text.font(id).unwrap().face.data.data(),
            CALLSIGN_FONT
        );
        #[cfg(feature = "wgpu")]
        assert_eq!(document.font(id).unwrap().data, CALLSIGN_FONT);
    }
    let size = glyphs[0].key.size_px_q4;

    document.prepare(metrics(), 2.0, 0.0)?;
    assert_ne!(document.draw_list().cache_key(), updated);
    assert_eq!(document.draw_list().glyphs()[0].key.size_px_q4, 2 * size);
    Ok(())
}

#[test]
fn prepare_advances_running_motion_and_keeps_the_finished_list() -> Result<(), BlueprintError> {
    let source = r#"
@fret(1)
style (.pulse) { @animation(track: "pulse", frames: "pulse", duration: 1s, curve: "linear") }
keyframes pulse {
    from { opacity: 0.25 }
    to { opacity: 1 }
}
template Hud { box { class: "pulse"; width: 64px; height: 24px; bg: #334455 } }
"#;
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

#[cfg(feature = "wgpu")]
#[test]
fn atlas_sprite_binding_uses_the_page_region_and_slice_insets() -> Result<(), BlueprintError> {
    let source = r#"
@fret(1)
template Hud {
    nine_slice { width: 60px; height: 40px; atlas: "hud.atlas.json/panel" }
}
"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let sprite = TextureId(7);
    let page = TextureId(2);
    let uri = fret_data::asset::AssetUri::new("hud.atlas.json/panel").unwrap();
    assert!(
        document
            .data_mut()
            .set_texture_resolution(&uri, fret_core::TextureResolution::Ready(sprite),)
    );
    document.set_atlas_regions(AtlasRegions::from([(
        sprite,
        (
            page,
            nara_asset::fret::FretAtlasSprite {
                page: 0,
                uv: [0.125, 0.25, 0.5, 0.75],
                nine_slice: Some([2.0, 3.0, 4.0, 5.0]),
            },
        ),
    )]));

    document.prepare(metrics(), 1.0, 0.0)?;
    assert!(
        document
            .draw_list()
            .commands()
            .iter()
            .any(|cmd| matches!(cmd,
        DrawCmd::Sprite { texture, uv, paint: Some(paint), .. }
        if *texture == page
            && [uv.u0, uv.v0, uv.u1, uv.v1] == [0.125, 0.25, 0.5, 0.75]
            && document.draw_list().texture_paint(*paint).unwrap().nine_slice.is_some_and(|slice|
                [slice.left, slice.right, slice.top, slice.bottom] == [2.0, 3.0, 4.0, 5.0])))
    );
    let key = document.draw_list().cache_key();
    document.prepare(metrics(), 1.0, 0.0)?;
    assert_eq!(document.draw_list().cache_key(), key);
    Ok(())
}
