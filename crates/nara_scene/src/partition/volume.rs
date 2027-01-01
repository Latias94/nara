use super::*;

pub(super) type Volumes<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Ref<'static, StreamingVolume3d>,
        Ref<'static, GlobalTransform>,
    ),
>;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Source {
    pub(super) entity: Entity,
    pub(super) exempt: bool,
    pub(super) position: [f64; 3],
    pub(super) radius: f64,
}

pub(super) fn streaming_position(
    origin: WorldOriginOffset3d,
    local: Vec3,
    exempt: bool,
) -> [f64; 3] {
    if exempt {
        local.as_dvec3().to_array()
    } else {
        origin.local_to_world_f64(local)
    }
}

pub(super) fn overlaps_volume(
    sources: &[Source],
    volume: &StreamingVolume3d,
    pose: &GlobalTransform,
    center: [f64; 3],
    margin: f64,
) -> bool {
    if !pose.affine().is_finite() || !volume.shape.is_valid() {
        return false;
    }
    let inverse = Mat3::from(pose.affine().matrix3).as_dmat3().inverse();
    inverse.is_finite()
        && sources.iter().any(|source| {
            let position = source.position;
            let local = inverse.x_axis * (position[0] - center[0])
                + inverse.y_axis * (position[1] - center[1])
                + inverse.z_axis * (position[2] - center[2]);
            match volume.shape {
                StreamingVolumeShape3d::Sphere { radius } => {
                    let radius = f64::from(radius);
                    local.length_squared() <= (radius + margin).powi(2)
                }
                StreamingVolumeShape3d::Box { bounds } => {
                    distance_to_box2(
                        local.to_array(),
                        bounds.min().to_array().map(f64::from),
                        bounds.max().to_array().map(f64::from),
                    ) <= margin * margin
                }
            }
        })
}

pub(super) fn distance_to_box2(point: [f64; 3], min: [f64; 3], max: [f64; 3]) -> f64 {
    (0..3)
        .map(|i| (min[i] - point[i]).max(point[i] - max[i]).max(0.0).powi(2))
        .sum()
}
