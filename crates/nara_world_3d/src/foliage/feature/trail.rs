use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use bytemuck::{Pod, Zeroable};
use nara_app::VirtualTime;
use nara_core::{Vec2, Vec3};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage,
    ViewVisibility,
};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderViewId, ViewDimension,
    gpu::{
        GpuContext, GpuEpoch, SubmissionPassContext, SubmissionPassPlan, WgpuRenderError,
        create_compute_pipeline,
    },
};
use nara_render_data::RenderLayers;
use nara_scene::{WorldOriginOffset3d, spatial::is_origin_exempt};

use crate::{
    Heightfield3dAsset,
    foliage::foliage_envelope,
    gpu::{
        buffer_layout, camera_position, finite, sampler_layout, storage_image_layout,
        texture_entry, texture_layout,
    },
    interactors::{WorldInteractorSample, world_interactor_samples},
    shader::builtin::{FOLIAGE_TRAIL_3D, FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE, dispatch},
};

use super::ExtractedField;

pub(super) const TRAIL_RESOLUTION: u32 = 256;
pub(super) const MAX_TRAIL_INTERACTORS: usize = 256;
// exp(-2.995732273553991) == 0.05: reaches 5% residual crush at `trail_recovery_seconds`.
pub(super) const TRAIL_RECOVERY_DECAY_K: f64 = 2.995_732_273_553_991;
const RING_IDLE_SUBMISSIONS: u64 = 60;
const MAX_TRAIL_DT_SECONDS: f64 = 60.0;
const REF_Y_REANCHOR_DISTANCE: f64 = 4096.0;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TrailUniform {
    grid: [i32; 4],
    params: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct TrailInteractor {
    pos_radius: [f32; 4],
    axis_half_height: [f32; 4],
    motion_strength: [f32; 4],
}

const _: () = {
    assert!(size_of::<TrailUniform>() == 32);
    assert!(size_of::<TrailInteractor>() == 48);
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct TrailOwnerKey {
    pub(super) camera: Entity,
    pub(super) origin_exempt: bool,
}

#[derive(Clone)]
pub(super) struct TrailSampleBinding {
    pub(super) view: wgpu::TextureView,
    pub(super) ring_generation: u64,
    pub(super) slot_parity: usize,
    pub(super) origin_world_xz: [f64; 2],
    pub(super) extent_m: f32,
    pub(super) trail_ref_y: f64,
    pub(super) active: bool,
}

#[derive(Clone)]
struct TrailSubmissionPlan {
    curr_cell: [i64; 2],
    origin_world_xz: [f64; 2],
    extent_m: f32,
    texel_size: f32,
    recovery_seconds: f32,
    elapsed: Duration,
    delta_zero: bool,
    world_eye_y: f64,
    interactors: Vec<TrailInteractor>,
}

struct TrailRing {
    _textures: [wgpu::Texture; 2],
    views: [wgpu::TextureView; 2],
    compute_groups: [wgpu::BindGroup; 2],
    generation: u64,
    initialized: bool,
    committed_slot: usize,
    staged_slot: usize,
    committed_cell: [i64; 2],
    staged_cell: [i64; 2],
    committed_origin_world_xz: [f64; 2],
    staged_origin_world_xz: [f64; 2],
    committed_extent: f32,
    staged_extent: f32,
    committed_elapsed: Option<Duration>,
    staged_elapsed: Option<Duration>,
    committed_ref_y: f64,
    staged_ref_y: f64,
    recorded_submission: Option<u64>,
    recorded_by_view: Option<RenderViewId>,
    last_used_submission: u64,
}

impl TrailRing {
    fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform_buffer: &wgpu::Buffer,
        interactor_buffer: &wgpu::Buffer,
        generation: u64,
        submission: u64,
    ) -> Self {
        let descriptor = wgpu::TextureDescriptor {
            label: Some("nara_foliage3d_trail"),
            size: wgpu::Extent3d {
                width: TRAIL_RESOLUTION,
                height: TRAIL_RESOLUTION,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::STORAGE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        };
        let textures = [
            device.create_texture(&descriptor),
            device.create_texture(&descriptor),
        ];
        let views = [
            textures[0].create_view(&wgpu::TextureViewDescriptor::default()),
            textures[1].create_view(&wgpu::TextureViewDescriptor::default()),
        ];
        // Pre-create both ping-pong compute bind groups indexed by destination write slot.
        let compute_groups = [0usize, 1usize].map(|write_slot| {
            let read_slot = 1 - write_slot;
            nara_render_core::gpu::GpuContext::create_bind_group(
                device,
                &wgpu::BindGroupDescriptor {
                    label: Some("nara_foliage3d_trail_compute"),
                    layout,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: uniform_buffer.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: interactor_buffer.as_entire_binding(),
                        },
                        texture_entry(2, &views[read_slot]),
                        texture_entry(3, &views[write_slot]),
                    ],
                },
            )
        });
        Self {
            _textures: textures,
            views,
            compute_groups,
            generation,
            initialized: false,
            committed_slot: 0,
            staged_slot: 0,
            committed_cell: [0, 0],
            staged_cell: [0, 0],
            committed_origin_world_xz: [0.0, 0.0],
            staged_origin_world_xz: [0.0, 0.0],
            committed_extent: 48.0,
            staged_extent: 48.0,
            committed_elapsed: None,
            staged_elapsed: None,
            committed_ref_y: 0.0,
            staged_ref_y: 0.0,
            recorded_submission: None,
            recorded_by_view: None,
            last_used_submission: submission,
        }
    }

    fn active_slot(&self, submission: u64) -> usize {
        if self.recorded_submission == Some(submission) {
            self.staged_slot
        } else {
            self.committed_slot
        }
    }

    fn active_origin_world_xz(&self, submission: u64) -> [f64; 2] {
        if self.recorded_submission == Some(submission) {
            self.staged_origin_world_xz
        } else {
            self.committed_origin_world_xz
        }
    }

    fn active_extent(&self, submission: u64) -> f32 {
        if self.recorded_submission == Some(submission) {
            self.staged_extent
        } else {
            self.committed_extent
        }
    }

    fn active_ref_y(&self, submission: u64) -> f64 {
        if self.recorded_submission == Some(submission) {
            self.staged_ref_y
        } else {
            self.committed_ref_y
        }
    }
}

struct TrailGpuState {
    epoch: GpuEpoch,
    pipeline: wgpu::ComputePipeline,
    compute_layout: wgpu::BindGroupLayout,
    uniform_buffer: wgpu::Buffer,
    interactor_buffer: wgpu::Buffer,
    _fallback_texture: wgpu::Texture,
    fallback_view: wgpu::TextureView,
    rings: HashMap<TrailOwnerKey, TrailRing>,
    next_generation: u64,
}

impl TrailGpuState {
    fn new(gpu: &GpuContext, pipeline_cache: Option<&wgpu::PipelineCache>) -> Self {
        let device = gpu.device();
        let entries = trail_compute_layout_entries();
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_foliage3d_trail_compute"),
            entries: &entries,
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_foliage3d_trail_compute"),
            bind_group_layouts: &[Some(&compute_layout)],
            immediate_size: 0,
        });
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_foliage3d_trail"),
            source: wgpu::ShaderSource::Wgsl(FOLIAGE_TRAIL_3D().into()),
        });
        let pipeline = create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some("cs_trail"),
                layout: Some(&pipeline_layout),
                module: &module,
                entry_point: Some("cs_trail"),
                compilation_options: Default::default(),
                cache: pipeline_cache,
            },
        );
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_foliage3d_trail_uniform"),
            size: size_of::<TrailUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let interactor_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_foliage3d_trail_interactors"),
            size: (MAX_TRAIL_INTERACTORS * size_of::<TrailInteractor>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let fallback_texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_foliage3d_trail_fallback"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba16Float,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        gpu.queue().write_texture(
            fallback_texture.as_image_copy(),
            &[0u8; 8],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(8),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let fallback_view = fallback_texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self {
            epoch: gpu.epoch(),
            pipeline,
            compute_layout,
            uniform_buffer,
            interactor_buffer,
            _fallback_texture: fallback_texture,
            fallback_view,
            rings: HashMap::new(),
            next_generation: 1,
        }
    }
}

pub(super) fn trail_compute_layout_entries() -> [wgpu::BindGroupLayoutEntry; 4] {
    [
        wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::COMPUTE,
            ..buffer_layout(0, wgpu::BufferBindingType::Uniform)
        },
        wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::COMPUTE,
            ..buffer_layout(1, wgpu::BufferBindingType::Storage { read_only: true })
        },
        texture_layout(
            2,
            wgpu::ShaderStages::COMPUTE,
            wgpu::TextureSampleType::Float { filterable: false },
            wgpu::TextureViewDimension::D2,
        ),
        storage_image_layout(3),
    ]
}

pub(super) fn trail_clamp_sampler(device: &wgpu::Device) -> wgpu::Sampler {
    device.create_sampler(&wgpu::SamplerDescriptor {
        label: Some("nara_foliage3d_trail_clamp"),
        address_mode_u: wgpu::AddressMode::ClampToEdge,
        address_mode_v: wgpu::AddressMode::ClampToEdge,
        address_mode_w: wgpu::AddressMode::ClampToEdge,
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    })
}

pub(super) fn trail_motion_layout_entries() -> [wgpu::BindGroupLayoutEntry; 2] {
    let vertex = wgpu::ShaderStages::VERTEX;
    [
        texture_layout(
            3,
            vertex,
            wgpu::TextureSampleType::Float { filterable: true },
            wgpu::TextureViewDimension::D2,
        ),
        sampler_layout(4, vertex, wgpu::SamplerBindingType::Filtering),
    ]
}

pub(super) trait TrailEncodeTarget {
    fn gpu_context(&self) -> &GpuContext;
    fn device(&self) -> &wgpu::Device;
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache>;
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder;
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError>;
}

impl TrailEncodeTarget for SubmissionPassContext<'_> {
    fn gpu_context(&self) -> &GpuContext {
        SubmissionPassContext::gpu_context(self)
    }
    fn device(&self) -> &wgpu::Device {
        SubmissionPassContext::device(self)
    }
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        SubmissionPassContext::pipeline_cache(self)
    }
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        self.encoder
    }
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        SubmissionPassContext::upload_buffer(self, label, usage, bytes)
    }
}

impl TrailEncodeTarget for RenderFeature3dPrepare<'_, '_> {
    fn gpu_context(&self) -> &GpuContext {
        RenderFeature3dPrepare::gpu_context(self)
    }
    fn device(&self) -> &wgpu::Device {
        RenderFeature3dPrepare::device(self)
    }
    fn pipeline_cache(&self) -> Option<&wgpu::PipelineCache> {
        RenderFeature3dPrepare::pipeline_cache(self)
    }
    fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
        RenderFeature3dPrepare::encoder(self)
    }
    fn upload_buffer(
        &mut self,
        label: &'static str,
        usage: wgpu::BufferUsages,
        bytes: &[u8],
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        RenderFeature3dPrepare::upload_buffer(self, label, usage, bytes)
    }
}

#[derive(Default)]
pub(super) struct FoliageTrailShared {
    storage_unavailable: bool,
    world: Option<WorldId>,
    submission: u64,
    last_stamp: Option<RenderPresentationStamp>,
    finished_submission: Option<u64>,
    plans: HashMap<TrailOwnerKey, TrailSubmissionPlan>,
    view_owners: HashMap<RenderViewId, TrailOwnerKey>,
    gpu: Option<TrailGpuState>,
}

impl FoliageTrailShared {
    pub(super) fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
    ) {
        self.storage_unavailable = !capabilities.supports_compute_storage_textures();
    }

    pub(super) fn clear_caches(&mut self) {
        self.gpu = None;
        self.plans.clear();
        self.view_owners.clear();
        self.last_stamp = None;
        self.finished_submission = None;
    }

    pub(super) fn begin_submission(&mut self, stamp: Option<RenderPresentationStamp>) {
        let same = match stamp.and_then(|s| s.submission_id) {
            Some(id) => self.last_stamp.and_then(|s| s.submission_id) == Some(id),
            None => self.last_stamp == stamp,
        };
        if !same {
            self.last_stamp = stamp;
            self.submission = self.submission.saturating_add(1);
            self.finished_submission = None;
        }
    }

    pub(super) fn extract_submission(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        fields: &[ExtractedField],
        views: &HashMap<RenderViewId, ViewVisibility>,
        reflections: &HashSet<RenderViewId>,
        stamp: Option<RenderPresentationStamp>,
    ) {
        if self.world != Some(world.id()) {
            self.world = Some(world.id());
            if let Some(gpu) = &mut self.gpu {
                gpu.rings.clear();
            }
            self.plans.clear();
            self.view_owners.clear();
        }
        self.begin_submission(stamp);
        self.plans.clear();
        self.view_owners.clear();
        if self.storage_unavailable {
            return;
        }
        let has_any_trail_field = fields
            .iter()
            .any(|field| field.surface.component.settings.trail_enabled);
        if !has_any_trail_field {
            return;
        }

        let world_origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let active_samples: Vec<(WorldInteractorSample, bool)> = world_interactor_samples(world)
            .filter(|sample| sample.row.velocity_strength[3] > 0.0)
            .map(|sample| (sample, is_origin_exempt(world, sample.entity)))
            .collect();

        // First collect primary (non-reflection) 3D views deterministically so reflection views
        // can inherit their primary view's already-planned trail without advancing or decaying it.
        let mut primary_views: Vec<(Entity, RenderViewId, RenderLayers, TrailOwnerKey)> =
            Vec::new();
        let mut ordered_views: Vec<(&RenderFramePacket, &nara_render_core::ExtractedView)> = frames
            .iter()
            .flat_map(|frame| frame.views().iter().map(move |view| (*frame, view)))
            .filter(|(_, view)| view.dimension() == ViewDimension::ThreeD)
            .collect();
        ordered_views.sort_by_key(|(_, view)| (view.camera_entity, view.id));

        for &(frame, view) in &ordered_views {
            if reflections.contains(&view.id) {
                continue;
            }
            let Some(mask) = views.get(&view.id) else {
                continue;
            };
            let visible_trail_fields: Vec<&ExtractedField> = fields
                .iter()
                .filter(|field| {
                    field.surface.component.settings.trail_enabled
                        && mask.sees(field.surface.entity, field.layers)
                })
                .collect();
            if visible_trail_fields.is_empty() {
                continue;
            }
            let origin_exempt = is_origin_exempt(world, view.camera_entity);
            let owner = TrailOwnerKey {
                camera: view.camera_entity,
                origin_exempt,
            };
            self.view_owners.insert(view.id, owner);
            primary_views.push((view.camera_entity, view.id, mask.layers(), owner));
            if self.plans.contains_key(&owner) {
                continue;
            }

            let extent_m = visible_trail_fields
                .iter()
                .map(|field| {
                    finite(field.surface.component.settings.trail_extent_m, 48.0).clamp(4.0, 512.0)
                })
                .fold(0.0_f32, f32::max)
                .max(4.0);
            let recovery_seconds = visible_trail_fields
                .iter()
                .min_by_key(|field| field.surface.entity)
                .map_or(4.5, |field| {
                    finite(field.surface.component.settings.trail_recovery_seconds, 4.5)
                        .clamp(0.05, 3600.0)
                });
            let texel_size = extent_m / TRAIL_RESOLUTION as f32;
            let eye_local = camera_position(world, view).unwrap_or(Vec3::ZERO);
            let frame_offset = if origin_exempt {
                [0.0; 3]
            } else {
                frame.world_origin_offset()
            };
            let world_eye = [
                f64::from(eye_local.x) + frame_offset[0],
                f64::from(eye_local.y) + frame_offset[1],
                f64::from(eye_local.z) + frame_offset[2],
            ];
            let curr_cell = [
                (world_eye[0] / f64::from(texel_size)).floor() as i64,
                (world_eye[2] / f64::from(texel_size)).floor() as i64,
            ];
            let half = i64::from(TRAIL_RESOLUTION / 2);
            let origin_world_xz = [
                (curr_cell[0] - half) as f64 * f64::from(texel_size),
                (curr_cell[1] - half) as f64 * f64::from(texel_size),
            ];
            let time = frame
                .captured_time()
                .map(|t| t.virtual_time())
                .or_else(|| world.get_resource::<VirtualTime>().copied())
                .unwrap_or_default();

            let existing_ring = self.gpu.as_ref().and_then(|gpu| gpu.rings.get(&owner));
            let trail_ref_y = resolve_trail_ref_y(existing_ring, world_eye[1], extent_m);
            let stamp_live = should_stamp_live(existing_ring, time, extent_m);

            let interactors = if stamp_live {
                collect_trail_interactors(
                    &active_samples,
                    &visible_trail_fields,
                    mask.layers(),
                    world_origin.accumulated_offset,
                    origin_world_xz,
                    extent_m,
                    world_eye,
                    trail_ref_y,
                )
            } else {
                Vec::new()
            };

            self.plans.insert(
                owner,
                TrailSubmissionPlan {
                    curr_cell,
                    origin_world_xz,
                    extent_m,
                    texel_size,
                    recovery_seconds,
                    elapsed: time.elapsed,
                    delta_zero: time.delta.is_zero(),
                    world_eye_y: world_eye[1],
                    interactors,
                },
            );
        }

        // Map reflection views to their parent primary camera's TrailOwnerKey without ever
        // creating or advancing a trail plan from the reflection camera itself.
        for &(_, view) in &ordered_views {
            if !reflections.contains(&view.id) {
                continue;
            }
            let Some(mask) = views.get(&view.id) else {
                continue;
            };
            let parent_camera = world
                .get::<nara_render_3d::PbrViewInheritance>(view.camera_entity)
                .map(|parent| parent.camera);
            let owner = parent_camera
                .and_then(|camera| {
                    let key = TrailOwnerKey {
                        camera,
                        origin_exempt: is_origin_exempt(world, camera),
                    };
                    if self.plans.contains_key(&key)
                        || self
                            .gpu
                            .as_ref()
                            .is_some_and(|gpu| gpu.rings.contains_key(&key))
                    {
                        Some(key)
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    primary_views
                        .iter()
                        .find(|(_, _, layers, _)| layers.intersects(mask.layers()))
                        .map(|&(_, _, _, key)| key)
                });
            if let Some(owner) = owner {
                self.view_owners.insert(view.id, owner);
            }
        }
    }

    pub(super) fn record_pending(
        &mut self,
        target: &mut impl TrailEncodeTarget,
        recorded_by_view: Option<RenderViewId>,
    ) -> Result<(), WgpuRenderError> {
        if self.storage_unavailable || self.plans.is_empty() {
            return Ok(());
        }
        let epoch = target.gpu_context().epoch();
        if self.gpu.as_ref().is_none_or(|gpu| gpu.epoch != epoch) {
            self.gpu = Some(TrailGpuState::new(
                target.gpu_context(),
                target.pipeline_cache(),
            ));
        }
        let submission = self.submission;
        let gpu = self.gpu.as_mut().expect("trail gpu state initialized");
        let mut owner_keys: Vec<TrailOwnerKey> = self.plans.keys().copied().collect();
        owner_keys.sort_by_key(|key| (key.camera, key.origin_exempt));

        for owner in owner_keys {
            let plan = &self.plans[&owner];
            let ring = gpu.rings.entry(owner).or_insert_with(|| {
                let generation = gpu.next_generation;
                gpu.next_generation = gpu.next_generation.saturating_add(1).max(1);
                TrailRing::new(
                    target.device(),
                    &gpu.compute_layout,
                    &gpu.uniform_buffer,
                    &gpu.interactor_buffer,
                    generation,
                    submission,
                )
            });
            ring.last_used_submission = submission;
            if ring.recorded_submission == Some(submission) {
                continue;
            }

            let extent_changed =
                ring.initialized && (ring.committed_extent - plan.extent_m).abs() > 1.0e-4;
            let time_rewound = ring
                .committed_elapsed
                .is_some_and(|prev| plan.elapsed < prev);
            let ref_y_jumped = ring.initialized
                && (plan.world_eye_y - ring.committed_ref_y).abs() > REF_Y_REANCHOR_DISTANCE;
            let reset_history = !ring.initialized || extent_changed || time_rewound || ref_y_jumped;

            let shift = if reset_history {
                [0i64, 0i64]
            } else {
                [
                    plan.curr_cell[0].saturating_sub(ring.committed_cell[0]),
                    plan.curr_cell[1].saturating_sub(ring.committed_cell[1]),
                ]
            };
            let shift_out_of_range = shift[0].abs() >= i64::from(TRAIL_RESOLUTION)
                || shift[1].abs() >= i64::from(TRAIL_RESOLUTION);
            let effective_reset = reset_history || shift_out_of_range;

            let dt = if effective_reset || plan.delta_zero {
                0.0
            } else {
                ring.committed_elapsed
                    .map_or(0.0, |prev| plan.elapsed.saturating_sub(prev).as_secs_f64())
                    .clamp(0.0, MAX_TRAIL_DT_SECONDS)
            };
            let decay = trail_decay_factor(dt, f64::from(plan.recovery_seconds));
            let next_ref_y = if effective_reset {
                plan.world_eye_y
            } else {
                ring.committed_ref_y
            };

            // Paused with zero camera shift and no history reset: preserve committed texels verbatim
            // without running a compute pass or flipping parity.
            if !effective_reset && dt == 0.0 && shift == [0, 0] && plan.interactors.is_empty() {
                ring.staged_slot = ring.committed_slot;
                ring.staged_cell = ring.committed_cell;
                ring.staged_origin_world_xz = ring.committed_origin_world_xz;
                ring.staged_extent = ring.committed_extent;
                ring.staged_elapsed = Some(plan.elapsed);
                ring.staged_ref_y = ring.committed_ref_y;
                ring.recorded_submission = Some(submission);
                ring.recorded_by_view = recorded_by_view;
                continue;
            }

            let write_slot = 1 - ring.committed_slot;
            let uniform = TrailUniform {
                grid: [
                    if effective_reset { 0 } else { shift[0] as i32 },
                    if effective_reset { 0 } else { shift[1] as i32 },
                    plan.interactors.len() as i32,
                    i32::from(effective_reset),
                ],
                params: [plan.texel_size, decay, plan.extent_m, next_ref_y as f32],
            };
            let uniform_upload = target.upload_buffer(
                "nara_foliage3d_trail_uniform_upload",
                wgpu::BufferUsages::COPY_SRC,
                bytemuck::bytes_of(&uniform),
            )?;
            target.encoder().copy_buffer_to_buffer(
                &uniform_upload,
                0,
                &gpu.uniform_buffer,
                0,
                size_of::<TrailUniform>() as u64,
            );
            if !plan.interactors.is_empty() {
                let bytes = bytemuck::cast_slice(&plan.interactors);
                let interactor_upload = target.upload_buffer(
                    "nara_foliage3d_trail_interactors_upload",
                    wgpu::BufferUsages::COPY_SRC,
                    bytes,
                )?;
                target.encoder().copy_buffer_to_buffer(
                    &interactor_upload,
                    0,
                    &gpu.interactor_buffer,
                    0,
                    bytes.len() as u64,
                );
            }
            {
                let mut pass = target
                    .encoder()
                    .begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("nara_foliage3d_trail"),
                        timestamp_writes: None,
                    });
                pass.insert_debug_marker("world.foliage.trail");
                pass.set_pipeline(&gpu.pipeline);
                pass.set_bind_group(0, &ring.compute_groups[write_slot], &[]);
                let [x, y, z] = dispatch::dispatch_workgroups_2d(
                    [TRAIL_RESOLUTION, TRAIL_RESOLUTION],
                    FOLIAGE_TRAIL_3D_CS_TRAIL_WORKGROUP_SIZE,
                );
                pass.dispatch_workgroups(x, y, z);
            }

            ring.staged_slot = write_slot;
            ring.staged_cell = plan.curr_cell;
            ring.staged_origin_world_xz = plan.origin_world_xz;
            ring.staged_extent = plan.extent_m;
            ring.staged_elapsed = Some(plan.elapsed);
            ring.staged_ref_y = next_ref_y;
            ring.recorded_submission = Some(submission);
            ring.recorded_by_view = recorded_by_view;
        }
        Ok(())
    }

    pub(super) fn sample_binding_for_view(
        &mut self,
        gpu_context: &GpuContext,
        pipeline_cache: Option<&wgpu::PipelineCache>,
        view_id: RenderViewId,
    ) -> TrailSampleBinding {
        let epoch = gpu_context.epoch();
        if self.gpu.as_ref().is_none_or(|gpu| gpu.epoch != epoch) {
            self.gpu = Some(TrailGpuState::new(gpu_context, pipeline_cache));
        }
        let gpu = self.gpu.as_ref().expect("trail gpu state initialized");
        let submission = self.submission;
        if let Some(owner) = self.view_owners.get(&view_id)
            && let Some(ring) = gpu.rings.get(owner)
            && (ring.initialized || ring.recorded_submission == Some(submission))
        {
            let slot = ring.active_slot(submission);
            return TrailSampleBinding {
                view: ring.views[slot].clone(),
                ring_generation: ring.generation,
                slot_parity: slot,
                origin_world_xz: ring.active_origin_world_xz(submission),
                extent_m: ring.active_extent(submission),
                trail_ref_y: ring.active_ref_y(submission),
                active: true,
            };
        }
        TrailSampleBinding {
            view: gpu.fallback_view.clone(),
            ring_generation: 0,
            slot_parity: 0,
            origin_world_xz: [0.0, 0.0],
            extent_m: 0.0,
            trail_ref_y: 0.0,
            active: false,
        }
    }

    pub(super) fn discard_target(&mut self, frame: &RenderFramePacket) {
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        let submission = self.submission;
        for ring in gpu.rings.values_mut() {
            if ring.recorded_submission == Some(submission)
                && ring
                    .recorded_by_view
                    .is_some_and(|recorded| frame.views().iter().any(|view| view.id == recorded))
            {
                ring.recorded_submission = None;
                ring.recorded_by_view = None;
                ring.staged_slot = ring.committed_slot;
            }
        }
    }

    pub(super) fn finish_submission(&mut self, submitted: bool) {
        let submission = self.submission;
        if self.finished_submission == Some(submission) {
            return;
        }
        self.finished_submission = Some(submission);
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        for ring in gpu.rings.values_mut() {
            if ring.recorded_submission == Some(submission) {
                if submitted {
                    ring.initialized = true;
                    ring.committed_slot = ring.staged_slot;
                    ring.committed_cell = ring.staged_cell;
                    ring.committed_origin_world_xz = ring.staged_origin_world_xz;
                    ring.committed_extent = ring.staged_extent;
                    ring.committed_elapsed = ring.staged_elapsed;
                    ring.committed_ref_y = ring.staged_ref_y;
                } else {
                    ring.staged_slot = ring.committed_slot;
                }
                ring.recorded_submission = None;
                ring.recorded_by_view = None;
            }
        }
        gpu.rings.retain(|_, ring| {
            submission.saturating_sub(ring.last_used_submission) <= RING_IDLE_SUBMISSIONS
        });
    }

    #[cfg(test)]
    pub(super) fn debug_plan_interactor_count(&self, owner: &TrailOwnerKey) -> Option<usize> {
        self.plans.get(owner).map(|plan| plan.interactors.len())
    }

    #[cfg(test)]
    pub(super) fn debug_view_owner(&self, view_id: RenderViewId) -> Option<TrailOwnerKey> {
        self.view_owners.get(&view_id).copied()
    }
}

/// Private submission-level `PreVisibility` producer for the persistent foliage trail ring buffer.
/// Ensures CSM Shadow, Depth Prepass, and Color all sample the exact same trail generation.
pub(super) struct FoliageTrailPreVisibility {
    shared: Arc<Mutex<FoliageTrailShared>>,
}

impl FoliageTrailPreVisibility {
    pub(super) fn new(shared: Arc<Mutex<FoliageTrailShared>>) -> Self {
        Self { shared }
    }
}

impl RenderFeature3d for FoliageTrailPreVisibility {
    fn prepare_device(
        &mut self,
        capabilities: nara_render_core::gpu::GpuCapabilitiesSummary,
        _backend: wgpu::Backend,
    ) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .prepare_device(capabilities);
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY,
            ..FeatureDescriptor::new(RenderFeature3dStage::PreVisibility)
        }
    }

    fn plan_pre_visibility(
        &self,
        _pass: &mut SubmissionPassPlan<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn record_pre_visibility(
        &mut self,
        gpu: &mut SubmissionPassContext<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_pending(gpu, None)
    }

    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .finish_submission(submitted);
    }

    fn clear_caches(&mut self) {
        self.shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_caches();
    }
}

/// Exponential trail decay reaching 5% residual crush at `recovery_seconds`.
pub(super) fn trail_decay_factor(dt_seconds: f64, recovery_seconds: f64) -> f32 {
    if !dt_seconds.is_finite() || dt_seconds <= 0.0 {
        return 1.0;
    }
    let recovery = if recovery_seconds.is_finite() {
        recovery_seconds.max(0.05)
    } else {
        4.5
    };
    (-TRAIL_RECOVERY_DECAY_K * dt_seconds / recovery).exp() as f32
}

fn resolve_trail_ref_y(existing: Option<&TrailRing>, world_eye_y: f64, extent_m: f32) -> f64 {
    if let Some(ring) = existing
        && ring.initialized
        && (ring.committed_extent - extent_m).abs() <= 1.0e-4
        && (world_eye_y - ring.committed_ref_y).abs() <= REF_Y_REANCHOR_DISTANCE
    {
        ring.committed_ref_y
    } else {
        world_eye_y
    }
}

fn should_stamp_live(existing: Option<&TrailRing>, time: VirtualTime, extent_m: f32) -> bool {
    let Some(ring) = existing else {
        return true;
    };
    if !ring.initialized || (ring.committed_extent - extent_m).abs() > 1.0e-4 {
        return true;
    }
    match ring.committed_elapsed {
        None => true,
        Some(prev) if time.elapsed < prev => !time.delta.is_zero(),
        Some(prev) => !time.delta.is_zero() && time.elapsed > prev,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_trail_interactors(
    samples: &[(WorldInteractorSample, bool)],
    fields: &[&ExtractedField],
    view_layers: RenderLayers,
    world_origin_offset: [f64; 3],
    origin_world_xz: [f64; 2],
    extent_m: f32,
    world_eye: [f64; 3],
    trail_ref_y: f64,
) -> Vec<TrailInteractor> {
    struct RankedInteractor {
        dist_sq: f64,
        entity: Entity,
        row: TrailInteractor,
    }

    let mut ranked: Vec<RankedInteractor> = Vec::new();
    let extent_f64 = f64::from(extent_m);

    for &(sample, exempt) in samples {
        if sample
            .render_layers
            .is_some_and(|layers| !view_layers.intersects(layers))
        {
            continue;
        }
        let row = sample.row;
        let center_local = Vec3::from_slice(&row.position_radius);
        let radius = row.position_radius[3].max(0.0);
        let axis = Vec3::from_slice(&row.axis_half_height);
        let half_height = row.axis_half_height[3].max(0.0);
        let falloff = row.params[0].max(0.0);
        let strength = row.velocity_strength[3].clamp(0.0, 1.0);
        if !center_local.is_finite()
            || !axis.is_finite()
            || !radius.is_finite()
            || !half_height.is_finite()
            || !falloff.is_finite()
            || strength <= 0.0
        {
            continue;
        }

        let offset = if exempt {
            [0.0; 3]
        } else {
            world_origin_offset
        };
        let abs_x = f64::from(center_local.x) + offset[0];
        let abs_z = f64::from(center_local.z) + offset[2];
        let horiz_reach =
            f64::from(radius + falloff + Vec2::new(axis.x, axis.z).length() * half_height);
        let rel_x = abs_x - origin_world_xz[0];
        let rel_z = abs_z - origin_world_xz[1];
        if rel_x + horiz_reach < 0.0
            || rel_x - horiz_reach > extent_f64
            || rel_z + horiz_reach < 0.0
            || rel_z - horiz_reach > extent_f64
        {
            continue;
        }

        // Filter against every visible trail-enabled foliage field's layers, XZ footprint, and
        // exact surface height + max blade height so elevated bridges/flyers never crush grass.
        let mut best_vertical = 0.0_f32;
        let mut best_ground_scene_y = center_local.y;
        for field in fields {
            if sample
                .render_layers
                .is_some_and(|layers| !field.layers.intersects(layers))
            {
                continue;
            }
            let Some((weight, ground_y)) = field_vertical_contact(
                field,
                view_layers,
                center_local,
                axis,
                half_height,
                radius,
                falloff,
            ) else {
                continue;
            };
            if weight > best_vertical {
                best_vertical = weight;
                best_ground_scene_y = ground_y;
            }
        }
        if best_vertical <= 0.0 {
            continue;
        }

        let ground_abs_y = f64::from(best_ground_scene_y) + offset[1];
        let dx = abs_x - world_eye[0];
        let dz = abs_z - world_eye[2];
        ranked.push(RankedInteractor {
            dist_sq: dx * dx + dz * dz,
            entity: sample.entity,
            row: TrailInteractor {
                pos_radius: [
                    rel_x as f32,
                    (ground_abs_y - trail_ref_y) as f32,
                    rel_z as f32,
                    radius,
                ],
                axis_half_height: [axis.x, axis.y, axis.z, half_height],
                motion_strength: [
                    row.velocity_strength[0],
                    row.velocity_strength[2],
                    strength * best_vertical,
                    falloff.max(1.0e-4),
                ],
            },
        });
    }

    ranked.sort_by(|a, b| {
        a.dist_sq
            .total_cmp(&b.dist_sq)
            .then_with(|| a.entity.cmp(&b.entity))
    });
    ranked.truncate(MAX_TRAIL_INTERACTORS);
    ranked.into_iter().map(|entry| entry.row).collect()
}

fn field_vertical_contact(
    field: &ExtractedField,
    view_layers: RenderLayers,
    center: Vec3,
    axis: Vec3,
    half_height: f32,
    radius: f32,
    falloff: f32,
) -> Option<(f32, f32)> {
    let heightfield: &Heightfield3dAsset = field
        .clipmap(view_layers)
        .map_or(&field.surface.component.heightfield, |clipmap| {
            &clipmap.heightfield
        });
    let half_size = heightfield.size() * 0.5;
    let settings = &field.surface.component.settings;
    let env = foliage_envelope(settings);
    let min_h = finite(settings.blade_height_min, 0.38).clamp(0.01, 64.0);
    let max_blade_height =
        finite(settings.blade_height_max, 0.85).clamp(min_h, 64.0) * env.max_height_mul;

    let reach = radius + falloff + half_height;
    let local_center = field.surface.local_from_world.transform_point3(center);
    if local_center.x.abs() > half_size.x + reach || local_center.z.abs() > half_size.y + reach {
        return None;
    }

    // Sample center and capsule endpoints clamped into the heightfield footprint so tilted
    // capsules overlapping the field edge still find their closest surface height.
    let probe_points = if half_height > 1.0e-4 {
        [
            center,
            center - axis * half_height,
            center + axis * half_height,
        ]
    } else {
        [center, center, center]
    };

    let capsule_bottom = center.y - axis.y.abs() * half_height - radius;
    let capsule_top = center.y + axis.y.abs() * half_height + radius;
    let mut best: Option<(f32, f32)> = None;
    let probe_count = if half_height > 1.0e-4 { 3 } else { 1 };
    for &probe in &probe_points[..probe_count] {
        let lp = field.surface.local_from_world.transform_point3(probe);
        let cx = lp.x.clamp(-half_size.x, half_size.x);
        let cz = lp.z.clamp(-half_size.y, half_size.y);
        let Some(local_y) = heightfield.sample_height(cx, cz) else {
            continue;
        };
        let world_ground = field
            .surface
            .world_from_local
            .transform_point3(Vec3::new(cx, local_y, cz));
        let ground_y = world_ground.y;
        let blade_top_y = ground_y + max_blade_height;
        let weight =
            vertical_contact_weight(capsule_bottom, capsule_top, ground_y, blade_top_y, falloff);
        if weight > best.map_or(0.0, |(w, _)| w) {
            best = Some((weight, ground_y));
        }
    }
    best
}

pub(super) fn vertical_contact_weight(
    capsule_bottom: f32,
    capsule_top: f32,
    ground_y: f32,
    blade_top_y: f32,
    falloff: f32,
) -> f32 {
    let gap = if capsule_bottom > blade_top_y {
        capsule_bottom - blade_top_y
    } else if capsule_top < ground_y {
        ground_y - capsule_top
    } else {
        0.0
    };
    if gap <= 0.0 {
        return 1.0;
    }
    let f = falloff.max(1.0e-4);
    if gap >= f {
        return 0.0;
    }
    let t = (gap / f).clamp(0.0, 1.0);
    1.0 - t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trail_decay_reaches_five_percent_at_recovery_seconds() {
        for recovery in [0.5, 2.0, 4.5, 12.0] {
            let residual = trail_decay_factor(recovery, recovery);
            assert!(
                (residual - 0.05).abs() < 1.0e-5,
                "recovery={recovery}: expected 0.05, got {residual}"
            );
            assert_eq!(trail_decay_factor(0.0, recovery), 1.0);
        }
    }

    #[test]
    fn vertical_filter_rejects_bridges_and_underground_tunnels() {
        // Grass spans [0.0, 0.85]; bridge vehicle bottom is at y = 3.0 with 0.4 m falloff.
        assert_eq!(vertical_contact_weight(3.0, 4.5, 0.0, 0.85, 0.4), 0.0);
        // Underground capsule top is at y = -1.0 with 0.4 m falloff.
        assert_eq!(vertical_contact_weight(-2.5, -1.0, 0.0, 0.85, 0.4), 0.0);
        // Standing character feet at y = 0.0 -> full contact.
        assert_eq!(vertical_contact_weight(0.0, 1.8, 0.0, 0.85, 0.4), 1.0);
        // Hovering slightly within falloff -> smooth attenuation in (0, 1).
        let mid = vertical_contact_weight(1.05, 2.0, 0.0, 0.85, 0.4);
        assert!(mid > 0.4 && mid < 0.6, "expected ~0.5, got {mid}");
    }

    #[test]
    fn trail_extraction_accepts_over_64_interactors_rejects_bridges_and_isolates_views() {
        use nara_core::Mat4;
        use nara_ecs::Mut;
        use nara_render_core::ViewMapping3d;
        use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

        use crate::{
            FoliageField3d, FoliageSettings3d, InteractorShape3d, PlanarReflectionGuard,
            WorldInteractor3d, WorldInteractorState3d,
        };

        let mut world = World::new();
        world.init_resource::<VirtualTime>();
        world.init_resource::<WorldInteractorState3d>();
        let primary_cam = world.spawn(RenderLayers::DEFAULT).id();
        let split_cam = world.spawn(RenderLayers::DEFAULT).id();
        let refl_cam = world
            .spawn((PlanarReflectionGuard, RenderLayers::DEFAULT))
            .id();

        let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(30.0), 0.0).unwrap());
        let field = FoliageField3d::new(hf).with_settings(FoliageSettings3d {
            trail_enabled: true,
            trail_extent_m: 32.0,
            ..Default::default()
        });
        let field_entity = world
            .spawn((
                field.clone(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();

        // Spawn 128 ground-level interactors (exceeding MAX_WORLD_INTERACTORS=64) plus 1 bridge interactor at y=5.0.
        for i in 0..128 {
            let x = (i % 16) as f32 * 0.6 - 4.5;
            let z = (i / 16) as f32 * 0.6 - 2.4;
            world.spawn((
                WorldInteractor3d {
                    shape: InteractorShape3d::Sphere { radius: 0.35 },
                    radius_falloff: 0.2,
                    bend_strength: 1.0,
                    ..Default::default()
                },
                GlobalTransform::from_transform(Transform::from_xyz(x, 0.2, z)),
                RenderLayers::DEFAULT,
            ));
        }
        world.spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.5 },
                radius_falloff: 0.3,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 5.0, 0.0)),
            RenderLayers::DEFAULT,
        ));
        world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
            let mut query = world.query::<(
                Entity,
                &WorldInteractor3d,
                &GlobalTransform,
                Option<&RenderLayers>,
            )>();
            state.extract_layered(0.1, Default::default(), query.iter(world));
        });

        let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
        let frame = crate::gpu::test_frame(
            &world,
            [
                (primary_cam, mapping),
                (split_cam, mapping),
                (refl_cam, mapping),
            ],
        );
        let views_vec = frame.views();
        world
            .entity_mut(refl_cam)
            .insert(nara_render_3d::PbrViewInheritance {
                consumer: views_vec[2].id,
                camera: primary_cam,
                override_fog: false,
            });

        let mut views = HashMap::new();
        let mut reflections = HashSet::new();
        for view in views_vec {
            if world
                .get::<PlanarReflectionGuard>(view.camera_entity)
                .is_some()
            {
                reflections.insert(view.id);
            }
            views.insert(view.id, ViewVisibility::capture(&world, view));
        }
        let surface =
            crate::gpu::Surface::new(field_entity, field, nara_core::Affine3A::IDENTITY).unwrap();
        let fields = vec![ExtractedField {
            surface,
            layers: RenderLayers::DEFAULT,
            terrain: None,
        }];

        let mut shared = FoliageTrailShared::default();
        shared.extract_submission(
            &world,
            &[&frame],
            &fields,
            &views,
            &reflections,
            Some(frame.presentation_stamp()),
        );

        let primary_owner = TrailOwnerKey {
            camera: primary_cam,
            origin_exempt: false,
        };
        let split_owner = TrailOwnerKey {
            camera: split_cam,
            origin_exempt: false,
        };
        assert_eq!(
            shared.debug_plan_interactor_count(&primary_owner),
            Some(128)
        );
        assert_eq!(shared.debug_plan_interactor_count(&split_owner), Some(128));
        assert_eq!(
            shared.debug_view_owner(views_vec[0].id),
            Some(primary_owner)
        );
        assert_eq!(shared.debug_view_owner(views_vec[1].id), Some(split_owner));
        // Reflection view inherits primary owner without spawning its own TrailOwnerKey.
        assert_eq!(
            shared.debug_view_owner(views_vec[2].id),
            Some(primary_owner)
        );
        assert!(
            shared
                .debug_plan_interactor_count(&TrailOwnerKey {
                    camera: refl_cam,
                    origin_exempt: false,
                })
                .is_none()
        );
    }
}
