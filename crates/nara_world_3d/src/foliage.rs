//! GPU-cullable single-blade grass anchored to a heightfield's source triangles.

mod gpu;

use std::{collections::HashMap, ops::Range, sync::Arc};

use nara_app::VirtualTime;
use nara_core::{Color, Vec2};
use nara_ecs::{
    Component, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_3d::{RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dView};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderViewId, ViewDimension, gpu::WgpuRenderError,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility, Transform3d};

use crate::{Heightfield3dAsset, gpu::Surface};
use gpu::{FoliageGpu, FoliageUniform};

/// Grass covering a heightfield. Place this on the terrain entity or use its world transform.
/// Spacing and blade sizes are in world units. This component honors inherited visibility and
/// the entity's optional [`RenderLayers`].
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
    pub wind_direction: Vec2,
    pub wind_strength: f32,
    pub wind_speed: f32,
    pub wind_gust_scale: f32,
    pub seed: u32,
    pub enabled: bool,
}

impl FoliageField3d {
    pub fn new(heightfield: Arc<Heightfield3dAsset>) -> Self {
        Self {
            heightfield,
            max_blades: 262_144,
            view_distance: 85.0,
            lod_distance: 35.0,
            spacing: 0.30,
            blade_width: 0.07,
            blade_height_min: 0.38,
            blade_height_max: 0.85,
            min_elevation: 0.35,
            max_slope_cos: 0.78,
            splat_channel: None,
            splat_threshold: 0.25,
            root_color: Color::rgb(0.037, 0.105, 0.022),
            tip_color: Color::rgb(0.15, 0.38, 0.062),
            dry_tip_color: Color::rgb(0.47, 0.40, 0.115),
            subsurface_color: Color::rgb(0.34, 0.45, 0.085),
            wind_direction: Vec2::new(0.85, 0.52).normalize(),
            wind_strength: 0.30,
            wind_speed: 1.8,
            wind_gust_scale: 0.42,
            seed: 0,
            enabled: true,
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
            && self.wind_direction == other.wind_direction
            && self.wind_strength == other.wind_strength
            && self.wind_speed == other.wind_speed
            && self.wind_gust_scale == other.wind_gust_scale
            && self.seed == other.seed
            && self.enabled == other.enabled
    }
}

type FieldQuery = (
    &'static FoliageField3d,
    &'static GlobalTransform3d,
    &'static InheritedVisibility,
    Option<&'static RenderLayers>,
);

/// Computes and draws visible grass in the stock 3D opaque pass.
#[derive(Default)]
pub struct FoliageFeature3d {
    query: Option<(WorldId, QueryState<FieldQuery>)>,
    fields: Vec<(Surface<FoliageField3d>, RenderLayers)>,
    view_layers: HashMap<RenderViewId, RenderLayers>,
    elapsed: f64,
    stamp: Option<RenderPresentationStamp>,
    next_slot: usize,
    draws: Range<usize>,
    pipeline: Option<wgpu::RenderPipeline>,
    gpu: Option<FoliageGpu>,
}

impl RenderFeature3d for FoliageFeature3d {
    fn extract(&mut self, world: &World, frame: &RenderFramePacket) {
        // Extraction runs per destination. Queue writes precede all commands in the submission,
        // so even across destinations each queued draw needs a different uniform/indirect slot.
        let stamp = frame.presentation_stamp();
        let same_submission = match stamp.submission_id {
            Some(id) => self.stamp.and_then(|previous| previous.submission_id) == Some(id),
            None => self.stamp == Some(stamp),
        };
        if !same_submission {
            self.next_slot = 0;
        }
        self.stamp = Some(stamp);
        self.elapsed = frame
            .captured_time()
            .map(|time| time.virtual_time())
            .or_else(|| world.get_resource::<VirtualTime>().copied())
            .map_or(0.0, |time| time.elapsed_seconds());
        self.fields.clear();
        if let Some(state) = &mut self.gpu {
            state.prune_heightfields();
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
                |(field, transform, visibility, layers)| {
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
                    local_from_world.is_finite().then(|| {
                        (
                            Surface {
                                component: field.clone(),
                                world_from_local,
                                local_from_world,
                            },
                            layers.copied().unwrap_or_default(),
                        )
                    })
                },
            ));
        }
    }

    fn prepare(
        &mut self,
        view: &RenderFeature3dView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.pipeline = None;
        self.draws = self.next_slot..self.next_slot;
        let Some(&mask) = self.view_layers.get(&view.view.id) else {
            return Ok(());
        };
        for (field, layers) in &self.fields {
            if !mask.intersects(*layers) {
                continue;
            }
            let Some(uniform) = FoliageUniform::new(field, view, self.elapsed) else {
                continue;
            };
            let state = self
                .gpu
                .get_or_insert_with(|| FoliageGpu::new(gpu.device()));
            state.prepare_draw(gpu, self.next_slot, &field.component, &uniform)?;
            self.next_slot += 1;
        }
        self.draws.end = self.next_slot;
        if !self.draws.is_empty()
            && let Some(state) = &mut self.gpu
        {
            self.pipeline = Some(state.pipeline(gpu.device(), view));
            gpu.record_draw_calls(self.draws.len());
        }
        Ok(())
    }

    fn record(
        &mut self,
        _: &RenderFeature3dView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let (Some(pipeline), Some(state)) = (&self.pipeline, &self.gpu) {
            pass.set_pipeline(pipeline);
            state.draw(pass, self.draws.clone());
        }
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.stamp = None;
        self.next_slot = 0;
        self.draws = 0..0;
        self.pipeline = None;
        self.gpu = None;
    }
}
