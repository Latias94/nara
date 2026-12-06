use nara::ui::{
    UiValue,
    base::{BaseRuntime, ControlEvent, ControlId, ControlInput},
    core::{
        ActiveInputDevice, EventKind, InputEvent, InputResponse, KeyCode, Modifiers, NavDirection,
        NodeId, UiTree, input::ControlKeys,
    },
    data::DataStore,
};

use crate::desktop::settings::CALLSIGN_MAX_CHARS;

const VOLUME_STEPS: f64 = 20.0;

pub(super) fn dispatch(
    tree: &mut UiTree,
    data: &mut DataStore,
    controls: &mut BaseRuntime,
    root: NodeId,
    mut event: InputEvent,
) -> InputResponse {
    let seat = event.seat();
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
                "master-thumb" | "sfx-thumb" => {
                    Adjustment::Volume(controls.part_owner(node)?.control)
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
        return InputResponse {
            consumed: true,
            target: focused,
            ..Default::default()
        };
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
    response
}

#[derive(Clone, Copy)]
enum Adjustment {
    Volume(ControlId),
    Picker,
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
    let allowed = |ch: char| !ch.is_control() && !matches!(ch, '\u{2028}' | '\u{2029}');
    let draft_chars = tree
        .text_edit(node)
        .map_or(0, |edit| edit.draft().chars().count());
    let replaced_chars = tree
        .marked_range_utf16(node)
        .or_else(|| tree.selected_range_utf16(node))
        .and_then(|range| tree.text_for_range_utf16(node, range))
        .map_or(0, |selection| selection.chars().count());
    let remaining = CALLSIGN_MAX_CHARS.saturating_sub(draft_chars.saturating_sub(replaced_chars));
    if text.chars().count() <= remaining && text.chars().all(allowed) {
        return false;
    }
    let filtered: String = text
        .chars()
        .filter(|&ch| allowed(ch))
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
