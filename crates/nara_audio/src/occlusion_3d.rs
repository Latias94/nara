//! Acoustic obstruction from the committed 3D collision world.

use crate::{
    AUDIO_PLUGIN_ID, AudioClockMode, AudioListener3d, AudioOcclusion3d, AudioPlayer,
    AudioSpatialSet, SpatialAudio3d, spatial::ordered_listener_3d,
};
use nara_app::{
    App, CoreStage, FixedTime, FixedUpdateSet, Plugin, PluginCategory, PluginDeclaration,
    PluginError, PluginId, RealTime,
};
use nara_core::Vec3;
use nara_ecs::{Allow, Disabled, Entity, Has, IntoScheduleConfigs, Query, Res, SystemParam, With};
use nara_physics3d::{
    CharacterController3d, CharacterMotor3d, CollisionGroups3d, CollisionLayerMask,
    PHYSICS_3D_PLUGIN_ID, PhysicsBodyOwner3d, PhysicsQueryFilter3d, PhysicsWorld3d,
};
use nara_scene::spatial::{
    AudioListenerPoses3d, ChildOf, GlobalTransform, SPATIAL_PLUGIN_ID, SpatialFixedSet, SpatialSet,
};

use nara_physics3d::PhysicsProxyLookup3d;

use crate::AudioOcclusionProbe3d;

pub const AUDIO_OCCLUSION_3D_PLUGIN_ID: PluginId =
    PluginId::new("nara.gameplay.audio-occlusion-3d");

/// Supplies occlusion factors for spatial audio emitters after physics and spatial propagation.
/// Gameplay emitters use fixed time. Realtime emitters use frame time and the latest committed
/// collision world, including during gameplay pause.
/// Install alongside `AudioPlugin`, `Physics3dPlugin`, and `SpatialPlugin`.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioOcclusion3dPlugin;

impl Plugin for AudioOcclusion3dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(AUDIO_OCCLUSION_3D_PLUGIN_ID, PluginCategory::Runtime)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::Checkpointable)
                .requires_plugins(&[AUDIO_PLUGIN_ID, PHYSICS_3D_PLUGIN_ID, SPATIAL_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        app.add_systems(
            CoreStage::FixedUpdate,
            update_gameplay_occlusion
                .in_set(FixedUpdateSet::Finalize)
                .in_set(SpatialFixedSet::GameplayOcclusion)
                .after(SpatialFixedSet::GameplayClock)
                .after(SpatialSet::PostRebaseRefresh)
                .before(AudioSpatialSet),
        )?
        .add_systems(
            CoreStage::Last,
            update_realtime_occlusion.before(AudioSpatialSet),
        )?;
        Ok(())
    }
}

type Emitters<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut AudioOcclusion3d,
        Option<&'static GlobalTransform>,
        Option<&'static AudioOcclusionProbe3d>,
        Option<&'static AudioPlayer>,
    ),
    With<SpatialAudio3d>,
>;

#[derive(SystemParam)]
struct OcclusionUpdate<'w, 's> {
    simulation: Option<Res<'w, nara_app::FixedSimulation>>,
    bodies: OcclusionBodies<'w, 's>,
    identities: Query<'w, 's, &'static nara_scene::EntityIdentity>,
    listeners: Query<'w, 's, (Entity, &'static GlobalTransform), With<AudioListener3d>>,
    listener_poses: Option<Res<'w, AudioListenerPoses3d>>,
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
        let listener = ordered_listener_3d(self.listeners.iter(), |e| self.identities.get(e).ok())
            .map(|(entity, global)| {
                let pose = self
                    .listener_poses
                    .as_ref()
                    .map_or(*global, |poses| poses.resolve(entity, global));
                (pose.translation(), self.bodies.for_endpoint(entity))
            });
        for (entity, mut occlusion, global, probe, player) in &mut self.emitters {
            if self.simulation.is_some() && !player.is_some_and(|p| p.virtualizes(true)) {
                continue;
            }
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
    proxies: PhysicsProxyLookup3d<'w, 's>,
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
            let Ok((link, disabled, motor, controller)) = self.ancestors.get(entity) else {
                break;
            };
            if !disabled {
                if body.is_none() && self.physics.body_pose(entity).is_some() {
                    body = Some(entity);
                }
                if proxy_owner.is_none() {
                    proxy_owner = self.proxies.body(entity).and_then(tagged_owner);
                }
                if self.proxies.is_root(entity) {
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
