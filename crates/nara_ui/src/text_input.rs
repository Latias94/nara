use nara_ecs::{Component, Entity, Mut, Query, ResMut, Resource, World};
use nara_input::{
    ButtonTransitionPhase::Pressed, GamepadButton, GamepadInputKind, ImeEventKind, InputEdgeKind,
    KeyCode, MouseButton,
};

use crate::{
    UiBorder, UiBrush, UiColorRole, UiDimension, UiEdges, UiNode, UiOverflow, UiStyle,
    UiStyleError, UiTextOverflow,
    kernel::{UiNode as PaintNode, UiPoint, UiPreparedText, UiRect, UiText, UiVisual},
    text::{TextEdit, TextEditOutcome, TextEditor, TextEngine, TextRect},
};

const TEXT_SIZE: f32 = 16.0;

#[cfg(test)]
mod tests;

fn default_field_node() -> UiNode {
    UiNode::new(
        UiStyle::flex()
            .with_width(UiDimension::Percent(1.0))
            .with_height(UiDimension::Px(32.0))
            .with_flex_shrink(0.0)
            .with_padding(UiEdges::symmetric(10.0, 5.0).expect("valid text input padding")),
    )
}

/// A single-line field. `value` contains committed text. A live preedit remains in the editor.
#[derive(Debug, Clone, PartialEq, Eq, Component)]
#[require(UiNode = default_field_node(), TextInputState)]
pub struct UiTextInput {
    pub value: String,
    pub placeholder: String,
    /// Optional limit on committed Unicode scalar values.
    pub max_chars: Option<usize>,
    pub enabled: bool,
}

impl Default for UiTextInput {
    fn default() -> Self {
        Self {
            value: String::new(),
            placeholder: String::new(),
            max_chars: None,
            enabled: true,
        }
    }
}

#[derive(Default, Component)]
pub(crate) struct TextInputState {
    editor: Option<TextEditor>,
    field_width: f32,
    scroll_x: f32,
}

#[derive(Resource)]
pub(crate) struct UiTextEngine(pub(crate) TextEngine);

#[derive(Clone, Copy, Default)]
pub(crate) struct TextInputModifiers {
    pub(crate) shift: bool,
    pub(crate) control: bool,
}

#[derive(Default)]
pub(crate) struct TextInputOutcome {
    pub(crate) handled: bool,
    pub(crate) changed: bool,
    pub(crate) submitted: bool,
    pub(crate) blur: bool,
}

pub(crate) fn prepare_text_inputs(
    mut engine: ResMut<UiTextEngine>,
    mut inputs: Query<(&UiNode, &UiTextInput, &mut TextInputState)>,
) {
    for (node, input, mut state) in &mut inputs {
        if state
            .editor
            .as_ref()
            .is_none_or(|editor| editor.text() != input.value)
        {
            state.editor = TextEditor::new(&mut engine.0, &input.value, TEXT_SIZE).ok();
            state.scroll_x = 0.0;
        } else {
            state.sync_fonts(&mut engine.0);
            if let Some(editor) = &mut state.editor
                && !input.enabled
                && editor.is_composing()
            {
                let _ = editor.edit(&mut engine.0, &TextEdit::CancelComposition);
            }
        }
        let padding = node.style().padding();
        state.reveal_caret(padding.left() + padding.right());
    }
}

pub(crate) fn edit_text_input(
    world: &mut World,
    entity: Entity,
    kind: &InputEdgeKind,
    modifiers: TextInputModifiers,
    local_pointer: Option<UiPoint>,
    field_width: Option<f32>,
) -> TextInputOutcome {
    world.resource_scope(|world, mut engine: Mut<UiTextEngine>| {
        let mut fields = world.query::<(&UiNode, &mut UiTextInput, &mut TextInputState)>();
        let Ok((node, mut field, mut state)) = fields.get_mut(world, entity) else {
            return TextInputOutcome::default();
        };
        if !field.enabled {
            return TextInputOutcome::default();
        }
        let padding = node.style().padding();
        let state = &mut *state;
        let pointer = local_pointer.map(|point| {
            UiPoint::new(
                point.x() - padding.left() + state.scroll_x,
                point.y() - padding.top(),
            )
        });
        let Some(command) = command(kind, modifiers, pointer) else {
            return TextInputOutcome::default();
        };
        let mut outcome = TextInputOutcome {
            handled: true,
            blur: matches!(command, EditorCommand::Blur),
            ..Default::default()
        };
        state.sync_fonts(&mut engine.0);
        let Some(editor) = &mut state.editor else {
            return outcome;
        };
        let operation = match command {
            EditorCommand::Edit(operation) => operation,
            EditorCommand::Submit => {
                outcome.submitted = !editor.is_composing();
                return outcome;
            }
            EditorCommand::Blur => TextEdit::CancelComposition,
            EditorCommand::Consume => return outcome,
        };
        match edit_with_limit(editor, &mut engine.0, &operation, field.max_chars) {
            Some(edit) if edit.text_changed => {
                field.value = editor.text().to_owned();
                outcome.changed = true;
            }
            None if matches!(operation, TextEdit::Commit(_)) && editor.is_composing() => {
                let _ = editor.edit(&mut engine.0, &TextEdit::CancelComposition);
            }
            _ => {}
        }
        if let Some(width) = field_width {
            state.field_width = width;
        }
        state.reveal_caret(padding.left() + padding.right());
        outcome
    })
}

pub(crate) fn cancel_text_input(world: &mut World, entity: Entity) {
    world.resource_scope(|world, mut engine: Mut<UiTextEngine>| {
        let Some(mut state) = world.get_mut::<TextInputState>(entity) else {
            return;
        };
        state.sync_fonts(&mut engine.0);
        if let Some(editor) = &mut state.editor
            && editor.is_composing()
        {
            let _ = editor.edit(&mut engine.0, &TextEdit::CancelComposition);
        }
    });
}

impl TextInputState {
    fn sync_fonts(&mut self, engine: &mut TextEngine) {
        if let Some(editor) = &mut self.editor
            && !editor.uses_engine(engine)
            && editor.reconfigure_fonts(engine).is_err()
        {
            self.editor = None;
        }
    }

    fn reveal_caret(&mut self, horizontal_padding: f32) {
        let width = self.field_width - horizontal_padding;
        if !width.is_finite() || width <= 0.0 {
            return;
        }
        if let Some(editor) = &self.editor {
            let caret = editor.caret().unwrap_or_else(|| editor.ime_area());
            let left = self.scroll_x.max(caret.x1 - width).min(caret.x0);
            self.scroll_x = left.clamp(0.0, (editor.layout().width() + 1.0 - width).max(0.0));
        }
    }
}

fn edit_with_limit(
    editor: &mut TextEditor,
    engine: &mut TextEngine,
    operation: &TextEdit,
    max_chars: Option<usize>,
) -> Option<TextEditOutcome> {
    if let Some(max_chars) = max_chars
        && matches!(
            operation,
            TextEdit::Insert(_) | TextEdit::Commit(_) | TextEdit::Undo | TextEdit::Redo
        )
    {
        let mut candidate = editor.clone();
        let outcome = candidate.edit(engine, operation).ok()?;
        if outcome.text_changed {
            let count = candidate.text().chars().count();
            if count > max_chars && count > editor.text().chars().count() {
                return None;
            }
        }
        *editor = candidate;
        Some(outcome)
    } else {
        editor.edit(engine, operation).ok()
    }
}

enum EditorCommand {
    Edit(TextEdit),
    Submit,
    Blur,
    Consume,
}

fn command(
    kind: &InputEdgeKind,
    modifiers: TextInputModifiers,
    point: Option<UiPoint>,
) -> Option<EditorCommand> {
    let TextInputModifiers { shift, control } = modifiers;
    let edit = match kind {
        InputEdgeKind::Key {
            key,
            phase: Pressed,
        } => match key {
            KeyCode::ArrowLeft => TextEdit::MoveLeft {
                extend: shift,
                word: control,
            },
            KeyCode::ArrowRight => TextEdit::MoveRight {
                extend: shift,
                word: control,
            },
            KeyCode::Home => TextEdit::Home { extend: shift },
            KeyCode::End => TextEdit::End { extend: shift },
            KeyCode::Backspace => TextEdit::Backspace,
            KeyCode::Delete => TextEdit::Delete,
            KeyCode::KeyA if control => TextEdit::SelectAll,
            KeyCode::KeyZ if control && !shift => TextEdit::Undo,
            KeyCode::KeyY | KeyCode::KeyZ if control => TextEdit::Redo,
            KeyCode::Enter | KeyCode::NumpadEnter => return Some(EditorCommand::Submit),
            KeyCode::Escape => return Some(EditorCommand::Blur),
            KeyCode::Space => return Some(EditorCommand::Consume),
            _ => return None,
        },
        InputEdgeKind::Gamepad {
            kind:
                GamepadInputKind::Button {
                    button: GamepadButton::East,
                    phase: Pressed,
                },
            ..
        } => {
            return Some(EditorCommand::Blur);
        }
        InputEdgeKind::Gamepad {
            kind:
                GamepadInputKind::Button {
                    button: GamepadButton::South,
                    phase: Pressed,
                },
            ..
        } => {
            return Some(EditorCommand::Submit);
        }
        InputEdgeKind::Text(text) if !control => TextEdit::Insert(text.clone()),
        InputEdgeKind::Text(_) | InputEdgeKind::Ime(ImeEventKind::Enabled) => {
            return Some(EditorCommand::Consume);
        }
        InputEdgeKind::Ime(ImeEventKind::Preedit { text, cursor }) => TextEdit::Preedit {
            text: text.clone(),
            cursor: *cursor,
        },
        InputEdgeKind::Ime(ImeEventKind::Commit(text)) if !text.is_empty() => {
            TextEdit::Commit(text.clone())
        }
        InputEdgeKind::Ime(ImeEventKind::Disabled | ImeEventKind::Commit(_)) => {
            TextEdit::CancelComposition
        }
        InputEdgeKind::PointerButton {
            button: MouseButton::Left,
            phase: Pressed,
            ..
        } => {
            let point = point?;
            TextEdit::Point {
                x: point.x(),
                y: point.y(),
                extend: shift,
            }
        }
        _ => return None,
    };
    Some(EditorCommand::Edit(edit))
}

pub(crate) fn project_text_input(
    world: &World,
    entity: Entity,
    mut node: PaintNode,
    focused: bool,
) -> Result<(PaintNode, Option<UiRect>), UiStyleError> {
    let Some(field) = world.get::<UiTextInput>(entity) else {
        return Ok((node, None));
    };
    let focused = focused && field.enabled;
    let mut visual = node
        .visual
        .take()
        .unwrap_or_else(|| UiVisual::role(UiColorRole::Panel));
    if focused {
        visual = visual.with_border(UiBorder::new(1.0, UiBrush::Role(UiColorRole::Focus))?);
    }
    node.visual = Some(visual);
    node.style = node.style.with_overflow(UiOverflow::Clip);
    let Some(state) = world
        .get::<TextInputState>(entity)
        .filter(|state| state.editor.is_some())
    else {
        return Ok((node, None));
    };
    let editor = state.editor.as_ref().unwrap();
    if editor.display_text().is_empty() && !focused {
        if !field.placeholder.is_empty() {
            let placeholder = UiText::new(field.placeholder.clone(), TEXT_SIZE)?
                .with_brush(UiBrush::Role(UiColorRole::SecondaryText))
                .with_overflow(UiTextOverflow::Clip);
            node = node.with_text(placeholder);
        }
        return Ok((node, None));
    }
    let offset = UiPoint::new(-state.scroll_x, 0.0);
    let brush = if field.enabled {
        UiColorRole::PrimaryText
    } else {
        UiColorRole::Disabled
    };
    let mut text = UiPreparedText::new(editor.paint_snapshot())
        .with_draw_offset(offset)
        .with_brush(UiBrush::Role(brush))
        .with_semantic_text(field.value.clone());
    if focused {
        text = text.with_editing_decoration(
            editor.selection_rects().to_vec(),
            editor.caret(),
            editor.composition_rects().to_vec(),
        );
    }
    let caret = focused
        .then(|| caret_rect(editor, offset, node.style.padding()))
        .flatten();
    Ok((node.with_prepared_text(text), caret))
}

fn caret_rect(editor: &TextEditor, offset: UiPoint, padding: crate::UiEdges) -> Option<UiRect> {
    let TextRect { x0, y0, x1, y1 } = editor.caret().unwrap_or_else(|| editor.ime_area());
    UiRect::from_origin_size(
        padding.left() + offset.x() + x0,
        padding.top() + offset.y() + y0,
        (x1 - x0).max(1.0),
        (y1 - y0).max(1.0),
    )
}
