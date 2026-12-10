//! Fixed-step acoustic obstruction from the committed 3D collision world.

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId,
};
use nara_audio::{
    AUDIO_PLUGIN_ID, AudioListener3d, AudioOcclusion3d, AudioSpatialSet, SpatialAudio3d,
    select_audio_listener_3d,
};
use nara_core::Vec3;
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Query, Res, With};
use nara_physics3d::{
    CollisionGroups3d, CollisionLayerMask, PHYSICS_3D_PLUGIN_ID, PhysicsQueryFilter3d,
    PhysicsWorld3d,
};
use nara_reflect::Schema;
use nara_scene::spatial::{ChildOf, GlobalTransform3d, SPATIAL_3D_PLUGIN_ID, SpatialSet};

pub const AUDIO_OCCLUSION_3D_PLUGIN_ID: PluginId =
    PluginId::new("nara.gameplay.audio-occlusion-3d");

/// Optional per-emitter settings for [`AudioOcclusion3dPlugin`].
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.AudioOcclusionProbe3d",
    version = 1,
    group = "Audio",
    default,
    authoring_initial
)]
pub struct AudioOcclusionProbe3d {
    /// Radius of a cross of four offset rays in the plane perpendicular to the listener–source
    /// line, in scene units. Zero casts only the center ray.
    #[schema(range(min_inclusive = 0.0))]
    pub spread_radius: f32,
    pub collision_mask: CollisionLayerMask,
    /// Exclude the nearest physics body in the emitter's ancestor chain, including itself.
    pub ignore_source_body: bool,
    /// Exclude the nearest physics body in the listener's ancestor chain, including itself.
    pub ignore_listener_body: bool,
}

impl Default for AudioOcclusionProbe3d {
    fn default() -> Self {
        Self {
            spread_radius: 0.0,
            collision_mask: CollisionLayerMask::ALL,
            ignore_source_body: true,
            ignore_listener_body: true,
        }
    }
}

/// Supplies occlusion factors for spatial audio emitters after physics and spatial propagation.
/// Install alongside `AudioPlugin`, `Physics3dPlugin`, and `Spatial3dPlugin`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioOcclusion3dPlugin;

impl Plugin for AudioOcclusion3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(AUDIO_OCCLUSION_3D_PLUGIN_ID, PluginCategory::Runtime)
                .requires_plugins(&[AUDIO_PLUGIN_ID, PHYSICS_3D_PLUGIN_ID, SPATIAL_3D_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        self.finish(app)?;
        app.add_systems(
            CoreStage::FixedUpdate,
            update_occlusion
                .in_set(FixedUpdateSet::Finalize)
                .after(SpatialSet::AfterFixed)
                .before(AudioSpatialSet),
        )?;
        Ok(())
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        nara_scene::register_builtin_scene_component::<AudioOcclusionProbe3d>(app).map_err(
            |error| PluginError::SetupFailed {
                plugin: AUDIO_OCCLUSION_3D_PLUGIN_ID,
                message: error.to_string(),
            },
        )
    }
}

type Emitters<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut AudioOcclusion3d,
        Option<&'static GlobalTransform3d>,
        Option<&'static AudioOcclusionProbe3d>,
    ),
    With<SpatialAudio3d>,
>;

fn update_occlusion(
    time: Res<FixedTime>,
    physics: Res<PhysicsWorld3d>,
    listeners: Query<(Entity, &GlobalTransform3d), With<AudioListener3d>>,
    parents: Query<&ChildOf>,
    mut emitters: Emitters,
) {
    let listener = select_audio_listener_3d(listeners.iter()).map(|(entity, global)| {
        (
            global.translation(),
            nearest_body(&physics, &parents, entity),
        )
    });
    let dt = time.delta().as_secs_f32();
    for (entity, mut occlusion, global, probe) in &mut emitters {
        let target = match (listener, global) {
            (Some((origin, listener_body)), Some(global)) => {
                let probe = probe.copied().unwrap_or_default();
                let filter = PhysicsQueryFilter3d {
                    exclude: if probe.ignore_source_body {
                        nearest_body(&physics, &parents, entity)
                    } else {
                        None
                    },
                    exclude_entities: [
                        listener_body.filter(|_| probe.ignore_listener_body),
                        None,
                        None,
                        None,
                    ],
                    groups: Some(CollisionGroups3d {
                        memberships: CollisionLayerMask::ALL,
                        filters: probe.collision_mask,
                    }),
                    ..Default::default()
                };
                probe_factor(
                    &physics,
                    origin,
                    global.translation(),
                    probe.spread_radius,
                    filter,
                )
            }
            _ => 0.0,
        };
        let current = if occlusion.occlusion_factor.is_finite() {
            occlusion.occlusion_factor.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let speed = if occlusion.smoothing_speed.is_finite() {
            occlusion.smoothing_speed
        } else {
            AudioOcclusion3d::default().smoothing_speed
        };
        // Zero smoothing speed requests an immediate response.
        let alpha = if speed > 0.0 {
            -(-speed * dt).exp_m1()
        } else {
            1.0
        };
        let next = current + (target - current) * alpha;
        let next = if (target - next).abs() < 1e-5 {
            target
        } else {
            next.clamp(0.0, 1.0)
        };
        if occlusion.occlusion_factor != next {
            occlusion.occlusion_factor = next;
        }
    }
}

fn nearest_body(
    physics: &PhysicsWorld3d,
    parents: &Query<&ChildOf>,
    entity: Entity,
) -> Option<Entity> {
    let parent = |entity| parents.get(entity).ok().map(ChildOf::parent);
    let mut current = Some(entity);
    let mut ahead = current;
    while let Some(entity) = current {
        if physics.body_pose(entity).is_some() {
            return Some(entity);
        }
        current = parent(entity);
        ahead = ahead.and_then(parent).and_then(parent);
        if current == ahead {
            break;
        }
    }
    None
}

fn probe_factor(
    physics: &PhysicsWorld3d,
    origin: Vec3,
    source: Vec3,
    radius: f32,
    filter: PhysicsQueryFilter3d,
) -> f32 {
    let offset = source - origin;
    let Some(direction) = offset.try_normalize() else {
        return 0.0;
    };
    let distance = offset.length();
    let hit = |offset| {
        physics
            .intersects_ray(origin + offset, direction, distance, filter)
            .unwrap_or(false)
    };
    if !radius.is_finite() || radius <= 0.0 {
        return u32::from(hit(Vec3::ZERO)) as f32;
    }
    let side = direction.any_orthonormal_vector();
    let right = side * radius;
    let up = direction.cross(side) * radius;
    [Vec3::ZERO, right, -right, up, -up]
        .into_iter()
        .filter(|&offset| hit(offset))
        .count() as f32
        / 5.0
}
