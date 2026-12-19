use std::{collections::HashMap, num::NonZeroUsize};

use fret_core::UiValue;
use fret_data::DataStore;
use nara_core::EntityUuid;
use nara_editor_core::outliner::{
    OutlinerCursor, OutlinerQuery, OutlinerRow, OutlinerScanBudget, OutlinerSnapshot,
};
use nara_editor_core::{DocumentStamp, HierarchyModel};

use super::{get_str, list, obj, set_bool, set_str, set_value};
use crate::workspace::{JobStatus, OutlinerLensKind, Workspace};

pub const HIERARCHY_DRAG_KIND: i64 = 0x4E41_5248;
const MAX_VISIBLE_ROWS: usize = 200;

fn matches_filter(row: &OutlinerRow<'_>, filter: &str) -> bool {
    match row {
        OutlinerRow::PrefabSource(item) if !filter.is_empty() => {
            item.name.to_lowercase().contains(filter) || item.asset.to_string().contains(filter)
        }
        _ => true,
    }
}

#[derive(Default)]
struct PageStart {
    cursor: Option<OutlinerCursor>,
    scanned: usize,
    matched: usize,
}

pub struct HierarchyPanel {
    #[cfg(test)]
    pub(crate) rebuilds: usize,
    row_to_entity: HashMap<u64, EntityUuid>,
    ordered_entities: Vec<EntityUuid>,
    rows: Vec<UiValue>,
    snapshot: Option<(DocumentStamp, OutlinerSnapshot)>,
    query: Option<OutlinerQuery>,
    folds: HierarchyModel,
    pages: Vec<PageStart>,
    next: Option<PageStart>,
    pub(crate) reveal: bool,
    page_changed: bool,
    filter_revision: u64,
    last_remote: Option<(bool, u64)>,
    last_lens: OutlinerLensKind,
    last_query: String,
    last_selection: Vec<EntityUuid>,
}

impl Default for HierarchyPanel {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            rebuilds: 0,
            row_to_entity: HashMap::new(),
            ordered_entities: Vec::with_capacity(MAX_VISIBLE_ROWS),
            rows: Vec::with_capacity(MAX_VISIBLE_ROWS),
            snapshot: None,
            query: None,
            folds: HierarchyModel::default(),
            pages: Vec::new(),
            next: None,
            reveal: false,
            page_changed: false,
            filter_revision: 0,
            last_remote: None,
            last_lens: OutlinerLensKind::Spatial,
            last_query: String::new(),
            last_selection: Vec::new(),
        }
    }
}

impl HierarchyPanel {
    pub fn seed(store: &mut DataStore) {
        super::set_i64(store, "nara.hierarchy.drag_kind", HIERARCHY_DRAG_KIND);
        set_value(store, "nara.hierarchy.presets", list([]));
        set_value(store, "nara.hierarchy.context_x", UiValue::F64(0.));
        set_value(store, "nara.hierarchy.context_y", UiValue::F64(0.));
        set_bool(store, "nara.hierarchy.more", false);
        set_bool(store, "nara.hierarchy.back", false);
        set_str(store, "nara.hierarchy.query", "");
        set_str(store, "nara.hierarchy.lens", "spatial");
        set_str(store, "nara.hierarchy.tab", "tree");
        set_bool(store, "nara.hierarchy.remote_active", false);
        set_bool(store, "nara.hierarchy.remote_empty", true);
        set_str(store, "nara.hierarchy.remote_status", "");
        set_value(store, "nara.hierarchy.remote_rows", list([]));
        set_str(store, "nara.hierarchy.summary", "0 entities");
        set_value(store, "nara.hierarchy.rows", list([]));
    }

    pub fn entity_for_row(&self, row_key: u64) -> Option<EntityUuid> {
        self.row_to_entity.get(&row_key).copied()
    }

    pub fn drop_row(&self, ws: &mut Workspace, source: u64, destination: u64) -> bool {
        if ws.outliner_lens != OutlinerLensKind::Spatial
            || self.last_lens != ws.outliner_lens
            || self
                .snapshot
                .as_ref()
                .is_none_or(|(stamp, _)| *stamp != ws.session().stamp())
        {
            return false;
        }
        let Some(child) = self.entity_for_row(source) else {
            return false;
        };
        let parent = match destination {
            0 => None,
            key => match self.entity_for_row(key) {
                Some(id) if id != child => Some(id),
                _ => return false,
            },
        };
        let state = ws.session().selection();
        if !state.selectable(child) || parent.is_some_and(|id| !state.selectable(id)) {
            return false;
        }
        ws.reparent_entity(child, parent)
    }

    pub(crate) fn visible_order(&self) -> &[EntityUuid] {
        &self.ordered_entities
    }

    pub fn range_selection(
        &self,
        anchor: Option<EntityUuid>,
        clicked: EntityUuid,
    ) -> Vec<EntityUuid> {
        let mut selection = nara_editor_core::SelectionState::default();
        selection.replace(anchor);
        self.select_range(&mut selection, clicked);
        selection.entities().to_vec()
    }

    pub(crate) fn select_range(
        &self,
        selection: &mut nara_editor_core::SelectionState,
        clicked: EntityUuid,
    ) {
        if selection
            .anchor()
            .is_none_or(|anchor| self.visible_order().contains(&anchor))
            && self.visible_order().contains(&clicked)
        {
            selection.select(
                clicked,
                nara_editor_core::SelectionMode::Range,
                self.visible_order(),
            );
            return;
        }
        let mut order = Vec::new();
        if let (Some((_, snapshot)), Some(query)) = (&self.snapshot, &self.query)
            && self.last_lens != OutlinerLensKind::Remote
        {
            let filter = self.last_query.to_lowercase();
            let mut cursor = None;
            loop {
                let page = snapshot
                    .page(
                        query,
                        OutlinerScanBudget {
                            max_scanned_entities: NonZeroUsize::new(1024).unwrap(),
                        },
                        cursor.as_ref(),
                    )
                    .expect("cached query and snapshot");
                order.extend(
                    page.rows
                        .into_iter()
                        .filter(|row| matches_filter(row, &filter))
                        .filter_map(|row| match row {
                            OutlinerRow::SpatialTree(item) => Some(item.entity),
                            OutlinerRow::PrefabSource(item) => Some(item.instance),
                            _ => None,
                        }),
                );
                cursor = page.next_cursor;
                if cursor.is_none() {
                    break;
                }
            }
        }
        selection.select(
            clicked,
            nara_editor_core::SelectionMode::Range,
            if order.is_empty() {
                self.visible_order()
            } else {
                &order
            },
        );
    }

    pub fn turn_page(&mut self, forward: bool) -> bool {
        if forward {
            let Some(next) = self.next.take() else {
                return false;
            };
            self.pages.push(next);
        } else if self.pages.pop().is_none() {
            return false;
        }
        self.page_changed = true;
        true
    }

    // The order, indentation and icons belong to the page, independently of selection.
    // Fret shares the immutable objects, so only clone maps whose flags actually change.
    fn patch_flags(
        &mut self,
        store: &mut DataStore,
        state: &nara_editor_core::SelectionState,
        remote: bool,
    ) {
        let mut changed = false;
        for (row, &id) in self.rows.iter_mut().zip(&self.ordered_entities) {
            let UiValue::Object(fields) = row else {
                continue;
            };
            for (key, value) in [
                ("selected", state.entities().contains(&id)),
                ("hidden", state.hidden().contains(&id)),
                ("locked", state.is_locked(id)),
            ] {
                if fields
                    .get(key)
                    .and_then(UiValue::as_bool)
                    .is_some_and(|old| old != value)
                {
                    std::sync::Arc::make_mut(fields).insert(key.into(), UiValue::Bool(value));
                    changed = true;
                }
            }
        }
        if changed {
            let path = if remote {
                "nara.hierarchy.remote_rows"
            } else {
                "nara.hierarchy.rows"
            };
            set_value(store, path, list(self.rows.iter().cloned()));
        }
    }

    pub fn sync(&mut self, store: &mut DataStore, workspace: &Workspace, force: bool) {
        if std::mem::take(&mut self.reveal) {
            let active = workspace.session().selection().active();
            let label = workspace
                .session()
                .preview_scene()
                .entities
                .iter()
                .find(|row| Some(row.id) == active)
                .map_or("", |row| row.name.as_str());
            set_str(store, "nara.hierarchy.query", label);
            self.pages.clear();
            self.page_changed = true;
        }
        let query = get_str(store, "nara.hierarchy.query").unwrap_or("");
        let remote = workspace.outliner_lens == OutlinerLensKind::Remote;
        let playing = matches!(
            workspace.status,
            JobStatus::Starting | JobStatus::Running | JobStatus::Paused
        );
        let remote_state = remote.then_some((playing, workspace.live_revision));
        let stamp = workspace.session().stamp();
        let state = workspace.session().selection();
        let selection = state.entities();
        let rebuild = self.snapshot.as_ref().is_none_or(|(key, _)| *key != stamp);
        // Cursors are bound to a specific snapshot. Replay the previous scan
        // boundaries against the new snapshot when the query has not changed.
        let same_query = self.last_lens == workspace.outliner_lens
            && self.last_query == query
            && self.folds == workspace.hierarchy
            && self
                .snapshot
                .as_ref()
                .is_some_and(|(key, _)| key.id == stamp.id);
        if rebuild {
            self.snapshot = Some((stamp, workspace.outliner_snapshot()));
        }
        if rebuild || !same_query {
            let prepared = OutlinerQuery::new(workspace.outliner_lens(query));
            if same_query && !remote {
                let snapshot = &self.snapshot.as_ref().unwrap().1;
                let mut scanned = 0;
                let mut cursor = None;
                let mut matched = 0;
                let filter = query.to_lowercase();
                self.pages.retain_mut(|start| {
                    if scanned > 0 && cursor.is_none() {
                        return false;
                    }
                    let page = snapshot
                        .page(
                            &prepared,
                            OutlinerScanBudget {
                                max_scanned_entities: NonZeroUsize::new(start.scanned - scanned)
                                    .unwrap(),
                            },
                            cursor.as_ref(),
                        )
                        .expect("fresh snapshot cursor");
                    scanned = start.scanned;
                    matched += page
                        .rows
                        .iter()
                        .filter(|row| matches_filter(row, &filter))
                        .count();
                    start.matched = matched;
                    cursor = page.next_cursor;
                    start.cursor.clone_from(&cursor);
                    cursor.is_some()
                });
            } else {
                self.pages.clear();
            }
            self.query = Some(prepared);
            self.folds = workspace.hierarchy.clone();
        } else if !self.page_changed && self.last_remote == remote_state {
            if self.filter_revision != state.filter_revision() || self.last_selection != selection {
                self.filter_revision = state.filter_revision();
                self.last_selection.clear();
                self.last_selection.extend_from_slice(selection);
                self.patch_flags(store, state, remote);
                return;
            }
            if !force {
                return;
            }
        }
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        self.filter_revision = state.filter_revision();
        self.last_remote = remote_state;
        self.page_changed = false;
        self.last_lens = workspace.outliner_lens;
        self.last_query.clear();
        self.last_query.push_str(query);
        self.last_selection.clear();
        self.last_selection.extend_from_slice(selection);

        let (lens_name, tab) = match workspace.outliner_lens {
            OutlinerLensKind::Spatial => ("spatial", "tree"),
            OutlinerLensKind::Prefab => ("prefab", "prefabs"),
            OutlinerLensKind::Remote => ("remote", "remote"),
        };
        set_str(store, "nara.hierarchy.tab", tab);
        set_bool(store, "nara.hierarchy.remote_active", remote);
        set_str(store, "nara.hierarchy.lens", lens_name);

        self.row_to_entity.clear();
        self.ordered_entities.clear();
        self.rows.clear();
        if remote {
            let waiting = if !playing && workspace.live_deltas.is_empty() {
                Some("Start Play to inspect live runtime entities")
            } else if workspace.live_document().is_none() {
                Some("Waiting for the Play scene…")
            } else if workspace.live_document() != Some(workspace.active_tab().id) {
                Some("Open the Play scene to inspect its entities")
            } else {
                None
            };
            if let Some(message) = waiting {
                self.pages.clear();
                self.next = None;
                set_bool(store, "nara.hierarchy.more", false);
                set_bool(store, "nara.hierarchy.back", false);
                set_bool(store, "nara.hierarchy.remote_empty", true);
                set_str(store, "nara.hierarchy.remote_status", message);
                set_value(store, "nara.hierarchy.remote_rows", list([]));
                return;
            }
        }
        let fields = remote.then(|| workspace.remote_fields());
        let snapshot = &self.snapshot.as_ref().expect("cached snapshot").1;
        let query_ref = self.query.as_ref().expect("prepared lens");
        let filter = if self.last_lens == OutlinerLensKind::Prefab {
            self.last_query.to_lowercase()
        } else {
            String::new()
        };
        let start = self.pages.last();
        let mut cursor = start.and_then(|p| p.cursor.clone());
        let mut scanned = start.map_or(0, |p| p.scanned);
        let mut matched = start.map_or(0, |p| p.matched);
        let scan_limit = scanned + 10_000;
        let rows = &mut self.rows;
        loop {
            let budget = OutlinerScanBudget {
                max_scanned_entities: NonZeroUsize::new(
                    (MAX_VISIBLE_ROWS - rows.len()).min(scan_limit - scanned),
                )
                .expect("positive page budget"),
            };
            let page = snapshot
                .page(query_ref, budget, cursor.as_ref())
                .expect("cursor stays with its snapshot and query");
            scanned += page.scanned_entities;
            cursor = page.next_cursor;
            for row in page.rows {
                if !matches_filter(&row, &filter) {
                    continue;
                }
                if let Some(fields) = &fields {
                    let OutlinerRow::SpatialTree(item) = row else {
                        continue;
                    };
                    if !workspace.tracks_runtime_entity(item.entity) {
                        continue;
                    }
                    matched += 1;
                    let key = matched as u64;
                    let (count, summary) = fields.get(&item.entity).copied().unwrap_or_default();
                    let badge = if count == 0 {
                        String::new()
                    } else {
                        format!("{count} live")
                    };
                    self.row_to_entity.insert(key, item.entity);
                    self.ordered_entities.push(item.entity);
                    rows.push(obj([
                        ("id", UiValue::U64(key)),
                        ("label", item.name.into()),
                        ("indent_px", UiValue::F64(item.depth.min(8) as f64 * 12.0)),
                        ("badge", badge.into()),
                        ("summary", summary.into()),
                        ("selected", UiValue::Bool(selection.contains(&item.entity))),
                    ]));
                    continue;
                }
                matched += 1;
                let row_id = matched as u64;
                match row {
                    OutlinerRow::SpatialTree(item) => {
                        self.row_to_entity.insert(row_id, item.entity);
                        self.ordered_entities.push(item.entity);
                        let inherited = workspace.session().is_inherited_entity(item.entity);
                        let selected = selection.contains(&item.entity);
                        let entities = &workspace.session().preview_scene().entities;
                        let authored = &workspace.session().document().scene().entities;
                        let instance = inherited
                            || authored
                                .binary_search_by_key(&item.entity, |row| row.id)
                                .is_ok_and(|i| authored[i].prefab.is_some());
                        let icon = if instance {
                            "prefab"
                        } else if let Ok(index) =
                            entities.binary_search_by_key(&item.entity, |row| row.id)
                        {
                            entities[index]
                                .components
                                .keys()
                                .find_map(|key| {
                                    let name = key.as_str();
                                    if name.contains("Camera") {
                                        Some("camera")
                                    } else if name.contains("Light") {
                                        Some("light")
                                    } else if name.contains("Mesh") || name.contains("Model") {
                                        Some("mesh")
                                    } else if name.contains("Sprite") {
                                        Some("sprite")
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or("entity")
                        } else {
                            "entity"
                        };
                        let badge = if instance { "Prefab" } else { "" };
                        rows.push(obj([
                            ("id", UiValue::U64(row_id)),
                            ("label", item.name.into()),
                            ("icon", icon.into()),
                            ("badge", badge.into()),
                            ("indent_px", UiValue::F64(item.depth.min(8) as f64 * 14.0)),
                            (
                                "guides",
                                list((0..item.depth.min(8)).map(|i| UiValue::U64(i as u64 + 1))),
                            ),
                            (
                                "hidden",
                                UiValue::Bool(state.hidden().contains(&item.entity)),
                            ),
                            ("locked", UiValue::Bool(state.is_locked(item.entity))),
                            ("has_children", UiValue::Bool(item.has_children)),
                            ("collapsed", UiValue::Bool(item.collapsed)),
                            ("selected", UiValue::Bool(selected)),
                            ("inherited", UiValue::Bool(inherited)),
                        ]));
                    }
                    OutlinerRow::PrefabSource(item) => {
                        self.row_to_entity.insert(row_id, item.instance);
                        self.ordered_entities.push(item.instance);
                        let selected = selection.contains(&item.instance);
                        let badge = format!(
                            "{} ovr",
                            item.overrides.fields
                                + item.overrides.added_components
                                + item.overrides.removed_components
                        );
                        rows.push(obj([
                            ("id", UiValue::U64(row_id)),
                            ("label", item.name.as_str().into()),
                            ("badge", badge.into()),
                            ("icon", "prefab".into()),
                            ("guides", list([])),
                            (
                                "hidden",
                                UiValue::Bool(state.hidden().contains(&item.instance)),
                            ),
                            ("locked", UiValue::Bool(state.is_locked(item.instance))),
                            ("indent_px", UiValue::F64(0.0)),
                            ("has_children", UiValue::Bool(false)),
                            ("collapsed", UiValue::Bool(false)),
                            ("selected", UiValue::Bool(selected)),
                            ("inherited", UiValue::Bool(true)),
                        ]));
                    }
                    OutlinerRow::LiveQuery(item) => {
                        rows.push(obj([
                            ("id", UiValue::U64(row_id)),
                            ("label", item.name.as_str().into()),
                            ("badge", "Live".into()),
                            ("icon", "entity".into()),
                            ("guides", list([])),
                            ("hidden", UiValue::Bool(false)),
                            ("locked", UiValue::Bool(false)),
                            ("indent_px", UiValue::F64(0.0)),
                            ("has_children", UiValue::Bool(false)),
                            ("collapsed", UiValue::Bool(false)),
                            ("selected", UiValue::Bool(false)),
                            ("inherited", UiValue::Bool(false)),
                        ]));
                    }
                }
            }
            if cursor.is_none() || rows.len() == MAX_VISIBLE_ROWS || scanned >= scan_limit {
                break;
            }
        }
        self.next = cursor.map(|cursor| PageStart {
            cursor: Some(cursor),
            scanned,
            matched,
        });
        set_bool(store, "nara.hierarchy.more", self.next.is_some());
        set_bool(store, "nara.hierarchy.back", !self.pages.is_empty());
        let total_label = format!("{matched} matched · {scanned} scanned");
        set_str(store, "nara.hierarchy.summary", total_label);
        if remote {
            let status = if rows.is_empty() {
                "No matching runtime entities"
            } else if playing {
                "Live · select an entity to sample its fields"
            } else {
                "Post-Play · pending changes"
            };
            set_bool(store, "nara.hierarchy.remote_empty", rows.is_empty());
            set_str(store, "nara.hierarchy.remote_status", status);
            set_value(
                store,
                "nara.hierarchy.remote_rows",
                list(rows.iter().cloned()),
            );
        } else {
            set_value(store, "nara.hierarchy.rows", list(rows.iter().cloned()));
        }
    }
}
#[cfg(test)]
#[test]
fn filtered_query_resumes_after_ten_thousand_candidates() {
    use crate::workspace::DocumentTab;
    use nara_editor_core::{EditorDocument, EditorSession};
    use nara_scene::authoring::{SceneDocument, SceneEntity};
    let (_copy, mut ws) = crate::workspace::fixture();
    let mut scene = SceneDocument::new("574fbb23-dd66-4b82-be33-000000001111".parse().unwrap());
    for i in 1..=10001 {
        let entity = EntityUuid::try_from_uuid(uuid::Uuid::from_u128(i)).unwrap();
        scene.entities.push(SceneEntity::new(
            entity,
            if i == 10001 { "needle" } else { "haystack" },
        ));
    }
    let session = EditorSession::new(
        EditorDocument::new(scene).unwrap(),
        ws.session().registry().clone(),
    );
    let id = ws.documents.open_scene(session).unwrap();
    ws.tabs.push(DocumentTab {
        id,
        title: "Large".into(),
        opened_asset: None,
    });
    ws.switch_tab(id);
    let mut panel = HierarchyPanel::default();
    let mut store = DataStore::new();
    HierarchyPanel::seed(&mut store);
    set_str(&mut store, "nara.hierarchy.query", "needle");
    panel.sync(&mut store, &ws, false);
    assert_eq!(
        get_str(&store, "nara.hierarchy.summary"),
        Some("0 matched · 10000 scanned")
    );
    assert!(panel.turn_page(true));
    panel.sync(&mut store, &ws, false);
    assert_eq!(
        get_str(&store, "nara.hierarchy.summary"),
        Some("1 matched · 10001 scanned")
    );
    assert_eq!(panel.ordered_entities.len(), 1);
    assert!(panel.turn_page(false));
    panel.sync(&mut store, &ws, false);
    assert!(panel.ordered_entities.is_empty());
    ws.switch_tab(ws.tabs[0].id);
    ws.outliner_lens = OutlinerLensKind::Prefab;
    panel.sync(&mut store, &ws, false);
    assert!(panel.ordered_entities.is_empty());
    set_str(&mut store, "nara.hierarchy.query", "pOwEr CeLl");
    panel.sync(&mut store, &ws, false);
    assert!(!panel.ordered_entities.is_empty());
}
