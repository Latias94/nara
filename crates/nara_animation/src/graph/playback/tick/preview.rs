use super::*;
use crate::graph::{StateEditId, definition::Weight, preview::*};

/// Same preparation and property commit as a game tick. Divert all event queues before
/// commit, retaining the evaluator's sub-tick crossing times without emitting any messages.
pub(in crate::graph) fn preview_tick(
    world: &mut World,
    owner: Entity,
    scratch: &mut TickScratch,
    delta: Duration,
    ids: &BTreeMap<usize, StateEditId>,
    out: &mut AnimationGraphPreviewSnapshot,
    controller: &PreviewController,
) -> Result<(), AnimationGraphError> {
    scratch.preview_weights.get_or_insert_default().clear();
    let tick = prepare_tick(world, owner, scratch, delta).map_err(|e| match e {
        EvalError::Pending => AnimationGraphError::ReloadPending,
        EvalError::Failed(e) => e,
    })?;
    // Validate the controller's response before committing pose, events or player clocks.
    let motion = if delta.is_zero() {
        None
    } else {
        Some(out.motion.integrate(tick.motion, delta, controller)?)
    };
    let start = out.markers.len();
    while let Some(q) = scratch.events.pop() {
        out.markers.push(PreviewMarker {
            timestamp: out.playhead + q.order.0,
            name: q.event.marker_name,
            source: MarkerSource::Clip { time: q.event.time },
            dispatched_to_game: false,
        });
    }
    out.markers[start..].reverse();
    let states_start = out.markers.len();
    while let Some(q) = scratch.state_events.pop() {
        let source = match q.event.kind {
            AnimationStateEventKind::Enter => MarkerSource::Enter(q.event.state),
            AnimationStateEventKind::Exit => MarkerSource::Exit(q.event.state),
        };
        out.markers.push(PreviewMarker {
            timestamp: out.playhead + q.order.0,
            name: q.event.name,
            source,
            dispatched_to_game: false,
        });
    }
    out.markers[states_start..].reverse();
    out.markers[start..].sort_by_key(|m| m.timestamp);
    scratch.notify_state_events.clear();
    commit(world, owner, tick, scratch);
    let player = world
        .get::<AnimationGraphPlayer>(owner)
        .ok_or(AnimationGraphError::PoseCommitInterrupted)?;
    if let Some(error) = player.error() {
        return Err(error.clone());
    }
    let runtime = player
        .runtime
        .as_ref()
        .ok_or(AnimationGraphError::ReloadPending)?;
    let data = &runtime.asset.graph.0;
    out.parameters.clear();
    for p in &data.parameters {
        out.parameters
            .insert(p.name.clone(), player.parameter(&p.name));
    }
    out.states.clear();
    out.transitions.clear();
    out.samples.clear();
    let pending = &mut scratch.preview_stack;
    pending.clear();
    pending.push((data.root(), 1.0));
    let sources = &mut scratch.preview_sources;
    while let Some((slot, parent)) = pending.pop() {
        match &data.nodes[slot].kind {
            Node::Machine(machine) => {
                let NodeState::Machine(state) = &runtime.nodes[slot] else {
                    continue;
                };
                let progress = state.fade.progress();
                if !state.fade.duration.is_zero() {
                    out.transitions.push(ActiveTransition {
                        destination: ids[&machine.states[state.current].node],
                        progress,
                    });
                }
                sources.clear();
                sources.resize(machine.states.len(), 0.);
                for &(i, w) in &state.fade.sources {
                    sources[i] = w;
                }
                for (i, s) in machine.states.iter().enumerate() {
                    let current = i == state.current;
                    let from = sources[i];
                    let weight =
                        parent * (from * (1. - progress) + if current { progress } else { 0. });
                    if current || weight > 0. {
                        out.states.push(ActiveState {
                            id: ids[&s.node],
                            name: s.name.clone(),
                            weight,
                            current,
                        });
                        pending.push((s.node, weight));
                    }
                }
            }
            Node::Blend1D { children, .. } | Node::Blend2D { children, .. } => {
                if let Some(weights) = scratch
                    .preview_weights
                    .as_ref()
                    .and_then(|map| map.get(&slot))
                {
                    for &(child, weight) in weights {
                        if weight > 0.
                            && let Ok(sample) = children.binary_search(&child)
                        {
                            out.samples.push(SampleWeight {
                                node: slot,
                                sample,
                                weight,
                            });
                            pending.push((child, parent * weight));
                        }
                    }
                }
            }
            Node::Layer {
                base,
                layer,
                weight,
                mode,
                mask,
            } => {
                let w = match weight {
                    Weight::Constant(w) => *w,
                    Weight::Parameter(i) => match out.parameters[&data.parameters[*i].name] {
                        Some(AnimParam::Float(v)) => v.clamp(0., 1.),
                        _ => 0.,
                    },
                } as f64;
                let base_weight = if mask.is_none() && *mode == crate::graph::LayerMode::Override {
                    1. - w
                } else {
                    1.
                };
                pending.push((*base, parent * base_weight));
                if w > 0. {
                    pending.push((*layer, parent * w));
                }
            }
            Node::Clip(_) => {}
        }
    }
    if let Some(motion) = motion {
        out.motion = motion;
        out.trajectory.push(motion);
    }
    Ok(())
}
