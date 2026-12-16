use super::*;
use fret_core::EditMode;

const AXES: [&str; 4] = ["x", "y", "z", "w"];

pub(super) fn vector_size(shape: &ComponentValueShape) -> Option<usize> {
    let ComponentValueShape::Record { members } = shape else {
        return None;
    };
    let size = members.len();
    ((2..=4).contains(&size)
        && AXES[..size].iter().all(|axis| {
            members
                .iter()
                .any(|m| m.name == *axis && m.shape.value_kind() == ComponentValueKind::F64)
        }))
    .then_some(size)
}

/// Split ordinary records into independently editable leaves. Keep vectors and
/// colors intact so their override and live-value actions address the whole field.
pub(super) fn leaves(
    shape: &ComponentValueShape,
) -> Vec<(ComponentFieldPath, &ComponentValueShape)> {
    fn visit<'a>(
        shape: &'a ComponentValueShape,
        path: &mut Vec<String>,
        result: &mut Vec<(ComponentFieldPath, &'a ComponentValueShape)>,
    ) {
        if let ComponentValueShape::Record { members } = shape
            && !members.is_empty()
            && vector_size(shape).is_none()
            && !(members.len() == 4
                && ["r", "g", "b", "a"].iter().all(|key| {
                    members
                        .iter()
                        .any(|m| m.name == *key && m.shape.value_kind() == ComponentValueKind::F64)
                }))
        {
            for m in members {
                path.push(m.name.clone());
                visit(&m.shape, path, result);
                path.pop();
            }
        } else {
            result.push((ComponentFieldPath::from_fields(path.iter().cloned()), shape));
        }
    }
    let mut result = Vec::new();
    visit(shape, &mut Vec::new(), &mut result);
    result
}

pub(super) fn uniform_number(values: &[Option<ComponentValue>], axis: Option<&str>) -> UiValue {
    let mut projected = values.iter().map(|v| {
        let value = v.as_ref()?;
        numeric::displayed(if let Some(key) = axis {
            value.get(key)?
        } else {
            value
        })
    });
    match projected.next() {
        Some(Some(first)) if projected.all(|v| v == Some(first)) => UiValue::F64(first),
        _ => UiValue::Null,
    }
}

pub(super) fn label(name: &str) -> String {
    let mut result = String::new();
    let mut previous = None;
    for ch in name.chars() {
        if ch == '_' || ch == '.' {
            result.push(' ');
        } else {
            if ch.is_uppercase() && previous.is_some_and(char::is_lowercase) {
                result.push(' ');
            }
            if result.is_empty() {
                result.extend(ch.to_uppercase());
            } else {
                result.push(ch);
            }
        }
        previous = Some(ch);
    }
    result.replace("2d", " 2D").replace("3d", " 3D")
}

impl BoundField {
    fn edited_value(
        &self,
        current: &ComponentValue,
        port: &str,
        mode: &EditMode,
    ) -> Result<ComponentValue, String> {
        let number = |baseline| {
            mode.apply_to(&UiValue::F64(baseline))
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite())
                .ok_or_else(|| "Enter a finite number".to_owned())
        };
        let port = if port == "w_axis" { "w" } else { port };
        match (self.kind, port) {
            (FieldWidgetKind::Number, "number") => {
                let next =
                    number(numeric::displayed(current).ok_or("Number outside scrub range")?)?;
                parse_field_text(
                    &self.target.shape,
                    &numeric::draft_text(&self.target.shape, next),
                )
            }
            (FieldWidgetKind::Vector(_), axis) if AXES.contains(&axis) => {
                let next = number(
                    current
                        .get(axis)
                        .and_then(ComponentValue::as_f64)
                        .ok_or("Missing vector axis")?,
                )?;
                let mut value = current.clone();
                value
                    .set_path(
                        &ComponentFieldPath::from_fields([axis]),
                        ComponentValue::f64(next).map_err(|e| e.to_string())?,
                    )
                    .map_err(|e| e.to_string())?;
                Ok(value)
            }
            (FieldWidgetKind::Enum, "choice") => {
                let EditMode::Absolute(choice) = mode else {
                    return Err("Select a variant".into());
                };
                parse_field_text(
                    &self.target.shape,
                    choice.as_str().ok_or("Select a variant")?,
                )
            }
            (FieldWidgetKind::Color, channel) => {
                let seed = ColorSeed::admit(std::iter::once(current), Some(current))
                    .ok_or("Invalid color")?;
                seed.change(channel, number)
            }
            _ => Err("Unknown inspector control".into()),
        }
    }

    // A scrub is one undo step. Relative edits use each entity's own baseline,
    // preserving untouched axes and differently valued members in a mixed selection.
    fn commands(
        &self,
        session: &EditorSession,
        port: &str,
        mode: &EditMode,
    ) -> Result<Vec<EditorCommand>, String> {
        let mut commands = Vec::new();
        for (&entity, expected) in self.target.selection.targets.iter().zip(&self.expected) {
            let value = self.edited_value(expected.as_ref().ok_or(target::CHANGED)?, port, mode)?;
            let mut target = self.target.clone();
            target.selection = Rc::new(Selection::for_entities(session, &[entity]));
            if let Some(command) = target.command(session, std::slice::from_ref(expected), value)? {
                commands.push(command);
            }
        }
        Ok(commands)
    }
}

impl InspectorPanel {
    pub fn commit_control(
        &self,
        store: &mut DataStore,
        workspace: &mut Workspace,
        path: &str,
        mode: &EditMode,
    ) -> bool {
        let Some((index, port)) = path
            .strip_prefix("nara.inspector.rows[")
            .and_then(|p| p.split_once("]."))
        else {
            return false;
        };
        if port == "value_text" {
            return false;
        }
        let bound = store
            .find_path("nara.inspector.rows")
            .and_then(|p| store.get(p))
            .and_then(UiValue::as_list)
            .and_then(|rows| rows.get(index.parse::<usize>().ok()?))
            .and_then(UiValue::as_object)
            .and_then(|row| row.get("id"))
            .and_then(UiValue::as_str)
            .and_then(|id| self.fields.get(id));
        let Some(bound) = bound else { return false };
        let session = workspace.session();
        if self.last_revision != Some(session.stamp())
            || (!self.pinned && bound.target.selection.targets != session.selection().entities())
        {
            set_str(store, "nara.inspector.notice", target::CHANGED);
            return true;
        }
        match bound.commands(session, port, mode) {
            Ok(commands) => {
                if !commands.is_empty() && !workspace.apply(EditorCommand::Batch(commands)) {
                    set_str(store, "nara.inspector.notice", "Could not apply this value");
                } else {
                    set_str(store, "nara.inspector.notice", "");
                }
            }
            Err(error) => set_str(store, "nara.inspector.notice", error),
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;
    use nara_scene::spatial::Transform2d;

    #[test]
    fn mixed_vector_scrubs_preserve_other_axes_and_undo_as_one_edit() {
        let (_copy, mut ws) = crate::workspace::fixture();
        let a = ws.create(Vec2::new(1., 2.), None, None).unwrap();
        let b = ws.create(Vec2::new(3., 4.), None, None).unwrap();
        ws.select([a, b]);
        let mut panel = InspectorPanel::default();
        let mut store = DataStore::new();
        InspectorPanel::seed(&mut store);
        panel.sync(&mut store, &ws, false, true);
        let rows = store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap();
        let index = rows
            .iter()
            .position(|r| {
                r.as_object().unwrap()["id"].as_str() == Some("nara.Transform2d::translation")
            })
            .unwrap();
        let row = rows[index].as_object().unwrap();
        assert_eq!(row["kind"].as_str(), Some("vec2"));
        assert_eq!(row["x"], UiValue::Null);
        assert_eq!(row["mixed"], UiValue::Bool(true));
        let path = format!("nara.inspector.rows[{index}].x");
        let positions = |ws: &Workspace| {
            [a, b].map(|id| {
                ws.session()
                    .preview_scene()
                    .entities
                    .iter()
                    .find(|e| e.id == id)
                    .unwrap()
                    .typed::<Transform2d>()
                    .unwrap()
                    .unwrap()
                    .translation
            })
        };
        let original = positions(&ws);
        assert!(panel.commit_control(&mut store, &mut ws, &path, &EditMode::RelativeDelta(2.)));
        let moved = original.map(|p| p + Vec2::new(2., 0.));
        assert_eq!(positions(&ws), moved);
        assert!(ws.undo());
        assert_eq!(positions(&ws), original);
        assert!(ws.redo());
        assert_eq!(positions(&ws), moved);
        panel.sync(&mut store, &ws, false, true);
        assert!(panel.commit_control(
            &mut store,
            &mut ws,
            &path,
            &EditMode::Absolute(UiValue::F64(7.))
        ));
        assert_eq!(positions(&ws), original.map(|p| Vec2::new(7., p.y)));
        assert_eq!(panel.draft_count(), 0);
    }

    #[test]
    fn enum_choices_use_tagged_values_and_reject_unlisted_variants() {
        let shape =
            ComponentValueShape::enum_variants(["Idle", "Active"].into_iter().enumerate().map(
                |(index, name)| nara_reflect::ComponentEnumVariant {
                    name: name.into(),
                    discriminant: index as u16,
                    payload: None,
                },
            ));
        let value = parse_field_text(&shape, "Active").unwrap();
        shape.validate_value(&value).unwrap();
        assert_eq!(value.get("Active"), Some(&ComponentValue::Null));
        assert!(parse_field_text(&shape, "Missing").is_err());
    }

    #[test]
    fn color_scrubs_round_trip_hex_and_keep_alpha() {
        let red = ColorSeed::default().parse_hex_or_rgba("#FF000080").unwrap();
        let seed = ColorSeed::admit([&red].into_iter(), Some(&red)).unwrap();
        let green = seed.change("hue", |_| Ok(120.)).unwrap();
        assert_eq!(
            ColorSeed::admit([&green].into_iter(), Some(&green))
                .unwrap()
                .format_hex_srgb(),
            "#00FF0080"
        );
        assert!(seed.parse_hex_or_rgba("#你你").is_err());
    }
}
