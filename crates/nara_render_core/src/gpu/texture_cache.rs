use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use crate::Extent2d;

use super::{
    GpuAllocation, GpuAllocationId, GpuContext, GpuEpoch, RenderTargetView, WgpuNativeWorkStats,
    WgpuRenderError,
};

// Engine safety ceiling against unbounded lease leaks when no explicit active cap is configured.
// Normal multi-viewport, split-screen, and pipelined 3D frames scale dynamically (like Bevy/Godot).
const SAFETY_MAX_ACTIVE_TEXTURES: usize = 4096;
// Evict idle transient textures unused for this many committed frames (~1s at 60 FPS),
// preventing thrashing on throttled multi-frame passes (e.g. CSM cascade 2 / planar reflections)
// while reclaiming old resized/closed viewport targets automatically.
pub(super) const IDLE_EVICTION_FRAMES: u64 = 64;

/// Cumulative checkout statistics for pooled render targets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TextureCacheStats {
    pub created: u64,
    pub reused: u64,
    pub idle: usize,
}

/// The complete creation descriptor for a reusable transient texture and its default view.
#[derive(Hash, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PooledTextureDescriptor {
    pub size: wgpu::Extent3d,
    pub format: wgpu::TextureFormat,
    pub usage: wgpu::TextureUsages,
    pub dimension: wgpu::TextureDimension,
    /// `None` selects WGPU's default view dimension for the texture.
    pub view_dimension: Option<wgpu::TextureViewDimension>,
    pub view_aspect: wgpu::TextureAspect,
    pub sample_count: u32,
    pub mip_level_count: u32,
}

/// Match WGPU's selection between backend and WebGPU format tables.
pub(super) fn device_format_features(
    adapter: &wgpu::Adapter,
    features: wgpu::Features,
    format: wgpu::TextureFormat,
) -> wgpu::TextureFormatFeatures {
    if features.contains(wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES)
        || !adapter
            .get_downlevel_capabilities()
            .flags
            .contains(wgpu::DownlevelFlags::WEBGPU_TEXTURE_FORMAT_SUPPORT)
    {
        adapter.get_texture_format_features(format)
    } else {
        format.guaranteed_format_features(features)
    }
}

impl PooledTextureDescriptor {
    pub(super) fn attachment_only(self) -> bool {
        use wgpu::TextureUsages as Usage;
        self.dimension == wgpu::TextureDimension::D2
            && self.size.depth_or_array_layers == 1
            && self.mip_level_count == 1
            && self.usage.contains(Usage::RENDER_ATTACHMENT)
            && (Usage::RENDER_ATTACHMENT | Usage::TRANSIENT_ATTACHMENT).contains(self.usage)
    }

    /// Derive usage for a clear/discard attachment confined to one physical pass.
    /// The hardware hint permits transient usage. Only Metal guarantees zero backing.
    #[must_use]
    pub fn transient_attachment_usage(self, transient_saves_memory: bool) -> wgpu::TextureUsages {
        let transient = wgpu::TextureUsages::TRANSIENT_ATTACHMENT;
        if transient_saves_memory && self.attachment_only() {
            self.usage | transient
        } else {
            self.usage - transient
        }
    }

    /// Opt a single-pass clear/discard attachment into transient storage when supported.
    #[must_use]
    pub fn with_transient_attachment(mut self, transient_saves_memory: bool) -> Self {
        self.usage = self.transient_attachment_usage(transient_saves_memory);
        self
    }

    pub(super) fn image_output(image: crate::RenderImagePacket) -> Self {
        Self::target(image.extent(), super::WgpuImageOutput::format_for(image))
    }

    /// Use the pool's allocation rules for a texture owned directly by a pass.
    #[must_use]
    pub fn allocation_descriptor(self, label: &str) -> wgpu::TextureDescriptor<'_> {
        wgpu::TextureDescriptor {
            label: Some(label),
            size: self.size,
            mip_level_count: self.mip_level_count,
            sample_count: self.sample_count,
            dimension: self.dimension,
            format: self.format,
            usage: self.usage,
            view_formats: &[],
            texture_binding_view_dimension: self.view_dimension,
        }
    }

    pub(super) fn backing_bytes(self, memoryless_attachments: bool) -> u64 {
        estimated_allocation_bytes(
            &self.allocation_descriptor("nara_render_target"),
            memoryless_attachments,
        )
    }

    #[must_use]
    pub const fn target(extent: Extent2d, format: wgpu::TextureFormat) -> Self {
        Self {
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                .union(wgpu::TextureUsages::TEXTURE_BINDING)
                .union(wgpu::TextureUsages::COPY_SRC),
            dimension: wgpu::TextureDimension::D2,
            view_dimension: Some(wgpu::TextureViewDimension::D2),
            view_aspect: wgpu::TextureAspect::All,
            sample_count: 1,
            mip_level_count: 1,
        }
    }

    /// Resolves an omitted view dimension before comparing or storing the descriptor.
    pub(super) fn normalized(mut self) -> Self {
        self.view_dimension = Some(self.resolved_view_dimension());
        self
    }

    /// Queue writes run before the entire submission. WebGPU forbids queue writes to
    /// Depth32Float, so its COPY_DST copies are encoder-ordered and can share slots.
    pub(super) fn can_alias(&self) -> bool {
        !self.usage.contains(wgpu::TextureUsages::COPY_DST)
            || self.format == wgpu::TextureFormat::Depth32Float
    }

    fn resolved_view_dimension(self) -> wgpu::TextureViewDimension {
        use wgpu::{TextureDimension, TextureViewDimension};

        self.view_dimension.unwrap_or(match self.dimension {
            TextureDimension::D1 => TextureViewDimension::D1,
            TextureDimension::D2 if self.size.depth_or_array_layers == 1 => {
                TextureViewDimension::D2
            }
            TextureDimension::D2 => TextureViewDimension::D2Array,
            TextureDimension::D3 => TextureViewDimension::D3,
        })
    }

    pub(super) fn validate_on(self, context: &GpuContext) -> Result<(), WgpuRenderError> {
        let device = context.device();
        let features = device.features();
        self.validate(device.limits(), features, |format| {
            device_format_features(context.adapter(), features, format)
        })
    }

    fn validate(
        self,
        limits: wgpu::Limits,
        device_features: wgpu::Features,
        query_format: impl Fn(wgpu::TextureFormat) -> wgpu::TextureFormatFeatures,
    ) -> Result<(), WgpuRenderError> {
        use wgpu::TextureDimension::{D1, D2, D3};
        use wgpu::{TextureUsages, TextureViewDimension};

        let size = self.size;
        let allowed = match self.dimension {
            D1 => {
                size.width <= limits.max_texture_dimension_1d
                    && size.height == 1
                    && size.depth_or_array_layers == 1
            }
            D2 => {
                size.width.max(size.height) <= limits.max_texture_dimension_2d
                    && size.depth_or_array_layers <= limits.max_texture_array_layers
            }
            D3 => {
                size.width.max(size.height).max(size.depth_or_array_layers)
                    <= limits.max_texture_dimension_3d
            }
        };
        if !allowed || size.width == 0 || size.height == 0 || size.depth_or_array_layers == 0 {
            return Err(WgpuRenderError::Capacity("pooled texture extent"));
        }
        if (self.dimension != D2 && self.format.is_depth_stencil_format())
            || (self.dimension == D1
                && (self.format.is_compressed()
                    || self.usage.contains(TextureUsages::RENDER_ATTACHMENT)))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled texture dimension is incompatible with its format or usage",
            ));
        }
        if !device_features.contains(self.format.required_features()) {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled texture format requires features not enabled on the device",
            ));
        }
        let format = query_format(self.format);
        if self.mip_level_count == 0
            || self.mip_level_count > size.max_mips(self.dimension)
            || !format.flags.sample_count_supported(self.sample_count)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid pooled texture mip or sample count",
            ));
        }
        let (mut width_multiple, mut height_multiple) = if self.format.is_compressed() {
            self.format.block_dimensions()
        } else {
            self.format.size_multiple_requirement()
        };
        if self.format.is_multi_planar_format() {
            width_multiple <<= self.mip_level_count - 1;
            height_multiple <<= self.mip_level_count - 1;
        }
        if !size.width.is_multiple_of(width_multiple)
            || !size.height.is_multiple_of(height_multiple)
        {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled texture extent is incompatible with its format",
            ));
        }
        let usage_supported = !self.usage.is_empty()
            && match self.format.planes() {
                // WGPU requires each plane's format to support the requested usage.
                Some(planes) => (0..planes).all(|plane| {
                    wgpu::TextureAspect::from_plane(plane)
                        .and_then(|aspect| self.format.aspect_specific_format(aspect))
                        .is_some_and(|format| {
                            device_features.contains(format.required_features())
                                && query_format(format).allowed_usages.contains(self.usage)
                        })
                }),
                None => format.allowed_usages.contains(self.usage),
            };
        if !usage_supported {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid pooled texture usage",
            ));
        }
        if self.usage.contains(TextureUsages::TRANSIENT_ATTACHMENT) && !self.attachment_only() {
            return Err(WgpuRenderError::InvalidTarget(
                "transient attachments require a single-mip, single-layer 2D render attachment",
            ));
        }

        let view_dimension = self.resolved_view_dimension();
        if self.sample_count > 1
            && (self.dimension != D2
                || view_dimension != TextureViewDimension::D2
                || self.mip_level_count != 1
                || size.depth_or_array_layers != 1
                || self.usage.contains(TextureUsages::STORAGE_BINDING)
                || !self.usage.contains(TextureUsages::RENDER_ATTACHMENT))
        {
            return Err(WgpuRenderError::InvalidTarget(
                "multisampling requires a single-mip, single-layer 2D render attachment without storage usage",
            ));
        }
        if view_dimension.compatible_texture_dimension() != self.dimension {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled view dimension is incompatible with its texture",
            ));
        }
        let valid_cube = match view_dimension {
            TextureViewDimension::Cube => {
                size.width == size.height && size.depth_or_array_layers == 6
            }
            TextureViewDimension::CubeArray => {
                size.width == size.height && size.depth_or_array_layers.is_multiple_of(6)
            }
            _ => true,
        };
        if !valid_cube {
            return Err(WgpuRenderError::InvalidTarget(
                "cubemap views require square faces and six layers per cube",
            ));
        }
        if self
            .format
            .aspect_specific_format(self.view_aspect)
            .is_none()
        {
            return Err(WgpuRenderError::InvalidTarget(
                "pooled view aspect is incompatible with its texture format",
            ));
        }
        Ok(())
    }
}

pub(super) fn estimated_allocation_bytes(
    descriptor: &wgpu::TextureDescriptor<'_>,
    memoryless_attachments: bool,
) -> u64 {
    if memoryless_attachments
        && descriptor
            .usage
            .contains(wgpu::TextureUsages::TRANSIENT_ATTACHMENT)
    {
        return 0;
    }
    (0..descriptor.mip_level_count)
        .filter_map(|mip| descriptor.mip_level_size(mip))
        .map(|size| descriptor.format.theoretical_memory_footprint(size))
        .fold(0, u64::saturating_add)
        .saturating_mul(u64::from(descriptor.sample_count))
}

#[derive(Debug)]
struct GpuTextureHandle {
    _resident: super::ResidentBytes,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
}

#[derive(Debug)]
struct CachedTexture<H = GpuTextureHandle> {
    handle: H,
    ordinal: u64,
    allocation: OnceLock<GpuAllocation>,
    descriptor: PooledTextureDescriptor,
    estimated_bytes: u64,
    last_used_frame: u64,
}

#[derive(Debug)]
struct TexturePool<H = GpuTextureHandle> {
    epoch: Option<GpuEpoch>,
    textures: VecDeque<CachedTexture<H>>,
    max_active: usize,
    active: usize,
    active_bytes: u64,
    frame: u64,
    created: u64,
    reused: u64,
}

impl<H> Default for TexturePool<H> {
    fn default() -> Self {
        Self {
            epoch: None,
            textures: VecDeque::new(),
            max_active: 0,
            active: 0,
            active_bytes: 0,
            frame: 0,
            created: 0,
            reused: 0,
        }
    }
}

#[derive(Clone, Copy)]
enum PoolKind {
    Transient,
    History,
}

// Lease returns and budget changes share one critical section. History can claim up to
// one quarter of the ceiling, and transients can borrow all unused history capacity.
struct TexturePools<H = GpuTextureHandle> {
    transient: TexturePool<H>,
    history: TexturePool<H>,
    idle_budget_bytes: u64,
}

impl<H> TexturePools<H> {
    fn new(idle_budget_bytes: u64, max_active: usize, max_history: usize) -> Self {
        Self {
            transient: TexturePool {
                max_active,
                ..Default::default()
            },
            history: TexturePool {
                max_active: max_history,
                ..Default::default()
            },
            idle_budget_bytes,
        }
    }

    fn pool(&mut self, kind: PoolKind) -> &mut TexturePool<H> {
        match kind {
            PoolKind::Transient => &mut self.transient,
            PoolKind::History => &mut self.history,
        }
    }

    fn transient_budget(&self) -> u64 {
        self.idle_budget_bytes
            .saturating_sub(self.history.estimated_idle_bytes())
    }

    fn trim(&mut self, retired: &mut Vec<CachedTexture<H>>) {
        self.history.trim_idle(self.idle_budget_bytes / 4, retired);
        self.transient.trim_idle(self.transient_budget(), retired);
    }
}

fn lock_pool<H: Send + 'static>(
    cache: &Mutex<TexturePools<H>>,
) -> std::sync::MutexGuard<'_, TexturePools<H>> {
    loop {
        let poison = match cache.lock() {
            Ok(pool) => return pool,
            Err(e) => e,
        };
        static WARNED: OnceLock<()> = OnceLock::new();
        let mut pools = poison.into_inner();
        // Active reservations are RAII-owned. Idle handles can always be retired and recreated.
        let mut obsolete = Vec::new();
        for kind in [PoolKind::Transient, PoolKind::History] {
            let pool = pools.pool(kind);
            pool.active = pool.active.min(pool.max_active);
            obsolete.extend(pool.textures.drain(..));
            pool.created = pool.created.max(pool.active as u64);
        }
        cache.clear_poison();
        drop(pools);
        retire_cached_textures(obsolete);
        if WARNED.set(()).is_ok() {
            nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
                code: Some("nara.render.texture_pool_poison".into()),
                location: None,
                severity: nara_core::DiagnosticSeverity::Warning,
                message: "Recovered a poisoned texture pool and reconciled its accounting".into(),
            })
        }
    }
}
impl<H> TexturePool<H> {
    // Lease drops can arrive in any order. Prefer the most recently used cohort,
    // then restore its creation order so stable graph slots keep their bindings.
    fn take_matching(&mut self, descriptor: PooledTextureDescriptor) -> Option<CachedTexture<H>> {
        let index = self
            .textures
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, entry)| entry.descriptor == descriptor)
            .max_by_key(|(_, entry)| (entry.last_used_frame, std::cmp::Reverse(entry.ordinal)))?
            .0;
        self.textures.remove(index)
    }
    fn estimated_idle_bytes(&self) -> u64 {
        // Admission bounds this sum by the previous budget.
        self.textures
            .iter()
            .map(|texture| texture.estimated_bytes)
            .sum()
    }

    fn trim_idle(&mut self, budget_bytes: u64, retired: &mut Vec<CachedTexture<H>>) {
        let mut idle_bytes = self.estimated_idle_bytes();
        while (idle_bytes > budget_bytes || budget_bytes == 0)
            && let Some(oldest) = self.textures.pop_front()
        {
            idle_bytes -= oldest.estimated_bytes;
            retired.push(oldest);
        }
    }
}

pub struct TextureCache(Arc<Mutex<TexturePools>>, PoolKind);

impl Default for TextureCache {
    fn default() -> Self {
        Self::with_idle_budget_bytes(Self::DEFAULT_IDLE_BUDGET_BYTES)
    }
}

impl TextureCache {
    /// Engine safety ceiling for simultaneously active textures in an uncapped pool.
    pub const SAFETY_MAX_ACTIVE: usize = SAFETY_MAX_ACTIVE_TEXTURES;
    pub const DEFAULT_IDLE_BUDGET_BYTES: u64 = super::RenderMemoryBudget::DEFAULT_IDLE_BUDGET_BYTES;

    /// Creates a cache with a byte budget for the estimated backing memory of idle textures.
    #[must_use]
    pub fn with_idle_budget_bytes(budget_bytes: u64) -> Self {
        Self::with_limits(budget_bytes, SAFETY_MAX_ACTIVE_TEXTURES)
    }

    pub(super) fn with_max_active(max_active: usize) -> Self {
        Self::with_limits(
            Self::DEFAULT_IDLE_BUDGET_BYTES,
            max_active.clamp(1, SAFETY_MAX_ACTIVE_TEXTURES),
        )
    }

    fn with_limits(budget_bytes: u64, max_active: usize) -> Self {
        Self(
            Arc::new(Mutex::new(TexturePools::new(budget_bytes, max_active, 0))),
            PoolKind::Transient,
        )
    }

    pub(super) fn frame_pools() -> (Self, Self) {
        let transient = Self::default();
        let history = Self(Arc::clone(&transient.0), PoolKind::History);
        (transient, history)
    }

    pub(super) fn reset_frame_pools(&mut self, history: &mut Self) {
        self.reset();
        history.0 = Arc::clone(&self.0);
    }

    pub(super) fn combined_residency(&self) -> (u64, usize) {
        let pools = lock_pool(&self.0);
        (
            pools.transient.estimated_idle_bytes() + pools.history.estimated_idle_bytes(),
            pools.transient.active + pools.history.active,
        )
    }

    /// Updates the optional active texture lease ceiling (`None` uses [`Self::SAFETY_MAX_ACTIVE`]).
    pub fn set_max_active(&self, limit: Option<usize>) {
        let mut pools = lock_pool(&self.0);
        let pool = pools.pool(self.1);
        pool.max_active = limit.map_or(SAFETY_MAX_ACTIVE_TEXTURES, |n| {
            n.clamp(1, SAFETY_MAX_ACTIVE_TEXTURES)
        });
    }

    /// Advances the frame clock and retires idle textures unused for `IDLE_EVICTION_FRAMES`.
    pub fn advance_frame(&self) {
        let mut retired = Vec::new();
        {
            let mut pools = lock_pool(&self.0);
            let pool = pools.pool(self.1);
            pool.frame = pool.frame.saturating_add(1);
            let frame = pool.frame;
            // Returns append in frame order. Hits remove entries without reordering the rest.
            while let Some(texture) = pool
                .textures
                .pop_front_if(|t| frame.saturating_sub(t.last_used_frame) >= IDLE_EVICTION_FRAMES)
            {
                retired.push(texture);
            }
        }
        retire_cached_textures(retired);
    }

    /// Changes the idle byte budget and immediately evicts the oldest entries as needed.
    pub fn set_idle_budget_bytes(&self, budget_bytes: u64) {
        set_idle_budget_bytes_in(&self.0, budget_bytes);
    }

    pub(super) fn reset(&mut self) {
        reset_in(&mut self.0);
    }

    pub fn stats(&self) -> TextureCacheStats {
        let mut pools = lock_pool(&self.0);
        let idle = pools.pool(self.1);
        TextureCacheStats {
            created: idle.created,
            reused: idle.reused,
            idle: idle.textures.len(),
        }
    }

    /// Estimated backing memory available for reuse in this texture pool.
    #[cfg(feature = "gpu-resource-stats")]
    pub(super) fn tracked_bytes(&self) -> (u64, u64) {
        let mut pools = lock_pool(&self.0);
        let pool = pools.pool(self.1);
        (pool.active_bytes, pool.estimated_idle_bytes())
    }
    pub fn estimated_idle_bytes(&self) -> u64 {
        self.residency().0
    }

    pub(super) fn residency(&self) -> (u64, usize) {
        let mut pools = lock_pool(&self.0);
        let pool = pools.pool(self.1);
        (pool.estimated_idle_bytes(), pool.active)
    }

    pub(super) fn active_limits(&self) -> (usize, usize) {
        let mut pools = lock_pool(&self.0);
        let pool = pools.pool(self.1);
        (pool.active, pool.max_active)
    }

    /// Check room for a frame's leases before acquiring any of them. Only the renderer acquires
    /// leases. The epoch owner returns completed leases before recording the next frame.
    pub fn check_available(&self, count: usize) -> Result<(), WgpuRenderError> {
        let (active, limit) = self.active_limits();
        if count > limit {
            return Err(WgpuRenderError::Capacity("render frame texture leases"));
        }
        if count > limit.saturating_sub(active) {
            return Err(WgpuRenderError::TargetsBusy);
        }
        Ok(())
    }

    /// Leases a texture from this device's pool with the requested view dimension and aspect.
    pub fn acquire(
        &self,
        context: &GpuContext,
        descriptor: PooledTextureDescriptor,
        _work: &mut WgpuNativeWorkStats,
    ) -> Result<Arc<TextureLease>, WgpuRenderError> {
        context.callbacks().check_live()?;
        let device = context.device();
        let epoch = context.epoch();
        let descriptor = descriptor.normalized();
        let cached = {
            let mut pools = lock_pool(&self.0);
            let idle = pools.pool(self.1);
            check_pool(idle, epoch)?;
            let cached = idle.take_matching(descriptor);
            cached.map(|cached| {
                idle.reused += 1;
                (cached, ActiveReservation::new(self, idle))
            })
        };
        let (cached, reservation) = if let Some(cached) = cached {
            cached
        } else {
            descriptor.validate_on(context)?;
            let (reservation, frame, ordinal) = {
                let mut pools = lock_pool(&self.0);
                let idle = pools.pool(self.1);
                check_pool(idle, epoch)?;
                idle.epoch = Some(epoch);
                idle.created += 1;
                let frame = idle.frame;
                (ActiveReservation::new(self, idle), frame, idle.created)
            };
            let allocation = descriptor.allocation_descriptor("nara_render_target");
            let texture = device.create_texture(&allocation);
            #[cfg(feature = "gpu-resource-stats")]
            {
                _work.created_texture_calls += 1;
                super::trace_gpu_alloc(
                    "pooled_texture",
                    allocation.label,
                    format_args!(
                        "size={}x{}x{} fmt={:?} usage={:?} mips={} samples={} frame={}",
                        allocation.size.width,
                        allocation.size.height,
                        allocation.size.depth_or_array_layers,
                        allocation.format,
                        allocation.usage,
                        allocation.mip_level_count,
                        allocation.sample_count,
                        frame
                    ),
                );
            }
            let view = texture.create_view(&wgpu::TextureViewDescriptor {
                dimension: descriptor.view_dimension,
                aspect: descriptor.view_aspect,
                ..Default::default()
            });
            let estimated_bytes =
                estimated_allocation_bytes(&allocation, context.memoryless_attachments());
            let cached = CachedTexture {
                ordinal,
                handle: GpuTextureHandle {
                    texture,
                    view,
                    _resident: context.callbacks().track_residency(estimated_bytes),
                },
                allocation: OnceLock::new(),
                descriptor,
                estimated_bytes,
                last_used_frame: frame,
            };
            (cached, reservation)
        };
        {
            let mut pools = lock_pool(&self.0);
            let pool = pools.pool(self.1);
            pool.active_bytes = pool.active_bytes.saturating_add(cached.estimated_bytes);
        }
        let lease = Arc::new(TextureLease {
            cache: Arc::downgrade(&self.0),
            kind: self.1,
            unavailable: Arc::clone(context.unavailable_signal()),
            retirement: Arc::downgrade(&context.callbacks().ingress),
            discarded: AtomicBool::new(false),
            cached: Some(cached),
        });
        reservation.commit();
        Ok(lease)
    }
}

/// Rolls back the active count if GPU allocation unwinds before a lease takes ownership.
struct ActiveReservation<'a>(Option<&'a TextureCache>);

impl<'a> ActiveReservation<'a> {
    fn new(cache: &'a TextureCache, pool: &mut TexturePool) -> Self {
        pool.active += 1;
        Self(Some(cache))
    }

    fn commit(mut self) {
        self.0 = None;
    }
}

impl Drop for ActiveReservation<'_> {
    fn drop(&mut self) {
        if let Some(cache) = self.0 {
            let mut pools = lock_pool(&cache.0);
            let pool = pools.pool(cache.1);
            pool.active = pool.active.saturating_sub(1);
        }
    }
}

fn check_pool(pool: &TexturePool, epoch: GpuEpoch) -> Result<(), WgpuRenderError> {
    if pool.epoch.is_some_and(|owner| owner != epoch) {
        return Err(WgpuRenderError::InvalidTarget(
            "texture pool belongs to another device",
        ));
    }
    if pool.active >= pool.max_active {
        return Err(WgpuRenderError::TargetsBusy);
    }
    Ok(())
}

/// The producer and any sampling consumers hold the same lease through their submissions.
pub struct TextureLease {
    cache: Weak<Mutex<TexturePools>>,
    kind: PoolKind,
    unavailable: Arc<AtomicBool>,
    retirement: Weak<super::work::CallbackIngress>,
    discarded: AtomicBool,
    cached: Option<CachedTexture>,
}

impl std::fmt::Debug for TextureLease {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TextureLease")
            .field("cached", &self.cached)
            .finish_non_exhaustive()
    }
}

impl TextureLease {
    /// Returns the creation descriptor with its view dimension resolved.
    pub fn descriptor(&self) -> PooledTextureDescriptor {
        self.cached
            .as_ref()
            .expect("texture lease is live")
            .descriptor
    }

    pub fn target(&self) -> RenderTargetView<'_> {
        let entry = self.cached.as_ref().expect("texture lease is live");
        RenderTargetView {
            view: &entry.handle.view,
            extent: Extent2d {
                width: entry.descriptor.size.width,
                height: entry.descriptor.size.height,
            },
            format: entry.descriptor.format,
        }
    }

    pub fn texture(&self) -> Option<&wgpu::Texture> {
        self.is_live().then(|| {
            &self
                .cached
                .as_ref()
                .expect("texture lease is live")
                .handle
                .texture
        })
    }

    fn is_live(&self) -> bool {
        !self.unavailable.load(Ordering::Acquire) && !self.discarded.load(Ordering::Acquire)
    }

    pub(super) fn is_live_on(&self, context: &GpuContext) -> bool {
        Arc::ptr_eq(&self.unavailable, context.unavailable_signal()) && self.is_live()
    }

    pub(super) fn allocation_id(&self) -> GpuAllocationId {
        if !self.is_live() {
            return GpuAllocationId::UNTRACKED;
        }
        let entry = self.cached.as_ref().expect("texture lease is live");
        entry.allocation.get_or_init(GpuAllocation::default).id()
    }

    pub fn discard(&self) {
        self.discarded.store(true, Ordering::Release);
    }
}

impl Drop for TextureLease {
    fn drop(&mut self) {
        let Some(texture) = self.cached.take() else {
            return;
        };
        let mut retired = Vec::new();
        let mut texture = Some(texture);
        if let Some(cache) = self.cache.upgrade() {
            let mut pools = lock_pool(&cache);
            let budget = match self.kind {
                PoolKind::Transient => pools.transient_budget(),
                PoolKind::History => pools.idle_budget_bytes / 4,
            };
            let idle = pools.pool(self.kind);
            idle.active = idle.active.saturating_sub(1);
            {
                idle.active_bytes = idle
                    .active_bytes
                    .saturating_sub(texture.as_ref().unwrap().estimated_bytes);
            }
            if self.is_live()
                && budget > 0
                && idle.max_active > 0
                && let Some(remaining) =
                    budget.checked_sub(texture.as_ref().unwrap().estimated_bytes)
            {
                if idle.textures.len() >= idle.max_active {
                    retired.extend(idle.textures.pop_front());
                }
                idle.trim_idle(remaining, &mut retired);
                if let Some(mut returned) = texture.take() {
                    returned.last_used_frame = idle.frame;
                    idle.textures.push_back(returned);
                    if matches!(self.kind, PoolKind::History) {
                        let remaining = pools.transient_budget();
                        pools.transient.trim_idle(remaining, &mut retired);
                    }
                }
            }
        }
        retired.extend(texture);
        if retired.is_empty() {
            return;
        }
        for texture in &mut retired {
            texture.allocation.take();
        }
        if let Some(owner) = self.retirement.upgrade() {
            owner.retire_resource(Box::new(retired));
        } else {
            super::work::retire_on_worker(retired);
        }
    }
}

fn set_idle_budget_bytes_in<H: Send + 'static>(cache: &Mutex<TexturePools<H>>, budget_bytes: u64) {
    let mut retired = Vec::new();
    {
        let mut pool = lock_pool(cache);
        if pool.idle_budget_bytes != budget_bytes {
            pool.idle_budget_bytes = budget_bytes;
            pool.trim(&mut retired);
        }
    }
    retire_cached_textures(retired);
}

fn reset_in<H: Send + 'static>(cache: &mut Arc<Mutex<TexturePools<H>>>) {
    let mut retired = Vec::new();
    let replacement = {
        let mut pools = lock_pool(cache);
        // Close both queues before delayed returns can upgrade an old Weak.
        let replacement = TexturePools::new(
            pools.idle_budget_bytes,
            pools.transient.max_active,
            pools.history.max_active,
        );
        pools.idle_budget_bytes = 0;
        pools.trim(&mut retired);
        replacement
    };
    *cache = Arc::new(Mutex::new(replacement));
    retire_cached_textures(retired);
}

fn retire_cached_textures<H: Send + 'static>(mut retired: Vec<CachedTexture<H>>) {
    if retired.is_empty() {
        return;
    }
    for texture in &mut retired {
        texture.allocation.take();
    }
    super::work::retire_on_worker(retired);
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/texture_cache.rs"]
mod tests;
