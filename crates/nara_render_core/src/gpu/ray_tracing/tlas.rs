use std::{collections::HashSet, sync::Arc};

use super::{
    BlasMeshKey, BlasPool, RtGeometryMeta, RtGeometryMetaTable, RtSceneError, TlasInstanceDesc,
};
use crate::gpu::{GpuContext, GpuEpoch};

#[derive(Clone)]
pub struct RtSceneInstance {
    pub blas_id: BlasMeshKey,
    /// Row-major local-to-world transform in the current (rebased) world.
    pub transform: [[f32; 4]; 3],
    pub mask: u8,
    pub flags: u8,
    pub meta: RtGeometryMeta,
}

/// A TLAS and its matching metadata allocation are always published as one unit.
#[non_exhaustive]
pub struct RtSceneResources {
    pub epoch: GpuEpoch,
    pub tlas: wgpu::Tlas,
    pub meta_buffer: wgpu::Buffer,
    pub instance_count: u32,
    pub blas_count: u32,
    pub generation: u64,
    /// Exact metadata capacity plus estimated TLAS and unique referenced BLAS storage.
    pub vram_bytes: u64,
}

pub type RtSceneSnapshot = Arc<RtSceneResources>;

/// Publish once for all views and effects. Remove the resource for an empty scene.
#[derive(Clone, nara_ecs::Resource)]
pub struct ActiveRtScene(pub RtSceneSnapshot);

impl ActiveRtScene {
    pub fn snapshot(&self, epoch: GpuEpoch) -> Option<RtSceneSnapshot> {
        Self::usable(self.0.epoch, self.0.instance_count, epoch).then(|| self.0.clone())
    }

    pub(super) fn usable(scene: GpuEpoch, count: u32, device: GpuEpoch) -> bool {
        scene == device && count > 0
    }
}

struct Slot {
    scene: RtSceneSnapshot,
    table: RtGeometryMetaTable,
}

impl Slot {
    fn new(gpu: &GpuContext, capacity: u32) -> Self {
        let table = RtGeometryMetaTable::new(gpu.device(), capacity);
        let tlas = gpu.device().create_tlas(&wgpu::CreateTlasDescriptor {
            label: Some("nara_rt_scene_tlas"),
            max_instances: capacity,
            flags: wgpu::AccelerationStructureFlags::PREFER_FAST_BUILD,
            update_mode: wgpu::AccelerationStructureUpdateMode::Build,
        });
        Self {
            scene: Arc::new(RtSceneResources {
                epoch: gpu.epoch(),
                tlas,
                meta_buffer: table.buffer().clone(),
                instance_count: 0,
                blas_count: 0,
                generation: 0,
                vram_bytes: 0,
            }),
            table,
        }
    }
}

/// Reuses two generations so the currently published scene may remain live during rebuilds.
#[derive(Default)]
pub struct TlasBuilder {
    slots: Vec<Slot>,
    generation: u64,
}

impl TlasBuilder {
    pub(super) fn capacity(limits: &wgpu::Limits, count: usize) -> Result<u32, RtSceneError> {
        // 0x00ff_ffff is a legal last index, so the count can reach 2^24.
        let cap = u64::from(limits.max_tlas_instance_count.min(1 << 24)).min(
            limits
                .max_buffer_size
                .min(limits.max_storage_buffer_binding_size)
                / size_of::<RtGeometryMeta>() as u64,
        );
        if count == 0 || count as u64 > cap {
            return Err(RtSceneError::Capacity);
        }
        Ok((count as u32).next_power_of_two().min(cap as u32))
    }

    pub(super) fn descriptor(instance: &RtSceneInstance) -> Result<TlasInstanceDesc, RtSceneError> {
        let desc = TlasInstanceDesc::new(instance.transform, instance.mask, instance.flags)?;
        desc.validate_wgpu_flags()?;
        Ok(desc)
    }

    /// Record pending BLAS and TLAS builds together. Trace later on this encoder or
    /// submit it before subsequent consumers. Keep the snapshot until submission.
    /// If recording is abandoned, discard the pool along with the unsubmitted scene.
    pub fn build(
        &mut self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
        pool: &mut BlasPool,
        instances: &[RtSceneInstance],
    ) -> Result<RtSceneSnapshot, RtSceneError> {
        if !gpu.supports_inline_ray_query() {
            return Err(RtSceneError::Unsupported);
        }
        let capacity = Self::capacity(&gpu.device().limits(), instances.len())?;
        let mut unique = HashSet::new();
        let mut blas_bytes = 0;
        let mut records = Vec::with_capacity(instances.len());
        for (index, i) in instances.iter().enumerate() {
            let descriptor = Self::descriptor(i)?;
            let (blas, bytes) = pool.lookup(gpu.epoch(), &i.blas_id)?;
            if unique.insert(&i.blas_id) {
                blas_bytes += bytes;
            }
            records.push(descriptor.to_wgpu_instance(blas, index as u32)?);
        }
        self.slots.retain(|slot| {
            slot.scene.epoch == gpu.epoch() && slot.scene.tlas.get().len() >= instances.len()
        });
        let reusable = self
            .slots
            .iter_mut()
            .position(|slot| Arc::get_mut(&mut slot.scene).is_some());
        let mut slot =
            reusable.map_or_else(|| Slot::new(gpu, capacity), |i| self.slots.swap_remove(i));
        let scene = Arc::get_mut(&mut slot.scene).expect("exclusive build slot");
        for (index, record) in records.into_iter().enumerate() {
            scene.tlas[index] = Some(record);
        }
        for index in instances.len()..scene.instance_count as usize {
            scene.tlas[index] = None;
        }
        slot.table
            .upload(gpu.queue(), instances.iter().map(|i| i.meta));
        pool.encode(encoder, &scene.tlas);
        self.generation = self.generation.wrapping_add(1);
        scene.generation = self.generation;
        scene.instance_count = instances.len() as u32;
        scene.blas_count = unique.len() as u32;
        // Budget one 64-byte instance record and one 64-byte BVH node per TLAS slot.
        scene.vram_bytes =
            slot.table.vram_bytes() + scene.tlas.get().len() as u64 * 128 + blas_bytes;
        let snapshot = slot.scene.clone();
        // External readers retain older slots independently until their last use.
        if self.slots.len() == 2 {
            self.slots.remove(0);
        }
        self.slots.push(slot);
        Ok(snapshot)
    }
}
