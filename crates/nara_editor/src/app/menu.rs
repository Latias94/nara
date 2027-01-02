use super::*;
use crate::inspector::UndoTarget;
use nara_editor_core::{EditorMenuExtension, EntityPreset};

#[derive(Clone, Copy)]
pub(super) struct MenuInspector<'a> {
    panel: &'a InspectorPanel,
    has_drafts: bool,
}
impl<'a> MenuInspector<'a> {
    pub(super) fn new(panel: &'a InspectorPanel, panels: &docking::PanelStore) -> Self {
        Self {
            panel,
            has_drafts: panel.has_drafts()
                || panels
                    .instances()
                    .any(|p| p.inspector.as_ref().is_some_and(|i| i.has_drafts())),
        }
    }
}
impl<'a> From<&'a InspectorPanel> for MenuInspector<'a> {
    fn from(panel: &'a InspectorPanel) -> Self {
        Self {
            panel,
            has_drafts: panel.has_drafts(),
        }
    }
}
impl std::ops::Deref for MenuInspector<'_> {
    type Target = InspectorPanel;
    fn deref(&self) -> &Self::Target {
        self.panel
    }
}

pub(super) use crate::package::actions::*;

pub(super) fn action(id: u64) -> Option<&'static ActionDescriptor> {
    ACTIONS.iter().find(|a| a.id == id)
}

impl ActionDescriptor {
    pub(super) fn preset(&self, spatial: bool) -> Option<EntityPreset> {
        Some(match self.command {
            Command::CreateEntity => {
                if spatial {
                    EntityPreset::Empty3d
                } else {
                    EntityPreset::Empty2d
                }
            }
            Command::Sprite => EntityPreset::Sprite,
            Command::PointLight2d => EntityPreset::PointLight2d,
            Command::FlatCamera => EntityPreset::FlatCamera,
            Command::Cube => EntityPreset::Cube,
            Command::Sphere => EntityPreset::Sphere,
            Command::DirectionalLight => EntityPreset::DirectionalLight,
            Command::PointLight => EntityPreset::PointLight,
            Command::PbrCamera => EntityPreset::PbrCamera,
            _ => return None,
        })
    }

    pub(super) fn disabled(
        &self,
        ws: Option<&Workspace>,
        inspector: MenuInspector<'_>,
        shading: bool,
        spatial: bool,
    ) -> bool {
        !self.enabled(ws, inspector)
            || (self.id == CMD_SHADING_3D && !shading)
            || (self.id == TOOL_BRUSH && spatial)
            || (!spatial
                && matches!(
                    self.id,
                    CMD_VIEW_FRONT
                        | CMD_VIEW_RIGHT
                        | CMD_VIEW_TOP
                        | CMD_PROJECTION
                        | CMD_GIZMO_SPACE
                        | CMD_GAME_CAMERA
                ))
    }

    pub(super) fn visible(&self, spatial: bool) -> bool {
        self.preset(spatial)
            .is_none_or(|p| p.is_spatial() == spatial)
    }

    fn palette_keywords(&self) -> String {
        format!("{}: {} {}", self.group, self.label, self.keywords)
    }

    pub(super) fn live_label(
        &self,
        ws: Option<&Workspace>,
        inspector: MenuInspector<'_>,
        spatial: bool,
    ) -> String {
        if let Some(ws) = ws {
            let id = ws.active_tab().id;
            match self.id {
                CMD_UNDO | CMD_REDO => {
                    match inspector.undo_target(ws) {
                        UndoTarget::Animation => return format!("{} Animation Edit", self.label),
                        UndoTarget::Flipbook => return format!("{} Flipbook Edit", self.label),
                        UndoTarget::Scene => {}
                    }
                    let status = if self.id == CMD_UNDO {
                        ws.documents.undo_status(id)
                    } else {
                        ws.documents.redo_status(id)
                    };
                    if let Some(label) = status.label {
                        return format!("{} {label}", self.label);
                    }
                }
                CMD_TOGGLE_MODE => {
                    return if spatial {
                        "Switch to 2D"
                    } else {
                        "Switch to 3D"
                    }
                    .into();
                }
                CMD_PAUSE => {
                    return if ws.status == JobStatus::Paused {
                        "Resume"
                    } else {
                        "Pause"
                    }
                    .into();
                }
                CMD_SAVE_ALL if ws.has_dirty_documents() || inspector.has_drafts => {
                    return "Save All *".into();
                }
                _ => {}
            }
        }
        self.label.into()
    }

    pub(super) fn enabled(&self, ws: Option<&Workspace>, inspector: MenuInspector<'_>) -> bool {
        if matches!(
            self.id,
            CMD_QUIT
                | CMD_OPEN_PROJECT
                | CMD_PALETTE
                | CMD_FLOAT_INSPECTOR
                | CMD_FLOAT_CONSOLE
                | CMD_DOCK_ALL
                | CMD_SAVE_LAYOUT
        ) {
            return true;
        }
        let Some(ws) = ws else {
            return false;
        };
        let session = ws.session();
        let idle = !session.gesture_active();
        let has_drafts = inspector.has_drafts;
        match self.id {
            CMD_LOCK_INSPECTOR => idle && session.selection().active().is_some(),
            CMD_ASSET_REFS => ws.selected_asset.is_some(),
            CMD_SAVE => idle && inspector.active_dirty(ws),
            CMD_SAVE_ALL => idle && (has_drafts || ws.has_dirty_documents()),
            CMD_SAVE_AS => idle && !has_drafts && !ws.active_tab().is_prefab(),
            CMD_DISCARD_UNTITLED => idle && !has_drafts && ws.untitled_tab().is_some(),
            CMD_UNDO => idle && inspector.can_step(ws, false),
            CMD_REDO => idle && inspector.can_step(ws, true),
            CMD_COPY => idle && !session.selection().entities().is_empty(),
            CMD_PASTE => idle && ws.documents.has_clipboard_entities(),
            CMD_RECOVER => {
                idle && !has_drafts && !session.is_dirty() && session.has_autosave_recovery()
            }
            CMD_DISCARD_RECOVERY => idle && session.has_autosave_recovery(),
            CMD_RENAME => idle && session.selection().entities().len() == 1,
            CMD_DELETE_SELECTION | CMD_FRAME | CMD_DUPLICATE | CMD_UNPARENT
            | CMD_PARENT_PREVIOUS => idle && !session.selection().entities().is_empty(),
            CMD_TRUST => ws.trust != ProjectTrust::Trusted,
            CMD_PLAY | CMD_REFRESH_SCHEMA => {
                idle && ws.status == JobStatus::Idle
                    && ws.trust == ProjectTrust::Trusted
                    && !ws.post_play_review_open
            }
            CMD_PAUSE => {
                matches!(ws.status, JobStatus::Running | JobStatus::Paused) && !ws.control_pending()
            }
            CMD_STEP => ws.status == JobStatus::Paused && !ws.control_pending(),
            CMD_STOP => !matches!(ws.status, JobStatus::Idle | JobStatus::Stopping),
            CMD_KEEP_LIVE => idle && !ws.live_deltas.is_empty(),
            CMD_REVIEW_PROPOSALS => idle && ws.documents.queued_proposal_count() > 0,
            CMD_OPEN_PREFAB_STAGE => {
                idle && ws.session().selection().active().is_some_and(|entity| {
                    let rows = &ws.session().document().scene().entities;
                    rows.binary_search_by_key(&entity, |row| row.id)
                        .is_ok_and(|index| rows[index].prefab.is_some())
                })
            }
            CMD_EDIT_BASE_PREFAB => idle && ws.active_prefab_variant_summary().is_some(),
            CMD_EXIT_PREFAB_STAGE => idle && ws.prefab_stage_breadcrumbs().len() > 1,
            _ => idle,
        }
    }
    pub(super) fn shortcut(&self) -> Option<String> {
        self.shortcuts
            .first()
            .map(|key| display_shortcut(key, cfg!(target_os = "macos")))
    }
}

fn display_shortcut(binding: &str, mac: bool) -> String {
    if mac {
        binding
            .replace("Primary+Shift+", "⇧⌘")
            .replace("Primary+", "⌘")
    } else {
        binding.replace("Primary+", "Ctrl+")
    }
}

pub(super) fn register_shortcut_commands(ui: &mut HostedSurface) {
    for (id, name) in [
        (CMD_SAVE, "nara.scene.save"),
        (CMD_SAVE_ALL, "nara.scene.save_all"),
        (CMD_UNDO, "nara.scene.undo"),
        (CMD_REDO, "nara.scene.redo"),
        (CMD_PALETTE, "nara.palette.open"),
        (CMD_KEEP_LIVE, "nara.live.keep_all"),
        (CMD_COPY, "nara.editor.copy"),
        (CMD_PASTE, "nara.editor.paste"),
        (CMD_DUPLICATE, "nara.editor.duplicate"),
        (CMD_RENAME, "nara.editor.rename"),
    ] {
        let descriptor = action(id).expect("editor shortcut command");
        let action = ui.store.action_interner_mut().intern(name);
        let mut command = fret_core::CommandDescriptor::new(action, descriptor.label)
            .with_category(descriptor.group);
        if let Some(hint) = descriptor.shortcut() {
            command = command.with_shortcut_hint(hint);
        }
        ui.tree.commands_mut().register(command);
    }
}

pub(super) fn viewport_shortcut(surface: SurfaceId, key: &KeyCode) -> Option<u64> {
    let key = match key {
        KeyCode::Home => "Home",
        KeyCode::Delete => "Delete",
        KeyCode::Numpad1 => "Numpad1",
        KeyCode::Numpad3 => "Numpad3",
        KeyCode::Numpad5 => "Numpad5",
        KeyCode::Numpad7 => "Numpad7",
        KeyCode::Character(ch) if surface == SCENE || ch.eq_ignore_ascii_case("f") => ch.as_str(),
        _ => return None,
    };
    ACTIONS
        .iter()
        .find(|a| a.trigger.is_empty() && a.shortcuts.iter().any(|s| s.eq_ignore_ascii_case(key)))
        .map(|a| a.id)
}

pub(super) fn preset_items(spatial: bool) -> UiValue {
    list(
        ACTIONS
            .iter()
            .filter(|a| a.preset(spatial).is_some() && a.visible(spatial))
            .map(|a| menu_item(a.id, a.label, Vec::new())),
    )
}

pub(super) const GROUPS: [&str; 6] = ["File", "Edit", "View", "Scene", "Window", "Project"];

pub(super) fn extensions(ws: Option<&Workspace>) -> Vec<EditorMenuExtension> {
    let Some(ws) = ws else { return Vec::new() };
    let catalog = ws.extensions.catalog();
    let mut items: Vec<_> = catalog.menu_items().cloned().collect();
    let mut add = |group: &str,
                   id: &nara_editor_core::EditorExtensionId,
                   label: &str,
                   command: &nara_editor_core::EditorExtensionId| {
        items.push(EditorMenuExtension {
            id: id.clone(),
            label: label.into(),
            menu_path: group.into(),
            shortcut: None,
            command_id: command.clone(),
        });
    };
    for panel in catalog.panels() {
        add("Panels", &panel.id, &panel.title, &panel.id);
    }
    for validation in catalog.validation_commands() {
        add(
            "Validate",
            &validation.id,
            &validation.label,
            &validation.command_id,
        );
    }
    if let Some(asset) = &ws.selected_asset {
        for action in catalog.asset_actions_for(asset.as_str()) {
            add("Assets", &action.id, &action.label, &action.command_id);
        }
    }
    items
}

fn unavailable(ws: Option<&Workspace>, item: &EditorMenuExtension) -> bool {
    ws.is_none_or(|ws| {
        !ws.extensions
            .catalog()
            .panels()
            .any(|panel| panel.id == item.id)
            && !ws.extensions.available(
                &item.id,
                ws.session(),
                &nara_editor_core::ExtensionInput {
                    asset: ws.selected_asset.clone(),
                },
            )
    })
}

pub(super) fn extension_rows(
    ws: &Workspace,
    filter: impl Fn(&EditorMenuExtension) -> bool,
) -> UiValue {
    list(
        extensions(Some(ws))
            .iter()
            .filter(|item| filter(item))
            .map(|item| {
                menu_entry(
                    extension_key(item),
                    &item.label,
                    None,
                    unavailable(Some(ws), item),
                )
            }),
    )
}

// Keep stable row keys outside the built-in, brush and history command ranges.
pub(super) fn extension_key(item: &EditorMenuExtension) -> u64 {
    let digest = blake3::hash(item.id.as_str().as_bytes());
    let prefix = u64::from_le_bytes(digest.as_bytes()[..8].try_into().expect("digest prefix"));
    (prefix & ((1 << 52) - 1)) | (1 << 52)
}

pub(super) fn extension_command(ws: &Workspace, key: u64) -> Option<EditorMenuExtension> {
    let mut matching = extensions(Some(ws))
        .into_iter()
        .filter(|item| extension_key(item) == key);
    let item = matching.next()?;
    matching.next().is_none().then_some(item)
}

// Track the actual command predicates so a change in clipboard, paired undo,
// prefab stage or Play control availability cannot leave a stale menu enabled.
#[derive(PartialEq)]
pub(super) struct MenuState {
    disabled: [bool; ACTIONS.len()],
    target: Option<UndoTarget>,
    spatial: bool,
    project_open: bool,
    dirty: bool,
    paused: bool,
    recovery: bool,
    undo: Option<String>,
    redo: Option<String>,
    extensions: Vec<(EditorMenuExtension, bool)>,
}

impl MenuState {
    pub(super) fn read(
        ws: Option<&Workspace>,
        inspector: MenuInspector<'_>,
        shading: bool,
        spatial: bool,
    ) -> Self {
        let undo = ws.map(|ws| ws.documents.undo_status(ws.active_tab().id));
        let redo = ws.map(|ws| ws.documents.redo_status(ws.active_tab().id));
        Self {
            target: ws.map(|ws| inspector.undo_target(ws)),
            disabled: std::array::from_fn(|i| ACTIONS[i].disabled(ws, inspector, shading, spatial)),
            spatial,
            project_open: ws.is_some(),
            dirty: ws.is_some_and(Workspace::has_dirty_documents) || inspector.has_drafts,
            paused: ws.is_some_and(|ws| ws.status == JobStatus::Paused),
            recovery: ws.is_some_and(|ws| ws.session().has_autosave_recovery()),
            undo: undo.and_then(|status| status.label),
            redo: redo.and_then(|status| status.label),
            extensions: extensions(ws)
                .into_iter()
                .map(|item| {
                    let disabled = unavailable(ws, &item);
                    (item, disabled)
                })
                .collect(),
        }
    }
}

pub(super) fn menu_bar_items(
    ws: Option<&Workspace>,
    inspector: MenuInspector<'_>,
    shading_enabled: bool,
    spatial: bool,
) -> UiValue {
    let mut groups = GROUPS.to_vec();
    let contributions = extensions(ws);
    for item in &contributions {
        if !groups.contains(&item.menu_path.as_str()) {
            groups.push(&item.menu_path);
        }
    }
    list(groups.into_iter().enumerate().map(|(index, group)| {
        let mut entries: Vec<_> = ACTIONS
            .iter()
            .filter(|a| a.group == group && (ws.is_none() || a.visible(spatial)))
            .map(|a| {
                menu_entry(
                    a.id,
                    &a.live_label(ws, inspector, spatial),
                    a.shortcut().as_deref(),
                    a.disabled(ws, inspector, shading_enabled, spatial),
                )
            })
            .collect();
        let builtins = entries.len();
        for item in contributions.iter().filter(|item| item.menu_path == group) {
            entries.push(menu_entry(
                extension_key(item),
                &item.label,
                item.shortcut.as_deref(),
                unavailable(ws, item),
            ));
        }
        // Extended groups use the in-shell menu, outside the native group index.
        let first = if entries.len() == builtins { 1 } else { 1_000 };
        menu_item(first + index as u64, group, entries)
    }))
}

pub(super) fn toolbar_items(
    ws: Option<&Workspace>,
    inspector: MenuInspector<'_>,
    grid: bool,
    colliders: bool,
    ai_overlay: bool,
    spatial: bool,
) -> UiValue {
    list(
        ACTIONS
            .iter()
            .filter(|a| !a.tool.is_empty() && !(spatial && a.id == TOOL_BRUSH))
            .map(|a| {
                let checked = match a.id {
                    CMD_TOGGLE_GRID => Some(grid),
                    CMD_TOGGLE_COLLIDERS => Some(colliders),
                    CMD_TOGGLE_AI_OVERLAY => Some(ai_overlay),
                    _ => None,
                };
                tool_item(
                    a.id,
                    a.tool,
                    a.shortcuts.first().copied().filter(|key| key.len() == 1),
                    checked,
                    !a.enabled(ws, inspector),
                )
            }),
    )
}

fn command_item(
    id: u64,
    label: &str,
    disabled: bool,
    shortcut: Option<String>,
    icon: Option<&str>,
    keywords: String,
) -> UiValue {
    obj([
        ("id", UiValue::U64(id)),
        ("label", label.into()),
        ("disabled", UiValue::Bool(disabled)),
        ("shortcut", shortcut.map_or(UiValue::Null, Into::into)),
        ("icon", icon.map_or(UiValue::Null, Into::into)),
        ("keywords", keywords.into()),
        ("always_visible", UiValue::Bool(false)),
        ("has_submenu", UiValue::Bool(false)),
    ])
}

pub(super) fn palette_groups(
    index: &mut nara_editor_core::actions::CommandPaletteIndex,
    query: &str,
    ws: Option<&Workspace>,
    inspector: MenuInspector<'_>,
    shading_enabled: bool,
    spatial: bool,
) -> UiValue {
    // Cache only static search terms. Labels, availability and extensions follow the document.
    let matches = index.search(
        0,
        || {
            ACTIONS
                .iter()
                .map(ActionDescriptor::palette_keywords)
                .collect()
        },
        query,
    );
    let query = query.trim().to_lowercase();
    let contributions = extensions(ws);
    let mut headings = GROUPS.to_vec();
    headings.extend(["Panels", "Validate", "Assets", "Tools"]);
    for item in &contributions {
        if !headings.contains(&item.menu_path.as_str()) {
            headings.push(&item.menu_path);
        }
    }
    list(headings.into_iter().enumerate().filter_map(|(i, heading)| {
        let mut items = Vec::new();
        for (index, a) in ACTIONS
            .iter()
            .enumerate()
            .filter(|(_, a)| a.group == heading)
        {
            if ws.is_some_and(|ws| {
                !a.visible(spatial)
                    || (matches!(a.id, CMD_RECOVER | CMD_DISCARD_RECOVERY)
                        && !ws.session().has_autosave_recovery())
            }) {
                continue;
            }
            let label = a.live_label(ws, inspector, spatial);
            if !matches.contains(&index) && !label.to_lowercase().contains(&query) {
                continue;
            }
            items.push(command_item(
                a.id,
                &label,
                a.disabled(ws, inspector, shading_enabled, spatial),
                a.shortcut(),
                a.icon,
                a.palette_keywords(),
            ));
        }
        for item in contributions
            .iter()
            .filter(|item| item.menu_path == heading)
        {
            let keywords = format!(
                "{heading}: {} {} {}",
                item.label,
                item.id.as_str(),
                item.command_id.as_str()
            );
            if !keywords.to_lowercase().contains(&query) {
                continue;
            }
            let icon = match heading {
                "Panels" => Some("icon://nara.grid_view"),
                "Validate" => Some("icon://fret.check.svg"),
                "Assets" => Some("icon://nara.assets"),
                "Tools" => Some("icon://fret.settings.svg"),
                _ => None,
            };
            items.push(command_item(
                extension_key(item),
                &item.label,
                unavailable(ws, item),
                item.shortcut
                    .as_deref()
                    .map(|key| display_shortcut(key, cfg!(target_os = "macos"))),
                icon,
                keywords,
            ));
        }
        (!items.is_empty()).then(|| {
            obj([
                ("id", UiValue::U64(i as u64 + 1)),
                ("heading", heading.into()),
                ("items", list(items)),
            ])
        })
    }))
}

// Project grouped results into qualified names for command-level assertions.
pub(super) fn first_enabled_palette_command(
    index: &mut nara_editor_core::actions::CommandPaletteIndex,
    query: &str,
    ws: Option<&Workspace>,
    inspector: MenuInspector<'_>,
    shading_enabled: bool,
    spatial: bool,
) -> Option<u64> {
    let groups = palette_groups(index, query, ws, inspector, shading_enabled, spatial);
    groups.as_list()?.iter().find_map(|group| {
        group
            .as_object()?
            .get("items")?
            .as_list()?
            .iter()
            .find_map(|item| {
                let item = item.as_object()?;
                if item.get("disabled")?.as_bool() == Some(true) {
                    return None;
                }
                item.get("id")?.as_u64()
            })
    })
}

#[cfg(test)]
pub(super) fn palette_items(
    index: &mut nara_editor_core::actions::CommandPaletteIndex,
    query: &str,
    ws: Option<&Workspace>,
    inspector: MenuInspector<'_>,
    shading_enabled: bool,
    spatial: bool,
) -> UiValue {
    let groups = palette_groups(index, query, ws, inspector, shading_enabled, spatial);
    list(groups.as_list().unwrap().iter().flat_map(|group| {
        let group = group.as_object().unwrap();
        let heading = group["heading"].as_str().unwrap();
        group["items"].as_list().unwrap().iter().map(move |row| {
            let row = row.as_object().unwrap();
            let label = row["label"].as_str().unwrap();
            obj([
                ("id", row["id"].clone()),
                ("label", format!("{heading}: {label}").into()),
                ("disabled", row["disabled"].clone()),
            ])
        })
    }))
}

pub(super) fn tool_to_id(tool: ToolMode) -> u64 {
    match tool {
        ToolMode::Select => TOOL_SELECT,
        ToolMode::Move => TOOL_MOVE,
        ToolMode::Rotate => TOOL_ROTATE,
        ToolMode::Scale => TOOL_SCALE,
        ToolMode::TileBrush => TOOL_BRUSH,
    }
}

fn menu_entry(id: u64, label: &str, shortcut: Option<&str>, disabled: bool) -> UiValue {
    obj([
        ("id", UiValue::U64(id)),
        ("label", label.into()),
        ("icon", UiValue::Null),
        ("shortcut", shortcut.map_or(UiValue::Null, Into::into)),
        ("disabled", UiValue::Bool(disabled)),
        ("separator", UiValue::Bool(false)),
        ("destructive", UiValue::Bool(false)),
        ("kind", UiValue::U64(0)), // MenuEntryKind::Command
        ("group", "".into()),
        ("checked", UiValue::Null),
        ("default_checked", UiValue::Bool(false)),
        ("close_on_select", UiValue::Null),
        ("items", list([])),
    ])
}

fn menu_item(id: u64, label: &str, entries: Vec<UiValue>) -> UiValue {
    obj([
        ("id", UiValue::U64(id)),
        ("label", label.into()),
        ("icon", UiValue::Null),
        ("shortcut", UiValue::Null),
        ("disabled", UiValue::Bool(false)),
        ("close_on_select", UiValue::Null),
        ("items", list(entries)),
    ])
}

fn tool_item(
    id: u64,
    label: &str,
    shortcut: Option<&str>,
    checked: Option<bool>,
    disabled: bool,
) -> UiValue {
    obj([
        ("id", UiValue::U64(id)),
        ("label", label.into()),
        ("icon", UiValue::Null),
        ("shortcut", shortcut.map_or(UiValue::Null, Into::into)),
        ("checked", checked.map_or(UiValue::Null, UiValue::Bool)),
        ("disabled", UiValue::Bool(disabled)),
    ])
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn ids(items: &UiValue) -> BTreeSet<u64> {
        items
            .as_list()
            .unwrap()
            .iter()
            .map(|row| {
                row.as_object()
                    .unwrap()
                    .get("id")
                    .unwrap()
                    .as_u64()
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn overlays_and_bindings_pass_studio_craft_lints() {
        // Fret compiles the UI fragments as one file. Track their source ranges after
        // shortcut expansion so diagnostics point back to the affected fragments.
        let mut ranges = Vec::new();
        let blueprint = crate::package::compile_package(|files| {
            let file = |name: &str| {
                std::str::from_utf8(&files.iter().find(|(path, _)| path == name).unwrap().1)
                    .unwrap()
            };
            let studio = file("registries/fret-ui-studio/fret.toml");
            let rules: Vec<_> = studio
                .split_once("[lints]")
                .unwrap()
                .1
                .lines()
                .filter_map(|line| line.strip_suffix(" = \"deny\""))
                .collect();
            assert_eq!(rules.len(), 25);
            let mut lint_config = String::from("\n[lints]\n");
            for rule in rules {
                lint_config.push_str(&format!("{rule} = \"warn\"\n"));
            }
            let source = file("nara-editor/src/editor.fret");
            for (begin, end) in [
                (
                    include_str!("../../ui/bindings.fret")
                        .split_once("keymap {")
                        .unwrap()
                        .0,
                    include_str!("../../ui/skins.fret"),
                ),
                (
                    include_str!("../../ui/overlays.fret"),
                    include_str!("../../ui/hierarchy.fret"),
                ),
            ] {
                ranges.push(source.find(begin).unwrap()..source.find(end).unwrap());
            }
            files
                .iter_mut()
                .find(|(path, _)| path == "nara-editor/fret.toml")
                .unwrap()
                .1
                .extend(lint_config.as_bytes());
            Ok(())
        })
        .unwrap();
        let module = blueprint.compile(fret_base::CONTROL_TAGS).unwrap();
        let warnings: Vec<_> = module
            .type_graph()
            .warnings()
            .iter()
            .filter(|diagnostic| {
                diagnostic
                    .uri
                    .as_deref()
                    .is_none_or(|uri| uri.ends_with("editor.fret"))
                    && ranges
                        .iter()
                        .any(|range| range.contains(&diagnostic.span.start))
            })
            .map(|diagnostic| format!("{} {}", diagnostic.location(), diagnostic.message))
            .collect();
        assert!(warnings.is_empty(), "{warnings:#?}");
    }

    #[test]
    fn palette_matches_synonyms_and_omits_empty_groups() {
        let mut index = Default::default();
        for (query, expected) in [
            ("translate", Some(TOOL_MOVE)),
            ("VIEW: remote scene tree", Some(CMD_TAB_REMOTE)),
            ("unknown verb", None),
        ] {
            let groups = palette_groups(
                &mut index,
                query,
                None,
                (&InspectorPanel::default()).into(),
                false,
                false,
            );
            let groups = groups.as_list().unwrap();
            assert_eq!(groups.len(), usize::from(expected.is_some()));
            if let Some(id) = expected {
                let view = groups[0].as_object().unwrap();
                assert_eq!(view["heading"].as_str(), Some("View"));
                assert_eq!(ids(&view["items"]), BTreeSet::from([id]));
            }
        }
    }

    #[test]
    fn extensions_share_a_command_key_across_menu_palette_and_dispatch() {
        use crate::blueprints::{editor_text_cache, load_editor_module, with_workbench_stack};
        use nara_editor_core::{EditorExtensionBundle, EditorExtensionId};

        with_workbench_stack(|| {
            let (project, _) = crate::workspace::fixture();
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            descriptor.backends = wgpu::Backends::empty();
            let (mut app, surfaces) = EditorApp::build(
                load_editor_module().unwrap(),
                &mut editor_text_cache(false),
                wgpu::Instance::new(descriptor),
                Arc::default(),
                Some(project.path()),
                ProjectTrust::Untrusted,
                None,
            )
            .unwrap();
            let item = EditorMenuExtension {
                id: EditorExtensionId::new("game.menu.validate").unwrap(),
                menu_path: "Tools".into(),
                label: "Validate Drops".into(),
                shortcut: Some("Ctrl+D".into()),
                command_id: EditorExtensionId::new("game.validate-drops").unwrap(),
            };
            let key = extension_key(&item);
            let (sender, receiver) = std::sync::mpsc::channel();
            let mut host = surfaces
                .into_host(|scene| Ok(fret_host::HostSession::new(Default::default(), scene)))
                .unwrap();
            app.register_extensions(
                &mut host,
                nara_editor_core::ExtensionContribution {
                    inspector_fields: vec![],
                    owner: "game".into(),
                    bundle: EditorExtensionBundle {
                        menu_items: vec![item.clone()],
                        ..Default::default()
                    },
                    commands: vec![nara_editor_core::ExtensionCommandBinding {
                        id: item.command_id.clone(),
                        grant: nara_editor_core::ExtensionEditGrant::ReadOnly,
                        available: None,
                        handler: Arc::new(move |_, _| {
                            sender.send("validated").unwrap();
                            Ok(vec![])
                        }),
                    }],
                },
            )
            .unwrap();
            let ws = app.workspace.as_ref();
            let menus = menu_bar_items(ws, (&InspectorPanel::default()).into(), false, false);
            let tools = menus
                .as_list()
                .unwrap()
                .last()
                .unwrap()
                .as_object()
                .unwrap();
            assert_eq!(tools.get("label").unwrap().as_str(), Some("Tools"));
            assert_eq!(ids(tools.get("items").unwrap()), BTreeSet::from([key]));
            let groups = palette_groups(
                &mut app.palette_index,
                "drops",
                ws,
                (&InspectorPanel::default()).into(),
                false,
                false,
            );
            let groups = groups.as_list().unwrap();
            assert_eq!(groups.len(), 1);
            let tools = groups[0].as_object().unwrap();
            assert_eq!(tools["heading"].as_str(), Some("Tools"));
            assert_eq!(ids(&tools["items"]), BTreeSet::from([key]));
            let row = tools["items"].as_list().unwrap()[0].as_object().unwrap();
            assert_eq!(row["label"].as_str(), Some("Validate Drops"));
            assert_eq!(row["shortcut"].as_str(), Some("Ctrl+D"));
            assert!(
                row["keywords"]
                    .as_str()
                    .unwrap()
                    .contains("Tools: Validate Drops")
            );
            assert!(app.execute_command(key, &mut Vec::new()));
            assert_eq!(receiver.try_recv().unwrap(), "validated");
        })
        .unwrap();
    }

    #[test]
    fn display_keys_are_platform_specific_and_toolbar_keys_are_compact() {
        for (id, windows, mac) in [
            (CMD_SAVE, "Ctrl+S", "⌘S"),
            (CMD_UNDO, "Ctrl+Z", "⌘Z"),
            (CMD_REDO, "Ctrl+Shift+Z", "⇧⌘Z"),
        ] {
            let binding = action(id).unwrap().shortcuts[0];
            assert_eq!(display_shortcut(binding, false), windows);
            assert_eq!(display_shortcut(binding, true), mac);
        }
        let tools = toolbar_items(
            None,
            (&InspectorPanel::default()).into(),
            false,
            false,
            false,
            false,
        );
        let keys: Vec<_> = tools
            .as_list()
            .unwrap()
            .iter()
            .filter_map(|item| item.as_object()?.get("shortcut")?.as_str())
            .collect();
        assert_eq!(keys, ["Q", "W", "E", "R", "B", "F"]);
    }

    #[test]
    fn descriptors_cover_both_directions_of_every_command_surface() {
        let all: BTreeSet<_> = ACTIONS.iter().map(|a| a.id).collect();
        assert_eq!(all.len(), ACTIONS.len());
        let menu = menu_bar_items(None, (&InspectorPanel::default()).into(), false, false);
        let menu_ids: BTreeSet<_> = menu
            .as_list()
            .unwrap()
            .iter()
            .flat_map(|group| ids(group.as_object().unwrap().get("items").unwrap()))
            .collect();
        assert_eq!(all, menu_ids);
        let groups = palette_groups(
            &mut Default::default(),
            "",
            None,
            (&InspectorPanel::default()).into(),
            false,
            false,
        );
        let groups = groups.as_list().unwrap();
        assert_eq!(groups.len(), GROUPS.len());
        let mut icons = DataStore::new();
        crate::icons::publish(&mut icons).unwrap();
        let mut commands = BTreeSet::new();
        for (group, heading) in groups.iter().zip(GROUPS) {
            let group = group.as_object().unwrap();
            assert_eq!(group["heading"].as_str(), Some(heading));
            for item in group["items"].as_list().unwrap() {
                let item = item.as_object().unwrap();
                let id = item["id"].as_u64().unwrap();
                assert!(commands.insert(id));
                let a = action(id).unwrap();
                assert_eq!(a.group, heading);
                assert_eq!(item["label"].as_str(), Some(a.label));
                assert_eq!(item["shortcut"].as_str(), a.shortcut().as_deref());
                assert_eq!(item["icon"].as_str(), a.icon);
                if let Some(path) = a.icon {
                    assert!(
                        icons.icon(path.strip_prefix("icon://").unwrap()).is_some(),
                        "{path}"
                    );
                }
                assert!(item["keywords"].as_str().unwrap().contains(heading));
            }
        }
        assert_eq!(commands, all);
        assert_eq!(
            ids(&toolbar_items(
                None,
                (&InspectorPanel::default()).into(),
                true,
                false,
                false,
                false
            )),
            ACTIONS
                .iter()
                .filter(|a| !a.tool.is_empty())
                .map(|a| a.id)
                .collect()
        );
        let blueprint = crate::blueprints::compile_editor_blueprint()
            .expect("editor Fret blueprint must compile before shortcut coverage is checked");
        let manifest = blueprint
            .extract_manifest_with_tags(fret_base::CONTROL_TAGS)
            .expect("compiled editor Fret manifest must be available");
        blueprint
            .compile(fret_base::CONTROL_TAGS)
            .expect("compiled editor Fret module must type-check shortcut actions");
        let actions: BTreeSet<_> = manifest
            .actions()
            .iter()
            .map(|entry| entry.name().as_str())
            .collect();
        let mut shortcuts = BTreeSet::new();
        for a in ACTIONS {
            for &key in a.shortcuts {
                assert!(shortcuts.insert(key));
                if !a.trigger.is_empty() {
                    let host = match a.id {
                        CMD_SAVE => "nara.scene.save",
                        CMD_SAVE_ALL => "nara.scene.save_all",
                        CMD_UNDO => "nara.scene.undo",
                        CMD_REDO => "nara.scene.redo",
                        CMD_COPY => "nara.editor.copy",
                        CMD_PASTE => "nara.editor.paste",
                        CMD_DUPLICATE => "nara.editor.duplicate",
                        CMD_RENAME => "nara.editor.rename",
                        CMD_PALETTE => "nara.palette.open",
                        CMD_CREATE_CHILD => "nara.hierarchy.create_child",
                        CMD_UNPARENT => "nara.hierarchy.unparent",
                        CMD_PARENT_PREVIOUS => "nara.hierarchy.parent_previous",
                        CMD_KEEP_LIVE => "nara.live.keep_all",
                        _ => panic!("missing Fret host action mapping for {}", a.trigger),
                    };
                    assert!(
                        actions.contains(host),
                        "compiled Fret blueprint is missing host action {host}"
                    );
                } else {
                    let code = if key == "Delete" {
                        KeyCode::Delete
                    } else {
                        KeyCode::Character(key.into())
                    };
                    assert_eq!(viewport_shortcut(SCENE, &code), Some(a.id));
                }
            }
        }
        let (_copy, mut ws) = crate::workspace::fixture();
        let undo_disabled = |ws: &Workspace| {
            palette_items(
                &mut Default::default(),
                "undo",
                Some(ws),
                (&InspectorPanel::default()).into(),
                false,
                false,
            )
            .as_list()
            .unwrap()[0]
                .as_object()
                .unwrap()
                .get("disabled")
                .unwrap()
                .as_bool()
                .unwrap()
        };
        assert!(undo_disabled(&ws));
        ws.create(nara_core::Vec2::ZERO, None, None).unwrap();
        assert!(!undo_disabled(&ws));
    }
}
