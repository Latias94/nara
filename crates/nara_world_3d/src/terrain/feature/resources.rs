use super::*;

fn layout_entries() -> [wgpu::BindGroupLayoutEntry; 8] {
    let storage = wgpu::BufferBindingType::Storage { read_only: true };
    let [albedo, normal, ao_roughness_height, sampler] = TerrainTextureCache::layout();
    [
        wgpu::BindGroupLayoutEntry {
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: wgpu::BufferSize::new(size_of::<TerrainUniform>() as u64),
            },
            ..buffer_layout(
                0,
                wgpu::ShaderStages::VERTEX_FRAGMENT,
                wgpu::BufferBindingType::Uniform,
            )
        },
        buffer_layout(1, wgpu::ShaderStages::VERTEX_FRAGMENT, storage),
        buffer_layout(2, wgpu::ShaderStages::VERTEX_FRAGMENT, storage),
        albedo,
        normal,
        ao_roughness_height,
        sampler,
        texture_layout(
            7,
            wgpu::ShaderStages::VERTEX_FRAGMENT,
            wgpu::TextureSampleType::Float { filterable: false },
            wgpu::TextureViewDimension::D2Array,
        ),
    ]
}

#[cfg(test)]
#[test]
fn webgpu_core_terrain_layout() {
    let groups: &[&[_]] = &[
        &layout_entries(),
        &WorldLighting::layout_entries(true),
        &[],
        &nara_render_3d::scene_lighting_layout_entries(),
    ];
    nara_render_core::gpu::adapter_matrix::check(
        crate::gpu::raster_target(0),
        groups,
        (8, 3),
        "Portable-Core",
    );
    use nara_render_core::gpu::{
        PipelineRequirementViolation, PipelineRequirementsExt, PipelineStage, StageLimit,
        StageLimitViolation,
    };
    let requirements = crate::gpu::raster_target(0).requirements(groups);
    for (buffers, limit, required, available) in [
        (7, StageLimit::StorageBuffers, 8, 7),
        (8, StageLimit::StorageTextures, 3, 2),
    ] {
        let limits = wgpu::Limits {
            max_storage_buffers_per_shader_stage: buffers,
            max_storage_textures_per_shader_stage: 2,
            ..Default::default()
        };
        assert_eq!(
            requirements.check_against_device(
                &limits,
                wgpu::DownlevelFlags::all(),
                wgpu::Features::empty()
            ),
            Err(PipelineRequirementViolation::Stage(
                PipelineStage::Fragment,
                StageLimitViolation {
                    limit,
                    required,
                    available
                }
            ))
        );
    }
    crate::gpu::assert_visibility(TERRAIN_3D(), 0, groups[0]);
    nara_render_3d::assert_webgpu_core_layout(
        TERRAIN_LABEL,
        &[
            &layout_entries(),
            &WorldLighting::layout_entries(true),
            &nara_render_3d::scene_lighting_layout_entries(),
        ],
    );
    #[cfg(feature = "shader-reflect")]
    for (entry, counts) in
        nara_pbr_shader::binding_budget::assert_webgpu_core(TERRAIN_LABEL, TERRAIN_3D(), false)
    {
        eprintln!("{entry} {counts:?}");
    }
}

pub(super) fn admit(
    gpu: &RenderFeature3dPrepare<'_, '_>,
    key: PipelineKey,
    shade: bool,
) -> Result<(), WgpuRenderError> {
    let terrain = layout_entries();
    let world = WorldLighting::layout_entries(true);
    // Group 2 is deliberately vacant in the terrain shader ABI.
    if shade {
        key.target(0).admit(
            gpu.gpu_context(),
            TERRAIN_LABEL,
            &[
                &terrain,
                &world,
                &[],
                &nara_render_3d::scene_lighting_layout_entries(),
            ],
        )
    } else {
        // Construction also creates the base layout used by unshaded draws.
        key.target(0)
            .admit(gpu.gpu_context(), TERRAIN_LABEL, &[&terrain, &world])
    }
}

impl TerrainGpu {
    pub(super) fn new(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        submission: Option<NonZeroU64>,
    ) -> Self {
        let lighting = WorldLighting::with_directional_cookies(gpu.device());
        let pipeline = SurfacePipeline::new(
            gpu.device(),
            gpu.pipeline_cache(),
            TERRAIN_LABEL,
            TERRAIN_3D(),
            &layout_entries(),
            &lighting.layout,
        );
        Self {
            pipeline,
            lighting,
            grids: HashMap::new(),
            textures: TerrainTextureCache::new(gpu),
            uniforms: None,
            local_shadow_uniforms: None,
            material_splats: HashMap::new(),
            bindings: HashMap::new(),
            submission,
            frame: 0,
        }
    }

    pub(super) fn begin_submission(&mut self, submission: Option<NonZeroU64>) {
        // Graph planning has no submission ID. All recorded targets share one ID.
        if submission.is_some() && self.submission != submission {
            self.submission = submission;
            self.frame += 1;
            // Both halves of the accumulation ping-pong recur every other submission.
            self.bindings.retain(|key, binding| {
                self.frame - binding.last_used <= 2
                    && key.coverage_id.is_none_or(GpuAllocationId::is_live)
            });
        }
    }

    pub(super) fn upload_uniforms(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        let size = bytes.len() as u64;
        let limit = gpu.device().limits().max_buffer_size;
        if size > limit.min(u64::from(u32::MAX)) {
            return Err(WgpuRenderError::Capacity("terrain uniforms"));
        }
        let source =
            gpu.upload_buffer("nara_terrain3d_upload", wgpu::BufferUsages::COPY_SRC, bytes)?;
        let uniforms = match &self.uniforms {
            Some(buffer) if buffer.size() >= size => buffer.clone(),
            _ => {
                let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_terrain3d_uniforms"),
                    size: size.next_power_of_two().min(limit),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.uniforms = Some(buffer.clone());
                self.bindings.clear();
                buffer
            }
        };
        // Keep view and cascade writes ordered with their draws while sharing the bind groups.
        gpu.encoder()
            .copy_buffer_to_buffer(&source, 0, &uniforms, 0, size);
        Ok(uniforms)
    }

    pub(super) fn upload_local_shadow_uniforms(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &[u8],
        append_from: usize,
    ) -> Result<(wgpu::Buffer, bool), WgpuRenderError> {
        let size = bytes.len() as u64;
        let limit = gpu.device().limits().max_buffer_size;
        if size > limit.min(u64::from(u32::MAX)) {
            return Err(WgpuRenderError::Capacity("terrain local shadow uniforms"));
        }
        let (uniforms, reallocated) = match &self.local_shadow_uniforms {
            Some(buffer) if buffer.size() >= size => (buffer.clone(), false),
            _ => {
                let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_terrain3d_local_shadow_uniforms"),
                    size: size.next_power_of_two().min(limit),
                    usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                self.local_shadow_uniforms = Some(buffer.clone());
                (buffer, true)
            }
        };
        let (offset, slice) = if reallocated {
            (0u64, bytes)
        } else {
            (append_from as u64, &bytes[append_from..])
        };
        if !slice.is_empty() {
            let source = gpu.upload_buffer(
                "nara_terrain3d_local_shadow_upload",
                wgpu::BufferUsages::COPY_SRC,
                slice,
            )?;
            gpu.encoder()
                .copy_buffer_to_buffer(&source, 0, &uniforms, offset, slice.len() as u64);
        }
        Ok((uniforms, reallocated))
    }

    pub(super) fn bind(
        &mut self,
        device: &wgpu::Device,
        resources: TerrainBindingKey,
    ) -> wgpu::BindGroup {
        let last_used = self.frame;
        let group = self.bindings.entry(resources).or_insert_with_key(|key| {
            let [albedo, normal, ao_roughness_height] = &key.textures;
            let group = bind_group(
                device,
                TERRAIN_LABEL,
                &self.pipeline.bindings,
                &[
                    uniform_entry::<TerrainUniform>(&key.uniforms, 0),
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: key.heights.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: key.splats.as_entire_binding(),
                    },
                    texture_entry(3, albedo),
                    texture_entry(4, normal),
                    texture_entry(5, ao_roughness_height),
                    sampler_entry(6, &self.textures.sampler),
                    texture_entry(7, &key.coverage),
                ],
            );
            TerrainBinding { group, last_used }
        });
        group.last_used = last_used;
        group.group.clone()
    }

    pub(super) fn material_splat(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        entity: Entity,
        snapshot: &Arc<Terrain3d>,
        source: &TerrainMaterialSplat3d,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        if let Some((cached, buffer)) = self.material_splats.get_mut(&entity) {
            if Arc::ptr_eq(cached, snapshot) {
                return Ok(buffer.clone());
            }
            // Compare only once per changed snapshot, even across multiple cascades.
            if cached.settings.material_splat.as_ref() == Some(source) {
                *cached = Arc::clone(snapshot);
                return Ok(buffer.clone());
            }
        }
        let buffer = immutable_buffer(
            gpu,
            "nara_terrain3d_material_splats",
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&source.texels.0),
        )?;
        self.material_splats
            .insert(entity, (Arc::clone(snapshot), buffer.clone()));
        Ok(buffer)
    }

    pub(super) fn grid(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        resolution: u32,
        skirts: bool,
    ) -> Result<&Grid, WgpuRenderError> {
        use std::collections::hash_map::Entry;

        Ok(match self.grids.entry((resolution, skirts)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mesh = RingIndices::new(resolution, skirts);
                let indices = immutable_buffer(
                    gpu,
                    "nara_terrain3d_indices",
                    wgpu::BufferUsages::INDEX,
                    bytemuck::cast_slice(&mesh.indices),
                )?;
                entry.insert(Grid {
                    indices,
                    center_indices: mesh.ring_start,
                    total_indices: mesh.indices.len() as u32,
                })
            }
        })
    }
}
