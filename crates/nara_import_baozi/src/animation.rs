use std::{collections::HashMap, time::Duration};

use baozi::{
    AnimationChannelRef, AnimationExtrapolation, AnimationInterpolation, AnimationTarget,
    AnimationTimeDomain, NodeId, ValidatedScene,
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind, model::ModelNode,
};
use nara_core::{EntityUuid, Quat, Vec3, Vec4};
use nara_reflect::{ComponentFieldPath, ComponentTypeId, Schema};
use nara_scene::{
    animation::{
        Easing, KeyframeValue, PropertyAnimationClip, PropertyAnimationClipError, PropertyKeyframe,
        PropertyPlaybackMode, PropertyTrack,
    },
    spatial::Transform3d,
};

#[derive(Debug, thiserror::Error)]
enum AnimationError {
    #[error("morph weight animation requires a runtime morph target")]
    MorphWeights,
    #[error("animation uses a nonconstant extrapolation mode")]
    Extrapolation,
    #[error("animation ticks have no declared rate")]
    MissingTickRate,
    #[error("animation target does not belong to the imported model")]
    MissingNode,
    #[error("animation keyframe rotation must be non-zero and finite")]
    InvalidRotation,
    #[error(
        "animation {field} keyframe {index} rounds to the same nanosecond as the previous keyframe"
    )]
    TimestampCollision { field: &'static str, index: usize },
}

pub(super) fn encode(
    scene: &ValidatedScene,
    ctx: &ImportContext<'_>,
    nodes: &[ModelNode],
    products: &mut Vec<ImportedProduct>,
) -> Result<Vec<AssetProductRef>, ImportError> {
    if scene.animation_clip_count() == 0 {
        return Ok(Vec::new());
    }

    let targets: HashMap<_, _> = scene
        .nodes()
        .zip(nodes)
        .map(|(node, model)| (node.id(), model.id))
        .collect();
    let mut name_counts = HashMap::new();
    for name in scene.animation_clips().filter_map(|clip| clip.name()) {
        *name_counts.entry(name).or_insert(0_usize) += 1;
    }
    scene
        .animation_clips()
        .enumerate()
        .map(|(index, clip)| {
            let units_per_second = match clip.time_domain() {
                AnimationTimeDomain::Seconds => 1.0,
                AnimationTimeDomain::Frames { rate }
                | AnimationTimeDomain::Ticks { rate: Some(rate) } => rate,
                AnimationTimeDomain::Ticks { rate: None } => {
                    return Err(ImportError::adapter(AnimationError::MissingTickRate));
                }
            };
            let tracks = clip
                .channels()
                .map(|channel| track(channel, &targets, units_per_second))
                .collect::<Result<Vec<_>, _>>()?;
            let duration = time(clip.duration(), units_per_second)?.max(Duration::from_nanos(1));
            let animation = PropertyAnimationClip::new(
                duration,
                PropertyPlaybackMode::Once,
                tracks,
                Vec::new(),
            )
            .map_err(ImportError::adapter)?;
            let key = match clip
                .name()
                .filter(|&name| !name.is_empty() && name_counts[name] == 1)
            {
                Some(name) => format!("animation:name:{name}"),
                None => format!("animation:index:{index}"),
            };
            let reference = ctx.named_subproduct(&key)?;
            products.push(ImportedProduct::new(
                reference,
                NpakEntryKind::PropertyAnimation,
                animation.encode_cooked().map_err(ImportError::adapter)?,
                Vec::new(),
            ));
            Ok(reference)
        })
        .collect()
}

fn track(
    channel: AnimationChannelRef<'_>,
    targets: &HashMap<NodeId, EntityUuid>,
    units_per_second: f64,
) -> Result<PropertyTrack, ImportError> {
    let (node, field) = match channel.target() {
        AnimationTarget::NodeTranslation(node) => (node, "translation"),
        AnimationTarget::NodeRotation(node) => (node, "rotation"),
        AnimationTarget::NodeScale(node) => (node, "scale"),
        AnimationTarget::MeshInstanceMorphWeights(_) => {
            return Err(ImportError::adapter(AnimationError::MorphWeights));
        }
    };
    let target = targets
        .get(&node)
        .copied()
        .ok_or_else(|| ImportError::adapter(AnimationError::MissingNode))?;
    if [channel.pre_extrapolation(), channel.post_extrapolation()]
        .into_iter()
        .any(|mode| {
            !matches!(
                mode,
                AnimationExtrapolation::SourceDefault | AnimationExtrapolation::Constant
            )
        })
    {
        return Err(ImportError::adapter(AnimationError::Extrapolation));
    }
    let easing = match channel.interpolation() {
        AnimationInterpolation::Step => Easing::Step,
        AnimationInterpolation::Linear | AnimationInterpolation::CubicSpline => Easing::Linear,
    };
    let width = channel.value_width();
    let tangents = channel.in_tangents().zip(channel.out_tangents());
    let keys = channel
        .key_times()
        .iter()
        .zip(channel.values().chunks_exact(width))
        .enumerate()
        .map(|(index, (&at, value))| {
            let value = if width == 4 {
                KeyframeValue::Quat(normalize_rotation(value)?)
            } else {
                KeyframeValue::Vec3(Vec3::from_slice(value))
            };
            let mut key = PropertyKeyframe::new(time(at, units_per_second)?, value, easing);
            if let Some((incoming, outgoing)) = tangents {
                let range = index * width..(index + 1) * width;
                key = key.with_tangents(
                    tangent(&incoming[range.clone()], units_per_second),
                    tangent(&outgoing[range], units_per_second),
                );
            }
            Ok(key)
        })
        .collect::<Result<Vec<_>, ImportError>>()?;
    PropertyTrack::new(
        Some(target),
        ComponentTypeId::new(Transform3d::COMPONENT_ID),
        ComponentFieldPath::from_fields([field]),
        keys,
    )
    .map_err(|error| match error {
        // Baozi has already verified that source times are strictly increasing.
        PropertyAnimationClipError::KeyframeOrder(index) => {
            ImportError::adapter(AnimationError::TimestampCollision { field, index })
        }
        error => ImportError::adapter(error),
    })
}

fn normalize_rotation(value: &[f32]) -> Result<Quat, ImportError> {
    // Widen before measuring length so the squares of finite f32 values fit in range.
    Vec4::from_slice(value)
        .as_dvec4()
        .try_normalize()
        .map(|rotation| Quat::from_vec4(rotation.as_vec4()))
        .ok_or_else(|| ImportError::adapter(AnimationError::InvalidRotation))
}

fn tangent(value: &[f32], units_per_second: f64) -> KeyframeValue {
    let per_second = |component: f32| (f64::from(component) * units_per_second) as f32;
    if let &[x, y, z, w] = value {
        KeyframeValue::Vec4(Vec4::new(
            per_second(x),
            per_second(y),
            per_second(z),
            per_second(w),
        ))
    } else {
        KeyframeValue::Vec3(Vec3::new(
            per_second(value[0]),
            per_second(value[1]),
            per_second(value[2]),
        ))
    }
}

fn time(value: f64, units_per_second: f64) -> Result<Duration, ImportError> {
    Duration::try_from_secs_f64(value / units_per_second).map_err(ImportError::adapter)
}

#[cfg(test)]
#[test]
fn zero_animation_rotation_returns_an_import_error() {
    let error = normalize_rotation(&[0.0; 4]).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("animation keyframe rotation must be non-zero")
    );
    assert_eq!(
        normalize_rotation(&[0.0, 0.0, 0.0, 2.0]).unwrap(),
        Quat::IDENTITY
    );
}

#[cfg(test)]
#[test]
fn animation_rotation_normalization_handles_extreme_finite_magnitudes() {
    for magnitude in [f32::from_bits(1), f32::MAX] {
        assert_eq!(
            normalize_rotation(&[magnitude; 4]).unwrap(),
            Quat::from_xyzw(0.5, 0.5, 0.5, 0.5),
        );
    }
}
