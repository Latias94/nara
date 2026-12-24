pub(crate) struct ActionDescriptor {
    pub(crate) command: Command,
    pub(crate) id: u64,
    pub(crate) group: &'static str,
    pub(crate) label: &'static str,
    pub(crate) tool: &'static str,
    pub(crate) shortcuts: &'static [&'static str],
    pub(crate) trigger: &'static str,
}

macro_rules! actions {
    ($($id:ident: $variant:ident = $number:literal, $group:literal, $label:literal, $tool:literal, $keys:expr, $trigger:literal;)*) => {
        #[derive(Clone,Copy)]
        pub enum Command { $($variant,)* }
        impl Command {
            pub const fn id(self) -> u64 {match self {$( Self::$variant => $number, )*}}
        }
        $(pub(crate) const $id: u64 = Command::$variant.id();)*
        pub(crate) const ACTIONS: &[ActionDescriptor] = &[$(ActionDescriptor { command:Command::$variant,id:$id, group:$group, label:$label, tool:$tool, shortcuts:&$keys, trigger:$trigger }),*];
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
