use std::{collections::HashMap, time::Duration};

use baozi::Scene;
use baozi::formats::gltf::{animation_source_index, unique_animation_name};
use baozi::scene::{
    AnimationChannel, AnimationClip, AnimationExtrapolation, AnimationInterpolation,
    AnimationTarget, AnimationValues, MeshInstanceId, NodeId,
};
use nara_animation::{
    Easing, KeyframeValue, MAX_PROPERTY_ANIMATION_KEYFRAMES, MAX_PROPERTY_ANIMATION_TRACKS,
    PropertyAnimationClip, PropertyAnimationClipError, PropertyKeyframe, PropertyPlaybackMode,
    PropertyTrack,
};
use nara_asset::{
    ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    model::{ModelNode, named_animation_product},
};
use nara_core::{EntityUuid, Quat, Vec3, Vec4};
use nara_reflect::{ComponentFieldPath, ComponentFieldPathSegment, ComponentTypeId, Schema};
use nara_scene::spatial::{MorphWeights3d, Transform};

use crate::ModelImportAnimation;

#[derive(Debug, thiserror::Error)]
enum AnimationError {
    #[error("animation target {0} has no Nara property binding")]
    UnsupportedTarget(&'static str),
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

pub(super) fn encode(
    scene: &Scene,
    ctx: &ImportContext<'_>,
    nodes: &[ModelNode],
    instance_nodes: &[usize],
    bounds: &crate::bounds::ModelBounds,
    products: &mut Vec<ImportedProduct>,
) -> Result<Vec<ModelImportAnimation>, ImportError> {
    let mut name_counts = HashMap::new();
    for name in scene
        .animations
        .iter()
        .filter_map(|clip| clip.name.as_deref())
    {
        *name_counts.entry(name).or_insert(0_usize) += 1;
    }
    scene
        .animations_iter()
        .map(|(id, clip)| {
            let animation = encode_clip(clip, nodes, instance_nodes)?;
            let source_index = animation_source_index(scene, id);
            let name = if source_index.is_some() {
                unique_animation_name(scene, id)
            } else {
                clip.name
                    .as_deref()
                    .filter(|name| name_counts.get(name) == Some(&1))
            };
            let reference =
                match name.and_then(|name| named_animation_product(ctx.source_id(), name)) {
                    Some(reference) => reference,
                    None => {
                        let key = source_index.map_or_else(
                            || format!("animation:index:{}", id.index()),
                            |index| format!("animation:gltf:{index}"),
                        );
                        ctx.named_subproduct(&key)?
                    }
                };
            products.push(ImportedProduct::new(
                reference,
                NpakEntryKind::PropertyAnimation,
                animation.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ));
            bounds.sample(
                nodes,
                &animation,
                clip.name.clone(),
                reference,
                clip.duration as f32,
            )
        })
        .collect()
}

fn encode_clip(
    clip: &AnimationClip,
    nodes: &[ModelNode],
    instance_nodes: &[usize],
) -> Result<PropertyAnimationClip, ImportError> {
    let duration = time(clip.duration)?.max(Duration::from_nanos(1));
    let mut tracks = Vec::new();
    let mut keyframe_count = 0_usize;
    for channel in &clip.channels {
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
        append_tracks(channel, &timing, nodes, instance_nodes, &mut tracks)?;
    }
    PropertyAnimationClip::new(duration, PropertyPlaybackMode::Once, tracks, Vec::new())
        .map_err(ImportError::adapter)
}

fn append_tracks(
    channel: &AnimationChannel,
    timing: &ChannelTiming,
    nodes: &[ModelNode],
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
                node_target(nodes, *node)?,
                TrackField::Transform(field),
                |sample, _| Ok(KeyframeValue::Vec3(Vec3::from_array(values[sample]))),
            )?);
        }
        (NodeRotation(node), AnimationValues::Quat(values)) => {
            timing.check_samples(1, values.len())?;
            tracks.push(timing.track(
                node_target(nodes, *node)?,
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
        (NodeEulerRotation { .. }, _) => {
            return Err(ImportError::adapter(AnimationError::UnsupportedTarget(
                "Euler rotation",
            )));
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

fn node_target(nodes: &[ModelNode], id: NodeId) -> Result<EntityUuid, ImportError> {
    nodes
        .get(id.index())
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
#[test]
fn zero_animation_rotation_returns_an_import_error() {
    let error = normalize_rotation([0.0; 4]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("animation keyframe rotation must be non-zero")
    );
    assert_eq!(
        normalize_rotation([0.0, 0.0, 0.0, 2.0]).unwrap(),
        Quat::IDENTITY
    );
}

#[cfg(test)]
#[test]
fn animation_rotation_normalization_handles_extreme_finite_magnitudes() {
    for magnitude in [f32::from_bits(1), f32::MAX] {
        assert_eq!(
            normalize_rotation([magnitude; 4]).unwrap(),
            Quat::from_xyzw(0.5, 0.5, 0.5, 0.5),
        );
    }
}

#[cfg(test)]
#[test]
fn cubic_rotation_targets_unified_transform_and_keeps_raw_derivatives() {
    let id = "10000000-0000-0000-0000-000000000001".parse().unwrap();
    let node = ModelNode {
        id,
        name: String::new(),
        parent: None,
        local_transform: nara_core::Affine3A::IDENTITY,
        primitives: Vec::new(),
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    };
    let incoming = [-2.0, 4.0, 0.0, 1.0];
    let outgoing = [3.0, 0.0, -5.0, 2.0];
    let channel = AnimationChannel::new(
        AnimationTarget::NodeRotation(NodeId::new(0)),
        AnimationInterpolation::CubicSpline,
        vec![0.0],
        AnimationValues::Quat(vec![incoming, [0.0, 0.0, 0.0, -1.0], outgoing]),
    );
    let clip = encode_clip(&AnimationClip::new(1.0, vec![channel]), &[node], &[]).unwrap();
    let [track] = clip.tracks() else {
        panic!("expected one rotation track")
    };
    assert_eq!(track.target_child, Some(id));
    assert_eq!(track.component.as_str(), "nara.Transform");
    assert_eq!(track.path, ComponentFieldPath::from_fields(["rotation"]));
    let key = &track.keyframes()[0];
    assert_eq!(key.value, KeyframeValue::Quat(-Quat::IDENTITY));
    let tangents = key.tangents.as_ref().unwrap();
    assert_eq!(
        tangents.incoming,
        KeyframeValue::Vec4(Vec4::from_array(incoming))
    );
    assert_eq!(
        tangents.outgoing,
        KeyframeValue::Vec4(Vec4::from_array(outgoing))
    );
}
