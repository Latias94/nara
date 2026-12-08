use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_core::Vec3;
use nara_ecs::{Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource};
use nara_render_3d::Camera3d;
use nara_render_core::gpu::GpuContext;
use nara_scene::spatial::{GlobalTransform3d, SpatialSet, Transform3d};

pub const MAX_WORLD_INTERACTORS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InteractorShape3d {
    Sphere {
        radius: f32,
    },
    /// Axis and dimensions are authored in local space.
    Capsule {
        half_height: f32,
        radius: f32,
        axis: Vec3,
    },
}

#[derive(Clone, Copy, Debug, Component)]
#[require(Transform3d)]
pub struct WorldInteractor3d {
    pub shape: InteractorShape3d,
    /// Extra influence distance in world units.
    pub radius_falloff: f32,
    pub bend_strength: f32,
    pub wake_strength: f32,
    /// Explicit world-space velocity, in units per virtual second.
    pub velocity_override: Option<Vec3>,
    /// Set to `true` on the frame an interactor teleports so finite-difference velocity is reset
    /// to zero instead of producing a teleport spike. Automatically cleared after extraction.
    pub reset_velocity: bool,
    pub enabled: bool,
}

impl Default for WorldInteractor3d {
    fn default() -> Self {
        Self {
            shape: InteractorShape3d::Sphere { radius: 0.5 },
            radius_falloff: 0.5,
            bend_strength: 1.0,
            wake_strength: 1.0,
            velocity_override: None,
            reset_velocity: false,
            enabled: true,
        }
    }
}

/// One 64-byte storage row. A sphere has zero axial half-height.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Pod, Zeroable)]
pub struct GpuWorldInteractor3d {
    pub position_radius: [f32; 4],
    pub axis_half_height: [f32; 4],
    /// XYZ world velocity and W bend strength.
    pub velocity_strength: [f32; 4],
    /// X extra falloff, Y wake strength, ZW reserved.
    pub params: [f32; 4],
}

#[derive(Default, Resource)]
pub struct WorldInteractorState3d {
    previous: HashMap<Entity, (Vec3, u64)>,
    candidates: Vec<(f32, Entity, GpuWorldInteractor3d)>,
    rows: Vec<GpuWorldInteractor3d>,
    generation: u64,
}

impl WorldInteractorState3d {
    pub fn rows(&self) -> &[GpuWorldInteractor3d] {
        &self.rows
    }
}

/// One fixed-capacity storage allocation shared by render consumers. Use `len` as the shader count.
pub struct WorldInteractorGpuBuffer {
    device: wgpu::Device,
    buffer: wgpu::Buffer,
    len: u32,
}

impl WorldInteractorGpuBuffer {
    pub fn new(gpu: &GpuContext) -> Self {
        let device = gpu.device().clone();
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_world_interactors"),
            size: (MAX_WORLD_INTERACTORS * size_of::<GpuWorldInteractor3d>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            device,
            buffer,
            len: 0,
        }
    }

    /// Upload once per world snapshot, before binding the buffer in water or foliage passes.
    pub fn upload(&mut self, gpu: &GpuContext, state: &WorldInteractorState3d) {
        if self.device != *gpu.device() {
            *self = Self::new(gpu);
        }
        self.len = state.rows.len() as u32;
        if !self.is_empty() {
            gpu.queue()
                .write_buffer(&self.buffer, 0, bytemuck::cast_slice(state.rows()));
        }
    }

    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.buffer
    }
    pub fn len(&self) -> u32 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<WorldInteractorState3d>()?.add_systems(
        CoreStage::PostUpdate,
        extract_world_interactors.after(SpatialSet::PostUpdate),
    )?;
    Ok(())
}

pub fn extract_world_interactors(
    time: Res<VirtualTime>,
    cameras: Query<(Entity, &Camera3d, &GlobalTransform3d)>,
    mut interactors: Query<(Entity, &mut WorldInteractor3d, &GlobalTransform3d)>,
    mut state: ResMut<WorldInteractorState3d>,
) {
    let mut origins: Vec<Vec3> = cameras
        .iter()
        .filter(|(_, camera, transform)| camera.enabled && transform.translation().is_finite())
        .map(|(_, _, transform)| transform.translation())
        .collect();
    if origins.is_empty() {
        origins.push(Vec3::ZERO);
    }
    state.extract(
        &origins,
        time.delta_seconds(),
        interactors
            .iter_mut()
            .map(|(entity, interactor, transform)| (entity, interactor.into_inner(), transform)),
    );
}

impl WorldInteractorState3d {
    fn extract<'a>(
        &mut self,
        origins: &[Vec3],
        dt: f32,
        interactors: impl Iterator<Item = (Entity, &'a mut WorldInteractor3d, &'a GlobalTransform3d)>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        self.candidates.clear();
        for (entity, interactor, transform) in interactors {
            let position = transform.translation();
            if !interactor.enabled || !transform.affine().is_finite() {
                continue;
            }
            let reset = std::mem::take(&mut interactor.reset_velocity);
            let previous = self.previous.insert(entity, (position, self.generation));
            let velocity = interactor.velocity_override.unwrap_or_else(|| {
                if reset {
                    Vec3::ZERO
                } else {
                    previous
                        .filter(|_| dt > 0.0)
                        .map_or(Vec3::ZERO, |(last, _)| (position - last) / dt)
                }
            });
            let row = pack(interactor, transform, velocity);
            let distance_sq = origins
                .iter()
                .map(|origin| position.distance_squared(*origin))
                .fold(f32::INFINITY, f32::min);
            self.candidates.push((distance_sq, entity, row));
        }
        self.previous
            .retain(|_, (_, generation)| *generation == self.generation);
        let order =
            |a: &(f32, Entity, _), b: &(f32, Entity, _)| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1));
        if self.candidates.len() > MAX_WORLD_INTERACTORS {
            self.candidates
                .select_nth_unstable_by(MAX_WORLD_INTERACTORS, order);
            self.candidates.truncate(MAX_WORLD_INTERACTORS);
        }
        self.candidates.sort_unstable_by(order);
        self.rows.clear();
        self.rows
            .extend(self.candidates.iter().map(|&(_, _, row)| row));
    }
}

fn pack(
    interactor: &WorldInteractor3d,
    transform: &GlobalTransform3d,
    velocity: Vec3,
) -> GpuWorldInteractor3d {
    let (radius, segment) = match interactor.shape {
        InteractorShape3d::Sphere { radius } => (radius, Vec3::ZERO),
        InteractorShape3d::Capsule {
            half_height,
            radius,
            axis,
        } => (
            radius,
            transform
                .affine()
                .transform_vector3(axis.normalize_or(Vec3::Y))
                * positive(half_height),
        ),
    };
    let velocity = if velocity.is_finite() {
        velocity
    } else {
        Vec3::ZERO
    };
    GpuWorldInteractor3d {
        position_radius: transform
            .translation()
            .extend(positive(radius * transform.scale().abs().max_element()))
            .to_array(),
        axis_half_height: segment
            .normalize_or(Vec3::Y)
            .extend(positive(segment.length()))
            .to_array(),
        velocity_strength: velocity
            .extend(positive(interactor.bend_strength))
            .to_array(),
        params: [
            positive(interactor.radius_falloff),
            positive(interactor.wake_strength),
            0.0,
            0.0,
        ],
    }
}

fn positive(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_velocity_and_packs_scaled_capsules_and_spheres() {
        let mut state = WorldInteractorState3d::default();
        let mut world = nara_ecs::World::new();
        let entity = world.spawn_empty().id();
        let mut interactor = WorldInteractor3d::default();
        state.extract(
            &[Vec3::ZERO],
            1.0,
            [(entity, &mut interactor, &GlobalTransform3d::IDENTITY)].into_iter(),
        );
        assert_eq!(state.rows()[0].axis_half_height, [0., 1., 0., 0.]);
        interactor.shape = InteractorShape3d::Capsule {
            half_height: 2.0,
            radius: 0.5,
            axis: Vec3::X,
        };
        let transform = GlobalTransform3d::from_transform(Transform3d {
            translation: Vec3::X,
            scale: Vec3::splat(2.0),
            ..Default::default()
        });
        state.extract(
            &[Vec3::ZERO],
            0.5,
            [(entity, &mut interactor, &transform)].into_iter(),
        );
        let row = state.rows()[0];
        assert_eq!(row.position_radius, [1., 0., 0., 1.]);
        assert_eq!(row.axis_half_height, [1., 0., 0., 4.]);
        assert_eq!(row.velocity_strength, [2., 0., 0., 1.]);
        // Teleport with reset_velocity suppresses velocity spike and clears the flag.
        let teleported = GlobalTransform3d::from_transform(Transform3d::from_xyz(100.0, 0.0, 0.0));
        interactor.reset_velocity = true;
        state.extract(
            &[Vec3::ZERO],
            0.5,
            [(entity, &mut interactor, &teleported)].into_iter(),
        );
        assert_eq!(state.rows()[0].velocity_strength, [0., 0., 0., 1.]);
        assert!(!interactor.reset_velocity);
        interactor.velocity_override = Some(Vec3::Y);
        state.extract(
            &[Vec3::ZERO],
            0.5,
            [(entity, &mut interactor, &transform)].into_iter(),
        );
        assert_eq!(state.rows()[0].velocity_strength, [0., 1., 0., 1.]);
    }

    #[test]
    fn bounds_rows_and_prioritizes_the_nearest() {
        let mut state = WorldInteractorState3d::default();
        let mut world = nara_ecs::World::new();
        let mut samples: Vec<_> = (0..100)
            .map(|index| {
                (
                    world.spawn_empty().id(),
                    WorldInteractor3d::default(),
                    GlobalTransform3d::from_transform(Transform3d::from_xyz(index as f32, 0., 0.)),
                )
            })
            .collect();
        state.extract(
            &[Vec3::X * 99.0],
            1.0,
            samples
                .iter_mut()
                .map(|(entity, interactor, transform)| (*entity, interactor, &*transform)),
        );
        assert_eq!(state.rows().len(), MAX_WORLD_INTERACTORS);
        assert_eq!(state.rows()[0].position_radius[0], 99.0);
        assert_eq!(state.rows()[63].position_radius[0], 36.0);
        // Split-screen multi-camera selection keeps nearest interactors from BOTH cameras!
        state.extract(
            &[Vec3::ZERO, Vec3::X * 99.0],
            1.0,
            samples
                .iter_mut()
                .map(|(entity, interactor, transform)| (*entity, interactor, &*transform)),
        );
        assert_eq!(state.rows().len(), MAX_WORLD_INTERACTORS);
        let mut first_two = [
            state.rows()[0].position_radius[0],
            state.rows()[1].position_radius[0],
        ];
        first_two.sort_by(f32::total_cmp);
        assert_eq!(first_two, [0.0, 99.0]);
        state.extract(&[Vec3::ZERO], 1.0, std::iter::empty());
        assert!(state.previous.is_empty() && state.rows().is_empty());
    }
}
