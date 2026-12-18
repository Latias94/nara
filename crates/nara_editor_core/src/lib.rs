//! Headless authoring state for the Nara editor.

pub mod actions;
#[cfg(any(unix, windows))]
mod asset_files;
#[cfg(any(unix, windows))]
pub use asset_files::{
    AssetFileError, AssetImportDraft, AssetReferenceHit, AssetThumbnail, AssetThumbnailCache,
    ContainerCompression, ImageCompression, ImageFilter, ImageSettings, delete_project_asset,
    rename_project_asset, scan_asset_references,
};
mod collider;
pub use collider::{Collider2dShape, ColliderProduct};
mod document;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod editor_ipc;
pub mod extensions;
pub mod field_draft;
mod inspector;
mod models;
pub mod flipbook;
pub mod outliner;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod play;
#[cfg(any(unix, windows))]
mod project;
pub mod spatial_ai;
pub mod value_draft;
pub mod viewport;
pub mod viewport3d;
pub mod viewport_common;

#[cfg(any(unix, windows))]
pub use document::{
    AutosaveRecovery, CloseRequirements, SavePlan, WorkspaceSaveError, WorkspaceSaveSummary,
    detect_autosave_recovery,
};
pub use document::{
    DocumentRevision, DocumentStamp, DocumentWorkspace, EditorClipboard, EditorCommand,
    EditorDocument, EditorError, EditorGesture, EditorSession, EntityPreset,
    PairedHistoryBlockReason, PairedTransactionId, PrefabApplyPlan, PrefabFieldOverride,
    PrefabStageBreadcrumb, PrefabStageError, PrefabStageStack, PrefabVariantSummary,
    SceneChangeSet, UndoActionStatus, MAX_PREFAB_STAGE_DEPTH,
};
pub use extensions::{
    EditorAssetAction, EditorExtensionBundle, EditorExtensionCommand, EditorExtensionError,
    EditorExtensionId, EditorMenuExtension, EditorPanelDescriptor, EditorPanelDock,
    EditorValidationCommand,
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
