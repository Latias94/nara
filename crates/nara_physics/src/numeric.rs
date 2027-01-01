//! Finite conversion at the simulation boundary.
use nara_core::Quat;

/// Normalize in double precision so even extreme finite scene rotations are usable.
pub fn unit_rotation(rotation: Quat) -> Option<Quat> {
    let values = rotation.to_array().map(f64::from);
    let length = values.iter().map(|x| x * x).sum::<f64>().sqrt();
    (length.is_finite() && length > 0.)
        .then(|| Quat::from_array(values.map(|x| (x / length) as f32)))
}

/// Network inputs must also have a representable, non-degenerate native squared norm.
pub fn reconcile_rotation(values: [f32; 4]) -> Option<Quat> {
    let rotation = Quat::from_array(values);
    let norm = rotation.length_squared();
    if !norm.is_finite() || norm < 1e-8 {
        return None;
    }
    unit_rotation(rotation)
}

/// A finite global position can still overflow the local coordinate type.
pub fn local_coordinates<const N: usize>(values: [f64; N]) -> Option<[f32; N]> {
    let local = values.map(|v| v as f32);
    local.into_iter().all(f32::is_finite).then_some(local)
}
