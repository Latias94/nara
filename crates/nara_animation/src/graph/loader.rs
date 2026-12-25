use std::{convert::Infallible, sync::Arc};

use nara_app::{App, PluginError};
use nara_asset::{
    AssetAppExt, AssetError, AssetLoadContext, AssetLoader, AssetProductRef, AssetServer, Handle,
    NpakEntryKind, RuntimeAssetMode,
};

use super::{
    AnimParameter, AnimationGraphError, AnimationNode, CookedAnimationGraph, SyncGroupBinding,
    SyncGroupRole,
    blend_space::BlendSpace2d,
    definition::{GraphData, MAX_NAME_BYTES, Node},
};
use crate::PropertyAnimationClip;

/// Clip reference accepted by [`AnimationGraph::new_skeletal`], supporting both `NPAN` property
/// clips and compressed `prepose` `PCLIP` skeletal clips inside the same graph.
#[cfg(feature = "skeletal-3d")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GraphClipHandle {
    Property(Handle<PropertyAnimationClip>),
    Skeletal(Handle<crate::SkeletalClipAsset>),
}

#[cfg(feature = "skeletal-3d")]
impl From<Handle<PropertyAnimationClip>> for GraphClipHandle {
    fn from(handle: Handle<PropertyAnimationClip>) -> Self {
        Self::Property(handle)
    }
}

#[cfg(feature = "skeletal-3d")]
impl From<Handle<crate::SkeletalClipAsset>> for GraphClipHandle {
    fn from(handle: Handle<crate::SkeletalClipAsset>) -> Self {
        Self::Skeletal(handle)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum ClipLink {
    Direct(Handle<PropertyAnimationClip>),
    Dependency(usize),
    #[cfg(feature = "skeletal-3d")]
    Skeletal(Handle<crate::SkeletalClipAsset>),
}

pub(super) type RuntimeGraph = GraphData<ClipLink, BlendSpace2d>;
pub(super) type RuntimeNode = Node<ClipLink, BlendSpace2d>;

/// A validated, shareable graph, loaded through `AssetServer` or built in Rust.
#[derive(Clone, Debug)]
pub struct AnimationGraph(
    pub(super) Arc<RuntimeGraph>,
    pub(super) Arc<[AssetProductRef]>,
);

impl AnimationGraph {
    /// Builds a graph with at most 1,024 nodes and 32 nested levels.
    pub fn new(
        root: AnimationNode,
        parameters: impl IntoIterator<Item = AnimParameter>,
    ) -> Result<Self, AnimationGraphError> {
        let graph = GraphData::compile(
            root,
            parameters.into_iter().collect(),
            ClipLink::Direct,
            |points| {
                BlendSpace2d::new(points).ok_or(AnimationGraphError::InvalidGraph(
                    "2D samples must be finite, nonempty and distinct",
                ))
            },
            |space| space.points.len(),
        )?;
        Ok(Self(Arc::new(graph), Arc::new([])))
    }

    /// Builds a graph whose clip leaves may reference either `NPAN` [`PropertyAnimationClip`]s
    /// or compressed `prepose` [`crate::SkeletalClipAsset`]s (`PCLIP`).
    #[cfg(feature = "skeletal-3d")]
    pub fn new_skeletal(
        root: AnimationNode<GraphClipHandle>,
        parameters: impl IntoIterator<Item = AnimParameter>,
    ) -> Result<Self, AnimationGraphError> {
        let graph = GraphData::compile(
            root,
            parameters.into_iter().collect(),
            |handle| match handle {
                GraphClipHandle::Property(clip) => ClipLink::Direct(clip),
                GraphClipHandle::Skeletal(clip) => ClipLink::Skeletal(clip),
            },
            |points| {
                BlendSpace2d::new(points).ok_or(AnimationGraphError::InvalidGraph(
                    "2D samples must be finite, nonempty and distinct",
                ))
            },
            |space| space.points.len(),
        )?;
        Ok(Self(Arc::new(graph), Arc::new([])))
    }

    /// Binds the root blend or clip node (unwrapping outer layers) to a named phase-aligned sync group.
    pub fn with_root_sync_group(
        self,
        group: impl Into<String>,
        role: SyncGroupRole,
    ) -> Result<Self, AnimationGraphError> {
        let slot = self.0.base_slot_public(self.0.root());
        self.with_node_sync_group(slot, group, role)
    }

    /// Binds a state's blend or clip node inside the addressed state machine to a named sync group.
    pub fn with_state_sync_group(
        self,
        machine_path: &[&str],
        state: &str,
        group: impl Into<String>,
        role: SyncGroupRole,
    ) -> Result<Self, AnimationGraphError> {
        let slot = self
            .0
            .state_clock_slot(machine_path.iter().copied(), state)?;
        self.with_node_sync_group(slot, group, role)
    }

    /// Binds a compiled postorder node slot (`Blend1D`, `Blend2D`, or `Clip`) to a named sync group.
    pub fn with_node_sync_group(
        mut self,
        slot: usize,
        group: impl Into<String>,
        role: SyncGroupRole,
    ) -> Result<Self, AnimationGraphError> {
        let group = group.into();
        if group.is_empty() || group.len() > MAX_NAME_BYTES {
            return Err(AnimationGraphError::InvalidSyncGroup(
                "sync group name must be nonempty and bounded",
            ));
        }
        let Some(entry) = self.0.nodes.get(slot) else {
            return Err(AnimationGraphError::InvalidSyncGroup("invalid node slot"));
        };
        if !matches!(
            entry.kind,
            Node::Blend1D { .. } | Node::Blend2D { .. } | Node::Clip(_)
        ) {
            return Err(AnimationGraphError::InvalidSyncGroup(
                "sync groups require a clip or blend space node",
            ));
        }
        Arc::make_mut(&mut self.0)
            .sync_groups
            .insert(slot, SyncGroupBinding::new(group, role));
        Ok(self)
    }

    /// Decodes a cooked graph. The player requests its exact clip products from the mounted
    /// asset source before evaluating the graph.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, AnimationGraphError> {
        CookedAnimationGraph::from_cooked(bytes).map(Self::from)
    }

    #[must_use]
    pub fn parameters(&self) -> &[AnimParameter] {
        &self.0.parameters
    }

    #[must_use]
    pub fn clip_dependencies(&self) -> &[AssetProductRef] {
        &self.1
    }
}

impl From<CookedAnimationGraph> for AnimationGraph {
    fn from(graph: CookedAnimationGraph) -> Self {
        let data = graph
            .data
            .map(ClipLink::Dependency, Ok::<_, Infallible>)
            .unwrap();
        Self(Arc::new(data), graph.clip_dependencies.into())
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AnimationGraphAssetLoader;

impl AnimationGraphAssetLoader {
    /// Installs the default loader when the app has no loader for animation graphs.
    pub fn register(app: &mut App) -> Result<&mut App, PluginError> {
        if app
            .world()
            .get_resource::<AssetServer>()
            .is_some_and(|server| server.loader_registry().contains::<AnimationGraph>())
        {
            return Ok(app);
        }
        app.register_asset_loader(Self)
    }
}

impl AssetLoader for AnimationGraphAssetLoader {
    type Asset = AnimationGraph;
    type Error = AnimationGraphLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::AnimationGraph)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        let graph = match context.mode() {
            RuntimeAssetMode::Cooked => AnimationGraph::from_cooked(bytes)?,
            #[cfg(feature = "cook")]
            RuntimeAssetMode::Source => {
                super::source::validate_source_size(bytes.len())?;
                let source = super::AnimationGraphSource::from_ron(std::str::from_utf8(bytes)?)?;
                AnimationGraph::from_cooked(&source.cook()?.encode_cooked()?)?
            }
            #[cfg(not(feature = "cook"))]
            RuntimeAssetMode::Source => return Err(AnimationGraphLoaderError::SourceDisabled),
        };
        for &clip in graph.clip_dependencies() {
            if clip == context.reference() {
                return Err(AnimationGraphLoaderError::SelfDependency);
            }
            context.depend_on_product(clip, NpakEntryKind::PropertyAnimation)?;
        }
        Ok(graph)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum AnimationGraphLoaderError {
    #[cfg(not(feature = "cook"))]
    #[error("loading source animation graphs requires the 'cook' feature")]
    SourceDisabled,
    #[cfg(feature = "cook")]
    #[error("animation graph source is not UTF-8")]
    SourceUtf8(#[from] std::str::Utf8Error),
    #[error("an animation graph cannot link to itself as a clip")]
    SelfDependency,
    #[error(transparent)]
    Graph(#[from] AnimationGraphError),
    #[error(transparent)]
    Dependency(#[from] AssetError),
}
