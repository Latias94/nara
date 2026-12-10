use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, VecDeque},
    f32::consts::PI,
    mem::size_of,
    sync::Arc,
};

use crate::shader::builtin::{IBL_ATMOSPHERIC_PROJECT, IBL_BAKE};
use nara_asset::image::{AddressMode, ImageAsset, ImageContentHash, SamplerDescriptor};
use nara_core::Vec3;
use nara_ecs::{Entity, bevy_ecs::world::WorldId};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget,
    gpu::{
        PooledTextureDescriptor, RenderPassContext, WgpuRenderError, sampler_layout_entry,
        texture_layout_entry,
    },
};

use crate::{
    AtmosphericSky3d, EnvironmentMap,
    sky::{AtmosphereParams, DEFAULT_IBL_SUN_ANGLE},
};

mod atlas;
mod capture;

use atlas::{SpecularAtlas, copy_slot, cube_array_view, storage_slot};
use capture::CaptureProgress;
pub(super) use capture::CaptureWork;

use super::reflections::CaptureKey;

const CUBE_SIZE: u32 = 256;
const CUBE_MIPS: u32 = CUBE_SIZE.ilog2() + 1;
const LUT_SIZE: u32 = 128;
const IRRADIANCE_TERMS: u32 = 18;
const IRRADIANCE_BYTES: u64 = size_of::<[f32; 4]>() as u64 * IRRADIANCE_TERMS as u64;
const LUT_BYTES: u64 = size_of::<[u32; 2]>() as u64 * (LUT_SIZE * LUT_SIZE) as u64;
pub(super) const CUBE_LAYERS: u32 = 6;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const SAMPLED: wgpu::TextureUsages = wgpu::TextureUsages::TEXTURE_BINDING;
const STORAGE: wgpu::TextureUsages = wgpu::TextureUsages::STORAGE_BINDING;
const OUTPUT: wgpu::TextureUsages = SAMPLED.union(STORAGE).union(wgpu::TextureUsages::COPY_SRC);

pub(super) fn max_slots(device: &wgpu::Device) -> usize {
    SpecularAtlas::max_slots(device) as usize
}

pub(super) const fn radiance_descriptor() -> PooledTextureDescriptor {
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

pub(super) const VIEW_LAYOUT_ENTRIES: [wgpu::BindGroupLayoutEntry; 4] = [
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

pub(super) struct AtmosphericEnvironment {
    camera: (WorldId, Entity),
    pub(super) params: AtmosphereParams,
    interval: u64,
    displacement_squared: f32,
}

impl AtmosphericEnvironment {
    pub(super) fn new(world: WorldId, camera: Entity, sky: &AtmosphericSky3d) -> Self {
        let angle = sky.ibl_sun_angle_threshold_rad;
        let angle = if angle.is_finite() {
            angle.clamp(0.0, PI)
        } else {
            DEFAULT_IBL_SUN_ANGLE
        };
        Self {
            camera: (world, camera),
            params: sky.into(),
            interval: u64::from(sky.ibl_update_interval_frames.max(1)),
            displacement_squared: (2.0 * (angle * 0.5).sin()).powi(2),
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
            || moved(self.params.sun, baked.sun)
            || moved(self.params.moon, baked.moon)
    }
}

#[derive(Clone, Copy)]
struct BakedAtmosphere {
    radiance_key: [i32; 40],
    sun: Vec3,
    moon: Vec3,
    frame: u64,
}

#[derive(Clone, Copy)]
pub(super) enum IblSource<'a> {
    Hdr(&'a EnvironmentMap),
    Ldr(&'a ImageAsset),
    Atmospheric(&'a AtmosphericEnvironment),
}

impl IblSource<'_> {
    pub(super) fn key(self) -> CacheKey {
        match self {
            Self::Hdr(map) => CacheKey::Hdr(map.content_hash()),
            Self::Ldr(image) => CacheKey::Ldr(image.content_hash()),
            Self::Atmospheric(sky) => CacheKey::Atmospheric(sky.camera),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) enum CacheKey {
    Hdr([u8; 32]),
    Ldr(ImageContentHash),
    Atmospheric((WorldId, Entity)),
    Capture(CaptureKey),
}

pub(super) struct IblBindings {
    maps: EnvironmentViews,
    specular: wgpu::TextureView,
    brdf_lut: wgpu::Buffer,
    sampler: wgpu::Sampler,
}

impl IblBindings {
    pub(super) fn entries(&self) -> [wgpu::BindGroupEntry<'_>; 4] {
        [
            buffer_entry(9, &self.maps.irradiance),
            texture_entry(10, &self.specular),
            buffer_entry(11, &self.brdf_lut),
            sampler_entry(12, &self.sampler),
        ]
    }
}

#[derive(Clone)]
struct EnvironmentViews {
    irradiance: wgpu::Buffer,
    slot: u32,
}

struct Fallback {
    irradiance: wgpu::Buffer,
    specular: wgpu::TextureView,
}

#[derive(Clone)]
struct CacheEntry {
    key: CacheKey,
    maps: EnvironmentViews,
    atmosphere: Option<BakedAtmosphere>,
}

#[derive(Clone, Default)]
struct IblResidency {
    entries: VecDeque<CacheEntry>,
    captures: HashMap<CaptureKey, CaptureProgress>,
    atlas: Option<SpecularAtlas>,
    lut: Option<wgpu::Buffer>,
}

type TargetStamp = (RenderTarget, RenderPresentationStamp);

struct StagedTarget {
    stamp: TargetStamp,
    before: Arc<IblResidency>,
}

/// GPU products shared by targets whose commands execute in queue order.
#[derive(Default)]
pub(super) struct IblCache {
    frame: u64,
    published: Arc<IblResidency>,
    recorded: Arc<IblResidency>,
    staged: VecDeque<StagedTarget>,
    fallback: Option<Fallback>,
    baker: Option<Baker>,
    captured: Vec<(TargetStamp, CaptureKey)>,
}

impl IblCache {
    pub(super) fn begin_frame(&mut self) {
        self.abort_frame();
        self.frame = self.frame.saturating_add(1);
    }

    pub(super) fn prune_captures(&mut self, world: &nara_ecs::World) {
        self.abort_frame();
        let live = |(owner, entity): CaptureKey| {
            owner == world.id()
                && world
                    .get::<nara_render_data::ReflectionCapture3d>(entity)
                    .is_some_and(|capture| {
                        capture.mode != nara_render_data::ReflectionCaptureMode::Static
                    })
        };
        if self.published.captures.keys().any(|&key| !live(key)) {
            let state = Arc::make_mut(&mut self.published);
            state.captures.retain(|&key, _| live(key));
            state
                .entries
                .retain(|entry| !matches!(entry.key, CacheKey::Capture(key) if !live(key)));
            self.recorded = Arc::clone(&self.published);
        }
    }

    pub(super) fn abort_frame(&mut self) {
        self.staged.clear();
        self.captured.clear();
        self.recorded = Arc::clone(&self.published);
    }

    fn stage(&mut self, frame: &RenderFramePacket) -> &mut IblResidency {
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

    pub(super) fn submitted(&mut self, frame: &RenderFramePacket) {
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
    }

    pub(super) fn discard(&mut self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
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

    fn target_stamp(frame: &RenderFramePacket) -> TargetStamp {
        (frame.target().logical_id(), frame.presentation_stamp())
    }

    pub(super) fn needs_bake(&self, source: IblSource<'_>) -> bool {
        Self::needs_bake_at(&self.published, source, self.frame.saturating_add(1))
    }

    fn needs_bake_at(residency: &IblResidency, source: IblSource<'_>, frame: u64) -> bool {
        let key = source.key();
        let Some(entry) = residency.entries.iter().find(|entry| entry.key == key) else {
            return true;
        };
        if let IblSource::Atmospheric(sky) = source {
            return entry
                .atmosphere
                .as_ref()
                .is_none_or(|baked| sky.needs_update(baked, frame));
        }
        false
    }

    pub(super) fn slot(&mut self, frame: &RenderFramePacket, source: IblSource<'_>) -> Option<u32> {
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
        if index + 1 != self.recorded.entries.len() {
            let entries = &mut self.stage(frame).entries;
            let entry = entries.remove(index)?;
            entries.push_back(entry);
        }
        self.recorded.entries.back().map(|entry| &entry.maps)
    }

    pub(super) fn bake(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: IblSource<'_>,
        radiance: &wgpu::Texture,
        target_environments: &HashSet<CacheKey>,
    ) -> Result<(), WgpuRenderError> {
        self.restore(context, source, target_environments)?;
        if !Self::needs_bake_at(&self.recorded, source, self.frame) {
            return Ok(());
        }
        let key = source.key();
        let existing = self
            .recorded
            .entries
            .iter()
            .position(|entry| entry.key == key);
        let maps = if let Some(index) = existing {
            self.recorded.entries[index].maps.clone()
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
        let baker = self.baker.get_or_insert_with(|| Baker::new(context.device));
        baker.bake(context, source, &sampler, radiance, (specular, &maps))?;
        let atmosphere = match source {
            IblSource::Atmospheric(sky) => Some(BakedAtmosphere {
                radiance_key: sky.radiance_key(),
                sun: Vec3::from_slice(&sky.params.sun),
                moon: Vec3::from_slice(&sky.params.moon),
                frame: self.frame,
            }),
            _ => None,
        };
        let entries = &mut self.stage(context.frame).entries;
        if let Some(index) = existing {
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

    pub(super) fn restore(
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

    fn reserve_slot(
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
        let available =
            (0..maximum).find(|&slot| !state.entries.iter().any(|entry| entry.maps.slot == slot));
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

    pub(super) fn bindings(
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

struct Baker {
    project_hdr: BakePass,
    project_ldr: BakePass,
    project_atmospheric: Option<BakePass>,
    downsample: BakePass,
    diffuse: BakePass,
    prefilter: BakePass,
    project_capture: Option<BakePass>,
}

impl Baker {
    fn new(device: &wgpu::Device) -> Self {
        let shader = bake_shader(device);
        let pass = |name| BakePass::new(device, &shader, name);
        Self {
            project_hdr: pass("project_hdr"),
            project_ldr: pass("project_ldr"),
            project_atmospheric: None,
            downsample: pass("downsample_radiance"),
            diffuse: pass("project_diffuse"),
            prefilter: pass("prefilter_specular"),
            project_capture: None,
        }
    }

    fn bake(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: IblSource<'_>,
        sampler: &wgpu::Sampler,
        radiance: &wgpu::Texture,
        (specular, maps): (&wgpu::Texture, &EnvironmentViews),
    ) -> Result<(), WgpuRenderError> {
        let base = storage_view(radiance, wgpu::TextureViewDimension::D2Array, 0);
        match source {
            IblSource::Hdr(map) => {
                let hdr = upload_hdr(context, map)?;
                self.project_hdr.record(
                    context,
                    square(CUBE_SIZE, CUBE_LAYERS),
                    &[texture_entry(0, &base), texture_entry(1, &hdr)],
                );
            }
            IblSource::Ldr(image) => {
                let ldr = context.sampled_image(image)?;
                let wrap = context.image_sampler(SamplerDescriptor {
                    address_mode_u: AddressMode::Repeat,
                    ..SamplerDescriptor::LINEAR_CLAMP
                });
                self.project_ldr.record(
                    context,
                    square(CUBE_SIZE, CUBE_LAYERS),
                    &[
                        texture_entry(0, &base),
                        texture_entry(2, &ldr),
                        sampler_entry(4, &wrap),
                    ],
                );
            }
            IblSource::Atmospheric(sky) => {
                let uniform = context.upload_buffer(
                    "nara_ibl_atmosphere",
                    wgpu::BufferUsages::UNIFORM,
                    bytemuck::bytes_of(&sky.params),
                )?;
                let project = self.project_atmospheric.get_or_insert_with(|| {
                    let device = context.device;
                    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("nara_ibl_atmospheric_project"),
                        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(IBL_ATMOSPHERIC_PROJECT)),
                    });
                    BakePass::new(device, &shader, "project_atmospheric_sky")
                });
                project.record(
                    context,
                    square(CUBE_SIZE, CUBE_LAYERS),
                    &[texture_entry(0, &base), buffer_entry(7, &uniform)],
                );
            }
        }
        self.downsample(context, radiance, sampler);
        let source = cube_view(radiance, 0, None);
        self.diffuse.record(
            context,
            wgpu::Extent3d {
                width: 8,
                height: IRRADIANCE_TERMS.div_ceil(8),
                depth_or_array_layers: 1,
            },
            &[
                texture_entry(3, &source),
                sampler_entry(4, sampler),
                buffer_entry(6, &maps.irradiance),
            ],
        );

        self.prefilter(context, radiance, specular, maps.slot, sampler);
        Ok(())
    }

    fn downsample(
        &self,
        context: &mut RenderPassContext<'_>,
        radiance: &wgpu::Texture,
        sampler: &wgpu::Sampler,
    ) {
        for mip in 1..CUBE_MIPS {
            let source = cube_view(radiance, mip - 1, Some(1));
            self.downsample
                .record_cube(context, radiance, 0, mip, &source, sampler);
        }
    }

    fn prefilter(
        &self,
        context: &mut RenderPassContext<'_>,
        radiance: &wgpu::Texture,
        specular: &wgpu::Texture,
        slot: u32,
        sampler: &wgpu::Sampler,
    ) {
        context.encoder.copy_texture_to_texture(
            radiance.as_image_copy(),
            copy_slot(specular, slot, 0),
            square(CUBE_SIZE, CUBE_LAYERS),
        );
        let source = cube_view(radiance, 0, None);
        for mip in 1..CUBE_MIPS {
            self.prefilter
                .record_cube(context, specular, slot, mip, &source, sampler);
        }
    }
}

fn bake_shader(device: &wgpu::Device) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_ibl_bake"),
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(IBL_BAKE)),
    })
}

fn bake_lut(context: &mut RenderPassContext<'_>) -> wgpu::Buffer {
    let buffer = context.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_ibl_brdf_lut"),
        size: LUT_BYTES,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    let shader = bake_shader(context.device);
    BakePass::new(context.device, &shader, "integrate_brdf").record(
        context,
        square(LUT_SIZE, 1),
        &[buffer_entry(5, &buffer)],
    );
    buffer
}

struct BakePass {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    label: &'static str,
}

impl BakePass {
    fn new(device: &wgpu::Device, shader: &wgpu::ShaderModule, label: &'static str) -> Self {
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: None,
            module: shader,
            entry_point: Some(label),
            compilation_options: Default::default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        Self {
            pipeline,
            layout,
            label,
        }
    }

    fn record_cube(
        &self,
        context: &mut RenderPassContext<'_>,
        target: &wgpu::Texture,
        slot: u32,
        mip: u32,
        radiance: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) {
        let output = storage_slot(target, slot, mip);
        self.record(
            context,
            square(target.width() >> mip, CUBE_LAYERS),
            &[
                texture_entry(0, &output),
                texture_entry(3, radiance),
                sampler_entry(4, sampler),
            ],
        );
    }

    fn record(
        &self,
        context: &mut RenderPassContext<'_>,
        size: wgpu::Extent3d,
        entries: &[wgpu::BindGroupEntry<'_>],
    ) {
        let bindings = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(self.label),
                layout: &self.layout,
                entries,
            });
        let mut pass = context
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(self.label),
                ..Default::default()
            });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.dispatch_workgroups(
            size.width.div_ceil(8),
            size.height.div_ceil(8),
            size.depth_or_array_layers,
        );
    }
}

fn upload_hdr(
    context: &mut RenderPassContext<'_>,
    map: &EnvironmentMap,
) -> Result<wgpu::TextureView, WgpuRenderError> {
    let extent = map.extent();
    let layers = map.layers();
    let limits = context.device.limits();
    if extent.width.max(extent.height) > limits.max_texture_dimension_2d
        || layers.len() as u32 > limits.max_texture_array_layers
    {
        return Err(WgpuRenderError::Capacity("HDR environment extent"));
    }
    let texture = context.create_texture(&wgpu::TextureDescriptor {
        label: Some("nara_ibl_hdr_source"),
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: layers.len() as u32,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: SAMPLED | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    // Pack whole rows in bounded chunks so a large panorama needs no full-size RGBA CPU copy.
    let width = extent.width as usize;
    let rows_per_upload = (65_536 / width).min(extent.height as usize).max(1);
    let chunk_size = width * rows_per_upload;
    let mut rgba = Vec::with_capacity(chunk_size);
    for (layer, pixels) in layers.iter().enumerate() {
        for (chunk, pixels) in pixels.chunks(chunk_size).enumerate() {
            rgba.clear();
            rgba.extend(pixels.iter().map(|&[r, g, b]| [r, g, b, 1.0]));
            let rows = (pixels.len() / width) as u32;
            context.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: (chunk * rows_per_upload) as u32,
                        z: layer as u32,
                    },
                    ..texture.as_image_copy()
                },
                bytemuck::cast_slice(&rgba),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(extent.width * 16),
                    rows_per_image: Some(rows),
                },
                wgpu::Extent3d {
                    width: extent.width,
                    height: rows,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
    Ok(texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        usage: Some(SAMPLED),
        ..Default::default()
    }))
}

fn fallback(context: &mut RenderPassContext<'_>) -> Fallback {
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

fn buffer_entry(binding: u32, buffer: &wgpu::Buffer) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: buffer.as_entire_binding(),
    }
}

const fn square(side: u32, layers: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: side,
        height: side,
        depth_or_array_layers: layers,
    }
}

fn cube_view(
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

fn storage_view(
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

fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn sampler_entry(binding: u32, sampler: &wgpu::Sampler) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Sampler(sampler),
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/ibl_tests.rs"]
mod tests;
