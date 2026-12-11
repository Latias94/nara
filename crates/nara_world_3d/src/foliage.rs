//! GPU-cullable single-blade grass anchored to terrain or a standalone heightfield.

mod gpu;
mod interactions;

use std::{collections::HashMap, ops::Range, sync::Arc};

use nara_app::VirtualTime;
use nara_core::{Aabb3d, Color, Vec2, Vec3};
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
    clipmap::{effective_ring_count, ring_resolution},
    gpu::{Surface, shadow_view},
    heightfield::SharedHeightfieldBuffers,
};
use gpu::{FoliageGpu, FoliageUniform};
use interactions::FootprintTrail;

/// Grass covering a heightfield. Place this on the terrain entity or use its world transform.
/// Spacing and blade sizes are in world units. This component honors inherited visibility and
/// the entity's optional [`RenderLayers`]. An explicitly linked or colocated [`Terrain3d`]
/// supplies the rendered surface in views that draw it. This field still supplies the splat mask.
#[derive(Clone, Debug, Component)]
#[require(Transform3d)]
pub struct FoliageField3d {
    pub heightfield: Arc<Heightfield3dAsset>,
    /// A separate terrain entity. A visible, valid terrain also supplies the field's transform.
    pub terrain: Option<Entity>,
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

    #[must_use]
    pub const fn with_terrain(mut self, terrain: Entity) -> Self {
        self.terrain = Some(terrain);
        self
    }

    pub(crate) fn from_source(
        heightfield: Arc<Heightfield3dAsset>,
        source: &FoliageField3dSource,
    ) -> Self {
        Self {
            heightfield,
            terrain: None,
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
            && self.terrain == other.terrain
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
type TerrainQuery = (
    &'static Terrain3d,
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

/// Computes and draws visible grass in the stock 3D opaque pass.
#[derive(Default)]
pub struct FoliageFeature3d {
    query: Option<(WorldId, QueryState<FieldQuery>)>,
    terrains: Option<(WorldId, QueryState<TerrainQuery>)>,
    heightfield_buffers: SharedHeightfieldBuffers,
    fields: Vec<ExtractedField>,
    uniforms: Vec<FoliageUniform>,
    upload_bytes: Vec<u8>,
    pending: Vec<usize>,
    views: HashMap<RenderViewId, RenderLayers>,
    elapsed: f64,
    footprints: FootprintTrail,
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
        self.draws = 0..0;
        self.depth_draws.clear();
        self.pipeline = None;
        self.lighting = None;
        if stamp.submission_id.is_some() {
            self.begin_recording_submission();
        }
        let time = frame
            .captured_time()
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .unwrap_or_default();
        self.elapsed = time.elapsed_seconds();
        self.fields.clear();
        self.heightfield_buffers.prune();
        if let Some(state) = &mut self.gpu {
            state.prune_bindings();
        }
        self.views.clear();
        self.views.extend(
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
        if self.views.is_empty() {
            return;
        }
        match &mut self.query {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        match &mut self.terrains {
            Some((id, query)) if *id == world.id() => query.update_archetypes(world),
            slot => *slot = QueryState::try_new(world).map(|query| (world.id(), query)),
        }
        if let Some((_, query)) = &self.query {
            self.fields.extend(query.iter_manual(world).filter_map(
                |(entity, field, transform, visibility)| {
                    if !field.enabled || !visibility.get() {
                        return None;
                    }
                    let terrain = self.terrains.as_ref().and_then(|(_, query)| {
                        let (terrain, pose, visibility) = query
                            .get_manual(world, field.terrain.unwrap_or(entity))
                            .ok()?;
                        visibility.get().then_some((terrain, pose))
                    });
                    let world_from_local = terrain
                        .map_or(transform, |(_, terrain_pose)| terrain_pose)
                        .affine();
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
                        terrain: terrain.map(|(terrain, _)| TerrainClipmap::from(terrain)),
                    })
                },
            ));
        }
        if !self.fields.is_empty() {
            self.footprints.extract(world, time);
        }
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.views.get(&view.id).is_some_and(|&mask| {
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

    fn needs_directional_light_cookies(&self) -> bool {
        true
    }

    fn shadow_caster_bounds(&self, view: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        let Some(&mask) = self.views.get(&view.id) else {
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
        self.record_blades(pass, cascade.camera.view.id, true);
        Ok(())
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
        view: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.record_blades(pass, view.view.id, false);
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
    }
}

impl FoliageFeature3d {
    pub(crate) fn with_heightfield_buffers(heightfield_buffers: SharedHeightfieldBuffers) -> Self {
        Self {
            heightfield_buffers,
            ..Self::default()
        }
    }

    // Count each submission once, including when there are no fields or 3D views.
    // Planning snapshots do not have a submission ID.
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
        let Some(&mask) = self.views.get(&view.view.id) else {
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
            ) {
                self.uniforms.push(uniform);
                self.pending.push(index);
            }
        }
        if self.uniforms.is_empty() {
            return Ok(());
        }
        let margin = self
            .uniforms
            .iter()
            .map(FoliageUniform::interactor_margin)
            .fold(0.0, f32::max);
        let selection = self.footprints.select(
            view.view,
            mask,
            shadow.then_some((view.raster_relative_world_to_clip, view.raster_origin())),
            margin,
        );
        for uniform in &mut self.uniforms {
            uniform.set_interactor_count(selection.rows().len() as u32);
        }
        let uniforms = bytemuck::cast_slice(&self.uniforms);
        let rows = bytemuck::cast_slice(selection.rows());
        let offset = uniforms.len();
        let end = offset + rows.len();
        let interactor_range = (!rows.is_empty()).then_some(offset as u64..end as u64);
        // Keep each slab's capacity stable as contacts move between frusta.
        self.upload_bytes.clear();
        self.upload_bytes.extend_from_slice(uniforms);
        self.upload_bytes.extend_from_slice(rows);
        self.upload_bytes.resize(
            offset + MAX_WORLD_INTERACTORS * size_of::<GpuWorldInteractor3d>(),
            0,
        );
        let upload = gpu.upload_buffer(
            "nara_foliage3d_uniforms",
            wgpu::BufferUsages::COPY_SRC,
            &self.upload_bytes,
        )?;
        let state = self.gpu.get_or_insert_with(|| {
            FoliageGpu::new(gpu.gpu_context(), self.heightfield_buffers.clone())
        });
        state.prepare_motion(
            gpu,
            view,
            shadow,
            interactor_range.map(|range| (&upload, range)),
        );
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
        self.pipeline = Some(state.pipeline(gpu.device(), view, color, shadow));
        if color {
            self.lighting = Some(state.lighting.prepare(gpu, view)?);
        }
        gpu.record_draw_calls(self.draws.len());
        Ok(())
    }

    fn record_blades(&self, pass: &mut wgpu::RenderPass<'_>, view: RenderViewId, shadow: bool) {
        if let (Some(pipeline), Some(state)) = (&self.pipeline, &self.gpu) {
            pass.set_pipeline(pipeline);
            if let Some(lighting) = &self.lighting {
                pass.set_bind_group(1, lighting, &[]);
            }
            state.draw(pass, view, shadow, self.draws.clone());
        }
    }
}
