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
    pub fn edit_draft(&mut self, store: &mut DataStore, path: &str, text: Option<&str>) {
        if path == "nara.inspector.entity_name" {
            self.record_text(store, None, text);
            return;
        }
        let Some(index) = path
            .strip_prefix("nara.inspector.rows[")
            .and_then(|rest| rest.strip_suffix("].value_text"))
            .and_then(|number| number.parse::<usize>().ok())
        else {
            return;
        };
        let Some(bound) = store
            .find_path("nara.inspector.rows")
            .and_then(|p| store.get(p))
            .and_then(UiValue::as_list)
            .and_then(|rows| rows.get(index))
            .and_then(UiValue::as_object)
            .and_then(|row| row.get("id"))
            .and_then(UiValue::as_str)
            .and_then(|id| self.fields.get(id))
            .cloned()
        else {
            return;
        };
        self.record_text(store, Some(&bound), text);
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
            self.pending_drafts
                .entry(key)
                .or_insert_with(|| Draft {
                    stamp,
                    expected: bound.map_or_else(Vec::new, |field| field.expected.clone()),
                    text: String::new(),
                })
                .text = text.to_owned();
        } else {
            self.pending_drafts.remove(&key);
        }
        set_i64(
            store,
            "nara.inspector.draft_count",
            self.draft_count() as i64,
        );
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
        set_i64(
            store,
            "nara.inspector.draft_count",
            self.draft_count() as i64,
        );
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
                .rename_command(session, &self.expected_name, draft.text.clone())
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
            FieldWidgetKind::Color => {
                let shared = match agreement(&bound.expected) {
                    InspectorValue::Shared(v) => Some(v),
                    _ => None,
                };
                ColorSeed::admit(&bound.expected, shared.as_ref())
                    .ok_or("Color field unavailable")?
                    .parse_hex_or_rgba(&draft.text)?
            }
            _ => parse_field_text(bound.target.field.shape(), &draft.text)?,
        };
        bound.target.command(session, &draft.expected, value)
    }
}
