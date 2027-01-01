use super::*;

impl InspectorPanel {
    pub fn sync(
        &mut self,
        store: &mut DataStore,
        workspace: &Workspace,
        floating: bool,
        force: bool,
    ) {
        let session = workspace.session();
        let revision = session.stamp();
        let catalog = workspace.extensions.catalog();
        let inspector_changed = self.last_inspector_revision != catalog.inspector_revision();
        if self
            .last_revision
            .is_some_and(|stamp| stamp.id != revision.id)
        {
            self.pinned = self.locked_entity.is_some();
            self.pinned_selection = self.locked_entity.into_iter().collect();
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
            && !inspector_changed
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
        self.last_inspector_revision = catalog.inspector_revision();
        self.last_selection = active_selection.to_vec();
        self.last_floating = floating;
        self.last_live_revision = workspace.live_revision;
        self.last_assets = Some(assets);
        self.last_property_query = property_query.clone();

        set_bool(store, "nara.inspector.pinned", self.pinned);

        let selection = Rc::new(Selection::for_entities(session, active_selection));
        let targets_changed = self.selection_snapshot.as_ref() != Some(&selection);
        if targets_changed || inspector_changed {
            self.target_generation += 1;
        }
        if targets_changed {
            self.rotation_degrees.clear();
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
                    ""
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
        components.sort_by_key(|component| component.id.as_str() != "nara.Transform");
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
            let display_namespace = if namespace == "nara" { "" } else { namespace };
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
                ("scale", UiValue::Bool(false)),
                ("linked", UiValue::Bool(false)),
                ("optional", UiValue::Bool(false)),
                ("short_name", "".into()),
                ("label", title.into()),
                ("subtitle", display_namespace.into()),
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
                ("field_state", "".into()),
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
            .chain(ColorSeed::default().ports())
            .chain(extensions::Presentation::default().ports())));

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
                                    ComponentValueShape::EntityRef
                                        | ComponentValueShape::AssetRef { .. }
                                        | ComponentValueShape::AssetProductRef { .. }
                                        | ComponentValueShape::StableAssetRef { .. }
                                ) =>
                        {
                            value.as_ref()
                        }
                        _ => shape,
                    };
                    let color_seed = ColorSeed::admit(expected.iter().flatten(), shared);
                    let (mut widget_kind, value_text, bool_value, swatch_color, enum_options) =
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
                            format::classify_field(shape, color_seed, shared, workspace)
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
                    if let Some(kind) = upscaler::kind(shape) {
                        label.push_str(kind.hint());
                    }
                    let numbers = if row_id == "nara.Transform::rotation"
                        && widget_kind == FieldWidgetKind::Vector(4)
                    {
                        label = "Rotation (°)".into();
                        widget_kind = FieldWidgetKind::Vector(3);
                        rotation::display(&expected, &mut self.rotation_degrees)
                    } else {
                        [None, Some("x"), Some("y"), Some("z"), Some("w")]
                            .map(|axis| controls::uniform_number(&expected, axis))
                    };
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
                    let mut context = field.context(&component.id, session.preview_scene());
                    context.path = &path;
                    context.value = shared;
                    context.shape = shape;
                    context.range = shape.numeric_interval();
                    context.is_mixed = mixed;
                    context.is_writable = !read_only;
                    if !read_only {
                        context.readonly_reason = None;
                    }
                    let mut presentation =
                        extensions::Presentation::new(catalog.resolve_inspector(&context));
                    if presentation.guard_slider(shape.value_kind(), &expected) {
                        widget_kind = FieldWidgetKind::Text;
                    }
                    let read_only = read_only || presentation.kind == Some("display");

                    let field_state = if let [single] = rows_ref.as_slice() {
                        workspace.live_field_label(&key.live_key(single.id), shared)
                    } else {
                        "Authored"
                    };
                    let (has_live_diff, live_diff_text) = if let [single] = rows_ref.as_slice() {
                        let key = key.live_key(single.id);
                        if workspace.live_document() == Some(revision.id)
                            && let Some(delta) = workspace.live_deltas.get(&key)
                            && Some(&delta.sample.value) != shared
                            && let Some(initial) = workspace.live_baseline_value(&key)
                        {
                            (
                                true,
                                format!(
                                    "Baseline {} -> Live {}",
                                    format_compact(initial),
                                    format_compact(&delta.sample.value)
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
                            shape: if matches!(
                                widget_kind,
                                FieldWidgetKind::Asset | FieldWidgetKind::Entity
                            ) {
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
                        FieldWidgetKind::Entity => "entity",
                        FieldWidgetKind::Text => "text",
                    };

                    ui_rows.push(obj([
                        (
                            "mount_key",
                            format!("{}:{row_id}", self.target_generation).into(),
                        ),
                        ("id", row_id.as_str().into()),
                        ("role", "field".into()),
                        (
                            "scale",
                            UiValue::Bool(field_path.eq_ignore_ascii_case("scale")),
                        ),
                        (
                            "linked",
                            UiValue::Bool(self.linked_scales.contains(&row_id)),
                        ),
                        (
                            "optional",
                            UiValue::Bool(matches!(
                                declared_shape,
                                ComponentValueShape::Optional { .. }
                            )),
                        ),
                        (
                            "short_name",
                            displayed_text.rsplit('/').next().unwrap_or_default().into(),
                        ),
                        ("label", label.into()),
                        ("subtitle", "".into()),
                        ("kind", presentation.kind.unwrap_or(kind_str).into()),
                        ("value_text", displayed_text.into()),
                        ("bool_value", UiValue::Bool(bool_value)),
                        ("mixed", UiValue::Bool(mixed)),
                        ("overridden", UiValue::Bool(overridden)),
                        ("read_only", UiValue::Bool(read_only)),
                        ("reason", "".into()),
                        ("expanded", UiValue::Bool(true)),
                        ("can_remove", UiValue::Bool(false)),
                        ("can_apply_prefab", UiValue::Bool(can_apply_prefab)),
                        (
                            "field_state",
                            match draft {
                                Some(draft) if draft.rejected => "Rejected",
                                Some(_) => "Pending",
                                None => field_state,
                            }
                            .into(),
                        ),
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
                    .chain(picker.unwrap_or_default().ports())
                    .chain(presentation.ports())));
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
}

fn property_matches(query: &str, component: &str, label: &str, field: &str) -> bool {
    query.is_empty()
        || component.to_lowercase().contains(query)
        || label.to_lowercase().contains(query)
        || field.to_lowercase().contains(query)
}
