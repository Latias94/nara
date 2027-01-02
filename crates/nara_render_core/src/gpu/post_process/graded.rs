use super::*;
use crate::gpu::{
    CompositeFusionPlan, CompositeParameters, GradingSnapshot, binding, texture_binding,
};
use nara_asset::image::ImageContentHash;
#[derive(Clone, Eq, PartialEq, Hash)]
struct GradeKey {
    buffer: wgpu::Buffer,
    views: [wgpu::TextureView; 5],
    allocations: [Option<crate::gpu::GpuAllocationId>; 4],
    has_untracked: bool,
}
#[derive(Default)]
struct GradeGroups {
    entries: HashMap<GradeKey, (wgpu::BindGroup, u64)>,
    retirements: u64,
}
impl GradeGroups {
    const MAX_ENTRIES: usize = 256;

    fn retain(&mut self, keep: impl FnMut(&GradeKey, &mut (wgpu::BindGroup, u64)) -> bool) {
        self.entries.retain(keep);
    }

    fn begin_frame(&mut self, frame: u64) {
        let retired = crate::gpu::GpuAllocationId::retirement_epoch();
        let check_live = retired != self.retirements;
        self.entries.retain(|key, (_, used)| {
            (!key.has_untracked || frame.saturating_sub(*used) <= 4)
                && (!check_live || key.allocations.iter().flatten().all(|id| id.is_live()))
        });
        self.retirements = retired;
    }

    fn prune_retired(&mut self) {
        let retired = crate::gpu::GpuAllocationId::retirement_epoch();
        if retired != self.retirements {
            self.entries
                .retain(|key, _| key.allocations.iter().flatten().all(|id| id.is_live()));
            self.retirements = retired;
        }
    }

    fn get_or_create(
        &mut self,
        key: GradeKey,
        frame: u64,
        create: impl FnOnce(&GradeKey) -> wgpu::BindGroup,
    ) -> wgpu::BindGroup {
        self.prune_retired();
        if let Some((group, used)) = self.entries.get_mut(&key) {
            *used = frame;
            return group.clone();
        }
        let group = create(&key);
        if key.allocations.iter().flatten().all(|id| id.is_live()) {
            while self.entries.len() >= Self::MAX_ENTRIES {
                let Some(oldest) = self
                    .entries
                    .iter()
                    .min_by_key(|(_, (_, used))| *used)
                    .map(|(key, _)| key.clone())
                else {
                    break;
                };
                self.entries.remove(&oldest);
            }
            self.entries.insert(key, (group.clone(), frame));
        }
        group
    }
}
#[derive(Clone, Copy, Eq, PartialEq, Hash)]
enum LutKey {
    Edit(crate::RenderViewId),
    Snapshot(Option<ImageContentHash>),
}
struct LutTexture {
    view: wgpu::TextureView,
    resident: crate::gpu::ResidentBytes,
    uploaded: std::cell::Cell<Option<ImageContentHash>>,
}
pub(super) struct Graded {
    layout: wgpu::BindGroupLayout,
    pub(super) pipeline: wgpu::PipelineLayout,
    pub(super) shader: wgpu::ShaderModule,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
    groups: GradeGroups,
    luts: HashMap<(u32, LutKey), (LutTexture, (u64, u64))>,
    lut_use: u64,
    frame: u64,
}
impl Graded {
    const MAX_CACHED_LUTS: usize = 32;

    pub fn try_new(device: &wgpu::Device) -> Result<Self, WgpuRenderError> {
        if !crate::gpu::composite_run::supports_fused_composite(&device.limits()) {
            return Err(WgpuRenderError::Capacity("fused composite bindings"));
        }
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_fused"),
            entries: &crate::gpu::composite_run::layout_entries(),
        });
        let pipeline = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_fused"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_fused"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::FUSED_COMPOSITE.into()),
        });
        Ok(Self {
            layout,
            pipeline,
            shader,
            pipelines: HashMap::new(),
            groups: Default::default(),
            luts: HashMap::new(),
            lut_use: 0,
            frame: 0,
        })
    }
    pub fn begin_frame(&mut self) {
        self.frame = self.frame.saturating_add(1);
        self.trim_luts(Self::MAX_CACHED_LUTS);
        self.groups.begin_frame(self.frame);
    }
    fn trim_luts(&mut self, max: usize) {
        while self.luts.len() > max {
            let Some(oldest) = self
                .luts
                .iter()
                .filter(|(_, (_, (used_frame, _)))| *used_frame != self.frame)
                .min_by_key(|(_, (_, used))| *used)
                .map(|(&key, _)| key)
            else {
                // Every remaining LUT is needed by the submission currently being encoded.
                break;
            };
            if let Some((evicted, _)) = self.luts.remove(&oldest) {
                self.groups
                    .retain(|key, _| key.views[1] != evicted.view && key.views[2] != evicted.view);
            }
        }
    }
    fn lut(
        &mut self,
        context: &mut RenderPassContext<'_>,
        grade: &GradingSnapshot,
        i: usize,
    ) -> (wgpu::TextureView, f32) {
        let lut = [&grade.settings.lut, &grade.settings.secondary_lut][i].as_ref();
        let max_3d = context.device.limits().max_texture_dimension_3d;
        let image = grade.images[i].as_ref().filter(|image| {
            image.extent().width <= max_3d
                && lut.is_some_and(|l| l.accepts(image))
                && image.try_resident_base_pixels().is_some()
        });
        let side = if image.is_some() {
            lut.map_or(1, |l| l.size())
        } else {
            1
        };
        let domain = if image.is_none() {
            0.
        } else if lut.is_some_and(|l| l.domain == LutDomain::Srgb) {
            2.
        } else {
            1.
        };
        let hash = image.map(|im| im.content_hash());
        // One grading invocation per view per submission. Queue writes are ordered
        // after the previous submission. Dual snapshots must never share an edit slot.
        let key = match context.active_view_id() {
            Some(view) if i == 0 && grade.settings.secondary_lut.is_none() && image.is_some() => {
                LutKey::Edit(view)
            }
            _ => LutKey::Snapshot(hash),
        };
        let cache_key = (side, key);
        if !self.luts.contains_key(&cache_key) {
            self.trim_luts(Self::MAX_CACHED_LUTS.saturating_sub(1));
        }
        self.lut_use = self.lut_use.saturating_add(1);
        let (view, used) = self.luts.entry(cache_key).or_insert_with(|| {
            let size = wgpu::Extent3d {
                width: side,
                height: side,
                depth_or_array_layers: side,
            };
            let texture = context.create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_fused_lut"),
                size,
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D3,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            (
                LutTexture {
                    view: texture.create_view(&Default::default()),
                    resident: context
                        .gpu_context()
                        .callbacks()
                        .track_residency(u64::from(side).pow(3) * 4),
                    uploaded: Default::default(),
                },
                (self.frame, self.lut_use),
            )
        });
        *used = (self.frame, self.lut_use);
        if view.uploaded.get() != hash
            && let Some(pixels) = image.and_then(|im| im.try_resident_base_pixels())
        {
            let texture = view.view.texture();
            context.write_texture(
                texture.as_image_copy(),
                pixels,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(side * 4),
                    rows_per_image: Some(side),
                },
                texture.size(),
            );
            view.uploaded.set(hash);
        }
        context.retain_for_submission(view.resident.clone());
        (view.view.clone(), domain)
    }
    pub fn draw(
        &mut self,
        context: &mut RenderPassContext<'_>,
        bindings: &mut PostProcessBindings,
        plan: &CompositeFusionPlan,
        pass: GraphPass<'_>,
        bloom: Option<wgpu::TextureView>,
    ) -> Result<(), WgpuRenderError> {
        let mut run = crate::gpu::composite_run::FusedRun::from_plan(plan).ok_or(
            WgpuRenderError::InvalidTarget("invalid fused composite order"),
        )?;
        let grade = run
            .grading
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget("missing grading snapshot"))?;
        let (a, primary) = self.lut(context, grade, 0);
        let (b, secondary) = if grade.images[1].is_some() {
            self.lut(context, grade, 1)
        } else {
            (a.clone(), 0.0)
        };
        run.uniform.set_grading(&grade.settings, primary, secondary);
        if run.grain_animated {
            run.uniform.grain_meta[0] = context.frame.frame_index() as u32;
        }
        let explicit = plan.invocations.iter().any(|i| {
            matches!(
                i.parameters,
                CompositeParameters::Tonemap {
                    exposure: Some(_),
                    ..
                }
            )
        });
        let source_residency = pass.read_residency(0);
        let bloom_residency = bloom.is_some().then(|| pass.read_residency(1)).flatten();
        let (exposure, exposure_residency) = if explicit {
            let slot = 1 + usize::from(bloom.is_some());
            (
                Some(pass.read(slot)?.target.view.clone()),
                pass.read_residency(slot),
            )
        } else {
            let view = context
                .active_view_id()
                .and_then(|id| context.view_exposure(id))
                .cloned();
            (view, None)
        };
        let has_untracked = source_residency.is_none()
            || (bloom.is_some() && bloom_residency.is_none())
            || (exposure.is_some() && exposure_residency.is_none());
        if exposure.is_some() {
            run.uniform.stages[0] |= 2;
        }
        let (buffer, uniform_id) = context.upload_buffer_with_allocation(
            "nara_fused",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&run.uniform),
        )?;
        let device = context.device;
        let source = pass.read(0)?.target.view;
        let key = GradeKey {
            buffer,
            views: [
                source.clone(),
                a,
                b,
                bloom.unwrap_or_else(|| source.clone()),
                exposure.unwrap_or_else(|| source.clone()),
            ],
            allocations: [
                Some(uniform_id),
                source_residency,
                bloom_residency,
                exposure_residency,
            ],
            has_untracked,
        };
        let group = self.groups.get_or_create(key, self.frame, |key| {
            crate::gpu::bind_group_with_kind(
                device,
                crate::gpu::BindGroupKind::PostProcess,
                "nara_fused",
                &self.layout,
                &[
                    texture_binding(0, &key.views[0]),
                    binding(
                        1,
                        wgpu::BindingResource::Sampler(&bindings.layouts.linear_sampler),
                    ),
                    binding(
                        2,
                        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                            buffer: &key.buffer,
                            offset: 0,
                            size: wgpu::BufferSize::new(std::mem::size_of::<
                                crate::gpu::composite_run::CompositeUniform,
                            >() as u64),
                        }),
                    ),
                    texture_binding(3, &key.views[1]),
                    texture_binding(4, &key.views[2]),
                    texture_binding(5, &key.views[3]),
                    texture_binding(6, &key.views[4]),
                ],
            )
        });
        let target = pass.write(0)?.target;
        let pipeline = self.pipelines.entry(target.format).or_insert_with(|| {
            create_fullscreen_pipeline(
                device,
                "nara_fused",
                Some(&self.pipeline),
                (&self.shader, "vs_main"),
                (&self.shader, "fs_fused"),
                target.format.into(),
                context.pipeline_cache(),
            )
        });
        context.retain_for_submission(plan.invocations.clone());
        let mut draw = crate::gpu::begin_color_pass(
            context,
            target.view,
            "nara_fused",
            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
        );
        draw.set_pipeline(pipeline);
        draw.set_bind_group(0, &group, &[]);
        let [x, y, width, height] = run.uniform.view;
        draw.set_scissor_rect(x, y, width, height);
        draw.draw(0..3, 0..1);
        drop(draw);
        context.record_draw_calls(1);
        Ok(())
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use crate::gpu::{GpuAllocation, GpuCallbackHub, GpuEpoch};
    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFlags, ImageFormat};

    fn test_hash(seed: &[u8]) -> ImageContentHash {
        ImageContentHash::for_streamable(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            ImageFlags::empty(),
            1,
            [0u8; 32],
            seed,
        )
    }

    fn test_view(device: &wgpu::Device, dimension: wgpu::TextureDimension) -> wgpu::TextureView {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d::default(),
            mip_level_count: 1,
            sample_count: 1,
            dimension,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        texture.create_view(&Default::default())
    }

    fn test_bind_group(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        key: &GradeKey,
    ) -> wgpu::BindGroup {
        crate::gpu::bind_group_with_kind(
            device,
            crate::gpu::BindGroupKind::PostProcess,
            "nara_fused_test",
            layout,
            &[
                texture_binding(0, &key.views[0]),
                binding(1, wgpu::BindingResource::Sampler(sampler)),
                binding(
                    2,
                    wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &key.buffer,
                        offset: 0,
                        size: wgpu::BufferSize::new(std::mem::size_of::<
                            crate::gpu::composite_run::CompositeUniform,
                        >() as u64),
                    }),
                ),
                texture_binding(3, &key.views[1]),
                texture_binding(4, &key.views[2]),
                texture_binding(5, &key.views[3]),
                texture_binding(6, &key.views[4]),
            ],
        )
    }

    #[test]
    fn lut_pair_rotation_survives_scrub_frames_and_trim_protects_same_frame_luts() {
        let (device, _) = wgpu::Device::noop(&Default::default());
        let mut graded = Graded::try_new(&device).unwrap();
        let sampler = device.create_sampler(&Default::default());
        let buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: std::mem::size_of::<crate::gpu::composite_run::CompositeUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM,
            mapped_at_creation: false,
        });
        let source = test_view(&device, wgpu::TextureDimension::D2);
        let exposure = test_view(&device, wgpu::TextureDimension::D2);
        let uniform_alloc = GpuAllocation::default();
        let source_alloc = GpuAllocation::default();
        let lut_pairs: Vec<_> = (0..4)
            .map(|_| {
                (
                    test_view(&device, wgpu::TextureDimension::D3),
                    test_view(&device, wgpu::TextureDimension::D3),
                )
            })
            .collect();

        let make_key = |a: &wgpu::TextureView, b: &wgpu::TextureView, untracked: bool| GradeKey {
            buffer: buffer.clone(),
            views: [
                source.clone(),
                a.clone(),
                b.clone(),
                source.clone(),
                if untracked {
                    exposure.clone()
                } else {
                    source.clone()
                },
            ],
            allocations: [
                Some(uniform_alloc.id()),
                Some(source_alloc.id()),
                None,
                None,
            ],
            has_untracked: untracked,
        };

        // Warm 4 LUT pairs on frame 1.
        graded.begin_frame();
        let mut builds = 0usize;
        for (a, b) in &lut_pairs {
            graded
                .groups
                .get_or_create(make_key(a, b, false), graded.frame, |key| {
                    builds += 1;
                    test_bind_group(&device, &graded.layout, &sampler, key)
                });
        }
        // Also warm one entry backed by an untracked texture.
        graded.groups.get_or_create(
            make_key(&lut_pairs[0].0, &lut_pairs[0].1, true),
            graded.frame,
            |key| {
                builds += 1;
                test_bind_group(&device, &graded.layout, &sampler, key)
            },
        );
        // Dead allocations (e.g. already-retired ephemeral upload buffers) must not be cached.
        let dead_alloc = GpuAllocation::default();
        let dead_id = dead_alloc.id();
        drop(dead_alloc);
        let dead_key = GradeKey {
            allocations: [Some(dead_id), Some(source_alloc.id()), None, None],
            ..make_key(&lut_pairs[0].0, &lut_pairs[0].1, false)
        };
        graded.groups.get_or_create(dead_key, graded.frame, |key| {
            builds += 1;
            test_bind_group(&device, &graded.layout, &sampler, key)
        });
        assert_eq!(builds, 6);
        assert_eq!(graded.groups.entries.len(), 5);

        // Advance more than 4 scrub frames while resident allocations remain live.
        for _ in 0..8 {
            graded.begin_frame();
        }
        // Untracked resource entry aged out safely after >4 idle frames.
        assert_eq!(graded.groups.entries.len(), 4);

        // Rotating across all 4 LUT pairs hits cache with 0 rebuilds.
        builds = 0;
        for (a, b) in &lut_pairs {
            graded
                .groups
                .get_or_create(make_key(a, b, false), graded.frame, |key| {
                    builds += 1;
                    test_bind_group(&device, &graded.layout, &sampler, key)
                });
        }
        assert_eq!(builds, 0);

        // Dropping a live residency token immediately retires cached groups on begin_frame.
        drop(source_alloc);
        graded.begin_frame();
        assert!(graded.groups.entries.is_empty());

        // trim_luts must never evict a LUT loaded in the current frame even at capacity.
        let callbacks = GpuCallbackHub::new(GpuEpoch::next().unwrap());
        let same_frame = graded.frame;
        for i in 0..Graded::MAX_CACHED_LUTS {
            let hash = test_hash(&i.to_le_bytes());
            let view = test_view(&device, wgpu::TextureDimension::D3);
            graded.lut_use += 1;
            graded.luts.insert(
                (2, LutKey::Snapshot(Some(hash))),
                (
                    LutTexture {
                        view,
                        resident: callbacks.track_residency(32),
                        uploaded: Default::default(),
                    },
                    (same_frame, graded.lut_use),
                ),
            );
        }
        graded.trim_luts(Graded::MAX_CACHED_LUTS - 1);
        assert_eq!(graded.luts.len(), Graded::MAX_CACHED_LUTS);

        // On the next frame, an older LUT is evicted while a newly loaded LUT is protected.
        graded.begin_frame();
        let new_hash = test_hash(&[0xFF; 8]);
        let new_key = (2, LutKey::Snapshot(Some(new_hash)));
        graded.trim_luts(Graded::MAX_CACHED_LUTS - 1);
        assert_eq!(graded.luts.len(), Graded::MAX_CACHED_LUTS - 1);
        graded.lut_use += 1;
        graded.luts.insert(
            new_key,
            (
                LutTexture {
                    view: test_view(&device, wgpu::TextureDimension::D3),
                    resident: callbacks.track_residency(32),
                    uploaded: Default::default(),
                },
                (graded.frame, graded.lut_use),
            ),
        );
        graded.trim_luts(Graded::MAX_CACHED_LUTS - 1);
        assert!(graded.luts.contains_key(&new_key));
    }
}
