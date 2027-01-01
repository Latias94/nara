use baozi::scene::{
    AnimationChannel, AnimationClip, AnimationExtrapolation, AnimationInterpolation,
    AnimationTarget, AnimationValues, EulerOrder, MeshInstanceId, NodeId,
};
use nara_animation::{
    Easing, KeyframeValue, MAX_PROPERTY_ANIMATION_KEYFRAMES, MAX_PROPERTY_ANIMATION_TRACKS,
    PropertyAnimationClip, PropertyAnimationClipError, PropertyKeyframe, PropertyMarker,
    PropertyPlaybackMode, PropertyTrack,
};
use nara_asset::{ImportError, model::ModelNode};
use nara_core::{EntityUuid, Quat, Vec3, Vec4};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId, Schema};
use nara_scene::spatial::{MorphWeights3d, Transform};
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
enum AnimationError {
    #[error("animation target {0} has no Nara property binding")]
    UnsupportedTarget(&'static str),
    #[error("animation channel on node {node} still uses unbaked Euler rotation ({order:?})")]
    UnbakedEulerRotation { node: NodeId, order: EulerOrder },
    #[error("animation channel still uses unlowered Bezier interpolation")]
    UnloweredBezier,
    #[error("animation interpolation {0:?} is unsupported")]
    Interpolation(AnimationInterpolation),
    #[error("animation extrapolation {0:?} is unsupported outside the keyed range")]
    Extrapolation(AnimationExtrapolation),
    #[error("animation target node {0} does not belong to the imported model")]
    MissingNode(NodeId),
    #[error("animation target mesh instance {0} has no cooked model node")]
    MissingInstance(MeshInstanceId),
    #[error("animation channel samples do not match the target or key count")]
    InvalidSamples,
    #[error("animation keyframe rotation must be non-zero and finite")]
    InvalidRotation,
    #[error(
        "animation {field} keyframe {index} rounds to the same nanosecond as the previous keyframe"
    )]
    TimestampCollision { field: &'static str, index: usize },
}

pub(super) fn encode_clip(
    clip: &AnimationClip,
    nodes: &[ModelNode],
    node_to_model: &[u32],
    instance_nodes: &[usize],
) -> Result<PropertyAnimationClip, ImportError> {
    let duration = time(clip.duration)?.max(Duration::from_nanos(1));
    let mut tracks = Vec::new();
    let mut keyframe_count = 0_usize;
    for channel in &clip.channels {
        if let AnimationTarget::NodeEulerRotation { node, order } = channel.target {
            return Err(ImportError::adapter(AnimationError::UnbakedEulerRotation {
                node,
                order,
            }));
        }
        let width = match &channel.values {
            AnimationValues::MorphWeights { target_count, .. } => *target_count,
            _ => 1,
        };
        keyframe_count =
            keyframe_count.saturating_add(channel.timestamps.len().saturating_mul(width));
        // Bound scalar expansion before allocating the tracks validated by the NPAN codec.
        for (what, actual, maximum) in [
            (
                "tracks",
                tracks.len().saturating_add(width),
                MAX_PROPERTY_ANIMATION_TRACKS,
            ),
            (
                "clip keyframes",
                keyframe_count,
                MAX_PROPERTY_ANIMATION_KEYFRAMES,
            ),
        ] {
            if actual > maximum {
                return Err(ImportError::adapter(PropertyAnimationClipError::Limit {
                    what,
                    actual,
                    maximum,
                }));
            }
        }
        let timing = ChannelTiming::new(channel, clip.duration)?;
        append_tracks(
            channel,
            &timing,
            nodes,
            node_to_model,
            instance_nodes,
            &mut tracks,
        )?;
    }
    let mut markers = Vec::with_capacity(clip.markers.len());
    for marker in &clip.markers {
        markers.push(PropertyMarker {
            time: time(marker.time)?,
            name: marker.name.clone(),
        });
    }
    // PropertyMarker keeps only (Duration, name), so deduplicate after nanosecond quantization
    // to avoid DuplicateMarker on range/metadata variants or sub-nanosecond collisions.
    markers.sort();
    markers.dedup();
    PropertyAnimationClip::new(duration, PropertyPlaybackMode::Once, tracks, markers)
        .map_err(ImportError::adapter)
}

fn append_tracks(
    channel: &AnimationChannel,
    timing: &ChannelTiming,
    nodes: &[ModelNode],
    node_to_model: &[u32],
    instance_nodes: &[usize],
    tracks: &mut Vec<PropertyTrack>,
) -> Result<(), ImportError> {
    use AnimationTarget::{
        MeshInstanceMorphWeights, NodeEulerRotation, NodeRotation, NodeScale, NodeTranslation,
        Pointer, SparseMorphWeight,
    };

    match (&channel.target, &channel.values) {
        (target @ (NodeTranslation(node) | NodeScale(node)), AnimationValues::Vec3(values)) => {
            let field = match target {
                NodeTranslation(_) => "translation",
                _ => "scale",
            };
            timing.check_samples(1, values.len())?;
            tracks.push(timing.track(
                node_target(nodes, node_to_model, *node)?,
                TrackField::Transform(field),
                |sample, _| Ok(KeyframeValue::Vec3(Vec3::from_array(values[sample]))),
            )?);
        }
        (NodeRotation(node), AnimationValues::Quat(values)) => {
            timing.check_samples(1, values.len())?;
            tracks.push(timing.track(
                node_target(nodes, node_to_model, *node)?,
                TrackField::Transform("rotation"),
                |sample, derivative| {
                    let value = values[sample];
                    if derivative {
                        Ok(KeyframeValue::Vec4(Vec4::from_array(value)))
                    } else {
                        Ok(KeyframeValue::Quat(normalize_rotation(value)?))
                    }
                },
            )?);
        }
        (
            MeshInstanceMorphWeights(instance),
            AnimationValues::MorphWeights {
                target_count,
                values,
            },
        ) => {
            let target = instance_target(nodes, instance_nodes, *instance)?;
            timing.check_samples(*target_count, values.len())?;
            let width = u32::try_from(*target_count).map_err(ImportError::adapter)?;
            for index in 0..width {
                tracks.push(
                    timing.track(target, TrackField::Weight(index), |sample, _| {
                        Ok(KeyframeValue::F32(
                            values[sample * target_count + index as usize],
                        ))
                    })?,
                );
            }
        }
        (
            SparseMorphWeight {
                instance,
                target_index,
            },
            AnimationValues::Scalar(values),
        ) => {
            let target = instance_target(nodes, instance_nodes, *instance)?;
            timing.check_samples(1, values.len())?;
            tracks.push(
                timing.track(target, TrackField::Weight(*target_index), |sample, _| {
                    Ok(KeyframeValue::F32(values[sample]))
                })?,
            );
        }
        (NodeEulerRotation { node, order }, _) => {
            return Err(ImportError::adapter(AnimationError::UnbakedEulerRotation {
                node: *node,
                order: *order,
            }));
        }
        (Pointer(_), _) => {
            return Err(ImportError::adapter(AnimationError::UnsupportedTarget(
                "pointer",
            )));
        }
        (
            NodeTranslation(_)
            | NodeScale(_)
            | NodeRotation(_)
            | MeshInstanceMorphWeights(_)
            | SparseMorphWeight { .. },
            _,
        ) => {
            return Err(ImportError::adapter(AnimationError::InvalidSamples));
        }
        _ => {
            return Err(ImportError::adapter(AnimationError::UnsupportedTarget(
                "unknown",
            )));
        }
    }
    Ok(())
}

fn node_target(
    nodes: &[ModelNode],
    node_to_model: &[u32],
    id: NodeId,
) -> Result<EntityUuid, ImportError> {
    node_to_model
        .get(id.index())
        .and_then(|&model_idx| nodes.get(model_idx as usize))
        .map(|node| node.id)
        .ok_or_else(|| ImportError::adapter(AnimationError::MissingNode(id)))
}

fn instance_target(
    nodes: &[ModelNode],
    instance_nodes: &[usize],
    id: MeshInstanceId,
) -> Result<EntityUuid, ImportError> {
    instance_nodes
        .get(id.index())
        .and_then(|&row| nodes.get(row))
        .map(|node| node.id)
        .ok_or_else(|| ImportError::adapter(AnimationError::MissingInstance(id)))
}

enum TrackField {
    Transform(&'static str),
    Weight(u32),
}

struct ChannelTiming {
    times: Vec<Duration>,
    easing: Easing,
    cubic: bool,
}

impl ChannelTiming {
    fn new(channel: &AnimationChannel, clip_duration: f64) -> Result<Self, ImportError> {
        if channel.extrapolation != AnimationExtrapolation::Clamp
            && (channel.timestamps.first() != Some(&0.0)
                || channel.timestamps.last() != Some(&clip_duration))
        {
            return Err(ImportError::adapter(AnimationError::Extrapolation(
                channel.extrapolation,
            )));
        }
        let (easing, cubic) = match channel.interpolation {
            AnimationInterpolation::Step => (Easing::Step, false),
            AnimationInterpolation::Linear | AnimationInterpolation::Slerp => {
                (Easing::Linear, false)
            }
            AnimationInterpolation::CubicSpline => (Easing::Linear, true),
            AnimationInterpolation::Bezier => {
                return Err(ImportError::adapter(AnimationError::UnloweredBezier));
            }
            mode => return Err(ImportError::adapter(AnimationError::Interpolation(mode))),
        };
        let times = channel
            .timestamps
            .iter()
            .copied()
            .map(time)
            .collect::<Result<_, _>>()?;
        Ok(Self {
            times,
            easing,
            cubic,
        })
    }

    fn stride(&self) -> usize {
        if self.cubic { 3 } else { 1 }
    }

    fn check_samples(&self, width: usize, len: usize) -> Result<(), ImportError> {
        let expected = self
            .times
            .len()
            .checked_mul(self.stride())
            .and_then(|samples| samples.checked_mul(width));
        if width == 0 || expected != Some(len) {
            return Err(ImportError::adapter(AnimationError::InvalidSamples));
        }
        Ok(())
    }

    fn track(
        &self,
        target: EntityUuid,
        field: TrackField,
        sample: impl Fn(usize, bool) -> Result<KeyframeValue, ImportError>,
    ) -> Result<PropertyTrack, ImportError> {
        let (component, field, path) = match field {
            TrackField::Transform(field) => (
                Transform::COMPONENT_ID,
                field,
                ComponentFieldPath::from_fields([field]),
            ),
            TrackField::Weight(index) => (
                MorphWeights3d::COMPONENT_ID,
                "weights",
                ComponentFieldPath::new([
                    ComponentFieldPathSegment::field("weights"),
                    ComponentFieldPathSegment::index(index),
                ]),
            ),
        };
        let stride = self.stride();
        let mut keys = Vec::with_capacity(self.times.len());
        for (index, &at) in self.times.iter().enumerate() {
            let first = index * stride;
            let value = sample(first + stride / 2, false)?;
            let key = PropertyKeyframe::new(at, value, self.easing);
            keys.push(if self.cubic {
                // Baozi stores [incoming, value, outgoing] and derivatives are already per second.
                key.with_tangents(sample(first, true)?, sample(first + 2, true)?)
            } else {
                key
            });
        }
        PropertyTrack::new(Some(target), ComponentTypeId::new(component), path, keys).map_err(
            |error| match error {
                // Baozi has already checked that the source times are strictly increasing.
                PropertyAnimationClipError::KeyframeOrder(index) => {
                    ImportError::adapter(AnimationError::TimestampCollision { field, index })
                }
                error => ImportError::adapter(error),
            },
        )
    }
}

fn normalize_rotation(value: [f32; 4]) -> Result<Quat, ImportError> {
    // Widen before measuring length so the squares of finite f32 values fit in range.
    Vec4::from_array(value)
        .as_dvec4()
        .try_normalize()
        .map(|rotation| Quat::from_vec4(rotation.as_vec4()))
        .ok_or_else(|| ImportError::adapter(AnimationError::InvalidRotation))
}

fn time(seconds: f64) -> Result<Duration, ImportError> {
    Duration::try_from_secs_f64(seconds).map_err(ImportError::adapter)
}

#[cfg(test)]
mod tests;
