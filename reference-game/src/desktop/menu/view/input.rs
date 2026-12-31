use nara::ui::{
    UiValue,
    base::{BaseRuntime, ControlEvent, ControlId, ControlInput, WriteOutcome},
    core::{
        ActiveInputDevice, EditMode, EditPhase, EventKind, InputDeviceId, InputEvent,
        InputResponse, KeyCode, Modifiers, NavDirection, NodeId, UiAction, UiTree,
        input::ControlKeys,
    },
    data::DataStore,
};

use crate::desktop::settings::CALLSIGN_MAX_CHARS;

use super::settings::SettingControl;

const VOLUME_STEPS: f64 = 20.0;

pub(super) fn dispatch(
    tree: &mut UiTree,
    data: &mut DataStore,
    controls: &mut BaseRuntime,
    root: NodeId,
    mut event: InputEvent,
) -> InputResponse {
    // Navigation arrives as semantic events. The pause page has no text input, so let
    // ui.pause_toggle see raw keys (including rebinds) and the default Escape cancel.
    if matches!(
        event,
        InputEvent::KeyDown { .. }
            | InputEvent::KeyUp { .. }
            | InputEvent::Cancel {
                device: ActiveInputDevice::Keyboard,
                ..
            }
    ) && tree
        .children(root)
        .first()
        .is_some_and(|&page| tree.key(page) == Some("menu-paused"))
    {
        return InputResponse::default();
    }
    let action_start = tree.pending_actions().len();
    let seat = tree.seat_for_input(&event, InputDeviceId::DEFAULT);
    let before = tree.focused_for_seat(seat);
    if before.is_none()
        && tree.window_has_focus(root)
        && (matches!(event, InputEvent::Confirm { .. })
            || plain_key(&event, KeyCode::Enter)
            || plain_key(&event, KeyCode::NumpadEnter)
            || plain_key(&event, KeyCode::Space))
    {
        let _ = tree.tab_focus_for_seat(root, seat, false);
    }
    let focused = tree.focused_for_seat(seat);
    let adjustable = focused.and_then(|node| {
        Some((
            node,
            match tree.key(node)? {
                "master-thumb" | "sfx-thumb" | "intensity-thumb" => {
                    Adjustment::Volume(controls.part_owner(node)?.control)
                }
                "quality" => {
                    let path = data.find_path("settings.quality")?;
                    let UiValue::I64(index) = data.get(path)? else {
                        return None;
                    };
                    Adjustment::Quality(*index)
                }
                "sector-picker" | "window-mode" => Adjustment::Picker,
                _ => return None,
            },
        ))
    });
    let cancel = matches!(event, InputEvent::Cancel { .. }) || plain_key(&event, KeyCode::Escape);
    let adjusting = adjustable.is_some() && tree.gamepad_engaged_for_seat(seat);
    if adjusting && cancel {
        tree.set_gamepad_engaged_for_seat(seat, false);
        return InputResponse::default().with(|response| {
            response.consumed = true;
            response.target = focused;
        });
    }
    if matches!(
        event,
        InputEvent::WindowFocus(false) | InputEvent::PointerDown { .. }
    ) {
        let engaged = tree
            .focused_seats()
            .filter_map(|(seat, _)| tree.gamepad_engaged_for_seat(seat).then_some(seat))
            .collect::<Vec<_>>();
        for seat in engaged {
            tree.set_gamepad_engaged_for_seat(seat, false);
        }
    }

    let callsign =
        focused.filter(|&node| tree.key(node) == Some("callsign") && tree.is_text_editing(node));
    let filtered_commit = callsign.is_some_and(|node| bound_commit(tree, node, &mut event));
    let submit = callsign.filter(|&node| {
        matches!(&event, InputEvent::KeyDown { stroke, repeat: false }
            if matches!(stroke.key, KeyCode::Enter | KeyCode::NumpadEnter)
                && stroke.modifiers.without_locks() == Modifiers::default())
            && tree.marked_range_utf16(node).is_none()
    });

    let mut response = if let Some((node, adjustment)) = adjustable {
        let step = adjustment_direction(&mut event, adjusting);
        // Preserve the menu's focus navigation on keys the native controls normally claim.
        tree.set_control_keys(
            node,
            if step.is_some() {
                ControlKeys::HORIZONTAL
            } else {
                ControlKeys::empty()
            },
        );
        if let Some(direction) = step {
            let response = tree.dispatch(root, event, Default::default());
            if tree.input_control_key() == Some(node)
                && let Some((target, edit)) = adjustment.step(tree, controls, node, direction)
            {
                let source = tree.active_input_device_for_seat(seat).source();
                controls.handle(
                    tree,
                    data,
                    root,
                    ControlInput {
                        target,
                        source,
                        seat,
                        event: edit,
                    },
                );
            }
            response
        } else if matches!(
            event,
            InputEvent::Confirm {
                device: ActiveInputDevice::Gamepad,
                ..
            }
        ) {
            // Confirm engages the focused control. Selection is driven by the next direction.
            tree.dispatch(root, event, Default::default())
        } else {
            controls.dispatch(tree, data, root, event, Default::default())
        }
    } else {
        controls.dispatch(tree, data, root, event, Default::default())
    };
    response.consumed |= filtered_commit;

    let source = tree.active_input_device_for_seat(seat).source();
    if cancel
        && !response.consumed
        && tree.window_has_focus(root)
        && let Some(&screen) = tree.children(root).first()
    {
        response.consumed = tree.trigger_for_seat(screen, &EventKind::Cancel, source, seat);
    }
    if let Some(node) = tree
        .focused_for_seat(seat)
        .filter(|&node| before != Some(node))
    {
        let action = data.action_interner_mut().intern("menu-focus");
        tree.emit_trigger(node, action, None, source, seat);
    }
    if let Some(node) = submit.filter(|&node| !tree.is_text_editing(node)) {
        tree.set_text_editing(node, true);
    }
    settle_immediate_writes(tree, data, controls, action_start);
    response
}

fn settle_immediate_writes(
    tree: &mut UiTree,
    data: &mut DataStore,
    controls: &mut BaseRuntime,
    action_start: usize,
) {
    // These settings have synchronous, deterministic validation. Publish their readback
    // before the next input event while leaving the actions queued for menu::route.
    let writes = tree
        .pending_actions()
        .iter()
        .skip(action_start)
        .filter_map(|action| {
            let UiAction::SetPath {
                path,
                mode: EditMode::Absolute(value),
                phase: EditPhase::Commit,
                ..
            } = action
            else {
                return None;
            };
            let control = SettingControl::from_path(data.resolve_path(*path)?)?;
            let (key, canonical) = if control == SettingControl::Callsign {
                let text = value
                    .as_str()?
                    .chars()
                    .filter(|&ch| callsign_character(ch))
                    .take(CALLSIGN_MAX_CHARS)
                    .collect::<String>();
                (None, UiValue::Str(text.into()))
            } else if control == SettingControl::Quality {
                let UiValue::I64(index) = value else {
                    return None;
                };
                let tier =
                    nara::render_data::RenderQualityTier::ALL.get(usize::try_from(*index).ok()?)?;
                (
                    Some(controls.edit_key_for_action(action)?),
                    UiValue::I64(*tier as i64),
                )
            } else {
                if control != SettingControl::Intensity {
                    control.volume()?;
                }
                (
                    Some(controls.edit_key_for_action(action)?),
                    UiValue::F64(super::settings::volume_gain(value)?.into()),
                )
            };
            Some((key, *path, canonical))
        })
        .collect::<Vec<_>>();
    for (key, path, canonical) in writes {
        let _ = data.set(path, canonical.clone());
        if let Some(key) = key
            && let Some(revision) = data.revision(path)
        {
            let _ = controls.acknowledge_write(
                tree,
                data,
                key,
                WriteOutcome::Accepted {
                    canonical,
                    revision,
                },
            );
        }
    }
}

#[derive(Clone, Copy)]
enum Adjustment {
    Volume(ControlId),
    Picker,
    Quality(i64),
}

impl Adjustment {
    fn step(
        self,
        tree: &UiTree,
        controls: &BaseRuntime,
        node: NodeId,
        direction: NavDirection,
    ) -> Option<(NodeId, ControlEvent)> {
        let forward = direction == NavDirection::Right;
        match self {
            Self::Quality(index) => {
                let next = index + if forward { 1 } else { -1 };
                Some((
                    tree.find_by_key(node, &format!("quality-{next}"))?,
                    ControlEvent::Activate,
                ))
            }
            Self::Picker => {
                let key = if forward {
                    "picker-next"
                } else {
                    "picker-previous"
                };
                let option = tree.find_by_key(node, key)?;
                Some((option, ControlEvent::Activate))
            }
            Self::Volume(id) => {
                let value = controls.state(id)?.accepted_value().as_f64()?;
                let step = value * VOLUME_STEPS;
                let rounded = step.round();
                // Older settings can contain off-grid gains. Move to the first step in that direction.
                let next = if value as f32 == (rounded / VOLUME_STEPS) as f32 {
                    rounded + if forward { 1.0 } else { -1.0 }
                } else if forward {
                    step.ceil()
                } else {
                    step.floor()
                };
                let gain = next.clamp(0.0, VOLUME_STEPS) / VOLUME_STEPS;
                ((gain as f32) != value as f32)
                    .then_some((node, ControlEvent::Commit(UiValue::F64(gain))))
            }
        }
    }
}

fn adjustment_direction(event: &mut InputEvent, adjusting: bool) -> Option<NavDirection> {
    use NavDirection::*;
    match event {
        InputEvent::KeyDown { stroke, .. } if !stroke.modifiers.shortcut() => match stroke.key {
            KeyCode::Arrow(direction @ (Left | Right)) => Some(direction),
            _ => None,
        },
        InputEvent::Navigate {
            direction,
            device: ActiveInputDevice::Gamepad,
            ..
        } if adjusting => {
            // In adjustment mode a diagonal moves one step along its horizontal component.
            *direction = match *direction {
                Left | Down | UpLeft | DownLeft => Left,
                Right | Up | UpRight | DownRight => Right,
            };
            Some(*direction)
        }
        _ => None,
    }
}

fn plain_key(event: &InputEvent, key: KeyCode) -> bool {
    matches!(event, InputEvent::KeyDown { stroke, repeat: false }
        if stroke.key == key && !stroke.modifiers.shortcut())
}

fn bound_commit(tree: &UiTree, node: NodeId, event: &mut InputEvent) -> bool {
    let InputEvent::TextCommit(text) = event else {
        return false;
    };
    let draft_chars = tree
        .text_edit(node)
        .map_or(0, |edit| edit.draft().chars().count());
    let replaced_chars = tree
        .marked_range_utf16(node)
        .or_else(|| tree.selected_range_utf16(node))
        .and_then(|range| tree.text_for_range_utf16(node, range))
        .map_or(0, |selection| selection.chars().count());
    let remaining = CALLSIGN_MAX_CHARS.saturating_sub(draft_chars.saturating_sub(replaced_chars));
    if text.chars().count() <= remaining && text.chars().all(callsign_character) {
        return false;
    }
    let filtered: String = text
        .chars()
        .filter(|&ch| callsign_character(ch))
        .take(remaining)
        .collect();
    if filtered.is_empty() {
        *event = InputEvent::ImePreedit {
            text: "".into(),
            selection_utf16: None,
        };
        true
    } else {
        *text = filtered.into();
        false
    }
}

fn callsign_character(ch: char) -> bool {
    !ch.is_control() && !matches!(ch, '\u{2028}' | '\u{2029}')
}
