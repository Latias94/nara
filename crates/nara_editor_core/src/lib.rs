//! Headless authoring state for the Nara editor.

pub mod actions;
mod document;
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub mod editor_ipc;
pub mod field_draft;
mod inspector;
mod models;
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

pub use document::DocumentWorkspace as PrefabApplyWorkspace;
#[cfg(any(unix, windows))]
pub use document::{CloseRequirements, SavePlan};
pub use document::{
    DocumentRevision, DocumentStamp, DocumentWorkspace, EditorCommand, EditorDocument, EditorError,
    EditorGesture, EditorSession, PairedHistoryBlockReason, PairedTransactionId, PrefabApplyPlan,
    PrefabFieldOverride,
};
pub use inspector::{
    AccessState, AggregateState, BaselineDiff, EditorRegistry, EditorRegistryError, EffectiveValue,
    InspectorAccessReason, InspectorComponent, InspectorField, InspectorFieldAddress,
    InspectorFieldSample, InspectorFieldState, InspectorModel, InspectorPatch,
    InspectorTargetState, InspectorValue, PersistentSource,
};
pub use models::{ConsoleModel, HierarchyModel, HierarchyRow, SelectionMode, SelectionState};
#[cfg(any(unix, windows))]
pub use project::{
    AssetBrowserModel, AssetEntry, AssetKind, AuthoredDocumentError, EditorProject,
    PrefabDependentError, ProjectError,
};
