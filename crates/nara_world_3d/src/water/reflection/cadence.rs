use super::*;
/// Controls how often a managed [`WaterPlanarReflectionRig3d`] re-renders its
/// mirrored HDR reflection producer view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PlanarReflectionRefreshPolicy {
    /// Render the planar reflection producer every frame (default).
    #[default]
    EveryFrame,
    /// Re-render the planar reflection producer every `interval` frames (`>= 1`) and
    /// reuse the last published HDR reflection image on skipped frames.
    /// Automatically forces an immediate refresh on resize, reflection plane change,
    /// camera cut / large camera jump, target/device reset, or missing history.
    EveryNFrames(u32),
}

impl PlanarReflectionRefreshPolicy {
    /// Returns the effective refresh cadence in frames (`>= 1`).
    /// `EveryFrame`, `EveryNFrames(0)`, and `EveryNFrames(1)` all return `1`.
    #[must_use]
    pub const fn effective_interval(self) -> u32 {
        match self {
            Self::EveryFrame => 1,
            Self::EveryNFrames(interval) => {
                if interval <= 1 {
                    1
                } else {
                    interval
                }
            }
        }
    }
}

const PLANE_ORIGIN_TOLERANCE_SQ: f32 = 1e-6;
const PLANE_NORMAL_MIN_DOT: f32 = 0.9999;
const CAMERA_JUMP_DISTANCE_SQ: f32 = 1.5 * 1.5;
const CAMERA_JUMP_MIN_COS: f32 = 0.965_925_8; // cos(15 deg)
const PROJECTION_DIFF_TOLERANCE: f32 = 0.05;
const EXPOSURE_EV_TOLERANCE: f32 = 0.25;

#[derive(Clone, Copy, Debug)]
pub(super) struct ReflectionCadenceSnapshot {
    consumer_camera: Entity,
    consumer_view: RenderViewId,
    consumer_target: RenderTarget,
    extent: Extent2d,
    plane_origin: Vec3,
    plane_normal: Vec3,
    reflection_layer_exclude: RenderLayers,
    main_layers: RenderLayers,
    exclusions: u64,
    camera_eye: Vec3,
    camera_forward: Vec3,
    camera_up: Vec3,
    projection: Mat4,
    exposure_ev: f32,
    geometry_cut_revision: Option<u64>,
    lighting_cut_revision: Option<u64>,
}

impl ReflectionCadenceSnapshot {
    fn matches_without_invalidation(self, previous: Self) -> bool {
        if self.exclusions != previous.exclusions
            || self.consumer_camera != previous.consumer_camera
            || self.consumer_view != previous.consumer_view
            || self.consumer_target != previous.consumer_target
            || self.extent != previous.extent
            || self.reflection_layer_exclude != previous.reflection_layer_exclude
            || self.main_layers != previous.main_layers
            || self.geometry_cut_revision != previous.geometry_cut_revision
            || self.lighting_cut_revision != previous.lighting_cut_revision
        {
            return false;
        }
        let plane_delta_sq = (self.plane_origin - previous.plane_origin).length_squared();
        if !plane_delta_sq.is_finite() || plane_delta_sq > PLANE_ORIGIN_TOLERANCE_SQ {
            return false;
        }
        if self.plane_normal.dot(previous.plane_normal) < PLANE_NORMAL_MIN_DOT {
            return false;
        }
        let eye_delta_sq = (self.camera_eye - previous.camera_eye).length_squared();
        if !eye_delta_sq.is_finite() || eye_delta_sq > CAMERA_JUMP_DISTANCE_SQ {
            return false;
        }
        if self.camera_forward.dot(previous.camera_forward) < CAMERA_JUMP_MIN_COS
            || self.camera_up.dot(previous.camera_up) < CAMERA_JUMP_MIN_COS
        {
            return false;
        }
        if (self.exposure_ev - previous.exposure_ev).abs() > EXPOSURE_EV_TOLERANCE {
            return false;
        }
        let current_cols = self.projection.to_cols_array();
        let prev_cols = previous.projection.to_cols_array();
        current_cols
            .into_iter()
            .zip(prev_cols)
            .all(|(a, b)| (a - b).abs() <= PROJECTION_DIFF_TOLERANCE)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct ReflectionCadenceState {
    pub(super) snapshot: ReflectionCadenceSnapshot,
    pub(super) skipped_frames: u32,
}

impl ReflectionCadenceState {
    pub(super) fn can_skip(self, current: ReflectionCadenceSnapshot, interval: u32) -> bool {
        interval > 1
            && self.skipped_frames.saturating_add(1) < interval
            && current.matches_without_invalidation(self.snapshot)
    }
}

pub(super) fn capture_cadence_snapshot(
    world: &World,
    main: &ExtractedView,
    rig: &WaterPlanarReflectionRig3d,
    exclusions: &CameraEntityExclusions3d,
) -> Option<ReflectionCadenceSnapshot> {
    let mapping = main.mapping_3d()?;
    let camera_eye = mapping.camera_world_position()?;
    let basis = mapping.world_to_view_normal_matrix()?.transpose();
    let projection = mapping.view_to_clip_matrix()?;
    let plane_normal = rig.plane_normal.try_normalize()?;
    let camera_forward = (-basis.z_axis).try_normalize()?;
    let camera_up = basis.y_axis.try_normalize()?;
    let main_camera = world
        .get::<Camera>(main.camera_entity)
        .and_then(Camera::pbr)
        .copied()
        .unwrap_or_default();
    let main_layers = RenderLayers::from_mask(main.view_layers);
    let exposure_ev = if main_camera.exposure.is_finite() {
        main_camera.exposure.clamp(-32.0, 32.0)
    } else {
        0.0
    };
    let geometry_cut_revision = main_camera
        .history_cut
        .into_iter()
        .chain(world.get::<CameraCut3d>(main.camera_entity).copied())
        .map(CameraCut3d::revision)
        .max();
    let lighting_cut_revision = world
        .get::<CameraLightingCut3d>(main.camera_entity)
        .copied()
        .map(CameraLightingCut3d::revision);
    if !camera_eye.is_finite() || !rig.plane_origin.is_finite() || !projection.is_finite() {
        return None;
    }
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut canonical: Vec<_> = exclusions.0.iter().copied().collect();
    canonical.sort_unstable();
    let mut hash = DefaultHasher::new();
    canonical.hash(&mut hash);
    Some(ReflectionCadenceSnapshot {
        exclusions: hash.finish(),
        consumer_camera: main.camera_entity,
        consumer_view: main.id,
        consumer_target: main.target,
        extent: rig.target.extent(),
        plane_origin: rig.plane_origin,
        plane_normal,
        reflection_layer_exclude: rig.reflection_layer_exclude,
        main_layers,
        camera_eye,
        camera_forward,
        camera_up,
        projection,
        exposure_ev,
        geometry_cut_revision,
        lighting_cut_revision,
    })
}
