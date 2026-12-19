use fret_core::{EditMode, UiValue};
use nara_core::{Mat3, Quat};
use nara_reflect::{ComponentValue, SchemaValue};
use nara_scene::spatial::Transform3d;

// XYZ controls compose as Z * Y * X. Keep the nearest equivalent angles
// across the +/-180 boundary and keep roll stable at the pitch poles.
fn degrees(value: &ComponentValue, previous: Option<[f64; 3]>) -> Option<[f64; 3]> {
    let rotation = Quat::decode(value.into(), "rotation").ok()?;
    let basis = Mat3::from_quat(Transform3d::from_rotation(rotation).orientation());
    let x = basis.x_axis;
    let y = basis.y_axis;
    let z = basis.z_axis;
    let horizontal = x.truncate().length();
    let pitch = (-x.z).atan2(horizontal).to_degrees() as f64;
    let (roll, yaw) = if horizontal > 1e-6 {
        (
            y.z.atan2(z.z).to_degrees() as f64,
            x.y.atan2(x.x).to_degrees() as f64,
        )
    } else {
        let roll = previous.map_or(0., |angles| angles[0]);
        (
            roll,
            (-y.x).atan2(y.y).to_degrees() as f64 + pitch.signum() * roll,
        )
    };
    let primary = [roll, pitch, yaw];
    let Some(last) = previous else {
        return Some(primary);
    };
    [primary, [roll + 180., 180. - pitch, yaw + 180.]]
        .map(|angles| {
            std::array::from_fn(|i| angles[i] + 360. * ((last[i] - angles[i]) / 360.).round())
        })
        .into_iter()
        .min_by(|a, b| {
            let distance = |angles: &[f64; 3]| {
                angles
                    .iter()
                    .zip(last)
                    .map(|(a, b)| (a - b).powi(2))
                    .sum::<f64>()
            };
            distance(a).total_cmp(&distance(b))
        })
}

pub(super) fn display(
    values: &[Option<ComponentValue>],
    previous: &mut Vec<[f64; 3]>,
) -> [UiValue; 5] {
    *previous = values
        .iter()
        .enumerate()
        .map(|(index, value)| degrees(value.as_ref()?, previous.get(index).copied()))
        .collect::<Option<_>>()
        .unwrap_or_default();
    let mut numbers = [
        UiValue::Null,
        UiValue::Null,
        UiValue::Null,
        UiValue::Null,
        UiValue::Null,
    ];
    if let Some(first) = previous.first() {
        for axis in 0..3 {
            if previous.iter().all(|angles| angles[axis] == first[axis]) {
                let value = if first[axis] == 0.0 { 0.0 } else { first[axis] };
                numbers[axis + 1] = UiValue::F64(value);
            }
        }
    }
    numbers
}

pub(super) fn edit(
    current: &ComponentValue,
    angles: &mut [f64; 3],
    edits: &[(&str, &EditMode)],
) -> Result<ComponentValue, String> {
    let original = *angles;
    for &(axis, mode) in edits {
        let index = match axis {
            "x" => 0,
            "y" => 1,
            "z" => 2,
            _ => return Err("Unknown rotation axis".into()),
        };
        angles[index] = mode
            .apply_to(&UiValue::F64(angles[index]))
            .and_then(|v| v.as_f64())
            .filter(|n| n.is_finite())
            .ok_or("Enter a finite angle")?;
    }
    if original == *angles {
        return Ok(current.clone());
    }
    let [x, y, z] = angles.map(|angle| (angle % 360.).to_radians() as f32);
    let rotation = Quat::from_rotation_z(z) * Quat::from_rotation_y(y) * Quat::from_rotation_x(x);
    rotation
        .normalize()
        .encode()
        .map_err(|error| error.to_string())
}
