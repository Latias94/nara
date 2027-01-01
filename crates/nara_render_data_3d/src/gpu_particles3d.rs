use nara_asset::{AssetProductRef, AssetSlot, image::ImageAsset, model::MeshAsset};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{
    Component, Entity,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_reflect::{ComponentCodecError, Schema, SchemaValue};
use nara_render_data::{GpuParticleDimension, GpuParticlePlayback};
pub use nara_scene::components::VfxBlendMode;
use nara_scene::spatial::Transform;
#[cfg(feature = "runtime")]
use {
    nara_app::VirtualTime,
    nara_ecs::{Query, Res},
    std::sync::{Arc, Weak},
};
pub const MAX_GPU_PARTICLES_PER_EMITTER: u32 = nara_render_data::particles::MAX_GPU_POOL_SIZE;

#[derive(Clone, Copy, Debug, Default, PartialEq, SchemaValue)]
pub enum GpuParticleSpawnShape3d {
    #[default]
    #[schema(discriminant = 0)]
    Point,
    #[schema(discriminant = 1)]
    Box { half_extents: Vec3 },
    #[schema(discriminant = 2)]
    Sphere { radius: f32 },
    /// An annulus in the emitter's local XZ plane, sampled uniformly by area.
    #[schema(discriminant = 3)]
    Ring {
        inner_radius: f32,
        outer_radius: f32,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, SchemaValue)]
pub enum GpuParticleRenderer3d {
    #[default]
    #[schema(discriminant = 0)]
    Billboard,
    /// Indexed triangles with a local +Y resting normal.
    #[schema(discriminant = 1)]
    Mesh,
    /// Screen-aligned sprites in row-major order, with frame zero at the top left.
    #[schema(discriminant = 2)]
    Atlas {
        columns: u32,
        rows: u32,
        /// Choose a stable, random starting frame for each birth.
        random_frame: bool,
        /// Frames per second. Zero holds the starting frame.
        frame_rate: f32,
    },
}

impl GpuParticleRenderer3d {
    pub fn validate(self) -> Result<(), ComponentCodecError> {
        if let Self::Atlas {
            columns,
            rows,
            frame_rate,
            ..
        } = self
        {
            if columns == 0 || rows == 0 || columns.checked_mul(rows).is_none() {
                return Err(ComponentCodecError::invalid_field(
                    "renderer",
                    "a nonempty atlas grid whose frame count fits in u32",
                ));
            }
            nonnegative_field("renderer.frame_rate", frame_rate)?;
        }
        Ok(())
    }
}

/// Runtime mesh override. Product, handle, and inline meshes resolve through the asset system.
#[derive(Clone, Debug, Component)]
pub struct GpuParticleMesh3d(pub AssetSlot<MeshAsset>);

/// Runtime atlas image override. Atlas coverage is taken from the image's alpha channel.
#[derive(Clone, Debug, Component)]
pub struct GpuParticleAtlas3d(pub AssetSlot<ImageAsset>);

#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct GpuParticleWorldInteraction3d {
    pub collide_terrain_field: bool,
    pub float_on_hydrology: bool,
    /// Total time on terrain or ice, including the final fade. Zero expires on contact.
    pub settle_lifetime_seconds: f32,
    /// Accelerate aging on surfaces above freezing, moderated by the snow and frost cover.
    pub melt_on_warm_surface: bool,
    /// Fraction of the rotation from the mesh's current up direction to the contact normal.
    pub rest_normal_align: f32,
    /// How quickly a floating particle approaches the water velocity, in inverse seconds.
    pub flow_drag: f32,
    /// Minimum solid ice thickness in meters. Open water always has zero thickness.
    pub ice_thickness_threshold: f32,
}

impl Default for GpuParticleWorldInteraction3d {
    fn default() -> Self {
        Self {
            collide_terrain_field: false,
            float_on_hydrology: false,
            settle_lifetime_seconds: 6.0,
            melt_on_warm_surface: false,
            rest_normal_align: 1.0,
            flow_drag: 4.0,
            ice_thickness_threshold: 0.03,
        }
    }
}

impl GpuParticleWorldInteraction3d {
    pub fn validate(self) -> Result<(), ComponentCodecError> {
        nonnegative_field(
            "world_interaction.settle_lifetime_seconds",
            self.settle_lifetime_seconds,
        )?;
        nonnegative_field("world_interaction.flow_drag", self.flow_drag)?;
        nonnegative_field(
            "world_interaction.ice_thickness_threshold",
            self.ice_thickness_threshold,
        )?;
        if !(0.0..=1.0).contains(&self.rest_normal_align) {
            return Err(ComponentCodecError::invalid_field(
                "world_interaction.rest_normal_align",
                "a value in 0..=1",
            ));
        }
        Ok(())
    }
}

use crate::validation::nonnegative_field;

/// World-space GPU particle simulation. The emitter's affine transform places spawn positions;
/// its orientation rotates initial velocities. Gravity is world-space.
#[derive(Clone, Copy, Debug, Component, Schema)]
#[schema(
    id = "nara.GpuParticleEmitter3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial,
    validate = Self::validate
)]
#[require(Transform, GpuParticleSpawnClock, GpuParticlePlayback)]
#[component(on_add = attach_emitter_3d, on_remove = detach_playback)]
pub struct GpuParticleEmitter3d {
    pub max_particles: u32,
    pub spawn_rate: f32,
    /// Number emitted at the beginning of each playback stream.
    pub initial_burst: u32,
    /// After the initial burst, only explicit burst requests emit new particles.
    pub one_shot: bool,
    pub lifetime_range: Vec2,
    pub spawn_shape: GpuParticleSpawnShape3d,
    pub initial_velocity: Vec3,
    pub velocity_spread: Vec3,
    pub gravity: Vec3,
    pub drag: f32,
    pub renderer: GpuParticleRenderer3d,
    /// Authored mesh product for `Mesh`. A `GpuParticleMesh3d` on the entity takes precedence.
    pub mesh: Option<AssetProductRef>,
    /// Authored image for `Atlas`. A `GpuParticleAtlas3d` on the entity takes precedence.
    pub atlas_texture: Option<AssetProductRef>,
    /// Local axis scale for mesh geometry, multiplied by the lifetime size curve.
    pub mesh_scale: Vec3,
    /// World-axis angular velocity range at birth, in radians per second.
    pub angular_velocity_min: Vec3,
    pub angular_velocity_max: Vec3,
    pub aerodynamic_drag: f32,
    pub flutter_lift: f32,
    pub curl_turbulence_strength: f32,
    /// Spatial frequency of the curl field, in radians per meter.
    pub curl_turbulence_scale: f32,
    /// Coupling to the continuous global wind field.
    pub wind_influence: f32,
    pub world_interaction: GpuParticleWorldInteraction3d,
    pub start_size: f32,
    pub end_size: f32,
    pub start_color: Color,
    pub end_color: Color,
    pub blend: VfxBlendMode,
    /// The camera whose opaque depth drives collisions. An unavailable camera disables collisions.
    #[schema(skip)]
    pub collision_camera: Option<Entity>,
    pub restitution: f32,
    /// Tangential velocity lost on collision, in `0..=1`.
    pub collision_friction: f32,
    /// Fade distance in world units at intersections with opaque surfaces.
    pub soft_depth: f32,
}

fn attach_emitter_3d(world: DeferredWorld<'_>, context: HookContext) {
    GpuParticleDimension::ThreeD.attach(world, context.entity);
}

fn detach_playback(world: DeferredWorld<'_>, context: HookContext) {
    GpuParticleDimension::ThreeD.detach(world, context.entity);
}

impl Default for GpuParticleEmitter3d {
    fn default() -> Self {
        Self {
            max_particles: 16_384,
            spawn_rate: 1000.0,
            initial_burst: 0,
            one_shot: false,
            lifetime_range: Vec2::new(1.0, 2.0),
            spawn_shape: GpuParticleSpawnShape3d::Point,
            initial_velocity: Vec3::Y,
            velocity_spread: Vec3::splat(0.5),
            gravity: -Vec3::Y * 2.0,
            drag: 0.1,
            renderer: GpuParticleRenderer3d::Billboard,
            mesh: None,
            atlas_texture: None,
            mesh_scale: Vec3::ONE,
            angular_velocity_min: Vec3::ZERO,
            angular_velocity_max: Vec3::ZERO,
            aerodynamic_drag: 0.0,
            flutter_lift: 0.0,
            curl_turbulence_strength: 0.0,
            curl_turbulence_scale: 1.0,
            wind_influence: 0.0,
            world_interaction: GpuParticleWorldInteraction3d::default(),
            start_size: 0.08,
            end_size: 0.02,
            start_color: Color::WHITE,
            end_color: Color::rgba(1.0, 1.0, 1.0, 0.0),
            blend: VfxBlendMode::Alpha,
            collision_camera: None,
            restitution: 0.35,
            collision_friction: 0.2,
            soft_depth: 0.1,
        }
    }
}

impl GpuParticleEmitter3d {
    pub fn capacity(self) -> u32 {
        self.max_particles.min(MAX_GPU_PARTICLES_PER_EMITTER)
    }

    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        use crate::validation::{color, require, unit};
        unit("collision_friction", self.collision_friction)?;
        unit("restitution", self.restitution)?;
        require(
            "lifetime_range",
            self.lifetime_range.is_finite()
                && self.lifetime_range.x > 0.0
                && self.lifetime_range.x <= self.lifetime_range.y,
            "ordered positive finite lifetimes",
        )?;
        let shape_valid = match self.spawn_shape {
            GpuParticleSpawnShape3d::Point => true,
            GpuParticleSpawnShape3d::Box { half_extents } => {
                half_extents.is_finite() && half_extents.min_element() >= 0.0
            }
            GpuParticleSpawnShape3d::Sphere { radius } => radius.is_finite() && radius >= 0.0,
            GpuParticleSpawnShape3d::Ring {
                inner_radius,
                outer_radius,
            } => outer_radius.is_finite() && (0.0..=outer_radius).contains(&inner_radius),
        };
        require(
            "spawn_shape",
            shape_valid,
            "finite nonnegative dimensions and ordered radii",
        )?;
        require(
            "initial_velocity",
            self.initial_velocity.is_finite(),
            "a finite velocity",
        )?;
        require("gravity", self.gravity.is_finite(), "a finite acceleration")?;
        require(
            "velocity_spread",
            self.velocity_spread.is_finite() && self.velocity_spread.min_element() >= 0.0,
            "finite nonnegative spreads",
        )?;
        color("start_color", self.start_color)?;
        color("end_color", self.end_color)?;
        self.renderer.validate()?;
        self.world_interaction.validate()?;
        if !self.mesh_scale.is_finite() || self.mesh_scale.min_element() <= 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "mesh_scale",
                "finite positive axis scales",
            ));
        }
        if !self.angular_velocity_min.is_finite()
            || !self.angular_velocity_max.is_finite()
            || self
                .angular_velocity_min
                .cmpgt(self.angular_velocity_max)
                .any()
        {
            return Err(ComponentCodecError::invalid_field(
                "angular_velocity_min",
                "finite angular velocity bounds in ascending order",
            ));
        }
        for (field, value) in [
            ("spawn_rate", self.spawn_rate),
            ("drag", self.drag),
            ("start_size", self.start_size),
            ("end_size", self.end_size),
            ("soft_depth", self.soft_depth),
            ("aerodynamic_drag", self.aerodynamic_drag),
            ("flutter_lift", self.flutter_lift),
            ("curl_turbulence_strength", self.curl_turbulence_strength),
            ("curl_turbulence_scale", self.curl_turbulence_scale),
            ("wind_influence", self.wind_influence),
        ] {
            nonnegative_field(field, value)?;
        }
        Ok(())
    }
}

#[cfg(any(
    feature = "authoring",
    feature = "cooked",
    feature = "runtime",
    feature = "serde"
))]
impl nara_scene::components::SceneAssetLinks for GpuParticleEmitter3d {
    fn visit_asset_links(&self, visit: &mut nara_scene::components::SceneAssetLinkVisitor<'_>) {
        if let Some(mesh) = self.mesh {
            visit("mesh", mesh, nara_asset::NpakEntryKind::Mesh);
        }
        if let Some(image) = self.atlas_texture {
            visit("atlas_texture", image, nara_asset::NpakEntryKind::Image);
        }
    }
}

#[derive(Clone, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct GpuParticleSpawnClock {
    #[cfg(feature = "runtime")]
    identity: Weak<()>,
    #[cfg(feature = "runtime")]
    emission: nara_render_data::EmissionState,
    pub total: u32,
    pub current: u32,
    pub elapsed_seconds: f64,
    pub delta_seconds: f32,
}

#[cfg(feature = "runtime")]
pub fn advance(
    time: Res<VirtualTime>,
    mut emitters: Query<(
        &GpuParticleEmitter3d,
        &mut GpuParticlePlayback,
        &mut GpuParticleSpawnClock,
    )>,
) {
    for (emitter, mut playback, mut clock) in &mut emitters {
        let generation = playback.generation(GpuParticleDimension::ThreeD);
        if clock.identity.as_ptr() != Arc::as_ptr(generation) {
            *clock = GpuParticleSpawnClock {
                identity: Arc::downgrade(generation),
                ..Default::default()
            };
        }
        clock.current = 0;
        clock.delta_seconds = 0.0;
        let capacity = emitter.capacity();
        if !playback.is_playing() || capacity == 0 || time.delta.is_zero() {
            continue;
        }
        let delta = time.delta.as_secs_f64();
        let rate = if emitter.one_shot || !emitter.spawn_rate.is_finite() {
            0.0
        } else {
            emitter
                .spawn_rate
                .clamp(0.0, MAX_GPU_PARTICLES_PER_EMITTER as f32 * 1024.0)
        };
        let batch = clock.emission.advance_gpu(
            delta,
            rate,
            capacity,
            emitter.initial_burst,
            playback.take_burst(GpuParticleDimension::ThreeD),
        );
        clock.elapsed_seconds += delta;
        clock.delta_seconds = batch.dt;
        clock.current = batch.spawn_count;
        clock.total = clock.total.wrapping_add(clock.current);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gpu_particle_renderer_round_trips_in_schema_v1() {
        assert_eq!(GpuParticleEmitter3d::type_schema().unwrap().version.0, 1);
        assert_eq!(
            GpuParticleEmitter3d::default().renderer,
            GpuParticleRenderer3d::Billboard
        );
        for renderer in [
            GpuParticleRenderer3d::Billboard,
            GpuParticleRenderer3d::Mesh,
            GpuParticleRenderer3d::Atlas {
                columns: 8,
                rows: 4,
                random_frame: true,
                frame_rate: 24.0,
            },
        ] {
            let emitter = GpuParticleEmitter3d {
                renderer,
                ..Default::default()
            };
            let encoded = emitter.encode_component().unwrap();
            assert_eq!(
                GpuParticleEmitter3d::decode_component((&encoded).into())
                    .unwrap()
                    .renderer,
                renderer
            );
        }
        for (columns, rows, frame_rate) in [
            (0, 2, 0.0),
            (2, 0, 0.0),
            (u32::MAX, 2, 1.0),
            (1, 1, -1.0),
            (1, 1, f32::INFINITY),
        ] {
            assert!(
                GpuParticleRenderer3d::Atlas {
                    columns,
                    rows,
                    random_frame: false,
                    frame_rate
                }
                .validate()
                .is_err()
            );
        }
    }

    #[test]
    fn gpu_particle_world_interaction_round_trips_and_rejects_invalid_values() {
        let world_interaction = GpuParticleWorldInteraction3d {
            collide_terrain_field: true,
            float_on_hydrology: true,
            settle_lifetime_seconds: 12.0,
            melt_on_warm_surface: true,
            rest_normal_align: 0.4,
            flow_drag: 3.0,
            ice_thickness_threshold: 0.15,
        };
        let emitter = GpuParticleEmitter3d {
            world_interaction,
            ..Default::default()
        };
        let encoded = emitter.encode_component().unwrap();
        assert_eq!(
            GpuParticleEmitter3d::decode_component((&encoded).into())
                .unwrap()
                .world_interaction,
            world_interaction
        );
        for incorrect in [
            GpuParticleWorldInteraction3d {
                settle_lifetime_seconds: -0.1,
                ..world_interaction
            },
            GpuParticleWorldInteraction3d {
                rest_normal_align: 1.1,
                ..world_interaction
            },
            GpuParticleWorldInteraction3d {
                flow_drag: f32::NAN,
                ..world_interaction
            },
            GpuParticleWorldInteraction3d {
                ice_thickness_threshold: -1.0,
                ..world_interaction
            },
        ] {
            assert!(incorrect.validate().is_err());
            assert!(
                GpuParticleEmitter3d {
                    world_interaction: incorrect,
                    ..emitter
                }
                .encode_component()
                .is_err()
            );
        }
        assert!(
            GpuParticleEmitter3d {
                angular_velocity_min: Vec3::ONE,
                ..emitter
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn shared_controls_deliver_bursts_independently_and_survive_emitter_removal() {
        use GpuParticleDimension::{ThreeD, TwoD};
        use nara_ecs::World;
        use nara_render_data::{GpuParticleEmitter2d, GpuParticlePlaybackMode};
        use std::sync::Arc;

        let mut world = World::new();
        let mut initial = GpuParticlePlayback::default();
        initial.burst(2);
        let entity = world
            .spawn((
                GpuParticleEmitter2d::default(),
                GpuParticleEmitter3d::default(),
                initial,
            ))
            .id();
        let mut playback = world.get_mut::<GpuParticlePlayback>(entity).unwrap();
        let generation = Arc::clone(playback.generation(ThreeD));
        playback.burst(7);
        assert_eq!(playback.take_burst(TwoD), 9);
        assert_eq!(playback.take_burst(TwoD), 0);
        playback.pause();
        assert_eq!(playback.take_burst(ThreeD), 0);

        world.entity_mut(entity).remove::<GpuParticleEmitter2d>();
        let mut playback = world.get_mut::<GpuParticlePlayback>(entity).unwrap();
        assert!(Arc::ptr_eq(playback.generation(ThreeD), &generation));
        assert_eq!(playback.mode(), GpuParticlePlaybackMode::Paused);
        playback.play();
        assert_eq!(playback.take_burst(ThreeD), 9);
        playback.burst(3);

        world
            .entity_mut(entity)
            .insert(GpuParticleEmitter2d::default());
        let mut playback = world.get_mut::<GpuParticlePlayback>(entity).unwrap();
        assert_eq!(playback.take_burst(TwoD), 0);
        assert_eq!(playback.take_burst(ThreeD), 3);
    }

    #[test]
    fn struct_literal_3d_emitter_keeps_prequeued_bursts_when_2d_attaches_first() {
        use GpuParticleDimension::{ThreeD, TwoD};
        use nara_ecs::World;
        use nara_render_data::GpuParticleEmitter2d;

        // Construct via explicit struct literal without ever invoking `GpuParticleEmitter3d::default()`.
        let emitter_3d = GpuParticleEmitter3d {
            max_particles: 128,
            spawn_rate: 10.0,
            initial_burst: 0,
            one_shot: false,
            lifetime_range: Vec2::new(0.5, 1.0),
            spawn_shape: GpuParticleSpawnShape3d::Point,
            initial_velocity: Vec3::Y,
            velocity_spread: Vec3::ZERO,
            gravity: Vec3::ZERO,
            drag: 0.0,
            renderer: GpuParticleRenderer3d::Billboard,
            mesh: None,
            atlas_texture: None,
            mesh_scale: Vec3::ONE,
            angular_velocity_min: Vec3::ZERO,
            angular_velocity_max: Vec3::ZERO,
            aerodynamic_drag: 0.0,
            flutter_lift: 0.0,
            curl_turbulence_strength: 0.0,
            curl_turbulence_scale: 1.0,
            wind_influence: 0.0,
            world_interaction: GpuParticleWorldInteraction3d {
                collide_terrain_field: false,
                float_on_hydrology: false,
                settle_lifetime_seconds: 0.0,
                melt_on_warm_surface: false,
                rest_normal_align: 0.0,
                flow_drag: 0.0,
                ice_thickness_threshold: 0.0,
            },
            start_size: 1.0,
            end_size: 1.0,
            start_color: Color::WHITE,
            end_color: Color::WHITE,
            blend: VfxBlendMode::Alpha,
            collision_camera: None,
            restitution: 0.0,
            collision_friction: 0.0,
            soft_depth: 0.0,
        };
        let mut world = World::new();
        let mut initial = GpuParticlePlayback::default();
        initial.burst(4);
        let entity = world
            .spawn((GpuParticleEmitter2d::default(), emitter_3d, initial))
            .id();
        let mut playback = world.get_mut::<GpuParticlePlayback>(entity).unwrap();
        assert_eq!(playback.take_burst(TwoD), 4);
        assert_eq!(playback.take_burst(ThreeD), 4);
    }
}

#[test]
fn restitution_matches_the_normalized_collision_response() {
    for restitution in [-0.1, 1.01, f32::NAN] {
        assert!(
            GpuParticleEmitter3d {
                restitution,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
    }
}
