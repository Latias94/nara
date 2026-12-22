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

pub(super) struct ActionDescriptor {
    pub(super) command: Command,
    pub(super) id: u64,
    pub(super) group: &'static str,
    pub(super) label: &'static str,
    pub(super) tool: &'static str,
    shortcuts: &'static [&'static str],
    trigger: &'static str,
}

macro_rules! actions {
    ($($id:ident: $variant:ident = $number:literal, $group:literal, $label:literal, $tool:literal, $keys:expr, $trigger:literal;)*) => {
        #[derive(Clone,Copy)]
        pub(super) enum Command { $($variant,)* }
        $(pub(super) const $id: u64 = $number;)*
        pub(super) const ACTIONS: &[ActionDescriptor] = &[$(ActionDescriptor { command:Command::$variant,id:$id, group:$group, label:$label, tool:$tool, shortcuts:&$keys, trigger:$trigger }),*];
    };
}
actions! {
    CMD_OPEN_PROJECT: OpenProject = 24, "File", "Open Project…", "", [], "";
    CMD_SAVE: Save = 1, "File", "Save", "", ["Primary+S"], "editor_save";
    CMD_SAVE_ALL: SaveAll = 63, "File", "Save All", "", ["Primary+Shift+S"], "editor_save_all";
    CMD_OPEN_SCENE: OpenScene = 41, "File", "Open Scene…", "", [], "";
    CMD_SAVE_AS: SaveAs = 25, "File", "Save Scene As…", "", [], "";
    CMD_DISCARD_UNTITLED: DiscardUntitled = 26, "File", "Discard Untitled…", "", [], "";
    CMD_SAVE_LAYOUT: SaveLayout = 21, "File", "Save Editor Layout", "", [], "";
    CMD_QUIT: Quit = 22, "File", "Quit Nara Editor", "", [], "";
    CMD_UNDO: Undo = 2, "Edit", "Undo", "", ["Primary+Z"], "editor_undo";
    CMD_REDO: Redo = 3, "Edit", "Redo", "", ["Primary+Shift+Z","Primary+Y"], "editor_redo";
    CMD_COPY: Copy = 51, "Edit", "Copy", "", ["Primary+C"], "editor_copy";
    CMD_PASTE: Paste = 52, "Edit", "Paste", "", ["Primary+V"], "editor_paste";
    CMD_RECOVER: Recover = 53, "File", "Recover Autosave", "", [], "";
    CMD_DISCARD_RECOVERY: DiscardRecovery = 54, "File", "Discard Autosave", "", [], "";
    CMD_CREATE_ENTITY: CreateEntity = 4, "Edit", "Empty Entity", "", [], "";
    CMD_RESET: ResetCamera = 42, "View", "Reset Camera", "", ["Home"], "";
    CMD_SPRITE: Sprite = 43, "Scene", "Sprite", "", [], "";
    CMD_POINTLIGHT2D: PointLight2d = 44, "Scene", "Point Light 2D", "", [], "";
    CMD_CAMERA2D: FlatCamera = 45, "Scene", "Camera 2D", "", [], "";
    CMD_CUBE: Cube = 46, "Scene", "Cube Mesh", "", [], "";
    CMD_SPHERE: Sphere = 47, "Scene", "Sphere Mesh", "", [], "";
    CMD_DIRECTIONALLIGHT: DirectionalLight = 48, "Scene", "Directional Light", "", [], "";
    CMD_POINTLIGHT: PointLight = 49, "Scene", "Point Light", "", [], "";
    CMD_CAMERA3D: PbrCamera = 50, "Scene", "Camera 3D", "", [], "";
    CMD_CREATE_CHILD: CreateChild = 33, "Edit", "Create Child Entity", "", [], "hierarchy_create_child";
    CMD_DUPLICATE: Duplicate = 34, "Edit", "Duplicate", "", ["Primary+D"], "editor_duplicate";
    CMD_RENAME: Rename = 35, "Edit", "Rename", "", ["F2"], "editor_rename";
    CMD_UNPARENT: Unparent = 36, "Edit", "Unparent", "", [], "hierarchy_unparent";
    CMD_PARENT_PREVIOUS: ParentPrevious = 37, "Edit", "Parent to Previous Sibling", "", [], "hierarchy_parent_previous";
    CMD_VIEW_FRONT: ViewFront = 38, "View", "Front View", "", ["Numpad1"], "";
    CMD_VIEW_RIGHT: ViewRight = 39, "View", "Right View", "", ["Numpad3"], "";
    CMD_VIEW_TOP: ViewTop = 40, "View", "Top View", "", ["Numpad7"], "";
    CMD_DELETE_SELECTION: DeleteSelection = 5, "Edit", "Delete Selection", "", ["Delete"], "";
    CMD_PALETTE: Palette = 23, "View", "Command Palette", "", ["Primary+K", "Primary+Shift+P"], "editor_palette_open";
    TOOL_SELECT: Select = 101, "View", "Select", "Select", ["Q"], "";
    TOOL_MOVE: Move = 102, "View", "Move", "Move", ["W"], "";
    TOOL_ROTATE: Rotate = 103, "View", "Rotate", "Rotate", ["E"], "";
    TOOL_SCALE: Scale = 104, "View", "Scale", "Scale", ["R"], "";
    TOOL_BRUSH: Brush = 105, "View", "Brush", "Brush", ["B"], "";
    CMD_FRAME: Frame = 6, "View", "Frame Selection", "Frame", ["F"], "";
    CMD_TOGGLE_MODE: ToggleMode = 28, "View", "Toggle 2D / 3D", "2D / 3D", [], "";
    CMD_GAME_CAMERA: ToggleGameCamera = 65, "View", "Toggle 3D Game Camera Preview", "", [], "";
    CMD_SHADING_3D: CycleShading3d = 31, "View", "Cycle 3D Shading", "", ["V"], "";
    CMD_PROJECTION: ToggleProjection = 29, "View", "Perspective / Orthographic", "", ["P", "Numpad5"], "";
    CMD_GIZMO_SPACE: ToggleSpace = 30, "View", "World / Local Gizmo", "", ["L"], "";
    CMD_SNAP: ToggleSnap = 32, "View", "Toggle Snap", "", [], "";
    CMD_TOGGLE_GRID: ToggleGrid = 7, "View", "Toggle Grid", "Grid", [], "";
    CMD_TOGGLE_COLLIDERS: ToggleColliders = 8, "View", "Toggle Colliders", "Colliders", [], "";
    CMD_LOCK_INSPECTOR: LockInspector = 91, "Window", "Open Locked Inspector", "", [], "";
    CMD_ASSET_REFS: AssetRefs = 92, "Project", "Who uses this asset?", "", [], "";
    CMD_RESTORE_TRASH: RestoreTrash = 93, "Project", "Restore Last Trashed Asset", "", [], "";
    CMD_FLOAT_INSPECTOR: FloatInspector = 18, "Window", "Float / Dock Inspector", "", [], "";
    CMD_FLOAT_CONSOLE: FloatConsole = 19, "Window", "Float / Dock Console", "", [], "";
    CMD_TAB_REMOTE: TabRemote = 62, "View", "Remote Scene Tree", "", [], "";
    CMD_TAB_ANIMATION: TabAnimation = 90, "Window", "Animation", "", [], "";
    CMD_TAB_CONSOLE: TabConsole = 58, "Window", "Show Console", "", [], "";
    CMD_TAB_PROFILER: TabProfiler = 59, "Window", "Show Profiler", "", [], "";
    CMD_PROFILER_PAUSE: ProfilerPause = 60, "View", "Pause / Resume Profiler", "", [], "";
    CMD_PROFILER_CLEAR: ProfilerClear = 61, "View", "Clear Profiler", "", [], "";
    CMD_DOCK_ALL: DockAll = 20, "Window", "Dock All Panes", "", [], "";
    CMD_TRUST: Trust = 10, "Project", "Trust Project", "", [], "";
    CMD_REFRESH_SCHEMA: RefreshSchema = 11, "Project", "Refresh Schema", "", [], "";
    CMD_INSPECT_TOOLS: InspectTools = 64, "Project", "Tools: Inspect Cached Descriptors", "", [], "";
    CMD_REFRESH_ASSETS: RefreshAssets = 12, "Project", "Refresh Assets", "", [], "";
    CMD_PLAY: Play = 13, "Project", "Play Scene", "", [], "";
    CMD_PAUSE: Pause = 14, "Project", "Pause / Resume", "", [], "";
    CMD_STEP: Step = 15, "Project", "Step", "", [], "";
    CMD_STOP: Stop = 16, "Project", "Stop", "", [], "";
    CMD_KEEP_LIVE: KeepLive = 17, "Project", "Keep Live Changes", "", ["K"], "editor_keep_live_all";
    CMD_REVIEW_PROPOSALS: ReviewProposals = 27, "Project", "Review AI Proposals…", "", [], "";
    CMD_OPEN_PREFAB_STAGE: OpenPrefabStage = 55, "Edit", "Open Prefab Stage", "", [], "";
    CMD_EDIT_BASE_PREFAB: EditBasePrefab = 56, "Edit", "Edit Base Prefab", "", [], "";
    CMD_EXIT_PREFAB_STAGE: ExitPrefabStage = 57, "Edit", "Back to Parent Stage", "", [], "";
}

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

    fn palette_label(&self, label: &str) -> String {
        if matches!(self.id, CMD_TAB_REMOTE | CMD_GAME_CAMERA) {
            format!("{}: {label}", self.group)
        } else {
            format!("{} · {label}", self.group)
        }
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

pub(crate) fn editor_source(source: &str) -> String {
    let mut bindings = String::new();
    for action in ACTIONS.iter().filter(|a| !a.trigger.is_empty()) {
        for key in action.shortcuts {
            let trigger = action.trigger;
            let options = if matches!(action.id, CMD_PALETTE | CMD_SAVE | CMD_SAVE_ALL) {
                ", allow_in_text_input: true"
            } else {
                ""
            };
            bindings.push_str(&format!("    @shortcut(\"{key}\", {trigger}{options})\n"));
        }
    }
    let declarations = concat!(
        "action editor_copy() = \"nara.editor.copy\"\n",
        "action editor_paste() = \"nara.editor.paste\"\n",
        "keymap {",
    );
    source
        .replacen(
            "export component AnimationPane()",
            concat!(
                include_str!("animation_graph.fret"),
                "\nexport component AnimationPane()"
            ),
            1,
        )
        .replacen(
            "if !timeline_ready {",
            "if anim_visible { AnimationGraphPreview() } else if !timeline_ready {",
            1,
        )
        .replace(
            "Select a property animation or flipbook in Assets",
            "Select an animation graph, property animation or flipbook in Assets",
        )
        .replacen("keymap {", declarations, 1)
        .replace("    // Editor command shortcuts", &bindings)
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
        let label = action(id).expect("editor shortcut command").label;
        let action = ui.store.action_interner_mut().intern(name);
        ui.tree
            .commands_mut()
            .register(fret_core::CommandDescriptor::new(action, label));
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

pub(super) fn palette_items(
    index: &mut nara_editor_core::actions::CommandPaletteIndex,
    query: &str,
    ws: Option<&Workspace>,
    inspector: MenuInspector<'_>,
    shading_enabled: bool,
    spatial: bool,
) -> UiValue {
    // Cache static labels only. Extensions follow the active document's current registry.
    let matches = index.search(
        0,
        || ACTIONS.iter().map(|a| a.palette_label(a.label)).collect(),
        query,
    );
    let builtins = matches
        .iter()
        .filter(|&&i| {
            ws.is_none_or(|ws| {
                ACTIONS[i].visible(spatial)
                    && (!matches!(ACTIONS[i].id, CMD_RECOVER | CMD_DISCARD_RECOVERY)
                        || ws.session().has_autosave_recovery())
            })
        })
        .map(|&i| {
            let a = &ACTIONS[i];
            obj([
                ("id", UiValue::U64(a.id)),
                (
                    "label",
                    a.palette_label(&a.live_label(ws, inspector, spatial))
                        .into(),
                ),
                (
                    "disabled",
                    UiValue::Bool(a.disabled(ws, inspector, shading_enabled, spatial)),
                ),
                ("shortcut", a.shortcut().map_or(UiValue::Null, Into::into)),
            ])
        });
    let query = query.trim().to_lowercase();
    let contributions = extensions(ws);
    let extra = contributions.iter().filter_map(|item| {
        let label = format!("{} · {}", item.menu_path, item.label);
        if !label.to_lowercase().contains(&query) {
            return None;
        }
        Some(obj([
            ("id", UiValue::U64(extension_key(item))),
            ("label", label.into()),
            ("disabled", UiValue::Bool(unavailable(ws, item))),
            (
                "shortcut",
                item.shortcut.as_deref().map_or(UiValue::Null, Into::into),
            ),
        ]))
    });
    list(builtins.chain(extra))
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
    fn extensions_share_a_command_key_across_menu_palette_and_dispatch() {
        use crate::blueprints::{
            compile_editor_blueprint, editor_text_cache, with_workbench_stack,
        };
        use nara_editor_core::{EditorExtensionBundle, EditorExtensionId};

        with_workbench_stack(|| {
            let (project, _) = crate::workspace::fixture();
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            descriptor.backends = wgpu::Backends::empty();
            let (mut app, surfaces) = EditorApp::build(
                compile_editor_blueprint().unwrap(),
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
            let rows = palette_items(
                &mut app.palette_index,
                "drops",
                ws,
                (&InspectorPanel::default()).into(),
                false,
                false,
            );
            assert_eq!(ids(&rows), BTreeSet::from([key]));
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
        assert_eq!(
            all,
            ids(&palette_items(
                &mut Default::default(),
                "",
                None,
                (&InspectorPanel::default()).into(),
                false,
                false
            ))
        );
        assert_eq!(
            ids(&toolbar_items(
                None,
                (&InspectorPanel::default()).into(),
                true,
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
            .actions
            .iter()
            .map(|entry| entry.name.as_str())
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
