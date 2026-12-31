use super::*;
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneLoadState {
    LoadingScene,
    LoadingDependencies {
        loaded: usize,
        total: usize,
    },
    /// Incrementally decoding columns and filtering suppressed rows off-world inside owned
    /// `PreparedScene<'static>` without spawning any ECS entities.
    Preparing {
        decoded_columns: usize,
        total_columns: usize,
        decoded_rows: usize,
        total_rows: usize,
    },
    /// Off-world preparation and validation finished; waiting for [`SceneActivationGate`]
    /// acknowledgements before atomic publish.
    PendingPublish,
    Ready,
    /// Detached from active partition indexes; awaiting retirement gate ack and bounded despawn.
    Retiring {
        remaining: usize,
        total: usize,
    },
    /// All entities finished despawning and leases have been released.
    Unloaded,
    Failed(String),
}

impl SceneLoadState {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    #[must_use]
    pub const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    #[must_use]
    pub const fn is_preparing(&self) -> bool {
        matches!(self, Self::Preparing { .. })
    }

    #[must_use]
    pub const fn is_pending_publish(&self) -> bool {
        matches!(self, Self::PendingPublish)
    }

    #[must_use]
    pub const fn is_retiring(&self) -> bool {
        matches!(self, Self::Retiring { .. })
    }

    #[must_use]
    pub const fn is_unloaded(&self) -> bool {
        matches!(self, Self::Unloaded)
    }

    /// Fraction of the scene and its required dependencies that have loaded.
    #[must_use]
    pub fn fraction(&self) -> f32 {
        match *self {
            Self::LoadingScene | Self::Retiring { .. } | Self::Unloaded | Self::Failed(_) => 0.0,
            Self::LoadingDependencies { loaded, total } => dependency_fraction(loaded, total),
            Self::Preparing {
                decoded_rows,
                total_rows,
                ..
            } => {
                if total_rows == 0 {
                    1.0
                } else {
                    (decoded_rows.min(total_rows) as f64 / total_rows as f64) as f32
                }
            }
            Self::PendingPublish | Self::Ready => 1.0,
        }
    }
}

/// Identifies one preload request before it is consumed by an activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScenePreloadId(pub(super) u64);

/// Asset preparation progress reported after each scene update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SceneLoadProgress {
    LoadingScene,
    LoadingDependencies {
        loaded: usize,
        total: usize,
    },
    /// The scene and its dependencies are resident. Activation still validates native components.
    Ready,
    /// The asset mount, scene, or a prepared dependency changed.
    Stale,
    Failed(String),
}

impl SceneLoadProgress {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    /// Reports a load error. An invalidated preload has the separate `Stale` state.
    #[must_use]
    pub const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed(_))
    }

    /// Fraction of the scene and its required dependencies that have loaded.
    #[must_use]
    pub fn fraction(&self) -> f32 {
        match *self {
            Self::LoadingScene | Self::Stale | Self::Failed(_) => 0.0,
            Self::LoadingDependencies { loaded, total } => dependency_fraction(loaded, total),
            Self::Ready => 1.0,
        }
    }
}

fn dependency_fraction(loaded: usize, total: usize) -> f32 {
    ((loaded.min(total) as f64 + 1.0) / (total as f64 + 1.0)) as f32
}

#[derive(Message, Debug, Clone, PartialEq, Eq)]
pub enum SceneEvent {
    Ready {
        instance: SceneInstanceId,
        scene_id: AssetId,
    },
    Unloaded {
        instance: SceneInstanceId,
        scene_id: AssetId,
    },
    Failed {
        instance: SceneInstanceId,
        scene_id: AssetId,
        message: String,
    },
}

#[derive(Debug, Error)]
pub enum SceneError {
    #[error("scene root {entity} has a non-finite or sheared transform offset")]
    InvalidTransformOffset { entity: EntityUuid },
    #[error("invalid prefab root override: {0}")]
    InvalidPrefabOverride(&'static str),
    #[error("install ScenePlugin before loading scenes")]
    MissingPlugin,
    #[error("mount a runtime asset source before loading a scene by path")]
    MissingAssetSource,
    #[error(transparent)]
    InvalidPath(#[from] AssetPathError),
    #[error("scene path '{0}' is not in the mounted asset index")]
    UnknownPath(AssetPath),
    #[error(
        "scene path '{0}' cannot be resolved because the mounted asset source has no path index; load scenes by UUID on segmented or pathless mounts"
    )]
    PathLookupUnsupported(AssetPath),
    #[error(transparent)]
    Asset(#[from] AssetLoadError),
    #[error(transparent)]
    ManagedAsset(Box<nara_asset::AssetRequestError>),
    #[error("dependency {reference} failed: {source}")]
    DependencyLoad {
        reference: AssetProductRef,
        source: std::sync::Arc<AssetLoadError>,
    },
    #[error(transparent)]
    Request(#[from] AssetError),
    #[error(transparent)]
    Source(#[from] SceneAssetError),
    #[error(transparent)]
    Cooked(#[from] CookedSceneError),
    #[error(transparent)]
    App(#[from] nara_app::PluginError),
    #[error(transparent)]
    Registration(#[from] nara_reflect::SchemaRegistrationError),
    #[error("scene asset or dependency '{reference}' failed: {message}")]
    LoadFailed {
        reference: AssetProductRef,
        message: String,
    },
    #[error("scene '{scene_id}' dependency '{reference}' is no longer resident")]
    DependencyNotResident {
        scene_id: AssetId,
        reference: AssetProductRef,
    },
    #[error("scene '{scene_id}' dependency '{reference}' changed during preparation")]
    DependencyChanged {
        scene_id: AssetId,
        reference: AssetProductRef,
    },
    #[error("dependency '{reference}' has conflicting expected kinds {first:?} and {second:?}")]
    ConflictingDependencyKinds {
        reference: AssetProductRef,
        first: NpakEntryKind,
        second: NpakEntryKind,
    },
    #[error(
        "scene '{scene_id}' entity {entity} {component}.{field} refers to '{reference}' of kind {actual:?}, expected {expected:?}"
    )]
    AssetKindMismatch {
        scene_id: AssetId,
        entity: EntityUuid,
        component: &'static str,
        field: &'static str,
        reference: Box<AssetProductRef>,
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    #[error("scene '{scene_id}' failed dependency validation: {message}")]
    DependencyValidationFailed { scene_id: AssetId, message: String },
    #[error("scene '{scene_id}' failed application validation: {message}")]
    ValidationFailed { scene_id: AssetId, message: String },
    #[error("parent entity {parent:?} of scene or prefab '{scene_id}' does not exist")]
    MissingParent { scene_id: AssetId, parent: Entity },
    #[error(
        "parent entity {parent:?} of scene or prefab '{scene_id}' belongs to a retiring hierarchy"
    )]
    RetiringParent { scene_id: AssetId, parent: Entity },
    #[error("prefab would reuse the UUID of a live entity: {0}")]
    PrefabUuidInUse(EntityUuid),
    #[error("scene '{scene_id}' was cancelled during activation")]
    ActivationCancelled { scene_id: AssetId },
    #[error("scene preload {preload:?} is unknown, cancelled, or already consumed")]
    UnknownPreload { preload: ScenePreloadId },
    #[error("scene preload {preload:?} is still loading")]
    PreloadNotReady { preload: ScenePreloadId },
    #[error("preload for scene '{scene_id}' is stale")]
    PreloadStale { scene_id: AssetId },
    #[error("preload for scene '{scene_id}' failed: {message}")]
    PreloadFailed { scene_id: AssetId, message: String },
    #[error("a scene transition is already in progress")]
    TransitionInProgress,
    #[error(transparent)]
    PartitionLedger(#[from] crate::partition::PartitionLedgerError),
    #[error("migration target scene instance {instance:?} is not Ready or is retiring")]
    InvalidMigrationTarget { instance: SceneInstanceId },
    #[error("migration source entity {entity:?} does not exist or is retiring")]
    MigrationSourceMissing { entity: Entity },
    #[error("migrating entity UUID {uuid} conflicts with an existing entity in {target:?}")]
    MigrationUuidConflict {
        uuid: EntityUuid,
        target: SceneInstanceId,
    },
    #[error("failed to preserve transform/origin domain during migration: {0}")]
    Reparent(#[from] crate::ReparentError),
}
