use nara_asset::{
    AssetError, AssetProductRef, AssetResolver, AssetServer, AssetSlotRevision, AssetStates,
    Assets, LoadState, NpakEntryKind,
};
use nara_ecs::{DetectChangesMut, Entity, World};

use super::{AnimationGraph, AnimationGraphError, AnimationGraphPlayer, EvalError, ResolvedGraph};
use crate::PropertyAnimationClip;

#[derive(Clone)]
pub(super) struct Candidate {
    revision: AssetSlotRevision,
    mount: u64,
    resolution: Result<ResolvedGraph, LinkFailure>,
}

#[derive(Clone)]
struct LinkFailure {
    reference: AssetProductRef,
    source: AssetError,
}

impl From<LinkFailure> for EvalError {
    fn from(LinkFailure { reference, source }: LinkFailure) -> Self {
        AnimationGraphError::ClipDependency { reference, source }.into()
    }
}

pub(super) fn resolve_graph(
    world: &mut World,
    entity: Entity,
) -> Result<Option<ResolvedGraph>, EvalError> {
    let player = world
        .get::<AnimationGraphPlayer>(entity)
        .ok_or(EvalError::Pending)?;
    let handle = player.graph;
    let assets = world.resource::<Assets<AnimationGraph>>();
    let revision = assets.slot_revision(handle);
    let states = world.resource::<AssetStates>();
    let graph = assets.get(handle);
    if let Some(state) = states.state(handle.id())
        && let LoadState::Failed { message } = state.load_state()
        && (graph.is_none() || states.published_slot_revision(handle.id()) == Some(&revision))
    {
        return Err(AnimationGraphError::FailedGraph(message.clone()).into());
    }
    let graph = graph.ok_or(EvalError::Pending)?;
    if player
        .runtime
        .as_ref()
        .is_some_and(|runtime| runtime.asset.handle == handle && runtime.asset.revision == revision)
    {
        return Ok(None);
    }
    let mount = world.resource::<AssetServer>().runtime_source_generation();
    if let Some(candidate) = &player.candidate
        && candidate.revision == revision
        && candidate.mount == mount
    {
        let asset = candidate.resolution.clone()?;
        request_clips(world, &asset)?;
        return Ok(Some(asset));
    }
    let graph = graph.clone();
    let resolution = request_links(world, &graph, true).map(|clips| ResolvedGraph {
        handle,
        revision: revision.clone(),
        graph,
        resident_clips: if all_resident(world, &clips) {
            clip_stamp(world)
        } else {
            None
        },
        clips: clips.into(),
    });
    if let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) {
        let player = player.bypass_change_detection();
        player.candidate = Some(Candidate {
            revision,
            mount,
            resolution: resolution.clone(),
        });
    }
    resolution.map(Some).map_err(Into::into)
}

pub(super) fn request_clips(world: &mut World, graph: &ResolvedGraph) -> Result<(), EvalError> {
    request_links(world, &graph.graph, false)
        .map(drop)
        .map_err(Into::into)
}

fn request_links(
    world: &mut World,
    graph: &AnimationGraph,
    validate_all: bool,
) -> Result<Vec<nara_asset::Handle<PropertyAnimationClip>>, LinkFailure> {
    AssetResolver::<PropertyAnimationClip>::request_linked_batch(
        world,
        graph.clip_dependencies(),
        NpakEntryKind::PropertyAnimation,
        validate_all,
    )
    .map_err(|(reference, source)| LinkFailure { reference, source })
}

// A missing clip must continue through the loader's retry and deferred-residency checks.
pub(super) fn all_resident(
    world: &World,
    clips: &[nara_asset::Handle<PropertyAnimationClip>],
) -> bool {
    world
        .get_resource::<Assets<PropertyAnimationClip>>()
        .is_some_and(|assets| clips.iter().all(|handle| assets.contains_id(handle.id())))
}

pub(super) fn clip_stamp(world: &World) -> Option<(u64, AssetSlotRevision)> {
    Some((
        world
            .get_resource::<AssetServer>()?
            .runtime_source_generation(),
        world
            .get_resource::<Assets<PropertyAnimationClip>>()?
            .store_revision(),
    ))
}
