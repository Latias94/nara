use crate::gpu::{GpuResult, Required};
use nara_asset::{
    BlendMode, Handle,
    image::{ImageContentHash, MipmapFilterMode},
};
use nara_core::{Aabb3d, Mat4, Vec3};
use nara_pbr_shader::PsoAlphaMode;
use nara_render_core::gpu::{
    ImageMipDemand,
    mesh_asset::{MeshPool, index_ranges},
};
use std::{
    cell::OnceCell,
    collections::{HashMap, HashSet},
    ops::Range,
};

use nara_ecs::Entity;
use nara_render_core::{
    ExtractedView, RenderFramePacket, RenderImage2d, RenderTarget, RenderViewId,
    gpu::WgpuRenderError,
};

use nara_scene::spatial::Frustum;

use crate::{CameraShading3d, FeatureFlags, RenderFeature3d, ShaderMaterial3d};

use super::{
    gpu_driven::CullLimits,
    instances::{Draw, Material},
    local_shadows::LocalShadows,
    pipeline::{FrameMaterial, MeshPipeline},
    scene::{Scene, ViewGeometry, ViewVisibility},
    shadows::{CascadeProjection, Cascades},
};

mod mip_demand;
mod transmission;
mod view;
#[cfg(test)]
use mip_demand::projected_screen_extent_px;
use mip_demand::record_draw_mip_demands;
pub(super) use transmission::{FootprintGrid, TransmissionScratch, refraction_footprint};
pub(super) use view::{RelativeViewCull, ShadowPlan, ViewBatches};
use view::{ShadowDemand, relative_bounds};
mod scratch;
pub(super) use scratch::{BatchScratch, IndirectOrder};
pub(super) fn draws_mtoon_outlines(shading: CameraShading3d) -> bool {
    !matches!(
        shading,
        CameraShading3d::Wireframe | CameraShading3d::AmbientOcclusion
    )
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum DrawLayer {
    Opaque,
    SceneColorOpaque,
    TransmissionOpaque,
    TransparentWithZWrite,
    Transparent,
    Oit,
}

impl DrawLayer {
    pub(super) fn new(alpha: PsoAlphaMode, scene_color: bool, wireframe: bool) -> Self {
        Self::for_material(alpha, scene_color, false, wireframe)
    }

    pub(super) fn for_material(
        alpha: PsoAlphaMode,
        scene_color: bool,
        transparent_with_z_write: bool,
        wireframe: bool,
    ) -> Self {
        match alpha {
            PsoAlphaMode::Blend(_) if transparent_with_z_write && !wireframe => {
                Self::TransparentWithZWrite
            }
            PsoAlphaMode::Blend(_) => Self::Transparent,
            _ if scene_color && !wireframe => Self::SceneColorOpaque,
            _ => Self::Opaque,
        }
    }

    fn for_view(
        material: &Material,
        draw: &Draw,
        shading: CameraShading3d,
        mode: crate::TransparencyMode,
    ) -> Self {
        let wireframe = shading == CameraShading3d::Wireframe;
        if !wireframe && material.transparent_with_z_write() {
            return Self::TransparentWithZWrite;
        }
        let layer = Self::new(material.alpha, draw.route.scene_color, wireframe);
        if mode == crate::TransparencyMode::WeightedBlendedOit
            && !wireframe
            && !draw.route.scene_color
            && material.custom.is_none()
            && material.render_queue_offset() == 0
            && matches!(
                material.alpha,
                PsoAlphaMode::Blend(BlendMode::Straight | BlendMode::Premultiplied)
            )
        {
            return Self::Oit;
        }
        if layer == Self::SceneColorOpaque
            && draw.route.stock_transmission
            && shading == CameraShading3d::Lit
        {
            Self::TransmissionOpaque
        } else {
            layer
        }
    }
}

pub(super) struct CullAdmission<'a> {
    pub(super) limits: CullLimits,
    pub(super) pool: &'a mut MeshPool,
    pub(super) frame: u64,
}

struct ViewInput<'a, 'pool> {
    target: RenderTarget,
    view: &'a ExtractedView,
    camera: ViewGeometry,
    cull: RelativeViewCull,
    min_screen_pixels: f32,
    visibility: &'a ViewVisibility,
    culling: Option<&'a mut CullAdmission<'pool>>,
    samples: &'a mut Vec<MaterialSample>,
    sample_shadows: bool,
    stock_shadows: bool,
    shadow_samples: &'a mut Vec<usize>,
}

pub(super) use nara_render_data_3d::meshlet::too_small_projected;

#[derive(Default)]
pub(super) struct ViewDraws {
    #[cfg(test)]
    pub(super) rebatch_views: usize,
    views: HashMap<RenderViewId, usize>,
    batches: Vec<ViewBatches>,
    scratch: BatchScratch,
    cpu_visibility: nara_render_data_3d::VisibilityScratch3d,
    pub(super) instances: Vec<u32>,
    capacity_error: Option<&'static str>,
    shared_atlas: OnceCell<Option<RenderViewId>>,
    pub(super) inspected_image_reads: Option<HashSet<Handle<RenderImage2d>>>,
    pub(super) shadow_image_reads_changed: bool,
    pub(super) stock_shadows: bool,
    pub(super) mip_demands: HashMap<ImageContentHash, ImageMipDemand>,
}

impl ViewDraws {
    pub(super) fn prepare(
        &mut self,
        scene: &Scene,
        frame: &RenderFramePacket,
        culling: Option<CullAdmission<'_>>,
        min_screen_pixels: f32,
    ) {
        nara_app::profile_scope!("nara.render3d.batch_build");
        #[cfg(test)]
        {
            self.rebatch_views = 0;
        }
        self.views.clear();
        self.shared_atlas.take();
        self.instances.clear();
        self.mip_demands.clear();
        self.inspected_image_reads = None;
        self.shadow_image_reads_changed = false;
        self.capacity_error = self.capture(scene, frame, culling, min_screen_pixels).err();
    }

    fn capture(
        &mut self,
        scene: &Scene,
        frame: &RenderFramePacket,
        mut culling: Option<CullAdmission<'_>>,
        min_screen_pixels: f32,
    ) -> Result<(), &'static str> {
        if let Some(error) = scene.instances.capacity_error {
            return Err(error);
        }
        for (index, view) in frame.views().iter().enumerate() {
            let Some(camera) = view.mapping_3d().and_then(ViewGeometry::new) else {
                continue;
            };
            let settings = scene.views.get(&view.id);
            let jitter = settings.and_then(super::scene::ViewSettings::effective_jitter);
            let Some(cull) = RelativeViewCull::new(
                camera,
                view.viewport,
                settings.and_then(|s| s.camera_position),
                jitter,
            ) else {
                continue;
            };
            // External visibility, effects and shadow APIs still accept world-space geometry.
            let clip = nara_render_data_3d::view_geometry::rebase_projection(
                cull.visibility_clip,
                -cull.origin,
            );
            let Some(frustum) = Frustum::from_clip_matrix(clip) else {
                continue;
            };
            let slot = self.views.len();
            let effective = scene.effective_shading(view.id);
            let shading = effective.raster();
            if self.batches.len() == slot {
                self.batches
                    .try_reserve(1)
                    .map_err(|_| "3D view draw lists")?;
                self.batches.push(ViewBatches {
                    effect_lighting: false,
                    camera,
                    view_reflected: super::pipeline::view_reflected(camera.mapping),
                    frustum,
                    cull,
                    shading,
                    debug: effective.debug,
                    visibility: ViewVisibility::default(),
                    batches: Vec::new(),
                    materials: Vec::new(),
                    lod_history: Default::default(),
                    lod_limits: HashMap::new(),
                    replacements: HashSet::new(),
                    shadow_materials: Vec::new(),
                    outline_materials: HashMap::new(),
                    xray_materials: HashMap::new(),
                    bloom_mask_materials: HashMap::new(),
                    viewport: view.viewport,
                    min_screen_pixels,
                    outlines: Vec::new(),
                    mtoon_outlines: Vec::new(),
                    xray_silhouettes: Vec::new(),
                    bloom_masks: Vec::new(),
                    scene_color_opaque: 0,
                    transmission_opaque: 0,
                    transparent_z_write: 0,
                    transparent: 0,
                    post_oit_transparent: 0,
                    oit: 0,
                    indirect_arguments: 0,
                    uses_scene_color: false,
                    stock_transmission: false,
                    has_pbr: false,
                    decals: Default::default(),
                    lit_decal_receiver: false,
                    has_visible_pbr: false,
                    has_unlit: false,
                    shadows: Default::default(),
                    shadow_casters: false,
                    projection: None,
                    has_decal_exclusions: false,
                });
            }
            let batches = &mut self.batches[slot];
            batches.camera = camera;
            batches.view_reflected = super::pipeline::view_reflected(camera.mapping);
            batches.viewport = view.viewport;
            batches.min_screen_pixels = min_screen_pixels;
            batches.lod_limits.clear();
            batches.replacements.clear();
            batches.frustum = frustum;
            batches.cull = cull;
            batches.debug = effective.debug;
            batches.shading = shading;
            batches.visibility = settings
                .map(|view| view.visibility.clone())
                .unwrap_or_default();
            batches.effect_lighting = false;
            batches.shadows = ShadowPlan::default();
            let lighting = scene.lighting(batches.visibility.layers);
            let policy = settings.map(|s| s.shadows).unwrap_or_default();
            batches.projection = lighting
                .sun_shadow()
                .filter(|_| policy != crate::CameraShadows3d::Disabled)
                .and_then(|_| CascadeProjection::new(camera, scene.shadow_config));
            let inputs = ViewInput {
                stock_shadows: self.stock_shadows,
                sample_shadows: batches.projection.is_some()
                    || (effective.debug == crate::RenderDebugView3d::None
                        && policy.local_enabled()
                        && !lighting.local_shadow_candidates().is_empty()),
                target: frame.target().logical_id(),
                view,
                camera,
                cull,
                min_screen_pixels,
                visibility: &batches.visibility,
                culling: culling.as_mut(),
                samples: &mut batches.materials,
                shadow_samples: &mut batches.shadow_materials,
            };
            // Select a monomorphized filter once per view. The stock draw loop has
            // no additional per-instance branch or component lookup.
            (batches.shadow_casters, batches.has_decal_exclusions) =
                if scene.cpu_visibility.is_empty() {
                    self.scratch.append_view(
                        scene,
                        inputs,
                        shading,
                        |_, _| true,
                        &mut self.instances,
                        &mut batches.batches,
                    )?
                } else {
                    let cpu = scene
                        .cpu_visibility
                        .prepare_for_view(
                            nara_render_data_3d::MeshletView {
                                clip: camera.mapping.world_to_clip_matrix(),
                                eye: cull.origin,
                                frustum,
                                viewport: [
                                    view.viewport.physical_width as f32,
                                    view.viewport.physical_height as f32,
                                ],
                                min_pixels: min_screen_pixels,
                            },
                            clip,
                            settings.is_some_and(|s| s.portals),
                            &mut self.cpu_visibility,
                            |id, layers| {
                                batches.visibility.sees(id, layers)
                                    && !scene.instances.is_cutaway_active(view.id, id)
                            },
                        )
                        .expect("nonempty visibility scene");
                    self.scratch.append_view(
                        scene,
                        inputs,
                        shading,
                        |draw, material| {
                            let Some(bounds) = draw.world_bounds(&cull, camera.forward) else {
                                return true;
                            };
                            if scene.has_xrays
                                && shading != CameraShading3d::Wireframe
                                && material.alpha.blend().is_none()
                                && scene.xray_entity(draw.entity)
                            {
                                // Keep occluded X-Ray units past software depth culling while
                                // still honoring portal rooms, frustum, layers, and exclusions.
                                return cpu.is_room_visible(draw.entity, &bounds);
                            }
                            if !cpu.is_visible(draw.entity, &bounds) {
                                return false;
                            }
                            // Only rigid, single-mesh draws without vertex extrusion can use
                            // bind-pose cluster bounds and backface cones.
                            material.custom.is_some()
                                || material.has_mtoon_outline()
                                || draw.lod_group
                                || draw.multi.is_some()
                                || cpu.mesh_visible(
                                    draw.entity,
                                    &draw.mesh.0,
                                    draw.transform,
                                    !draw.double_sided && shading != CameraShading3d::Wireframe,
                                )
                        },
                        &mut self.instances,
                        &mut batches.batches,
                    )?
                };
            let outline = scene.has_outlines
                && index >= scene.first_outline_view
                && settings.is_none_or(|view| view.outline.is_active());
            batches.finish_layers(scene, &self.instances, outline)?;
            batches.uses_scene_color = false;
            batches.stock_transmission = false;
            batches.has_pbr = false;
            batches.has_unlit = false;
            batches.has_visible_pbr = false;
            // Density is a property of the cell, even on terrain and excluded receivers.
            batches.lit_decal_receiver =
                effective.debug == crate::RenderDebugView3d::ClusterDensity;
            batches.decals.get_mut().reset();
            // Extraction precedes raster admission. A temporal request needs 2D texels
            // at every render scale (R * exp2(-bias) = 2D).
            let demand = if frame
                .view_override::<nara_render_core::gpu::UpscalerRequest>(view.id)
                .is_some()
            {
                2.0
            } else {
                1.0
            };
            let viewport_size = [
                view.viewport.physical_width as f32 * demand,
                view.viewport.physical_height as f32 * demand,
            ];

            for &(index, _, _, indirect, in_frustum, count) in &self.scratch.visible {
                let draw = &scene.instances.draws[index];
                let route = draw.route;
                let transmission = route.stock_transmission && shading == CameraShading3d::Lit;
                batches.uses_scene_color |= route.scene_color && !transmission;
                batches.stock_transmission |= transmission;
                batches.has_unlit |= route.unlit;
                batches.has_pbr |= route.pbr;
                batches.has_visible_pbr |= route.pbr && in_frustum;
                let dense_bounds = (count > 1)
                    .then(|| scene.instances.dense_bounds(draw))
                    .flatten();
                // GPU-driven indirect draws skip CPU frustum tests in `BatchScratch` (`in_frustum`
                // stays `false`), so check frustum visibility explicitly before emitting mip demands.
                let mip_visible = in_frustum
                    || (indirect
                        && dense_bounds.map_or_else(
                            || {
                                draw.effective_bounds(&cull, camera.forward)
                                    .is_none_or(|bounds| cull.frustum.intersects_aabb(bounds))
                            },
                            |all| {
                                all.iter().any(|bounds| {
                                    mip_demand::dense_instance_bounds(
                                        bounds,
                                        &cull,
                                        camera.forward,
                                        draw.route.screen_outline_width,
                                    )
                                    .is_none_or(|aabb| cull.frustum.intersects_aabb(aabb))
                                })
                            },
                        ));
                if effective.debug != crate::RenderDebugView3d::None {
                    batches.has_visible_pbr |= mip_visible && route.pbr;
                }
                batches.lit_decal_receiver |= mip_visible && route.pbr && !draw.no_decal_receiver;
                if mip_visible {
                    if draw.multi.is_some() {
                        for level in scene
                            .instances
                            .multi_lods(draw.entity)
                            .filter(|level| level.material_id().is_some())
                        {
                            let lod = level.draw(draw);
                            batches.has_pbr |= lod.route.pbr;
                            batches.has_visible_pbr |= lod.route.pbr;
                            batches.lit_decal_receiver |= lod.route.pbr && !draw.no_decal_receiver;
                            batches.has_unlit |= lod.route.unlit;
                            let (margin, width, _) = scene.instances.multi_lod_params(draw.entity);
                            let earliest = level.transition[0] - margin - width * 0.5;
                            record_draw_mip_demands(
                                &lod,
                                dense_bounds,
                                &cull,
                                scene.instances.materials.get(lod.material),
                                camera.forward,
                                (viewport_size, earliest),
                                &mut self.mip_demands,
                            );
                        }
                    }
                    record_draw_mip_demands(
                        draw,
                        dense_bounds,
                        &cull,
                        scene.instances.materials.get(draw.material),
                        camera.forward,
                        (viewport_size, 0.),
                        &mut self.mip_demands,
                    );
                }
            }
            self.views
                .try_reserve(1)
                .map_err(|_| "3D view draw lists")?;
            self.views.insert(view.id, slot);
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn plan_shadows(
        &mut self,
        scene: &Scene,
        views: &[ExtractedView],
        stages: [&[Box<dyn RenderFeature3d>]; 4],
        limit: u32,
        publish: impl Fn(&ExtractedView) -> bool,
    ) -> bool {
        self.plan_shadows_with_static_cache(scene, views, stages, limit, publish, |_| (None, None))
    }

    pub(super) fn update_effect_lighting(
        &mut self,
        frame: &RenderFramePacket,
        needs_lighting: impl Fn(&ExtractedView) -> bool,
    ) -> bool {
        let mut changed = false;
        for view in frame.views() {
            if let Some(&slot) = self.views.get(&view.id) {
                // Extraction uses the resolved destination even for primary-window aliases
                // and window packets adapted to an offscreen image.
                let target = frame.target().logical_id();
                let demand = if view.target == target {
                    needs_lighting(view)
                } else {
                    needs_lighting(&ExtractedView { target, ..*view })
                };
                let batch = &mut self.batches[slot];
                changed |= batch.effect_lighting != demand;
                batch.effect_lighting = demand;
            }
        }
        changed
    }

    pub(super) fn plan_shadows_with_static_cache(
        &mut self,
        scene: &Scene,
        views: &[ExtractedView],
        stages: [&[Box<dyn RenderFeature3d>]; 4],
        limit: u32,
        publish: impl Fn(&ExtractedView) -> bool,
        static_hint: impl Fn(&ExtractedView) -> (Option<super::shadows::StaticPlanHint>, Option<u64>),
    ) -> bool {
        use crate::FeatureFlags as F;
        // A shared export is one physical texture. Use the smallest enabled ceiling
        // for participating cameras, leaving disabled and private views untouched.
        let resolution_for = |view: &ExtractedView| {
            scene
                .views
                .get(&view.id)
                .map(|s| s.shadows)
                .unwrap_or_default()
                .cascade_resolution(scene.shadow_config.cascade_resolution, limit)
        };
        let shared_side = views
            .iter()
            .filter(|view| self.views.contains_key(&view.id) && publish(view))
            .map(resolution_for)
            .filter(|&side| side >= crate::ShadowConfig3d::MIN_CASCADE_RESOLUTION)
            .min()
            .unwrap_or_default();
        let mut changed = false;
        for view in views {
            let Some(&slot) = self.views.get(&view.id) else {
                continue;
            };
            let b = &mut self.batches[slot];
            let policy = scene
                .views
                .get(&view.id)
                .map(|s| s.shadows)
                .unwrap_or_default();
            let export = publish(view);
            let requested = resolution_for(view);
            let resolution = if export && requested >= crate::ShadowConfig3d::MIN_CASCADE_RESOLUTION
            {
                shared_side
            } else {
                requested
            };
            let projection = b
                .projection
                .as_ref()
                .filter(|_| resolution >= crate::ShadowConfig3d::MIN_CASCADE_RESOLUTION);
            let mut demand = ShadowDemand {
                resolution,
                local_enabled: policy.local_enabled(),
                publish: export,
                ..Default::default()
            };
            if b.effect_lighting {
                demand.flags |= F::SCENE_LIGHTING;
            }
            for feature in stages.into_iter().flatten() {
                let mut f = feature.descriptor().flags;
                f.set(
                    F::SCENE_LIGHTING,
                    feature.needs_scene_lighting_for_view(view),
                );
                if !f.affects_shadow_plan() || !feature.is_active_for_view(view) {
                    continue;
                }
                if projection.is_some() && f.contains(F::CAST_SHADOWS) {
                    feature.shadow_caster_bounds(view, &mut |a| demand.bounds.push(a));
                }
                if f.contains(F::REQUIRE_SHADOW_CASCADES) {
                    demand.conditional |= f;
                } else {
                    demand.flags |= f;
                }
            }
            if b.shadows.demand.as_ref() == Some(&demand) {
                continue;
            }
            let mut flags = demand.flags;
            let requested = flags | demand.conditional;
            let eye = b.cull.origin;
            let casts = requested.contains(F::CAST_SHADOWS);
            // Terrain requests both lighting and CSM for its normal color pass. Density
            // and LOD need neither a private shadow map nor the corresponding draws.
            let mode = b.effective_shading();
            let feature_shadows = casts
                || requested.intersects(
                    F::SCENE_LIGHTING | F::SHADOW_CASCADES | F::REQUIRE_SHADOW_CASCADES,
                );
            let want = demand.publish
                || (mode.uses_shadow_cascades() && b.mesh_needs_lighting())
                || (feature_shadows
                    && (mode.debug == crate::RenderDebugView3d::None
                        || mode.uses_shadow_cascades()));
            let mut raw_lighting_cut = None;
            let cascades = projection
                .filter(|_| want && (casts || b.shadow_casters))
                .and_then(|projection| {
                    let (hint, lighting_cut) = static_hint(view);
                    raw_lighting_cut = lighting_cut;
                    let hint = scene
                        .shadow_config
                        .static_cascade_cache
                        .then_some(hint)
                        .flatten();
                    Cascades::new_with_cache(
                        scene,
                        (b.camera, scene.camera_origin(view.id)),
                        projection,
                        &b.visibility,
                        resolution,
                        &demand.bounds,
                        hint.as_ref(),
                    )
                });
            if cascades.is_some() {
                flags |= demand.conditional;
            } else if demand.conditional.contains(F::REQUIRE_SHADOW_CASCADES) {
                static WARN: std::sync::Once = std::sync::Once::new();
                WARN.call_once(|| {
                    nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
                        severity: nara_core::DiagnosticSeverity::Warning,
                        code: Some("missing_shadow_cascades".into()),
                        message: format!(
                            "Skipping features requiring unavailable shadow cascades for view {:?}",
                            view.id
                        ),
                        location: None,
                    })
                });
            }
            let feature_lighting = flags.contains(F::SCENE_LIGHTING);
            let feature_local = policy.local_enabled() && flags.contains(F::CAST_LOCAL_SHADOWS);
            let local = if b.debug == crate::RenderDebugView3d::None
                && policy.local_enabled()
                && (feature_lighting || b.mesh_needs_lighting())
                && (b.shadow_casters || feature_local)
            {
                LocalShadows::new(
                    scene.lighting(b.visibility.layers),
                    eye,
                    b.cull.origin,
                    &b.cull.frustum,
                    scene.shadow_config,
                    limit,
                )
            } else {
                None
            };
            b.shadows = ShadowPlan {
                demand: Some(demand),
                cascades,
                local,
                eye,
                feature_lighting,
                feature_local,
                raw_lighting_cut,
            };
            changed = true;
        }
        if changed {
            self.shared_atlas.take();
        }
        changed
    }

    /// Admit both halves of a compound replacement only after PSO and texture selection.
    /// A previous shader revision or a stock fallback cannot render the new billboard.
    pub(super) fn admit_lods(
        &mut self,
        scene: &Scene,
        pipelines: &super::pipeline::Pipelines,
        presentation: bool,
    ) {
        for (&id, &slot) in &self.views {
            let view = &mut self.batches[slot];
            for (draw, _) in scene
                .instances
                .host_spans()
                .filter(|(draw, _)| draw.multi.is_some())
            {
                for (index, level) in scene.instances.multi_lods(draw.entity).enumerate() {
                    if level.material_id().is_none() {
                        continue;
                    }
                    let lod = level.draw(draw);
                    if let Some(custom) = &scene.instances.materials.get(lod.material).custom
                        && !pipelines.lod_material_ready(&lod.material_id, custom)
                    {
                        view.lod_limits.insert(draw.entity, index);
                        break;
                    }
                }
                if let Some(target) = draw.multi.and_then(|m| m.distance_link)
                    && scene.instances.replacement_ready(draw, target)
                {
                    view.replacements.insert(target);
                }
            }
            view.replacements
                .retain(|target| !view.lod_limits.contains_key(target));
            let mut history = std::mem::take(&mut view.lod_history);
            history.prepare(
                (id, scene.views.get(&id).and_then(|v| v.cut)),
                scene.instances,
                view,
                &self.instances,
                presentation,
            );
            view.lod_history = history;
        }
    }

    /// Regroups the captured visible draws. Their layers and graph inputs come from planning.
    pub(super) fn select_materials(
        &mut self,
        scene: &Scene,
        pool: Option<&MeshPool>,
        select: impl Fn(&crate::gpu::instances::MaterialId, &ShaderMaterial3d) -> FrameMaterial,
    ) {
        if self.capacity_error.is_none() {
            self.capacity_error = self.rebatch_materials(scene, pool, select).err();
        }
    }

    fn rebatch_materials(
        &mut self,
        scene: &Scene,
        pool: Option<&MeshPool>,
        select: impl Fn(&crate::gpu::instances::MaterialId, &ShaderMaterial3d) -> FrameMaterial,
    ) -> Result<(), &'static str> {
        for view in &mut self.batches[..self.views.len()] {
            let Some((first, last)) = view.batches.first().zip(view.batches.last()) else {
                continue;
            };
            let start = first.instances.start;
            let indices = &self.instances[start as usize..last.instances.end as usize];
            if !scene.bindless.rebatch
                && !view.materials.iter().any(|sample| {
                    let draw = &scene.instances.draws[sample.index];
                    let material = scene.instances.materials.get(draw.material);
                    let selected = material
                        .custom
                        .as_ref()
                        .map_or(FrameMaterial::Stock, |m| select(&draw.material_id, m));
                    let mesh = MeshPipeline {
                        indirect: sample.mesh.indirect,
                        ..MeshPipeline::for_draw(draw, material.alpha)
                    };
                    selected != sample.selected
                        || draw.route != sample.route
                        || mesh != sample.mesh
                        || DrawLayer::for_view(
                            material,
                            draw,
                            view.effective_shading().raster(),
                            scene.transparency,
                        ) != sample.layer
                })
            {
                continue;
            }
            #[cfg(test)]
            {
                self.rebatch_views += 1;
            }
            self.scratch.visible.clear();
            self.scratch
                .visible
                .try_reserve(indices.len())
                .map_err(|_| "3D visible draws")?;
            for batch in &view.batches {
                let slots = batch.slots(&self.instances);
                self.scratch.visible.extend(slots.iter().map(|&index| {
                    let index = index as usize;
                    let draw = &scene.instances.draws[index];
                    let material = scene.instances.materials.get(draw.material);
                    let layer = DrawLayer::for_view(
                        material,
                        draw,
                        view.effective_shading().raster(),
                        scene.transparency,
                    );
                    (
                        index,
                        layer,
                        if layer == DrawLayer::Oit {
                            0.0
                        } else {
                            view.camera.distance(draw.center)
                        },
                        batch.indirect.is_some(),
                        draw.effective_bounds(&view.cull, view.camera.forward)
                            .is_none_or(|bounds| view.cull.frustum.intersects_aabb(bounds)),
                        1,
                    )
                }));
            }
            self.scratch.append_visible(
                scene,
                pool,
                &select,
                start,
                &mut self.instances,
                &mut view.batches,
            )?;
            view.finish_layers(scene, &self.instances, !view.outlines.is_empty())?;
        }
        Ok(())
    }

    pub(super) fn view(&self, id: RenderViewId) -> GpuResult<&ViewBatches> {
        if let Some(error) = self.capacity_error {
            return Err(WgpuRenderError::Capacity(error));
        }
        self.views
            .get(&id)
            .map(|&slot| &self.batches[slot])
            .required("3D pass requires a valid 3D projection and frustum")
    }

    pub(super) fn uses_scene_color(&self) -> bool {
        self.views.values().any(|&slot| {
            self.batches[slot].uses_scene_color || self.batches[slot].stock_transmission
        })
    }

    /// Views can reuse the atlas when both their casters and admitted lights match.
    pub(super) fn shared_atlas_owner(&self, scene: &Scene) -> Option<RenderViewId> {
        *self.shared_atlas.get_or_init(|| {
            if self.views.iter().any(|(&id, &slot)| {
                self.batches[slot].shadows.feature_local || scene.instances.has_shadow_fades(id)
            }) {
                return None;
            }
            let mut plans = scene.view_order.iter().filter_map(|&id| {
                let view = self.view(id).ok()?;
                let plan = view.shadows.local.as_ref()?;
                Some((id, view, &plan.light_tiles))
            });
            let (first, owner, lights) = plans.next()?;
            plans
                .all(|(_, other_visibility, other_lights)| {
                    owner.visibility == other_visibility.visibility
                        && lights == other_lights
                        && owner.atlas_lods_match(scene, other_visibility)
                })
                .then_some(first)
        })
    }
}

/// One representative per visible host and pipeline variant, before admission.
pub(super) struct MaterialSample {
    pub(super) index: usize,
    pub(super) layer: DrawLayer,
    pub(super) mesh: MeshPipeline,
    route: super::instances::MaterialRoute,
    selected: FrameMaterial,
}

#[derive(Clone)]
pub(super) struct DrawBatch {
    pub(super) draw: usize,
    pub(super) instances: Range<u32>,
    /// Offsets of this batch’s submesh commands and compacted instance stream.
    pub(super) indirect: Option<IndirectBatch>,
    pub(super) layer: DrawLayer,
}

impl DrawBatch {
    pub(super) fn slots<'a>(&self, indices: &'a [u32]) -> &'a [u32] {
        &indices[self.instances.start as usize..self.instances.end as usize]
    }

    pub(super) fn has_decal_exclusions(&self, scene: &Scene, indices: &[u32]) -> bool {
        self.slots(indices)
            .iter()
            .any(|&slot| scene.instances.draws[slot as usize].no_decal_receiver)
    }

    pub(super) fn has_visible_bloom_exempt(
        &self,
        scene: &Scene,
        cull: &RelativeViewCull,
        forward: Vec3,
        indices: &[u32],
    ) -> bool {
        let slots = self.slots(indices);
        if let Some(run) = scene
            .instances
            .dense_run(self.draw as u32, slots)
            .filter(|run| run.len() == slots.len())
        {
            if !draw_has_bloom_exempt_material(scene, self.draw as u32) {
                return false;
            }
            let screen_outline_width = scene.instances.draws[self.draw].route.screen_outline_width;
            return run.iter().any(|bounds| {
                mip_demand::dense_instance_bounds(bounds, cull, forward, screen_outline_width)
                    .is_none_or(|aabb| cull.frustum.intersects_aabb(aabb))
            });
        }
        slots.iter().any(|&slot| {
            draw_has_bloom_exempt_material(scene, slot)
                && scene.instances.draws[slot as usize]
                    .effective_bounds(cull, forward)
                    .is_none_or(|aabb| cull.frustum.intersects_aabb(aabb))
        })
    }
}

pub(super) use crate::gpu::gpu_driven::IndirectBatch;

fn mtoon_outline_batches(
    scene: &Scene,
    opaque_batches: &[DrawBatch],
    outlines: &mut Vec<DrawBatch>,
) -> Result<(), &'static str> {
    for batch in opaque_batches {
        let draw = &scene.instances.draws[batch.draw];
        if !crate::gpu::draw::draw_has_mtoon_outline(scene, draw) {
            continue;
        }
        outlines
            .try_reserve(1)
            .map_err(|_| "3D MToon outline batches")?;
        outlines.push(batch.clone());
    }
    Ok(())
}

fn xray_silhouette_batches(
    scene: &Scene,
    cull: &RelativeViewCull,
    forward: Vec3,
    batches: &[DrawBatch],
    instances: &[u32],
    xrays: &mut Vec<DrawBatch>,
    materials: &mut HashMap<(Entity, MeshPipeline), usize>,
) -> Result<(), &'static str> {
    for batch in batches {
        let batch_draw = &scene.instances.draws[batch.draw];
        if scene
            .instances
            .materials
            .get(batch_draw.material)
            .alpha
            .blend()
            .is_some()
        {
            continue;
        }
        let mut start = batch.instances.start;
        let indices = &instances[start as usize..batch.instances.end as usize];
        if !scene.xray(batch.draw)
            && scene
                .instances
                .dense_run(batch.draw as u32, indices)
                .is_some_and(|run| run.len() == indices.len())
        {
            continue;
        }
        let active = |index: u32| {
            let draw = &scene.instances.draws[index as usize];
            scene.xray(index as usize)
                && scene
                    .instances
                    .materials
                    .get(draw.material)
                    .alpha
                    .blend()
                    .is_none()
                && draw
                    .effective_bounds(cull, forward)
                    .is_none_or(|bounds| cull.frustum.intersects_aabb(bounds))
        };
        for run in indices.chunk_by(|&first, &second| active(first) == active(second)) {
            let end = start + run.len() as u32;
            if active(run[0]) {
                let entity = |index: u32| scene.instances.draws[index as usize].entity;
                for host in run.chunk_by(|&a, &b| entity(a) == entity(b)) {
                    let index = host[0] as usize;
                    let draw = &scene.instances.draws[index];
                    let material = scene.instances.materials.get(draw.material);
                    let lod_custom = draw.multi.is_some()
                        && scene.instances.multi_lods(draw.entity).any(|lod| {
                            scene
                                .instances
                                .materials
                                .get(lod.draw(draw).material)
                                .custom
                                .is_some()
                        });
                    if material.custom.is_some() || lod_custom {
                        materials
                            .try_reserve(1)
                            .map_err(|_| "3D X-Ray silhouette materials")?;
                        materials
                            .entry((draw.entity, MeshPipeline::for_draw(draw, material.alpha)))
                            .or_insert(index);
                    }
                }
                xrays
                    .try_reserve(1)
                    .map_err(|_| "3D X-Ray silhouette batches")?;
                xrays.push(DrawBatch {
                    draw: run[0] as usize,
                    instances: start..end,
                    indirect: None,
                    layer: batch.layer,
                });
            }
            start = end;
        }
    }
    Ok(())
}

fn outline_batches(
    scene: &Scene,
    cull: &RelativeViewCull,
    batches: &[DrawBatch],
    instances: &[u32],
    outlines: &mut Vec<DrawBatch>,
    materials: &mut HashMap<(Entity, MeshPipeline), usize>,
) -> Result<(), &'static str> {
    for batch in batches {
        let mut start = batch.instances.start;
        let indices = &instances[start as usize..batch.instances.end as usize];
        if scene.outline(batch.draw).is_none()
            && scene
                .instances
                .dense_run(batch.draw as u32, indices)
                .is_some_and(|run| run.len() == indices.len())
        {
            continue;
        }
        let outlined = |index: u32| {
            let draw = &scene.instances.draws[index as usize];
            scene.outline(index as usize).filter(|_| {
                draw.bounds
                    .is_none_or(|bounds| cull.intersects_aabb(bounds))
            })
        };
        for run in indices.chunk_by(|&first, &second| outlined(first) == outlined(second)) {
            let end = start + run.len() as u32;
            if outlined(run[0]).is_some() {
                // A batch has one mesh variant but may contain several hosts.
                let entity = |index: u32| scene.instances.draws[index as usize].entity;
                for host in run.chunk_by(|&a, &b| entity(a) == entity(b)) {
                    let index = host[0] as usize;
                    let draw = &scene.instances.draws[index];
                    let material = scene.instances.materials.get(draw.material);
                    if material.custom.is_some() {
                        materials
                            .try_reserve(1)
                            .map_err(|_| "3D outline materials")?;
                        materials
                            .entry((draw.entity, MeshPipeline::for_draw(draw, material.alpha)))
                            .or_insert(index);
                    }
                }
                outlines.try_reserve(1).map_err(|_| "3D outline batches")?;
                outlines.push(DrawBatch {
                    draw: run[0] as usize,
                    instances: start..end,
                    indirect: None,
                    layer: batch.layer,
                });
            }
            start = end;
        }
    }
    Ok(())
}

fn draw_has_bloom_exempt_material(scene: &Scene, index: u32) -> bool {
    let draw = &scene.instances.draws[index as usize];
    scene
        .instances
        .draw_materials(draw)
        .any(|(material, _)| material.bloom_contribution < 1.0)
}

fn record_bloom_mask_material(
    scene: &Scene,
    index: usize,
    indirect: bool,
    materials: &mut HashMap<(Entity, MeshPipeline), usize>,
) -> Result<(), &'static str> {
    let draw = &scene.instances.draws[index];
    let material = scene.instances.materials.get(draw.material);
    let lod_custom = draw.multi.is_some()
        && scene.instances.multi_lods(draw.entity).any(|lod| {
            scene
                .instances
                .materials
                .get(lod.draw(draw).material)
                .custom
                .is_some()
        });
    if material.custom.is_some() || lod_custom {
        materials
            .try_reserve(1)
            .map_err(|_| "3D bloom mask materials")?;
        materials
            .entry((
                draw.entity,
                MeshPipeline {
                    indirect,
                    ..MeshPipeline::for_draw(draw, material.alpha)
                },
            ))
            .or_insert(index);
    }
    Ok(())
}

fn bloom_mask_batches(
    scene: &Scene,
    cull: &RelativeViewCull,
    forward: Vec3,
    batches: &[DrawBatch],
    instances: &[u32],
    bloom_masks: &mut Vec<DrawBatch>,
    materials: &mut HashMap<(Entity, MeshPipeline), usize>,
) -> Result<(), &'static str> {
    let draw_visible_exempt = |index: u32| {
        draw_has_bloom_exempt_material(scene, index)
            && scene.instances.draws[index as usize]
                .effective_bounds(cull, forward)
                .is_none_or(|bounds| cull.frustum.intersects_aabb(bounds))
    };
    let entity = |index: u32| scene.instances.draws[index as usize].entity;
    for batch in batches {
        if !batch.has_visible_bloom_exempt(scene, cull, forward, instances) {
            continue;
        }
        let mut start = batch.instances.start;
        let indices = batch.slots(instances);
        if batch.indirect.is_some() {
            if scene
                .instances
                .dense_run(batch.draw as u32, indices)
                .is_some_and(|run| run.len() == indices.len())
            {
                record_bloom_mask_material(scene, batch.draw, true, materials)?;
            } else {
                for host in indices.chunk_by(|&a, &b| entity(a) == entity(b)) {
                    record_bloom_mask_material(scene, host[0] as usize, true, materials)?;
                }
            }
            bloom_masks
                .try_reserve(1)
                .map_err(|_| "3D bloom mask batches")?;
            bloom_masks.push(batch.clone());
            continue;
        }
        for run in indices
            .chunk_by(|&first, &second| draw_visible_exempt(first) == draw_visible_exempt(second))
        {
            let end = start + run.len() as u32;
            if draw_visible_exempt(run[0]) {
                for host in run.chunk_by(|&a, &b| entity(a) == entity(b)) {
                    record_bloom_mask_material(scene, host[0] as usize, false, materials)?;
                }
                bloom_masks
                    .try_reserve(1)
                    .map_err(|_| "3D bloom mask batches")?;
                bloom_masks.push(DrawBatch {
                    draw: run[0] as usize,
                    instances: start..end,
                    indirect: None,
                    layer: batch.layer,
                });
            }
            start = end;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/batch/inline_tests.rs"]
mod tests;
