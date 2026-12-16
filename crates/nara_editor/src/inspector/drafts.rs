use super::*;

impl InspectorPanel {
    pub fn review_drafts(&mut self, ws: &mut Workspace) {
        let Some(((selection, _), draft)) =
            self.pending_drafts
                .iter()
                .min_by_key(|((target, _), draft)| {
                    (
                        Some(target) != self.selection_snapshot.as_ref(),
                        draft.stamp.id,
                        &target.targets,
                    )
                })
        else {
            return;
        };
        if ws.session().gesture_active() {
            return;
        }
        if ws.active_tab().id != draft.stamp.id && !ws.switch_tab(draft.stamp.id) {
            return;
        }
        self.pinned = false;
        self.pinned_selection.clear();
        ws.select(selection.targets.iter().copied());
    }

    /// Text changes stay outside the document until Enter or Apply.
    pub fn edit_draft(
        &mut self,
        store: &mut DataStore,
        path: fret_data::PathId,
        text: Option<&str>,
    ) -> bool {
        let bound = match controls::row_binding(store, path) {
            Some((index, "value_text")) => {
                let Some(field) = self.field_at(store, index) else {
                    return false;
                };
                Some(field.clone())
            }
            None if store.resolve_path(path) == Some("nara.inspector.entity_name") => None,
            _ => return false,
        };
        self.record_text(store, bound.as_ref(), text);
        true
    }

    pub(in crate::inspector) fn record_text(
        &mut self,
        store: &mut DataStore,
        bound: Option<&BoundField>,
        text: Option<&str>,
    ) {
        let (Some(stamp), Some(selection)) = (self.last_revision, self.selection_snapshot.clone())
        else {
            return;
        };
        let key = bound.map_or((selection, None), BoundField::draft_key);
        let original = bound.map_or(&self.expected_name, |field| &field.initial_text);
        if let Some(text) = text.filter(|text| *text != original) {
            let draft = self.pending_drafts.entry(key).or_insert_with(|| Draft {
                stamp,
                original_name: bound.is_none().then(|| original.clone()),
                expected: bound.map_or_else(Vec::new, |field| field.expected.clone()),
                text: String::new(),
            });
            // The key includes the document and ordered selection. Only new input
            // can resume a stale draft after all of its original values match.
            if draft.stamp != stamp
                && draft.stamp.id == stamp.id
                && draft.text != text
                && bound.map_or_else(
                    || draft.original_name.as_ref() == Some(original),
                    |field| field.expected == draft.expected,
                )
            {
                draft.stamp = stamp;
            }
            text.clone_into(&mut draft.text);
        } else {
            self.pending_drafts.remove(&key);
        }
        self.sync_draft_status(store);
    }

    pub fn submit_field(&mut self, store: &mut DataStore, ws: &mut Workspace, row: &str) -> bool {
        let Some(bound) = self.fields.get(row) else {
            return false;
        };
        self.submit(store, ws, vec![bound.draft_key()])
    }

    pub fn commit_entity_name(&mut self, store: &mut DataStore, ws: &mut Workspace) -> bool {
        let Some(selection) = self.selection_snapshot.clone() else {
            return false;
        };
        self.submit(store, ws, vec![(selection, None)])
    }

    pub fn apply_pending_drafts(&mut self, store: &mut DataStore, ws: &mut Workspace) -> bool {
        let Some(selection) = self.selection_snapshot.clone() else {
            return false;
        };
        let keys: Vec<_> = self
            .pending_drafts
            .keys()
            .filter(|key| key.0 == selection)
            .cloned()
            .collect();
        if keys.is_empty() {
            self.review_drafts(ws);
            return self.has_drafts();
        }
        self.submit(store, ws, keys)
    }

    fn submit(&mut self, store: &mut DataStore, ws: &mut Workspace, keys: Vec<DraftKey>) -> bool {
        let mut commands = Vec::new();
        for key in &keys {
            let Some(draft) = self.pending_drafts.get(key) else {
                return false;
            };
            match self.draft_command(ws.session(), key, draft) {
                Ok(Some(command)) => commands.push(command),
                Ok(None) => {}
                Err(error) => {
                    set_str(store, "nara.inspector.notice", error);
                    return false;
                }
            }
        }
        if keys.is_empty() || (!commands.is_empty() && !ws.apply(EditorCommand::Batch(commands))) {
            return false;
        }
        for key in keys {
            self.pending_drafts.remove(&key);
        }
        set_str(store, "nara.inspector.notice", "");
        self.sync_draft_status(store);
        true
    }

    fn draft_command(
        &self,
        session: &EditorSession,
        key: &DraftKey,
        draft: &Draft,
    ) -> Result<Option<EditorCommand>, String> {
        if draft.stamp != session.stamp()
            || (!self.pinned && key.0.targets != session.selection().entities())
        {
            return Err(target::CHANGED.into());
        }
        let Some(field) = &key.1 else {
            return key
                .0
                .rename_command(
                    session,
                    draft.original_name.as_deref().ok_or(target::CHANGED)?,
                    draft.text.clone(),
                )
                .map_err(str::to_owned);
        };
        let bound = self
            .fields
            .values()
            .find(|bound| {
                bound.target.key == *field
                    && bound.target.selection == key.0
                    && bound.expected == draft.expected
            })
            .ok_or(target::CHANGED)?;
        let value = match bound.kind {
            FieldWidgetKind::Color => bound
                .color_seed
                .ok_or("Color field unavailable")?
                .parse_hex_or_rgba(&draft.text)?,
            _ => parse_field_text(&bound.target.shape, &draft.text)?,
        };
        bound.target.command(session, &draft.expected, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;

    #[test]
    fn only_fresh_input_resumes_an_unchanged_name() {
        let (_project, mut ws) = crate::workspace::fixture();
        let mut panel = InspectorPanel::default();
        let mut store = DataStore::new();
        InspectorPanel::seed(&mut store);
        let other = ws.create(Vec2::ONE, None, None).unwrap();
        let id = ws.create(Vec2::ZERO, None, None).unwrap();
        panel.sync(&mut store, &ws, false, false);
        panel.record_text(&mut store, None, Some("Draft"));
        assert!(ws.apply(EditorCommand::Rename {
            entity: other,
            name: "Unrelated".into()
        }));
        panel.sync(&mut store, &ws, false, true);
        panel.record_text(&mut store, None, Some("Draft"));
        assert!(!panel.commit_entity_name(&mut store, &mut ws));
        panel.record_text(&mut store, None, Some("Fresh input"));
        assert!(panel.commit_entity_name(&mut store, &mut ws));
        assert_eq!(
            ws.session()
                .preview_scene()
                .entities
                .iter()
                .find(|e| e.id == id)
                .unwrap()
                .name,
            "Fresh input"
        );
        assert_eq!(panel.draft_count(), 0);
    }

    #[test]
    fn retyping_cannot_overwrite_external_rename_or_replacement() {
        for recreate in [false, true] {
            let (_project, mut ws) = crate::workspace::fixture();
            let mut panel = InspectorPanel::default();
            let mut store = DataStore::new();
            InspectorPanel::seed(&mut store);
            let id = ws.create(Vec2::ZERO, None, None).unwrap();
            panel.sync(&mut store, &ws, false, false);
            panel.record_text(&mut store, None, Some("Draft"));
            if recreate {
                let mut row = ws
                    .session()
                    .preview_scene()
                    .entities
                    .iter()
                    .find(|e| e.id == id)
                    .unwrap()
                    .clone();
                row.name = "External".into();
                assert!(ws.apply(EditorCommand::Delete(vec![id])));
                panel.sync(&mut store, &ws, false, true);
                assert!(!panel.commit_entity_name(&mut store, &mut ws));
                assert!(ws.apply(EditorCommand::Create(row)));
                ws.select([id]);
            } else {
                assert!(ws.apply(EditorCommand::Rename {
                    entity: id,
                    name: "External".into()
                }));
            }
            panel.sync(&mut store, &ws, false, true);
            panel.record_text(&mut store, None, Some("Fresh input"));
            assert!(!panel.commit_entity_name(&mut store, &mut ws));
            assert_eq!(
                ws.session()
                    .preview_scene()
                    .entities
                    .iter()
                    .find(|e| e.id == id)
                    .unwrap()
                    .name,
                "External"
            );
            assert_eq!(panel.draft_count(), 1);
        }
    }

    #[test]
    fn multi_field_resume_checks_the_entire_selection_and_each_value() {
        let (_project, mut ws) = crate::workspace::fixture();
        let mut panel = InspectorPanel::default();
        let mut store = DataStore::new();
        InspectorPanel::seed(&mut store);
        let a = ws.create(Vec2::ZERO, None, None).unwrap();
        let b = ws.create(Vec2::ONE, None, None).unwrap();
        let c = ws.create(Vec2::ONE, None, None).unwrap();
        let row = "nara.Transform2d::rotation";
        ws.select([a, b]);
        panel.sync(&mut store, &ws, false, true);
        let type_value = |panel: &mut InspectorPanel, store: &mut DataStore, text: &str| {
            let field = panel.fields[row].clone();
            panel.record_text(store, Some(&field), Some(text));
        };
        type_value(&mut panel, &mut store, "1");
        ws.select([a, c]);
        panel.sync(&mut store, &ws, false, true);
        assert!(!panel.submit_field(&mut store, &mut ws, row));
        ws.select([a, b]);
        assert!(ws.apply(EditorCommand::Rename {
            entity: c,
            name: "Unrelated".into()
        }));
        panel.sync(&mut store, &ws, false, true);
        type_value(&mut panel, &mut store, "2");
        assert!(panel.submit_field(&mut store, &mut ws, row));
        panel.sync(&mut store, &ws, false, true);
        type_value(&mut panel, &mut store, "3");
        assert!(ws.apply(EditorCommand::SetField {
            entities: vec![b],
            component: nara_reflect::ComponentTypeId::new("nara.Transform2d"),
            path: ComponentFieldPath::from_fields(["rotation"]),
            value: ComponentValue::f64(4.).unwrap()
        }));
        panel.sync(&mut store, &ws, false, true);
        type_value(&mut panel, &mut store, "5");
        assert!(!panel.submit_field(&mut store, &mut ws, row));
        assert_eq!(panel.draft_count(), 1);
    }
}
