//! GPU-cullable single-blade grass anchored to terrain or a standalone heightfield.

mod gpu;

use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::Arc,
};

use nara_app::VirtualTime;
use nara_core::{Aabb3d, Color, Vec2, Vec3, Vec4};
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{
    RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dView,
};
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderPresentationStamp, RenderViewId, ViewDimension,
    gpu::WgpuRenderError,
};
use nara_render_data::{FoliageField3dSource, RenderLayers};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility, Transform3d};

use crate::{
    GpuWorldInteractor3d, Heightfield3dAsset, MAX_WORLD_INTERACTORS, Terrain3d,
    WorldInteractorState3d,
    clipmap::{effective_ring_count, ring_resolution},
    gpu::{Surface, shadow_view},
    heightfield::SharedHeightfieldBuffers,
};
use gpu::{FoliageGpu, FoliageUniform};

/// Grass covering a heightfield. Place this on the terrain entity or use its world transform.
/// Spacing and blade sizes are in world units. This component honors inherited visibility and
/// the entity's optional [`RenderLayers`]. A paired [`Terrain3d`] supplies the rendered surface
/// in views that draw it. This component's heightfield still supplies the splat mask.
#[derive(Clone, Debug, Component)]
#[require(Transform3d)]
pub struct FoliageField3d {
    pub heightfield: Arc<Heightfield3dAsset>,
    /// Maximum visible blades per view, clamped to `1..=524_288`.
    pub max_blades: u32,
    pub view_distance: f32,
    pub lod_distance: f32,
    pub spacing: f32,
    pub blade_width: f32,
    pub blade_height_min: f32,
    pub blade_height_max: f32,
    /// Minimum world-space Y of a blade's root.
    pub min_elevation: f32,
    /// Minimum cosine between the sampled normal and world up.
    pub max_slope_cos: f32,
    /// Optional normalized heightfield weight channel in `0..=3`.
    pub splat_channel: Option<u8>,
    pub splat_threshold: f32,
    pub root_color: Color,
    pub tip_color: Color,
    pub dry_tip_color: Color,
    pub subsurface_color: Color,
    /// Use the global wind velocity field. Set to `false` to author a local breeze.
    pub use_world_wind: bool,
    /// Local breeze direction when `use_world_wind` is `false`.
    pub wind_direction: Vec2,
    /// Relative blade bend under either wind source. Zero disables wind displacement.
    pub wind_strength: f32,
    /// Local breeze angular speed and spatial frequency.
    pub wind_speed: f32,
    pub wind_gust_scale: f32,
    pub seed: u32,
    pub enabled: bool,
}

impl FoliageField3d {
    pub fn new(heightfield: Arc<Heightfield3dAsset>) -> Self {
        Self::from_source(heightfield, &FoliageField3dSource::default())
    }

    pub(crate) fn from_source(
        heightfield: Arc<Heightfield3dAsset>,
        source: &FoliageField3dSource,
    ) -> Self {
        Self {
            heightfield,
            max_blades: source.max_blades,
            view_distance: source.view_distance,
            lod_distance: source.lod_distance,
            spacing: source.spacing,
            blade_width: source.blade_width,
            blade_height_min: source.blade_height_min,
            blade_height_max: source.blade_height_max,
            min_elevation: source.min_elevation,
            max_slope_cos: source.max_slope_cos,
            splat_channel: source.splat_channel,
            splat_threshold: source.splat_threshold,
            root_color: source.root_color,
            tip_color: source.tip_color,
            dry_tip_color: source.dry_tip_color,
            subsurface_color: source.subsurface_color,
            use_world_wind: source.use_world_wind,
            wind_direction: source.wind_direction,
            wind_strength: source.wind_strength,
            wind_speed: source.wind_speed,
            wind_gust_scale: source.wind_gust_scale,
            seed: source.seed,
            enabled: source.enabled,
        }
    }
}
impl PartialEq for FoliageField3d {
    fn eq(&self, other: &Self) -> bool {
        // Each immutable heightfield revision identifies its sample data.
        self.heightfield.generation() == other.heightfield.generation()
            && self.max_blades == other.max_blades
            && self.view_distance == other.view_distance
            && self.lod_distance == other.lod_distance
            && self.spacing == other.spacing
            && self.blade_width == other.blade_width
            && self.blade_height_min == other.blade_height_min
            && self.blade_height_max == other.blade_height_max
            && self.min_elevation == other.min_elevation
            && self.max_slope_cos == other.max_slope_cos
            && self.splat_channel == other.splat_channel
            && self.splat_threshold == other.splat_threshold
            && self.root_color == other.root_color
            && self.tip_color == other.tip_color
            && self.dry_tip_color == other.dry_tip_color
            && self.subsurface_color == other.subsurface_color
            && self.use_world_wind == other.use_world_wind
            && self.wind_direction == other.wind_direction
            && self.wind_strength == other.wind_strength
            && self.wind_speed == other.wind_speed
            && self.wind_gust_scale == other.wind_gust_scale
            && self.seed == other.seed
            && self.enabled == other.enabled
    }
}

type FieldQuery = (
    Entity,
    &'static FoliageField3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
);

struct TerrainClipmap {
    heightfield: Arc<Heightfield3dAsset>,
    resolution: u32,
    rings: usize,
    layers: RenderLayers,
}

impl From<&Terrain3d> for TerrainClipmap {
    fn from(terrain: &Terrain3d) -> Self {
        let resolution = ring_resolution(terrain.ring_grid_resolution);
        Self {
            heightfield: Arc::clone(&terrain.heightfield),
            resolution,
            rings: effective_ring_count(&terrain.heightfield, resolution, terrain.lod_rings),
            layers: terrain.render_layers,
        }
    }
}

struct ExtractedField {
    surface: Surface<FoliageField3d>,
    layers: RenderLayers,
    terrain: Option<TerrainClipmap>,
}

impl ExtractedField {
    fn clipmap(&self, mask: RenderLayers) -> Option<&TerrainClipmap> {
        self.terrain
            .as_ref()
            .filter(|terrain| mask.intersects(terrain.layers))
    }
}

const FOOTPRINT_LIFETIME: f64 = 2.2;

struct Footprint {
    row: GpuWorldInteractor3d,
    last_contact: f64,
}

#[derive(Default)]
struct FootprintTrail {
    footprints: VecDeque<Footprint>,
    rows: Vec<GpuWorldInteractor3d>,
    last_sample: Option<(WorldId, f64)>,
}

impl FootprintTrail {
    fn extract(&mut self, world: &World, time: f64) {
        if self
            .last_sample
            .is_some_and(|(id, last)| id != world.id() || time < last)
        {
            self.footprints.clear();
        }
        self.last_sample = Some((world.id(), time));
        while self
            .footprints
            .front()
            .is_some_and(|footprint| time - footprint.last_contact >= FOOTPRINT_LIFETIME)
        {
            self.footprints.pop_front();
        }

        self.rows.clear();
        let active = world
            .get_resource::<WorldInteractorState3d>()
            .map_or(&[][..], WorldInteractorState3d::rows);
        if !active.is_empty() && self.rows.capacity() == 0 {
            self.rows.reserve_exact(MAX_WORLD_INTERACTORS);
            self.footprints.reserve_exact(MAX_WORLD_INTERACTORS);
        }
        for &row in active.iter().filter(|row| row.velocity_strength[3] > 0.0) {
            self.rows.push(row);
            self.stamp(row, time);
        }
        let remaining = MAX_WORLD_INTERACTORS - self.rows.len();
        self.rows.extend(
            self.footprints
                .iter()
                .rev()
                .filter(|footprint| footprint.last_contact < time)
                .take(remaining)
                .map(|footprint| {
                    let age = (time - footprint.last_contact) as f32;
                    let mut row = footprint.row;
                    let end = (-2.2 * FOOTPRINT_LIFETIME as f32).exp();
                    row.velocity_strength[3] *= ((-2.2 * age).exp() - end) / (1.0 - end);
                    row
                }),
        );
    }

    fn stamp(&mut self, row: GpuWorldInteractor3d, time: f64) {
        let center = Vec4::from_array(row.position_radius).truncate();
        let spacing = (0.45 * (row.position_radius[3] + row.params[0])).clamp(0.12, 1.0);
        let nearby = self.footprints.iter().rposition(|footprint| {
            let previous = footprint.row;
            let old_center = Vec4::from_array(previous.position_radius).truncate();
            let axis = Vec4::from_array(row.axis_half_height);
            let old_axis = Vec4::from_array(previous.axis_half_height);
            center.distance_squared(old_center) <= spacing * spacing
                && (axis.w - old_axis.w).abs() <= spacing
                && (axis.w + old_axis.w < spacing
                    || axis.truncate().dot(old_axis.truncate()).abs() > 0.85)
        });
        let footprint = if let Some(mut footprint) = nearby.and_then(|i| self.footprints.remove(i))
        {
            let anchor = footprint.row.position_radius;
            footprint.row = row;
            footprint.row.position_radius[..3].copy_from_slice(&anchor[..3]);
            footprint.last_contact = time;
            footprint
        } else {
            if self.footprints.len() == MAX_WORLD_INTERACTORS {
                self.footprints.pop_front();
            }
            Footprint {
                row,
                last_contact: time,
            }
        };
        self.footprints.push_back(footprint);
    }
}

/// Computes and draws visible grass in the stock 3D opaque pass.
#[derive(Default)]
pub struct FoliageFeature3d {
    query: Option<(WorldId, QueryState<FieldQuery>)>,
    heightfield_buffers: SharedHeightfieldBuffers,
    fields: Vec<ExtractedField>,
    uniforms: Vec<FoliageUniform>,
    pending: Vec<usize>,
    view_layers: HashMap<RenderViewId, RenderLayers>,
    elapsed: f64,
    footprints: FootprintTrail,
    upload_interactors: bool,
    stamp: Option<RenderPresentationStamp>,
    recording_stamp: Option<RenderPresentationStamp>,
    next_slot: usize,
    draws: Range<usize>,
    depth_draws: HashMap<RenderViewId, Range<usize>>,
    pipeline: Option<wgpu::RenderPipeline>,
    lighting: Option<wgpu::BindGroup>,
    gpu: Option<FoliageGpu>,
}

impl RenderFeature3d for FoliageFeature3d {
    fn shared_texture_inputs(&self) -> &'static [&'static str] {
        &[nara_render_3d::CLOUD_SHADOW_LABEL]
    }

    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        let stamp = frame.presentation_stamp();
        self.stamp = Some(stamp);
        self.depth_draws.clear();
        if stamp.submission_id.is_some() {
            self.begin_recording_submission();
        }
        self.elapsed = frame
            .captured_time()
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .map_or(0.0, |time| time.elapsed_seconds());
        self.fields.clear();
        self.heightfield_buffers.prune();
        if let Some(state) = &mut self.gpu {
            state.prune_bindings();
        }
        self.view_layers.clear();
        self.view_layers.extend(
            frame
                .views()
                .iter()
                .filter(|view| view.dimension() == ViewDimension::ThreeD)
                .map(|view| {
                    (
                        view.id,
                        world
                            .get::<RenderLayers>(view.camera_entity)
                            .copied()
                            .unwrap_or_default(),
                    )
                }),
        );
        if self.view_layers.is_empty() {
            return;
        }
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        if let Some((_, query)) = &self.query {
            self.fields.extend(query.iter_manual(world).filter_map(
                |(entity, field, transform, visibility)| {
                    if !field.enabled || !visibility.get() {
                        return None;
                    }
                    let world_from_local = transform.affine();
                    let determinant = world_from_local.matrix3.determinant();
                    if !world_from_local.is_finite()
                        || !determinant.is_finite()
                        || determinant == 0.0
                    {
                        return None;
                    }
                    let local_from_world = world_from_local.inverse();
                    local_from_world.is_finite().then(|| ExtractedField {
                        surface: Surface {
                            entity,
                            component: field.clone(),
                            world_from_local,
                            local_from_world,
                        },
                        layers: world
                            .get::<RenderLayers>(entity)
                            .copied()
                            .unwrap_or_default(),
                        terrain: world.get::<Terrain3d>(entity).map(TerrainClipmap::from),
                    })
                },
            ));
        }
        if !self.fields.is_empty() {
            self.footprints.extract(world, self.elapsed);
            self.upload_interactors = true;
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.view_layers.get(&view.id).is_some_and(|mask| {
            self.fields
                .iter()
                .any(|field| mask.intersects(field.layers))
        })
    }

    fn participates_in_depth_prepass(&self) -> bool {
        true
    }
    fn casts_shadows(&self) -> bool {
        true
    }
    fn needs_shadow_cascades(&self) -> bool {
        true
    }

    fn shadow_caster_bounds(&self, view: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        let Some(&mask) = self.view_layers.get(&view.id) else {
            return;
        };
        for field in self
            .fields
            .iter()
            .filter(|field| mask.intersects(field.layers))
        {
            let terrain = field
                .clipmap(mask)
                .map_or(&field.surface.component.heightfield, |clipmap| {
                    &clipmap.heightfield
                });
            let half = terrain.size() * 0.5;
            let (low, high) = terrain.height_range();
            if let Some(bounds) = Aabb3d::new(
                Vec3::new(-half.x, low, -half.y),
                Vec3::new(half.x, high, half.y),
            )
            .and_then(|bounds| bounds.transformed(field.surface.world_from_local))
            {
                let extent = Vec3::splat(192.0);
                if let Some(bounds) = Aabb3d::new(bounds.min() - extent, bounds.max() + extent) {
                    visit(bounds);
                }
            }
        }
    }

    fn prepare_depth_prepass(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_blades(view, gpu, false, false)?;
        self.depth_draws.insert(view.view.id, self.draws.clone());
        Ok(())
    }

    fn record_depth_prepass(
        &mut self,
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.record(view, pass)
    }

    fn prepare_shadow_caster(
        &mut self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.prepare_blades(&shadow_view(cascade), gpu, false, true)
    }

    fn record_shadow_caster(
        &mut self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.record(&cascade.camera, pass)
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let Some(draws) = self.depth_draws.remove(&view.view.id) else {
            return self.prepare_blades(view, gpu, true, false);
        };
        self.draws = draws;
        self.prepare_pipeline(view, gpu, true, false)
    }

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let (Some(pipeline), Some(state)) = (&self.pipeline, &self.gpu) {
            pass.set_pipeline(pipeline);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            state.draw(pass, self.draws.clone());
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.stamp = None;
        self.recording_stamp = None;
        self.next_slot = 0;
        self.draws = 0..0;
        self.depth_draws.clear();
        self.pipeline = None;
        self.gpu = None;
        self.lighting = None;
        self.upload_interactors = true;
    }
}

impl FoliageFeature3d {
    pub(crate) fn with_heightfield_buffers(heightfield_buffers: SharedHeightfieldBuffers) -> Self {
        Self {
            heightfield_buffers,
            ..Self::default()
        }
    }

    // Recording ages the slots once for the whole submission, including when all fields
    // are disabled. Planning snapshots do not have a submission ID.
    fn begin_recording_submission(&mut self) {
        let same_submission = match self.stamp.and_then(|stamp| stamp.submission_id) {
            Some(id) => self.recording_stamp.and_then(|stamp| stamp.submission_id) == Some(id),
            None => self.recording_stamp == self.stamp,
        };
        if !same_submission {
            self.recording_stamp = self.stamp;
            self.next_slot = 0;
            if let Some(state) = &mut self.gpu {
                state.begin_submission();
            }
        }
    }

    fn prepare_blades(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        color: bool,
        shadow: bool,
    ) -> Result<(), WgpuRenderError> {
        self.begin_recording_submission();
        self.pipeline = None;
        self.lighting = None;
        self.draws = self.next_slot..self.next_slot;
        let Some(&mask) = self.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        self.uniforms.clear();
        self.pending.clear();
        let device_capacity = FoliageGpu::blade_limit(gpu.device());
        for (index, field) in self.fields.iter().enumerate() {
            if !mask.intersects(field.layers) {
                continue;
            }
            if let Some(uniform) = FoliageUniform::new(
                &field.surface,
                field.clipmap(mask),
                view,
                self.elapsed,
                device_capacity,
                self.footprints.rows.len() as u32,
            ) {
                self.uniforms.push(uniform);
                self.pending.push(index);
            }
        }
        if self.uniforms.is_empty() {
            return Ok(());
        }
        let upload = gpu.upload_buffer(
            "nara_foliage3d_uniforms",
            wgpu::BufferUsages::COPY_SRC,
            bytemuck::cast_slice(&self.uniforms),
        )?;
        let state = self.gpu.get_or_insert_with(|| {
            FoliageGpu::new(gpu.gpu_context(), self.heightfield_buffers.clone())
        });
        if std::mem::take(&mut self.upload_interactors) {
            state.upload_interactors(gpu, &self.footprints.rows)?;
        }
        for (ordinal, (&index, uniform)) in self.pending.iter().zip(&self.uniforms).enumerate() {
            let field = &self.fields[index];
            let splats = &field.surface.component.heightfield;
            let heights = field
                .clipmap(mask)
                .map_or(splats, |terrain| &terrain.heightfield);
            state.prepare_draw(
                gpu,
                self.next_slot,
                [heights, splats],
                uniform,
                (&upload, (ordinal * size_of::<FoliageUniform>()) as u64),
            )?;
            self.next_slot += 1;
        }
        self.draws.end = self.next_slot;
        self.prepare_pipeline(view, gpu, color, shadow)
    }

    fn prepare_pipeline(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        color: bool,
        shadow: bool,
    ) -> Result<(), WgpuRenderError> {
        self.pipeline = None;
        self.lighting = None;
        if self.draws.is_empty() {
            return Ok(());
        }
        let state = self
            .gpu
            .as_mut()
            .expect("prepared foliage has resident blades");
        state.prepare_motion(gpu.device(), &view.wind);
        self.pipeline = Some(state.pipeline(gpu.device(), view, color, shadow));
        if color {
            self.lighting = Some(state.lighting.prepare(gpu, view)?);
        }
        gpu.record_draw_calls(self.draws.len());
        Ok(())
    }
}
