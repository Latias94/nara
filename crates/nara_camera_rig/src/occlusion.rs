//! Per-camera occlusion probes run after rig and director poses have been published.

use nara_app::{FixedTime, VirtualTime};
use nara_core::Vec3;
use nara_ecs::{
    Component, Entity, Query, Res, ResMut, Resource, Without, bevy_ecs::entity::EntityHashSet,
};
use nara_render_data::{Camera, CameraBinding, RenderLayers};
pub use nara_render_data_3d::{
    CameraOcclusionFade3d, OcclusionFadeViewPolicy, ViewOcclusionFades3d,
};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

/// Add alongside [CameraOcclusionFade3d] on a PBR camera to keep a subject visible.
#[derive(Component, Copy, Clone, Debug, PartialEq)]
pub struct CameraOcclusionTarget3d {
    pub target: Entity,
    /// World-space offset from the subject origin. Defaults to chest height.
    pub target_offset: Vec3,
}

impl CameraOcclusionTarget3d {
    #[must_use]
    pub const fn new(target: Entity) -> Self {
        Self {
            target,
            target_offset: Vec3::new(0.0, 0.9, 0.0),
        }
    }
}

/// Excludes an entity from all rig probes, including explicit hit lists.
#[derive(Component, Default, Copy, Clone, Debug, PartialEq, Eq)]
pub struct CameraOcclusionIgnore3d;

/// Optional camera component for custom probes, including games without physics.
/// Replace the list before camera extraction (or exact fixed camera solve). Its presence
/// overrides Rapier even when empty. All entries still pass the rig's layer and ignore filters.
#[derive(Component, Default, Clone, Debug, PartialEq, Eq)]
pub struct CameraOcclusionHits3d(pub Vec<Entity>);

/// Advances one camera's opacity table from a complete set of eligible hits. Duplicates
/// count once. Absent entities recover to opaque. A speed of zero snaps both transitions.
/// Callers supplying their own hits are responsible for filtering and clearing retired cameras.
/// Explicit view overrides and other cameras remain untouched.
pub fn step_camera_occlusion_fades(
    fades: &mut ViewOcclusionFades3d,
    camera: Entity,
    fade: &CameraOcclusionFade3d,
    hits: impl IntoIterator<Item = Entity>,
    dt: f32,
) {
    if !fade.enabled {
        fades.clear_camera(camera);
        return;
    }
    fades.set_camera_policy(camera, fade.view_policy());
    let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
    let step = if fade.fade_speed.is_finite() && fade.fade_speed > 0.0 {
        (fade.fade_speed * dt).min(1.0)
    } else {
        1.0
    };
    let target = if fade.fade_opacity.is_finite() {
        fade.fade_opacity.clamp(0.0, 1.0)
    } else {
        1.0
    };
    let mut entering: EntityHashSet = hits.into_iter().filter(|&e| e != camera).collect();
    let mut changes = Vec::new();
    if let Some(previous) = fades.camera_fades(camera) {
        for (&entity, &current) in previous {
            let goal = if entering.remove(&entity) {
                target
            } else {
                1.0
            };
            let next = goal.clamp(current - step, current + step);
            if next != current {
                changes.push((
                    entity,
                    if goal == 1.0 && next >= 1.0 - 1e-4 {
                        1.0
                    } else {
                        next
                    },
                ));
            }
        }
    }
    for (entity, opacity) in changes {
        fades.set_camera_fade(camera, entity, opacity);
    }
    for entity in entering {
        fades.set_camera_fade(camera, entity, target.max(1.0 - step));
    }
}

// Only retire cameras previously controlled by this rig. Other systems can use the same table.
#[derive(Default, Resource)]
pub(crate) struct ManagedCameras {
    cameras: EntityHashSet,
    last_step: Option<(u64, u64)>,
}

type ProbeCameras<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static Camera,
        &'static GlobalTransform,
        &'static CameraOcclusionFade3d,
        &'static CameraOcclusionTarget3d,
        Option<&'static CameraOcclusionHits3d>,
        Option<&'static CameraBinding>,
        Option<&'static InheritedVisibility>,
    ),
>;

pub(crate) fn update_fades(
    cameras: ProbeCameras,
    transforms: Query<&GlobalTransform>,
    candidates: Query<Option<&RenderLayers>, Without<CameraOcclusionIgnore3d>>,
    (clock, fixed, now): (Res<VirtualTime>, Res<FixedTime>, Res<nara_app::RealTime>),
    (mut managed, mut fades): (ResMut<ManagedCameras>, ResMut<ViewOcclusionFades3d>),
    #[cfg(feature = "physics-3d")] poses: Res<nara_render_data::CameraPresentationPoses>,
    #[cfg(feature = "physics-3d")] physics: Option<Res<nara_physics3d::PhysicsWorld3d>>,
) {
    managed.cameras.retain(|&camera| {
        if cameras.contains(camera) {
            return true;
        }
        fades.clear_camera(camera);
        false
    });
    // Resampling still retires invalid hits and cameras, without spending time twice.
    let step = (now.frame, fixed.tick());
    let dt = if managed.last_step.replace(step) == Some(step) {
        0.
    } else if fixed.is_exact_frame() {
        fixed.delta().as_secs_f32()
    } else {
        clock.delta_seconds()
    };
    for (camera, view, eye, fade, subject, explicit, binding, visibility) in &cameras {
        managed.cameras.insert(camera);
        let Ok(target) = transforms.get(subject.target) else {
            fades.clear_camera(camera);
            continue;
        };
        if !fade.enabled || view.pbr().is_none() || !view.is_active(binding, visibility, false) {
            fades.clear_camera(camera);
            continue;
        }
        let eligible = |&entity: &Entity| {
            entity != camera
                && entity != subject.target
                && candidates.get(entity).is_ok_and(|layers| {
                    fade.layer_mask
                        .intersects(layers.copied().unwrap_or_default())
                })
        };
        // Despawned and newly excluded objects must never linger during recovery.
        if let Some(previous) = fades.camera_fades(camera) {
            let stale: Vec<_> = previous.keys().copied().filter(|e| !eligible(e)).collect();
            for entity in stale {
                fades.remove_camera_fade(camera, entity);
            }
        }
        let queried;
        let hits = if let Some(hits) = explicit {
            hits.0.as_slice()
        } else {
            #[cfg(feature = "physics-3d")]
            {
                queried = physics.as_deref().map_or_else(Vec::new, |world| {
                    probe(
                        world,
                        poses.resolve(camera, eye).translation.into(),
                        target.translation() + subject.target_offset,
                        fade.probe_radius,
                    )
                });
            }
            #[cfg(not(feature = "physics-3d"))]
            {
                let _ = (eye, target);
                queried = Vec::new();
            }
            queried.as_slice()
        };
        step_camera_occlusion_fades(
            &mut fades,
            camera,
            fade,
            hits.iter().copied().filter(eligible),
            dt,
        );
    }
}

#[cfg(feature = "physics-3d")]
fn probe(
    world: &nara_physics3d::PhysicsWorld3d,
    start: Vec3,
    end: Vec3,
    radius: f32,
) -> Vec<Entity> {
    use nara_core::{Mat3, Quat};
    use nara_physics3d::{Collider3d, PhysicsPose3d, PhysicsQueryFilter3d};
    let offset = end - start;
    let length = offset.length();
    if !length.is_finite() {
        return Vec::new();
    }
    let filter = PhysicsQueryFilter3d::default();
    if radius.is_finite() && radius > 0.0 && length <= 1e-4 {
        return world
            .overlap_shape(
                &Collider3d::Sphere { radius },
                PhysicsPose3d::new(start, Quat::IDENTITY),
                filter,
            )
            .unwrap_or_default();
    }
    if length <= f32::EPSILON {
        return Vec::new();
    }
    let direction = offset / length;
    if radius.is_finite() && radius > 0.0 {
        // The swept volume of a sphere is exactly a capsule. Overlap returns all hits,
        // including colliders already intersecting the camera end of the sweep.
        let shape = Collider3d::CapsuleY {
            half_height: length * 0.5,
            radius,
        };
        // Preserve small transverse components even when dot(Y, direction) rounds to one.
        let x = direction.any_orthonormal_vector();
        let basis = Mat3::from_cols(x, direction, x.cross(direction));
        let pose = PhysicsPose3d::new(start + offset * 0.5, Quat::from_mat3(&basis));
        world
            .overlap_shape(&shape, pose, filter)
            .unwrap_or_default()
    } else {
        world
            .cast_ray_all(start, direction, length, filter)
            .unwrap_or_default()
            .into_iter()
            .map(|hit| hit.entity)
            .collect()
    }
}
