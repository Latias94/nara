mod animation;
mod assets;
mod binding;
mod color;
mod controls;
mod drafts;
mod flipbook;
mod format;
mod import;
mod numeric;
mod stops;
mod target;
#[cfg(test)]
mod tests;
mod timeline;
pub(crate) use controls::{ControlResult, row_binding};
pub(crate) use format::format_compact;
#[cfg(test)]
use format::format_field_text;
use format::parse_field_text;

use std::{
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

use fret_core::UiValue;
use fret_data::DataStore;
use fret_render::Color;
use nara_core::EntityUuid;
use nara_editor_core::{
    Collider2dShape, ColliderProduct, DocumentStamp, EditorCommand, EditorSession, InspectorModel,
    InspectorValue, PrefabFieldOverride, value_draft,
};
use nara_reflect::{
    ComponentFieldPath, ComponentTypeId, ComponentValue, ComponentValueKind, ComponentValueShape,
    Schema, SchemaValue,
};

use self::{
    color::ColorSeed,
    target::{AddComponent, ComponentRemoval, FieldKey, FieldTarget, Selection, field_value},
};
use crate::{
    panels::{list, obj, set_bool, set_i64, set_str, set_value},
    workspace::Workspace,
};
use nara_scene::components::{Collider3dSource, ColliderSource};

#[derive(Clone)]
struct BoundField {
    target: FieldTarget,
    color_seed: Option<ColorSeed>,
    expected: Vec<Option<ComponentValue>>,
    override_edit: Option<PrefabFieldOverride>,
    kind: FieldWidgetKind,
    read_only: bool,
    initial_text: String,
    bool_value: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldWidgetKind {
    Bool,
    Number,
    Vector(usize),
    Color,
    Enum,
    Asset,
    Entity,
    Text,
}

// A missing field denotes the selected entity's name. Selection includes its document ID.
type DraftKey = (Rc<Selection>, Option<FieldKey>);

struct Draft {
    // A draft remains bound even when its section has no mounted controls.
    binding: Option<(FieldTarget, Option<ColorSeed>)>,
    original_name: Option<String>,
    stamp: DocumentStamp,
    expected: Vec<Option<ComponentValue>>,
    text: String,
}

impl BoundField {
    fn draft_key(&self) -> DraftKey {
        (self.target.selection.clone(), Some(self.target.key.clone()))
    }
}

#[derive(Default)]
pub struct InspectorPanel {
    #[cfg(test)]
    pub(crate) rebuilds: usize,
    animation: animation::AnimationInspector,
    transport: timeline::Transport,
    import: import::ImportInspector,
    flipbook: flipbook::FlipbookInspector,
    shape_override: Option<PrefabFieldOverride>,
    active_asset_picker: Option<String>,
    last_picker_query: String,
    last_assets: Option<(crate::workspace::AssetRevision, u64)>,
    linked_scales: BTreeSet<String>,
    collapsed_sections: BTreeSet<ComponentTypeId>,
    fields: HashMap<String, BoundField>,
    removals: HashMap<String, ComponentRemoval>,
    add_options: HashMap<String, AddComponent>,
    pending_drafts: HashMap<DraftKey, Draft>,
    pub pending_prefab_apply: Option<(DocumentStamp, PrefabFieldOverride)>,
    pub pinned: bool,
    pinned_selection: Vec<EntityUuid>,
    last_revision: Option<DocumentStamp>,
    last_selection: Vec<EntityUuid>,
    last_floating: bool,
    last_live_revision: u64,
    last_property_query: String,
    target_generation: u64,
    selection_snapshot: Option<Rc<Selection>>,
    expected_name: String,
}

impl InspectorPanel {
    pub fn seed(store: &mut DataStore) {
        animation::AnimationInspector::seed(store);
        import::ImportInspector::seed(store);
        flipbook::FlipbookInspector::seed(store);
        set_i64(
            store,
            "nara.hierarchy.drag_kind",
            crate::panels::hierarchy::HIERARCHY_DRAG_KIND,
        );
        set_i64(
            store,
            "nara.assets.drag_kind",
            crate::panels::assets::ASSET_DRAG_KIND,
        );
        set_str(store, "nara.inspector.asset_picker_query", "");
        set_str(store, "nara.inspector.asset_picker_field", "");
        set_bool(store, "nara.inspector.asset_picker_clear", false);
        set_value(store, "nara.inspector.asset_picker_options", list([]));
        set_bool(store, "nara.inspector.empty", true);
        set_str(store, "nara.inspector.title", "Inspector");
        set_str(store, "nara.inspector.subtitle", "");
        set_str(store, "nara.inspector.entity_name", "");
        set_bool(store, "nara.inspector.single_selected", false);
        set_bool(store, "nara.inspector.pinned", false);
        set_i64(store, "nara.inspector.draft_count", 0);
        set_bool(store, "nara.inspector.name_pending", false);
        set_str(store, "nara.inspector.cook_notice", "");
        set_str(store, "nara.inspector.notice", "");
        set_value(store, "nara.inspector.rows", list([]));
        set_bool(store, "nara.inspector.adding", false);
        set_str(store, "nara.inspector.search", "");
        set_str(store, "nara.inspector.property_search", "");
        set_value(store, "nara.inspector.add_options", list([]));
    }

    pub(crate) fn reset_project(&mut self) {
        *self = Self {
            target_generation: self.target_generation,
            ..Self::default()
        };
    }

    pub fn draft_count(&self) -> usize {
        self.pending_drafts.len()
            + usize::from(self.import.dirty())
            + usize::from(self.animation_pending())
    }

    pub fn has_drafts(&self) -> bool {
        !self.pending_drafts.is_empty() || self.import.dirty() || self.animation_pending()
    }

    pub fn cancel_drafts(&mut self, store: &mut DataStore, all: bool) -> bool {
        let count = self.draft_count();
        if all {
            self.import = import::ImportInspector::default();
            self.animation = animation::AnimationInspector::default();
        }
        self.pending_drafts.retain(|(selection, _), _| {
            !all && Some(selection) != self.selection_snapshot.as_ref()
        });
        if self.draft_count() == count {
            return false;
        }
        set_str(store, "nara.inspector.notice", "");
        self.sync_draft_status(store);
        true
    }

    pub fn toggle_pin(&mut self, session: &EditorSession) {
        self.pinned = !self.pinned;
        if self.pinned {
            self.pinned_selection = session.selection().entities().to_vec();
        } else {
            self.pinned_selection.clear();
        }
    }

    pub fn follow_selection(&mut self) {
        self.pinned = false;
        self.pinned_selection.clear();
        self.last_revision = None;
    }

    pub fn toggle_section(&mut self, section_id: &str) -> bool {
        let id = ComponentTypeId::new(section_id);
        if !self.collapsed_sections.remove(&id) {
            self.collapsed_sections.insert(id);
        }
        true
    }

    fn sync_draft_status(&self, store: &mut DataStore) {
        set_i64(
            store,
            "nara.inspector.draft_count",
            self.pending_drafts.len() as i64,
        );
        set_bool(
            store,
            "nara.inspector.name_pending",
            self.selection_snapshot.as_ref().is_some_and(|selection| {
                self.pending_drafts.contains_key(&(selection.clone(), None))
            }),
        );
    }

    pub fn toggle_bool(&mut self, row_id: &str, workspace: &mut Workspace) -> bool {
        let Some(bound) = self.fields.get(row_id).cloned() else {
            return false;
        };
        let next = ComponentValue::Bool(!bound.bool_value);
        match bound
            .target
            .command(workspace.session(), &bound.expected, next)
        {
            Ok(Some(cmd)) => workspace.apply(cmd),
            Ok(None) => false,
            Err(error) => {
                workspace.warn(error);
                false
            }
        }
    }

    fn current_selection<'a>(&'a self, session: &EditorSession) -> Option<&'a Selection> {
        let selection = self.selection_snapshot.as_deref()?;
        (self.last_revision == Some(session.stamp())
            && (self.pinned || selection.targets == session.selection().entities()))
        .then_some(selection)
    }

    pub fn switch_collider_2d(&self, shape: Collider2dShape, workspace: &mut Workspace) -> bool {
        let session = workspace.session();
        let Some(rows) = self
            .current_selection(session)
            .and_then(|s| s.rows(session))
        else {
            workspace.warn(target::CHANGED);
            return false;
        };
        let id = ComponentTypeId::new(ColliderSource::COMPONENT_ID);
        let mut targets = Vec::new();
        for row in rows {
            let Some(value) = row.components.get(&id).and_then(|r| r.value()) else {
                return false;
            };
            if Collider2dShape::of(value) != shape {
                targets.push(row.id);
            }
        }
        !targets.is_empty() && workspace.apply(shape.switch(targets))
    }

    fn override_for(&self, row_id: &str) -> Option<PrefabFieldOverride> {
        if row_id == ColliderSource::COMPONENT_ID {
            return self.shape_override.clone();
        }
        self.fields.get(row_id)?.override_edit.clone()
    }

    pub fn revert_field(&mut self, row_id: &str, workspace: &mut Workspace) -> bool {
        let Some(override_edit) = self.override_for(row_id) else {
            return false;
        };
        workspace.apply(EditorCommand::RevertPrefabOverride(override_edit))
    }

    pub fn request_apply_prefab(&mut self, row_id: &str) -> Option<PrefabFieldOverride> {
        let edit = self.override_for(row_id)?;
        self.pending_prefab_apply = Some((self.last_revision?, edit.clone()));
        Some(edit)
    }

    pub fn remove_component(&mut self, section_id: &str, workspace: &mut Workspace) -> bool {
        let Some(selection) = self.selection_snapshot.as_ref() else {
            return false;
        };
        let Some(removal) = self.removals.get(section_id) else {
            return false;
        };
        let Some(cmd) = removal.command(workspace.session(), selection) else {
            return false;
        };
        workspace.apply(cmd)
    }

    pub fn add_component(&mut self, component_id: &str, workspace: &mut Workspace) -> bool {
        let Some(selection) = self.selection_snapshot.as_ref() else {
            return false;
        };
        let Some(option) = self.add_options.get(component_id) else {
            return false;
        };
        let Some(cmd) = option.command(workspace.session(), selection) else {
            return false;
        };
        workspace.apply(cmd)
    }

    pub fn keep_live_row(&mut self, row_id: &str, workspace: &mut Workspace) -> bool {
        let Some(bound) = self.fields.get(row_id).cloned() else {
            return false;
        };
        let &[entity] = bound.target.selection.targets.as_slice() else {
            return false;
        };
        let (entity, component, path) = bound.target.key.live_key(entity);
        workspace.keep_live_field(entity, component, path)
    }
}
