use std::collections::BTreeMap;

use bevy_ecs::{change_detection::DetectChangesMut, entity::Entity, world::World};
use nara_asset::{
    AssetError, AssetHandleId, AssetProductRef, AssetServer, AssetSlotRevision, AssetStates,
    AssetVersion, Assets, LoadState, NpakEntryKind,
};

use super::{AnimationGraph, AnimationGraphError, AnimationGraphPlayer, EvalError, ResolvedGraph};
use crate::animation::PropertyAnimationClip;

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

pub(super) struct ClipRequest {
    mount: u64,
    version: AssetVersion,
    failure: Option<AssetError>,
}

pub(super) type ClipRequests = BTreeMap<AssetHandleId, ClipRequest>;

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
        return candidate.resolution.clone().map(Some).map_err(Into::into);
    }
    let graph = graph.clone();
    let mut server = world.resource_mut::<AssetServer>();
    let resolution = (|| {
        // Finish every kind and type check before claiming any handle or requesting any bytes.
        for &reference in graph.clip_dependencies() {
            validate_clip(&server, reference)?;
        }
        let clips = graph
            .clip_dependencies()
            .iter()
            .map(|&reference| {
                server
                    .reserve_product(reference)
                    .map_err(|source| LinkFailure { reference, source })
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ResolvedGraph {
            handle,
            revision: revision.clone(),
            graph,
            clips: clips.into(),
        })
    })();
    if let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) {
        let player = player.bypass_change_detection();
        player.clip_requests.retain(|&id, attempt| {
            attempt.failure.is_none()
                && (player.runtime.as_ref().is_some_and(|runtime| {
                    runtime.asset.clips.iter().any(|handle| handle.id() == id)
                }) || resolution
                    .as_ref()
                    .is_ok_and(|asset| asset.clips.iter().any(|handle| handle.id() == id)))
        });
        player.candidate = Some(Candidate {
            revision,
            mount,
            resolution: resolution.clone(),
        });
    }
    resolution.map(Some).map_err(Into::into)
}

pub(super) fn request_clips(
    world: &mut World,
    entity: Entity,
    graph: &ResolvedGraph,
) -> Result<(), EvalError> {
    if graph.clips.is_empty() {
        return Ok(());
    }
    let player = world
        .get::<AnimationGraphPlayer>(entity)
        .ok_or(EvalError::Pending)?;
    let assets = world.resource::<Assets<PropertyAnimationClip>>();
    let states = world.resource::<AssetStates>();
    let server = world.resource::<AssetServer>();
    let mount = server.runtime_source_generation();
    let mut resident = Vec::new();
    let mut requests = Vec::new();
    for (&handle, &reference) in graph.clips.iter().zip(graph.graph.clip_dependencies()) {
        let id = handle.id();
        if assets.get(handle).is_some() {
            if player.clip_requests.contains_key(&id) {
                resident.push(id);
            }
        } else if let Some(version) = states.missing_asset_load_version(id) {
            if let Some(attempt) = player.clip_requests.get(&id)
                && attempt.mount == mount
                && attempt.version == version
            {
                if let Some(source) = &attempt.failure {
                    return Err(LinkFailure {
                        reference,
                        source: source.clone(),
                    }
                    .into());
                }
            } else {
                requests.push((id, reference, version));
            }
        }
    }
    // Validate the entire batch again when an existing binding needs bytes from a new mount.
    let invalid = requests.iter().find_map(|&(id, reference, version)| {
        validate_clip(server, reference)
            .err()
            .map(|failure| (id, version, failure))
    });
    if let Some((id, version, failure)) = invalid {
        remember(
            world,
            entity,
            id,
            ClipRequest {
                mount,
                version,
                failure: Some(failure.source.clone()),
            },
        );
        return Err(failure.into());
    }
    for (id, reference, version) in requests {
        let request = world
            .resource_mut::<AssetServer>()
            .load_linked_product::<PropertyAnimationClip>(reference);
        let failure = request.err();
        remember(
            world,
            entity,
            id,
            ClipRequest {
                mount,
                version,
                failure: failure.clone(),
            },
        );
        if let Some(source) = failure {
            return Err(LinkFailure { reference, source }.into());
        }
    }
    if !resident.is_empty()
        && let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity)
    {
        let player = player.bypass_change_detection();
        for id in &resident {
            player.clip_requests.remove(id);
        }
    }
    Ok(())
}

fn remember(world: &mut World, entity: Entity, id: AssetHandleId, attempt: ClipRequest) {
    if let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) {
        player
            .bypass_change_detection()
            .clip_requests
            .insert(id, attempt);
    }
}

fn validate_clip(server: &AssetServer, reference: AssetProductRef) -> Result<(), LinkFailure> {
    server
        .validate_linked_product::<PropertyAnimationClip>(
            reference,
            NpakEntryKind::PropertyAnimation,
        )
        .map_err(|source| LinkFailure { reference, source })
}
