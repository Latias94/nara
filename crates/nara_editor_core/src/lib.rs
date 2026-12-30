//! Headless authoring state for the Nara editor.

#![cfg_attr(not(test), forbid(unsafe_code))]
#![cfg_attr(test, deny(unsafe_code))]

pub mod actions;
pub mod animation_graph_preview;
pub mod animation_timeline;
#[cfg(any(unix, windows))]
mod asset_baseline;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod editor_ipc;
pub mod flipbook;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod play;
pub mod spatial_ai;
pub mod viewport;
pub mod viewport3d;
pub mod viewport_common;

/// Logical view ID for headless consumers. A renderer can supply its own exact ID type instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RenderViewId(pub u64);

mod preview_owner;
pub use preview_owner::bind_preview_owner;
pub mod jobs;
pub use animation_timeline::{
    AnimationKeySummary, AnimationMarkerSummary, AnimationTimelineCommand, AnimationTimelineError,
    AnimationTimelineSession, AnimationTrackSummary, ns_to_tick, tick_to_ns,
};
pub use jobs::{
    CancellationFlag, EditorJobScheduler, JobLane, JobProgressSnapshot, JobStatusItem, JobSubmitter,
};
#[cfg(any(unix, windows))]
mod asset_files;
#[cfg(any(unix, windows))]
pub use asset_files::{
    AssetFileError, AssetImportDraft, AssetReferenceHit, AssetThumbnail, AssetThumbnailCache,
    AssetThumbnailEntry, AssetThumbnailRequest, ContainerCompression, ImageColorUsage,
    ImageCompression, ImageFilter, ImageSettings, TrashedAsset, delete_project_asset,
    rename_project_asset, restore_trashed_asset, scan_asset_references, trashed_assets,
};
mod collider;
pub use collider::{Collider2dShape, ColliderProduct};
mod document;
mod extension_host;
pub use extension_host::*;
pub mod extensions;
pub mod field_draft;
mod inspector;
mod inspector_extensions;
pub use inspector_extensions::*;
pub mod level_tools;
mod models;
pub mod outliner;
pub mod profiler;
pub use profiler::{
    GpuPassTimingSample, ProfilerBar, ProfilerFrameSample, ProfilerHistory, ProfilerSeverity,
    ProfilerSource, ProfilerSummary,
};
#[cfg(any(unix, windows))]
mod project;
mod tools;
pub use tools::{EditorTool, TileBrushMode, ToolActionOutcome, ToolMode};
pub mod value_draft;

#[cfg(any(unix, windows))]
pub use document::lock::DocumentLock;
#[cfg(any(unix, windows))]
pub use document::{
    AutosaveRecovery, AutosaveSnapshot, CloseRequirements, SavePlan, SaveRecoveryReport,
    WorkspaceSaveError, WorkspaceSaveSummary, detect_autosave_recovery,
    recover_pending_save_journals,
};
pub use document::{
    DocumentRevision, DocumentStamp, DocumentWorkspace, DocumentWorkspaceChange,
    DocumentWorkspaceEdit, DocumentWorkspaceObserver, EditorClipboard, EditorCommand,
    EditorDocument, EditorError, EditorGesture, EditorSession, EntityPreset, GizmoLease,
    GizmoLeaseInfo, MAX_PREFAB_STAGE_DEPTH, PairedHistoryBlockReason, PairedTransactionId,
    PrefabApplyPlan, PrefabFieldOverride, PrefabLayerTarget, PrefabStageBreadcrumb,
    PrefabStageError, PrefabStageStack, PrefabVariantSummary, SceneChangeSet, UndoActionStatus,
    check_editable_field, contains_compact_assets,
};
pub use extensions::{
    CachedToolDescriptorSummary, EditorAssetAction, EditorExtensionBundle, EditorExtensionError,
    EditorExtensionId, EditorMenuExtension, EditorPanelDescriptor, EditorPanelDock,
    EditorValidationCommand, ExtensionCatalog, ProjectToolStatusSnapshot, ToolHealth,
};
pub use flipbook::{
    FlipbookCommand, FlipbookEditorError, FlipbookEditorSession, FlipbookFrameTiming,
};
pub use inspector::{
    AccessState, AggregateState, BaselineDiff, CookDiagnostic, EditorRegistry, EditorRegistryError,
    EffectiveValue, InspectorAccessReason, InspectorComponent, InspectorField,
    InspectorFieldAddress, InspectorFieldSample, InspectorFieldState, InspectorModel,
    InspectorPatch, InspectorTargetState, InspectorValue, PersistentSource,
};
pub use models::{ConsoleModel, HierarchyModel, HierarchyRow, SelectionMode, SelectionState};
#[cfg(any(unix, windows))]
pub use project::{
    AssetBrowserModel, AssetEntry, AssetKind, AuthoredDocumentError, EditorProject, ModelProducts,
    ModelRequirement, PrefabDependentError, ProjectError,
};
