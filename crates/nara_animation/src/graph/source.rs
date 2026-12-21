use std::collections::BTreeMap;

use nara_asset::AssetProductRef;
use nara_core::{AssetId, Vec2};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment};
use serde::Deserialize;

use super::{
    AnimParameter, AnimationGraphError, AnimationNode, LayerMode,
    blend_space::sorted_points,
    definition::{GraphData, MAX_DEPTH, Node, Weight},
};
#[cfg(feature = "cook")]
use super::{CookedAnimationGraph, blend_space::BlendSpace2d};
use crate::PropertyAnimationClip;

pub use nara_asset::MAX_ANIMATION_GRAPH_SOURCE_BYTES;

#[derive(Deserialize, serde::Serialize)]
#[serde(rename = "AnimationGraph", deny_unknown_fields)]
pub(super) struct Document {
    #[serde(default)]
    pub(super) parameters: Vec<AnimParameter>,
    pub(super) root: AnimationNode<ClipReference>,
}

#[derive(Deserialize, serde::Serialize)]
pub(super) enum ClipReference {
    Asset(AssetId),
    Product(AssetProductRef),
}

impl From<ClipReference> for AssetProductRef {
    fn from(reference: ClipReference) -> Self {
        match reference {
            ClipReference::Asset(id) => Self::primary(id),
            ClipReference::Product(reference) => reference,
        }
    }
}

/// A validated `.animgraph.ron` document. States, aliases, and sample placements retain their
/// authored order. State and alias references are zero-based within their containing machine.
#[derive(Debug)]
pub struct AnimationGraphSource {
    pub(super) data: GraphData<AssetProductRef, Vec<Vec2>>,
    dependencies: Vec<AssetProductRef>,
}

/// A graph migration input that requires a source clip or an explicit scale-curve migration.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SpatialGraphMigrationError {
    #[error("additive layer node {layer_node}, clip node {clip_node}: missing source {clip:?}")]
    MissingClip {
        layer_node: usize,
        clip_node: usize,
        clip: AssetProductRef,
    },
    #[error(
        "additive layer node {layer_node}, clip node {clip_node}, track {track} ({path}) of {clip:?} uses legacy planar scale deltas"
    )]
    LegacyAdditiveScale {
        layer_node: usize,
        clip_node: usize,
        clip: AssetProductRef,
        track: usize,
        path: ComponentFieldPath,
    },
}

impl AnimationGraphSource {
    /// Parses a bounded RON tree. `clip` accepts `Asset("uuid")` for the primary product
    /// or `Product((source: "uuid", product: (kind: "subproduct", id: "uuid")))` for an exact link.
    /// Times in `crossfade_ns` are integer nanoseconds. Optional fields use RON `Some`/`None`.
    ///
    /// ```ron
    /// AnimationGraph(
    ///     parameters: [(name: "moving", default: Bool(false))],
    ///     root: StateMachine((
    ///         initial: 0,
    ///         states: [(name: "idle", on_enter: ["settled"], node: Clip((
    ///             clip: Asset("919617ea-c89c-4f83-9cce-b084de435a83"),
    ///             mode: Some(Loop),
    ///         )))],
    ///     )),
    /// )
    /// ```
    pub fn from_ron(source: &str) -> Result<Self, AnimationGraphError> {
        validate_source_size(source.len())?;
        // RON counts containers, variants and tuple fields independently of graph nodes.
        let document: Document = ron::Options::default()
            .with_recursion_limit(MAX_DEPTH * 12)
            .from_str(source)?;
        Self::compile(document)
    }

    pub(super) fn compile(document: Document) -> Result<Self, AnimationGraphError> {
        let data = GraphData::compile(
            document.root,
            document.parameters,
            AssetProductRef::from,
            |points| {
                sorted_points(&points).ok_or(AnimationGraphError::InvalidGraph(
                    "2D samples must be finite, nonempty and distinct",
                ))?;
                Ok(points)
            },
            Vec::len,
        )?;
        let mut dependencies: Vec<_> = data
            .nodes
            .iter()
            .filter_map(|entry| match &entry.kind {
                Node::Clip(clip) => Some(clip.clip),
                _ => None,
            })
            .collect();
        dependencies.sort_unstable();
        dependencies.dedup();
        Ok(Self { data, dependencies })
    }

    #[must_use]
    pub fn parameters(&self) -> &[AnimParameter] {
        &self.data.parameters
    }

    #[must_use]
    pub fn clip_dependencies(&self) -> &[AssetProductRef] {
        &self.dependencies
    }

    /// Checks original, unmigrated clips before rewriting any graph inputs. Affected scale
    /// curves need an explicit conversion from additive deltas to multiplicative ratios.
    /// Node indices are in compiled postorder. Track indices address the validated clip.
    pub fn validate_spatial_migration(
        &self,
        clips: &BTreeMap<AssetProductRef, PropertyAnimationClip>,
    ) -> Result<(), SpatialGraphMigrationError> {
        use SpatialGraphMigrationError::*;

        for (layer_node, node) in self.data.nodes.iter().enumerate() {
            let Node::Layer {
                layer,
                mask,
                mode: LayerMode::Additive,
                weight,
                ..
            } = &node.kind
            else {
                continue;
            };
            if matches!(weight, Weight::Constant(weight) if *weight == 0.0) {
                continue;
            }
            let start = self.data.nodes[*layer].start;
            for (offset, node) in self.data.nodes[start..=*layer].iter().enumerate() {
                let Node::Clip(link) = &node.kind else {
                    continue;
                };
                let clip_node = start + offset;
                let clip = link.clip;
                let source = clips.get(&clip).ok_or(MissingClip {
                    layer_node,
                    clip_node,
                    clip,
                })?;
                if let Some((track, data)) = source.tracks().iter().enumerate().find(|(_, track)| {
                    track.component.as_str() == "nara.Transform2d"
                        && matches!(track.path.segments().first(), Some(ComponentFieldPathSegment::Field(field)) if field == "scale")
                        && mask.as_ref().is_none_or(|mask| mask.weight(track.target_child) > 0.0)
                }) {
                    return Err(LegacyAdditiveScale { layer_node, clip_node, clip, track, path: data.path.clone() });
                }
            }
        }
        Ok(())
    }

    /// Bakes 2D topology once, preserving sample indices for the runtime.
    #[cfg(feature = "cook")]
    pub fn cook(self) -> Result<CookedAnimationGraph, AnimationGraphError> {
        let data = self.data.map(
            |clip| {
                self.dependencies
                    .binary_search(&clip)
                    .expect("collected clip dependency")
            },
            |points| {
                BlendSpace2d::bake(points).ok_or(AnimationGraphError::InvalidGraph(
                    "cannot triangulate 2D samples",
                ))
            },
        )?;
        Ok(CookedAnimationGraph {
            data,
            clip_dependencies: self.dependencies,
        })
    }
}

pub(super) fn validate_source_size(bytes: usize) -> Result<(), AnimationGraphError> {
    if bytes > MAX_ANIMATION_GRAPH_SOURCE_BYTES {
        return Err(AnimationGraphError::SourceTooLarge);
    }
    Ok(())
}
