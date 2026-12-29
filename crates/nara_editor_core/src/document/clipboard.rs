use super::*;

/// An immutable snapshot of authored rows, independent of selection and Undo history.
#[derive(Clone, Default)]
pub struct EditorClipboard(Option<Arc<SceneDocument>>);

impl EditorClipboard {
    pub fn is_empty(&self) -> bool {
        self.0.is_none()
    }

    pub(super) fn capture(session: &EditorSession) -> Result<Option<Self>, EditorError> {
        session.require_idle()?;
        let scene = session.document.scene();
        let mut pending = session.selection.entities().to_vec();
        if pending.is_empty() {
            return Ok(None);
        }
        let mut children = BTreeMap::<_, Vec<_>>::new();
        for row in &scene.entities {
            if let Some(parent) = row.parent {
                children.entry(parent).or_default().push(row.id);
            }
        }
        let mut included = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !included.insert(id) {
                continue;
            }
            if row_index(scene, id).is_none() {
                return Err(EditorError::InheritedPrefabChild);
            }
            if let Some(descendants) = children.remove(&id) {
                pending.extend(descendants);
            }
        }
        let mut snapshot = SceneDocument::new(scene.id);
        for row in &scene.entities {
            if included.contains(&row.id) {
                let mut row = row.clone();
                row.parent = row.parent.filter(|id| included.contains(id));
                snapshot.entities.push(row);
            }
        }
        snapshot.assets.clone_from(&scene.assets);
        let mut referenced = BTreeSet::new();
        prefabs::collect_authored_assets(&snapshot, session.registry(), &mut referenced);
        snapshot.assets.retain(|_, a| referenced.contains(&a.id));
        Ok(Some(Self(Some(Arc::new(snapshot)))))
    }

    pub(super) fn paste(
        &self,
        session: &mut EditorSession,
    ) -> Result<Vec<EntityUuid>, EditorError> {
        let Some(snapshot) = &self.0 else {
            return Ok(Vec::new());
        };
        session.require_idle_for_edit()?;
        let scene = session.document.scene();
        // Paste beside the active row. A selection without an authored parent uses the root.
        let parent = session
            .selection
            .active()
            .and_then(|id| row_index(scene, id))
            .and_then(|index| scene.entities[index].parent);
        let mut taken: BTreeSet<_> = session
            .preview_scene()
            .entities
            .iter()
            .chain(&snapshot.entities)
            .map(|row| row.id)
            .collect();
        let mut remap = BTreeMap::new();
        for row in &snapshot.entities {
            let id = EntityUuid::try_random().map_err(|_| EditorError::EntityIdUnavailable)?;
            if !taken.insert(id) {
                return Err(EditorError::DuplicateEntity(id));
            }
            remap.insert(row.id, id);
        }
        let mut commands: Vec<_> = snapshot
            .assets
            .values()
            .cloned()
            .map(EditorCommand::DeclareAsset)
            .collect();
        let mut roots = Vec::new();
        for mut row in snapshot.entities.iter().cloned() {
            row.id = remap[&row.id];
            if let Some(old) = row.parent {
                row.parent = Some(remap[&old]);
            } else {
                row.parent = parent;
                row.name.push_str(" (Copy)");
                roots.push(row.id);
            }
            duplicate::remap_component_references(&mut row, &remap)?;
            commands.push(EditorCommand::Create(row));
        }
        session.apply(EditorCommand::Batch(commands))?;
        session.selection.replace(roots.iter().copied());
        Ok(roots)
    }
}

impl EditorSession {
    pub fn copy_selected_entities(&mut self) -> Result<bool, EditorError> {
        self.require_idle_for_edit()?;
        let Some(snapshot) = EditorClipboard::capture(self)? else {
            return Ok(false);
        };
        self.clipboard = snapshot;
        Ok(true)
    }

    /// Selects and returns the pasted roots, in source UUID order.
    pub fn paste_clipboard_entities(&mut self) -> Result<Vec<EntityUuid>, EditorError> {
        self.poll_gizmo_lease();
        self.clipboard.clone().paste(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paste_uses_the_current_parent_and_keeps_the_clipboard_for_repeat_paste() {
        let mut scene = SceneDocument::new("00000000-0000-4000-8000-000000000099".parse().unwrap());
        let parent = EntityUuid::try_random().unwrap();
        let child = EntityUuid::try_random().unwrap();
        let mut leaf = SceneEntity::new(child, "Leaf");
        leaf.parent = Some(parent);
        scene.entities = vec![SceneEntity::new(parent, "Parent"), leaf];
        let mut session =
            EditorSession::new(EditorDocument::new(scene).unwrap(), Default::default());
        assert!(session.paste_clipboard_entities().unwrap().is_empty());
        session.selection_mut().replace([child]);
        assert!(session.copy_selected_entities().unwrap());
        let first = session.paste_clipboard_entities().unwrap();
        let second = session.paste_clipboard_entities().unwrap();
        assert_ne!(first, second);
        let scene = session.document().scene();
        for copy in [first[0], second[0]] {
            let row = &scene.entities[row_index(scene, copy).unwrap()];
            assert_eq!(row.parent, Some(parent));
            assert_eq!(row.name, "Leaf (Copy)");
        }
    }

    #[test]
    fn copied_forest_survives_edits_and_document_switches_as_one_step() {
        let mut scene = SceneDocument::new("00000000-0000-4000-8000-000000000099".parse().unwrap());
        let [root, child, other] = [1, 2, 3].map(|n| {
            format!("00000000-0000-4000-8000-{n:012}")
                .parse::<EntityUuid>()
                .unwrap()
        });
        let mut leaf = SceneEntity::new(child, "Leaf");
        leaf.parent = Some(root);
        let link = ComponentTypeId::new("test.Link");
        leaf.components.insert(
            link.clone(),
            SceneComponent::known(
                nara_reflect::ComponentSchemaVersion::ONE,
                ComponentValue::map([("target", ComponentValue::EntityReference(other))]),
            ),
        );
        scene.entities = vec![
            leaf,
            SceneEntity::new(other, "Other"),
            SceneEntity::new(root, "Root"),
        ];
        let mut session =
            EditorSession::new(EditorDocument::new(scene).unwrap(), Default::default());
        session.selection_mut().replace([other, child, root]);
        assert!(session.copy_selected_entities().unwrap());
        session.apply(EditorCommand::Delete(vec![root])).unwrap();
        let same = session.paste_clipboard_entities().unwrap();
        assert_eq!(same.len(), 2);
        assert_eq!(session.preview_scene().entities.len(), 4);
        assert!(session.undo().unwrap());
        assert_eq!(session.preview_scene().entities.len(), 1);
        assert!(session.redo().unwrap());
        let target = SceneDocument::new("00000000-0000-4000-8000-000000000098".parse().unwrap());
        session
            .open_document(EditorDocument::new(target).unwrap())
            .unwrap();
        let roots = session.paste_clipboard_entities().unwrap();
        assert_ne!(roots, same);
        assert_eq!(roots.len(), 2);
        let pasted = session.preview_scene().clone();
        assert_eq!(pasted.entities.len(), 3);
        let leaf = pasted.entities.iter().find(|r| r.name == "Leaf").unwrap();
        assert_ne!(leaf.id, child);
        assert_eq!(leaf.parent, Some(roots[0]));
        assert_eq!(
            leaf.components[&link].value().unwrap().get("target"),
            Some(&ComponentValue::EntityReference(roots[1]))
        );
        assert!(session.undo().unwrap());
        assert!(session.preview_scene().entities.is_empty());
        assert!(session.redo().unwrap());
        assert_eq!(session.preview_scene(), &pasted);
    }
}
