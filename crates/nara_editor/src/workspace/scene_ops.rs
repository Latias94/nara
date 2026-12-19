use super::*;

impl Workspace {
    pub fn apply(&mut self, command: EditorCommand) -> bool {
        self.mutate(|documents, id| documents.apply(id, command))
    }

    pub fn undo(&mut self) -> bool {
        self.mutate(DocumentWorkspace::undo)
    }
    pub fn redo(&mut self) -> bool {
        self.mutate(DocumentWorkspace::redo)
    }

    fn mutate(
        &mut self,
        operation: impl FnOnce(
            &mut DocumentWorkspace,
            DocumentId,
        ) -> Result<bool, nara_editor_core::EditorError>,
    ) -> bool {
        let id = self.active_tab().id;
        match operation(&mut self.documents, id) {
            Ok(true) => {
                self.request_preview_assets();
                true
            }
            Ok(false) => false,
            Err(error) => {
                self.warn(error.to_string());
                false
            }
        }
    }

    pub fn select(&mut self, entities: impl IntoIterator<Item = EntityUuid>) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        let target: Vec<_> = entities.into_iter().collect();
        if self.session().selection().entities() == target.as_slice()
            && self.session().selection().anchor() == target.last().copied()
        {
            return false;
        }
        let id = self.active_tab().id;
        let Ok(selection) = self.documents.selection_mut(id) else {
            return false;
        };
        selection.replace(target);
        true
    }

    pub fn toggle_select(&mut self, entity: EntityUuid) -> bool {
        if self.session().gesture_active() {
            return false;
        }
        let Ok(selection) = self.documents.selection_mut(self.active_tab().id) else {
            return false;
        };
        selection.select(entity, nara_editor_core::SelectionMode::Toggle, &[]);
        true
    }

    pub fn place_3d(
        &mut self,
        path: &VfsPath,
        preview: nara_editor_core::viewport3d::PlacementPreview3D,
    ) -> Result<()> {
        use nara_scene::authoring::{PrefabInstance, SceneDocument};
        let asset = self
            .project
            .asset_reference(path)
            .context("Asset is not indexed")?;
        let entity =
            EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).context("Invalid entity ID")?;
        let document = self.active_tab().id;
        if self.project.asset_importer(asset.id) == Some(nara_asset::PREFAB_IMPORTER)
            && !self.session().prefab_sources().contains_key(&asset.id)
        {
            let mut probe = SceneDocument::new(document);
            let mut row = SceneEntity::new(entity, "Placement");
            row.prefab = Some(PrefabInstance::new(asset.id));
            probe.entities.push(row);
            let prefabs = self.project.reload_workspace_prefabs(
                [&probe],
                self.session().registry().catalog().components(),
                &self.documents.open_sources().collect(),
            )?;
            self.documents.reload_sources(document, None, prefabs)?;
        }
        let command = nara_editor_core::viewport3d::project_asset_drop_command_3d(
            &self.project,
            self.session(),
            entity,
            asset.id,
            preview,
        )?;
        anyhow::ensure!(self.apply(command), "Could not place asset");
        self.select([entity]);
        Ok(())
    }

    pub fn create_3d(&mut self, position: nara_core::Vec3) -> Option<EntityUuid> {
        self.create_3d_with_parent(position, None)
    }

    pub fn create_3d_with_parent(
        &mut self,
        position: nara_core::Vec3,
        parent: Option<EntityUuid>,
    ) -> Option<EntityUuid> {
        let id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).ok()?;
        let mut row = SceneEntity::new(id, "New 3D Entity");
        row.parent = parent;
        if let Err(error) = row.set(&nara_scene::spatial::Transform3d::from_translation(
            position,
        )) {
            self.warn(error.to_string());
            return None;
        }
        self.apply(EditorCommand::Create(row)).then(|| {
            self.select([id]);
            id
        })
    }

    pub fn create(
        &mut self,
        center: Vec2,
        image: Option<VfsPath>,
        parent: Option<EntityUuid>,
    ) -> Option<EntityUuid> {
        let image = if let Some(path) = image {
            let Some(asset) = self.project.asset_reference(&path) else {
                self.warn(format!("Image '{path}' is missing from the asset index"));
                return None;
            };
            Some(asset)
        } else {
            None
        };
        self.create_entity(center, image, parent)
    }

    pub fn create_image(&mut self, center: Vec2, id: AssetId) -> Option<EntityUuid> {
        let Some(hint) = self.project.asset_hint(id) else {
            self.warn(format!("Image {id} is missing from the asset index"));
            return None;
        };
        self.create_entity(center, Some(SceneAssetRecord { id, hint }), None)
    }

    fn create_entity(
        &mut self,
        center: Vec2,
        image: Option<SceneAssetRecord>,
        parent: Option<EntityUuid>,
    ) -> Option<EntityUuid> {
        if let Some(asset) = &image
            && !crate::viewport::assets::supports_image(asset.hint.as_str())
        {
            self.warn("Placement requires a PNG image. KTX2 preview is unavailable.");
            return None;
        }
        let result = (|| -> Result<_> {
            let id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4())?;
            let name = image.as_ref().map_or("New Entity", |asset| {
                asset.hint.as_str().rsplit('/').next().unwrap_or("Sprite")
            });
            let mut entity = SceneEntity::new(id, name);
            entity.parent = parent;
            entity.set(&Transform2d::from_translation(center))?;
            let mut commands = Vec::new();
            if let Some(asset) = image {
                entity.set(&SpriteSource {
                    size: Vec2::splat(32.0),
                    image: Some(asset.id),
                    ..Default::default()
                })?;
                commands.push(EditorCommand::DeclareAsset(asset));
            }
            commands.push(EditorCommand::Create(entity));
            Ok((id, EditorCommand::Batch(commands)))
        })();
        match result {
            Ok((id, command)) => {
                if self.apply(command) {
                    self.select([id]);
                    Some(id)
                } else {
                    None
                }
            }
            Err(error) => {
                self.warn(error.to_string());
                None
            }
        }
    }

    pub fn delete_selection(&mut self) -> bool {
        let entities = self.session().selection().entities().to_vec();
        if entities.is_empty() {
            return false;
        }
        self.apply(EditorCommand::Delete(entities))
    }

    pub fn create_child(
        &mut self,
        position_2d: Vec2,
        position_3d: nara_core::Vec3,
        is_3d: bool,
    ) -> Option<EntityUuid> {
        let parent = self.session().selection().active();
        if is_3d {
            self.create_3d_with_parent(position_3d, parent)
        } else {
            self.create(position_2d, None, parent)
        }
    }

    pub fn duplicate_selection(&mut self) -> bool {
        let selected = self.session().selection().entities();
        if selected.is_empty() {
            return false;
        }
        let mut remap = Vec::new();
        for entity in selected {
            let Ok(id) = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()) else {
                return false;
            };
            remap.push((*entity, id));
        }
        let command = match EditorCommand::duplicate(self.session().document().scene(), &remap) {
            Ok(command) => command,
            Err(error) => {
                self.warn(error.to_string());
                return false;
            }
        };
        if !self.apply(command) {
            return false;
        }
        self.select(remap.into_iter().map(|(_, id)| id));
        true
    }

    pub fn reparent_entity(&mut self, child: EntityUuid, parent: Option<EntityUuid>) -> bool {
        if !self.apply(EditorCommand::Reparent {
            entities: vec![child],
            parent,
        }) {
            return false;
        }
        if let Some(id) = parent
            && self.hierarchy.is_collapsed(id)
        {
            self.hierarchy.toggle(id);
        }
        true
    }

    pub fn unparent_selection(&mut self) -> bool {
        let entities = self.session().selection().entities().to_vec();
        !entities.is_empty()
            && self.apply(EditorCommand::Reparent {
                entities,
                parent: None,
            })
    }

    pub fn parent_to_previous_sibling(&mut self) -> bool {
        let Some(entity) = self.session().selection().active() else {
            return false;
        };
        let scene = self.session().document().scene();
        let Some(row) = scene.entities.iter().find(|row| row.id == entity) else {
            return false;
        };
        let mut siblings: Vec<_> = scene
            .entities
            .iter()
            .filter(|candidate| {
                candidate.parent == row.parent
                    && (candidate.id == entity
                        || !self
                            .session()
                            .selection()
                            .entities()
                            .contains(&candidate.id))
            })
            .collect();
        siblings.sort_unstable_by_key(|candidate| candidate.id);
        let Some(index) = siblings.iter().position(|candidate| candidate.id == entity) else {
            return false;
        };
        let Some(parent) = index
            .checked_sub(1)
            .and_then(|index| siblings.get(index))
            .map(|row| row.id)
        else {
            return false;
        };
        self.apply(EditorCommand::Reparent {
            entities: self.session().selection().entities().to_vec(),
            parent: Some(parent),
        })
    }

    pub fn set_visibility(&mut self, visibility: Visibility) -> bool {
        let id = ComponentTypeId::new(Visibility::COMPONENT_ID);
        let value = Visibility::type_schema().and_then(|schema| {
            Ok(SceneComponent::known(
                schema.version(),
                visibility.encode_component()?,
            ))
        });
        match value {
            Ok(value) => self.apply(EditorCommand::SetComponent {
                entities: self.session().selection().entities().to_vec(),
                component: id,
                value,
            }),
            Err(error) => {
                self.warn(error.to_string());
                false
            }
        }
    }

    /// Opens a scene or prefab in its own tab (preserving other open tabs' documents & Undo history).
}
