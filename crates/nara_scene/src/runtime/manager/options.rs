use super::*;
#[derive(Debug, Default, Clone, Copy)]
pub struct SceneSpawnOptions {
    /// Optional affine-composed offset for top-level scene roots.
    pub transform: Option<crate::spatial::Transform>,
    pub unknown_components: UnknownComponentPolicy,
    /// Preview hosts may lack loaders for products used only by game systems.
    pub skip_unregistered_dependencies: bool,
}

impl SceneSpawnOptions {
    #[must_use]
    pub const fn with_transform(mut self, transform: crate::spatial::Transform) -> Self {
        self.transform = Some(transform);
        self
    }

    #[must_use]
    pub const fn with_unknown_components(mut self, policy: UnknownComponentPolicy) -> Self {
        self.unknown_components = policy;
        self
    }

    #[must_use]
    pub const fn with_skip_unregistered_dependencies(mut self, skip: bool) -> Self {
        self.skip_unregistered_dependencies = skip;
        self
    }
}

/// Options for additive prefab-style scene instantiation without replacing the main scene.
#[derive(Debug, Default, Clone, Copy)]
pub struct SceneInstantiateOptions {
    /// Optional parent entity attached to every top-level root entity in the instantiated scene.
    pub parent: Option<Entity>,
    /// Optional affine-composed offset for top-level roots.
    pub transform: Option<crate::spatial::Transform>,
    pub unknown_components: UnknownComponentPolicy,
    pub skip_unregistered_dependencies: bool,
}

#[derive(Debug)]
pub struct SceneSpawnOutcome {
    pub instance: SceneInstanceId,
    pub skipped_components: Vec<SkippedComponent>,
    pub skipped_dependencies: Vec<(AssetProductRef, NpakEntryKind)>,
}
