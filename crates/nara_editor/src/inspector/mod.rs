mod animation;
mod assets;
mod color;
mod controls;
mod drafts;
mod flipbook;
mod import;
mod numeric;
mod stops;
mod target;
pub(crate) use controls::{ControlResult, row_binding};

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
    import: import::ImportInspector,
    flipbook: flipbook::FlipbookInspector,
    shape_override: Option<PrefabFieldOverride>,
    active_asset_picker: Option<String>,
    last_picker_query: String,
    last_assets: Option<(crate::workspace::AssetRevision, u64)>,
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
        set_str(store, "nara.inspector.floating_label", "Float");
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

    pub fn sync(
        &mut self,
        store: &mut DataStore,
        workspace: &Workspace,
        floating: bool,
        force: bool,
    ) {
        let session = workspace.session();
        let revision = session.stamp();
        if self
            .last_revision
            .is_some_and(|stamp| stamp.id != revision.id)
        {
            self.pinned = false;
            self.pinned_selection.clear();
        }
        let active_selection = if self.pinned && !self.pinned_selection.is_empty() {
            self.pinned_selection.as_slice()
        } else {
            session.selection().entities()
        };
        self.animation
            .sync(store, workspace, active_selection.is_empty());
        self.import
            .sync(store, workspace, active_selection.is_empty());
        self.flipbook
            .sync(store, workspace, active_selection.is_empty());
        let assets = (
            workspace.preview_revision().assets,
            workspace.asset_scan_revision,
        );
        let property_query = crate::panels::get_str(store, "nara.inspector.property_search")
            .unwrap_or_default()
            .trim()
            .to_lowercase();

        if !force
            && self.last_revision == Some(revision)
            && self.last_selection == active_selection
            && self.last_floating == floating
            && self.last_live_revision == workspace.live_revision
            && self.last_assets == Some(assets)
            && self.last_property_query == property_query
            && self.last_picker_query
                == crate::panels::get_str(store, "nara.inspector.asset_picker_query")
                    .unwrap_or_default()
            && self.active_asset_picker.as_deref().unwrap_or_default()
                == crate::panels::get_str(store, "nara.inspector.asset_picker_field")
                    .unwrap_or_default()
        {
            return;
        }
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        self.last_revision = Some(revision);
        self.last_selection = active_selection.to_vec();
        self.last_floating = floating;
        self.last_live_revision = workspace.live_revision;
        self.last_assets = Some(assets);
        self.last_property_query = property_query.clone();

        set_bool(store, "nara.inspector.pinned", self.pinned);
        set_str(
            store,
            "nara.inspector.floating_label",
            if floating { "Dock" } else { "Float" },
        );

        let selection = Rc::new(Selection::for_entities(session, active_selection));
        if self.selection_snapshot.as_ref() != Some(&selection) {
            // Retire mounted row controls (including open overlays) only on target changes.
            self.target_generation += 1;
            self.active_asset_picker = None;
            set_bool(store, "nara.inspector.adding", false);
            set_str(store, "nara.inspector.search", "");
            set_str(store, "nara.inspector.notice", "");
        }
        self.selection_snapshot = Some(Rc::clone(&selection));
        let model =
            InspectorModel::for_project_targets(session, active_selection, &workspace.project);
        let rows_ref = selection.rows(session).unwrap_or_default();
        let cook_notice = model
            .cook_diagnostics
            .first()
            .map_or_else(String::new, |d| {
                format!(
                    "Cook blocked ({}) · {} · {} {}",
                    model.cook_diagnostics.len(),
                    d.name,
                    d.component,
                    d.message
                )
            });
        set_str(store, "nara.inspector.cook_notice", cook_notice);
        let single_overrides: Vec<PrefabFieldOverride> = match rows_ref.as_slice() {
            [single] => session.prefab_overrides(single.id),
            _ => Vec::new(),
        };

        set_bool(store, "nara.inspector.empty", rows_ref.is_empty());
        match rows_ref.as_slice() {
            [] => {
                set_str(store, "nara.inspector.title", "Inspector");
                set_str(store, "nara.inspector.subtitle", "");
                set_bool(store, "nara.inspector.single_selected", false);
                set_str(store, "nara.inspector.entity_name", "");
            }
            [single] => {
                set_str(store, "nara.inspector.title", single.name.as_str());
                let subtitle = if session.is_inherited_entity(single.id) {
                    "Prefab instance · overrides highlighted"
                } else {
                    "Scene entity"
                };
                set_str(store, "nara.inspector.subtitle", subtitle);
                set_bool(store, "nara.inspector.single_selected", true);
                self.expected_name.clone_from(&single.name);
                let name = self
                    .pending_drafts
                    .get(&(selection.clone(), None))
                    .map_or(&single.name, |draft| &draft.text);
                set_str(store, "nara.inspector.entity_name", name);
            }
            many => {
                set_str(store, "nara.inspector.title", "Multi-selection");
                set_str(
                    store,
                    "nara.inspector.subtitle",
                    format!("{} entities selected", many.len()),
                );
                set_bool(store, "nara.inspector.single_selected", false);
                set_str(store, "nara.inspector.entity_name", "");
            }
        }

        self.fields.clear();
        self.shape_override = single_overrides
            .iter()
            .find(|edit| {
                edit.path().component().as_str() == ColliderSource::COMPONENT_ID
                    && edit.path().field().top_level_field() == Some("radius")
            })
            .cloned();
        self.removals.clear();
        self.add_options.clear();

        let mut ui_rows = Vec::new();
        let mut components: Vec<_> = model.components.iter().collect();
        components.sort_by_key(|component| {
            !matches!(
                component.id.as_str(),
                "nara.Transform2d" | "nara.Transform3d"
            )
        });
        for component in components {
            let section_key = component.id.as_str().to_owned();
            let expanded =
                !property_query.is_empty() || !self.collapsed_sections.contains(&component.id);
            let present: Vec<_> = rows_ref
                .iter()
                .filter(|row| !session.is_inherited_entity(row.id))
                .filter_map(|row| Some((row.id, row.components.get(&component.id)?.version())))
                .collect();
            let can_remove = !present.is_empty();
            if can_remove {
                self.removals.insert(
                    section_key.clone(),
                    ComponentRemoval::new(component.id.clone(), present),
                );
            }
            let (namespace, comp_label) = section_key
                .rsplit_once('.')
                .or_else(|| section_key.rsplit_once("::"))
                .unwrap_or(("", &section_key));
            let schema = session.registry().schema(&component.id);
            let title = schema
                .and_then(|s| s.aliases().first())
                .cloned()
                .unwrap_or_else(|| controls::label(comp_label));
            let component_matches = property_matches(&property_query, &section_key, &title, "");
            let shape_2d =
                component.id.as_str() == ColliderSource::COMPONENT_ID && component.opaque.is_none();
            let choice = if shape_2d {
                let mut shapes = rows_ref.iter().filter_map(|row| {
                    Some(Collider2dShape::of(
                        row.components.get(&component.id)?.value()?,
                    ))
                });
                match shapes.next() {
                    Some(first) if shapes.all(|shape| shape == first) => match first {
                        Collider2dShape::Box => "box".into(),
                        Collider2dShape::Circle => "circle".into(),
                    },
                    _ => UiValue::Null,
                }
            } else {
                UiValue::Null
            };
            ui_rows.push(obj([
                (
                    "mount_key",
                    format!("{}:{section_key}", self.target_generation).into(),
                ),
                ("id", section_key.as_str().into()),
                ("role", "section".into()),
                ("label", title.into()),
                ("subtitle", namespace.into()),
                ("kind", if shape_2d { "collider2d" } else { "" }.into()),
                ("value_text", "".into()),
                ("bool_value", UiValue::Bool(false)),
                ("mixed", UiValue::Bool(false)),
                (
                    "overridden",
                    UiValue::Bool(shape_2d && self.shape_override.is_some()),
                ),
                ("read_only", UiValue::Bool(false)),
                ("reason", "".into()),
                ("expanded", UiValue::Bool(expanded)),
                ("can_remove", UiValue::Bool(can_remove)),
                (
                    "can_apply_prefab",
                    UiValue::Bool(
                        shape_2d
                            && self
                                .shape_override
                                .as_ref()
                                .is_some_and(|e| session.can_apply_to_prefab(e)),
                    ),
                ),
                ("has_live_diff", UiValue::Bool(false)),
                ("live_diff_text", "".into()),
                ("swatch_color", UiValue::Color(Color::TRANSPARENT)),
                ("number", UiValue::Null),
                ("integer", UiValue::Bool(false)),
                ("x", UiValue::Null),
                ("y", UiValue::Null),
                ("z", UiValue::Null),
                ("w_axis", UiValue::Null),
                ("choice", choice),
                ("options", list([])),
            ]
            .into_iter()
            .chain(ColorSeed::default().ports())));

            if !expanded {
                continue;
            }

            let schema_version = session
                .registry()
                .schema(&component.id)
                .map(|s| s.version());

            for field in &component.fields {
                for (member, shape) in controls::leaves(field.schema.shape()) {
                    let key = FieldKey {
                        component: component.id.clone(),
                        path: field.schema.path().clone(),
                        member,
                    };
                    let path = key.full_path();
                    let member = &key.member;
                    let field_path = path.to_string();
                    let row_id = format!("{}::{field_path}", component.id.as_str());
                    let expected: Vec<Option<ComponentValue>> = rows_ref
                        .iter()
                        .map(|row| {
                            let rec = row.components.get(&component.id)?;
                            target::project(field_value(rec, &field.schema), member).cloned()
                        })
                        .collect();
                    let mixed = if member.segments().is_empty() {
                        field.state.aggregate == nara_editor_core::AggregateState::Mixed
                    } else {
                        expected.windows(2).any(|w| w[0] != w[1])
                    };
                    let shared = match &field.value {
                        InspectorValue::Shared(v) if !mixed => target::project(Some(v), member),
                        _ if !mixed => expected.first().and_then(Option::as_ref),
                        _ => None,
                    };
                    let declared_shape = shape;
                    let shape = match shape {
                        shape if stops::kind(shape).is_some() => shape,
                        ComponentValueShape::Optional { value }
                            if expected
                                .iter()
                                .all(|v| !matches!(v, None | Some(ComponentValue::Null)))
                                || matches!(
                                    **value,
                                    ComponentValueShape::AssetRef { .. }
                                        | ComponentValueShape::AssetProductRef { .. }
                                        | ComponentValueShape::StableAssetRef { .. }
                                ) =>
                        {
                            value.as_ref()
                        }
                        _ => shape,
                    };
                    let color_seed = ColorSeed::admit(expected.iter().flatten(), shared);
                    let (widget_kind, value_text, bool_value, swatch_color, enum_options) =
                        if !field.schema.choices().is_empty() && member.segments().is_empty() {
                            (
                                FieldWidgetKind::Enum,
                                shared
                                    .and_then(ComponentValue::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                                false,
                                Color::TRANSPARENT,
                                field.schema.choices().to_vec(),
                            )
                        } else {
                            classify_field(shape, color_seed, shared, workspace)
                        };
                    let mut label = if member.segments().is_empty() {
                        field
                            .schema
                            .aliases()
                            .first()
                            .filter(|s| s.as_str() != field_path)
                            .cloned()
                    } else {
                        None
                    }
                    .unwrap_or_else(|| controls::label(&field_path));
                    if let Some(kind) = stops::kind(shape) {
                        label.push_str(kind.hint());
                    }
                    let numbers = [None, Some("x"), Some("y"), Some("z"), Some("w")]
                        .map(|axis| controls::uniform_number(&expected, axis));
                    let [number, x, y, z, w] = numbers;
                    let choice = if widget_kind == FieldWidgetKind::Enum && !mixed {
                        value_text.as_str().into()
                    } else {
                        UiValue::Null
                    };
                    let override_edit = single_overrides
                        .iter()
                        .find(|edit| {
                            (!shape_2d || key.path.top_level_field() != Some("radius"))
                                && key.matches_override(edit)
                        })
                        .cloned();
                    let overridden = override_edit.is_some();
                    let can_apply_prefab = override_edit
                        .as_ref()
                        .is_some_and(|ov| session.can_apply_to_prefab(ov));
                    let read_only = !field
                        .state
                        .targets
                        .iter()
                        .all(|t| target::editable(field.schema.shape(), shape, &t.access));
                    let reason = "";

                    // Check for live Play diff on single-selected entity
                    let (has_live_diff, live_diff_text) = if let [single] = rows_ref.as_slice() {
                        let key = key.live_key(single.id);
                        if workspace.live_document() == Some(revision.id)
                            && let Some(delta) = workspace.live_deltas.get(&key)
                        {
                            (
                                true,
                                format!(
                                    "Baseline {} -> Live {}",
                                    format_compact(&delta.baseline),
                                    format_compact(&delta.live)
                                ),
                            )
                        } else {
                            (false, String::new())
                        }
                    } else {
                        (false, String::new())
                    };

                    if let Some(version) = schema_version {
                        let target = FieldTarget {
                            selection: Rc::clone(&selection),
                            key,
                            version,
                            field: Rc::new(field.schema.clone()),
                            shape: if widget_kind == FieldWidgetKind::Asset {
                                declared_shape
                            } else {
                                shape
                            }
                            .clone(),
                        };
                        self.fields.insert(
                            row_id.clone(),
                            BoundField {
                                target,
                                color_seed,
                                expected,
                                override_edit,
                                kind: widget_kind,
                                read_only,
                                initial_text: value_text.clone(),
                                bool_value,
                            },
                        );
                    }

                    if !property_query.is_empty()
                        && !component_matches
                        && !property_matches(&property_query, &section_key, &label, &field_path)
                    {
                        continue;
                    }

                    let draft = self
                        .fields
                        .get(&row_id)
                        .and_then(|bound| self.pending_drafts.get(&bound.draft_key()));
                    let preview =
                        draft.and_then(|draft| color_seed?.parse_hex_or_rgba(&draft.text).ok());
                    let picker = preview
                        .as_ref()
                        .and_then(|v| ColorSeed::admit([v].into_iter(), Some(v)))
                        .or(color_seed);
                    let displayed_text = draft.map_or(value_text, |draft| draft.text.clone());
                    let kind_str = match widget_kind {
                        FieldWidgetKind::Bool => "bool",
                        FieldWidgetKind::Number if number == UiValue::Null && !mixed => "text",
                        FieldWidgetKind::Number => "number",
                        FieldWidgetKind::Vector(2) => "vec2",
                        FieldWidgetKind::Vector(3) => "vec3",
                        FieldWidgetKind::Vector(_) => "vec4",
                        FieldWidgetKind::Color => "color",
                        FieldWidgetKind::Enum => "enum",
                        FieldWidgetKind::Asset => "asset",
                        FieldWidgetKind::Text => "text",
                    };

                    ui_rows.push(obj([
                        (
                            "mount_key",
                            format!("{}:{row_id}", self.target_generation).into(),
                        ),
                        ("id", row_id.as_str().into()),
                        ("role", "field".into()),
                        ("label", label.into()),
                        ("subtitle", "".into()),
                        ("kind", kind_str.into()),
                        ("value_text", displayed_text.into()),
                        ("bool_value", UiValue::Bool(bool_value)),
                        ("mixed", UiValue::Bool(mixed)),
                        ("overridden", UiValue::Bool(overridden)),
                        ("read_only", UiValue::Bool(read_only)),
                        ("reason", reason.into()),
                        ("expanded", UiValue::Bool(true)),
                        ("can_remove", UiValue::Bool(false)),
                        ("can_apply_prefab", UiValue::Bool(can_apply_prefab)),
                        ("has_live_diff", UiValue::Bool(has_live_diff)),
                        ("live_diff_text", live_diff_text.into()),
                        (
                            "swatch_color",
                            UiValue::Color(picker.map_or(swatch_color, ColorSeed::display_color)),
                        ),
                        ("number", number),
                        (
                            "integer",
                            UiValue::Bool(matches!(
                                shape.value_kind(),
                                ComponentValueKind::I64 | ComponentValueKind::U64
                            )),
                        ),
                        ("x", x),
                        ("y", y),
                        ("z", z),
                        ("w_axis", w),
                        ("choice", choice),
                        ("options", list(enum_options.into_iter().map(Into::into))),
                    ]
                    .into_iter()
                    .chain(picker.unwrap_or_default().ports())));
                }
            }
        }

        if !property_query.is_empty() {
            let matching_fields: BTreeSet<String> = ui_rows
                .iter()
                .filter_map(|row| {
                    let object = row.as_object()?;
                    (object.get("role")?.as_str() == Some("field"))
                        .then(|| object.get("id")?.as_str().map(ToOwned::to_owned))
                        .flatten()
                })
                .collect();
            ui_rows.retain(|row| {
                let Some(object) = row.as_object() else {
                    return false;
                };
                if object.get("role").and_then(UiValue::as_str) != Some("section") {
                    return true;
                }
                let section = object
                    .get("id")
                    .and_then(UiValue::as_str)
                    .unwrap_or_default();
                let label = object
                    .get("label")
                    .and_then(UiValue::as_str)
                    .unwrap_or_default();
                property_matches(&property_query, section, label, "")
                    || matching_fields
                        .iter()
                        .any(|id| id.starts_with(&format!("{section}::")))
            });
        }

        self.sync_picker(store, workspace, &ui_rows);
        set_value(store, "nara.inspector.rows", list(ui_rows));

        let add_opts = AddComponent::options(session, &rows_ref);
        let mut add_ui = Vec::new();
        let query = crate::panels::get_str(store, "nara.inspector.search")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        for option in add_opts {
            if !option.label.to_lowercase().contains(&query)
                && !option.id.as_str().to_lowercase().contains(&query)
            {
                continue;
            }
            let key = option.id.as_str().to_owned();
            add_ui.push(obj([
                ("id", key.as_str().into()),
                ("label", option.label.as_str().into()),
            ]));
            self.add_options.insert(key, option);
        }
        set_value(store, "nara.inspector.add_options", list(add_ui));
        self.sync_draft_status(store);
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

fn property_matches(query: &str, component: &str, label: &str, field: &str) -> bool {
    query.is_empty()
        || component.to_lowercase().contains(query)
        || label.to_lowercase().contains(query)
        || field.to_lowercase().contains(query)
}

fn classify_field(
    shape: &ComponentValueShape,
    color_seed: Option<ColorSeed>,
    shared: Option<&ComponentValue>,
    workspace: &Workspace,
) -> (FieldWidgetKind, String, bool, Color, Vec<String>) {
    if let Some(seed) = color_seed {
        return (
            FieldWidgetKind::Color,
            seed.format_hex_srgb(),
            false,
            seed.display_color(),
            Vec::new(),
        );
    }
    if let Some(size) = controls::vector_size(shape) {
        return (
            FieldWidgetKind::Vector(size),
            String::new(),
            false,
            Color::TRANSPARENT,
            Vec::new(),
        );
    }
    match shape {
        ComponentValueShape::Scalar {
            kind: ComponentValueKind::Bool,
            ..
        } => {
            let b = shared.and_then(ComponentValue::as_bool).unwrap_or(false);
            (
                FieldWidgetKind::Bool,
                if b { "true".into() } else { "false".into() },
                b,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
        ComponentValueShape::Scalar {
            kind: ComponentValueKind::I64 | ComponentValueKind::U64 | ComponentValueKind::F64,
            ..
        } => {
            let text = shared
                .map(|v| format_field_text(shape, v))
                .unwrap_or_default();
            (
                FieldWidgetKind::Number,
                text,
                false,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
        ComponentValueShape::AssetRef { .. }
        | ComponentValueShape::AssetProductRef { .. }
        | ComponentValueShape::StableAssetRef { .. } => {
            let text = match shared {
                Some(ComponentValue::AssetReference(id)) => workspace
                    .project
                    .asset_hint(*id)
                    .map(|p| p.as_str().to_owned())
                    .unwrap_or_else(|| id.to_string()),
                None | Some(ComponentValue::Null) => "None".to_owned(),
                Some(other) => nara_asset::AssetProductRef::decode(other.into(), "asset")
                    .ok()
                    .and_then(|product| workspace.project.asset_hint(product.source_id()))
                    .map(|path| path.as_str().to_owned())
                    .unwrap_or_else(|| format_field_text(shape, other)),
            };
            (
                FieldWidgetKind::Asset,
                text,
                false,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
        ComponentValueShape::Enum { variants } => {
            let options: Vec<String> = variants.iter().map(|v| v.name.clone()).collect();
            let text = shared
                .and_then(ComponentValue::as_map)
                .and_then(|m| m.keys().next())
                .cloned()
                .unwrap_or_default();
            (
                FieldWidgetKind::Enum,
                text,
                false,
                Color::TRANSPARENT,
                options,
            )
        }
        _ => {
            let text = shared
                .map(|v| format_field_text(shape, v))
                .unwrap_or_default();
            (
                FieldWidgetKind::Text,
                text,
                false,
                Color::TRANSPARENT,
                Vec::new(),
            )
        }
    }
}

fn format_field_text(shape: &ComponentValueShape, value: &ComponentValue) -> String {
    if let Some(kind) = stops::kind(shape) {
        return kind.format(value);
    }
    match value {
        ComponentValue::Null => String::new(),
        ComponentValue::String(s) => s.clone(),
        ComponentValue::Bool(b) => b.to_string(),
        ComponentValue::I64(v) => v.to_string(),
        ComponentValue::U64(v) => v.to_string(),
        ComponentValue::F64(v) => v.get().to_string(),
        ComponentValue::List(values) if matches!(shape, ComponentValueShape::Set { .. }) => {
            let mut labels: Vec<_> = values.iter().map(format_compact).collect();
            labels.sort_unstable();
            format!("[{}]", labels.join(", "))
        }
        _ if !value_draft::supported(shape) => format_compact(value),
        _ => value_draft::ValueDraft::from_value(shape, Some(value)).copy_text(),
    }
}

fn parse_field_text(shape: &ComponentValueShape, text: &str) -> Result<ComponentValue, String> {
    if let Some(kind) = stops::kind(shape) {
        return kind.parse(text);
    }
    if let ComponentValueShape::Enum { variants } = shape {
        if let Some(variant) = variants.iter().find(|v| v.name == text.trim()) {
            let payload = match &variant.payload {
                None => ComponentValue::Null,
                Some(shape) => {
                    let mut value = ComponentValue::Map(Default::default());
                    shape.materialize_defaults(&mut value);
                    shape
                        .validate_value(&value)
                        .map_err(|_| "This variant requires a payload".to_owned())?;
                    value
                }
            };
            return Ok(ComponentValue::Map(
                [(variant.name.clone(), payload)].into(),
            ));
        }
        return Err(format!("Unknown enum variant '{text}'"));
    }
    value_draft::parse_scalar(shape, text)
}

pub(crate) fn format_compact(value: &ComponentValue) -> String {
    match value {
        ComponentValue::Bool(v) => v.to_string(),
        ComponentValue::I64(v) => v.to_string(),
        ComponentValue::U64(v) => v.to_string(),
        ComponentValue::F64(v) => format!("{:.3}", v.get()),
        ComponentValue::String(s) => format!("\"{s}\""),
        ComponentValue::Null => "None".into(),
        ComponentValue::List(v) => format!("{} items", v.len()),
        ComponentValue::Map(v) => v
            .iter()
            .map(|(k, v)| format!("{} {}", controls::label(k), format_compact(v)))
            .collect::<Vec<_>>()
            .join(" · "),
        ComponentValue::AssetReference(_) => "Asset".into(),
        ComponentValue::EntityReference(_) => "Entity".into(),
        ComponentValue::PackedU16(v) => format!("{} values", v.len()),
        ComponentValue::PackedU32(v) => format!("{} values", v.len()),
        ComponentValue::PackedF32(v) => format!("{} values", v.len()),
        ComponentValue::PackedI32(v) => format!("{} values", v.len()),
        ComponentValue::Bytes(v) => format!("{} bytes", v.len()),
    }
}

#[test]
fn property_filter_keeps_matching_sections_and_draft_bindings() {
    use nara_core::Vec2;

    let (_copy, mut ws) = crate::workspace::fixture();
    let entity = ws.create(Vec2::ZERO, None, None).unwrap();
    ws.select([entity]);
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, false);

    let (row_id, bound, field_query) = panel
        .fields
        .iter()
        .find(|(_, field)| {
            field.target.key.component.as_str() == "nara.Transform2d"
                && field.target.key.path.to_string() == "rotation"
        })
        .map(|(row, field)| {
            (
                row.clone(),
                field.clone(),
                field.target.key.path.to_string(),
            )
        })
        .unwrap();
    panel.record_text(&mut store, Some(&bound), Some("12.5"));
    set_str(&mut store, "nara.inspector.property_search", &field_query);
    panel.sync(&mut store, &ws, false, false);

    let rows = store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    assert!(rows.iter().any(|row| {
        row.as_object().is_some_and(|object| {
            object.get("role").and_then(UiValue::as_str) == Some("section")
                && object.get("id").and_then(UiValue::as_str) == Some("nara.Transform2d")
        })
    }));
    let filtered_field = rows
        .iter()
        .filter_map(UiValue::as_object)
        .find(|object| object.get("id").and_then(UiValue::as_str) == Some(row_id.as_str()))
        .unwrap();
    assert_eq!(
        filtered_field.get("value_text").and_then(UiValue::as_str),
        Some("12.5")
    );
    assert!(panel.fields.contains_key(&row_id));
    let before = ws.session().preview_scene().clone();
    assert!(panel.submit_field(&mut store, &mut ws, &row_id));
    assert_ne!(ws.session().preview_scene(), &before);
    assert!(ws.undo());
    assert_eq!(ws.session().preview_scene(), &before);
    set_str(&mut store, "nara.inspector.property_search", "tRaNsFoRm");
    panel.sync(&mut store, &ws, false, false);
    let rows = store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    let component_fields = panel
        .fields
        .keys()
        .filter(|id| id.starts_with("nara.Transform2d::"))
        .count();
    assert_eq!(rows.len(), component_fields + 1);
    set_str(
        &mut store,
        "nara.inspector.property_search",
        "no-such-property",
    );
    panel.sync(&mut store, &ws, false, false);
    assert!(
        store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .is_empty()
    );
}

#[cfg(test)]
#[test]
fn drafts_are_scoped_and_stale_values_cannot_be_committed() {
    use nara_core::{Vec2, vfs::VfsPath};
    let (_copy, mut ws) = crate::workspace::fixture();
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    let doc = ws.active_tab().id;
    let b = ws.create(Vec2::ONE, None, None).unwrap();
    let a = ws.create(Vec2::ZERO, None, None).unwrap();
    panel.sync(&mut store, &ws, false, false);
    let (row, bound) = panel
        .fields
        .iter()
        .find(|(_, field)| field.target.key.path.to_string() == "rotation")
        .map(|(row, bound)| (row.clone(), bound.clone()))
        .unwrap();
    panel.record_text(&mut store, Some(&bound), Some("not-a-number"));
    assert!(!panel.submit_field(&mut store, &mut ws, &row));
    let shows_invalid = |store: &DataStore| {
        store
            .get(store.find_path("nara.inspector.rows").unwrap())
            .unwrap()
            .as_list()
            .unwrap()
            .iter()
            .any(|row| {
                row.as_object()
                    .unwrap()
                    .get("value_text")
                    .and_then(UiValue::as_str)
                    == Some("not-a-number")
            })
    };
    ws.select([b]);
    panel.sync(&mut store, &ws, false, false);
    assert!(!shows_invalid(&store));
    assert_eq!(
        crate::panels::get_str(&store, "nara.inspector.notice"),
        Some("")
    );
    assert!(!panel.cancel_drafts(&mut store, false));
    assert!(ws.open_asset(&VfsPath::new("sector-2.scene.ron").unwrap()));
    let entity = ws
        .documents
        .session(doc)
        .unwrap()
        .document()
        .scene()
        .entities
        .iter()
        .find(|row| row.id == a)
        .unwrap()
        .clone();
    assert!(ws.apply(EditorCommand::Create(entity)));
    ws.select([a]);
    panel.sync(&mut store, &ws, false, false);
    assert!(!shows_invalid(&store));
    panel.review_drafts(&mut ws);
    assert_eq!(ws.active_tab().id, doc);
    assert_eq!(ws.session().selection().entities(), &[a]);
    panel.sync(&mut store, &ws, false, false);
    assert!(shows_invalid(&store));
    assert!(ws.apply(EditorCommand::Rename {
        entity: a,
        name: "Changed".into()
    }));
    panel.record_text(&mut store, Some(&bound), Some("1.5"));
    assert!(!panel.submit_field(&mut store, &mut ws, &row));
    assert_eq!(panel.draft_count(), 1);
}

#[test]
fn inspector_preserves_uniform_tag_sets_in_different_orders() {
    use nara_reflect::ComponentSchemaVersion;
    use nara_scene::authoring::SceneEntity;
    let (_copy, mut ws) = crate::workspace::fixture();
    let ids = [["z", "a"], ["a", "z"]].map(|tags| {
        let id = EntityUuid::try_from_uuid(uuid::Uuid::new_v4()).unwrap();
        let mut row = SceneEntity::new(id, "Tagged");
        row.components.insert(
            ComponentTypeId::new("nara.Tags"),
            nara_scene::authoring::SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::List(
                    tags.into_iter()
                        .map(|tag| ComponentValue::String(tag.into()))
                        .collect(),
                ),
            ),
        );
        assert!(ws.apply(EditorCommand::Create(row)));
        id
    });
    ws.select(ids);
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, true);
    let rows = store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    let tags = rows
        .iter()
        .filter_map(UiValue::as_object)
        .find(|row| {
            row.get("id")
                .and_then(UiValue::as_str)
                .is_some_and(|id| id.starts_with("nara.Tags::"))
        })
        .unwrap();
    assert_eq!(tags.get("mixed"), Some(&UiValue::Bool(false)));
    assert_eq!(
        tags.get("value_text").and_then(UiValue::as_str),
        Some(r#"["a", "z"]"#)
    );
}

#[cfg(test)]
#[test]
fn leaf_actions_never_match_parent_overrides_or_live_deltas() {
    let copy = crate::workspace::copy_vault_project();
    let ws = Workspace::open(
        copy.path(),
        nara_project::workflow::ProjectTrust::Untrusted,
        None,
    )
    .unwrap();
    let entity = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find(|e| e.name == "Relay work light")
        .unwrap()
        .id;
    let overrides = ws.session().prefab_overrides(entity);
    let parent = FieldKey {
        component: ComponentTypeId::new("nara.Transform3d"),
        path: ComponentFieldPath::from_fields(["translation"]),
        member: ComponentFieldPath::from_fields([] as [&str; 0]),
    };
    assert!(overrides.iter().any(|edit| parent.matches_override(edit)));
    let child = FieldKey {
        member: ComponentFieldPath::from_fields(["x"]),
        ..parent.clone()
    };
    assert!(!overrides.iter().any(|edit| child.matches_override(edit)));
    assert_ne!(parent.live_key(entity), child.live_key(entity));
    assert_eq!(child.live_key(entity).2.to_string(), "translation.x");
}

#[cfg(test)]
#[test]
fn nested_enum_editability_matches_live_commands_and_respects_access() {
    use nara_editor_core::{AccessState, EditorRegistry, InspectorAccessReason};
    use nara_reflect::{
        ComponentCapability, ComponentEnumVariant, ComponentFieldId, ComponentFieldSchema,
        ComponentSchema, ComponentSchemaCatalog, ComponentSchemaVersion,
    };
    use nara_scene::authoring::{SceneComponent, builtin_component_schemas};
    let (_copy, mut ws) = crate::workspace::fixture();
    let entity = ws.create(nara_core::Vec2::ZERO, None, None).unwrap();
    let component = ComponentTypeId::new("test.Controller");
    let leaf = ComponentValueShape::enum_variants(["Idle", "Active"].into_iter().enumerate().map(
        |(i, name)| ComponentEnumVariant {
            name: name.into(),
            discriminant: i as u16,
            payload: None,
        },
    ));
    let root = ComponentValueShape::record([("mode".into(), leaf.clone())]);
    assert!(target::editable(
        &root,
        &leaf,
        &AccessState::ReadOnly {
            reason: InspectorAccessReason::UnsupportedDraft
        }
    ));
    assert!(!target::editable(
        &root,
        &leaf,
        &AccessState::ReadOnly {
            reason: InspectorAccessReason::FieldNotEditable
        }
    ));
    let schema = ComponentSchema::new(component.clone(), "Controller", ComponentSchemaVersion::ONE)
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)
        .with_fields([ComponentFieldSchema::required(
            ComponentFieldId::new("settings"),
            "Settings",
            ComponentFieldPath::from_fields(["settings"]),
            root,
        )
        .with_capabilities(ComponentCapability::SCENE_AUTHORING)]);
    let registry = EditorRegistry::new(
        builtin_component_schemas().unwrap(),
        ComponentSchemaCatalog::from_components([schema]).unwrap(),
    )
    .unwrap();
    ws.documents.set_registry_all(registry).unwrap();
    let settings = ComponentValue::map([("mode", parse_field_text(&leaf, "Idle").unwrap())]);
    assert!(ws.apply(EditorCommand::SetComponent {
        entities: vec![entity],
        component: component.clone(),
        value: SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("settings", settings)])
        )
    }));
    ws.select([entity]);
    let mut store = DataStore::new();
    let mut panel = InspectorPanel::default();
    InspectorPanel::seed(&mut store);
    panel.sync(&mut store, &ws, false, true);
    let rows = store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap();
    let index = rows
        .iter()
        .position(|r| {
            r.as_object().unwrap()["id"].as_str() == Some("test.Controller::settings.mode")
        })
        .unwrap();
    let row = rows[index].as_object().unwrap();
    assert_eq!(row["read_only"], UiValue::Bool(false));
    assert_eq!(row["choice"].as_str(), Some("Idle"));
    let edit = fret_core::EditMode::Absolute("Active".into());
    assert_eq!(
        panel.commit_control(&mut store, &mut ws, index, &[("choice", &edit)]),
        ControlResult::Accepted {
            canonical: vec!["Active".into()]
        }
    );
    assert!(ws.undo());
}
