use super::*;
use nara_asset::{AssetProductRef, NpakEntryKind as Kind, ResolveProduct};
use nara_core::{AssetId, vfs::VfsPath};
use nara_editor_viewport_wgpu::assets::editor_products;

impl BoundField {
    fn optional(&self) -> bool {
        matches!(self.target.shape, ComponentValueShape::Optional { .. })
    }

    // AssetReferenceDemand describes loading time. Product kinds come from
    // the component's asset links and the project's indexed importers.
    fn accepts(&self, ws: &Workspace, id: AssetId) -> bool {
        let importer = ws.project.asset_importer(id);
        self.accepts_kind(
            importer,
            importer.and_then(nara_asset::authoring_importer_primary_kind),
        )
    }

    fn allows_named(&self) -> bool {
        let shape = match &self.target.shape {
            ComponentValueShape::Optional { value } => value.as_ref(),
            shape => shape,
        };
        matches!(
            shape,
            ComponentValueShape::AssetProductRef { .. } | ComponentValueShape::AssetRef { .. }
        )
    }

    fn accepts_kind(&self, importer: Option<&str>, kind: Option<Kind>) -> bool {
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
                return kind.is_some_and(Kind::is_shader)
                    || importer == Some(nara_asset::SHADER_LIB_IMPORTER);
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
        let mut options = Vec::new();
        let mut offer = |label: String| {
            if query.is_empty() || label.to_lowercase().contains(&query) {
                options.push(UiValue::from(label));
            }
        };
        if let Some(field) = field {
            for entry in ws.assets.entries() {
                if field.accepts(ws, entry.id) {
                    offer(entry.path.as_str().into());
                }
                let importer = ws.project.asset_importer(entry.id);
                if field.allows_named()
                    && matches!(
                        importer,
                        Some(
                            nara_asset::ASEPRITE_IMPORTER
                                | nara_asset::TILED_IMPORTER
                                | nara_asset::LDTK_IMPORTER
                        )
                    )
                    && let Ok(products) = editor_products(&ws.project, entry.id)
                {
                    for (key, name) in &products.names {
                        if let Some(kind) = products.named_kind(name)
                            && field.accepts_kind(importer, Some(kind))
                            && products.bundle.resolve_product(*key, kind).is_ok()
                        {
                            offer(format!("{}#{name}", entry.path));
                        }
                    }
                }
            }
        }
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
        if bound.target.key.component.as_str() == "nara.Sprite3dSource"
            && bound.target.key.path.top_level_field() == Some("flipbook")
        {
            return flipbook_command(bound, path, ws, &rows);
        }
        let Some(path) = path else {
            if !bound.optional() {
                return Err(format!("{row} requires an asset"));
            }
            return bound
                .target
                .command(ws.session(), &bound.expected, ComponentValue::Null);
        };
        let (asset, product) = if let Some(asset) = ws.project.asset_reference(path) {
            if !bound.accepts(ws, asset.id) {
                return Err(format!("Incompatible asset '{path}' for {row}"));
            }
            (asset, None)
        } else {
            let (source, name) = path
                .as_str()
                .rsplit_once('#')
                .ok_or("Asset is missing from the project index")?;
            let source = VfsPath::new(source).map_err(|error| error.to_string())?;
            let asset = ws
                .project
                .asset_reference(&source)
                .ok_or("Asset is missing from the project index")?;
            let products = editor_products(&ws.project, asset.id).map_err(|e| e.to_string())?;
            let kind = products.named_kind(name).ok_or("Unknown product")?;
            if !bound.allows_named()
                || !bound.accepts_kind(ws.project.asset_importer(asset.id), Some(kind))
            {
                return Err(format!("Incompatible product '{path}' for {row}"));
            }
            let key = AssetProductRef::named(asset.id, name).ok_or("Missing product name")?;
            products
                .bundle
                .resolve_product(key, kind)
                .map_err(|e| e.to_string())?;
            (asset, Some(key))
        };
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
        let value = if let Some(product) = product {
            product.encode().map_err(|e| e.to_string())?
        } else if let Some(kind) = geometry {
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

// Replace each complete record so validation never sees half of a binding. SetComponent
// decomposes inherited records into field overrides inside the same undo transaction.
fn flipbook_command(
    bound: &BoundField,
    path: Option<&VfsPath>,
    ws: &Workspace,
    rows: &[&nara_scene::authoring::SceneEntity],
) -> Result<Option<EditorCommand>, String> {
    let mut commands = Vec::new();
    let binding = if let Some(path) = path {
        let asset = ws
            .project
            .asset_reference(path)
            .ok_or("Asset is missing from the project index")?;
        if !bound.accepts(ws, asset.id) {
            return Err(format!("Incompatible flipbook '{path}'"));
        }
        let importer = ws
            .project
            .asset_importer(asset.id)
            .ok_or("Missing animation importer")?;
        let source = nara_core::vfs::DirAssetSource::new(ws.project.asset_directory())
            .map_err(|e| e.to_string())?;
        let relative =
            nara_asset::AssetSourcePath::new(path.as_str()).map_err(|e| e.to_string())?;
        let set = nara_editor_viewport_wgpu::assets::read_flipbook(
            &source, &relative, importer, asset.id,
        )
        .map_err(|e| e.to_string())?;
        let id = asset.id;
        commands.push(EditorCommand::DeclareAsset(asset));
        Some((id, set))
    } else {
        None
    };
    let value = binding.as_ref().map_or(ComponentValue::Null, |(id, _)| {
        ComponentValue::AssetReference(*id)
    });
    // Use the same stale-selection, field shape and capability checks as other asset fields.
    bound.target.command(ws.session(), &bound.expected, value)?;
    append_flipbook_edits(commands, rows, binding.as_ref())
}

fn append_flipbook_edits(
    mut commands: Vec<EditorCommand>,
    rows: &[&nara_scene::authoring::SceneEntity],
    binding: Option<&(AssetId, nara_sprite_anim::SpriteAnimationSet)>,
) -> Result<Option<EditorCommand>, String> {
    use nara_scene::components::Sprite3dSource;
    let component = ComponentTypeId::new(Sprite3dSource::COMPONENT_ID);
    let declarations = commands.len();
    for row in rows {
        let mut sprite = row
            .typed::<Sprite3dSource>()
            .map_err(|e| e.to_string())?
            .ok_or(target::CHANGED)?;
        let (id, clip) = if let Some((id, set)) = binding {
            let clip = sprite
                .resolved_flipbook_clip()
                .filter(|name| set.get(name).is_some())
                .or_else(|| set.clips().next().map(|(name, _)| name))
                .ok_or("Flipbook contains no clips")?;
            (Some(*id), Some(clip.to_owned()))
        } else {
            (None, None)
        };
        if sprite.flipbook == id && sprite.flipbook_clip == clip {
            continue;
        }
        sprite.flipbook = id;
        sprite.flipbook_clip = clip;
        let mut updated = nara_scene::authoring::SceneEntity::new(row.id, &row.name);
        updated.set(&sprite).map_err(|e| e.to_string())?;
        commands.push(EditorCommand::SetComponent {
            entities: vec![row.id],
            component: component.clone(),
            value: updated
                .components
                .remove(&component)
                .ok_or(target::CHANGED)?,
        });
    }
    Ok((commands.len() > declarations).then_some(EditorCommand::Batch(commands)))
}

#[test]
fn multi_sprite_flipbook_assignment_repairs_clips_and_clears_in_one_undo() {
    use nara_scene::components::Sprite3dSource;
    let (_tmp, mut ws) = crate::workspace::fixture();
    let path = VfsPath::new("courier.flipbook.ron").unwrap();
    let set = ws.project.asset_reference(&path).unwrap().id;
    let ids = [0., 1.].map(|x| ws.create(nara_core::Vec2::splat(x), None, None).unwrap());
    for (id, clip) in ids.into_iter().zip(["thrust", "absent"]) {
        let mut row = nara_scene::authoring::SceneEntity::new(id, "Card");
        row.set(&Sprite3dSource {
            flipbook: Some(set),
            flipbook_clip: Some(clip.into()),
            ..Default::default()
        })
        .unwrap();
        let (component, value) = row.components.into_iter().next().unwrap();
        assert!(ws.apply(EditorCommand::SetComponent {
            entities: vec![id],
            component,
            value
        }));
    }
    ws.select(ids);
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed(&mut store);
    let mut assign = |ws: &mut Workspace, path: Option<&VfsPath>| {
        panel.sync(&mut store, ws, false, false);
        let key = panel
            .fields
            .iter()
            .find(|(_, f)| {
                f.target.key.component.as_str() == "nara.Sprite3dSource"
                    && f.target.key.path.top_level_field() == Some("flipbook")
            })
            .unwrap()
            .0
            .clone();
        assert!(panel.assign_asset(&key, path, ws));
    };
    let check = |ws: &Workspace, clips: [Option<&str>; 2]| {
        for (id, clip) in ids.into_iter().zip(clips) {
            let row = ws
                .session()
                .preview_scene()
                .entities
                .iter()
                .find(|row| row.id == id)
                .unwrap();
            let sprite = row.typed::<Sprite3dSource>().unwrap().unwrap();
            assert_eq!(sprite.flipbook, clip.map(|_| set));
            assert_eq!(sprite.flipbook_clip.as_deref(), clip);
        }
    };
    assign(&mut ws, Some(&path));
    check(&ws, [Some("thrust"), Some("idle")]);
    assign(&mut ws, None);
    check(&ws, [None, None]);
    assert!(ws.undo());
    check(&ws, [Some("thrust"), Some("idle")]);
    assert!(ws.undo());
    check(&ws, [Some("thrust"), Some("absent")]);
}

#[test]
fn prefab_flipbook_clear_stores_both_overrides_and_undo_restores_the_binding() {
    use nara_editor_core::EditorDocument;
    let (_tmp, ws) = crate::workspace::fixture();
    use nara_scene::{
        authoring::{PrefabInstance, SceneDocument, SceneEntity},
        components::Sprite3dSource,
    };
    let prefab_id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    let root: EntityUuid = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let mut mount = SceneEntity::new(root, "Mount");
    mount.prefab = Some(PrefabInstance::new(prefab_id));
    let mut document = SceneDocument::new("0193a100-1111-7000-8000-000000000003".parse().unwrap());
    document.entities.push(mount);
    let mut prefab = SceneDocument::new("0193a100-1111-7000-8000-000000000004".parse().unwrap());
    let mut card = SceneEntity::new(
        "0193a100-1111-7000-8000-000000000005".parse().unwrap(),
        "Card",
    );
    card.set(&Sprite3dSource {
        flipbook: Some("0193a100-1111-7000-8000-000000000006".parse().unwrap()),
        flipbook_clip: Some("walk".into()),
        ..Default::default()
    })
    .unwrap();
    prefab.entities.push(card);
    let mut session = EditorSession::new(
        EditorDocument::new(document).unwrap(),
        ws.session().registry().clone(),
    );
    session.set_prefabs([(prefab_id, prefab)].into()).unwrap();
    let command = append_flipbook_edits(Vec::new(), &[&session.preview_scene().entities[0]], None)
        .unwrap()
        .unwrap();
    session.apply(command).unwrap();
    assert_eq!(session.prefab_overrides(root).len(), 2);
    let card = session.preview_scene().entities[0]
        .typed::<Sprite3dSource>()
        .unwrap()
        .unwrap();
    assert_eq!((card.flipbook, card.flipbook_clip), (None, None));
    session.undo().unwrap();
    assert!(session.prefab_overrides(root).is_empty());
    assert_eq!(
        session.preview_scene().entities[0]
            .typed::<Sprite3dSource>()
            .unwrap()
            .unwrap()
            .resolved_flipbook_clip(),
        Some("walk")
    );
}

#[test]
fn embedded_sheet_picker_assigns_exact_product_and_retains_it_on_invalid_save() {
    use nara_core::{Vec2, vfs::DirAssetSource};
    use nara_editor_viewport_wgpu::PreviewAssets;
    use nara_scene::authoring::{SceneEntity, SpriteSource};
    use std::fs;
    if !nara_editor_viewport_wgpu::assets::HAS_SOURCE_IMPORTERS {
        return;
    }
    // Minimal single-frame native RGBA file. No raster companion or pre-cooked archive.
    let mut bytes = vec![0u8; 128];
    for (i, v) in [0xa5e0u16, 1, 1, 1, 32].into_iter().enumerate() {
        bytes[4 + 2 * i..6 + 2 * i].copy_from_slice(&v.to_le_bytes());
    }
    let mut layer = vec![0; 16];
    layer[0] = 1;
    layer[12] = 255;
    layer.extend([1, 0, b'a']);
    let mut cel = vec![0; 16];
    cel[6] = 255;
    cel.extend([1, 0, 1, 0, 200, 80, 10, 255]);
    let mut frame = vec![0; 16];
    frame[4..10].copy_from_slice(&[0xfa, 0xf1, 2, 0, 40, 0]);
    for (kind, data) in [(0x2004u16, layer), (0x2005, cel)] {
        frame.extend((data.len() as u32 + 6).to_le_bytes());
        frame.extend(kind.to_le_bytes());
        frame.extend(data);
    }
    let len = frame.len() as u32;
    frame[..4].copy_from_slice(&len.to_le_bytes());
    bytes.extend(frame);
    let len = bytes.len() as u32;
    bytes[..4].copy_from_slice(&len.to_le_bytes());
    let (_dir, mut ws) = crate::workspace::fixture();
    let file = ws.project.asset_directory().join("sample.ase");
    fs::write(&file, &bytes).unwrap();
    fs::write(
        file.with_extension("ase.meta"),
        r#"(id:"0193a100-1111-7000-8000-000000000101",importer:"nara.aseprite",settings:())"#,
    )
    .unwrap();
    ws.project.rescan_assets().unwrap();
    ws.assets = ws.project.assets();
    let id = ws
        .project
        .asset_reference(&VfsPath::new("sample.ase").unwrap())
        .unwrap()
        .id;
    let key = AssetProductRef::named(id, "sheet").unwrap();
    let entity = ws.create(Vec2::ZERO, None, None).unwrap();
    let mut row = SceneEntity::new(entity, "Sprite");
    row.set(&SpriteSource {
        size: Vec2::ONE,
        ..Default::default()
    })
    .unwrap();
    let (component, value) = row.components.into_iter().next().unwrap();
    ws.apply(EditorCommand::SetComponent {
        entities: vec![entity],
        component,
        value,
    });
    ws.select([entity]);
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, false);
    let slot = panel
        .fields
        .iter()
        .find(|(_, f)| {
            f.target.key.component.as_str() == "nara.SpriteSource"
                && f.target.key.path.top_level_field() == Some("image")
        })
        .unwrap()
        .0
        .clone();
    panel.toggle_picker(&mut store, &slot);
    panel.sync(&mut store, &ws, false, false);
    let options = store
        .get(
            store
                .find_path("nara.inspector.asset_picker_options")
                .unwrap(),
        )
        .unwrap()
        .as_list()
        .unwrap();
    assert!(
        options
            .iter()
            .any(|v| v.as_str() == Some("sample.ase#sheet"))
    );
    assert!(
        !options
            .iter()
            .any(|v| v.as_str() == Some("sample.ase#atlas"))
    );
    assert!(panel.assign_asset(
        &slot,
        Some(&VfsPath::new("sample.ase#sheet").unwrap()),
        &mut ws
    ));
    let doc = ws.session().preview_scene();
    let row = doc.entities.iter().find(|r| r.id == entity).unwrap();
    assert_eq!(
        row.typed::<SpriteSource>().unwrap().unwrap().image,
        Some(key)
    );
    let directory = DirAssetSource::new(ws.project.directory()).unwrap();
    let load = |previous: &PreviewAssets| {
        PreviewAssets::load(doc, &directory, ws.project.asset_database(), previous).unwrap()
    };
    let first = load(&PreviewAssets::default());
    let hash = first.product_image_hash(key).unwrap();
    fs::write(&file, "partial").unwrap();
    let retained = load(&first);
    assert_eq!(retained.product_image_hash(key), Some(hash));
    let end = bytes.len();
    bytes[end - 4] = 20;
    fs::write(file, bytes).unwrap();
    let updated = load(&retained);
    assert_ne!(updated.product_image_hash(key).unwrap(), hash);
}
