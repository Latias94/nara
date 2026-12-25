use super::*;
use fret_core::EditMode;
use fret_data::PathId;

pub(crate) fn row_binding(store: &DataStore, path: PathId) -> Option<(usize, &str)> {
    let (list, index, port) = store.row_field_binding(path)?;
    (store.resolve_path(list) == Some("nara.inspector.rows")).then_some((index, port))
}

#[derive(Debug, PartialEq)]
pub(crate) enum ControlResult {
    Accepted { canonical: Vec<UiValue> },
    Rejected(String),
    Conflict,
}

fn row(store: &DataStore, index: usize) -> Option<&UiValue> {
    store
        .get(store.find_path("nara.inspector.rows")?)?
        .as_list()?
        .get(index)
}

fn row_id(store: &DataStore, index: usize) -> Option<&str> {
    row(store, index)?.as_object()?.get("id")?.as_str()
}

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
pub(crate) fn leaves(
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
                let choice = choice.as_str().ok_or("Select a variant")?;
                let choices = self.target.field.choices();
                if !choices.is_empty() && !choices.iter().any(|option| option == choice) {
                    return Err("Select a listed variant".into());
                }
                parse_field_text(&self.target.shape, choice)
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
        edits: &[(&str, &EditMode)],
        preview: Option<ComponentValue>,
        linked: bool,
        mut rotation: Option<&mut [[f64; 3]]>,
    ) -> Result<Vec<EditorCommand>, String> {
        let mut commands = Vec::new();
        for (index, (&entity, expected)) in self
            .target
            .selection
            .targets
            .iter()
            .zip(&self.expected)
            .enumerate()
        {
            let mut value = preview
                .as_ref()
                .or(expected.as_ref())
                .cloned()
                .ok_or(target::CHANGED)?;
            if let Some(angles) = rotation.as_deref_mut() {
                value =
                    rotation::edit(&value, angles.get_mut(index).ok_or(target::CHANGED)?, edits)?;
            } else {
                for &(port, mode) in edits {
                    let mut next = self.edited_value(&value, port, mode)?;
                    if linked
                        && edits.len() == 1
                        && let FieldWidgetKind::Vector(size) = self.kind
                    {
                        let original = value
                            .get(port)
                            .and_then(ComponentValue::as_f64)
                            .ok_or("Missing scale axis")?;
                        let edited = next
                            .get(port)
                            .and_then(ComponentValue::as_f64)
                            .ok_or("Missing scale axis")?;
                        // A zero baseline has no ratio. Translate all axes by the edit delta.
                        for axis in AXES.iter().take(size).copied().filter(|axis| *axis != port) {
                            let other = value
                                .get(axis)
                                .and_then(ComponentValue::as_f64)
                                .ok_or("Missing scale axis")?;
                            let scaled = if original == 0.0 {
                                other + edited
                            } else {
                                other * (edited / original)
                            };
                            next.set_path(
                                &ComponentFieldPath::from_fields([axis]),
                                ComponentValue::f64(scaled).map_err(|e| e.to_string())?,
                            )
                            .map_err(|e| e.to_string())?;
                        }
                    }
                    value = next;
                }
            }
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
    pub(crate) fn toggle_link(&mut self, row: &str) -> bool {
        if !self.fields.get(row).is_some_and(|f| {
            !f.read_only
                && matches!(f.kind, FieldWidgetKind::Vector(2 | 3))
                && f.target
                    .key
                    .full_path()
                    .to_string()
                    .eq_ignore_ascii_case("scale")
        }) {
            return false;
        }
        if !self.linked_scales.remove(row) {
            self.linked_scales.insert(row.to_owned());
        }
        true
    }
    pub(crate) fn preview_channel(
        &self,
        store: &mut DataStore,
        path: PathId,
        mode: Option<&EditMode>,
    ) -> Option<()> {
        let (index, port) = row_binding(store, path)?;
        let bound = self.field_at(store, index)?;
        let seed = bound.color_seed?;
        if port == "value_text" {
            return None;
        }
        let draft = self
            .pending_drafts
            .get(&bound.draft_key())
            .and_then(|d| seed.parse_hex_or_rgba(&d.text).ok());
        let base = draft.as_ref().or(bound.expected.first()?.as_ref())?;
        let value = match mode {
            Some(mode) => bound.edited_value(base, port, mode).ok()?,
            None => base.clone(),
        };
        let color = ColorSeed::admit([&value].into_iter(), Some(&value))?.display_color();
        let (list, key_field, key, _) = store.row_projection(path)?;
        let (key_field, key) = (key_field.to_owned(), key.clone());
        let target = store.project_row(list, &key_field, &key, index, "swatch_color")?;
        let _ = store.set(target, UiValue::Color(color));
        Some(())
    }
    pub(super) fn field_at(&self, store: &DataStore, index: usize) -> Option<&BoundField> {
        self.fields.get(row_id(store, index)?)
    }

    pub(crate) fn commit_control(
        &mut self,
        store: &mut DataStore,
        workspace: &mut Workspace,
        index: usize,
        edits: &[(&str, &EditMode)],
    ) -> ControlResult {
        let result = match workspace.check_document_write(workspace.active_tab().id) {
            Ok(()) => self.apply_control(store, workspace, index, edits),
            Err(error) => ControlResult::Rejected(error.to_string()),
        };
        match &result {
            ControlResult::Accepted { .. } => set_str(store, "nara.inspector.notice", ""),
            ControlResult::Rejected(message) => set_str(store, "nara.inspector.notice", message),
            ControlResult::Conflict => {
                self.sync(store, workspace, self.last_floating, true);
                set_str(store, "nara.inspector.notice", target::CHANGED);
            }
        }
        result
    }

    fn apply_control(
        &mut self,
        store: &mut DataStore,
        workspace: &mut Workspace,
        index: usize,
        edits: &[(&str, &EditMode)],
    ) -> ControlResult {
        let Some(bound) = self.field_at(store, index) else {
            return ControlResult::Conflict;
        };
        let session = workspace.session();
        if bound.read_only
            || self.last_inspector_revision != workspace.extensions.catalog().inspector_revision()
            || self.last_revision != Some(session.stamp())
            || (!self.pinned && bound.target.selection.targets != session.selection().entities())
        {
            return ControlResult::Conflict;
        }
        let preview = if let Some(draft) = self.pending_drafts.get(&bound.draft_key())
            && bound.kind == FieldWidgetKind::Color
        {
            if draft.expected != bound.expected || draft.stamp != session.stamp() {
                return ControlResult::Conflict;
            }
            match bound
                .color_seed
                .expect("color field")
                .parse_hex_or_rgba(&draft.text)
            {
                Ok(value) => Some(value),
                Err(message) => return ControlResult::Rejected(message),
            }
        } else {
            None
        };
        let mut angles = (row_id(store, index) == Some("nara.Transform::rotation"))
            .then(|| self.rotation_degrees.clone());
        let commands = match bound.commands(
            session,
            edits,
            preview,
            row_id(store, index).is_some_and(|id| self.linked_scales.contains(id)),
            angles.as_deref_mut(),
        ) {
            Ok(commands) => commands,
            Err(error) if error == target::CHANGED || error == target::SELECTION_CHANGED => {
                return ControlResult::Conflict;
            }
            Err(error) => return ControlResult::Rejected(error),
        };
        if !commands.is_empty() && !workspace.apply(EditorCommand::Batch(commands)) {
            return ControlResult::Rejected("Could not apply this value".into());
        }
        self.pending_drafts.remove(&bound.draft_key());
        if let Some(angles) = angles {
            self.rotation_degrees = angles;
        }
        self.sync(store, workspace, self.last_floating, true);
        let canonical = edits
            .iter()
            .map(|(port, _)| {
                row(store, index)
                    .and_then(UiValue::as_object)
                    .and_then(|fields| fields.get(*port))
                    .cloned()
                    .unwrap_or(UiValue::Null)
            })
            .collect();
        ControlResult::Accepted { canonical }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;
    use nara_scene::spatial::Transform;

    #[test]
    fn euler_degrees_edit_quaternion_and_history_names_the_entity() {
        use nara_core::{Quat, Vec3};
        let (_copy, mut ws) = crate::workspace::fixture();
        let entity = ws.create_3d(Vec3::ONE).unwrap();
        assert!(ws.apply(EditorCommand::Rename {
            entity,
            name: "Station A".into()
        }));
        assert_eq!(
            ws.session().history_window(1).0[0],
            r#"Rename "New 3D Entity" -> "Station A""#
        );
        let mut panel = InspectorPanel::default();
        let mut store = DataStore::new();
        InspectorPanel::seed(&mut store);
        panel.sync(&mut store, &ws, false, true);
        let index = store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .position(|r| r.as_object().unwrap()["id"].as_str() == Some("nara.Transform::rotation"))
            .unwrap();
        let fields = row(&store, index).unwrap().as_object().unwrap();
        assert_eq!(fields["kind"].as_str(), Some("vec3"));
        assert!(fields["label"].as_str().unwrap().contains('°'));
        let before = ws.session().document().scene().clone();
        let edits = [
            ("x", &EditMode::Absolute(UiValue::F64(25.))),
            ("y", &EditMode::Absolute(UiValue::F64(100.))),
            ("z", &EditMode::Absolute(UiValue::F64(190.))),
        ];
        assert!(matches!(
            panel.commit_control(&mut store, &mut ws, index, &edits),
            ControlResult::Accepted { .. }
        ));
        let fields = row(&store, index).unwrap().as_object().unwrap();
        for (axis, angle) in [("x", 25.), ("y", 100.), ("z", 190.)] {
            assert!((fields[axis].as_f64().unwrap() - angle).abs() < 1e-3);
        }
        let actual = ws
            .session()
            .preview_scene()
            .entities
            .iter()
            .find(|r| r.id == entity)
            .unwrap()
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .rotation;
        let expected = Quat::from_rotation_z(190f32.to_radians())
            * Quat::from_rotation_y(100f32.to_radians())
            * Quat::from_rotation_x(25f32.to_radians());
        assert!(actual.dot(expected).abs() > 0.99999);
        assert_eq!(ws.session().history_window(1).0[0], r#"Rotate "Station A""#);
        assert!(ws.undo());
        assert_eq!(ws.session().document().scene(), &before);
    }

    #[test]
    fn scale_link_preserves_ratio_and_commits_one_edit() {
        let (_copy, mut ws) = crate::workspace::fixture();
        let entity = ws.create(Vec2::ZERO, None, None).unwrap();
        ws.select([entity]);
        let mut panel = InspectorPanel::default();
        let mut store = DataStore::new();
        InspectorPanel::seed(&mut store);
        panel.sync(&mut store, &ws, false, true);
        let id = "nara.Transform::scale";
        let index = store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .position(|row| row.as_object().unwrap()["id"].as_str() == Some(id))
            .unwrap();
        let scale = |ws: &Workspace| {
            ws.session()
                .preview_scene()
                .entities
                .iter()
                .find(|row| row.id == entity)
                .unwrap()
                .typed::<Transform>()
                .unwrap()
                .unwrap()
                .scale
        };
        assert!(matches!(
            panel.commit_control(
                &mut store,
                &mut ws,
                index,
                &[("x", &EditMode::Absolute(UiValue::F64(2.)))]
            ),
            ControlResult::Accepted { .. }
        ));
        assert!(panel.toggle_link(id));
        assert!(matches!(
            panel.commit_control(
                &mut store,
                &mut ws,
                index,
                &[("y", &EditMode::Absolute(UiValue::F64(3.)))]
            ),
            ControlResult::Accepted { .. }
        ));
        assert_eq!(scale(&ws), nara_core::Vec3::new(6., 3., 3.));
        assert!(ws.undo());
        assert_eq!(scale(&ws), nara_core::Vec3::new(2., 1., 1.));
    }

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
                r.as_object().unwrap()["id"].as_str() == Some("nara.Transform::translation")
            })
            .unwrap();
        let row = rows[index].as_object().unwrap();
        assert_eq!(row["kind"].as_str(), Some("vec3"));
        assert_eq!(row["x"], UiValue::Null);
        assert_eq!(row["mixed"], UiValue::Bool(true));
        let positions = |ws: &Workspace| {
            [a, b].map(|id| {
                ws.session()
                    .preview_scene()
                    .entities
                    .iter()
                    .find(|e| e.id == id)
                    .unwrap()
                    .typed::<Transform>()
                    .unwrap()
                    .unwrap()
                    .translation
            })
        };
        let original = positions(&ws);
        for invalid in [
            UiValue::Null,
            UiValue::Str("".into()),
            UiValue::F64(f64::NAN),
        ] {
            assert!(matches!(
                panel.commit_control(
                    &mut store,
                    &mut ws,
                    index,
                    &[("x", &EditMode::Absolute(invalid))]
                ),
                ControlResult::Rejected(_)
            ));
        }
        assert_eq!(
            panel.commit_control(
                &mut store,
                &mut ws,
                index,
                &[("x", &EditMode::RelativeDelta(2.))]
            ),
            ControlResult::Accepted {
                canonical: vec![UiValue::Null]
            }
        );
        let moved = original.map(|position| position + nara_core::Vec3::new(2., 0., 0.));
        assert_eq!(positions(&ws), moved);
        assert!(ws.undo());
        assert_eq!(positions(&ws), original);
        assert_eq!(
            panel.commit_control(
                &mut store,
                &mut ws,
                index,
                &[("x", &EditMode::RelativeDelta(2.))]
            ),
            ControlResult::Conflict
        );
        assert!(ws.redo());
        assert_eq!(positions(&ws), moved);
        panel.sync(&mut store, &ws, false, true);
        assert_eq!(
            panel.commit_control(
                &mut store,
                &mut ws,
                index,
                &[("x", &EditMode::Absolute(UiValue::F64(7.)))]
            ),
            ControlResult::Accepted {
                canonical: vec![UiValue::F64(7.)]
            }
        );
        assert_eq!(
            positions(&ws),
            original.map(|position| nara_core::Vec3::new(7., position.y, position.z))
        );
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
