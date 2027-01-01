use super::*;
use nara_core::Affine3A;
use nara_ecs::{Entity, Query, Res, ResMut, Resource, SystemParam};
use nara_render_data::{
    Camera, CameraPresentationPoses, ViewVolumeWeights, VolumeObserver, VolumeWeight,
};
use nara_render_frame::{CameraViewIdentity, RenderViewId, view_values::MergedCameraViews};
use nara_scene::{
    EntityIdentity, EntityOrderKey, SpatialRoots,
    spatial::{GlobalTransform, InheritedVisibility},
};
use std::{cmp::Reverse, collections::HashMap};

#[derive(Clone, Copy, Debug)]
pub struct VolumeCandidate {
    pub entity: Entity,
    pub order: EntityOrderKey,
    pub exempt: bool,
    pub volume: AtmosphereVolume,
    pub pose: Affine3A,
}
impl VolumeCandidate {
    fn order_key(&self) -> (Reverse<i32>, EntityOrderKey, u64) {
        (
            Reverse(self.volume.priority),
            self.order,
            self.entity.to_bits(),
        )
    }

    fn sample(&self, point: Vec3, domain: bool) -> Option<VolumeWeight> {
        if self.exempt != domain {
            return None;
        }
        Some(VolumeWeight {
            entity: self.entity,
            priority: self.volume.priority,
            weight: self.weight(point)?,
        })
    }

    fn weight(&self, point: Vec3) -> Option<f32> {
        let v = self.volume;
        if !v.enabled || !self.pose.is_finite() || v.validate_schema().is_err() {
            return None;
        }
        let pose = self.pose.as_daffine3();
        let delta = point.as_dvec3() - pose.translation;
        let mut basis = pose.matrix3;
        let mut scale = Vec3::ZERO.as_dvec3();
        for i in 0..3 {
            let axis = basis.col_mut(i);
            scale[i] = axis.length();
            *axis = axis.try_normalize()?;
        }
        for i in 0..3 {
            if basis.col(i).dot(basis.col((i + 1) % 3)).abs() > 1e-5 {
                return None;
            }
        }
        let zero = Vec3::ZERO.as_dvec3();
        let distance = match v.shape {
            VolumeShape::Box { half_extents } => ((basis.inverse() * delta).abs()
                - half_extents.as_dvec3() * scale)
                .max(zero)
                .length(),
            VolumeShape::Obb {
                half_extents,
                rotation,
            } => {
                // Entity scale acts after the local rotation. The resulting world-space
                // edges can be oblique, so clamping the local coordinates is not a
                // Euclidean closest-point query. Test face projections and their edges.
                let rotation = rotation.as_dquat().normalize();
                let half = half_extents.as_dvec3();
                let inverse = pose.matrix3.inverse();
                let local = rotation.conjugate() * (inverse * delta);
                if local.abs().cmple(half).all() {
                    return Some(1.);
                }
                let axes = [Vec3::X, Vec3::Y, Vec3::Z]
                    .map(|axis| pose.matrix3 * (rotation * axis.as_dvec3()));
                let mut best = f64::INFINITY;
                for i in 0..3 {
                    let j = (i + 1) % 3;
                    let k = (i + 2) % 3;
                    let normal = axes[j].cross(axes[k]).try_normalize()?;
                    for sign in [-1., 1.] {
                        let face = axes[i] * (sign * half[i]);
                        let distance = (delta - face).dot(normal);
                        let projection =
                            rotation.conjugate() * (inverse * (delta - normal * distance));
                        if projection[j].abs() <= half[j] && projection[k].abs() <= half[k] {
                            best = best.min(distance.abs());
                        }
                        for side in [-1., 1.] {
                            let edge = delta - face - axes[j] * (side * half[j]);
                            let along = (edge.dot(axes[k]) / axes[k].length_squared())
                                .clamp(-half[k], half[k]);
                            best = best.min((edge - axes[k] * along).length());
                        }
                    }
                }
                best
            }
            VolumeShape::Sphere { radius } => {
                if scale.max_element() - scale.min_element() > 1e-5 * scale.max_element() {
                    return None;
                }
                (delta.length() - f64::from(radius) * scale.x).max(0.)
            }
        };
        if distance == 0. {
            return Some(1.);
        }
        if distance >= f64::from(v.blend_distance) {
            return None;
        }
        let u = 1. - distance / f64::from(v.blend_distance);
        let w = match v.curve {
            VolumeCurve::Linear => u,
            VolumeCurve::Smoothstep => u * u * (3. - 2. * u),
        } as f32;
        (w > 0.).then_some(w)
    }
}
/// The domain flag is the inherited OriginExempt value of the observer.
pub fn evaluate_volumes(
    point: Vec3,
    domain: bool,
    candidates: &[VolumeCandidate],
    out: &mut Vec<VolumeWeight>,
) {
    out.clear();
    if !point.is_finite() {
        return;
    }
    let mut hits: Vec<_> = candidates
        .iter()
        .filter_map(|c| Some((c.order_key(), c.sample(point, domain)?)))
        .collect();
    hits.sort_unstable_by_key(|(key, hit)| (*key, Reverse(hit.weight.to_bits())));
    out.extend(hits.into_iter().map(|(_, hit)| hit));
}

type VolumeRow = (
    Entity,
    &'static AtmosphereVolume,
    &'static GlobalTransform,
    Option<&'static EntityIdentity>,
    Option<&'static InheritedVisibility>,
);
/// Collects visible volumes with the same inherited coordinate domains as the view publisher.
#[derive(SystemParam)]
pub struct VolumeCandidates<'w, 's> {
    roots: SpatialRoots<'w, 's>,
    volumes: Query<'w, 's, VolumeRow>,
}
impl VolumeCandidates<'_, '_> {
    pub fn collect_into(&mut self, out: &mut Vec<VolumeCandidate>) {
        out.clear();
        out.extend(
            self.volumes
                .iter()
                .filter(|(_, v, _, _, visible)| v.enabled && visible.is_none_or(|v| v.get()))
                .map(|(entity, &volume, pose, id, _)| VolumeCandidate {
                    entity,
                    volume,
                    pose: pose.affine(),
                    order: EntityOrderKey::new(entity, id),
                    exempt: self.roots.is_exempt(entity),
                }),
        );
    }
}
/// Per-extraction declarations for manual producers. Insert before AtmosphereSet::Weights.
#[derive(Resource, Default)]
pub struct ViewVolumeObservers(pub HashMap<RenderViewId, VolumeObserver>);

pub(crate) fn publish_weights(
    frame: Option<Res<MergedCameraViews>>,
    (mut candidates, mut scratch): (VolumeCandidates, nara_ecs::Local<Vec<VolumeCandidate>>),
    cameras: Query<(&Camera, &CameraViewIdentity<Camera>, &GlobalTransform)>,
    presentation: Res<CameraPresentationPoses>,
    mut roots: SpatialRoots,
    mut observers: ResMut<ViewVolumeObservers>,
    mut out: ResMut<ViewVolumeWeights>,
) {
    let Some(frame) = frame else {
        out.begin(0);
        out.finish();
        observers.0.clear();
        return;
    };
    if !nara_ecs::DetectChanges::is_changed(&frame) {
        observers.0.clear();
        return;
    }
    out.begin(frame.generation);
    candidates.collect_into(&mut scratch);
    // One candidate per entity. Filtering preserves this total order for every eye.
    scratch.sort_unstable_by_key(VolumeCandidate::order_key);
    for &(id, entity) in &frame.cameras {
        let observer = observers.0.get(&id).copied().unwrap_or_else(|| {
            let Ok((_, identity, global)) = cameras.get(entity) else {
                return VolumeObserver::Disabled;
            };
            if identity.id() != Some(id) {
                return VolumeObserver::Disabled;
            }
            VolumeObserver::Eye {
                position: presentation.resolve(entity, global).translation.into(),
                exempt: roots.is_exempt(entity),
            }
        });
        let weights = out.buffer(id, observer);
        if let VolumeObserver::Eye { position, exempt } = observer
            && position.is_finite()
        {
            weights.extend(scratch.iter().filter_map(|c| c.sample(position, exempt)));
        }
    }
    out.finish();
    observers.0.clear();
}

#[test]
fn duplicate_public_candidates_are_ordered_by_weight_after_identity() {
    let entity = Entity::PLACEHOLDER;
    let a = VolumeCandidate {
        entity,
        order: EntityOrderKey::new(entity, None),
        exempt: false,
        volume: AtmosphereVolume::default(),
        pose: Affine3A::IDENTITY,
    };
    let b = VolumeCandidate {
        pose: Affine3A::from_translation(Vec3::X * 1.5),
        ..a
    };
    for candidates in [[a, b], [b, a]] {
        let mut out = Vec::new();
        evaluate_volumes(Vec3::ZERO, false, &candidates, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!((out[0].weight, out[1].weight), (1., 0.5));
    }
}
