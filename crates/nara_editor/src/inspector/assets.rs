use super::*;
use nara_asset::NpakEntryKind as Kind;
use nara_core::{AssetId, vfs::VfsPath};

impl BoundField {
    fn optional(&self) -> bool {
        matches!(self.target.shape, ComponentValueShape::Optional { .. })
    }

    // AssetReferenceDemand describes loading time. Product kinds come from
    // the component's asset links and the project's indexed importers.
    fn accepts(&self, ws: &Workspace, id: AssetId) -> bool {
        let key = &self.target.key;
        let component = key.component.as_str();
        let Some(nara_reflect::ComponentFieldPathSegment::Field(field)) = key
            .member
            .segments()
            .last()
            .or_else(|| key.path.segments().last())
        else {
            return true;
        };
        let importer = ws.project.asset_importer(id);
        let kind = importer.and_then(nara_asset::authoring_importer_primary_kind);
        let expected = match (component, field.as_str()) {
            ("nara.AnimationSource", "clip") => Kind::PropertyAnimation,
            ("nara.SpriteAnimatorSource", "set") | ("nara.Sprite3dSource", "flipbook") => {
                Kind::SpriteAnimation
            }
            ("nara.SpriteSource", "material") => Kind::Material2d,
            ("nara.ModelScene3dSource", "material") => Kind::Material3d,
            (_, "material") => return matches!(kind, Some(Kind::Material2d | Kind::Material3d)),
            (
                _,
                "texture"
                | "image"
                | "normal_map"
                | "sprite"
                | "cookie"
                | "specular_roughness_map"
                | "mask_map",
            ) => Kind::Image,
            (_, "model" | "mesh") => Kind::Model,
            (_, "prefab") => Kind::Prefab,
            (_, "scene") => Kind::Scene,
            (_, "tileset") => Kind::TileSet,
            (_, "audio" | "sound" | "audio_clip" | "clip") => Kind::Audio,
            (_, "font") => Kind::Font,
            (_, "shader") => {
                return matches!(
                    kind,
                    Some(
                        Kind::Shader2d
                            | Kind::Shader3d
                            | Kind::PostProcessShader
                            | Kind::FretShader
                    )
                ) || importer == Some(nara_asset::SHADER_LIB_IMPORTER);
            }
            _ => return true,
        };
        kind == Some(expected)
    }
}

impl InspectorPanel {
    fn asset_field(&self, row: &str) -> Option<&BoundField> {
        self.fields
            .get(row)
            .filter(|field| field.kind == FieldWidgetKind::Asset && !field.read_only)
    }

    pub fn close_picker(&mut self) -> bool {
        self.active_asset_picker.take().is_some()
    }

    pub fn toggle_picker(&mut self, store: &mut DataStore, row: &str) {
        if self.active_asset_picker.take().as_deref() != Some(row)
            && self.asset_field(row).is_some()
        {
            self.active_asset_picker = Some(row.to_owned());
        }
        set_str(store, "nara.inspector.asset_picker_query", "");
    }

    pub(super) fn sync_picker(&mut self, store: &mut DataStore, ws: &Workspace, rows: &[UiValue]) {
        if let Some(key) = &self.active_asset_picker
            && (self.asset_field(key).is_none()
                || !rows.iter().any(|r| {
                    r.as_object()
                        .and_then(|o| o.get("id"))
                        .and_then(UiValue::as_str)
                        == Some(key)
                }))
        {
            self.active_asset_picker = None;
        }
        let key = self.active_asset_picker.as_deref().unwrap_or_default();
        set_str(store, "nara.inspector.asset_picker_field", key);
        if key.is_empty() {
            set_str(store, "nara.inspector.asset_picker_query", "");
        }
        self.last_picker_query = crate::panels::get_str(store, "nara.inspector.asset_picker_query")
            .unwrap_or_default()
            .to_owned();
        let query = self.last_picker_query.trim().to_lowercase();
        let field = self.asset_field(key);
        set_bool(
            store,
            "nara.inspector.asset_picker_clear",
            field.is_some_and(BoundField::optional),
        );
        let options = field
            .into_iter()
            .flat_map(|field| {
                ws.assets
                    .entries()
                    .iter()
                    .filter(move |entry| field.accepts(ws, entry.id))
            })
            .filter(|entry| query.is_empty() || entry.path.as_str().to_lowercase().contains(&query))
            .map(|entry| entry.path.as_str().into());
        set_value(store, "nara.inspector.asset_picker_options", list(options));
    }

    pub fn choose_asset(&mut self, path: Option<&VfsPath>, ws: &mut Workspace) {
        if let Some(key) = self.active_asset_picker.clone() {
            self.assign_asset(&key, path, ws);
        }
    }

    pub fn assign_asset(&mut self, row: &str, path: Option<&VfsPath>, ws: &mut Workspace) -> bool {
        match self.asset_command(row, path, ws) {
            Ok(command) => {
                let changed = command.is_some_and(|command| ws.apply(command));
                self.close_picker();
                changed
            }
            Err(message) => {
                ws.warn(message);
                false
            }
        }
    }

    fn asset_command(
        &self,
        row: &str,
        path: Option<&VfsPath>,
        ws: &Workspace,
    ) -> Result<Option<EditorCommand>, String> {
        let bound = self.asset_field(row).ok_or_else(|| {
            format!("{row} is not an available asset slot for the current shape or selection")
        })?;
        let rows = self
            .current_selection(ws.session())
            .and_then(|s| s.rows(ws.session()))
            .ok_or(target::CHANGED)?;
        let Some(path) = path else {
            if !bound.optional() {
                return Err(format!("{row} requires an asset"));
            }
            return bound
                .target
                .command(ws.session(), &bound.expected, ComponentValue::Null);
        };
        let asset = ws
            .project
            .asset_reference(path)
            .ok_or("Asset is missing from the project index")?;
        if !bound.accepts(ws, asset.id) {
            return Err(format!("Incompatible asset '{path}' for {row}"));
        }
        let key = &bound.target.key;
        let geometry = match (key.component.as_str(), key.path.top_level_field()) {
            (Collider3dSource::COMPONENT_ID, Some("mesh")) => Some(
                ColliderProduct::common(
                    rows.iter()
                        .map(|row| row.components.get(&key.component)?.value()),
                )
                .ok_or("Select colliders that use the same kind of mesh product")?,
            ),
            // The bounds selector returns the first mesh, without a topology requirement.
            ("nara.ParticleEmitter3dSource", Some("mesh")) => Some(ColliderProduct::MeshBounds),
            _ => None,
        };
        let value = if let Some(kind) = geometry {
            ws.project
                .collider_product(asset.id, kind)
                .and_then(|product| product.encode().map_err(|error| error.to_string()))
                .map_err(|error| format!("Cannot assign geometry · {error}"))?
        } else {
            ComponentValue::AssetReference(asset.id)
        };
        Ok(bound
            .target
            .command(ws.session(), &bound.expected, value)?
            .map(|cmd| EditorCommand::Batch(vec![EditorCommand::DeclareAsset(asset), cmd])))
    }
}

impl InspectorPanel {
    pub(crate) fn locate_reference(
        &self,
        row: &str,
        ws: &mut Workspace,
    ) -> Option<fret_host::SurfaceId> {
        let field = self.fields.get(row)?;
        self.current_selection(ws.session())?;
        let value = field.expected.first()?.as_ref()?;
        if !field.expected.iter().all(|v| v.as_ref() == Some(value)) {
            return None;
        }
        if let ComponentValue::EntityReference(id) = value {
            let state = ws.session().selection();
            if !state.selectable(*id) {
                ws.warn("Show and unlock the referenced entity first");
                return None;
            }
            let entities = &ws.session().preview_scene().entities;
            let mut current = Some(*id);
            let mut parents = Vec::new();
            while let Some(entity) = current {
                let index = entities.binary_search_by_key(&entity, |row| row.id).ok()?;
                current = entities[index].parent;
                if let Some(parent) = current {
                    parents.push(parent);
                }
            }
            for parent in parents {
                if ws.hierarchy.is_collapsed(parent) {
                    ws.hierarchy.toggle(parent);
                }
            }
            ws.outliner_lens = crate::workspace::OutlinerLensKind::Spatial;
            ws.select([*id]);
            return Some(crate::docking::HIERARCHY);
        }
        let id = match value {
            ComponentValue::AssetReference(id) => *id,
            other => nara_asset::AssetProductRef::decode(other.into(), "asset")
                .ok()?
                .source_id(),
        };
        ws.selected_asset = Some(ws.project.asset_hint(id)?);
        Some(crate::docking::ASSETS)
    }
    pub(crate) fn clear_reference(&mut self, row: &str, ws: &mut Workspace) -> bool {
        let Some(bound) = self.fields.get(row) else {
            return false;
        };
        if !bound.optional() || bound.read_only || self.current_selection(ws.session()).is_none() {
            return false;
        }
        if bound.kind == FieldWidgetKind::Asset {
            return self.assign_asset(row, None, ws);
        }
        self.assign_entity(row, None, ws)
    }
    pub(crate) fn assign_entity(
        &self,
        row: &str,
        entity: Option<EntityUuid>,
        ws: &mut Workspace,
    ) -> bool {
        let Some(bound) = self.fields.get(row) else {
            return false;
        };
        if bound.kind != FieldWidgetKind::Entity
            || bound.read_only
            || self.current_selection(ws.session()).is_none()
        {
            return false;
        }
        if let Some(id) = entity
            && (!ws.session().selection().selectable(id)
                || ws
                    .session()
                    .preview_scene()
                    .entities
                    .binary_search_by_key(&id, |e| e.id)
                    .is_err())
        {
            return false;
        }
        let value = entity.map_or(ComponentValue::Null, ComponentValue::EntityReference);
        match bound.target.command(ws.session(), &bound.expected, value) {
            Ok(Some(command)) => ws.apply(command),
            Ok(None) => false,
            Err(e) => {
                ws.warn(e);
                false
            }
        }
    }
}
