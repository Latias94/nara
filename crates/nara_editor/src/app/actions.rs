pub(crate) struct ActionDescriptor {
    pub(crate) command: Command,
    pub(crate) id: u64,
    pub(crate) group: &'static str,
    pub(crate) label: &'static str,
    pub(crate) keywords: &'static str,
    pub(crate) icon: Option<&'static str>,
    pub(crate) tool: &'static str,
    pub(crate) shortcuts: &'static [&'static str],
    pub(crate) trigger: &'static str,
}

macro_rules! actions {
    ($($id:ident: $variant:ident = $number:literal, $group:literal, $label:literal, $tool:literal, $keys:expr, $trigger:literal, $keywords:literal, $icon:expr;)*) => {
        #[derive(Clone,Copy)]
        pub enum Command { $($variant,)* }
        impl Command {
            pub const fn id(self) -> u64 {match self {$( Self::$variant => $number, )*}}
        }
        $(pub(crate) const $id: u64 = Command::$variant.id();)*
        pub(crate) const ACTIONS: &[ActionDescriptor] = &[$(ActionDescriptor { command:Command::$variant,id:$id, group:$group, label:$label, tool:$tool, shortcuts:&$keys, trigger:$trigger, keywords:$keywords, icon:$icon }),*];
    };
}
actions! {
    CMD_OPEN_PROJECT: OpenProject = 24, "File", "Open Project…", "", [], "", "browse workspace", Some("icon://fret.folder_open.svg");
    CMD_SAVE: Save = 1, "File", "Save", "", ["Primary+S"], "editor_save", "write scene", Some("icon://nara.save");
    CMD_SAVE_ALL: SaveAll = 63, "File", "Save All", "", ["Primary+Shift+S"], "editor_save_all", "write documents", Some("icon://nara.save");
    CMD_OPEN_SCENE: OpenScene = 41, "File", "Open Scene…", "", [], "", "load browse", Some("icon://fret.folder_open.svg");
    CMD_SAVE_AS: SaveAs = 25, "File", "Save Scene As…", "", [], "", "copy document", Some("icon://nara.save");
    CMD_DISCARD_UNTITLED: DiscardUntitled = 26, "File", "Discard Untitled…", "", [], "", "delete unsaved scene", Some("icon://fret.trash.svg");
    CMD_SAVE_LAYOUT: SaveLayout = 21, "File", "Save Editor Layout", "", [], "", "persist workspace panes", Some("icon://nara.grid_view");
    CMD_QUIT: Quit = 22, "File", "Quit Nara Editor", "", [], "", "exit close", None;
    CMD_UNDO: Undo = 2, "Edit", "Undo", "", ["Primary+Z"], "editor_undo", "history revert", Some("icon://fret.undo.svg");
    CMD_REDO: Redo = 3, "Edit", "Redo", "", ["Primary+Shift+Z","Primary+Y"], "editor_redo", "history repeat", Some("icon://fret.redo.svg");
    CMD_COPY: Copy = 51, "Edit", "Copy", "", ["Primary+C"], "editor_copy", "clipboard", Some("icon://fret.copy.svg");
    CMD_PASTE: Paste = 52, "Edit", "Paste", "", ["Primary+V"], "editor_paste", "clipboard", Some("icon://fret.paste.svg");
    CMD_RECOVER: Recover = 53, "File", "Recover Autosave", "", [], "", "restore backup", Some("icon://fret.undo.svg");
    CMD_DISCARD_RECOVERY: DiscardRecovery = 54, "File", "Discard Autosave", "", [], "", "delete backup", Some("icon://fret.trash.svg");
    CMD_CREATE_ENTITY: CreateEntity = 4, "Edit", "Empty Entity", "", [], "", "add create object", Some("icon://fret.plus.svg");
    CMD_RESET: ResetCamera = 42, "View", "Reset Camera", "", ["Home"], "", "home center viewport", Some("icon://fret.camera.svg");
    CMD_SPRITE: Sprite = 43, "Scene", "Sprite", "", [], "", "add create image 2d", Some("icon://fret.texture.svg");
    CMD_POINTLIGHT2D: PointLight2d = 44, "Scene", "Point Light 2D", "", [], "", "add create lamp", Some("icon://fret.point_light.svg");
    CMD_CAMERA2D: FlatCamera = 45, "Scene", "Camera 2D", "", [], "", "add create flat", Some("icon://fret.camera.svg");
    CMD_CUBE: Cube = 46, "Scene", "Cube Mesh", "", [], "", "add create box 3d", Some("icon://fret.mesh.svg");
    CMD_SPHERE: Sphere = 47, "Scene", "Sphere Mesh", "", [], "", "add create ball 3d", Some("icon://fret.mesh.svg");
    CMD_DIRECTIONALLIGHT: DirectionalLight = 48, "Scene", "Directional Light", "", [], "", "add create sun 3d", Some("icon://fret.light.svg");
    CMD_POINTLIGHT: PointLight = 49, "Scene", "Point Light", "", [], "", "add create lamp 3d", Some("icon://fret.point_light.svg");
    CMD_CAMERA3D: PbrCamera = 50, "Scene", "Camera 3D", "", [], "", "add create perspective", Some("icon://fret.camera.svg");
    CMD_CREATE_CHILD: CreateChild = 33, "Edit", "Create Child Entity", "", [], "hierarchy_create_child", "add nested object", Some("icon://nara.hierarchy");
    CMD_DUPLICATE: Duplicate = 34, "Edit", "Duplicate", "", ["Primary+D"], "editor_duplicate", "clone copy", Some("icon://fret.copy.svg");
    CMD_RENAME: Rename = 35, "Edit", "Rename", "", ["F2"], "editor_rename", "change name", Some("icon://fret.edit.svg");
    CMD_UNPARENT: Unparent = 36, "Edit", "Unparent", "", [], "hierarchy_unparent", "detach hierarchy", Some("icon://nara.hierarchy");
    CMD_PARENT_PREVIOUS: ParentPrevious = 37, "Edit", "Parent to Previous Sibling", "", [], "hierarchy_parent_previous", "reparent hierarchy", Some("icon://nara.hierarchy");
    CMD_VIEW_FRONT: ViewFront = 38, "View", "Front View", "", ["Numpad1"], "", "camera elevation", Some("icon://fret.camera.svg");
    CMD_VIEW_RIGHT: ViewRight = 39, "View", "Right View", "", ["Numpad3"], "", "camera side", Some("icon://fret.camera.svg");
    CMD_VIEW_TOP: ViewTop = 40, "View", "Top View", "", ["Numpad7"], "", "camera overhead", Some("icon://fret.camera.svg");
    CMD_DELETE_SELECTION: DeleteSelection = 5, "Edit", "Delete Selection", "", ["Delete"], "", "remove entity", Some("icon://fret.trash.svg");
    CMD_PALETTE: Palette = 23, "View", "Command Palette", "", ["Primary+K", "Primary+Shift+P"], "editor_palette_open", "search find actions", Some("icon://fret.search.svg");
    TOOL_SELECT: Select = 101, "View", "Select", "Select", ["Q"], "", "tool pick", Some("icon://nara.select");
    TOOL_MOVE: Move = 102, "View", "Move", "Move", ["W"], "", "tool translate position", Some("icon://nara.move");
    TOOL_ROTATE: Rotate = 103, "View", "Rotate", "Rotate", ["E"], "", "tool turn angle", Some("icon://nara.rotate");
    TOOL_SCALE: Scale = 104, "View", "Scale", "Scale", ["R"], "", "tool resize", Some("icon://nara.scale");
    TOOL_BRUSH: Brush = 105, "View", "Brush", "Brush", ["B"], "", "tool tile paint", Some("icon://nara.brush");
    CMD_FRAME: Frame = 6, "View", "Frame Selection", "Frame", ["F"], "", "focus zoom", Some("icon://nara.frame");
    CMD_TOGGLE_MODE: ToggleMode = 28, "View", "Toggle 2D / 3D", "2D / 3D", [], "", "switch dimensions viewport", Some("icon://nara.scene");
    CMD_GAME_CAMERA: ToggleGameCamera = 65, "View", "Toggle 3D Game Camera Preview", "", [], "", "play viewport", Some("icon://fret.camera.svg");
    CMD_SHADING_3D: CycleShading3d = 31, "View", "Cycle 3D Shading", "", ["V"], "", "render lit wireframe", Some("icon://fret.light.svg");
    CMD_PROJECTION: ToggleProjection = 29, "View", "Perspective / Orthographic", "", ["P", "Numpad5"], "", "camera ortho", Some("icon://fret.camera.svg");
    CMD_GIZMO_SPACE: ToggleSpace = 30, "View", "World / Local Gizmo", "", ["L"], "", "transform axes", Some("icon://nara.move");
    CMD_SNAP: ToggleSnap = 32, "View", "Toggle Snap", "", [], "", "align increment", Some("icon://nara.grid");
    CMD_TOGGLE_GRID: ToggleGrid = 7, "View", "Toggle Grid", "Grid", [], "", "guides overlay", Some("icon://nara.grid");
    CMD_TOGGLE_COLLIDERS: ToggleColliders = 8, "View", "Toggle Colliders", "Colliders", [], "", "physics collision shapes", Some("icon://nara.colliders");
    CMD_TOGGLE_AI_OVERLAY: ToggleAiOverlay = 9, "View", "Toggle AI Overlay", "AI Overlay", [], "", "AI influence flow HTN crowd overlay", Some("icon://nara.grid");
    CMD_LOCK_INSPECTOR: LockInspector = 91, "Window", "Open Locked Inspector", "", [], "", "pin selection properties", Some("icon://nara.lock");
    CMD_ASSET_REFS: AssetRefs = 92, "Project", "Who uses this asset?", "", [], "", "references dependencies", Some("icon://nara.link");
    CMD_RESTORE_TRASH: RestoreTrash = 93, "Project", "Restore Last Trashed Asset", "", [], "", "recover deleted", Some("icon://fret.undo.svg");
    CMD_FLOAT_INSPECTOR: FloatInspector = 18, "Window", "Float / Dock Inspector", "", [], "", "detach properties panel", Some("icon://nara.float");
    CMD_FLOAT_CONSOLE: FloatConsole = 19, "Window", "Float / Dock Console", "", [], "", "detach logs panel", Some("icon://nara.float");
    CMD_TAB_REMOTE: TabRemote = 62, "View", "Remote Scene Tree", "", [], "", "runtime hierarchy live entities", Some("icon://nara.hierarchy");
    CMD_TAB_ANIMATION: TabAnimation = 90, "Window", "Animation", "", [], "", "timeline keyframes", Some("icon://nara.timeline");
    CMD_TAB_CONSOLE: TabConsole = 58, "Window", "Show Console", "", [], "", "logs messages", Some("icon://nara.console");
    CMD_TAB_PROFILER: TabProfiler = 59, "Window", "Show Profiler", "", [], "", "performance metrics", None;
    CMD_PROFILER_PAUSE: ProfilerPause = 60, "View", "Pause / Resume Profiler", "", [], "", "performance freeze", Some("icon://fret.pause.svg");
    CMD_PROFILER_CLEAR: ProfilerClear = 61, "View", "Clear Profiler", "", [], "", "performance reset", Some("icon://fret.trash.svg");
    CMD_DOCK_ALL: DockAll = 20, "Window", "Dock All Panes", "", [], "", "restore floating panels", Some("icon://nara.grid_view");
    CMD_TRUST: Trust = 10, "Project", "Trust Project", "", [], "", "allow permissions", Some("icon://nara.unlock");
    CMD_REFRESH_SCHEMA: RefreshSchema = 11, "Project", "Refresh Schema", "", [], "", "reload types", Some("icon://fret.refresh.svg");
    CMD_INSPECT_TOOLS: InspectTools = 64, "Project", "Tools: Inspect Cached Descriptors", "", [], "", "schema cache", Some("icon://nara.inspector");
    CMD_REFRESH_ASSETS: RefreshAssets = 12, "Project", "Refresh Assets", "", [], "", "rescan reload files", Some("icon://fret.refresh.svg");
    CMD_PLAY: Play = 13, "Project", "Play Scene", "", [], "", "run start runtime", Some("icon://fret.play.svg");
    CMD_PAUSE: Pause = 14, "Project", "Pause / Resume", "", [], "", "play continue", Some("icon://fret.pause.svg");
    CMD_STEP: Step = 15, "Project", "Step", "", [], "", "advance frame", None;
    CMD_STOP: Stop = 16, "Project", "Stop", "", [], "", "end play runtime", Some("icon://fret.stop.svg");
    CMD_KEEP_LIVE: KeepLive = 17, "Project", "Keep Live Changes", "", ["K"], "editor_keep_live_all", "apply runtime edits", Some("icon://fret.check.svg");
    CMD_REVIEW_PROPOSALS: ReviewProposals = 27, "Project", "Review AI Proposals…", "", [], "", "suggestions pending changes", Some("icon://fret.sparkles.svg");
    CMD_OPEN_PREFAB_STAGE: OpenPrefabStage = 55, "Edit", "Open Prefab Stage", "", [], "", "isolate instance", Some("icon://fret.prefab.svg");
    CMD_EDIT_BASE_PREFAB: EditBasePrefab = 56, "Edit", "Edit Base Prefab", "", [], "", "variant source", Some("icon://fret.prefab.svg");
    CMD_EXIT_PREFAB_STAGE: ExitPrefabStage = 57, "Edit", "Back to Parent Stage", "", [], "", "exit prefab return", Some("icon://fret.arrow_left.svg");
}
