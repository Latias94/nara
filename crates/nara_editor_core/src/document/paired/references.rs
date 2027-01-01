//! Build on demand so an unsaved edit always shadows its entire disk record.
use std::io;

use nara_asset::{
    AssetRef, AuthoringDocKey, AuthoringDocRecord, AuthoringRefEdge, AuthoringRefKind,
    AuthoringRefTarget, AuthoringReferenceGraph, MoveImpactReport,
};
use nara_core::{
    fs::SafeDir,
    vfs::{VfsPath, read_stream_bounded},
};
use nara_scene::authoring::document_digest;

use super::{AssetId, DocumentWorkspace, SceneDocument};
use crate::{
    AssetKind, EditorProject, EditorRegistry, EditorSession,
    document::{edits, prefabs},
};

fn strip_suffix_ascii<'a>(path: &'a str, suffix: &str) -> Option<&'a str> {
    let (stem, tail) = path.split_at_checked(path.len().checked_sub(suffix.len())?)?;
    tail.eq_ignore_ascii_case(suffix).then_some(stem)
}

impl DocumentWorkspace {
    pub fn authoring_references(
        &self,
        project: &EditorProject,
    ) -> io::Result<AuthoringReferenceGraph> {
        let mut graph = AuthoringReferenceGraph::new();
        for entry in project.assets().entries() {
            graph.register_asset(entry.id, entry.path.clone());
        }
        let fallback = EditorRegistry::default();
        let registry = self
            .sessions
            .values()
            .next()
            .map_or(&fallback, EditorSession::registry);
        let mut pending = vec![(
            String::new(),
            SafeDir::open_root(project.asset_directory())?,
        )];
        while let Some((prefix, mut dir)) = pending.pop() {
            for entry in dir.read_dir()? {
                let name = entry.name.to_str().ok_or(io::ErrorKind::InvalidData)?;
                if name.starts_with('.') {
                    continue;
                }
                let path = VfsPath::new(format!("{prefix}{name}"))?;
                if entry.is_dir {
                    pending.push((format!("{path}/"), dir.open_dir(name)?));
                    continue;
                }
                let mut record = record(&graph, path.clone());
                if strip_suffix_ascii(name, ".ron").is_some()
                    || strip_suffix_ascii(name, ".meta").is_some()
                {
                    let file = dir.open_file(name)?;
                    if file.metadata()?.len() <= crate::document::disk::DOCUMENT_BYTE_LIMIT {
                        let bytes = read_stream_bounded(
                            file,
                            crate::document::disk::DOCUMENT_BYTE_LIMIT as usize,
                        )?;
                        record.source_revision = u64::from_le_bytes(
                            *document_digest(&bytes)
                                .first_chunk()
                                .expect("digest prefix"),
                        );
                        if let Ok(text) = std::str::from_utf8(&bytes) {
                            index_text(&mut record, text, registry, &graph);
                        }
                    }
                } else if matches!(AssetKind::of(&path), AssetKind::Image) {
                    record.opaque = false;
                }
                graph.upsert_disk_document(record);
            }
        }
        for session in self
            .sessions
            .values()
            .filter(|s| s.is_dirty() || s.gesture_active())
        {
            let document = session.document();
            let path = match document.path() {
                Some(path) => project.relative_document_path(path)?,
                None => VfsPath::new(format!("untitled/{}.scene.ron", document.scene().id))?,
            };
            let mut overlay = record(&graph, path);
            overlay.source_revision = session.revision().0;
            index_scene(&mut overlay, document.scene(), session.registry());
            graph.upsert_unsaved_overlay(overlay);
        }
        Ok(graph)
    }

    pub fn asset_referrers(
        &self,
        project: &EditorProject,
        target: &AuthoringRefTarget,
    ) -> io::Result<Vec<AuthoringRefEdge>> {
        Ok(self
            .authoring_references(project)?
            .direct_dependents(target))
    }

    pub fn preview_asset_move(
        &self,
        project: &EditorProject,
        asset: AssetId,
        new_path: &VfsPath,
    ) -> io::Result<MoveImpactReport> {
        Ok(self
            .authoring_references(project)?
            .move_impact(asset, new_path))
    }
}

fn record(graph: &AuthoringReferenceGraph, path: VfsPath) -> AuthoringDocRecord {
    AuthoringDocRecord {
        source: graph
            .resolve_path(&path)
            .map(AuthoringDocKey::Asset)
            .unwrap_or_else(|| AuthoringDocKey::Path(path.clone())),
        source_path: Some(path),
        source_revision: 0,
        opaque: true,
        edges: Vec::new(),
    }
}

fn edge(
    record: &mut AuthoringDocRecord,
    owner: String,
    field_path: String,
    target: AuthoringRefTarget,
    kind: AuthoringRefKind,
) {
    let rewritable =
        matches!(target, AuthoringRefTarget::Path(_)) && kind != AuthoringRefKind::HeuristicText;
    record.edges.push(AuthoringRefEdge {
        source: record.source.clone(),
        source_path: record.source_path.clone(),
        owner,
        field_path,
        target,
        kind,
        rewritable,
        source_revision: record.source_revision,
        from_unsaved_overlay: false,
    });
}

fn reference_target(reference: AssetRef) -> Option<AuthoringRefTarget> {
    Some(match reference {
        AssetRef::Path(path) => AuthoringRefTarget::Path(VfsPath::new(path.as_str()).ok()?),
        AssetRef::StableId(id) => AuthoringRefTarget::AssetId(id),
        AssetRef::Product(product) => AuthoringRefTarget::AssetId(product.source_id()),
    })
}

fn index_scene(record: &mut AuthoringDocRecord, scene: &SceneDocument, registry: &EditorRegistry) {
    use AuthoringRefKind::{ExactStructured, PathHint};
    record.opaque = false;
    for (alias, asset) in &scene.assets {
        edge(
            record,
            alias.clone(),
            "assets.id".into(),
            AuthoringRefTarget::AssetId(asset.id),
            ExactStructured,
        );
        edge(
            record,
            alias.clone(),
            "assets.hint".into(),
            AuthoringRefTarget::Path(asset.hint.clone()),
            PathHint,
        );
    }
    for (mount, asset) in prefabs::prefab_edges(scene) {
        let (owner, field) = match mount {
            Some(entity) => (entity.to_string(), "prefab.asset"),
            None => (scene.id.to_string(), "variant.base_prefab"),
        };
        edge(
            record,
            owner,
            field.into(),
            AuthoringRefTarget::AssetId(asset),
            ExactStructured,
        );
    }
    for row in prefabs::authored_rows(scene) {
        for (id, component) in row
            .components
            .iter()
            .chain(row.prefab.iter().flat_map(|p| &p.added_components))
        {
            let Some(value) = component.value() else {
                record.opaque = true;
                continue;
            };
            let Some(schema) = registry
                .draft_catalog()
                .get(id.as_str())
                .filter(|s| s.version() == component.version())
            else {
                record.opaque = true;
                continue;
            };
            for field in schema.fields() {
                if let Some(item) = value.get_path(field.path()).ok().or(field.default_value()) {
                    let complete =
                        edits::walk_asset_references(item, Some(field.shape()), &mut |reference| {
                            if let Some(target) = reference_target(reference) {
                                edge(
                                    record,
                                    row.id.to_string(),
                                    format!("{id}.{}", field.path()),
                                    target,
                                    ExactStructured,
                                );
                            }
                            true
                        });
                    record.opaque |= !complete;
                }
            }
        }
    }
    let complete = prefabs::visit_override_assets(scene, registry, |address, reference| {
        if let Some(target) = reference_target(reference) {
            edge(
                record,
                scene.id.to_string(),
                format!("prefab.override.{address}"),
                target,
                ExactStructured,
            );
        } else {
            record.opaque = true;
        }
    });
    record.opaque |= !complete;
}

fn index_text(
    record: &mut AuthoringDocRecord,
    text: &str,
    registry: &EditorRegistry,
    graph: &AuthoringReferenceGraph,
) {
    if record
        .source_path
        .as_ref()
        .is_some_and(|path| matches!(AssetKind::of(path), AssetKind::Scene | AssetKind::Prefab))
        && let Ok(scene) =
            SceneDocument::parse_authoring_draft_with(text, registry.draft_catalog().components())
    {
        index_scene(record, &scene, registry);
    } else if record
        .source_path
        .as_ref()
        .is_some_and(|path| strip_suffix_ascii(path.as_str(), ".meta").is_some())
        && let Ok(meta) = nara_asset::AssetMeta::from_ron(text)
    {
        // Default import settings contain no references. Other importers own their schema.
        record.opaque = meta.settings_ron().trim() != "()";
        if let Ok(value) = meta.settings::<ron::Value>() {
            visit_ron(record, &value, "settings");
        }
    } else if let Ok(value) = ron::from_str::<ron::Value>(text) {
        // Only tagged AssetRef objects are precise in a document without a scene schema.
        visit_ron(record, &value, "root");
    }
    // Keep untyped mentions (including comments) out of the structured rewrite set.
    let own_sidecar_id = record
        .source_path
        .as_ref()
        .and_then(|p| strip_suffix_ascii(p.as_str(), ".meta"))
        .and_then(|path| VfsPath::new(path).ok())
        .and_then(|path| graph.resolve_path(&path))
        .map(AuthoringRefTarget::AssetId);
    for (index, line) in text.lines().enumerate() {
        for token in line.split(|c: char| c.is_whitespace() || "\"',:()[]{}*".contains(c)) {
            let token = token.strip_prefix("assets/").unwrap_or(token);
            let target = if let Ok(id) = token.parse::<AssetId>()
                && graph.resolve_id(id).is_some()
            {
                AuthoringRefTarget::AssetId(id)
            } else if let Ok(path) = VfsPath::new(token)
                && graph.resolve_path(&path).is_some()
            {
                AuthoringRefTarget::Path(path)
            } else {
                continue;
            };
            let comment = ["//", "/*", "*"]
                .iter()
                .any(|marker| line.trim_start().starts_with(marker));
            if (comment || !record.edges.iter().any(|e| e.target == target))
                && own_sidecar_id.as_ref() != Some(&target)
            {
                edge(
                    record,
                    "text".into(),
                    format!("line {}", index + 1),
                    target,
                    AuthoringRefKind::HeuristicText,
                );
            }
        }
    }
}

fn visit_ron(record: &mut AuthoringDocRecord, value: &ron::Value, path: &str) {
    use ron::Value;
    match value {
        Value::Map(map) => {
            if map
                .iter()
                .any(|(key, _)| matches!(key,Value::String(name) if name=="kind"))
                && let Ok(reference) = value.clone().into_rust::<AssetRef>()
                && let Some(target) = reference_target(reference)
            {
                edge(
                    record,
                    "asset".into(),
                    path.into(),
                    target,
                    AuthoringRefKind::ExactStructured,
                );
                return;
            }
            for (key, value) in map.iter() {
                if let Value::String(name) = key {
                    visit_ron(record, value, &format!("{path}.{name}"));
                }
            }
        }
        Value::Seq(items) => {
            for (i, item) in items.iter().enumerate() {
                visit_ron(record, item, &format!("{path}[{i}]"));
            }
        }
        Value::Option(Some(item)) => visit_ron(record, item, path),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{EditorCommand, EditorDocument};
    use nara_scene::authoring::SceneAssetRecord;
    use std::fs;

    #[test]
    fn empty_registry_indexes_typed_asset_fields_alongside_collider_drafts() {
        use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue};
        use nara_scene::authoring::{SceneComponent, SceneEntity, SpriteSource};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname = 'Graph'\nversion = '1.0.0'\n",
        )
        .unwrap();
        fs::create_dir(root.join("assets")).unwrap();
        let path = root.join("assets/body.scene.ron");
        let mut scene = SceneDocument::new("f2ccaa32-1010-7000-8000-000000000003".parse().unwrap());
        let entity = "f2ccaa32-1010-7000-8000-000000000004".parse().unwrap();
        let image = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let mut row = SceneEntity::new(entity, "Body");
        row.set(&SpriteSource {
            image: Some(nara_asset::AssetProductRef::primary(image)),
            ..Default::default()
        })
        .unwrap();
        let collider = ComponentTypeId::new("nara.Collider3dSource");
        row.components.insert(
            collider.clone(),
            SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::map([("shape", ComponentValue::from("mesh_bounds"))]),
            ),
        );
        scene.entities.push(row);
        fs::write(&path, scene.to_ron_authoring_draft_with(&[]).unwrap()).unwrap();
        let project = EditorProject::open(root).unwrap();
        let mut ws = DocumentWorkspace::new();
        for overlay in [false, true] {
            if overlay {
                let registry = EditorRegistry::default();
                assert!(registry.editable_draft(&collider).is_err());
                let doc = ws
                    .open_scene(EditorSession::new(
                        EditorDocument::open(&path).unwrap(),
                        registry,
                    ))
                    .unwrap();
                ws.apply(
                    doc,
                    EditorCommand::Rename {
                        entity,
                        name: "New name".into(),
                    },
                )
                .unwrap();
            }
            let graph = ws.authoring_references(&project).unwrap();
            let edges = graph.direct_dependents(&AuthoringRefTarget::AssetId(image));
            let edge = edges
                .iter()
                .find(|edge| edge.field_path == "nara.SpriteSource.image")
                .unwrap();
            assert_eq!(edge.kind, AuthoringRefKind::ExactStructured);
            assert_eq!(edge.from_unsaved_overlay, overlay);
            assert!(!graph.opaque_documents().contains(&edge.source));
        }
    }

    #[test]
    fn variant_mounts_and_unknown_overrides_are_indexed_conservatively() {
        use nara_scene::authoring::{PrefabInstance, RawRon, SceneEntity, prefab::PrefabVariant};
        let base = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let nested = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
        let mut scene = SceneDocument::new("f2ccaa32-1010-7000-8000-000000000003".parse().unwrap());
        let mut variant = PrefabVariant::new(base);
        let mut row = SceneEntity::new(
            "f2ccaa32-1010-7000-8000-000000000004".parse().unwrap(),
            "Added",
        );
        row.prefab = Some(PrefabInstance::new(nested));
        variant.added_children.push(row);
        variant
            .overrides
            .insert("unregistered.field".into(), RawRon::from_ron("42").unwrap());
        scene.variant = Some(variant);
        let mut record = record(
            &AuthoringReferenceGraph::new(),
            VfsPath::new("sample.PREFAB.RON").unwrap(),
        );
        index_scene(&mut record, &scene, &EditorRegistry::default());
        assert!(record.opaque);
        for id in [base, nested] {
            assert!(
                record
                    .edges
                    .iter()
                    .any(|edge| edge.target == AuthoringRefTarget::AssetId(id))
            );
        }
        assert_eq!(
            strip_suffix_ascii("icon.png.META", ".meta"),
            Some("icon.png")
        );
    }

    #[test]
    fn disk_and_dirty_layers_distinguish_full_paths_comments_and_opaque_sources() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(
            root.join("nara.toml"),
            "[project]\nname = 'Graph'\nversion = '1.0.0'\n",
        )
        .unwrap();
        let assets = root.join("assets");
        for name in ["a", "b"] {
            fs::create_dir_all(assets.join(name)).unwrap();
            fs::write(assets.join(name).join("icon.png"), [1]).unwrap();
        }
        let file = assets.join("world.scene.ron");
        let scene = SceneDocument::new("f2ccaa32-1010-7000-8000-000000000003".parse().unwrap());
        scene.write(&file).unwrap();
        let project = EditorProject::open(root).unwrap();
        fs::write(assets.join("data.custombin"), [255]).unwrap();
        fs::write(
            assets.join("config.RoN"),
            r#"(image: (kind: "path", value: "a/icon.png"))"#,
        )
        .unwrap();
        fs::write(assets.join("note.ron"), "// a/icon.png\n()").unwrap();
        let icon = VfsPath::new("a/icon.png").unwrap();
        let other = VfsPath::new("b/icon.png").unwrap();
        let asset = project.asset_reference(&icon).unwrap().id;
        let mut ws = DocumentWorkspace::new();
        let doc = ws
            .open_scene(EditorSession::new(
                EditorDocument::open(file).unwrap(),
                EditorRegistry::default(),
            ))
            .unwrap();
        ws.apply(
            doc,
            EditorCommand::DeclareAsset(SceneAssetRecord {
                id: asset,
                hint: icon.clone(),
            }),
        )
        .unwrap();
        let report = ws.preview_asset_move(&project, asset, &other).unwrap();
        assert_eq!(
            report.target_path_conflict,
            project.asset_reference(&other).map(|asset| asset.id)
        );
        assert!(
            report
                .exact_refs
                .iter()
                .any(|edge| edge.from_unsaved_overlay)
        );
        assert!(
            report
                .exact_refs
                .iter()
                .any(|edge| edge.field_path == "root.image"),
            "{report:?}"
        );
        assert_eq!(report.hint_refs.len(), 1);
        assert!(
            report
                .heuristic_refs
                .iter()
                .any(|e| e.source_path.as_ref().unwrap().as_str() == "note.ron")
        );
        assert!(report.unknown_opaque_docs.contains(&AuthoringDocKey::Path(
            VfsPath::new("data.custombin").unwrap()
        )));
        assert!(
            ws.asset_referrers(&project, &AuthoringRefTarget::Path(other))
                .unwrap()
                .is_empty()
        );
        ws.undo(doc).unwrap();
        assert!(
            !ws.asset_referrers(&project, &AuthoringRefTarget::Path(icon))
                .unwrap()
                .iter()
                .any(|e| e.from_unsaved_overlay)
        );
    }
}
