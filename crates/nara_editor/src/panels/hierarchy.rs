use std::{collections::HashMap, num::NonZeroUsize};

use fret_core::UiValue;
use fret_data::DataStore;
use nara_core::EntityUuid;
use nara_editor_core::outliner::{OutlinerQuery, OutlinerRow, OutlinerScanBudget};

use super::{get_str, list, obj, set_str, set_value};
use crate::workspace::{OutlinerLensKind, Workspace};

const MAX_VISIBLE_ROWS: usize = 200;

pub struct HierarchyPanel {
    row_to_entity: HashMap<u64, EntityUuid>,
    ordered_entities: Vec<EntityUuid>,
    last_revision: u64,
    last_lens: OutlinerLensKind,
    last_query: String,
    last_selection: Vec<EntityUuid>,
}

impl Default for HierarchyPanel {
    fn default() -> Self {
        Self {
            row_to_entity: HashMap::new(),
            ordered_entities: Vec::new(),
            last_revision: 0,
            last_lens: OutlinerLensKind::Spatial,
            last_query: String::new(),
            last_selection: Vec::new(),
        }
    }
}

impl HierarchyPanel {
    pub fn seed(store: &mut DataStore) {
        set_str(store, "nara.hierarchy.query", "");
        set_str(store, "nara.hierarchy.lens", "spatial");
        set_str(store, "nara.hierarchy.summary", "0 entities");
        set_value(store, "nara.hierarchy.rows", list([]));
    }

    pub fn entity_for_row(&self, row_key: u64) -> Option<EntityUuid> {
        self.row_to_entity.get(&row_key).copied()
    }

    pub fn range_selection(
        &self,
        anchor: Option<EntityUuid>,
        clicked: EntityUuid,
    ) -> Vec<EntityUuid> {
        let Some(anchor) = anchor else {
            return vec![clicked];
        };
        let Some(a) = self.ordered_entities.iter().position(|e| *e == anchor) else {
            return vec![clicked];
        };
        let Some(b) = self.ordered_entities.iter().position(|e| *e == clicked) else {
            return vec![clicked];
        };
        let (start, end) = if a <= b { (a, b) } else { (b, a) };
        self.ordered_entities[start..=end].to_vec()
    }

    pub fn sync(&mut self, store: &mut DataStore, workspace: &Workspace, force: bool) {
        let query = get_str(store, "nara.hierarchy.query")
            .unwrap_or("")
            .to_owned();
        let revision = workspace.revision();
        let selection = workspace.session().selection().entities();
        if !force
            && self.last_revision == revision
            && self.last_lens == workspace.outliner_lens
            && self.last_query == query
            && self.last_selection == selection
        {
            return;
        }
        self.last_revision = revision;
        self.last_lens = workspace.outliner_lens;
        self.last_query = query.clone();
        self.last_selection = selection.to_vec();

        let lens_name = match workspace.outliner_lens {
            OutlinerLensKind::Spatial => "spatial",
            OutlinerLensKind::Prefab => "prefab",
        };
        set_str(store, "nara.hierarchy.lens", lens_name);

        let snapshot = workspace.outliner_snapshot();
        let outliner_query = OutlinerQuery::new(workspace.outliner_lens(&query));
        const MAX_SCAN: NonZeroUsize = match NonZeroUsize::new(10_000) {
            Some(n) => n,
            None => unreachable!(),
        };
        let budget = OutlinerScanBudget {
            max_scanned_entities: MAX_SCAN,
        };
        let page = snapshot.page(&outliner_query, budget, None);

        self.row_to_entity.clear();
        self.ordered_entities.clear();

        let mut rows = Vec::new();
        let mut total_label = format!(
            "{} entities",
            workspace.session().preview_scene().entities.len()
        );
        if let Ok(page) = page {
            for (index, row) in page.rows.into_iter().enumerate() {
                let row_id = (index as u64) + 1;
                match row {
                    OutlinerRow::SpatialTree(item) => {
                        self.row_to_entity.insert(row_id, item.entity);
                        self.ordered_entities.push(item.entity);
                        let inherited = workspace.session().is_inherited_entity(item.entity);
                        let selected = selection.contains(&item.entity);
                        let badge = if inherited { "Prefab" } else { "" };
                        rows.push(obj([
                            ("id", UiValue::U64(row_id)),
                            ("label", item.name.into()),
                            ("badge", badge.into()),
                            ("indent_px", UiValue::F64((item.depth as f64) * 14.0)),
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
                            ("indent_px", UiValue::F64(0.0)),
                            ("has_children", UiValue::Bool(false)),
                            ("collapsed", UiValue::Bool(false)),
                            ("selected", UiValue::Bool(false)),
                            ("inherited", UiValue::Bool(false)),
                        ]));
                    }
                }
            }
            if page.next_cursor.is_some() {
                total_label = format!(
                    "Showing {MAX_VISIBLE_ROWS} of {}+",
                    workspace.session().preview_scene().entities.len()
                );
            }
        }

        set_str(store, "nara.hierarchy.summary", total_label);
        set_value(store, "nara.hierarchy.rows", list(rows));
    }
}
