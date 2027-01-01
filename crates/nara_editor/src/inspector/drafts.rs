use super::*;

impl InspectorPanel {
    pub(crate) fn record_authoring_state(
        &self,
        ws: &Workspace,
        state: &mut nara_editor_core::editor_ipc::AuthoringEditorState,
    ) {
        for ((_, key), draft) in &self.pending_drafts {
            let field = key.as_ref().map_or_else(
                || "Entity name".to_owned(),
                |key| format!("{}::{}", key.component, key.full_path()),
            );
            ws.record_draft(state, draft.stamp.id, &field);
        }
        use nara_editor_core::editor_ipc::AuthoringConflictKind as Kind;
        let root = &ws.project.manifest().paths.assets;
        if self.import.dirty()
            && let Some(path) = &self.import.selection
        {
            state.asset_edit(&format!("{root}/{path}"), Kind::InspectorDraft);
        }
        for (path, dirty, history) in [
            (
                &self.animation.selection,
                self.animation.dirty(),
                self.animation
                    .editor
                    .as_ref()
                    .is_some_and(|e| e.can_undo() || e.can_redo()),
            ),
            (
                &self.flipbook.selection,
                self.flipbook.dirty(),
                self.flipbook
                    .editor
                    .as_ref()
                    .is_some_and(|e| e.can_undo() || e.can_redo()),
            ),
        ] {
            if let Some(path) = path
                && (dirty || history)
            {
                let path = format!("{root}/{path}");
                if dirty {
                    state.asset_edit(&path, Kind::DirtyTab);
                    state.asset_edit(&path, Kind::InspectorDraft);
                }
                if history {
                    state.asset_edit(&path, Kind::UndoHistoryConflict);
                }
            }
        }
    }

    pub fn review_drafts(&mut self, ws: &mut Workspace) {
        if self.import.dirty() || self.animation_pending() {
            self.follow_selection();
            ws.select([]);
            return;
        }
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
                binding: bound.map(|field| (field.target.clone(), field.color_seed)),
                rejected: false,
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
            if draft.text != text {
                draft.rejected = false;
                text.clone_into(&mut draft.text);
            }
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
        if let Err(error) = ws.check_document_write(ws.active_tab().id) {
            set_str(store, "nara.inspector.notice", error.to_string());
            ws.warn(error.to_string());
            return false;
        }
        let mut commands = Vec::new();
        for key in &keys {
            let Some(draft) = self.pending_drafts.get(key) else {
                return false;
            };
            match self.draft_command(ws.session(), key, draft) {
                Ok(Some(command)) => commands.push(command),
                Ok(None) => {}
                Err(error) => {
                    if let Some(draft) = self.pending_drafts.get_mut(key) {
                        draft.rejected = true;
                    }
                    self.sync(store, ws, self.last_floating, true);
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
        let (target, color) = draft.binding.as_ref().ok_or(target::CHANGED)?;
        if target.key != *field || target.selection != key.0 {
            return Err(target::CHANGED.into());
        }
        let value = match color {
            Some(seed) => seed.parse_hex_or_rgba(&draft.text)?,
            None => parse_field_text(&target.shape, &draft.text)?,
        };
        target.command(session, &draft.expected, value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec2;

    #[test]
    fn field_feedback_tracks_invalid_drafts_and_corrections() {
        let (_project, mut ws) = crate::workspace::fixture();
        let mut panel = InspectorPanel::default();
        let mut store = DataStore::new();
        InspectorPanel::seed(&mut store);
        crate::inspector::tests::ordered_entity(&mut ws, Vec2::ONE);
        panel.sync(&mut store, &ws, false, true);
        let row = "nara.RenderOrder2d::sub_order";
        let field = panel.fields[row].clone();
        let state = |store: &DataStore| {
            let rows = store
                .get(store.find_path("nara.inspector.rows").unwrap())
                .unwrap();
            rows.as_list()
                .unwrap()
                .iter()
                .filter_map(UiValue::as_object)
                .find(|item| item["id"].as_str() == Some(row))
                .unwrap()["field_state"]
                .clone()
        };
        panel.record_text(&mut store, Some(&field), Some("invalid"));
        panel.sync(&mut store, &ws, false, true);
        assert_eq!(state(&store).as_str(), Some("Pending"));
        assert!(!panel.submit_field(&mut store, &mut ws, row));
        assert_eq!(state(&store).as_str(), Some("Rejected"));
        panel.record_text(&mut store, Some(&field), Some("1.5"));
        panel.sync(&mut store, &ws, false, true);
        assert_eq!(state(&store).as_str(), Some("Pending"));
        assert!(panel.submit_field(&mut store, &mut ws, row));
        panel.sync(&mut store, &ws, false, true);
        assert_eq!(state(&store).as_str(), Some("Authored"));
    }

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
        let a = crate::inspector::tests::ordered_entity(&mut ws, Vec2::ZERO);
        let b = crate::inspector::tests::ordered_entity(&mut ws, Vec2::ONE);
        let c = crate::inspector::tests::ordered_entity(&mut ws, Vec2::ONE);
        let row = "nara.RenderOrder2d::sub_order";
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
            component: nara_reflect::ComponentTypeId::new("nara.RenderOrder2d"),
            path: ComponentFieldPath::from_fields(["sub_order"]),
            value: ComponentValue::f64(4.).unwrap()
        }));
        panel.sync(&mut store, &ws, false, true);
        type_value(&mut panel, &mut store, "5");
        assert!(!panel.submit_field(&mut store, &mut ws, row));
        assert_eq!(panel.draft_count(), 1);
    }
}

#[cfg(test)]
#[test]
fn collapsed_section_retains_its_draft_binding() {
    let (_root, mut ws) = crate::workspace::fixture();
    let entity = crate::inspector::tests::ordered_entity(&mut ws, nara_core::Vec2::ZERO);
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, true);
    let key = "nara.RenderOrder2d::sub_order";
    let bound = panel.fields[key].clone();
    panel.record_text(&mut store, Some(&bound), Some("1.25"));
    panel.toggle_section("nara.RenderOrder2d");
    panel.sync(&mut store, &ws, false, true);
    assert!(!panel.fields.contains_key(key));
    assert!(panel.apply_pending_drafts(&mut store, &mut ws));
    assert_eq!(panel.draft_count(), 0);
    assert_eq!(
        ws.session()
            .preview_scene()
            .entities
            .iter()
            .find(|e| e.id == entity)
            .unwrap()
            .typed::<nara_scene::spatial::RenderOrder2d>()
            .unwrap()
            .unwrap()
            .sub_order,
        1.25
    );
}

#[cfg(test)]
#[test]
fn inline_collider_text_drafts_save_cook_and_undo_as_a_batch() {
    use nara_reflect::Schema;
    let root = crate::workspace::copy_vault_project();
    let mut ws = Workspace::open(
        root.path(),
        nara_project::workflow::ProjectTrust::Untrusted,
        None,
    )
    .unwrap();
    let id = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|e| e.name == "Maintenance station")
        .unwrap()
        .id;
    ws.select([id]);
    let file = ws.session().document().path().unwrap().to_owned();
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed(&mut store);
    let cases: &[(&str, &[(&str, &str)])] = &[
        ("convex_hull", &[("vertices", "0 0 0; 1 0 0; 0 1 0; 0 0 1")]),
        (
            "trimesh",
            &[("vertices", "0 0 0; 1 0 0; 0 1 0"), ("indices", "0,1 2")],
        ),
        (
            "heightfield",
            &[
                ("heightfield_rows", "2"),
                ("heightfield_columns", "2"),
                ("heights", "0 1, 2 3"),
            ],
        ),
    ];
    for &(shape, values) in cases {
        assert!(ws.apply(EditorCommand::SetField {
            entities: vec![id],
            component: ComponentTypeId::new(Collider3dSource::COMPONENT_ID),
            path: ComponentFieldPath::from_fields(["shape"]),
            value: ComponentValue::String(shape.into())
        }));
        panel.sync(&mut store, &ws, false, true);
        let before = ws.session().preview_scene().clone();
        for &(field, text) in values {
            let bound = panel.fields[&format!("nara.Collider3dSource::{field}")].clone();
            let bad = match field {
                "vertices" => Some("1 2 3; 0 1"),
                "heights" => Some("1 inf"),
                "indices" => Some("0 1 -1"),
                _ => None,
            };
            if let Some(bad) = bad {
                panel.record_text(&mut store, Some(&bound), Some(bad));
                assert!(!panel.apply_pending_drafts(&mut store, &mut ws));
                assert_eq!(ws.session().preview_scene(), &before);
            }
            panel.record_text(&mut store, Some(&bound), Some(text));
        }
        assert!(
            panel.apply_pending_drafts(&mut store, &mut ws),
            "{shape} notice={:?} console={:?}",
            crate::panels::get_str(&store, "nara.inspector.notice"),
            ws.console
                .entries()
                .iter()
                .map(|e| &e.message)
                .collect::<Vec<_>>()
        );
        let saved = ws.save(0);
        assert!(
            saved.failures.is_empty() && saved.cook_diagnostics.is_empty(),
            "{saved:?}"
        );
        let opened = nara_editor_core::EditorDocument::open(&file).unwrap();
        nara_scene::cook::cook_scene(opened.scene(), &Default::default(), |_| {
            nara_editor_core::EditorDocument::open(file.with_file_name("work-light.prefab.ron"))
                .map(|d| d.scene().clone())
        })
        .unwrap();
        let complete = ws.session().preview_scene().clone();
        panel.sync(&mut store, &ws, false, true);
        for &(field, _) in values {
            let b = &panel.fields[&format!("nara.Collider3dSource::{field}")];
            assert_eq!(
                parse_field_text(&b.target.shape, &b.initial_text).unwrap(),
                b.expected[0].clone().unwrap()
            );
        }
        assert!(ws.undo());
        assert_eq!(ws.session().preview_scene(), &before);
        assert!(ws.redo());
        assert_eq!(ws.session().preview_scene(), &complete);
        assert!(ws.undo());
        assert!(ws.undo());
    }
}
