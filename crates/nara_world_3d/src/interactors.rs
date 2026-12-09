use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_core::Vec3;
use nara_ecs::{Entity, IntoScheduleConfigs, IntoSystem, Query, Res, ResMut, SystemSet};
use nara_render_3d::Camera3d;
use nara_render_core::gpu::GpuContext;
use nara_scene::spatial::{GlobalTransform3d, SpatialSet};

pub use nara_render_data::world3d::{
    GpuWorldInteractor3d, InteractorShape3d, MAX_WORLD_INTERACTORS, WorldInteractor3d,
    WorldInteractorState3d,
};

/// World3d's authoritative interactor sampling and velocity reset consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct WorldInteractorExtractSet;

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
        self.len = state.rows().len() as u32;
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
        // Keep sampling and reset consumption in one scheduled system.
        extract_world_interactors
            .pipe(clear_velocity_resets)
            .in_set(WorldInteractorExtractSet)
            .after(SpatialSet::PostUpdate),
    )?;
    Ok(())
}

/// Samples shared interactor components. Order consumers of the authoritative state after
/// [`WorldInteractorExtractSet`].
pub fn extract_world_interactors(
    time: Res<VirtualTime>,
    cameras: Query<(Entity, &Camera3d, &GlobalTransform3d)>,
    interactors: Query<(Entity, &WorldInteractor3d, &GlobalTransform3d)>,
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
    state.extract(&origins, time.delta_seconds(), interactors.iter());
}

fn clear_velocity_resets(mut interactors: Query<(&mut WorldInteractor3d, &GlobalTransform3d)>) {
    // Clear every sampled candidate, including those culled from the GPU rows.
    for (mut interactor, transform) in &mut interactors {
        if interactor.reset_velocity && interactor.enabled && transform.affine().is_finite() {
            interactor.reset_velocity = false;
        }
    }
}
