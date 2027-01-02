use super::*;

fn layout_entries() -> [wgpu::BindGroupLayoutEntry; 9] {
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
        texture_layout(
            8,
            wgpu::ShaderStages::FRAGMENT,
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
    assert_eq!(groups[0][8].visibility, wgpu::ShaderStages::FRAGMENT);
    assert_eq!(std::mem::offset_of!(TerrainUniform, elevation) % 16, 0);
    assert_eq!(size_of::<elevation_field::Uniform>(), 64);
    use wgpu::DownlevelFlags as Flags;
    assert_eq!(
        requirements.check_against_device(
            &wgpu::Limits::default(),
            Flags::all() - Flags::FRAGMENT_STORAGE,
            wgpu::Features::empty()
        ),
        Err(PipelineRequirementViolation::FragmentStorage)
    );
    let index = requirements.max_binding_index.unwrap();
    let limits = wgpu::Limits {
        max_bindings_per_bind_group: index,
        ..Default::default()
    };
    assert_eq!(
        requirements.check_against_device(&limits, Flags::all(), wgpu::Features::empty()),
        Err(PipelineRequirementViolation::BindingIndex {
            index,
            exclusive_limit: index
        })
    );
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
            elevation: Default::default(),
            uniforms: None,
            local_shadow_uniforms: None,
            material_splats: HashMap::new(),
            bindings: HashMap::new(),
            submission,
            frame: 0,
            demands: Default::default(),
        }
    }

    pub(super) fn begin_submission(&mut self, submission: Option<NonZeroU64>) {
        // Graph planning has no submission ID. All recorded targets share one ID.
        if submission.is_some() && self.submission != submission {
            self.submission = submission;

            // A retained view advances its two coverage pages only on refresh.
            // Allow each page a full idle window without extending buffer lifetimes.
            self.bindings.retain(|key, binding| {
                let pages = if key.coverage_id.is_some() { 2 } else { 1 };
                self.frame - binding.last_used
                    <= pages * crate::GpuRetentionPolicy::TERRAIN.evict_idle_submissions
                    && key.textures.ids.iter().flatten().all(|id| id.is_live())
                    && key.coverage_id.is_none_or(GpuAllocationId::is_live)
                    && key.elevation.id.is_live()
            });
        }
    }

    fn ensure_uniforms(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        slot: &mut Option<nara_render_core::gpu::ResidentBuffer>,
        label: &'static str,
        size: u64,
    ) -> Result<(wgpu::Buffer, bool), WgpuRenderError> {
        if size > u64::from(u32::MAX) {
            return Err(WgpuRenderError::Capacity(label));
        }
        let resident = match slot {
            Some(resident) => resident,
            None => slot.insert(nara_render_core::gpu::ResidentBuffer::new(
                label,
                wgpu::BufferUsages::UNIFORM,
            )?),
        };
        let stamp = gpu.frame_packet().presentation_stamp();
        let grew = resident.stage_capacity(&mut gpu.uploads(), stamp, size, None)?;
        // Uniform scratch is filled by ordered encoder copies before each draw.
        if grew {
            resident.finish_staged(stamp, true, None, |_| {});
        }
        Ok((
            resident
                .buffer()
                .ok_or(WgpuRenderError::Capacity(label))?
                .clone(),
            grew,
        ))
    }

    pub(super) fn upload_uniforms(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        let size = bytes.len() as u64;
        self.demands[0].observe(size);
        let (uniforms, grew) =
            Self::ensure_uniforms(gpu, &mut self.uniforms, "nara_terrain3d_uniforms", size)?;
        if grew {
            self.bindings.clear();
        }
        let source =
            gpu.upload_buffer("nara_terrain3d_upload", wgpu::BufferUsages::COPY_SRC, bytes)?;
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
        self.demands[1].observe(bytes.len() as u64);
        let (uniforms, reallocated) = Self::ensure_uniforms(
            gpu,
            &mut self.local_shadow_uniforms,
            "nara_terrain3d_local_shadow_uniforms",
            bytes.len() as u64,
        )?;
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
            let [albedo, normal, ao_roughness_height] = &key.textures.views;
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
                    texture_entry(8, &key.elevation.view),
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
        shared: &SharedHeightfieldBuffers,
        entity: Entity,
        snapshot: &Arc<Terrain3d>,
        source: &TerrainMaterialSplat3d,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        let source = self
            .material_splats
            .get(&entity)
            .filter(|(cached, _)| {
                Arc::ptr_eq(cached, snapshot)
                    || cached.settings.material_splat.as_ref() == Some(source)
            })
            .map_or_else(
                || Arc::new(source.clone()),
                |(_, record)| record.source.clone(),
            );
        let record = shared.indexed(gpu, entity, &source)?;
        let buffer = record.buffer.clone();
        self.material_splats
            .insert(entity, (snapshot.clone(), record));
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

use super::apron::Tile;
// Hash and upload the same half-open rectangles relative to the tile anchor.
fn cutouts(tile: &Tile, anchor: [f64; 3]) -> impl Iterator<Item = [u32; 4]> {
    tile.component
        .settings
        .cutouts()
        .take(crate::TerrainSettings3d::MAX_CUTOUTS)
        .map(move |r| {
            [
                r.min_x - anchor[0],
                r.min_z - anchor[2],
                r.max_x - anchor[0],
                r.max_z - anchor[2],
            ]
            .map(|v| (v as f32).to_bits())
        })
}

pub(super) fn hole_signature(terrain: &Terrain3d) -> Option<u64> {
    let field = &terrain.heightfield;
    let holes = terrain
        .settings
        .canonical_holes(field.rows(), field.columns())?;
    let mut hash = DefaultHasher::new();
    holes.hash(&mut hash);
    Some(hash.finish())
}

pub(super) fn hash_coverage(
    hash: &mut DefaultHasher,
    tile: &Tile,
    anchor: [f64; 3],
    holes: Option<u64>,
) -> bool {
    holes.hash(hash);
    let mut covered = holes.is_some();
    for rect in cutouts(tile, anchor) {
        rect.hash(hash);
        covered = true;
    }
    covered
}

// All offsets are word indices. Hole bits and offsets never undergo float arithmetic.
pub(super) fn append_coverage(words: &mut Vec<u32>, tile: &Tile, anchor: [f64; 3]) -> [u32; 4] {
    let field = &tile.component.heightfield;
    let start = words.len();
    words.extend(cutouts(tile, anchor).flatten());
    let mut header = [start as u32, ((words.len() - start) / 4) as u32, 0, 0];
    if let Some(mask) = tile
        .component
        .settings
        .canonical_holes(field.rows(), field.columns())
    {
        header[2] = words.len() as u32;
        for chunk in mask.chunks(4) {
            let mut bytes = [0; 4];
            bytes[..chunk.len()].copy_from_slice(chunk);
            words.push(u32::from_le_bytes(bytes));
        }
    }
    header
}

#[test]
fn coverage_words_preserve_half_open_rects_and_full_resolution_holes() {
    let mut world = World::new();
    let offset = [1e10, 0., -1e10];
    let mut tile =
        Terrain3d::new(crate::Heightfield3dAsset::flat(3, 129, Vec2::new(128., 2.), 3.).unwrap());
    let rect = |i: f64| crate::WorldRectXz3d {
        min_x: offset[0] + i,
        max_x: offset[0] + i + 0.5,
        min_z: offset[2] - 1.,
        max_z: offset[2] + 1.,
    };
    tile.settings.vista_cutout_rect = Some(rect(0.));
    tile.settings.vista_cutout_rects = (1..16).map(|i| rect(f64::from(i))).collect();
    tile.settings.holes = vec![0; 32];
    tile.settings.holes[31] = 0x80;
    tile.settings.validate().unwrap();
    tile.settings.vista_cutout_rects.push(rect(16.));
    assert!(tile.settings.validate().is_err());
    tile.settings.vista_cutout_rects.pop();
    let tile = Tile::new(
        world.spawn_empty().id(),
        Arc::new(tile),
        nara_core::Affine3A::IDENTITY,
    )
    .unwrap();
    let mut words = vec![0u32; 10];
    let [start, count, mask, reserved] = append_coverage(&mut words, &tile, offset);
    assert_eq!([start, count, mask, reserved], [10, 16, 74, 0]);
    let rects = start as usize;
    assert_eq!(
        &words[rects + 60..rects + 64],
        &[15., -1., 15.5, 1.].map(f32::to_bits)
    );
    assert_eq!(words[mask as usize + 7], 1 << 31);
    assert_eq!(words.len(), 82);
}
