use super::*;
use bytemuck::{Pod, Zeroable};
use nara_core::Color;
use nara_render_core::gpu::{
    GpuAllocation, GpuAllocationId, ImageMipDemand, PhysicalImageRevision, RasterPipeline,
    bind_group, sampler_binding, texture_binding,
};
use std::collections::HashMap;
use wgpu::{
    BindGroupLayoutEntry as Entry, BindingType as Binding, ShaderStages as Stages,
    TextureFormat as Format,
};

pub(super) const DEFAULT_LAYER_CACHE_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
const COMPOSITE_LABEL: &str = "nara_sprite_3d.layers";

#[derive(Clone)]
pub(super) struct ResolvedLayer {
    pub image: Arc<ImageAsset>,
    pub normal: Option<Arc<ImageAsset>>,
    pub tint: Color,
}

pub(super) fn sanitize_layer_tint(tint: Color) -> Color {
    let channel = |v: f32| if v.is_finite() { v.max(0.0) } else { 1.0 };
    let alpha = if tint.a.is_finite() {
        tint.a.clamp(0.0, 1.0)
    } else {
        1.0
    };
    Color::rgba(channel(tint.r), channel(tint.g), channel(tint.b), alpha)
}

pub(super) fn quantize_tint_bits(tint: Color) -> [u32; 4] {
    let c = sanitize_layer_tint(tint);
    let bits = |v: f32| if v == 0.0 { 0u32 } else { v.to_bits() };
    [bits(c.r), bits(c.g), bits(c.b), bits(c.a)]
}

#[repr(C, align(16))]
#[derive(Clone, Copy, Pod, Zeroable)]
struct LayerParamsGpu {
    tint: [f32; 4],
    flags: [f32; 4], // x > 0.5 => sample layer normal map
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LayerKeyEntry {
    albedo_hash: [u8; 32],
    albedo_rev: PhysicalImageRevision,
    tint_bits: [u32; 4],
    normal_hash: Option<[u8; 32]>,
    normal_rev: PhysicalImageRevision,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LayerCompositeKey {
    extent: [u32; 2],
    has_normal: bool,
    entries: Vec<LayerKeyEntry>,
}

struct CompositeEntry {
    albedo_view: wgpu::TextureView,
    normal_view: Option<wgpu::TextureView>,
    allocation: GpuAllocation,
}

struct CommittedRecord<V> {
    value: V,
    bytes: u64,
    last_used: u64,
}

struct PendingRecord<V> {
    value: V,
    bytes: u64,
    last_used: u64,
    owner: Option<RenderViewId>,
}

struct CompositeStore<K, V> {
    budget_bytes: u64,
    committed_bytes: u64,
    pending_bytes: u64,
    frame: u64,
    committed: HashMap<K, CommittedRecord<V>>,
    pending: HashMap<K, PendingRecord<V>>,
}

impl<K, V> CompositeStore<K, V> {
    fn new(budget_bytes: u64) -> Self {
        Self {
            budget_bytes,
            committed_bytes: 0,
            pending_bytes: 0,
            frame: 0,
            committed: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    fn begin_frame(&mut self) {
        self.discard_pending();
        self.frame = self.frame.saturating_add(1);
    }

    fn discard_pending(&mut self) {
        self.pending.clear();
        self.pending_bytes = 0;
    }

    fn discard_views(&mut self, views: &[RenderViewId]) {
        if views.is_empty() || self.pending.is_empty() {
            return;
        }
        let mut dropped = 0u64;
        self.pending.retain(|_, entry| {
            let remove = entry.owner.is_none_or(|id| views.contains(&id));
            if remove {
                dropped = dropped.saturating_add(entry.bytes);
            }
            !remove
        });
        self.pending_bytes = self.pending_bytes.saturating_sub(dropped);
    }

    #[cfg(test)]
    fn total_bytes(&self) -> u64 {
        self.committed_bytes.saturating_add(self.pending_bytes)
    }
}

impl<K: Eq + std::hash::Hash + Clone, V> CompositeStore<K, V> {
    fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        if let Some(entry) = self.committed.get_mut(key) {
            entry.last_used = self.frame;
            return Some(&mut entry.value);
        }
        if let Some(entry) = self.pending.get_mut(key) {
            entry.last_used = self.frame;
            return Some(&mut entry.value);
        }
        None
    }

    fn reserve_space(&mut self, entry_bytes: u64) -> Result<(), WgpuRenderError> {
        if entry_bytes > self.budget_bytes {
            return Err(WgpuRenderError::Capacity("3D sprite layer composite cache"));
        }
        let pinned_committed: u64 = self
            .committed
            .values()
            .filter(|entry| entry.last_used >= self.frame)
            .fold(0u64, |acc, entry| acc.saturating_add(entry.bytes));
        if pinned_committed
            .saturating_add(self.pending_bytes)
            .saturating_add(entry_bytes)
            > self.budget_bytes
        {
            return Err(WgpuRenderError::Capacity("3D sprite layer composite cache"));
        }
        while self
            .committed_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(entry_bytes)
            > self.budget_bytes
        {
            let victim = self
                .committed
                .iter()
                .filter_map(|(k, v)| (v.last_used < self.frame).then_some((k, v.last_used)))
                .min_by_key(|&(_, last_used)| last_used)
                .map(|(k, _)| k.clone());
            let Some(key) = victim else {
                break;
            };
            if let Some(removed) = self.committed.remove(&key) {
                self.committed_bytes = self.committed_bytes.saturating_sub(removed.bytes);
            }
        }
        if self
            .committed_bytes
            .saturating_add(self.pending_bytes)
            .saturating_add(entry_bytes)
            > self.budget_bytes
        {
            return Err(WgpuRenderError::Capacity("3D sprite layer composite cache"));
        }
        Ok(())
    }

    fn insert_pending(&mut self, key: K, value: V, bytes: u64, owner: Option<RenderViewId>) {
        if let Some(previous) = self.pending.insert(
            key,
            PendingRecord {
                value,
                bytes,
                last_used: self.frame,
                owner,
            },
        ) {
            self.pending_bytes = self.pending_bytes.saturating_sub(previous.bytes);
        }
        self.pending_bytes = self.pending_bytes.saturating_add(bytes);
    }

    #[cfg(test)]
    fn commit_target(&mut self) {
        let drained: Vec<_> = self.pending.drain().collect();
        self.pending_bytes = 0;
        for (key, entry) in drained {
            if let Some(previous) = self.committed.insert(
                key,
                CommittedRecord {
                    value: entry.value,
                    bytes: entry.bytes,
                    last_used: entry.last_used,
                },
            ) {
                self.committed_bytes = self.committed_bytes.saturating_sub(previous.bytes);
            }
            self.committed_bytes = self.committed_bytes.saturating_add(entry.bytes);
        }
    }

    fn commit_views(&mut self, views: &[RenderViewId]) {
        if views.is_empty() || self.pending.is_empty() {
            return;
        }
        let keys: Vec<K> = self
            .pending
            .iter()
            .filter(|(_, entry)| entry.owner.is_none_or(|id| views.contains(&id)))
            .map(|(k, _)| k.clone())
            .collect();
        for key in keys {
            if let Some(entry) = self.pending.remove(&key) {
                self.pending_bytes = self.pending_bytes.saturating_sub(entry.bytes);
                if let Some(previous) = self.committed.insert(
                    key,
                    CommittedRecord {
                        value: entry.value,
                        bytes: entry.bytes,
                        last_used: entry.last_used,
                    },
                ) {
                    self.committed_bytes = self.committed_bytes.saturating_sub(previous.bytes);
                }
                self.committed_bytes = self.committed_bytes.saturating_add(entry.bytes);
            }
        }
    }
}

pub(super) struct CompositeResult {
    pub albedo_view: wgpu::TextureView,
    pub normal_view: Option<wgpu::TextureView>,
    pub allocation_id: Option<GpuAllocationId>,
}

fn composite_layouts() -> [Vec<Entry>; 2] {
    let texture = |binding: u32| Entry {
        binding,
        visibility: Stages::FRAGMENT,
        ty: Binding::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    };
    [
        vec![Entry {
            binding: 0,
            visibility: Stages::FRAGMENT,
            ty: Binding::Buffer {
                ty: wgpu::BufferBindingType::Storage { read_only: true },
                has_dynamic_offset: false,
                min_binding_size: wgpu::BufferSize::new(size_of::<LayerParamsGpu>() as u64),
            },
            count: None,
        }],
        vec![
            texture(0),
            texture(1),
            Entry {
                binding: 2,
                visibility: Stages::FRAGMENT,
                ty: Binding::Sampler(wgpu::SamplerBindingType::NonFiltering),
                count: None,
            },
        ],
    ]
}

struct LayerCompositeGpu {
    params_layout: wgpu::BindGroupLayout,
    layer_layout: wgpu::BindGroupLayout,
    albedo_pipeline: wgpu::RenderPipeline,
    normal_pipeline: wgpu::RenderPipeline,
    nearest_sampler: wgpu::Sampler,
    params_buffer: Option<(wgpu::Buffer, wgpu::BindGroup, usize)>,
    frame_cursor: usize,
}

impl LayerCompositeGpu {
    fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let device = gpu.device();
        let [params_entries, layer_entries] = composite_layouts();
        let params_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(COMPOSITE_LABEL),
            entries: &params_entries,
        });
        let layer_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some(COMPOSITE_LABEL),
            entries: &layer_entries,
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(COMPOSITE_LABEL),
            bind_group_layouts: &[Some(&params_layout), Some(&layer_layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(COMPOSITE_LABEL),
            source: wgpu::ShaderSource::Wgsl(
                crate::shader::builtin::SPRITE_3D_LAYER_COMPOSITE().into(),
            ),
        });
        let blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::SrcAlpha,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::One,
                dst_factor: wgpu::BlendFactor::OneMinusSrcAlpha,
                operation: wgpu::BlendOperation::Add,
            },
        };
        let make_pipeline = |entry: &str, format: Format| {
            let targets = [Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })];
            RasterPipeline {
                layout: Some(&layout),
                vertex: (&module, "vs_fullscreen"),
                cache: gpu.pipeline_cache(),
                ..RasterPipeline::fullscreen(COMPOSITE_LABEL, &module, entry, &targets)
            }
            .create(device)
        };
        let albedo_pipeline = make_pipeline("fs_albedo", Format::Rgba8UnormSrgb);
        let normal_pipeline = make_pipeline("fs_normal", Format::Rgba8Unorm);
        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some(COMPOSITE_LABEL),
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });
        Self {
            params_layout,
            layer_layout,
            albedo_pipeline,
            normal_pipeline,
            nearest_sampler,
            params_buffer: None,
            frame_cursor: 0,
        }
    }

    fn upload_params(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        params: &[LayerParamsGpu],
    ) -> (wgpu::BindGroup, u32) {
        let count = params.len();
        let needs_new = match &self.params_buffer {
            Some((_, _, cap)) => self.frame_cursor + count > *cap,
            None => true,
        };
        if needs_new {
            let capacity = (self.frame_cursor + count).next_power_of_two().max(64);
            let buffer = gpu.create_buffer(&wgpu::BufferDescriptor {
                label: Some(COMPOSITE_LABEL),
                size: (capacity * size_of::<LayerParamsGpu>()) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let group = bind_group(
                gpu.device(),
                "sprite layer composite params",
                &self.params_layout,
                &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                }],
            );
            self.params_buffer = Some((buffer, group, capacity));
            self.frame_cursor = 0;
        }
        let base = self.frame_cursor;
        let (buffer, group, _) = self.params_buffer.as_ref().expect("buffer allocated");
        gpu.write_buffer(
            buffer,
            (base * size_of::<LayerParamsGpu>()) as u64,
            bytemuck::cast_slice(params),
        );
        self.frame_cursor += count;
        (group.clone(), base as u32)
    }
}

pub(super) struct LayerCompositeCache {
    store: CompositeStore<LayerCompositeKey, CompositeEntry>,
    gpu_state: Option<LayerCompositeGpu>,
}

impl Default for LayerCompositeCache {
    fn default() -> Self {
        Self {
            store: CompositeStore::new(DEFAULT_LAYER_CACHE_BUDGET_BYTES),
            gpu_state: None,
        }
    }
}

impl LayerCompositeCache {
    pub fn begin_frame(&mut self) {
        self.store.begin_frame();
        if let Some(gpu_state) = &mut self.gpu_state {
            gpu_state.frame_cursor = 0;
        }
    }

    pub fn commit_views(&mut self, views: &[RenderViewId]) {
        self.store.commit_views(views);
    }

    pub fn discard_views(&mut self, views: &[RenderViewId]) {
        self.store.discard_views(views);
    }

    pub fn discard_pending(&mut self) {
        self.store.discard_pending();
    }

    pub fn resolve(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        view_id: RenderViewId,
        layers: &[ResolvedLayer],
    ) -> Result<CompositeResult, WgpuRenderError> {
        let base_extent = layers[0].image.extent();
        let max_dim = gpu.device().limits().max_texture_dimension_2d.max(1);
        let width = base_extent.width.clamp(1, max_dim);
        let height = base_extent.height.clamp(1, max_dim);
        let has_normal = layers.iter().any(|l| l.normal.is_some());

        let mut key_entries = Vec::with_capacity(layers.len());
        let mut layer_views = Vec::with_capacity(layers.len());
        let mut params = Vec::with_capacity(layers.len());
        let white = gpu.white_image()?;

        for layer in layers {
            let img = &layer.image;
            submit_layer_mip_demand(gpu, img);
            let (albedo_view, _, albedo_rev) = gpu.sampled_image_with_residency(img)?;
            let (normal_view, normal_hash, normal_rev) = match &layer.normal {
                Some(n) => {
                    submit_layer_mip_demand(gpu, n);
                    let (view, _, rev) = gpu.sampled_image_with_residency(n)?;
                    (view, Some(n.content_hash().as_bytes()), rev)
                }
                None => (white.clone(), None, PhysicalImageRevision::ZERO),
            };
            let tint = sanitize_layer_tint(layer.tint);
            key_entries.push(LayerKeyEntry {
                albedo_hash: img.content_hash().as_bytes(),
                albedo_rev,
                tint_bits: quantize_tint_bits(tint),
                normal_hash,
                normal_rev,
            });
            layer_views.push((albedo_view, normal_view));
            params.push(LayerParamsGpu {
                tint: [tint.r, tint.g, tint.b, tint.a],
                flags: [
                    if layer.normal.is_some() { 1.0 } else { 0.0 },
                    0.0,
                    0.0,
                    0.0,
                ],
            });
        }

        let key = LayerCompositeKey {
            extent: [width, height],
            has_normal,
            entries: key_entries,
        };
        if let Some(entry) = self.store.get_mut(&key) {
            return Ok(CompositeResult {
                albedo_view: entry.albedo_view.clone(),
                normal_view: entry.normal_view.clone(),
                allocation_id: draw::tracked(entry.allocation.id()),
            });
        }

        let bytes = composite_entry_bytes(width, height, has_normal);
        self.store.reserve_space(bytes)?;

        let gpu_state = self
            .gpu_state
            .get_or_insert_with(|| LayerCompositeGpu::new(gpu));
        let (params_group, base_instance) = gpu_state.upload_params(gpu, &params);
        let layer_groups: Vec<wgpu::BindGroup> = layer_views
            .iter()
            .map(|(albedo_view, normal_view)| {
                bind_group(
                    gpu.device(),
                    "sprite layer composite source",
                    &gpu_state.layer_layout,
                    &[
                        texture_binding(0, albedo_view),
                        texture_binding(1, normal_view),
                        sampler_binding(2, &gpu_state.nearest_sampler),
                    ],
                )
            })
            .collect();

        let make_target = |gpu: &mut RenderFeature3dPrepare<'_, '_>, format: Format| {
            gpu.create_texture(&wgpu::TextureDescriptor {
                label: Some(COMPOSITE_LABEL),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                    | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
            .create_view(&Default::default())
        };
        let albedo_view = make_target(gpu, Format::Rgba8UnormSrgb);
        let normal_view = has_normal.then(|| make_target(gpu, Format::Rgba8Unorm));

        {
            let mut pass = gpu.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("sprite3d layer composite albedo"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &albedo_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&gpu_state.albedo_pipeline);
            pass.set_bind_group(0, &params_group, &[]);
            for (i, group) in layer_groups.iter().enumerate() {
                pass.set_bind_group(1, group, &[]);
                let instance = base_instance + i as u32;
                pass.draw(0..3, instance..instance + 1);
            }
        }
        if let Some(normal_target) = &normal_view {
            let mut pass = gpu.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("sprite3d layer composite normal"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: normal_target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.5,
                            g: 0.5,
                            b: 1.0,
                            a: 0.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&gpu_state.normal_pipeline);
            pass.set_bind_group(0, &params_group, &[]);
            for (i, group) in layer_groups.iter().enumerate() {
                pass.set_bind_group(1, group, &[]);
                let instance = base_instance + i as u32;
                pass.draw(0..3, instance..instance + 1);
            }
        }

        let allocation = GpuAllocation::default();
        let allocation_id = draw::tracked(allocation.id());
        let result = CompositeResult {
            albedo_view: albedo_view.clone(),
            normal_view: normal_view.clone(),
            allocation_id,
        };
        self.store.insert_pending(
            key,
            CompositeEntry {
                albedo_view,
                normal_view,
                allocation,
            },
            bytes,
            Some(view_id),
        );
        Ok(result)
    }
}

fn composite_entry_bytes(width: u32, height: u32, has_normal: bool) -> u64 {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4)
        .saturating_mul(if has_normal { 2 } else { 1 })
}

fn submit_layer_mip_demand(gpu: &mut RenderFeature3dPrepare<'_, '_>, image: &ImageAsset) {
    if image.mip_level_count() <= 1 || image.extent().width.max(image.extent().height) <= 128 {
        gpu.submit_mip_demand(ImageMipDemand::pinned(image.content_hash()));
    } else {
        gpu.submit_mip_demand(ImageMipDemand::new(image.content_hash(), 0, 64));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tint_quantization_canonicalizes_negative_zero_and_non_finite() {
        assert_eq!(
            quantize_tint_bits(Color::rgba(-0.0, 0.5, 1.0, -0.0)),
            quantize_tint_bits(Color::rgba(0.0, 0.5, 1.0, 0.0))
        );
        assert_eq!(
            quantize_tint_bits(Color::rgba(f32::NAN, f32::INFINITY, -2.0, 5.0)),
            quantize_tint_bits(Color::rgba(1.0, 1.0, 0.0, 1.0))
        );
    }

    #[test]
    fn pending_composites_discard_on_failed_target_and_commit_on_published_target() {
        let mut store = CompositeStore::<u32, GpuAllocation>::new(DEFAULT_LAYER_CACHE_BUDGET_BYTES);
        let [view_a, view_b] = std::array::from_fn(|_| RenderViewId::try_acquire().unwrap());
        let sixteen_mib = composite_entry_bytes(2048, 2048, false);
        assert_eq!(sixteen_mib, 16 * 1024 * 1024);

        store.begin_frame();
        store.reserve_space(sixteen_mib).unwrap();
        let alloc_a = GpuAllocation::default();
        let id_a = alloc_a.id();
        store.insert_pending(1, alloc_a, sixteen_mib, Some(view_a));
        // Pending entries are reusable within the same recording pass.
        assert!(store.get_mut(&1).is_some());
        assert_eq!(store.total_bytes(), sixteen_mib);

        // A second view stages another entry; discarding view_b leaves view_a intact.
        store.reserve_space(sixteen_mib).unwrap();
        let alloc_b = GpuAllocation::default();
        let id_b = alloc_b.id();
        store.insert_pending(2, alloc_b, sixteen_mib, Some(view_b));
        assert_eq!(store.total_bytes(), 2 * sixteen_mib);

        store.discard_views(&[view_b]);
        assert!(
            !id_b.is_live(),
            "discarded pending allocation must drop immediately"
        );
        assert!(store.get_mut(&2).is_none());
        assert!(id_a.is_live());
        assert_eq!(store.total_bytes(), sixteen_mib);

        // Committing view_a persists it across frames; discarding an uncommitted entry drops it.
        store.commit_views(&[view_a]);
        store.begin_frame();
        assert!(store.get_mut(&1).is_some());
        assert!(id_a.is_live());

        store.reserve_space(sixteen_mib).unwrap();
        let alloc_c = GpuAllocation::default();
        let id_c = alloc_c.id();
        store.insert_pending(3, alloc_c, sixteen_mib, Some(view_a));
        assert_eq!(store.total_bytes(), 2 * sixteen_mib);
        store.discard_pending();
        assert!(!id_c.is_live());
        assert!(store.get_mut(&3).is_none());
        assert_eq!(store.total_bytes(), sixteen_mib);
    }

    #[test]
    fn budget_caps_same_frame_composites_at_64_mib_and_evicts_prior_frames_lru() {
        let mut store = CompositeStore::<u32, ()>::new(DEFAULT_LAYER_CACHE_BUDGET_BYTES);
        let sixteen_mib = composite_entry_bytes(2048, 2048, false);
        let thirty_two_mib = composite_entry_bytes(2048, 2048, true);
        assert_eq!(sixteen_mib, 16 * 1024 * 1024);
        assert_eq!(thirty_two_mib, 32 * 1024 * 1024);

        // Frame 1: 7 x 16 MiB requests can admit at most 4 (64 MiB), rejecting 5..=7 cleanly.
        store.begin_frame();
        let mut admitted = 0u32;
        for key in 1..=7u32 {
            match store.reserve_space(sixteen_mib) {
                Ok(()) => {
                    store.insert_pending(key, (), sixteen_mib, None);
                    admitted += 1;
                }
                Err(WgpuRenderError::Capacity(_)) => {}
                Err(other) => panic!("unexpected error: {other:?}"),
            }
            assert!(store.total_bytes() <= DEFAULT_LAYER_CACHE_BUDGET_BYTES);
        }
        assert_eq!(admitted, 4);
        assert_eq!(store.total_bytes(), DEFAULT_LAYER_CACHE_BUDGET_BYTES);
        store.commit_target();

        // Single entry larger than 64 MiB fails without evicting existing committed entries.
        store.begin_frame();
        assert!(matches!(
            store.reserve_space(DEFAULT_LAYER_CACHE_BUDGET_BYTES + 4),
            Err(WgpuRenderError::Capacity(_))
        ));
        assert_eq!(store.committed.len(), 4);

        // Frame 2: touch keys 3 and 4 so keys 1 and 2 are the oldest cold entries, then
        // allocate one 32 MiB (albedo + normal) composite — keys 1 and 2 are evicted cleanly.
        assert!(store.get_mut(&3).is_some());
        assert!(store.get_mut(&4).is_some());
        store.reserve_space(thirty_two_mib).unwrap();
        store.insert_pending(10, (), thirty_two_mib, None);
        assert!(!store.committed.contains_key(&1));
        assert!(!store.committed.contains_key(&2));
        assert!(store.committed.contains_key(&3));
        assert!(store.committed.contains_key(&4));
        assert_eq!(store.total_bytes(), DEFAULT_LAYER_CACHE_BUDGET_BYTES);

        // Another 16 MiB in the same frame cannot evict current-frame entries 3, 4, or pending 10.
        assert!(matches!(
            store.reserve_space(sixteen_mib),
            Err(WgpuRenderError::Capacity(_))
        ));
        assert_eq!(store.total_bytes(), DEFAULT_LAYER_CACHE_BUDGET_BYTES);
    }

    #[test]
    fn webgpu_core_layer_composite() {
        let entries = composite_layouts();
        let groups = entries.each_ref().map(Vec::as_slice);
        nara_render_3d::assert_webgpu_core_layout("sprite3d_layer_composite", &groups);
        let source = crate::shader::builtin::SPRITE_3D_LAYER_COMPOSITE();
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::default(),
        )
        .validate(&module)
        .unwrap();
        for (name, stage) in [
            ("vs_fullscreen", Stages::VERTEX),
            ("fs_albedo", Stages::FRAGMENT),
            ("fs_normal", Stages::FRAGMENT),
        ] {
            let index = module
                .entry_points
                .iter()
                .position(|entry| entry.name == name)
                .unwrap();
            let used = info.get_entry_point(index);
            for (handle, var) in module.global_variables.iter() {
                if !used[handle].is_empty()
                    && let Some(b) = var.binding.as_ref()
                {
                    let entry = &groups[b.group as usize][b.binding as usize];
                    assert_eq!(entry.binding, b.binding);
                    assert!(entry.visibility.contains(stage));
                    if let (
                        naga::TypeInner::Array { stride, .. },
                        Binding::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: true },
                            ..
                        },
                    ) = (&module.types[var.ty].inner, entry.ty)
                    {
                        assert_eq!(*stride as usize, size_of::<LayerParamsGpu>());
                    }
                }
            }
        }
    }
}
