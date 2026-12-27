use super::*;
use crate::{
    ParticleAttractor3d as Attractor, ParticleCollider3d as Collider, ParticleInteractions3d,
};
use nara_ecs::Resource;

pub const MAX_PARTICLE_INTERACTORS: usize = 128;
/// Signed distances in unit-volume coordinates, laid out X-major as binary16.
/// Replace the immutable samples to publish a different field.
#[derive(Resource, Clone)]
pub struct StaticSdfVolume3d {
    pub dimensions: [u32; 3],
    pub samples: Arc<[u16]>,
    pub world_to_uv: Mat4,
}
#[derive(Clone, Copy, Pod, Zeroable)]
#[repr(C)]
pub(super) struct Interactor {
    a: [f32; 4],
    b: [f32; 4],
    c: [f32; 4],
    kind: [u32; 4],
}
const _: () = assert!(size_of::<Interactor>() == 64);
impl Interactor {
    fn collider(item: Collider) -> Self {
        let (kind, a, b) = match item {
            Collider::Sphere { center, radius } => {
                (0, center.extend(nonnegative(radius)), Vec3::ZERO)
            }
            Collider::Plane { normal, distance } => {
                (1, normal.normalize_or(Vec3::Y).extend(distance), Vec3::ZERO)
            }
            Collider::Box {
                center,
                half_extents,
            } => (2, center.extend(0.), half_extents.abs()),
            Collider::Capsule { start, end, radius } => (3, start.extend(nonnegative(radius)), end),
        };
        Self {
            a: a.to_array(),
            b: b.extend(0.).to_array(),
            kind: [kind, 0, 0, 0],
            ..Self::zeroed()
        }
    }
    fn attractor(item: Attractor) -> Self {
        let (kind, a, b, strength) = match item {
            Attractor::Point {
                position,
                radius,
                strength,
            } => (4, position.extend(radius), Vec3::ZERO, strength),
            Attractor::Directional {
                direction,
                strength,
            } => (
                5,
                direction.normalize_or_zero().extend(0.),
                Vec3::ZERO,
                strength,
            ),
            Attractor::Vortex {
                center,
                axis,
                radius,
                strength,
            } => (
                6,
                center.extend(radius),
                axis.normalize_or(Vec3::Y),
                strength,
            ),
        };
        Self {
            a: a.to_array(),
            b: b.extend(strength).to_array(),
            kind: [kind, 0, 0, 0],
            ..Self::zeroed()
        }
    }
}
#[derive(Default)]
pub(super) struct Snapshot {
    query: CachedQuery<(Entity, &'static ParticleInteractions3d)>,
    owners: Vec<Entity>,
    pub records: Vec<Interactor>,
    pub sdf: Option<StaticSdfVolume3d>,
}
impl Snapshot {
    pub fn capture(&mut self, w: &World) {
        self.sdf = w.get_resource::<StaticSdfVolume3d>().cloned();
        self.owners.clear();
        self.owners.extend(self.query.iter(w).map(|r| r.0));
        self.owners.sort_unstable();
        self.records.clear();
        for e in &self.owners {
            let settings = w.get::<ParticleInteractions3d>(*e).unwrap();
            self.records.extend(
                settings
                    .colliders
                    .iter()
                    .copied()
                    .map(Interactor::collider)
                    .chain(
                        settings
                            .attractors
                            .iter()
                            .copied()
                            .map(Interactor::attractor),
                    )
                    .filter(|r| r.a.iter().chain(&r.b).all(|v| v.is_finite()))
                    .take(MAX_PARTICLE_INTERACTORS - self.records.len()),
            );
            if self.records.len() == MAX_PARTICLE_INTERACTORS {
                break;
            }
        }
    }
}
pub(super) struct FieldsGpu {
    pub buffer: wgpu::Buffer,
    pub sdf: wgpu::TextureView,
    resident: Option<StaticSdfVolume3d>,
    capture: u64,
    pub sampler: wgpu::Sampler,
}
impl FieldsGpu {
    pub fn new(device: &wgpu::Device) -> Self {
        Self {
            capture: 0,
            buffer: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some(LABEL),
                size: 64 * MAX_PARTICLE_INTERACTORS as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }),
            sdf: volume(device, [1; 3]),
            resident: None,
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
        }
    }
    pub fn upload(
        &mut self,
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        snapshot: &Snapshot,
        capture: u64,
    ) -> Result<(), WgpuRenderError> {
        if self.capture == capture {
            return Ok(());
        }
        if !snapshot.records.is_empty() {
            ctx.write_buffer(&self.buffer, 0, bytemuck::cast_slice(&snapshot.records));
        }
        if let Some(s) = &snapshot.sdf {
            let dims = s.dimensions;
            let limit = ctx.device().limits().max_texture_dimension_3d;
            if dims.iter().any(|&n| n == 0 || n > limit)
                || dims
                    .into_iter()
                    .try_fold(1usize, |n, x| n.checked_mul(x as usize))
                    != Some(s.samples.len())
                || !s.world_to_uv.is_finite()
                || s.world_to_uv.determinant() == 0.
            {
                return Err(WgpuRenderError::InvalidTarget("invalid particle SDF"));
            }
            if self
                .resident
                .as_ref()
                .is_none_or(|r| r.dimensions != dims || !Arc::ptr_eq(&s.samples, &r.samples))
            {
                self.sdf = volume(ctx.device(), dims);
                let texture = self.sdf.texture();
                ctx.queue().write_texture(
                    texture.as_image_copy(),
                    bytemuck::cast_slice(&s.samples),
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(dims[0] * 2),
                        rows_per_image: Some(dims[1]),
                    },
                    texture.size(),
                );
                self.resident = Some(s.clone());
            }
        } else if self.resident.take().is_some() {
            self.sdf = volume(ctx.device(), [1; 3]);
        }
        self.capture = capture;
        Ok(())
    }
}
fn volume(
    device: &wgpu::Device,
    [width, height, depth_or_array_layers]: [u32; 3],
) -> wgpu::TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("particle SDF"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: wgpu::TextureFormat::R16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        })
        .create_view(&Default::default())
}
