//! Conversion between property values and Dopesheet curve channels.
use super::*;

// Each row lists In, Out, InOut in that order. CubicIn also has an exact
// single-span Bezier representation, used by the tangent cycle below.
pub(super) const FAMILIES: [(EasingKind, [Easing; 3]); 7] = {
    use Easing::*;
    [
        (EasingKind::Quad, [QuadIn, QuadOut, QuadInOut]),
        (EasingKind::Cubic, [CubicIn, CubicOut, CubicInOut]),
        (EasingKind::Sine, [SineIn, SineOut, SineInOut]),
        (EasingKind::Expo, [ExpoIn, ExpoOut, ExpoInOut]),
        (EasingKind::Back, [BackIn, BackOut, BackInOut]),
        (EasingKind::Elastic, [ElasticIn, ElasticOut, ElasticInOut]),
        (EasingKind::Bounce, [BounceIn, BounceOut, BounceInOut]),
    ]
};
const DIRECTIONS: [EasingDir; 3] = [EasingDir::In, EasingDir::Out, EasingDir::InOut];

pub(super) fn interpolation(easing: Easing) -> Interpolation {
    match easing {
        Easing::Step => Interpolation::Constant,
        Easing::Linear => Interpolation::Linear,
        Easing::CubicIn => Interpolation::CubicBezier,
        _ => {
            for (kind, family) in FAMILIES {
                if let Some(index) = family.iter().position(|&e| e == easing) {
                    return Interpolation::Easing(EasingSpec {
                        kind,
                        dir: DIRECTIONS[index],
                    });
                }
            }
            unreachable!("all Nara easing families are listed")
        }
    }
}

pub(super) fn easing(interpolation: Interpolation) -> Result<Easing> {
    match interpolation {
        Interpolation::Constant => Ok(Easing::Step),
        Interpolation::Linear => Ok(Easing::Linear),
        Interpolation::CubicBezier => Ok(Easing::CubicIn),
        Interpolation::Easing(spec) => {
            let (_, family) = FAMILIES
                .iter()
                .find(|(kind, _)| *kind == spec.kind)
                .ok_or(Error::InvalidBinding)?;
            Ok(family[match spec.dir {
                EasingDir::In => 0,
                EasingDir::Out => 1,
                EasingDir::InOut => 2,
            }])
        }
    }
}

pub(super) fn channels(value: &KeyframeValue) -> usize {
    match value {
        KeyframeValue::F32(_) => 1,
        KeyframeValue::Vec2(_) => 2,
        KeyframeValue::Vec3(_) => 3,
        KeyframeValue::Vec4(_) | KeyframeValue::Color(_) | KeyframeValue::Quat(_) => 4,
        KeyframeValue::Bool(_) | KeyframeValue::I64(_) | KeyframeValue::String(_) => 0,
    }
}

pub(super) fn editable_channels(value: &KeyframeValue) -> usize {
    if matches!(value, KeyframeValue::Quat(_)) {
        0
    } else {
        channels(value)
    }
}

pub fn key_from_channels(template: &KeyframeValue, values: &[f32]) -> Result<KeyframeValue> {
    use KeyframeValue::*;
    Ok(match (template, values) {
        (F32(_), &[v]) => F32(v),
        (Vec2(_), &[x, y]) => Vec2(nara_core::Vec2::new(x, y)),
        (Vec3(_), &[x, y, z]) => Vec3(nara_core::Vec3::new(x, y, z)),
        (Vec4(_), &[x, y, z, w]) => Vec4(nara_core::Vec4::new(x, y, z, w)),
        (Color(_), &[r, g, b, a]) => Color(nara_core::Color::rgba(r, g, b, a)),
        _ => return Err(Error::InvalidChannels),
    })
}

pub(super) fn with_zero_tangents(key: PropertyKeyframe) -> Result<PropertyKeyframe> {
    let zero = key_from_channels(&key.value, &[0.; 4][..editable_channels(&key.value)])?;
    Ok(key.with_tangents(zero.clone(), zero))
}

pub(super) fn with_channel(
    key: &KeyframeValue,
    channel: usize,
    value: f32,
) -> Result<KeyframeValue> {
    let mut values = [0.; 4];
    let values = &mut values[..editable_channels(key)];
    for (i, slot) in values.iter_mut().enumerate() {
        *slot = component(key, i) as f32;
    }
    *values.get_mut(channel).ok_or(Error::InvalidChannels)? = value;
    key_from_channels(key, values)
}

pub(super) fn component(value: &KeyframeValue, channel: usize) -> f64 {
    f64::from(match value {
        KeyframeValue::F32(v) => *v,
        KeyframeValue::Vec2(v) => v[channel],
        KeyframeValue::Vec3(v) => v[channel],
        KeyframeValue::Vec4(v) => v[channel],
        KeyframeValue::Quat(v) => v.to_array()[channel],
        KeyframeValue::Color(v) => [v.r, v.g, v.b, v.a][channel],
        _ => unreachable!("discrete values use payloads"),
    })
}

pub(super) fn curve_key(keys: &[PropertyKeyframe], index: usize, channel: usize) -> CurveKey {
    let key = &keys[index];
    let time = tick(key.time);
    let value = component(&key.value, channel);
    let mut tangent = KeyTangent {
        interpolation: interpolation(key.easing),
        tangent_mode: match key.easing {
            Easing::Linear | Easing::Step => TangentMode::Vector,
            Easing::CubicIn => TangentMode::Free,
            _ => TangentMode::AutoClamped,
        },
        ..Default::default()
    };
    // One third of the span makes Bezier time linear. Hermite derivatives are
    // in units per second, while Dopesheet handles use relative ticks.
    if let Some(previous) = index.checked_sub(1).map(|i| &keys[i]) {
        tangent.in_dt = (tick(previous.time).as_i64() - time.as_i64()) as f64 / 3.0;
        if previous.easing == Easing::CubicIn {
            tangent.in_dv = component(&previous.value, channel) - value;
            tangent.tangent_mode = TangentMode::Free;
        }
    }
    if let Some(next) = keys.get(index + 1) {
        tangent.out_dt = (tick(next.time).as_i64() - time.as_i64()) as f64 / 3.0;
    }
    if let Some(handles) = &key.tangents {
        tangent.interpolation = Interpolation::CubicBezier;
        tangent.tangent_mode = TangentMode::Free;
        tangent.in_dv =
            component(&handles.incoming, channel) * tangent.in_dt / FLICKS_PER_SECOND as f64;
        tangent.out_dv =
            component(&handles.outgoing, channel) * tangent.out_dt / FLICKS_PER_SECOND as f64;
    }
    CurveKey::new(time, value, tangent)
}
