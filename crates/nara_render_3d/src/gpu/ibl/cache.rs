use std::{
    collections::{HashMap, HashSet, VecDeque},
    f32::consts::PI,
    mem::size_of,
    sync::Arc,
};

use nara_asset::image::{ImageAsset, ImageContentHash, SamplerDescriptor};
use nara_core::Vec3;
use nara_ecs::{Entity, bevy_ecs::world::WorldId};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget,
    gpu::{
        PooledTextureDescriptor, RenderPassContext, WgpuRenderError, sampler_layout_entry,
        texture_layout_entry,
    },
};
use nara_render_data_3d::{
    CloudIblSummary3d,
    atmosphere3d::{AtmosphereParams, AtmosphericSky3d, DEFAULT_IBL_SUN_ANGLE},
};

use super::{
    atlas::{SpecularAtlas, cube_array_view},
    baker::{Baker, bake_lut},
    capture::{CaptureKey, CaptureProgress},
    environment_map::RadianceMap,
};

pub(crate) const CUBE_SIZE: u32 = 256;
pub(crate) const CUBE_MIPS: u32 = CUBE_SIZE.ilog2() + 1;
pub(crate) const LUT_SIZE: u32 = 128;
pub(crate) const IRRADIANCE_TERMS: u32 = 18;
pub(crate) const IRRADIANCE_BYTES: u64 = size_of::<[f32; 4]>() as u64 * IRRADIANCE_TERMS as u64;
pub(crate) const LUT_BYTES: u64 = size_of::<[u32; 2]>() as u64 * (LUT_SIZE * LUT_SIZE) as u64;
pub(in crate::gpu) const CUBE_LAYERS: u32 = 6;
pub(crate) const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
pub(crate) const SAMPLED: wgpu::TextureUsages = wgpu::TextureUsages::TEXTURE_BINDING;
pub(crate) const STORAGE: wgpu::TextureUsages = wgpu::TextureUsages::STORAGE_BINDING;
pub(crate) const OUTPUT: wgpu::TextureUsages =
    SAMPLED.union(STORAGE).union(wgpu::TextureUsages::COPY_SRC);

pub(in crate::gpu) fn max_slots(device: &wgpu::Device) -> usize {
    SpecularAtlas::max_slots(device) as usize
}

pub(in crate::gpu) const fn radiance_descriptor() -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        size: square(CUBE_SIZE, CUBE_LAYERS),
        dimension: wgpu::TextureDimension::D2,
        view_dimension: Some(wgpu::TextureViewDimension::D2Array),
        view_aspect: wgpu::TextureAspect::All,
        format: FORMAT,
        usage: OUTPUT,
        sample_count: 1,
        mip_level_count: CUBE_MIPS,
    }
}

pub(in crate::gpu) const VIEW_LAYOUT_ENTRIES: [wgpu::BindGroupLayoutEntry; 4] = [
    buffer_layout_entry(9, IRRADIANCE_BYTES, wgpu::BufferBindingType::Uniform),
    wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::CubeArray,
            multisampled: false,
        },
        ..texture_layout_entry(10)
    },
    buffer_layout_entry(
        11,
        LUT_BYTES,
        wgpu::BufferBindingType::Storage { read_only: true },
    ),
    sampler_layout_entry(12),
];

const fn buffer_layout_entry(
    binding: u32,
    bytes: u64,
    ty: wgpu::BufferBindingType,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty,
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(bytes),
        },
        count: None,
    }
}

/// Extracted atmospheric sky state ready for throttled IBL projection.
pub(in crate::gpu) struct AtmosphericEnvironment {
    camera: (WorldId, Entity),
    selected: std::cell::Cell<[u8; 32]>,
    pub(crate) params: AtmosphereParams,
    pub(crate) clouds: CloudIblParams,
    interval: u64,
    displacement_squared: f32,
}

impl AtmosphericEnvironment {
    /// Returns the immutable atmospheric sky parameters used when computing this environment's
    /// cache digest. Construct a new `AtmosphericEnvironment` to change parameters.
    #[must_use]
    pub(in crate::gpu) const fn params(&self) -> &AtmosphereParams {
        &self.params
    }
}

#[repr(C, align(16))]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(crate) struct CloudIblParams {
    sunlit_coverage: [f32; 4],
    shadow_altitude: [f32; 4],
    directions: [[f32; 4]; 4],
    weights: [[f32; 4]; 4],
}

impl From<CloudIblSummary3d> for CloudIblParams {
    fn from(summary: CloudIblSummary3d) -> Self {
        let bounded = |v: f32, max| {
            if v.is_finite() {
                v.clamp(0.0, max)
            } else {
                0.0
            }
        };
        let intensity = bounded(summary.intensity, 16.0);
        let tint = |rgb: nara_core::LinearRgb| rgb.to_vec3().map(|v| bounded(v, 16.0) * intensity);
        let mut params = <Self as bytemuck::Zeroable>::zeroed();
        if intensity == 0.0 {
            return params;
        }
        let coverage = bounded(summary.coverage, 1.0);
        let lobes = summary.hero_lobes;
        for (i, lobe) in lobes.into_iter().enumerate() {
            let radius = bounded(lobe.direction_angular_radius[3], PI / 2.0);
            let weight = bounded(lobe.radiance_weight[3], 1.0);
            if let Some(direction) =
                Vec3::from_slice(&lobe.direction_angular_radius).try_normalize()
                && radius > 0.0
                && weight > 0.0
            {
                params.directions[i] = direction.extend(radius).to_array();
                params.weights[i] = Vec3::from_slice(&lobe.radiance_weight)
                    .map(|v| bounded(v, 4.0))
                    .extend(weight)
                    .to_array();
            }
        }
        if coverage > 0.0 || params.weights.iter().any(|rgba| rgba[3] > 0.0) {
            params.sunlit_coverage = tint(summary.sunlit_tint).extend(coverage).to_array();
            params.shadow_altitude = tint(summary.shadow_tint)
                .extend(if coverage > 0.0 {
                    bounded(summary.altitude_ratio, 1.0)
                } else {
                    0.0
                })
                .to_array();
        }
        params
    }
}

impl CloudIblParams {
    fn changed(self, previous: Self) -> bool {
        let channels = |params| bytemuck::cast::<Self, [f32; 40]>(params);
        channels(self)
            .into_iter()
            .zip(channels(previous))
            .any(|(current, baked)| (current - baked).abs() > 0.01)
    }
}

impl AtmosphericEnvironment {
    pub(in crate::gpu) fn new(world: WorldId, camera: Entity, sky: &AtmosphericSky3d) -> Self {
        let angle = sky.ibl_sun_angle_threshold_rad;
        let angle = if angle.is_finite() {
            angle.clamp(0.0, PI)
        } else {
            DEFAULT_IBL_SUN_ANGLE
        };
        let params: AtmosphereParams = sky.into();
        let clouds: CloudIblParams = sky.cloud_ibl.into();
        let mut fingerprint = blake3::Hasher::new();
        fingerprint.update(&CUBE_SIZE.to_le_bytes());
        for channel in bytemuck::cast::<_, [f32; 40]>(params)
            .into_iter()
            .chain(bytemuck::cast::<_, [f32; 40]>(clouds))
        {
            fingerprint.update(&if channel == 0. { 0f32 } else { channel }.to_le_bytes());
        }
        Self {
            camera: (world, camera),
            selected: std::cell::Cell::new(*fingerprint.finalize().as_bytes()),
            params,
            clouds,
            interval: u64::from(sky.ibl_update_interval_frames.max(1)),
            displacement_squared: (2.0 * (angle * 0.5).sin()).powi(2),
        }
    }

    // Freeze the admitted content for this extracted view across planning, recording and replay.
    // Camera identity only controls refresh cadence, never the atlas key.
    pub(in crate::gpu) fn select(&self, cache: Option<&IblCache>) {
        let Some(cache) = cache else {
            return;
        };
        let published = &cache.published;
        if published
            .entries
            .iter()
            .any(|entry| entry.key == CacheKey::Atmospheric(self.selected.get()))
        {
            return;
        }
        if let Some(&prior) = published.sky_history.get(&self.camera)
            && let Some(baked) = published
                .entries
                .iter()
                .find(|entry| entry.key == CacheKey::Atmospheric(prior))
                .and_then(|entry| entry.atmosphere.as_ref())
            && !self.needs_update(baked, cache.frame)
        {
            self.selected.set(prior);
        }
    }

    fn radiance_key(&self) -> [i32; 40] {
        let mut params = self.params;
        // Position has its own angular threshold relative to the last baked directions.
        params.sun[..3].fill(0.0);
        params.moon[..3].fill(0.0);
        // Match atmosphere_night's twilight cutoff so invisible sidereal rotation during daytime
        // or with zero star/Milky Way intensity never triggers unnecessary IBL rebakes.
        let night_visible = self.params.sun[1] < -0.035
            && (self.params.appearance[2] > 0.0 || self.params.sky_layers[0] > 0.0);
        if !night_visible {
            params.celestial_frame = [0.0; 4];
        }
        bytemuck::cast::<AtmosphereParams, [f32; 40]>(params)
            .map(|channel| (channel * 16384.0).round() as i32)
    }

    fn needs_update(&self, baked: &BakedAtmosphere, frame: u64) -> bool {
        if frame.saturating_sub(baked.frame) < self.interval {
            return false;
        }
        let moved = |current: [f32; 4], previous: Vec3| {
            let distance = Vec3::from_slice(&current).distance_squared(previous);
            distance > 0.0 && distance >= self.displacement_squared
        };
        self.radiance_key() != baked.radiance_key
            || self.clouds.changed(baked.clouds)
            || moved(self.params.sun, baked.sun)
            || moved(self.params.moon, baked.moon)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct BakedAtmosphere {
    radiance_key: [i32; 40],
    clouds: CloudIblParams,
    sun: Vec3,
    moon: Vec3,
    frame: u64,
}

#[derive(Clone, Copy)]
pub(in crate::gpu) enum IblSource<'a> {
    Hdr(&'a RadianceMap),
    Ldr(&'a ImageAsset),
    Atmospheric(&'a AtmosphericEnvironment),
}

impl IblSource<'_> {
    pub(in crate::gpu) fn key(self) -> CacheKey {
        match self {
            Self::Hdr(map) => CacheKey::Hdr(map.content_hash()),
            Self::Ldr(image) => CacheKey::Ldr(image.content_hash()),
            Self::Atmospheric(sky) => CacheKey::Atmospheric(sky.selected.get()),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::gpu) enum CacheKey {
    Hdr([u8; 32]),
    Ldr(ImageContentHash),
    Atmospheric([u8; 32]),
    Capture(CaptureKey),
}

/// GPU bindings for sampling one view's diffuse irradiance, specular cubemap atlas, and BRDF LUT.
pub(in crate::gpu) struct IblBindings {
    pub(crate) maps: EnvironmentViews,
    pub(crate) specular: wgpu::TextureView,
    brdf_lut: wgpu::Buffer,
    sampler: wgpu::Sampler,
}

impl IblBindings {
    pub(in crate::gpu) fn entries(&self) -> [wgpu::BindGroupEntry<'_>; 4] {
        [
            buffer_entry(9, &self.maps.irradiance),
            texture_entry(10, &self.specular),
            buffer_entry(11, &self.brdf_lut),
            sampler_entry(12, &self.sampler),
        ]
    }
}

#[derive(Clone)]
pub(crate) struct EnvironmentViews {
    pub(crate) irradiance: wgpu::Buffer,
    pub(crate) slot: u32,
}

pub(crate) struct Fallback {
    pub(crate) irradiance: wgpu::Buffer,
    pub(crate) specular: wgpu::TextureView,
}

#[derive(Clone)]
pub(crate) struct CacheEntry {
    pub(crate) key: CacheKey,
    pub(crate) maps: EnvironmentViews,
    pub(crate) atmosphere: Option<BakedAtmosphere>,
}

#[derive(Clone, Default)]
pub(crate) struct IblResidency {
    pub(crate) entries: VecDeque<CacheEntry>,
    recycled: Vec<EnvironmentViews>,
    sky_history: HashMap<(WorldId, Entity), [u8; 32]>,
    pub(crate) captures: HashMap<CaptureKey, CaptureProgress>,
    pub(crate) atlas: Option<SpecularAtlas>,
    lut: Option<wgpu::Buffer>,
}

pub(crate) type TargetStamp = (RenderTarget, RenderPresentationStamp);

struct StagedTarget {
    stamp: TargetStamp,
    before: Arc<IblResidency>,
}

/// GPU products shared by targets whose commands execute in queue order.
#[derive(Default)]
pub(in crate::gpu) struct IblCache {
    pub(crate) frame: u64,
    pub(crate) published: Arc<IblResidency>,
    pub(crate) recorded: Arc<IblResidency>,
    staged: VecDeque<StagedTarget>,
    pub(crate) fallback: Option<Fallback>,
    pub(crate) baker: Option<Baker>,
    pub(crate) captured: Vec<(TargetStamp, CaptureKey)>,
}

impl IblCache {
    pub(in crate::gpu) fn begin_frame(&mut self) {
        self.abort_frame();
        self.recycle_orphaned_atmospheric();
        self.frame = self.frame.saturating_add(1);
    }

    pub(in crate::gpu) fn prune_captures(
        &mut self,
        live_camera: impl Fn(&(WorldId, Entity)) -> bool,
        live_capture: impl Fn(CaptureKey) -> bool,
    ) {
        self.abort_frame();
        if self
            .published
            .sky_history
            .keys()
            .any(|camera| !live_camera(camera))
        {
            Arc::make_mut(&mut self.published)
                .sky_history
                .retain(|camera, _| live_camera(camera));
            self.recycle_orphaned_atmospheric();
            self.recorded = Arc::clone(&self.published);
        }
        if self
            .published
            .captures
            .keys()
            .any(|&key| !live_capture(key))
        {
            let state = Arc::make_mut(&mut self.published);
            state.captures.retain(|&key, _| live_capture(key));
            state
                .entries
                .retain(|entry| !matches!(entry.key, CacheKey::Capture(key) if !live_capture(key)));
            self.recorded = Arc::clone(&self.published);
        }
    }

    pub(in crate::gpu) fn abort_frame(&mut self) {
        self.staged.clear();
        self.captured.clear();
        self.recorded = Arc::clone(&self.published);
    }

    pub(crate) fn stage(&mut self, frame: &RenderFramePacket) -> &mut IblResidency {
        let stamp = Self::target_stamp(frame);
        if self
            .staged
            .back()
            .is_none_or(|target| target.stamp != stamp)
        {
            self.staged.push_back(StagedTarget {
                stamp,
                before: Arc::clone(&self.recorded),
            });
        }
        Arc::make_mut(&mut self.recorded)
    }

    pub(in crate::gpu) fn submitted(&mut self, frame: &RenderFramePacket) {
        let stamp = Self::target_stamp(frame);
        if let Some(index) = self.staged.iter().position(|target| target.stamp == stamp) {
            // The next target's starting state is this target's completed state. A rejected
            // encoder is rolled back before a sibling can record against its GPU products.
            let after = self
                .staged
                .get(index + 1)
                .map_or(&self.recorded, |next| &next.before);
            self.published = Arc::clone(after);
            self.staged.drain(..=index);
        }
        if self.staged.is_empty() {
            self.trim_captures();
        }
    }

    fn recycle_orphaned_atmospheric(&mut self) {
        let has_orphan = self.published.entries.iter().any(|entry| {
            matches!(entry.key, CacheKey::Atmospheric(hash)
                if !self.published.sky_history.values().any(|active| *active == hash))
        });
        if !has_orphan {
            return;
        }
        let state = Arc::make_mut(&mut self.published);
        let mut retained = VecDeque::with_capacity(state.entries.len());
        while let Some(entry) = state.entries.pop_front() {
            let orphaned = matches!(entry.key, CacheKey::Atmospheric(hash)
                if !state.sky_history.values().any(|active| *active == hash));
            if orphaned {
                state.recycled.push(entry.maps);
            } else {
                retained.push_back(entry);
            }
        }
        state.entries = retained;
        self.recorded = Arc::clone(&self.published);
    }

    fn take_recycled(&mut self, frame: &RenderFramePacket) -> Option<EnvironmentViews> {
        if self.recorded.recycled.is_empty() {
            return None;
        }
        self.stage(frame).recycled.pop()
    }

    pub(in crate::gpu) fn discard(
        &mut self,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) {
        // A recording rejection is reported before the next target starts. Later presentation
        // invalidations can only refer to products that have already been submitted.
        if self.staged.back().is_some_and(|pending| {
            pending.stamp.0 == target && stamp.is_none_or(|stamp| pending.stamp.1 == stamp)
        }) && let Some(pending) = self.staged.pop_back()
        {
            self.recorded = pending.before;
            self.captured.retain(|(owner, _)| *owner != pending.stamp);
        }
    }

    pub(in crate::gpu) fn discard_matching(
        &mut self,
        mut predicate: impl FnMut(RenderTarget) -> bool,
    ) {
        while self
            .staged
            .back()
            .is_some_and(|pending| predicate(pending.stamp.0))
        {
            if let Some(pending) = self.staged.pop_back() {
                self.recorded = pending.before;
                self.captured.retain(|(owner, _)| *owner != pending.stamp);
            }
        }
    }

    pub(crate) fn target_stamp(frame: &RenderFramePacket) -> TargetStamp {
        (frame.target().logical_id(), frame.presentation_stamp())
    }

    pub(in crate::gpu) fn needs_bake(&self, source: IblSource<'_>) -> bool {
        Self::needs_bake_at(&self.published, source)
    }

    fn needs_bake_at(residency: &IblResidency, source: IblSource<'_>) -> bool {
        let key = source.key();
        !residency.entries.iter().any(|entry| entry.key == key)
    }

    pub(in crate::gpu) fn slot(
        &mut self,
        frame: &RenderFramePacket,
        source: IblSource<'_>,
    ) -> Option<u32> {
        self.touch(frame, source).map(|maps| maps.slot)
    }

    fn touch(
        &mut self,
        frame: &RenderFramePacket,
        source: IblSource<'_>,
    ) -> Option<&EnvironmentViews> {
        let key = source.key();
        let index = self
            .recorded
            .entries
            .iter()
            .position(|entry| entry.key == key)?;
        if let (IblSource::Atmospheric(sky), CacheKey::Atmospheric(content)) = (source, key)
            && self.recorded.sky_history.get(&sky.camera) != Some(&content)
        {
            self.stage(frame).sky_history.insert(sky.camera, content);
        }
        if index + 1 != self.recorded.entries.len() {
            let entries = &mut self.stage(frame).entries;
            let entry = entries.remove(index)?;
            entries.push_back(entry);
        }
        self.recorded.entries.back().map(|entry| &entry.maps)
    }

    pub(in crate::gpu) fn bake(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: IblSource<'_>,
        radiance: &wgpu::Texture,
        target_environments: &HashSet<CacheKey>,
    ) -> Result<(), WgpuRenderError> {
        self.restore(context, source, target_environments)?;
        if !Self::needs_bake_at(&self.recorded, source) {
            return Ok(());
        }
        let key = source.key();
        // Reuse the camera's previous slot only when the old content is unshared.
        let existing = if let IblSource::Atmospheric(sky) = source
            && let Some(&prior) = self.recorded.sky_history.get(&sky.camera)
            && !target_environments.contains(&CacheKey::Atmospheric(prior))
            && !self
                .recorded
                .sky_history
                .iter()
                .any(|(camera, hash)| *camera != sky.camera && *hash == prior)
        {
            self.recorded
                .entries
                .iter()
                .position(|e| e.key == CacheKey::Atmospheric(prior))
        } else {
            None
        };
        let maps = if let Some(index) = existing {
            self.recorded.entries[index].maps.clone()
        } else if let Some(recycled) = self.take_recycled(context.frame) {
            recycled
        } else {
            let slot = self.reserve_slot(context, target_environments)?;
            let irradiance = irradiance_buffer(
                context,
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
            );
            EnvironmentViews { irradiance, slot }
        };
        let specular = &self
            .recorded
            .atlas
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing 3D environment cube array",
            ))?
            .texture;
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let baker = self
            .baker
            .get_or_insert_with(|| Baker::new(context.device, context.pipeline_cache()));
        baker.bake(context, source, &sampler, radiance, (specular, &maps))?;
        let atmosphere = match source {
            IblSource::Atmospheric(sky) => Some(BakedAtmosphere {
                radiance_key: sky.radiance_key(),
                clouds: sky.clouds,
                sun: Vec3::from_slice(&sky.params.sun),
                moon: Vec3::from_slice(&sky.params.moon),
                frame: self.frame,
            }),
            _ => None,
        };
        let state = self.stage(context.frame);
        // Sky-only views may never bind the baked atlas for a mesh draw.
        if let IblSource::Atmospheric(sky) = source {
            state.sky_history.insert(sky.camera, sky.selected.get());
        }
        let entries = &mut state.entries;
        if let Some(index) = existing {
            entries[index].key = key;
            entries[index].atmosphere = atmosphere;
        } else {
            entries.push_back(CacheEntry {
                key,
                maps,
                atmosphere,
            });
        }
        Ok(())
    }

    pub(in crate::gpu) fn restore(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: IblSource<'_>,
        target_environments: &HashSet<CacheKey>,
    ) -> Result<bool, WgpuRenderError> {
        let key = source.key();
        self.restore_key(context, &key, target_environments)
    }

    fn restore_key(
        &mut self,
        context: &mut RenderPassContext<'_>,
        key: &CacheKey,
        target_environments: &HashSet<CacheKey>,
    ) -> Result<bool, WgpuRenderError> {
        if self.recorded.entries.iter().any(|entry| &entry.key == key) {
            return Ok(true);
        }
        let Some(mut entry) = self
            .published
            .entries
            .iter()
            .find(|entry| &entry.key == key)
            .cloned()
        else {
            return Ok(false);
        };
        let slot = self.reserve_slot(context, target_environments)?;
        let previous = self
            .published
            .atlas
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing published 3D environment cube array",
            ))?;
        let current = self
            .recorded
            .atlas
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "missing replacement 3D environment cube array",
            ))?;
        current.copy_from(context, previous, entry.maps.slot, slot);
        entry.maps.slot = slot;
        self.stage(context.frame).entries.push_back(entry);
        Ok(true)
    }

    pub(crate) fn reserve_slot(
        &mut self,
        context: &mut RenderPassContext<'_>,
        target_environments: &HashSet<CacheKey>,
    ) -> Result<u32, WgpuRenderError> {
        const CAPACITY: WgpuRenderError = WgpuRenderError::Capacity("3D environment cube array");
        let maximum = SpecularAtlas::max_slots(context.device);
        let required = u32::try_from(target_environments.len()).map_err(|_| CAPACITY)?;
        if required > maximum {
            return Err(CAPACITY);
        }
        let published_atlas = self
            .published
            .atlas
            .as_ref()
            .map(|atlas| &atlas.texture)
            .cloned();
        let state = self.stage(context.frame);
        let current_slots = state.atlas.as_ref().map_or(0, |atlas| atlas.slots);
        let slot_in_use = |slot: u32, state: &IblResidency| {
            state.entries.iter().any(|entry| entry.maps.slot == slot)
                || state.recycled.iter().any(|entry| entry.slot == slot)
        };
        let available = (0..current_slots)
            .find(|&slot| !slot_in_use(slot, state))
            .or_else(|| state.recycled.pop().map(|entry| entry.slot))
            .or_else(|| (current_slots..maximum).find(|&slot| !slot_in_use(slot, state)));
        let slot = if let Some(slot) = available {
            slot
        } else {
            let oldest_unused = state
                .entries
                .iter()
                .position(|entry| !target_environments.contains(&entry.key))
                .ok_or(CAPACITY)?;
            state
                .entries
                .remove(oldest_unused)
                .ok_or(CAPACITY)?
                .maps
                .slot
        };
        let current = state.atlas.as_ref();
        let required = required.max(slot + 1);
        // Keep the submitted atlas available for later targets that planned before an eviction.
        if current.is_none_or(|atlas| required > atlas.slots)
            || (available.is_none()
                && current.map(|atlas| &atlas.texture) == published_atlas.as_ref())
        {
            state.atlas = Some(SpecularAtlas::grow(
                context,
                current,
                required.max(current.map_or(0, |atlas| atlas.slots)),
                state.entries.iter().map(|entry| entry.maps.slot),
            )?);
        }
        Ok(slot)
    }

    pub(in crate::gpu) fn bindings(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: Option<IblSource<'_>>,
    ) -> Result<IblBindings, WgpuRenderError> {
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let brdf_lut = if let Some(lut) = &self.recorded.lut {
            lut.clone()
        } else {
            let lut = bake_lut(context);
            self.stage(context.frame).lut = Some(lut.clone());
            lut
        };
        let Some(source) = source else {
            let fallback = self.fallback.get_or_insert_with(|| fallback(context));
            return Ok(IblBindings {
                maps: EnvironmentViews {
                    irradiance: fallback.irradiance.clone(),
                    slot: 0,
                },
                specular: self
                    .recorded
                    .atlas
                    .as_ref()
                    .map_or_else(|| fallback.specular.clone(), |atlas| atlas.view.clone()),
                brdf_lut,
                sampler,
            });
        };
        let maps = self
            .touch(context.frame, source)
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D environment must be baked before shading",
            ))?
            .clone();
        let specular = self
            .recorded
            .atlas
            .as_ref()
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D environment is missing its cube array",
            ))?;
        Ok(IblBindings {
            maps,
            specular: specular.view.clone(),
            brdf_lut,
            sampler,
        })
    }
}

pub(crate) fn fallback(context: &mut RenderPassContext<'_>) -> Fallback {
    // WebGPU initializes the fallback cube and coefficients to zero.
    let texture = context.create_texture(&wgpu::TextureDescriptor {
        label: Some("nara_ibl_black"),
        size: square(1, CUBE_LAYERS),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: SAMPLED,
        view_formats: &[],
    });
    Fallback {
        irradiance: irradiance_buffer(context, wgpu::BufferUsages::empty()),
        specular: cube_array_view(&texture),
    }
}

fn irradiance_buffer(
    context: &mut RenderPassContext<'_>,
    additional_usage: wgpu::BufferUsages,
) -> wgpu::Buffer {
    context.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_ibl_irradiance"),
        size: IRRADIANCE_BYTES,
        usage: wgpu::BufferUsages::UNIFORM | additional_usage,
        mapped_at_creation: false,
    })
}

pub(crate) fn buffer_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

pub(crate) const fn square(side: u32, layers: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: side,
        height: side,
        depth_or_array_layers: layers,
    }
}

pub(crate) fn cube_view(
    texture: &wgpu::Texture,
    base_mip_level: u32,
    mip_level_count: Option<u32>,
) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::Cube),
        usage: Some(SAMPLED),
        base_mip_level,
        mip_level_count,
        ..Default::default()
    })
}

pub(crate) fn storage_view(
    texture: &wgpu::Texture,
    dimension: wgpu::TextureViewDimension,
    mip: u32,
) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(dimension),
        usage: Some(STORAGE),
        base_mip_level: mip,
        mip_level_count: Some(1),
        ..Default::default()
    })
}

pub(crate) fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

pub(crate) fn sampler_entry(binding: u32, sampler: &wgpu::Sampler) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Sampler(sampler),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/ibl/ibl_tests.rs"]
mod tests;

#[test]
fn sky_residency_is_shared_by_content() {
    let mut world = nara_ecs::World::new();
    let a = world.spawn_empty().id();
    let b = world.spawn_empty().id();
    let key = |camera, sky: &AtmosphericSky3d| {
        IblSource::Atmospheric(&AtmosphericEnvironment::new(world.id(), camera, sky)).key()
    };
    let mut sky = AtmosphericSky3d::noon();
    let noon = key(a, &sky);
    sky.ibl_update_interval_frames += 1;
    assert!(key(b, &sky) == noon);
    sky.sun_direction = Vec3::Y;
    assert!(key(a, &sky) != noon);
    assert!(key(b, &AtmosphericSky3d::sunset()) != noon);
}
