//! Acoustic obstruction from the committed 3D collision world.

use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime,
};
use nara_audio::{
    AUDIO_PLUGIN_ID, AudioClockMode, AudioListener3d, AudioOcclusion3d, AudioPlayer,
    AudioSpatialSet, SpatialAudio3d, select_audio_listener_3d,
};
use nara_core::Vec3;
use nara_ecs::{
    Component, Entity, Has, IntoScheduleConfigs, Query, Res, SystemParam, With,
    bevy_ecs::{entity_disabling::Disabled, query::Allow},
};
use nara_physics3d::{
    CharacterController3d, CharacterMotor3d, CollisionGroups3d, CollisionLayerMask,
    PHYSICS_3D_PLUGIN_ID, PhysicsBodyOwner3d, PhysicsQueryFilter3d, PhysicsWorld3d,
};
use nara_reflect::Schema;
use nara_scene::spatial::{ChildOf, GlobalTransform3d, SPATIAL_3D_PLUGIN_ID, SpatialSet};

use crate::ragdoll::{Ragdoll3d, RagdollBodies3d};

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
    /// Exclude the emitter's nearest ancestor body (including itself) and owned ragdoll proxies.
    pub ignore_source_body: bool,
    /// Exclude the listener's nearest ancestor body (including itself) and owned ragdoll proxies.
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
/// Gameplay emitters use fixed time. Realtime emitters use frame time and the latest committed
/// collision world, including during gameplay pause.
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
            update_gameplay_occlusion
                .in_set(FixedUpdateSet::Finalize)
                .after(SpatialSet::AfterFixed)
                .before(AudioSpatialSet),
        )?
        .add_systems(
            CoreStage::Last,
            update_realtime_occlusion.before(AudioSpatialSet),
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
        Option<&'static AudioPlayer>,
    ),
    With<SpatialAudio3d>,
>;

#[derive(SystemParam)]
struct OcclusionUpdate<'w, 's> {
    bodies: OcclusionBodies<'w, 's>,
    listeners: Query<'w, 's, (Entity, &'static GlobalTransform3d), With<AudioListener3d>>,
    emitters: Emitters<'w, 's>,
}

fn update_gameplay_occlusion(time: Res<FixedTime>, mut update: OcclusionUpdate) {
    update.run(AudioClockMode::Gameplay, time.delta().as_secs_f32());
}

fn update_realtime_occlusion(time: Res<RealTime>, mut update: OcclusionUpdate) {
    update.run(AudioClockMode::Realtime, time.delta_seconds());
}

impl OcclusionUpdate<'_, '_> {
    fn run(&mut self, clock: AudioClockMode, dt: f32) {
        let listener = select_audio_listener_3d(self.listeners.iter())
            .map(|(entity, global)| (global.translation(), self.bodies.for_endpoint(entity)));
        for (entity, mut occlusion, global, probe, player) in &mut self.emitters {
            if player.map_or(AudioClockMode::Gameplay, |player| player.clock_mode) != clock {
                continue;
            }
            let target = match (listener, global) {
                (Some((origin, listener_body)), Some(global)) => {
                    let probe = probe.copied().unwrap_or_default();
                    let source_body = if probe.ignore_source_body {
                        self.bodies.for_endpoint(entity)
                    } else {
                        EndpointBody::default()
                    };
                    let listener_body = if probe.ignore_listener_body {
                        listener_body
                    } else {
                        EndpointBody::default()
                    };
                    self.bodies.probe_factor(
                        origin,
                        global.translation(),
                        probe,
                        listener_body,
                        source_body,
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
}

#[derive(Clone, Copy, Default)]
struct EndpointBody {
    body: Option<Entity>,
    owner: Option<Entity>,
}

type Ancestors<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static ChildOf>,
        Option<&'static Ragdoll3d>,
        Has<Disabled>,
        Has<CharacterMotor3d>,
        Has<CharacterController3d>,
    ),
    Allow<Disabled>,
>;

#[derive(SystemParam)]
struct OcclusionBodies<'w, 's> {
    physics: Res<'w, PhysicsWorld3d>,
    ancestors: Ancestors<'w, 's>,
    owners: Query<'w, 's, &'static PhysicsBodyOwner3d>,
    ragdoll_bodies: Option<Res<'w, RagdollBodies3d>>,
}

impl OcclusionBodies<'_, '_> {
    fn for_endpoint(&self, entity: Entity) -> EndpointBody {
        let parent = |entity| self.ancestors.get(entity).ok()?.0.map(ChildOf::parent);
        let tagged_owner = |body| self.owners.get(body).ok().map(|tag| tag.0);
        let mut body = None;
        let mut proxy_owner = None;
        let mut character = None;
        let mut rig = None;
        let mut current = Some(entity);
        let mut ahead = current;
        while let Some(entity) = current {
            let Ok((link, ragdoll, disabled, motor, controller)) = self.ancestors.get(entity)
            else {
                break;
            };
            if !disabled {
                if body.is_none() && self.physics.body_pose(entity).is_some() {
                    body = Some(entity);
                }
                if proxy_owner.is_none() {
                    proxy_owner = self
                        .ragdoll_bodies
                        .as_deref()
                        .and_then(|bodies| bodies.body(entity))
                        .and_then(tagged_owner);
                }
                if ragdoll.is_some_and(|ragdoll| ragdoll.enabled) {
                    rig.get_or_insert(entity);
                }
                // A nearer collider can be attached to the same root as the ragdoll.
                if (motor || controller) && link.is_none() {
                    character = Some(entity);
                }
                if body.is_some() && proxy_owner.is_some() {
                    break;
                }
            }
            current = link.map(ChildOf::parent);
            ahead = ahead.and_then(parent).and_then(parent);
            if current == ahead {
                break;
            }
        }
        EndpointBody {
            body,
            // The proxy's explicit owner and the rig's hierarchy take precedence over an
            // owner tag on the nearest collider, which may belong to a shared scene body.
            owner: proxy_owner
                .or(character)
                .or(rig)
                .or_else(|| body.and_then(tagged_owner)),
        }
    }

    fn probe_factor(
        &self,
        origin: Vec3,
        source: Vec3,
        probe: AudioOcclusionProbe3d,
        listener_body: EndpointBody,
        source_body: EndpointBody,
    ) -> f32 {
        let offset = source - origin;
        let Some(direction) = offset.try_normalize() else {
            return 0.0;
        };
        let distance = offset.length();
        let filter = PhysicsQueryFilter3d {
            exclude: source_body.body,
            exclude_entities: [listener_body.body, None, None, None],
            groups: Some(CollisionGroups3d {
                memberships: CollisionLayerMask::ALL,
                filters: probe.collision_mask,
            }),
            ..Default::default()
        };
        let include = |hit| {
            !self.owners.get(hit).is_ok_and(|tag| {
                let owner = Some(tag.0);
                source_body.owner == owner || listener_body.owner == owner
            })
        };
        let hit = |offset| {
            self.physics
                .intersects_ray_with_predicate(
                    origin + offset,
                    direction,
                    distance,
                    filter,
                    include,
                )
                .unwrap_or(false)
        };
        let radius = probe.spread_radius;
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
}
