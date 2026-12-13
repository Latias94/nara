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
        let node = document
            .inner
            .tree
            .find_by_key(document.root(), key)
            .unwrap();
        document
            .inner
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
fn secondary_transfer_reports_its_actual_capture_button() -> Result<(), BlueprintError> {
    use fret_core::input::{DragKindId, DragPayload};
    use fret_core::{InputDeviceId, PhysicalSequenceId, PointerSequenceKey};

    let mut document = UiDocument::new(parse_blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let root = document.root();
    let node = document.inner.tree.find_by_key(root, "pulse").unwrap();
    let point = center(&document, node);
    document
        .inner
        .tree
        .set_drag_source(node, Some(DragPayload::new(DragKindId(1), 1)));
    let key = PointerSequenceKey {
        device: InputDeviceId(1),
        pointer: PointerId::Mouse,
        button: PointerButton::Secondary,
        sequence: PhysicalSequenceId(1),
    };
    let gesture = document
        .inner
        .tree
        .begin_pointer_sequence(root, SeatId::PRIMARY, key, point, 1)
        .unwrap();
    document
        .inner
        .tree
        .register_transfer_drag_candidate(gesture, node, 1, 6.0, false)
        .unwrap();
    let _ = document.inner.tree.seal_pointer_sequence(gesture);
    let _ = document
        .inner
        .tree
        .advance_pointer_sequence(key, [point[0] + 24.0, point[1]], 2);
    assert!(document.captures_pointer(PointerId::Mouse));
    assert_eq!(
        document.mouse_capture_button(),
        Some(PointerButton::Secondary)
    );
    let _ = document.inner.tree.cancel_pointer_sequence(key);
    assert!(!document.captures_pointer(PointerId::Mouse));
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
            .inner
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
    let button = document
        .inner
        .tree
        .find_by_key(document.root(), "pulse")
        .unwrap();
    let target = NodeId(document.inner.tree.semantics_id(button));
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
        if *source == button && document.inner.data.action_interner().resolve(*action) == Some("hud.pulse"))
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

    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let previous = document
        .inner
        .tree
        .find_by_key(document.root(), "previous")
        .unwrap();
    document.set_focus(Some(previous));
    let error = document.patch(candidate).unwrap_err();
    assert!(error.to_string().contains("duplicate row key"), "{error}");
    assert_eq!(
        document.inner.tree.find_by_key(document.root(), "previous"),
        Some(previous)
    );
    assert_eq!(document.inner.tree.focused(), Some(previous));
    assert!(
        document
            .inner
            .tree
            .find_by_key(document.root(), "candidate")
            .is_none()
    );
    Ok(())
}

#[test]
fn patch_rolls_back_when_retained_switch_value_rejects_the_new_layout() -> Result<(), BlueprintError>
{
    let source = r#"@fret(1)
template Hud {
    box {
        switch &power {
            key: "power"; default-value: false
            box @part(trigger) { key: "trigger"; width: 80px; height: 30px }
        }
        button { key: "previous"; label: "Previous" }
    }
}"#;
    let split = r#"split_pane &divider {
        box @part(first)
        box @part(handle)
        box @part(second)
    }
    if (&power.value && &divider.value == 0.5) {
        for row in ([1, 1]) key (row.self) { text(f"{row}") }
    }
    box { key: "candidate" }"#;
    let candidate = parse_blueprint(
        &source.replace("button { key: \"previous\"; label: \"Previous\" }", split),
    )?;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let root = document.root();
    let switch = document.inner.tree.find_by_key(root, "power").unwrap();
    let trigger = document.inner.tree.find_by_key(root, "trigger").unwrap();
    let previous = document.inner.tree.find_by_key(root, "previous").unwrap();
    let control = document.inner.controls.control(switch).unwrap();
    assert!(
        document
            .inner
            .controls
            .handle(
                &mut document.inner.tree,
                &mut document.inner.data,
                root,
                ControlInput {
                    target: trigger,
                    source: ChangeSource::Programmatic,
                    seat: SeatId::PRIMARY,
                    event: ControlEvent::Commit(UiValue::Bool(true)),
                }
            )
            .is_some()
    );
    document.publish_actions()?;
    document.set_focus(Some(previous));
    let before = document.inner.data.snapshot();
    let error = document.patch(candidate).unwrap_err();
    assert!(error.to_string().contains("duplicate row key"), "{error}");
    assert_eq!(document.root(), root);
    assert_eq!(
        document.inner.tree.find_by_key(root, "previous"),
        Some(previous)
    );
    assert_eq!(document.inner.tree.find_by_key(root, "candidate"), None);
    assert_eq!(document.inner.tree.focused(), Some(previous));
    assert_eq!(document.inner.controls.control(switch), Some(control));
    assert_eq!(
        document
            .inner
            .controls
            .state(control)
            .unwrap()
            .accepted_value(),
        &UiValue::Bool(true)
    );
    assert_eq!(document.inner.data.snapshot(), before);
    Ok(())
}

#[test]
fn detached_mount_initializes_with_live_environment() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)
state width_at_mount: Value = $(env.vw)
template Hud { box { width: width_at_mount } }"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let environment = SurfaceEnvironment::new(metrics(), 2.0, 2.0);
    document
        .inner
        .data
        .set_surface_environment(&document.inner.tree, document.root(), environment);
    let copy = document.detached()?;
    assert_eq!(copy.live_environment(), Some(environment));
    Ok(())
}

#[test]
fn queued_actions_survive_control_output_settlement_failure() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)
extern readonly show: Bool?
action pulse() = "hud.pulse"
template Hud {
    box {
        button { key: "pulse"; width: 80px; height: 30px; on click => emit pulse() }
        if (show == true) {
            split_pane &divider {
                box @part(first)
                box @part(handle)
                box @part(second)
            }
            if (&divider.value == 0.5) {
                for row in ([1, 1]) key (row.self) { text(f"{row}") }
            }
        }
    }
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let root = document.root();
    let button = document.inner.tree.find_by_key(root, "pulse").unwrap();
    document.set_focus(Some(button));
    document.dispatch(press(KeyCode::Enter));
    let show = document.inner.data.path("show");
    assert!(document.inner.data.set(show, UiValue::Bool(true)));
    let error = document.publish_actions().unwrap_err();
    assert!(error.to_string().contains("duplicate row key"), "{error}");
    assert!(document.inner.data.set(show, UiValue::Bool(false)));
    assert!(
        matches!(document.drain_actions().as_slice(), [UiAction::Trigger { source, .. }] if *source == button)
    );
    assert!(document.drain_actions().is_empty());
    Ok(())
}

#[test]
fn idle_frame_observes_the_published_draw_list() -> Result<(), BlueprintError> {
    use fret_core::observe::{CoreFrameStats, UiObserver};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Observer(Mutex<Vec<CoreFrameStats>>);
    impl UiObserver for Observer {
        fn on_frame(&self, stats: CoreFrameStats) {
            self.0.lock().unwrap().push(stats);
        }
    }
    let observer = Arc::new(Observer::default());
    let mut document = UiDocument::new(parse_blueprint(SOURCE)?, "Hud")?;
    document.inner.tree.set_observer(Some(observer.clone()));
    document.prepare(metrics(), 1.0, 0.0)?;
    let revision = document.prepared_revision();
    document.prepare(metrics(), 1.0, 0.0)?;
    assert_eq!(document.prepared_revision(), revision);
    let observed = observer.0.lock().unwrap();
    let [painted, idle] = observed.as_slice() else {
        panic!("expected two observed frames")
    };
    assert!(painted.draw_commands > 0 && painted.glyphs > 0);
    assert_eq!(idle.draw_commands, painted.draw_commands);
    assert_eq!(idle.glyphs, painted.glyphs);
    assert_eq!(idle.draw_list_fingerprint, painted.draw_list_fingerprint);
    Ok(())
}

#[cfg(feature = "wgpu")]
#[test]
fn retrying_an_extraction_does_not_advance_the_clock_twice() -> Result<(), BlueprintError> {
    use nara_render_core::{RenderFrameSourceGeneration, RenderPresentationStamp};
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: std::num::NonZeroU64::new(1),
    };
    let surface = UiSurface::Offscreen {
        width: 360.0,
        height: 240.0,
        scale_factor: 1.0,
    };
    let mut document = UiDocument::new(parse_blueprint(SOURCE)?, "Hud")?;
    document.prepare_render_frame(metrics(), surface, 0.25, stamp)?;
    document.prepare_render_frame(
        metrics(),
        surface,
        0.25,
        RenderPresentationStamp {
            submission_id: std::num::NonZeroU64::new(2),
            ..stamp
        },
    )?;
    assert_eq!(document.inner.clock.frame_epoch, 1);
    assert_eq!(document.inner.clock.monotonic_ns, 250_000_000);
    document.prepare_render_frame(
        metrics(),
        surface,
        0.25,
        RenderPresentationStamp {
            frame_index: 2,
            ..stamp
        },
    )?;
    assert_eq!(document.inner.clock.frame_epoch, 2);
    assert_eq!(document.inner.clock.monotonic_ns, 500_000_000);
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
            document.inner.text.font(id).unwrap().face.data.data(),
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
    nine_slice { key: "atlas_panel"; width: 60px; height: 40px; atlas: "hud.atlas.json/panel" }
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
            AtlasRegion {
                uv: UvRect {
                    u0: 0.125,
                    v0: 0.25,
                    u1: 0.5,
                    v1: 0.75,
                },
                source_size: [24, 32],
                trim_offset: [0, 0],
                visible_size: [24, 32],
                rotated: false,
                nine_slice: Some(fret_render::NineSliceInsets {
                    left: 2.0,
                    right: 3.0,
                    top: 4.0,
                    bottom: 5.0,
                    inset_scale: 1.0,
                }),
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
    let node = document
        .inner
        .tree
        .find_by_key(document.root(), "atlas_panel")
        .unwrap();
    let kind = document.inner.tree.kind(node).cloned();
    assert!(document.inner.tree.atlas_region(node).is_some());
    assert_eq!(
        document
            .inner
            .tree
            .texture_resource(node)
            .unwrap()
            .resolution,
        Some(TextureResolution::Ready(page))
    );
    let key = document.draw_list().cache_key();
    let revision = document.prepared_revision();
    document.prepare(metrics(), 1.0, 0.0)?;
    assert_eq!(document.draw_list().cache_key(), key);
    assert_eq!(document.prepared_revision(), revision);
    assert_eq!(document.inner.tree.kind(node), kind.as_ref());

    let regular = TextureId(3);
    assert!(
        document
            .data_mut()
            .set_texture_resolution(&uri, TextureResolution::Ready(regular))
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    assert!(document.inner.tree.atlas_region(node).is_none());
    assert_eq!(
        document
            .inner
            .tree
            .texture_resource(node)
            .unwrap()
            .resolution,
        Some(TextureResolution::Ready(regular))
    );
    Ok(())
}

#[cfg(feature = "wgpu")]
fn viewport_with_atlas_fallback() -> Result<(UiDocument, NodeId, TextureId), BlueprintError> {
    let source = r#"@fret(1)
template Hud {
    viewport { key: "preview"; width: 60px; height: 40px; fallback-texture: "hud.atlas.json/panel" }
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let node = document
        .inner
        .tree
        .find_by_key(document.root(), "preview")
        .unwrap();
    let sprite = TextureId(7);
    let page = TextureId(2);
    let uri = fret_data::asset::AssetUri::new("hud.atlas.json/panel").unwrap();
    assert!(
        document
            .data_mut()
            .set_texture_resolution(&uri, TextureResolution::Ready(sprite))
    );
    document.set_atlas_regions(AtlasRegions::from([(
        sprite,
        (
            page,
            AtlasRegion {
                uv: UvRect {
                    u0: 0.125,
                    v0: 0.25,
                    u1: 0.5,
                    v1: 0.75,
                },
                source_size: [24, 32],
                trim_offset: [0, 0],
                visible_size: [24, 32],
                rotated: false,
                nine_slice: None,
            },
        ),
    )]));
    Ok((document, node, page))
}

#[cfg(feature = "wgpu")]
#[test]
fn viewport_atlas_fallback_uses_page_texture_and_uv_without_primary_texture()
-> Result<(), BlueprintError> {
    let (mut document, node, page) = viewport_with_atlas_fallback()?;
    document.prepare(metrics(), 1.0, 0.0)?;
    assert!(matches!(
        document.inner.tree.kind(node),
        Some(NodeKind::Viewport { texture: None, .. })
    ));
    assert!(
        document
            .draw_list()
            .commands()
            .iter()
            .any(|command| matches!(command,
            DrawCmd::ExternalTexture { texture, uv, .. } if *texture == page
            && [uv.u0, uv.v0, uv.u1, uv.v1] == [0.125, 0.25, 0.5, 0.75]))
    );
    Ok(())
}

#[cfg(feature = "wgpu")]
#[test]
fn atlas_mapping_restores_node_and_resource_when_observer_panics() -> Result<(), BlueprintError> {
    use fret_core::observe::{CoreFrameStats, UiObserver};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct PanicObserver;
    impl UiObserver for PanicObserver {
        fn on_frame(&self, _: CoreFrameStats) {
            panic!("observer unwind");
        }
    }
    let (mut document, node, _) = viewport_with_atlas_fallback()?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let logical = document.inner.tree.kind(node).cloned();
    let resource = document.inner.tree.texture_resource(node).copied();
    document
        .inner
        .tree
        .set_observer(Some(Arc::new(PanicObserver)));
    document.inner.tree.mark_dirty(node, DirtyFlags::PAINT);
    assert!(catch_unwind(AssertUnwindSafe(|| document.prepare(metrics(), 1.0, 0.0))).is_err());
    assert_eq!(document.inner.tree.kind(node), logical.as_ref());
    assert_eq!(
        document.inner.tree.texture_resource(node),
        resource.as_ref()
    );
    document.inner.tree.set_observer(None);
    document.prepare(metrics(), 1.0, 0.0)?;
    Ok(())
}

#[test]
fn ui_document_stays_pointer_sized_on_the_stack() {
    assert_eq!(
        std::mem::size_of::<UiDocument>(),
        std::mem::size_of::<usize>()
    );
}
