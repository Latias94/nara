use super::*;
#[derive(Clone, Copy)]
pub(super) struct DrawOrder {
    pub(super) alpha: bool,
    pub(super) is_particle: bool,
    pub(super) extraction: usize,
    pub(super) depth: f32,
    pub(super) entity: u64,
}
impl DrawOrder {
    pub(super) fn new(
        view: &RenderFeature3dView<'_>,
        e: &Emitter,
        extraction: usize,
        is_particle: bool,
    ) -> Self {
        let center = e.transform.translation();
        let origin = view.raster_origin().as_dvec3();
        Self {
            extraction,
            is_particle,
            alpha: e.settings.blend == VfxBlendMode::Alpha,
            depth: (center.as_dvec3() - origin).dot(view.forward.as_dvec3()) as f32,
            entity: e.entity.to_bits(),
        }
    }
    pub(super) fn compare(self, other: Self) -> std::cmp::Ordering {
        self.alpha
            .cmp(&other.alpha)
            .then_with(|| {
                if self.alpha {
                    other
                        .depth
                        .total_cmp(&self.depth)
                        .then(self.entity.cmp(&other.entity))
                } else {
                    self.extraction.cmp(&other.extraction)
                }
            })
            .then(self.is_particle.cmp(&other.is_particle))
    }
}
#[derive(Clone)]
pub(in crate::gpu::vfx) struct Draw {
    pub(super) order: DrawOrder,
    pub(super) key: DrawKey,
    pub(super) reactive: bool,
    pub(super) scene: wgpu::BindGroup,
    pub(super) fog: wgpu::BindGroup,
    pub(super) pipeline: wgpu::RenderPipeline,
    pub(super) binding: wgpu::BindGroup,
    pub(super) indirect: wgpu::Buffer,
    pub(super) mesh: Option<DrawMesh>,
}

impl DeviceParticles {
    pub(super) fn mask_draw(&mut self, draw: &Draw) -> Draw {
        let key = draw.key.mask_key();
        let pipeline = self.draws.entry(key).or_insert_with(|| {
            key.pipeline(
                &self.device_state.device,
                self.shader.get().expect("admitted particle shader"),
                if key.geometry == DrawGeometry::Ribbon {
                    self.ribbon_layout.as_ref().expect("admitted ribbon layout")
                } else {
                    self.draw_layout.as_ref().expect("admitted draw layout")
                },
                self.fog_layout.as_ref().expect("admitted fog layout"),
                self.device_state.value.as_ref(),
            )
        });
        Draw {
            key,
            pipeline: pipeline.clone(),
            scene: draw.fog.clone(),
            ..draw.clone()
        }
    }
}
impl Draw {
    pub(in crate::gpu::vfx) fn replay(&self, pass: &mut wgpu::RenderPass<'_>) {
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.scene, &[]);
        pass.set_bind_group(1, &self.binding, &[]);
        if let Some(mesh) = &self.mesh {
            pass.set_vertex_buffer(0, mesh.vertices.slice(..));
            pass.set_index_buffer(mesh.indices.buffer.slice(..), mesh.indices.format);
            pass.draw_indexed_indirect(&self.indirect, 0);
        } else {
            pass.draw_indirect(&self.indirect, 0);
        }
    }
}
#[derive(Clone)]
pub(super) struct DrawMesh {
    pub(super) vertices: wgpu::Buffer,
    pub(super) indices: GpuMeshIndexBuffer,
}

#[derive(Clone)]
pub(super) enum ResolvedMesh {
    Mesh {
        draw: DrawMesh,
        compact_key: Option<usize>,
    },
    Billboard,
    Empty,
}

impl DrawMesh {
    pub(super) fn resolve(
        context: &mut RenderFeature3dPrepare<'_, '_>,
        mesh: &Arc<MeshAsset>,
        cache: &mut HashMap<usize, CompactIndices>,
        budget: &GpuByteBudget,
        capture: u64,
        required: u64,
    ) -> Result<ResolvedMesh, WgpuRenderError> {
        let selected = mesh
            .draw_index_ranges()
            .map(|range| range.len())
            .sum::<usize>();
        if selected == 0 {
            return Ok(ResolvedMesh::Empty);
        }
        match Self::prepare(context, mesh, selected, cache, budget, capture, required)? {
            Some((draw, compact_key)) => Ok(ResolvedMesh::Mesh { draw, compact_key }),
            None => Ok(ResolvedMesh::Billboard),
        }
    }

    pub(super) fn prepare(
        context: &mut RenderFeature3dPrepare<'_, '_>,
        mesh: &Arc<MeshAsset>,
        selected: usize,
        cache: &mut HashMap<usize, CompactIndices>,
        budget: &GpuByteBudget,
        capture: u64,
        required: u64,
    ) -> Result<Option<(Self, Option<usize>)>, WgpuRenderError> {
        use std::collections::hash_map::Entry;
        let buffers = context.mesh_buffers(mesh)?;
        let mut indices = buffers.indices.ok_or(WgpuRenderError::InvalidTarget(
            "GPU particles require mesh indices",
        ))?;
        let mut compact_key = None;
        if selected != indices.count as usize {
            let key = mesh.geometry_identity().as_ptr() as usize;
            let copy = match cache.entry(key) {
                Entry::Occupied(slot) => slot.into_mut(),
                Entry::Vacant(slot) => {
                    match CompactIndices::upload(context, mesh, selected, budget, capture, required)
                    {
                        Ok(Some(copy)) => slot.insert(copy),
                        Ok(None) | Err(WgpuRenderError::ByteBudget { .. }) => return Ok(None),
                        Err(error) => return Err(error),
                    }
                }
            };
            copy.used = capture;
            context.uploads().retain_charge(&copy.allocation);
            indices = copy.indices.clone();
            compact_key = Some(key);
        }
        Ok(Some((
            Self {
                vertices: buffers.vertex_buffer,
                indices,
            },
            compact_key,
        )))
    }
}

pub(super) struct CompactIndices {
    // Keep the allocation identity unique without pinning the original mesh or GPU buffers.
    pub(super) geometry: std::sync::Weak<()>,
    pub(super) allocation: MeteredAllocation<wgpu::Buffer>,
    pub(super) indices: GpuMeshIndexBuffer,
    pub(super) used: u64,
}
impl CompactIndices {
    fn upload(
        context: &mut RenderFeature3dPrepare<'_, '_>,
        mesh: &MeshAsset,
        count: usize,
        budget: &GpuByteBudget,
        used: u64,
        required: u64,
    ) -> Result<Option<Self>, WgpuRenderError> {
        let format = match mesh.indices() {
            Indices::U16(_) => wgpu::IndexFormat::Uint16,
            Indices::U32(_) => wgpu::IndexFormat::Uint32,
        };
        let count =
            u32::try_from(count).map_err(|_| WgpuRenderError::Capacity("particle indices"))?;
        let size = (u64::from(count) * format.byte_size() as u64)
            .next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
        if !fits(budget, required.saturating_add(size)) {
            return Ok(None);
        }
        let allocation = context.uploads().create_buffer(
            &wgpu::BufferDescriptor {
                label: Some("nara_gpu_particles_selected_indices"),
                size,
                usage: wgpu::BufferUsages::INDEX | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
            Some(budget),
        )?;
        let buffer = allocation.get(context.gpu_context().epoch())?.clone();
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(
                usize::try_from(size).map_err(|_| WgpuRenderError::Capacity("particle indices"))?,
            )
            .map_err(|_| WgpuRenderError::Capacity("particle indices"))?;
        for range in mesh.draw_index_ranges() {
            bytes.extend_from_slice(match mesh.indices() {
                Indices::U16(indices) => bytemuck::cast_slice::<_, u8>(&indices[range]),
                Indices::U32(indices) => bytemuck::cast_slice::<_, u8>(&indices[range]),
            });
        }
        bytes.resize(size as usize, 0);
        context.write_buffer(&buffer, 0, &bytes);
        Ok(Some(Self {
            geometry: mesh.geometry_identity(),
            allocation,
            indices: GpuMeshIndexBuffer {
                buffer,
                format,
                count,
            },
            used,
        }))
    }
}

#[derive(Clone)]
pub(super) struct ViewBinding {
    pub(super) expansion: wgpu::BindGroup,
    pub(super) compute: wgpu::BindGroup,
    pub(super) fog: wgpu::BindGroup,
    pub(super) draw: wgpu::BindGroup,
    pub(super) trail: Option<(wgpu::BindGroup, wgpu::BindGroup)>,
}

impl ViewBinding {
    pub(super) fn new(
        device: &wgpu::Device,
        [compute, draw, fog_layout, expansion]: [&wgpu::BindGroupLayout; 4],
        (uniform, collision_uniform): (&wgpu::Buffer, Option<&wgpu::Buffer>),
        storage: &Storage,
        textures: [&wgpu::TextureView; 8],
        (fields, queue): (&interactions::FieldsGpu, &EventQueue),
        trail: Option<(&TrailPool, &wgpu::BindGroupLayout, &wgpu::BindGroupLayout)>,
    ) -> Self {
        fn buffer(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
            wgpu::BindGroupEntry {
                binding,
                resource: buffer.as_entire_binding(),
            }
        }
        let wind_sampler = &fields.wind_sampler;
        let atlas_sampler = &fields.sampler;
        let [
            depth,
            fog,
            terrain,
            hydrology,
            accumulation,
            wind,
            image,
            collision,
        ] = textures;
        let compute = bind_group_with_kind(
            device,
            BindGroupKind::Geometry,
            LABEL,
            compute,
            &[
                buffer(0, collision_uniform.unwrap_or(uniform)),
                buffer(16, &fields.buffer),
                buffer(17, &queue.buffers[queue.parity]),
                buffer(18, &queue.buffers[1 - queue.parity]),
                texture_binding(19, &fields.volume().1),
                sampler_binding(20, &fields.sampler),
                buffer(1, &storage.particles),
                buffer(2, &storage.alive),
                buffer(3, &storage.indirect),
                buffer(4, &storage.ranks),
                texture_binding(5, collision),
                texture_binding(9, terrain),
                texture_binding(10, hydrology),
                texture_binding(11, accumulation),
                texture_binding(12, wind),
                sampler_binding(13, wind_sampler),
            ],
        );
        let draw = bind_group_with_kind(
            device,
            BindGroupKind::Geometry,
            LABEL,
            draw,
            &[
                buffer(0, uniform),
                texture_binding(5, depth),
                buffer(6, &storage.particles),
                buffer(7, &storage.alive),
                texture_binding(14, image),
                sampler_binding(15, atlas_sampler),
            ],
        );
        let trail = trail.map(|(pool, layout, ribbon)| {
            let update = pool.bindings(device, layout, uniform, storage);
            let [points, segments] = pool.draw_entries();
            let draw = bind_group_with_kind(
                device,
                BindGroupKind::Geometry,
                LABEL,
                ribbon,
                &[
                    buffer(0, uniform),
                    texture_binding(5, depth),
                    buffer(6, &storage.particles),
                    texture_binding(14, image),
                    sampler_binding(15, atlas_sampler),
                    points,
                    segments,
                ],
            );
            (update, draw)
        });
        Self {
            expansion: bind_group_with_kind(
                device,
                BindGroupKind::Geometry,
                "3d.particles.expand",
                expansion,
                &[
                    buffer(0, uniform),
                    buffer(3, &storage.indirect),
                    buffer(4, &storage.ranks),
                    buffer(17, &queue.buffers[queue.parity]),
                ],
            ),
            compute,
            draw,
            trail,
            fog: bind_group_with_kind(
                device,
                BindGroupKind::Geometry,
                LABEL,
                fog_layout,
                &[froxel_lut_entry(8, fog)],
            ),
        }
    }
}
