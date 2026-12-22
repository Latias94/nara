use crate::animation_graph_preview::{
    AnimationGraphError as Error, EditableAnimationGraph, EditableNode, PreviewRig,
    PropertyAnimationClip,
};
use nara_core::EntityUuid;
use std::collections::BTreeSet;

/// Project authored aliases onto the single owner slot exposed by PreviewRig. Compute mask
/// weights from the original UUIDs before changing any preview tracks. Assets stay untouched.
pub fn bind_preview_owner(
    graph: &EditableAnimationGraph,
    rig: &mut PreviewRig,
    aliases: &BTreeSet<EntityUuid>,
) -> Result<EditableAnimationGraph, Error> {
    let mut graph = graph.clone();
    if aliases.is_empty() {
        return Ok(graph);
    }
    project_masks(&mut graph.root, rig, aliases)?;
    for clip in rig.clips.values_mut() {
        if !clip
            .tracks()
            .iter()
            .any(|t| t.target_child.is_some_and(|id| aliases.contains(&id)))
        {
            continue;
        }
        let mut tracks = clip.tracks().to_vec();
        for track in &mut tracks {
            if track.target_child.is_some_and(|id| aliases.contains(&id)) {
                track.target_child = None;
            }
        }
        *clip = PropertyAnimationClip::new(
            clip.duration(),
            clip.mode(),
            tracks,
            clip.markers().to_vec(),
        )
        .map_err(|e| Error::FailedGraph(e.to_string()))?;
    }
    Ok(graph)
}

type Targets = BTreeSet<Option<EntityUuid>>;
fn project_masks(
    node: &mut EditableNode,
    rig: &PreviewRig,
    aliases: &BTreeSet<EntityUuid>,
) -> Result<Targets, Error> {
    let mut targets = Targets::new();
    match node {
        EditableNode::Clip(node) => {
            let clip = rig
                .clips
                .get(&node.clip)
                .ok_or(Error::InvalidGraph("missing preview clip"))?;
            targets.extend(clip.tracks().iter().map(|t| t.target_child));
        }
        EditableNode::Blend1D { samples, .. } => {
            for (_, child) in samples {
                targets.extend(project_masks(child, rig, aliases)?);
            }
        }
        EditableNode::Blend2D { samples, .. } => {
            for (_, child) in samples {
                targets.extend(project_masks(child, rig, aliases)?);
            }
        }
        EditableNode::StateMachine(m) => {
            for state in &mut m.states {
                targets.extend(project_masks(&mut state.node, rig, aliases)?);
            }
        }
        EditableNode::AddLayer {
            base, layer, mask, ..
        } => {
            targets = project_masks(layer, rig, aliases)?;
            if let Some(mask) = mask
                && let Some(&alias) = targets.iter().flatten().find(|id| aliases.contains(id))
            {
                let weight = mask.weight(Some(alias));
                if targets.iter().any(|&id| {
                    id.is_none_or(|id| aliases.contains(&id)) && mask.weight(id) != weight
                }) {
                    return Err(Error::InvalidGraph(
                        "one preview owner cannot represent different mask weights within one layer",
                    ));
                }
                // BoneMask exposes fractional owner weights only through its source codec.
                let mut projected: nara_animation::graph::BoneMask =
                    ron::from_str(&format!("(owner:{weight:?})"))
                        .map_err(|e| Error::FailedGraph(e.to_string()))?;
                for &id in targets.iter().flatten() {
                    let weight = mask.weight(Some(id));
                    if weight != 0. {
                        projected = projected.with_joint_weight(id, weight)?;
                    }
                }
                *mask = projected;
            }
            targets.extend(project_masks(base, rig, aliases)?);
        }
    }
    Ok(targets)
}
