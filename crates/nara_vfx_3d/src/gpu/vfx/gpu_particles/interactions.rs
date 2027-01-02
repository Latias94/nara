use super::*;
use crate::{
    ParticleAttractor3d as Attractor, ParticleCollider3d as Collider, ParticleInteractions3d,
};
use nara_ecs::Resource;

pub const MAX_PARTICLE_INTERACTORS: usize = 128;

/// Admission of analytical colliders and attractors in one shared GPU particle capture.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ParticleInteractionStats {
    /// All inputs, including invalid entries and entries beyond the cap.
    pub submitted: usize,
    /// Valid records retained for the shader.
    pub applied: usize,
    /// Valid inputs excluded by the shared capacity limit.
    pub dropped: usize,
    /// Inputs containing a non-finite component.
    pub invalid: usize,
}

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
    // Translate only points and plane offsets. Extents, axes, radii and forces stay invariant.
    fn rebase(&mut self, anchor: Vec3) {
        let offset = |row: &mut [f32; 4]| {
            let local = (Vec3::from_slice(row).as_dvec3() - anchor.as_dvec3()).as_vec3();
            row[..3].copy_from_slice(&local.to_array());
        };
        match self.kind[0] {
            1 => {
                // Keep exact quarter-meter high/low normal and offset splits inside the
                // existing 64-byte record so oblique planes cancel cleanly in i32 on GPU.
                const EXACT_PLANE_LIMIT: f64 = 4_194_304.0;
                let normal = Vec3::from_slice(&self.a).as_dvec3();
                let offset = f64::from(self.a[3]) - normal.dot(anchor.as_dvec3());
                let n_hi = (normal * 4096.0).round() / 4096.0;
                let n_lo = (normal - n_hi).as_vec3();
                let s_hi = if offset.abs() < EXACT_PLANE_LIMIT {
                    (offset * 4.0).round() * 0.25
                } else {
                    f64::from(offset as f32)
                };
                let s_lo = (offset - s_hi) as f32;
                self.a[3] = s_hi as f32;
                self.b = [n_hi.x as f32, n_hi.y as f32, n_hi.z as f32, s_lo];
                self.c = [n_lo.x, n_lo.y, n_lo.z, 0.0];
            }
            5 => {}
            3 => {
                offset(&mut self.a);
                offset(&mut self.b);
            }
            _ => offset(&mut self.a),
        }
    }

    fn collider(item: Collider) -> Option<Self> {
        // Check inputs that clamping or normalization could turn into finite values.
        match item {
            Collider::Sphere { radius, .. } | Collider::Capsule { radius, .. }
                if !radius.is_finite() =>
            {
                return None;
            }
            Collider::Plane { normal, .. } if !normal.is_finite() => return None,
            _ => {}
        }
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
        (a.is_finite() && b.is_finite()).then_some(Self {
            a: a.to_array(),
            b: b.extend(0.).to_array(),
            kind: [kind, 0, 0, 0],
            ..Self::zeroed()
        })
    }
    fn attractor(item: Attractor) -> Option<Self> {
        match item {
            Attractor::Directional { direction, .. } if !direction.is_finite() => return None,
            Attractor::Vortex { axis, .. } if !axis.is_finite() => return None,
            _ => {}
        }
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
        (a.is_finite() && b.is_finite() && strength.is_finite()).then_some(Self {
            a: a.to_array(),
            b: b.extend(strength).to_array(),
            kind: [kind, 0, 0, 0],
            ..Self::zeroed()
        })
    }
}
#[derive(Default)]
pub(super) struct Snapshot {
    query: CachedQuery<(Entity, &'static ParticleInteractions3d)>,
    owners: Vec<Entity>,
    pub records: Vec<Interactor>,
    anchor: Vec3,
    pub sdf: Option<StaticSdfVolume3d>,
    pub sdf_basis: crate::vfx::rebase::SdfBasis,
}
impl Snapshot {
    pub(super) fn emitter_offset(&self, emitter: Vec3) -> Vec3 {
        (emitter.as_dvec3() - self.anchor.as_dvec3()).as_vec3()
    }

    pub fn capture(&mut self, w: &World, anchor: Vec3) -> ParticleInteractionStats {
        self.sdf = w.get_resource::<StaticSdfVolume3d>().cloned();
        if let Some(sdf) = &self.sdf {
            self.sdf_basis = crate::vfx::rebase::SdfBasis::capture(w, sdf);
        }
        self.owners.clear();
        self.owners.extend(self.query.iter(w).map(|r| r.0));
        self.owners.sort_unstable();
        self.records.clear();
        self.anchor = anchor;
        let mut stats = ParticleInteractionStats::default();
        // Shared simulation order is entity, then colliders, then attractors.
        // Continue validation past the cap so invalid and dropped stay disjoint.
        for e in &self.owners {
            let settings = w.get::<ParticleInteractions3d>(*e).unwrap();
            let colliders = settings.colliders.iter().copied().map(Interactor::collider);
            let attractors = settings
                .attractors
                .iter()
                .copied()
                .map(Interactor::attractor);
            for record in colliders.chain(attractors) {
                stats.submitted += 1;
                match record {
                    None => stats.invalid += 1,
                    Some(mut record) if self.records.len() < MAX_PARTICLE_INTERACTORS => {
                        record.rebase(anchor);
                        self.records.push(record)
                    }
                    Some(_) => stats.dropped += 1,
                }
            }
        }
        stats.applied = self.records.len();
        stats
    }
}

pub(super) struct FieldsGpu {
    fallbacks: [MeteredAllocation<wgpu::Texture>; 2],
    pub empty_field: wgpu::TextureView,
    pub empty_accumulation: wgpu::TextureView,
    pub empty_froxel_lut: wgpu::TextureView,
    pub buffer: PoolBuffer,
    dirty: nara_render_core::gpu::DirtyRangePolicy,
    neutral: Volume,
    resident: Option<(StaticSdfVolume3d, Volume)>,
    capture: u64,
    pub sampler: wgpu::Sampler,
    pub wind_sampler: wgpu::Sampler,
}
type Volume = (
    nara_render_core::gpu::MeteredAllocation<wgpu::Texture>,
    wgpu::TextureView,
);
impl FieldsGpu {
    pub(super) const BUFFER_BYTES: u64 = 64 * MAX_PARTICLE_INTERACTORS as u64;
    // One RGBA8 texel, one RGBA16F texel and the neutral R16F SDF.
    pub const MIN_BYTES: u64 = Self::BUFFER_BYTES + 4 + 8 + 2;

    pub fn resident_bytes(&self) -> u64 {
        Self::MIN_BYTES
            + self
                .resident
                .as_ref()
                .map_or(0, |(_, volume)| volume.0.bytes())
    }

    pub fn discard_sdf(&mut self) {
        self.resident = None;
    }

    pub(super) fn volume(&self) -> &Volume {
        self.resident
            .as_ref()
            .map_or(&self.neutral, |(_, volume)| volume)
    }
    pub(super) fn sdf(&self) -> Option<&StaticSdfVolume3d> {
        self.resident.as_ref().map(|(field, _)| field)
    }
    pub(super) fn sdf_residency(&self) -> nara_render_core::gpu::GpuAllocationId {
        self.volume().0.id()
    }

    pub fn new(
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        budget: &GpuByteBudget,
    ) -> Result<Self, WgpuRenderError> {
        let device = ctx.device();
        let desc = wgpu::TextureDescriptor {
            label: Some(LABEL),
            size: wgpu::Extent3d::default(),
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        };
        let field = ctx.uploads().create_texture(&desc, Some(budget))?;
        let empty = field.get(ctx.gpu_context().epoch())?;
        let froxel = ctx.uploads().create_texture(
            &wgpu::TextureDescriptor {
                dimension: wgpu::TextureDimension::D3,
                format: wgpu::TextureFormat::Rgba16Float,
                usage: wgpu::TextureUsages::STORAGE_BINDING,
                ..desc
            },
            Some(budget),
        )?;
        let lut = froxel.get(ctx.gpu_context().epoch())?;
        let neutral = volume(ctx, [1; 3], budget)?;
        Ok(Self {
            capture: 0,
            empty_field: empty.create_view(&Default::default()),
            empty_accumulation: empty.create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            }),
            empty_froxel_lut: lut.create_view(&Default::default()),
            fallbacks: [field, froxel],
            buffer: PoolBuffer::new(ctx, Self::BUFFER_BYTES, wgpu::BufferUsages::STORAGE, budget)?,
            dirty: Default::default(),
            neutral,
            resident: None,
            wind_sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                address_mode_u: wgpu::AddressMode::Repeat,
                address_mode_v: wgpu::AddressMode::Repeat,
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
            sampler: device.create_sampler(&wgpu::SamplerDescriptor {
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            }),
        })
    }
    pub fn upload(
        &mut self,
        ctx: &mut RenderFeature3dPrepare<'_, '_>,
        snapshot: &Snapshot,
        capture: u64,
        budget: &GpuByteBudget,
        required: u64,
    ) -> Result<(), WgpuRenderError> {
        self.buffer.retain(ctx);
        for texture in &self.fallbacks {
            ctx.uploads().retain_charge(texture);
        }
        if self.capture == capture {
            ctx.uploads().retain_charge(&self.volume().0);
            return Ok(());
        }
        if !snapshot.records.is_empty() {
            self.dirty
                .mark_elements::<Interactor>(0..snapshot.records.len());
            self.buffer.0.upload_metered(
                &mut ctx.uploads(),
                &snapshot.records,
                &mut self.dirty,
                Some(budget),
                |_| {},
            )?;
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
            let unchanged = self
                .sdf()
                .is_some_and(|r| r.dimensions == dims && Arc::ptr_eq(&s.samples, &r.samples));
            if self.sdf().is_none_or(|r| r.dimensions != dims) {
                // In-flight submissions retain their own charge. Drop the local lease on
                // peak pressure so the next capture can retry against the released budget.
                self.resident = if !fits(
                    budget,
                    required.saturating_add((s.samples.len() as u64).saturating_mul(2)),
                ) {
                    None
                } else {
                    match volume(ctx, dims, budget) {
                        Ok(volume) => Some((s.clone(), volume)),
                        Err(WgpuRenderError::Capacity(_) | WgpuRenderError::ByteBudget { .. }) => {
                            None
                        }
                        Err(error) => return Err(error),
                    }
                };
            }
            if let Some((field, (_, view))) = &mut self.resident {
                *field = s.clone();
                if !unchanged {
                    let texture = view.texture();
                    ctx.uploads().write_texture(
                        texture.as_image_copy(),
                        bytemuck::cast_slice(&s.samples),
                        wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(dims[0] * 2),
                            rows_per_image: Some(dims[1]),
                        },
                        texture.size(),
                    );
                }
            }
        } else {
            self.resident = None;
        }
        ctx.uploads().retain_charge(&self.volume().0);
        self.capture = capture;
        Ok(())
    }
}
fn volume(
    device: &mut RenderFeature3dPrepare<'_, '_>,
    [width, height, depth_or_array_layers]: [u32; 3],
    budget: &GpuByteBudget,
) -> Result<Volume, WgpuRenderError> {
    let texture = device.uploads().create_texture(
        &wgpu::TextureDescriptor {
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
            texture_binding_view_dimension: None,
        },
        Some(budget),
    )?;
    let view = texture
        .get(device.gpu_context().epoch())?
        .create_view(&Default::default());
    Ok((texture, view))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VfxBudgetDiagnostics;

    fn sphere(x: f32) -> Collider {
        Collider::Sphere {
            center: Vec3::X * x,
            radius: 1.0,
        }
    }

    #[test]
    fn shared_interactors_and_emitter_uniform_are_translation_invariant() {
        let capture = |anchor: Vec3| {
            let mut world = World::new();
            let center = anchor + Vec3::new(0.125, 0.25, -0.5);
            world.spawn(ParticleInteractions3d {
                colliders: vec![
                    Collider::Sphere {
                        center,
                        radius: 0.0005,
                    },
                    Collider::Plane {
                        normal: Vec3::Y,
                        distance: center.y,
                    },
                    Collider::Box {
                        center,
                        half_extents: Vec3::splat(0.2),
                    },
                    Collider::Capsule {
                        start: center,
                        end: center + Vec3::Z,
                        radius: 0.25,
                    },
                ],
                attractors: vec![
                    Attractor::Point {
                        position: center,
                        radius: 1.0,
                        strength: 2.0,
                    },
                    Attractor::Directional {
                        direction: Vec3::Z,
                        strength: 3.0,
                    },
                    Attractor::Vortex {
                        center,
                        axis: Vec3::Y,
                        radius: 0.5,
                        strength: 4.0,
                    },
                ],
                ..Default::default()
            });
            let mut snapshot = Snapshot::default();
            assert_eq!(snapshot.capture(&world, anchor).applied, 7);
            let mut params = Params::zeroed();
            params.emitter_minus_anchor[3] = 0.00025;
            params.set_interaction_origin(&snapshot, center);
            assert_eq!(params.emitter_minus_anchor, [0.125, 0.25, -0.5, 0.00025]);
            assert_eq!(snapshot.records[1].a, [0.0, 1.0, 0.0, 0.25]);
            assert_eq!(snapshot.records[3].b, [0.125, 0.25, 0.5, 0.0]);
            let bytes: &[u8] = bytemuck::cast_slice(&snapshot.records);
            bytes.to_vec()
        };
        let reference = capture(Vec3::ZERO);
        for anchor in [Vec3::splat(100_000.0), Vec3::splat(1_000_000.0)] {
            assert_eq!(capture(anchor), reference);
        }
    }

    #[test]
    fn valid_counts_and_retained_records_match_across_the_cap() {
        let mut world = World::new();
        let owner = world.spawn(ParticleInteractions3d::default()).id();
        let mut snapshot = Snapshot::default();
        for submitted in [127, 128, 129, 512, 0] {
            world
                .get_mut::<ParticleInteractions3d>(owner)
                .unwrap()
                .colliders = (0..submitted).map(|i| sphere(i as f32)).collect();
            let stats = snapshot.capture(&world, Vec3::ZERO);
            let applied = submitted.min(128);
            assert_eq!(
                stats,
                ParticleInteractionStats {
                    submitted,
                    applied,
                    dropped: submitted - applied,
                    invalid: 0
                }
            );
            assert_eq!(snapshot.records.len(), stats.applied);
            for (i, row) in snapshot.records.iter().enumerate() {
                assert_eq!(row.a[0], i as f32);
            }
        }
    }

    #[test]
    fn invalid_inputs_before_and_after_capacity_do_not_count_as_drops() {
        let mut world = World::new();
        let mut colliders = vec![
            Collider::Plane {
                normal: Vec3::NAN,
                distance: 0.,
            },
            Collider::Sphere {
                center: Vec3::ZERO,
                radius: f32::INFINITY,
            },
        ];
        colliders.extend([sphere(2.); 129]);
        colliders.push(sphere(f32::NAN));
        world.spawn(ParticleInteractions3d {
            colliders,
            attractors: vec![
                Attractor::Directional {
                    direction: Vec3::NAN,
                    strength: 1.,
                },
                Attractor::Vortex {
                    center: Vec3::ZERO,
                    axis: Vec3::NAN,
                    radius: 2.,
                    strength: 1.,
                },
                Attractor::Point {
                    position: Vec3::ZERO,
                    radius: 1.,
                    strength: f32::NEG_INFINITY,
                },
                Attractor::Directional {
                    direction: Vec3::X,
                    strength: 1.,
                },
            ],
            ..Default::default()
        });
        let mut snapshot = Snapshot::default();
        assert_eq!(
            snapshot.capture(&world, Vec3::ZERO),
            ParticleInteractionStats {
                submitted: 136,
                applied: 128,
                dropped: 2,
                invalid: 6
            }
        );
        assert!(snapshot.records.iter().all(|row| row.a[0] == 2.));
    }

    fn frame(camera_entity: Entity, x: f32) -> RenderFramePacket {
        use nara_render_core::{
            Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
            RenderImagePacket, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
        };
        let extent = Extent2d::new(16, 16).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: RenderLayers::DEFAULT.mask(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            viewport: ViewportRect::from_extent(extent).unwrap(),
            mapping: nara_core::ViewMapping3d::new(Mat4::from_translation(Vec3::X * x))
                .unwrap()
                .into(),
            target: RenderTarget::Image(image.image()),
            order: 0,
            load: ViewLoadOp::Clear(nara_core::Color::BLACK),
        });
        build_image_render_frame_packet(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            0,
            &views,
            image,
        )
        .unwrap()
        .unwrap()
    }

    #[test]
    fn competing_owners_and_capture_diagnostics_are_camera_order_independent() {
        let mut world = World::new();
        world.init_resource::<VfxBudgetDiagnostics>();
        let mut owners = [world.spawn_empty().id(), world.spawn_empty().id()];
        owners.sort_unstable();
        world.entity_mut(owners[1]).insert(ParticleInteractions3d {
            colliders: vec![sphere(50.); 90],
            ..Default::default()
        });
        world.entity_mut(owners[0]).insert(ParticleInteractions3d {
            colliders: vec![sphere(-50.); 80],
            attractors: vec![Attractor::Directional {
                direction: Vec3::Z,
                strength: 2.,
            }],
            ..Default::default()
        });
        let left = frame(world.spawn_empty().id(), -50.);
        let right = frame(world.spawn_empty().id(), 50.);
        let mut particles = GpuParticles::default();
        let mut previous = None;
        for frames in [[&left, &right], [&right, &left]] {
            particles.extract(&world, &frames);
            let rows = &particles.interactions.records;
            let stats = world
                .resource::<VfxBudgetDiagnostics>()
                .particle_interactions();
            assert_eq!(
                stats,
                ParticleInteractionStats {
                    submitted: 171,
                    applied: 128,
                    dropped: 43,
                    invalid: 0
                }
            );
            assert_eq!(rows.len(), stats.applied);
            assert!(rows[..80].iter().all(|row| row.a[0] == -50.));
            assert_eq!(rows[80].kind[0], 5);
            assert!(rows[81..].iter().all(|row| row.a[0] == 50.));
            let bytes: &[u8] = bytemuck::cast_slice(rows);
            if let Some(old) = previous {
                assert_eq!(bytes, old);
            }
            previous = Some(bytes.to_vec());
        }
    }

    #[test]
    fn multi_emitter_oblique_plane_preserves_precision_at_one_thousand_kilometers() {
        let mut world = World::new();
        let anchor = Vec3::ZERO;
        let far_emitter = Vec3::new(1_000_000.0, 250_000.0, -500_000.0);
        let normal = Vec3::ONE.normalize();
        // Plane passes 0.25m below the far emitter along `normal`.
        let plane_point = far_emitter.as_dvec3() - normal.as_dvec3() * 0.25;
        let distance = normal.as_dvec3().dot(plane_point) as f32;
        world.spawn(ParticleInteractions3d {
            colliders: vec![Collider::Plane { normal, distance }],
            ..Default::default()
        });
        let mut snapshot = Snapshot::default();
        assert_eq!(snapshot.capture(&world, anchor).applied, 1);
        let item = snapshot.records[0];
        let stored_normal = Vec3::from_slice(&item.a);
        let e = snapshot.emitter_offset(far_emitter);
        // Mirror GPU exact quarter-meter i32 reduction in `gpu_particles.wesl`.
        let relative = Vec3::new(0.0, 0.0, 0.0);
        let e_whole = [e.x.trunc() as i32, e.y.trunc() as i32, e.z.trunc() as i32];
        let e_hi_k = e_whole.map(|v| v / 1024);
        let e_mid_i = [
            e_whole[0] - e_hi_k[0] * 1024,
            e_whole[1] - e_hi_k[1] * 1024,
            e_whole[2] - e_hi_k[2] * 1024,
        ];
        let e_frac = Vec3::new(e.x.fract(), e.y.fract(), e.z.fract());
        let n_hi = Vec3::from_slice(&item.b);
        let n_lo = Vec3::from_slice(&item.c);
        let n_hi_q = [
            (n_hi.x * 4096.0).round() as i32,
            (n_hi.y * 4096.0).round() as i32,
            (n_hi.z * 4096.0).round() as i32,
        ];
        let s_hi_q = (item.a[3] * 4.0).round() as i32;
        let q_diff = n_hi_q[0] * e_hi_k[0] + n_hi_q[1] * e_hi_k[1] + n_hi_q[2] * e_hi_k[2] - s_hi_q;
        let e_hi = Vec3::new(
            e_hi_k[0] as f32 * 1024.0,
            e_hi_k[1] as f32 * 1024.0,
            e_hi_k[2] as f32 * 1024.0,
        );
        let e_mid = Vec3::new(e_mid_i[0] as f32, e_mid_i[1] as f32, e_mid_i[2] as f32);
        let gpu_dist = (q_diff as f32) * 0.25
            + (n_hi.dot(e_mid) + n_lo.dot(e_hi) + n_lo.dot(e_mid) + stored_normal.dot(e_frac)
                - item.b[3])
            + stored_normal.dot(relative);
        let exact_dist = (stored_normal
            .as_dvec3()
            .dot(far_emitter.as_dvec3() + relative.as_dvec3())
            - f64::from(distance)) as f32;
        assert!(
            (gpu_dist - exact_dist).abs() < 1e-5,
            "gpu_dist={gpu_dist} vs exact_dist={exact_dist}"
        );
    }
}
