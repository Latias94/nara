use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use nara_core::{DocumentId, EntityUuid};
use nara_scene::authoring::{
    SceneAssetRecord, SceneDocument, SceneDocumentError, SceneEntity, SceneSchemaRebind,
    prefab::PrefabVariant,
};

use super::PairedTransactionId;
#[cfg(any(unix, windows))]
use super::{EditorError, EditorRegistry, PairedHistoryBlockReason};

#[cfg(any(unix, windows))]
mod rebase;

pub(super) const HISTORY_LIMIT: usize = 256;

#[derive(Clone, Default)]
pub(super) struct CommandHistory {
    pub(super) entries: Vec<HistoryEntry>,
    pub(super) cursor: usize,
    base_revision: u64,
    next_revision: u64,
}

#[derive(Clone)]
pub(super) struct HistoryEntry {
    // Rebase each pending step from the command that originally created it.
    intent: Arc<ScenePatch>,
    label: String,
    #[cfg(any(unix, windows))]
    rebased: Option<Arc<ScenePatch>>,
    pub(super) pair: Option<HistoryTransactionLink>,
    revision: u64,
}

impl HistoryEntry {
    pub(super) fn patch(&self) -> &ScenePatch {
        #[cfg(any(unix, windows))]
        if let Some(patch) = &self.rebased {
            return patch;
        }
        &self.intent
    }

    pub(super) fn label(&self) -> &str {
        if self.pair.is_some() {
            "Apply Prefab Override"
        } else {
            &self.label
        }
    }

    pub(super) fn is_step(&self) -> bool {
        self.pair.is_some() || !self.patch().is_empty()
    }
}

/// N-document atomic transaction membership recorded on every participating tab's history entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct HistoryTransactionLink {
    pub(super) transaction: PairedTransactionId,
    /// Sorted, deduplicated list of all participating documents (including the owning document).
    pub(super) participants: Arc<[DocumentId]>,
}

impl HistoryTransactionLink {
    pub(super) fn new(
        transaction: PairedTransactionId,
        participants: impl IntoIterator<Item = DocumentId>,
    ) -> Self {
        let unique: BTreeSet<DocumentId> = participants.into_iter().collect();
        Self {
            transaction,
            participants: unique.into_iter().collect::<Vec<_>>().into(),
        }
    }

    pub(super) fn partners(&self, self_doc: DocumentId) -> impl Iterator<Item = DocumentId> + '_ {
        self.participants
            .iter()
            .copied()
            .filter(move |&doc| doc != self_doc)
    }

    pub(super) fn first_partner(&self, self_doc: DocumentId) -> Option<DocumentId> {
        self.partners(self_doc).next()
    }
}

impl CommandHistory {
    pub(super) fn revision(&self) -> u64 {
        self.entries[..self.cursor]
            .iter()
            .rev()
            .find(|entry| !entry.patch().is_empty())
            .map_or(self.base_revision, |entry| entry.revision)
    }

    pub(super) fn step_index(&self, cursor: usize, forward: bool) -> Option<usize> {
        if forward {
            self.entries[cursor..]
                .iter()
                .position(HistoryEntry::is_step)
                .map(|offset| cursor + offset)
        } else {
            self.entries[..cursor]
                .iter()
                .rposition(HistoryEntry::is_step)
        }
    }

    pub(super) fn push(&mut self, patch: ScenePatch) -> bool {
        if patch.is_empty() {
            return false;
        }
        self.entries.truncate(self.cursor);
        self.insert(patch, None);
        true
    }

    #[cfg(any(unix, windows))]
    pub(super) fn insert_reload(
        &mut self,
        self_doc: DocumentId,
        patch: ScenePatch,
    ) -> Result<(), EditorError> {
        if let Some(link) = self
            .eviction_index()
            .and_then(|index| self.entries[index].pair.as_ref())
        {
            return Err(EditorError::PairedHistoryBlocked {
                transaction: link.transaction,
                blocking_doc: link.first_partner(self_doc).unwrap_or(self_doc),
                reason: PairedHistoryBlockReason::WouldDiscardPartnerBoundary,
            });
        }
        self.insert(patch, None);
        Ok(())
    }

    pub(super) fn push_paired(&mut self, patch: ScenePatch, link: HistoryTransactionLink) {
        self.entries.truncate(self.cursor);
        self.insert(patch, Some(link));
    }

    pub(super) fn pairs_discarded_by_push(
        &self,
    ) -> impl Iterator<Item = &HistoryTransactionLink> + '_ {
        self.entries[self.cursor..]
            .iter()
            .chain(
                self.entries
                    .first()
                    .filter(|_| self.cursor == HISTORY_LIMIT),
            )
            .filter_map(|entry| entry.pair.as_ref())
    }

    fn eviction_index(&self) -> Option<usize> {
        (self.entries.len() == HISTORY_LIMIT).then(|| {
            // A satisfied redo can retain intent while space is available. Evict it first.
            self.entries[self.cursor..]
                .iter()
                .rposition(|entry| !entry.is_step())
                .map_or_else(
                    || {
                        if self.cursor == 0 {
                            HISTORY_LIMIT - 1
                        } else {
                            0
                        }
                    },
                    |offset| self.cursor + offset,
                )
        })
    }

    fn insert(&mut self, patch: ScenePatch, pair: Option<HistoryTransactionLink>) {
        if let Some(index) = self.eviction_index() {
            let removed = self.entries.remove(index);
            if index < self.cursor {
                if !removed.patch().is_empty() {
                    self.base_revision = removed.revision;
                }
                self.cursor -= 1;
            }
        }
        self.next_revision += 1;
        self.entries.insert(
            self.cursor,
            HistoryEntry {
                label: patch.label(),
                intent: Arc::new(patch),
                #[cfg(any(unix, windows))]
                rebased: None,
                pair,
                revision: self.next_revision,
            },
        );
        self.cursor += 1;
    }

    #[cfg(any(unix, windows))]
    pub(super) fn rebase_redo(
        &mut self,
        scene: &SceneDocument,
        registry: &EditorRegistry,
    ) -> Result<(), EditorError> {
        if self.cursor == self.entries.len() {
            return Ok(());
        }
        let mut future = scene.clone();
        for mut entry in self.entries.split_off(self.cursor) {
            let patch = match entry.intent.rebased_redo(&future, registry) {
                Ok(patch) => patch,
                Err(EditorError::MissingEntity(_)) if entry.pair.is_none() => continue,
                Err(error) => return Err(EditorError::ReloadHistoryConflict(Box::new(error))),
            };
            patch.apply(&mut future, true);
            entry.rebased = Some(Arc::new(patch));
            self.entries.push(entry);
        }
        Ok(())
    }

    pub(super) fn rebind(
        &mut self,
        rebind: &SceneSchemaRebind<'_>,
        assets: &AssetBindings,
    ) -> Result<(), SceneDocumentError> {
        let (undo, redo) = self.entries.split_at_mut(self.cursor);
        rebind_history_rows(undo.iter_mut().rev(), rebind, assets, false)?;
        rebind_history_rows(redo.iter_mut(), rebind, assets, true)
    }
}

fn rebind_history_rows<'a>(
    entries: impl Iterator<Item = &'a mut HistoryEntry>,
    rebind: &SceneSchemaRebind<'_>,
    mut assets: &'a AssetBindings,
    forward: bool,
) -> Result<(), SceneDocumentError> {
    for entry in entries {
        Arc::make_mut(&mut entry.intent).rebind(rebind, assets)?;
        #[cfg(any(unix, windows))]
        if let Some(patch) = &mut entry.rebased {
            Arc::make_mut(patch).rebind(rebind, assets)?;
        }
        if let Some(patch) = &entry.patch().assets {
            assets = if forward { &patch.after } else { &patch.before };
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
pub(super) struct ScenePatch {
    tiles: Option<Box<TilePatch>>,
    entities: BTreeSet<EntityUuid>,
    before: Vec<SceneEntity>,
    after: Vec<SceneEntity>,
    assets: Option<AssetPatch>,
    variant: Option<Box<VariantPatch>>,
    // Raw values can refer to aliases declared by a different history step.
    #[cfg(any(unix, windows))]
    unchanged_aliases: Option<Arc<AssetBindings>>,
}

type AssetBindings = BTreeMap<String, SceneAssetRecord>;

#[derive(Clone)]
struct AssetPatch {
    before: AssetBindings,
    after: AssetBindings,
}

#[derive(Clone)]
struct VariantPatch {
    before: Option<PrefabVariant>,
    after: Option<PrefabVariant>,
}

/// A uniform stroke stores only changed indices and their previous packed values.
#[derive(Clone)]
pub(super) struct TilePatch {
    pub entity: EntityUuid,
    pub originals: BTreeMap<usize, u16>,
    pub value: u16,
    pub extent: (u32, u32),
    pub origin: (i32, i32),
    pub tileset: nara_core::AssetId,
}

impl TilePatch {
    pub(super) fn cells(row: &mut SceneEntity) -> Option<&mut [u16]> {
        use nara_reflect::{ComponentTypeId, ComponentValue, Schema};
        use nara_scene::components::TilemapSource;
        let component = row
            .components
            .get_mut(&ComponentTypeId::new(TilemapSource::COMPONENT_ID))?;
        let ComponentValue::Map(fields) = component.value_mut()? else {
            return None;
        };
        let ComponentValue::PackedU16(cells) = fields.get_mut("cells")? else {
            return None;
        };
        Some(cells)
    }
    pub(super) fn apply(&self, row: &mut SceneEntity, forward: bool) {
        let cells = Self::cells(row).expect("validated authored tilemap");
        for (&index, &original) in &self.originals {
            cells[index] = if forward { self.value } else { original };
        }
    }
}

impl ScenePatch {
    pub(super) fn tiles(tiles: TilePatch) -> Self {
        if tiles.originals.is_empty() {
            return Self::default();
        }
        Self {
            entities: BTreeSet::from([tiles.entity]),
            tiles: Some(Box::new(tiles)),
            ..Default::default()
        }
    }

    /// Rough byte estimate for bounded history memory accounting.
    #[allow(dead_code)]
    pub(super) fn estimated_bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>()
            + self.entities.len() * std::mem::size_of::<EntityUuid>()
            + (self.before.len() + self.after.len()) * std::mem::size_of::<SceneEntity>();
        if let Some(assets) = &self.assets {
            bytes += (assets.before.len() + assets.after.len()) * 64;
        }
        if let Some(variant) = &self.variant {
            for side in [&variant.before, &variant.after].into_iter().flatten() {
                bytes += side.added_children.len() * std::mem::size_of::<SceneEntity>()
                    + side.removed_children.len() * std::mem::size_of::<EntityUuid>()
                    + side
                        .overrides
                        .iter()
                        .map(|(k, v)| k.len() + v.as_ron().len())
                        .sum::<usize>()
                    + side
                        .override_baselines
                        .iter()
                        .map(|(k, v)| k.len() + v.value.as_ref().map_or(0, |r| r.as_ron().len()))
                        .sum::<usize>()
                    + side.keyed_list_patches.len() * 128;
            }
        }
        bytes
    }

    fn label(&self) -> String {
        if let Some(tiles) = &self.tiles {
            return if tiles.value == 0 {
                "Erase Tiles"
            } else {
                "Paint Tiles"
            }
            .into();
        }
        if let Some(variant) = &self.variant
            && self.before.is_empty()
            && self.after.is_empty()
        {
            return match (&variant.before, &variant.after) {
                (Some(before), Some(after)) if before.base_prefab != after.base_prefab => {
                    "Retarget Prefab Variant".into()
                }
                (Some(before), Some(after))
                    if before.added_children != after.added_children
                        || before.removed_children != after.removed_children =>
                {
                    "Edit Variant Structure".into()
                }
                (Some(before), Some(after))
                    if before.overrides != after.overrides
                        || before.keyed_list_patches != after.keyed_list_patches
                        || before.override_baselines != after.override_baselines =>
                {
                    "Edit Variant Overrides".into()
                }
                _ => "Edit Prefab Variant".into(),
            };
        }
        match (self.before.as_slice(), self.after.as_slice()) {
            ([], []) => "Edit Assets".into(),
            ([], [row]) => format!("Create {:?}", row.name),
            ([row], []) => format!("Delete {:?}", row.name),
            ([old], [new]) if old.parent != new.parent => format!("Reparent {:?}", new.name),
            ([old], [new]) if old.name != new.name => {
                format!("Rename {:?} -> {:?}", old.name, new.name)
            }
            ([old], [new]) => {
                let component = new
                    .components
                    .iter()
                    .find(|(id, record)| old.components.get(id) != Some(record))
                    .map(|(id, _)| id)
                    .or_else(|| {
                        old.components
                            .keys()
                            .find(|id| !new.components.contains_key(id))
                    });
                if let Some(id) = component {
                    let name = id.as_str().rsplit('.').next().unwrap_or(id.as_str());
                    if name == "Transform"
                        && let (Some(a), Some(b)) = (
                            old.components.get(id).and_then(|v| v.value()),
                            new.components.get(id).and_then(|v| v.value()),
                        )
                    {
                        for (field, action) in [
                            ("translation", "Move"),
                            ("rotation", "Rotate"),
                            ("scale", "Scale"),
                        ] {
                            if a.get(field) != b.get(field) {
                                return format!("{action} {:?}", new.name);
                            }
                        }
                    }
                    return format!("Edit {name} on {:?}", new.name);
                }
                format!("Edit {:?}", new.name)
            }
            (before, after) if before.len() < after.len() => "Create Entities".into(),
            (before, after) if before.len() > after.len() => "Delete Entities".into(),
            (before, after) if before.iter().zip(after).any(|(a, b)| a.parent != b.parent) => {
                "Reparent Entities".into()
            }
            _ => "Edit Components".into(),
        }
    }

    pub(super) fn local_rows_only(&self) -> bool {
        self.assets.is_none()
            && self.variant.is_none()
            && self.before.len() == self.after.len()
            && self.before.iter().zip(&self.after).all(|(before, after)| {
                before.id == after.id
                    && before.parent == after.parent
                    && before.prefab.is_none()
                    && after.prefab.is_none()
            })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.entities.is_empty() && self.assets.is_none() && self.variant.is_none()
    }

    pub(super) fn from_rows(rows: impl IntoIterator<Item = (SceneEntity, SceneEntity)>) -> Self {
        let mut patch = Self::default();
        for (before, after) in rows {
            patch.entities.insert(before.id);
            patch.before.push(before);
            patch.after.push(after);
        }
        patch
    }

    pub(super) fn between(before: &SceneDocument, after: &SceneDocument) -> Self {
        let after_rows: BTreeMap<_, _> = after.entities.iter().map(|row| (row.id, row)).collect();
        let before_ids: BTreeSet<_> = before.entities.iter().map(|row| row.id).collect();
        let mut patch = Self::default();
        for row in &before.entities {
            if after_rows.get(&row.id).copied() != Some(row) {
                patch.entities.insert(row.id);
                patch.before.push(row.clone());
            }
        }
        for row in &after.entities {
            if !before_ids.contains(&row.id) || patch.entities.contains(&row.id) {
                patch.entities.insert(row.id);
                patch.after.push(row.clone());
            }
        }
        if before.assets != after.assets {
            patch.assets = Some(AssetPatch {
                before: before.assets.clone(),
                after: after.assets.clone(),
            });
        }
        if before.variant != after.variant {
            patch.variant = Some(Box::new(VariantPatch {
                before: before.variant.clone(),
                after: after.variant.clone(),
            }));
        }
        #[cfg(any(unix, windows))]
        patch.capture_aliases(&after.assets);
        patch
    }

    fn rebind(
        &mut self,
        rebind: &SceneSchemaRebind<'_>,
        assets: &AssetBindings,
    ) -> Result<(), SceneDocumentError> {
        let context = assets;
        #[cfg(any(unix, windows))]
        let context = self.unchanged_aliases.as_deref().unwrap_or(context);
        let (before, after) = self
            .assets
            .as_ref()
            .map_or((context, context), |patch| (&patch.before, &patch.after));
        rebind.rebind_rows(&mut self.before, before)?;
        rebind.rebind_rows(&mut self.after, after)?;
        if let Some(variant) = &mut self.variant {
            if let Some(before_v) = &mut variant.before {
                rebind.rebind_rows(&mut before_v.added_children, before)?;
            }
            if let Some(after_v) = &mut variant.after {
                rebind.rebind_rows(&mut after_v.added_children, after)?;
            }
        }
        #[cfg(any(unix, windows))]
        if self.unchanged_aliases.is_none() {
            self.capture_aliases(assets);
        }
        Ok(())
    }

    pub(super) fn apply(&self, scene: &mut SceneDocument, forward: bool) {
        if self.is_empty() {
            return;
        }
        if let Some(tiles) = &self.tiles {
            let index = super::row_index(scene, tiles.entity).expect("validated stroke entity");
            tiles.apply(&mut scene.entities[index], forward);
            return;
        }
        if !self.entities.is_empty() {
            let rows = if forward { &self.after } else { &self.before };
            scene
                .entities
                .retain(|row| !self.entities.contains(&row.id));
            scene.entities.extend(rows.iter().cloned());
            scene.entities.sort_unstable_by_key(|row| row.id);
        }
        if let Some(assets) = &self.assets {
            scene.assets = if forward {
                &assets.after
            } else {
                &assets.before
            }
            .clone();
        }
        if let Some(variant) = &self.variant {
            scene.variant = if forward {
                variant.after.clone()
            } else {
                variant.before.clone()
            };
            if let Some(v) = &mut scene.variant {
                v.added_children.sort_unstable_by_key(|row| row.id);
            }
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
mod tests {
    use super::*;
    use crate::{EditorCommand, EditorDocument, EditorRegistry, EditorSession};

    fn session() -> EditorSession {
        let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        scene.entities.push(SceneEntity::new(
            "fc46193e-2e80-4a44-934a-000000000001".parse().unwrap(),
            "Initial",
        ));
        EditorSession::new(
            EditorDocument::new(scene).unwrap(),
            EditorRegistry::default(),
        )
    }

    fn rename(session: &mut EditorSession, name: String) {
        let entity = session.document().scene().entities[0].id;
        assert!(
            session
                .apply(EditorCommand::Rename { entity, name })
                .unwrap()
        );
    }

    #[test]
    fn eviction_preserves_the_saved_revision_at_the_undo_boundary() {
        let mut session = session();
        let folder = tempfile::tempdir().unwrap();
        rename(&mut session, "Saved edit".into());
        session
            .save_as(folder.path().join("saved.scene.ron"))
            .unwrap();
        for step in 0..HISTORY_LIMIT {
            rename(&mut session, format!("Edit {step}"));
        }
        for _ in 0..HISTORY_LIMIT {
            assert!(session.undo().unwrap());
        }
        assert!(!session.undo().unwrap());
        assert!(!session.is_dirty());
        assert_eq!(session.document().scene().entities[0].name, "Saved edit");

        rename(&mut session, "New branch".into());
        assert!(session.is_dirty());
        assert!(!session.redo().unwrap());
        assert!(session.undo().unwrap());
        assert!(!session.is_dirty());
    }

    #[test]
    fn reloading_at_the_undo_boundary_keeps_the_nearest_redo_entries() {
        let mut session = session();
        let folder = tempfile::tempdir().unwrap();
        session
            .save_as(folder.path().join("saved.scene.ron"))
            .unwrap();
        for step in 0..HISTORY_LIMIT {
            rename(&mut session, format!("Edit {step}"));
        }
        for _ in 0..HISTORY_LIMIT {
            assert!(session.undo().unwrap());
        }
        let mut external = session.document().scene().clone();
        external.entities[0].name = "External".into();
        external
            .write(folder.path().join("saved.scene.ron"))
            .unwrap();
        let disk = EditorDocument::open(folder.path().join("saved.scene.ron")).unwrap();
        assert!(session.reload_sources(Some(disk), BTreeMap::new()).unwrap());
        assert_eq!(session.document().scene(), &external);
        assert!(!session.is_dirty());
        assert!(session.undo().unwrap());
        assert_eq!(session.document().scene().entities[0].name, "Initial");
        assert!(session.is_dirty());
        assert!(session.redo().unwrap());
        assert!(!session.is_dirty());
        for step in 0..HISTORY_LIMIT - 1 {
            assert!(session.redo().unwrap());
            assert_eq!(
                session.document().scene().entities[0].name,
                format!("Edit {step}")
            );
        }
        assert!(!session.redo().unwrap());
    }

    #[test]
    fn reloading_discards_noop_redo_without_evicting_valid_edits_or_moving_the_save_cursor() {
        let mut session = session();
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("saved.scene.ron");
        session.save_as(&path).unwrap();
        for step in 0..HISTORY_LIMIT {
            rename(&mut session, format!("Edit {step}"));
        }
        for _ in 0..HISTORY_LIMIT {
            assert!(session.undo().unwrap());
        }
        let mut external = session.document().scene().clone();
        external.entities[0].name = "Edit 0".into();
        external.write(&path).unwrap();
        assert!(
            session
                .reload_sources(Some(EditorDocument::open(path).unwrap()), BTreeMap::new())
                .unwrap()
        );
        assert!(!session.is_dirty());
        assert!(session.undo().unwrap());
        assert_eq!(session.document().scene().entities[0].name, "Initial");
        assert!(session.is_dirty());
        assert!(session.redo().unwrap());
        assert_eq!(session.document().scene(), &external);
        assert!(!session.is_dirty());
        for step in 1..HISTORY_LIMIT {
            assert!(session.redo().unwrap());
            assert_eq!(
                session.document().scene().entities[0].name,
                format!("Edit {step}")
            );
            assert!(session.is_dirty());
        }
        assert!(!session.can_redo());
        assert!(!session.redo().unwrap());
        for _ in 1..HISTORY_LIMIT {
            assert!(session.undo().unwrap());
        }
        assert_eq!(session.document().scene(), &external);
        assert!(!session.is_dirty());
    }

    #[test]
    fn variant_only_scene_patch_is_non_empty_and_round_trips_apply() {
        use nara_core::AssetId;
        use nara_scene::authoring::{OverrideBaseline, RawKeyedListPatch, RawRon};
        let base_asset: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
        let mut before =
            SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea746".parse().unwrap());
        let mut v_before = PrefabVariant::new(base_asset);
        v_before
            .overrides
            .insert("game.Stats.hp".into(), RawRon::from_ron("250").unwrap());
        before.variant = Some(v_before);

        let mut after = before.clone();
        let v_after = after.variant.as_mut().unwrap();
        v_after.overrides.clear();
        v_after.override_baselines.insert(
            "game.Stats.hp".into(),
            OverrideBaseline {
                value: Some(RawRon::from_ron("100").unwrap()),
                removed: false,
                schema_version: nara_reflect::ComponentSchemaVersion::ONE,
            },
        );
        v_after
            .keyed_list_patches
            .insert("game.Rack.slots".into(), RawKeyedListPatch::default());

        let patch = ScenePatch::between(&before, &after);
        assert!(!patch.is_empty());
        assert!(!patch.local_rows_only());
        assert_eq!(patch.label(), "Edit Variant Overrides");
        assert!(patch.estimated_bytes() > 0);

        let mut doc = before.clone();
        patch.apply(&mut doc, true);
        assert_eq!(doc, after);
        patch.apply(&mut doc, false);
        assert_eq!(doc, before);
    }
}
