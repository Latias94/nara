use nara_core::{Color, Quat, Vec2, Vec3, Vec4};

use super::KeyframeValue as Value;

pub(super) fn valid_tangent(value: &Value, tangent: &Value) -> bool {
    tangent.is_finite()
        && matches!(
            (value, tangent),
            (Value::F32(_), Value::F32(_))
                | (Value::Vec2(_), Value::Vec2(_))
                | (Value::Vec3(_), Value::Vec3(_))
                | (Value::Vec4(_) | Value::Quat(_), Value::Vec4(_))
                | (Value::Color(_), Value::Color(_))
        )
}

pub(crate) fn cubic_sample(
    start: &Value,
    end: &Value,
    outgoing: &Value,
    incoming: Option<&Value>,
    t: f64,
    seconds: f64,
) -> Option<Value> {
    // Timeline segments may end at a non-Hermite key. Its incoming derivative
    // contributes zero to both the sample and the limiting rotation at a zero.
    let incoming_seconds = if incoming.is_some() { seconds } else { 0.0 };
    let incoming = incoming.unwrap_or(outgoing);
    let t2 = t * t;
    let t3 = t2 * t;
    let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
    let h01 = -2.0 * t3 + 3.0 * t2;
    let h10 = (t3 - 2.0 * t2 + t) * seconds;
    let h11 = (t3 - t2) * incoming_seconds;
    let hermite = |a, b, out, into| {
        h00 * f64::from(a) + h01 * f64::from(b) + h10 * f64::from(out) + h11 * f64::from(into)
    };
    let finite = |a, b, out, into| {
        let value = hermite(a, b, out, into);
        value.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32
    };
    let color = |c: &Color| [c.r, c.g, c.b, c.a];
    Some(match (start, end, outgoing, incoming) {
        (Value::F32(a), Value::F32(b), Value::F32(out), Value::F32(into)) => {
            Value::F32(finite(*a, *b, *out, *into))
        }
        (Value::Vec2(a), Value::Vec2(b), Value::Vec2(out), Value::Vec2(into)) => {
            Value::Vec2(Vec2::from_array(channels(
                a.to_array(),
                b.to_array(),
                out.to_array(),
                into.to_array(),
                finite,
            )))
        }
        (Value::Vec3(a), Value::Vec3(b), Value::Vec3(out), Value::Vec3(into)) => {
            Value::Vec3(Vec3::from_array(channels(
                a.to_array(),
                b.to_array(),
                out.to_array(),
                into.to_array(),
                finite,
            )))
        }
        (Value::Vec4(a), Value::Vec4(b), Value::Vec4(out), Value::Vec4(into)) => {
            Value::Vec4(Vec4::from_array(channels(
                a.to_array(),
                b.to_array(),
                out.to_array(),
                into.to_array(),
                finite,
            )))
        }
        (Value::Color(a), Value::Color(b), Value::Color(out), Value::Color(into)) => {
            let [r, g, b, a] = channels(color(a), color(b), color(out), color(into), finite);
            Value::Color(Color::rgba(r, g, b, a))
        }
        (Value::Quat(a), Value::Quat(b), Value::Vec4(out), Value::Vec4(into)) => {
            // Quaternion cubic tangents follow their authored signs. Normalize the sample.
            let raw = channels(
                a.to_array(),
                b.to_array(),
                out.to_array(),
                into.to_array(),
                hermite,
            );
            if let Some(rotation) = normalized_rotation(raw) {
                return Some(Value::Quat(rotation));
            }
            // At a polynomial zero, the first nonzero derivative gives the limiting
            // orientation. Opposite signs on either side represent the same rotation.
            let derivatives = [
                [
                    6.0 * t2 - 6.0 * t,
                    (3.0 * t2 - 4.0 * t + 1.0) * seconds,
                    (3.0 * t2 - 2.0 * t) * incoming_seconds,
                ],
                [
                    12.0 * t - 6.0,
                    (6.0 * t - 4.0) * seconds,
                    (6.0 * t - 2.0) * incoming_seconds,
                ],
                [12.0, 6.0 * seconds, 6.0 * incoming_seconds],
            ];
            let rotation =
                derivatives
                    .into_iter()
                    .find_map(|[endpoints, outgoing, incoming]| {
                        normalized_rotation(channels(
                            a.to_array(),
                            b.to_array(),
                            out.to_array(),
                            into.to_array(),
                            |a, b, out, into| {
                                endpoints * (f64::from(a) - f64::from(b))
                                    + outgoing * f64::from(out)
                                    + incoming * f64::from(into)
                            },
                        ))
                    })?;
            Value::Quat(rotation)
        }
        _ => return None,
    })
}

fn normalized_rotation(channels: [f64; 4]) -> Option<Quat> {
    let length = channels.iter().map(|v| v * v).sum::<f64>().sqrt();
    (length > 0.0).then(|| Quat::from_array(channels.map(|value| (value / length) as f32)))
}

fn channels<T, const N: usize>(
    a: [f32; N],
    b: [f32; N],
    outgoing: [f32; N],
    incoming: [f32; N],
    blend: impl Fn(f32, f32, f32, f32) -> T,
) -> [T; N] {
    std::array::from_fn(|i| blend(a[i], b[i], outgoing[i], incoming[i]))
}
