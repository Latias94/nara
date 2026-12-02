use nara::ui::{
    UiValue,
    core::{
        ActiveInputDevice, ChangeSource, CommitPolicy, EditMode, EditPhase, EventKind, InputEvent,
        InputResponse, KeyCode, KeyStroke, Modifiers, NavDirection, NodeId, PointerButton, SeatId,
        UiAction, UiTree, ValueEdit,
        behaviors::{NavNeighbors, NavTarget},
    },
    data::DataStore,
};

use crate::desktop::settings::CALLSIGN_MAX_CHARS;

use super::{
    SECTOR_PATH, SettingControl, UNLOCKED_PATH, set, settings::CALLSIGN_PLACEHOLDER, value,
};

const VOLUME_STEPS: f64 = 20.0;
const GAMEPAD_ADJUSTING: &str = "menu.gamepad_adjusting";

pub(super) fn dispatch(
    tree: &mut UiTree,
    data: &mut DataStore,
    root: NodeId,
    mut event: InputEvent,
) -> InputResponse {
    let seat = event.seat();
    let previous_focus = tree.focused_for_seat(seat);
    let cancel = matches!(event, InputEvent::Cancel { .. }) || plain_key(&event, KeyCode::Escape);
    let adjusting = value(data, GAMEPAD_ADJUSTING) == Some(&UiValue::Bool(true));
    if adjusting && cancel {
        set(data, GAMEPAD_ADJUSTING, UiValue::Bool(false));
        return InputResponse {
            target: previous_focus,
            consumed: true,
            ..Default::default()
        };
    }
    if previous_focus.is_none() && confirms(&event) {
        // Seed focus on the seat issuing the confirm.
        let focus_event = match event {
            InputEvent::Confirm { device, seat } if seat != SeatId::PRIMARY => {
                InputEvent::Navigate {
                    direction: NavDirection::Down,
                    device,
                    seat,
                }
            }
            _ => InputEvent::KeyDown {
                stroke: KeyStroke::logical(KeyCode::Tab, Modifiers::default()),
                repeat: false,
            },
        };
        let _ = tree.dispatch(root, focus_event, Default::default());
    }
    let focused = tree.focused_for_seat(seat);
    let editor = focused.filter(|&node| is_callsign(tree, node) && tree.is_text_editing(node));
    let submit = editor.filter(|&node| {
        plain_key(&event, KeyCode::Enter) && tree.marked_range_utf16(node).is_none()
    });
    if let Some(node) = editor
        && let InputEvent::TextCommit(text) = &mut event
        && !text.is_empty()
    {
        let bounded = bounded_commit(tree, node, text);
        if bounded.is_empty() {
            let mut response = tree.dispatch(
                root,
                InputEvent::ImePreedit {
                    text: "".into(),
                    selection_utf16: None,
                },
                Default::default(),
            );
            response.consumed = true;
            return response;
        }
        if bounded != text.as_str() {
            *text = bounded.into();
        }
    }

    let adjustable =
        focused.and_then(|node| Adjustment::for_node(tree, node).map(|control| (node, control)));
    let direction = adjustment_direction(&event, adjusting);
    if let Some((node, _)) = adjustable {
        let mut neighbors = NavNeighbors::default();
        if let Some(direction) = direction {
            *match direction {
                NavDirection::Left => &mut neighbors.left,
                NavDirection::Right => &mut neighbors.right,
                NavDirection::Up => &mut neighbors.up,
                NavDirection::Down => &mut neighbors.down,
            } = NavTarget::Block;
        }
        tree.set_nav_neighbors(node, Some(neighbors));
    }
    let pointer = gain_sample(tree, &event);
    let reset_adjustment = matches!(
        event,
        InputEvent::WindowFocus(false) | InputEvent::PointerDown { .. }
    );
    let mut response = tree.dispatch_surface_pointer(root, event, Default::default());
    let source = tree.active_input_device_for_seat(seat).source();

    if cancel
        && !response.consumed
        && let Some(&screen) = tree.children(root).first()
    {
        response.consumed = tree.trigger(screen, &EventKind::Cancel, source);
    }
    let new_focus = tree.focused_for_seat(seat);
    if adjusting && (reset_adjustment || new_focus != previous_focus) {
        set(data, GAMEPAD_ADJUSTING, UiValue::Bool(false));
    }
    if let Some(node) = new_focus.filter(|&node| previous_focus != Some(node)) {
        trigger(tree, data, node, "menu-focus", source);
    }
    if let Some(node) = submit.filter(|&node| !tree.is_text_editing(node)) {
        trigger(tree, data, node, "callsign-submit", source);
        tree.set_text_editing(node, true);
    }
    if focused
        .into_iter()
        .chain(new_focus)
        .any(|node| is_callsign(tree, node))
    {
        let empty = value(data, SettingControl::Callsign.path())
            .and_then(UiValue::as_str)
            .is_some_and(str::is_empty);
        let editing =
            new_focus.is_some_and(|node| is_callsign(tree, node) && tree.is_text_editing(node));
        set(data, CALLSIGN_PLACEHOLDER, UiValue::Bool(empty && !editing));
    }

    if let Some((captured, x, pointer_source)) = pointer
        && let Some(node) = captured.or(response.target)
        && let Some(Adjustment::Volume(control)) = Adjustment::for_node(tree, node)
        && let Some(bounds) = tree.visual_bounds(node)
        && bounds.width > 0.0
        && x.is_finite()
    {
        let fraction = f64::from((x - bounds.x) / bounds.width).clamp(0.0, 1.0);
        let gain = volume_value((fraction * VOLUME_STEPS).round());
        change(
            tree,
            data,
            node,
            "gain",
            control.path(),
            gain,
            pointer_source,
        );
        if captured.is_none() {
            trigger(tree, data, node, "menu-confirm", pointer_source);
        }
    }
    if let Some((node, control)) = adjustable
        && let Some(direction) =
            direction.filter(|&direction| tree.input_navigation() == Some(direction))
    {
        let forward = matches!(direction, NavDirection::Right | NavDirection::Up);
        control.step(tree, data, node, forward, source);
        response.consumed = true;
    }
    if let Some(node) = tree.input_activation() {
        response.consumed |= activate(tree, data, node, source);
    }
    response
}

#[derive(Clone, Copy)]
enum Adjustment {
    Volume(SettingControl),
    Sector,
    WindowMode,
}

impl Adjustment {
    fn for_node(tree: &UiTree, node: NodeId) -> Option<Self> {
        Some(match tree.key(node)? {
            "master" => Self::Volume(SettingControl::Master),
            "sfx" => Self::Volume(SettingControl::Sfx),
            "sector-picker" => Self::Sector,
            "window-mode" => Self::WindowMode,
            _ => return None,
        })
    }

    fn step(
        self,
        tree: &mut UiTree,
        data: &mut DataStore,
        node: NodeId,
        forward: bool,
        source: ChangeSource,
    ) {
        match self {
            Self::Volume(control) => {
                let Some(UiValue::F64(value)) = value(data, control.path()) else {
                    return;
                };
                let step = value * VOLUME_STEPS;
                let rounded = step.round();
                let next = if (*value as f32) == ((rounded / VOLUME_STEPS) as f32) {
                    rounded + if forward { 1.0 } else { -1.0 }
                } else if forward {
                    step.ceil()
                } else {
                    step.floor()
                };
                change(
                    tree,
                    data,
                    node,
                    "gain",
                    control.path(),
                    volume_value(next),
                    source,
                );
            }
            Self::Sector => {
                let unlocked = value(data, UNLOCKED_PATH) == Some(&UiValue::Bool(true));
                set(
                    data,
                    SECTOR_PATH,
                    UiValue::I64(i64::from(forward && unlocked)),
                );
            }
            Self::WindowMode => {
                change(
                    tree,
                    data,
                    node,
                    "selected",
                    SettingControl::WindowMode.path(),
                    UiValue::Bool(forward),
                    source,
                );
            }
        }
    }
}

fn volume_value(step: f64) -> UiValue {
    let gain = (step.clamp(0.0, VOLUME_STEPS) / VOLUME_STEPS) as f32;
    UiValue::F64(f64::from(gain))
}

fn activate(tree: &mut UiTree, data: &mut DataStore, node: NodeId, source: ChangeSource) -> bool {
    if source == ChangeSource::Gamepad && Adjustment::for_node(tree, node).is_some() {
        set(data, GAMEPAD_ADJUSTING, UiValue::Bool(true));
        return true;
    }
    if let Some((picker, forward)) = picker_arrow(tree, node) {
        if let Some(control) = Adjustment::for_node(tree, picker) {
            control.step(tree, data, picker, forward, source);
            trigger(tree, data, node, "menu-confirm", source);
        }
        return true;
    }
    let control = match tree.key(node) {
        Some("muted") => SettingControl::Muted,
        Some("bloom") => SettingControl::Bloom,
        Some("shake") => SettingControl::Shake,
        Some("rumble") => SettingControl::Rumble,
        Some("callsign") => {
            trigger(tree, data, node, "menu-confirm", source);
            return true;
        }
        _ => return false,
    };
    let checked = value(data, control.path()) == Some(&UiValue::Bool(true));
    change(
        tree,
        data,
        node,
        "checked",
        control.path(),
        UiValue::Bool(!checked),
        source,
    );
    trigger(tree, data, node, "menu-confirm", source);
    true
}

fn picker_arrow(tree: &UiTree, node: NodeId) -> Option<(NodeId, bool)> {
    let forward = match tree.key(node)? {
        "picker-previous" => false,
        "picker-next" => true,
        _ => return None,
    };
    Some((tree.parent(node)?, forward))
}

fn gain_sample(tree: &UiTree, event: &InputEvent) -> Option<(Option<NodeId>, f32, ChangeSource)> {
    let (id, x) = match *event {
        InputEvent::PointerDown {
            id,
            point: [x, _],
            button: PointerButton::Primary,
            ..
        } => return Some((None, x, id.source())),
        InputEvent::PointerMove {
            id, point: [x, _], ..
        }
        | InputEvent::PointerUp {
            id,
            point: [x, _],
            button: PointerButton::Primary,
            ..
        } => (id, x),
        _ => return None,
    };
    let capture = tree
        .pointer_capture(id)
        .filter(|capture| capture.button == PointerButton::Primary)?;
    Some((Some(capture.target), x, id.source()))
}

fn change(
    tree: &mut UiTree,
    data: &mut DataStore,
    node: NodeId,
    property: &str,
    path: &str,
    next: UiValue,
    source: ChangeSource,
) {
    if value(data, path) != Some(&next)
        && tree.edit_bound_value(
            node,
            property,
            ValueEdit {
                mode: EditMode::Absolute(next.clone()),
                phase: EditPhase::Commit,
                trigger: CommitPolicy::Change,
                source_kind: source,
            },
        )
    {
        // Subsequent edges in the same batch use the edited value before ECS applies it.
        set(data, path, next);
    }
}

fn is_callsign(tree: &UiTree, node: NodeId) -> bool {
    tree.key(node) == Some("callsign")
}

fn confirms(event: &InputEvent) -> bool {
    matches!(event, InputEvent::Confirm { .. })
        || plain_key(event, KeyCode::Enter)
        || plain_key(event, KeyCode::Space)
}

fn adjustment_direction(event: &InputEvent, gamepad_adjusting: bool) -> Option<NavDirection> {
    match event {
        InputEvent::KeyDown {
            stroke:
                KeyStroke {
                    key: KeyCode::Arrow(direction @ (NavDirection::Left | NavDirection::Right)),
                    modifiers,
                    ..
                },
            ..
        } if !modifiers.shortcut() => Some(*direction),
        InputEvent::Navigate {
            direction,
            device: ActiveInputDevice::Gamepad,
            ..
        } if gamepad_adjusting => Some(*direction),
        _ => None,
    }
}

fn plain_key(event: &InputEvent, key: KeyCode) -> bool {
    matches!(event, InputEvent::KeyDown { stroke, repeat: false }
        if stroke.key == key && !stroke.modifiers.shortcut())
}

fn bounded_commit(tree: &UiTree, node: NodeId, text: &str) -> String {
    let draft = tree.text_edit(node).map_or("", |edit| edit.draft());
    let replaced = tree
        .marked_range_utf16(node)
        .or_else(|| tree.selected_range_utf16(node))
        .and_then(|range| tree.text_for_range_utf16(node, range))
        .map_or(0, |text| text.chars().count());
    let remaining =
        CALLSIGN_MAX_CHARS.saturating_sub(draft.chars().count().saturating_sub(replaced));
    text.chars()
        .filter(|&ch| !ch.is_control() && !matches!(ch, '\u{2028}' | '\u{2029}'))
        .take(remaining)
        .collect()
}

fn trigger(
    tree: &mut UiTree,
    data: &mut DataStore,
    node: NodeId,
    name: &str,
    source: ChangeSource,
) {
    let action = data.action_interner_mut().intern(name);
    tree.emit_action(UiAction::Trigger {
        source: node,
        action,
        payload: None,
        source_kind: source,
    });
}
