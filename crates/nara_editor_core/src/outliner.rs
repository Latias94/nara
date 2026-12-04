//! Read-only Outliner snapshots and budgeted queries for editor panels and tools.

use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroUsize,
    ops::Range,
    sync::Arc,
};

use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_reflect::ComponentTypeId;
use nara_scene::{LiveEntityAddress, SceneInstanceId, authoring::SceneEntity};
use thiserror::Error;

use crate::{DocumentRevision, EditorSession, HierarchyModel};

#[cfg(test)]
mod tests;

/// Identifies the authored projection or live sample captured by an index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlinerStamp {
    Authored {
        document: DocumentId,
        revision: DocumentRevision,
    },
    Live(LiveOutlinerStamp),
}

/// Live entity addresses only have meaning within the originating Play session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveOutlinerStamp {
    pub session_epoch: u64,
    pub snapshot_sequence: u64,
}

#[derive(Debug, Clone)]
pub enum OutlinerLens {
    /// Case-insensitive substring matches for names and component IDs in tree order.
    /// Folds still hide descendants. Filtering does not add nonmatching ancestors.
    SpatialTree {
        text: String,
        folds: HierarchyModel,
    },
    /// Authored prefab mounts ordered by source asset and then by entity UUID.
    PrefabSource {
        asset: Option<AssetId>,
    },
    LiveQuery(LiveComponentFilter),
}

/// Freeze the lens (including its fold state) once and reuse it across pages.
/// Create a new query when the lens, filter, or folds change.
#[derive(Debug, Clone)]
pub struct OutlinerQuery(Arc<OutlinerLens>);

impl OutlinerQuery {
    pub fn new(mut lens: OutlinerLens) -> Self {
        if let OutlinerLens::SpatialTree { text, .. } = &mut lens {
            *text = text.to_lowercase();
        }
        Self(Arc::new(lens))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveComponentFilter {
    pub instance: Option<SceneInstanceId>,
    pub all_of: BTreeSet<ComponentTypeId>,
    /// Empty accepts any component set that satisfies the other predicates.
    pub any_of: BTreeSet<ComponentTypeId>,
    pub none_of: BTreeSet<ComponentTypeId>,
}

impl LiveComponentFilter {
    fn matches(&self, row: &LiveOutlinerEntity) -> bool {
        self.instance.is_none_or(|id| id == row.address.instance)
            && self.all_of.is_subset(&row.components)
            && (self.any_of.is_empty() || !self.any_of.is_disjoint(&row.components))
            && self.none_of.is_disjoint(&row.components)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveOutlinerEntity {
    pub address: LiveEntityAddress,
    pub name: String,
    pub components: BTreeSet<ComponentTypeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutlinerScanBudget {
    pub max_scanned_entities: NonZeroUsize,
}

/// In-memory resume token. It is valid only for the exact index and prepared query that issued it.
#[derive(Debug, Clone)]
pub struct OutlinerCursor {
    index: Arc<()>,
    query: Arc<OutlinerLens>,
    next_offset: usize,
}

#[derive(Debug)]
pub struct OutlinerPage<'a> {
    pub stamp: OutlinerStamp,
    pub rows: Vec<OutlinerRow<'a>>,
    /// Entity candidates visited, including those rejected by the filter.
    pub scanned_entities: usize,
    /// A filtered page can be empty even when more candidates remain.
    pub next_cursor: Option<OutlinerCursor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlinerRow<'a> {
    SpatialTree(SpatialOutlinerRow<'a>),
    PrefabSource(&'a PrefabOutlinerRow),
    LiveQuery(&'a LiveOutlinerEntity),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpatialOutlinerRow<'a> {
    pub entity: EntityUuid,
    pub parent: Option<EntityUuid>,
    pub name: &'a str,
    pub depth: usize,
    pub has_children: bool,
    pub collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefabOutlinerRow {
    pub asset: AssetId,
    pub instance: EntityUuid,
    pub name: String,
    pub resolution: PrefabResolution,
    pub overrides: PrefabOverrideCounts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefabResolution {
    Resolved,
    /// The mount has no projection, but its source is not confirmed missing.
    Unresolved,
    /// Asset discovery confirmed that the mount's direct source is missing.
    Missing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefabOverrideCounts {
    pub fields: usize,
    pub added_components: usize,
    pub removed_components: usize,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum OutlinerError {
    #[error("outliner cursor belongs to a different snapshot")]
    StaleSnapshot,
    #[error("outliner cursor belongs to a different lens, filter, or fold state")]
    StaleQuery,
    #[error("outliner lens is not available on this snapshot kind")]
    LensUnavailable,
    #[error("live outliner snapshot repeats entity address {0:?}")]
    DuplicateLiveAddress(LiveEntityAddress),
}

/// Immutable, reusable index. Build explicitly on document or sample changes, not per page.
pub struct OutlinerSnapshot {
    stamp: OutlinerStamp,
    identity: Arc<()>,
    rows: IndexedRows,
}

impl OutlinerSnapshot {
    /// Indexes the editor projection for the spatial lens and authored mounts for the prefab lens.
    /// `missing_prefabs` contains confirmed missing direct sources from asset discovery. This
    /// method does not load assets or expand prefabs.
    pub fn from_session(session: &EditorSession, missing_prefabs: &BTreeSet<AssetId>) -> Self {
        let authored = session.document().scene();
        let expanded = session.expanded_scene();
        let spatial = spatial_index(&session.preview_scene().entities);
        let mut prefabs: Vec<_> = authored
            .entities
            .iter()
            .filter_map(|row| {
                let mount = row.prefab.as_ref()?;
                let resolution = if missing_prefabs.contains(&mount.asset) {
                    PrefabResolution::Missing
                } else if expanded.is_some_and(|scene| scene.provenance.contains_key(&row.id)) {
                    PrefabResolution::Resolved
                } else {
                    PrefabResolution::Unresolved
                };
                Some(PrefabOutlinerRow {
                    asset: mount.asset,
                    instance: row.id,
                    name: row.name.clone(),
                    resolution,
                    overrides: PrefabOverrideCounts {
                        fields: mount.overrides.len(),
                        added_components: mount.added_components.len() + row.components.len(),
                        removed_components: mount.removed_components.len(),
                    },
                })
            })
            .collect();
        prefabs.sort_unstable_by_key(|row| (row.asset, row.instance));
        let mut prefab_ranges = BTreeMap::new();
        let mut start = 0;
        for group in prefabs.chunk_by(|left, right| left.asset == right.asset) {
            let end = start + group.len();
            prefab_ranges.insert(group[0].asset, start..end);
            start = end;
        }
        Self {
            stamp: OutlinerStamp::Authored {
                document: authored.id,
                revision: session.revision(),
            },
            identity: Arc::new(()),
            rows: IndexedRows::Authored {
                spatial,
                prefabs,
                prefab_ranges,
            },
        }
    }

    /// Indexes a captured live sample without retaining ECS handles or consulting the running world.
    pub fn from_live(
        stamp: LiveOutlinerStamp,
        mut entities: Vec<LiveOutlinerEntity>,
    ) -> Result<Self, OutlinerError> {
        entities.sort_unstable_by_key(|row| row.address);
        if let Some(pair) = entities
            .windows(2)
            .find(|pair| pair[0].address == pair[1].address)
        {
            return Err(OutlinerError::DuplicateLiveAddress(pair[0].address));
        }
        Ok(Self {
            stamp: OutlinerStamp::Live(stamp),
            identity: Arc::new(()),
            rows: IndexedRows::Live(entities),
        })
    }

    pub fn stamp(&self) -> OutlinerStamp {
        self.stamp
    }

    /// Scans at most the requested number of candidates. Folded subtrees and unrelated prefab
    /// groups are skipped through the index, without visiting their entities.
    pub fn page(
        &self,
        query: &OutlinerQuery,
        scan_budget: OutlinerScanBudget,
        cursor: Option<&OutlinerCursor>,
    ) -> Result<OutlinerPage<'_>, OutlinerError> {
        if let Some(cursor) = cursor {
            if !Arc::ptr_eq(&self.identity, &cursor.index) {
                return Err(OutlinerError::StaleSnapshot);
            }
            if !Arc::ptr_eq(&query.0, &cursor.query) {
                return Err(OutlinerError::StaleQuery);
            }
        }
        let start = cursor.map(|cursor| cursor.next_offset);
        let limit = scan_budget.max_scanned_entities.get();
        let (rows, scanned_entities, next_offset) = match (&self.rows, query.0.as_ref()) {
            (IndexedRows::Authored { spatial, .. }, OutlinerLens::SpatialTree { text, folds }) => {
                scan(0..spatial.len(), start, limit, |offset| {
                    let entry = &spatial[offset];
                    let has_children = entry.subtree_end > offset + 1;
                    let collapsed = has_children && folds.is_collapsed(entry.entity);
                    let next = if collapsed {
                        entry.subtree_end
                    } else {
                        offset + 1
                    };
                    let row = entry.matches(text).then_some(OutlinerRow::SpatialTree(
                        SpatialOutlinerRow {
                            entity: entry.entity,
                            parent: entry.parent,
                            name: &entry.name,
                            depth: entry.depth,
                            has_children,
                            collapsed,
                        },
                    ));
                    (next, row)
                })
            }
            (
                IndexedRows::Authored {
                    prefabs,
                    prefab_ranges,
                    ..
                },
                OutlinerLens::PrefabSource { asset },
            ) => {
                let range = match asset {
                    Some(asset) => prefab_ranges.get(asset).cloned().unwrap_or_default(),
                    None => 0..prefabs.len(),
                };
                scan(range, start, limit, |offset| {
                    (
                        offset + 1,
                        Some(OutlinerRow::PrefabSource(&prefabs[offset])),
                    )
                })
            }
            (IndexedRows::Live(entities), OutlinerLens::LiveQuery(filter)) => {
                scan(0..entities.len(), start, limit, |offset| {
                    let row = &entities[offset];
                    (
                        offset + 1,
                        filter.matches(row).then_some(OutlinerRow::LiveQuery(row)),
                    )
                })
            }
            _ => return Err(OutlinerError::LensUnavailable),
        };
        Ok(OutlinerPage {
            stamp: self.stamp,
            rows,
            scanned_entities,
            next_cursor: next_offset.map(|next_offset| OutlinerCursor {
                index: Arc::clone(&self.identity),
                query: Arc::clone(&query.0),
                next_offset,
            }),
        })
    }
}

fn scan<'a>(
    range: Range<usize>,
    start: Option<usize>,
    limit: usize,
    mut visit: impl FnMut(usize) -> (usize, Option<OutlinerRow<'a>>),
) -> (Vec<OutlinerRow<'a>>, usize, Option<usize>) {
    let mut offset = start.unwrap_or(range.start);
    let mut rows = Vec::new();
    let mut scanned = 0;
    while offset < range.end && scanned < limit {
        let (next, row) = visit(offset);
        offset = next;
        scanned += 1;
        rows.extend(row);
    }
    (rows, scanned, (offset < range.end).then_some(offset))
}

enum IndexedRows {
    Authored {
        spatial: Vec<SpatialEntry>,
        prefabs: Vec<PrefabOutlinerRow>,
        prefab_ranges: BTreeMap<AssetId, Range<usize>>,
    },
    Live(Vec<LiveOutlinerEntity>),
}

struct SpatialEntry {
    entity: EntityUuid,
    parent: Option<EntityUuid>,
    name: String,
    lower_name: String,
    lower_components: Vec<String>,
    depth: usize,
    subtree_end: usize,
}

impl SpatialEntry {
    fn matches(&self, text: &str) -> bool {
        self.lower_name.contains(text)
            || self
                .lower_components
                .iter()
                .any(|component| component.contains(text))
    }
}

enum TreeVisit<'a> {
    Entity(&'a SceneEntity, usize),
    EndSubtree(usize),
}

fn spatial_index(entities: &[SceneEntity]) -> Vec<SpatialEntry> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for entity in entities {
        groups.entry(entity.parent).or_default().push(entity);
    }
    for siblings in groups.values_mut() {
        siblings.sort_unstable_by_key(|row| row.id);
    }
    let mut pending: Vec<_> = groups
        .remove(&None)
        .into_iter()
        .flatten()
        .rev()
        .map(|row| TreeVisit::Entity(row, 0))
        .collect();
    let mut spatial = Vec::<SpatialEntry>::with_capacity(entities.len());
    while let Some(visit) = pending.pop() {
        match visit {
            TreeVisit::Entity(row, depth) => {
                let offset = spatial.len();
                spatial.push(SpatialEntry {
                    entity: row.id,
                    parent: row.parent,
                    name: row.name.clone(),
                    lower_name: row.name.to_lowercase(),
                    lower_components: row
                        .components
                        .keys()
                        .chain(
                            row.prefab
                                .iter()
                                .flat_map(|mount| mount.added_components.keys()),
                        )
                        .map(|component| component.as_str().to_lowercase())
                        .collect(),
                    depth,
                    subtree_end: offset + 1,
                });
                if let Some(children) = groups.remove(&Some(row.id)) {
                    pending.push(TreeVisit::EndSubtree(offset));
                    pending.extend(
                        children
                            .into_iter()
                            .rev()
                            .map(|row| TreeVisit::Entity(row, depth + 1)),
                    );
                }
            }
            TreeVisit::EndSubtree(offset) => spatial[offset].subtree_end = spatial.len(),
        }
    }
    spatial
}
