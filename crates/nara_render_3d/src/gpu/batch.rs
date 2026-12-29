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
    frustum: Frustum,
    min_screen_pixels: f32,
    visibility: &'a ViewVisibility,
    culling: Option<&'a mut CullAdmission<'pool>>,
    samples: &'a mut Vec<MaterialSample>,
    sample_shadows: bool,
    stock_shadows: bool,
    shadow_samples: &'a mut Vec<usize>,
}

pub(super) use nara_render_data_3d::meshlet::too_small_projected;

fn visibility_clip(
    clip: nara_core::Mat4,
    viewport: nara_render_core::ViewportRect,
    jitter: Option<crate::TemporalJitter3d>,
) -> nara_core::Mat4 {
    let Some(jitter) = jitter.filter(|jitter| jitter.enabled) else {
        return clip;
    };
    // Halton samples are within half a pixel before scaling. Include both signs on each axis
    // so planning and capture are conservative before the submitted sample index is known.
    let margin = jitter.finite_scale().abs();
    let scale = |extent: u32| (1.0 + margin / extent as f32).recip();
    nara_core::Mat4::from_scale(nara_core::Vec3::new(
        scale(viewport.physical_width),
        scale(viewport.physical_height),
        1.0,
    )) * clip
}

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
            let clip =
                visibility_clip(camera.mapping.world_to_clip_matrix(), view.viewport, jitter);
            let Some(frustum) = Frustum::from_clip_matrix(clip) else {
                continue;
            };
            let slot = self.views.len();
            let shading = settings.map_or(CameraShading3d::Lit, |view| view.shading);
            if self.batches.len() == slot {
                self.batches
                    .try_reserve(1)
                    .map_err(|_| "3D view draw lists")?;
                self.batches.push(ViewBatches {
                    effect_lighting: false,
                    camera,
                    view_reflected: super::pipeline::view_reflected(camera.mapping),
                    frustum,
                    shading,
                    visibility: ViewVisibility::default(),
                    batches: Vec::new(),
                    materials: Vec::new(),
                    shadow_materials: Vec::new(),
                    outline_materials: HashMap::new(),
                    viewport: view.viewport,
                    min_screen_pixels,
                    outlines: Vec::new(),
                    mtoon_outlines: Vec::new(),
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
            batches.frustum = frustum;
            batches.shading = shading;
            batches.visibility = settings
                .map(|view| view.visibility.clone())
                .unwrap_or_default();
            batches.effect_lighting = false;
            batches.shadows = ShadowPlan::default();
            let lighting = scene.lighting(batches.visibility.layers);
            batches.projection = lighting
                .sun_shadow()
                .and_then(|_| CascadeProjection::new(camera, scene.shadow_config));
            let inputs = ViewInput {
                stock_shadows: self.stock_shadows,
                sample_shadows: batches.projection.is_some()
                    || !lighting.local_shadow_candidates().is_empty(),
                target: frame.target().logical_id(),
                view,
                camera,
                frustum,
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
                                eye: camera
                                    .relative_origin(settings.and_then(|s| s.camera_position)),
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
                            |id, layers| batches.visibility.sees(id, layers),
                        )
                        .expect("nonempty visibility scene");
                    self.scratch.append_view(
                        scene,
                        inputs,
                        shading,
                        |draw, material| {
                            let Some(bounds) = draw.effective_bounds(clip, camera.forward) else {
                                return true;
                            };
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
            batches.outlines.clear();
            batches.outline_materials.clear();
            if scene.has_outlines
                && index >= scene.first_outline_view
                && settings.is_none_or(|view| view.outline.is_active())
            {
                outline_batches(
                    scene,
                    &frustum,
                    &batches.batches,
                    &self.instances,
                    &mut batches.outlines,
                    &mut batches.outline_materials,
                )?;
            }
            batches.partition_layers(scene);
            batches.mtoon_outlines.clear();
            if draws_mtoon_outlines(shading) {
                mtoon_outline_batches(
                    scene,
                    &batches.batches[..batches.transparent_z_write],
                    &mut batches.mtoon_outlines,
                )?;
            }
            batches.uses_scene_color = false;
            batches.stock_transmission = false;
            batches.has_pbr = false;
            batches.has_unlit = false;
            batches.has_visible_pbr = false;
            batches.lit_decal_receiver = false;
            batches.decals.get_mut().reset();
            let viewport_size = [
                view.viewport.physical_width as f32,
                view.viewport.physical_height as f32,
            ];
            let view_clip = camera.mapping.world_to_clip_matrix();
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
                                draw.effective_bounds(clip, camera.forward)
                                    .is_none_or(|bounds| frustum.intersects_aabb(bounds))
                            },
                            |all| {
                                all.iter().any(|bounds| {
                                    bounds
                                        .aabb()
                                        .is_some_and(|aabb| frustum.intersects_aabb(aabb))
                                })
                            },
                        ));
                batches.lit_decal_receiver |= mip_visible && route.pbr && !draw.no_decal_receiver;
                if mip_visible {
                    record_draw_mip_demands(
                        draw,
                        dense_bounds,
                        &frustum,
                        scene.instances.materials.get(draw.material),
                        view_clip,
                        camera.forward,
                        viewport_size,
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
        let mut changed = false;
        for view in views {
            let Some(&slot) = self.views.get(&view.id) else {
                continue;
            };
            let b = &mut self.batches[slot];
            let resolution = scene.shadow_config.cascade_resolution.min(limit);
            let projection = b
                .projection
                .as_ref()
                .filter(|_| resolution >= crate::ShadowConfig3d::MIN_CASCADE_RESOLUTION);
            let mut demand = ShadowDemand {
                resolution,
                publish: publish(view),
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
            let eye = b
                .camera
                .relative_origin(scene.views.get(&view.id).and_then(|s| s.camera_position));
            let casts = requested.contains(F::CAST_SHADOWS);
            let want = demand.publish
                || b.mesh_needs_lighting()
                || casts
                || requested.intersects(
                    F::SCENE_LIGHTING | F::SHADOW_CASCADES | F::REQUIRE_SHADOW_CASCADES,
                );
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
                        b.camera,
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
            let feature_local = flags.contains(F::CAST_LOCAL_SHADOWS);
            let local = if (feature_lighting || b.mesh_needs_lighting())
                && (b.shadow_casters || feature_local)
            {
                LocalShadows::new(
                    scene.lighting(b.visibility.layers),
                    eye,
                    &b.frustum,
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

    /// Regroups the captured visible draws. Their layers and graph inputs come from planning.
    pub(super) fn select_materials(
        &mut self,
        scene: &Scene,
        pool: Option<&MeshPool>,
        select: impl Fn(crate::gpu::instances::MaterialId, &ShaderMaterial3d) -> FrameMaterial,
    ) {
        if self.capacity_error.is_none() {
            self.capacity_error = self.rebatch_materials(scene, pool, select).err();
        }
    }

    fn rebatch_materials(
        &mut self,
        scene: &Scene,
        pool: Option<&MeshPool>,
        select: impl Fn(crate::gpu::instances::MaterialId, &ShaderMaterial3d) -> FrameMaterial,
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
                        .map_or(FrameMaterial::Stock, |m| select(draw.material_id, m));
                    let mesh = MeshPipeline {
                        indirect: sample.mesh.indirect,
                        ..MeshPipeline::for_draw(draw, material.alpha)
                    };
                    selected != sample.selected
                        || draw.route != sample.route
                        || mesh != sample.mesh
                        || DrawLayer::for_view(material, draw, view.shading, scene.transparency)
                            != sample.layer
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
                let slots =
                    &self.instances[batch.instances.start as usize..batch.instances.end as usize];
                self.scratch.visible.extend(slots.iter().map(|&index| {
                    let index = index as usize;
                    let draw = &scene.instances.draws[index];
                    let material = scene.instances.materials.get(draw.material);
                    let layer =
                        DrawLayer::for_view(material, draw, view.shading, scene.transparency);
                    (
                        index,
                        layer,
                        if layer == DrawLayer::Oit {
                            0.0
                        } else {
                            view.camera.distance(draw.center)
                        },
                        batch.indirect.is_some(),
                        draw.effective_bounds(
                            view.camera.mapping.world_to_clip_matrix(),
                            view.camera.forward,
                        )
                        .is_none_or(|bounds| view.frustum.intersects_aabb(bounds)),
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
            if !view.outlines.is_empty() {
                view.outlines.clear();
                view.outline_materials.clear();
                outline_batches(
                    scene,
                    &view.frustum,
                    &view.batches,
                    &self.instances,
                    &mut view.outlines,
                    &mut view.outline_materials,
                )?;
            }
            view.partition_layers(scene);
            view.mtoon_outlines.clear();
            if draws_mtoon_outlines(view.shading) {
                mtoon_outline_batches(
                    scene,
                    &view.batches[..view.transparent_z_write],
                    &mut view.mtoon_outlines,
                )?;
            }
        }
        Ok(())
    }

    pub(super) fn view(&self, id: RenderViewId) -> Result<&ViewBatches, WgpuRenderError> {
        if let Some(error) = self.capacity_error {
            return Err(WgpuRenderError::Capacity(error));
        }
        self.views
            .get(&id)
            .map(|&slot| &self.batches[slot])
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D pass requires a valid 3D projection and frustum",
            ))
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

pub(super) struct ViewBatches {
    pub(super) effect_lighting: bool,
    pub(super) view_reflected: bool,
    pub(super) materials: Vec<MaterialSample>,
    pub(super) shadow_materials: Vec<usize>,
    pub(super) outline_materials: HashMap<(Entity, MeshPipeline), usize>,
    pub(super) viewport: nara_render_core::ViewportRect,
    pub(super) min_screen_pixels: f32,
    pub(super) camera: ViewGeometry,
    pub(super) frustum: Frustum,
    pub(super) shading: CameraShading3d,
    pub(super) visibility: ViewVisibility,
    pub(super) has_decal_exclusions: bool,
    pub(super) uses_scene_color: bool,
    pub(super) stock_transmission: bool,
    pub(super) has_pbr: bool,
    pub(super) decals: std::cell::RefCell<super::frame::decals::DecalScratch>,
    pub(super) lit_decal_receiver: bool,
    has_visible_pbr: bool,
    pub(super) has_unlit: bool,
    batches: Vec<DrawBatch>,
    pub(super) outlines: Vec<DrawBatch>,
    pub(super) mtoon_outlines: Vec<DrawBatch>,
    scene_color_opaque: usize,
    transmission_opaque: usize,
    transparent_z_write: usize,
    transparent: usize,
    post_oit_transparent: usize,
    oit: usize,
    pub(super) indirect_arguments: u32,
    pub(super) shadows: ShadowPlan,
    shadow_casters: bool,
    projection: Option<CascadeProjection>,
}
#[derive(Default, PartialEq)]
struct ShadowDemand {
    resolution: u32,
    publish: bool,
    flags: FeatureFlags,
    conditional: FeatureFlags,
    bounds: Vec<Aabb3d>,
}

#[derive(Default)]
pub(super) struct ShadowPlan {
    demand: Option<ShadowDemand>,
    pub(super) cascades: Option<Cascades>,
    pub(super) local: Option<LocalShadows>,
    pub(super) feature_lighting: bool,
    feature_local: bool,
    eye: nara_core::Vec3,
    pub(super) raw_lighting_cut: Option<u64>,
}
impl ShadowPlan {
    pub(super) fn lod(&self, scene: &Scene, draw: &Draw) -> u8 {
        if draw.multi.is_none() {
            return 0;
        }
        super::shadow_pass::distance_lod(
            draw.bounds,
            self.eye,
            scene.shadow_config.lod_distance_scale,
            scene
                .instances
                .multi_lods(draw.entity)
                .map(|lod| lod.transition[0]),
        )
    }
    pub(super) fn eye(&self) -> nara_core::Vec3 {
        self.eye
    }

    pub(super) fn frusta(&self, local_only: bool) -> impl Iterator<Item = Frustum> + '_ {
        self.cascades
            .iter()
            .filter(move |_| !local_only)
            .flat_map(|c| &c.matrices)
            .chain(self.local.iter().flat_map(|l| &l.matrices))
            .filter_map(|p| Frustum::from_clip_matrix(p.relative_to(self.eye)))
    }
    pub(super) fn intersects(&self, draw: &Draw, frusta: &[Frustum], proxy_padding: f32) -> bool {
        !frusta.is_empty()
            && draw
                .bounds
                .and_then(|b| b.transformed(nara_core::Affine3A::from_translation(-self.eye)))
                .is_none_or(|b| {
                    frusta.iter().enumerate().any(|(i, f)| {
                        if i == 2 && proxy_padding > 0.0 {
                            super::instances::pad_vertex_bounds(b, proxy_padding)
                                .is_none_or(|b| f.intersects_aabb(b))
                        } else {
                            f.intersects_aabb(b)
                        }
                    })
                })
    }
}
impl ViewBatches {
    fn atlas_lods_match(&self, scene: &Scene, other: &Self) -> bool {
        if self.shadows.eye == other.shadows.eye || scene.shadow_config.lod_distance_scale <= 0.0 {
            return true;
        }
        let frusta: Vec<_> = self.shadows.frusta(true).collect();
        scene
            .instances
            .draws
            .iter()
            .filter(|draw| {
                draw.multi.is_some()
                    && self.visibility.sees(draw.entity, draw.layers)
                    && super::shadows::casts_shadow(scene, draw)
                    && self.shadows.intersects(draw, &frusta, 0.0)
            })
            .all(|draw| self.shadows.lod(scene, draw) == other.shadows.lod(scene, draw))
    }
    fn partition_layers(&mut self, scene: &Scene) {
        self.scene_color_opaque = self
            .batches
            .partition_point(|batch| batch.layer == DrawLayer::Opaque);
        self.transmission_opaque = self
            .batches
            .partition_point(|batch| batch.layer < DrawLayer::TransmissionOpaque);
        self.transparent_z_write = self
            .batches
            .partition_point(|batch| batch.layer < DrawLayer::TransparentWithZWrite);
        self.transparent = self
            .batches
            .partition_point(|batch| batch.layer < DrawLayer::Transparent);
        self.oit = if scene.transparency == crate::TransparencyMode::Sorted {
            self.batches.len()
        } else {
            self.transparent
                + self.batches[self.transparent..]
                    .partition_point(|batch| batch.layer == DrawLayer::Transparent)
        };
        // Under WeightedBlendedOit, split negative render_queue_offset sorted draws before OIT
        // so ascending queue order holds strictly across (-9..-1) -> OIT(0) -> (0..+9).
        self.post_oit_transparent = if self.oit < self.batches.len() {
            self.transparent
                + self.batches[self.transparent..self.oit].partition_point(|batch| {
                    scene
                        .instances
                        .materials
                        .get(scene.instances.draws[batch.draw].material)
                        .render_queue_offset()
                        < 0
                })
        } else {
            self.transparent
        };
        self.indirect_arguments = 0;
        let mut instances = 0;
        for batch in &mut self.batches[..self.scene_color_opaque] {
            if let Some(indirect) = &mut batch.indirect {
                *indirect = IndirectBatch {
                    argument: self.indirect_arguments,
                    instance_base: instances,
                };
                let mesh = &scene.instances.draws[batch.draw].mesh.0;
                self.indirect_arguments += index_ranges(mesh).count() as u32;
                instances += batch.instances.end - batch.instances.start;
            }
        }
    }

    pub(super) fn direct_draws(&self, scene: &Scene) -> usize {
        self.batches
            .iter()
            .filter(|batch| batch.indirect.is_none())
            .map(|batch| {
                let mesh = &scene.instances.draws[batch.draw].mesh.0;
                if mesh.indices().is_empty() {
                    0
                } else if self.shading == CameraShading3d::Wireframe
                    && mesh.topology() == nara_asset::model::MeshTopology::TriangleList
                {
                    1
                } else {
                    index_ranges(mesh).count()
                }
            })
            .sum()
    }

    pub(super) fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    pub(super) fn needs_lighting(&self) -> bool {
        self.shadows.feature_lighting || self.mesh_needs_lighting()
    }

    fn mesh_needs_lighting(&self) -> bool {
        self.shading == CameraShading3d::Lit && self.has_visible_pbr
    }

    pub(super) fn has_decal_receivers(&self, after_opaque: bool) -> bool {
        self.shading == CameraShading3d::Lit && (!self.all_opaque().is_empty() || after_opaque)
    }

    pub(super) fn mesh_slots<'a>(
        &'a self,
        instances: &'a [u32],
    ) -> impl Iterator<Item = (usize, bool)> + 'a {
        self.batches.iter().flat_map(|batch| {
            instances[batch.instances.start as usize..batch.instances.end as usize]
                .iter()
                .map(move |&index| (index as usize, batch.indirect.is_some()))
        })
    }

    pub(super) fn opaque(&self) -> &[DrawBatch] {
        &self.batches[..self.scene_color_opaque]
    }

    pub(super) fn scene_color_opaque(&self) -> &[DrawBatch] {
        &self.batches[self.scene_color_opaque..self.transmission_opaque]
    }

    pub(super) fn transmission_opaque(&self) -> &[DrawBatch] {
        &self.batches[self.transmission_opaque..self.transparent_z_write]
    }

    pub(super) fn transmission_writes_depth(&self) -> bool {
        self.transmission_opaque < self.transparent_z_write
    }

    pub(super) fn all_opaque(&self) -> &[DrawBatch] {
        &self.batches[..self.transparent_z_write]
    }

    pub(super) fn all(&self) -> &[DrawBatch] {
        &self.batches
    }

    pub(super) fn transparent_z_write(&self) -> &[DrawBatch] {
        &self.batches[self.transparent_z_write..self.transparent]
    }

    pub(super) fn pre_oit_transparent(&self) -> &[DrawBatch] {
        &self.batches[self.transparent..self.post_oit_transparent]
    }

    pub(super) fn has_pre_oit_transparent(&self) -> bool {
        self.transparent < self.post_oit_transparent
    }

    pub(super) fn sorted_transparent(&self) -> &[DrawBatch] {
        &self.batches[self.post_oit_transparent..self.oit]
    }

    pub(super) fn has_sorted(&self) -> bool {
        self.transmission_writes_depth() || self.post_oit_transparent < self.oit
    }

    pub(super) fn oit(&self) -> &[DrawBatch] {
        &self.batches[self.oit..]
    }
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
    pub(super) fn has_decal_exclusions(&self, scene: &Scene, indices: &[u32]) -> bool {
        indices[self.instances.start as usize..self.instances.end as usize]
            .iter()
            .any(|&slot| scene.instances.draws[slot as usize].no_decal_receiver)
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
        let material = scene.instances.materials.get(draw.material);
        if !material.has_mtoon_outline()
            || draw.mesh.0.topology() != nara_asset::model::MeshTopology::TriangleList
        {
            continue;
        }
        outlines
            .try_reserve(1)
            .map_err(|_| "3D MToon outline batches")?;
        outlines.push(batch.clone());
    }
    Ok(())
}

fn outline_batches(
    scene: &Scene,
    frustum: &Frustum,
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
                    .is_none_or(|bounds| frustum.intersects_aabb(bounds))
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

#[derive(Default)]
pub(super) struct TransmissionScratch {
    pub ordered: Vec<DrawBatch>,
    pub footprints: FootprintGrid,
}

pub(super) fn refraction_footprint<'a>(
    clip: Mat4,
    viewport: nara_render_core::ViewportRect,
    draws: impl Iterator<Item = (Option<Aabb3d>, &'a nara_core::Affine3A)>,
    level: u32,
    material: Option<&nara_asset::model::Material3dDescriptor>,
) -> nara_render_core::ViewportRect {
    let Some(desc) = material else {
        return viewport;
    };
    let mut unknown = false;
    let boxes = draws.map_while(|(bounds, transform)| {
        let bounds = bounds.and_then(|bounds| {
            if desc.ior == 0.0 || desc.thickness_factor == 0.0 {
                return Some(bounds);
            }
            // Perturbed normals can send a ray along the slab. Use the grazing clamp
            // from transmit_scene and bound transformed thickness by the Frobenius norm.
            let m = &transform.matrix3;
            let scale =
                (m.x_axis.length_squared() + m.y_axis.length_squared() + m.z_axis.length_squared())
                    .sqrt();
            let margin = Vec3::splat(desc.thickness_factor * scale / 0.001);
            Aabb3d::new(bounds.min() - margin, bounds.max() + margin)
        });
        unknown |= bounds.is_none();
        bounds
    });
    let Some(rect) = nara_render_core::gpu::projected_scissor(clip, viewport, boxes) else {
        return viewport;
    };
    if unknown {
        return viewport;
    }
    // Include bilinear taps and downsample support at the coarsest trilinear level.
    let margin = 2u32.checked_shl(level).unwrap_or(u32::MAX);
    let axis = |x: u32, width: u32, start: u32, size: u32| {
        let lo = x.saturating_sub(margin).max(start);
        let hi = x
            .saturating_add(width)
            .saturating_add(margin)
            .min(start.saturating_add(size));
        (lo, hi.saturating_sub(lo))
    };
    let (x, w) = axis(
        rect.physical_x,
        rect.physical_width,
        viewport.physical_x,
        viewport.physical_width,
    );
    let (y, h) = axis(
        rect.physical_y,
        rect.physical_height,
        viewport.physical_y,
        viewport.physical_height,
    );
    nara_render_core::ViewportRect::new(x, y, w, h).unwrap_or(viewport)
}

/// Rectangles are half-open in physical pixels. Grid cells only reject distant
/// candidates. Exact tests preserve the original greedy layer boundaries.
#[derive(Default)]
pub(super) struct FootprintGrid {
    cells: HashMap<(u32, u32), usize>,
    links: Vec<(usize, Option<usize>)>,
    rects: Vec<nara_render_core::ViewportRect>,
    large: Vec<usize>,
}

impl FootprintGrid {
    pub fn clear(&mut self) {
        self.cells.clear();
        self.links.clear();
        self.rects.clear();
        self.large.clear();
    }
    pub fn len(&self) -> usize {
        self.rects.len()
    }
    pub fn insert_disjoint(&mut self, rect: nara_render_core::ViewportRect) -> bool {
        const CELL: u32 = 32;
        let right = rect.physical_x.saturating_add(rect.physical_width - 1);
        let bottom = rect.physical_y.saturating_add(rect.physical_height - 1);
        let overlaps = |i: usize| {
            let other = self.rects[i];
            other.physical_x <= right
                && other.physical_y <= bottom
                && rect.physical_x <= other.physical_x.saturating_add(other.physical_width - 1)
                && rect.physical_y <= other.physical_y.saturating_add(other.physical_height - 1)
        };
        let xs = rect.physical_x / CELL..=right / CELL;
        let ys = rect.physical_y / CELL..=bottom / CELL;
        let index = self.rects.len();
        // Bound the number of links for screen-spanning or unusually large projections.
        if xs.clone().count().saturating_mul(ys.clone().count()) > 256 {
            if (0..index).any(overlaps) {
                return false;
            }
            self.large.push(index);
        } else {
            if self.large.iter().copied().any(overlaps) {
                return false;
            }
            let cells = xs.flat_map(|x| ys.clone().map(move |y| (x, y)));
            for key in cells.clone() {
                let mut cursor = self.cells.get(&key).copied();
                while let Some(link) = cursor {
                    let (other, next) = self.links[link];
                    if overlaps(other) {
                        return false;
                    }
                    cursor = next;
                }
            }
            for key in cells {
                let previous = self.cells.insert(key, self.links.len());
                self.links.push((index, previous));
            }
        }
        self.rects.push(rect);
        true
    }
}

fn projected_screen_extent_px(bounds: Aabb3d, clip: Mat4, viewport: [f32; 2]) -> f32 {
    let min = bounds.min();
    let max = bounds.max();
    let max_vp = viewport[0].max(viewport[1]).max(1.0);
    let mut ndc_min = [f32::INFINITY; 2];
    let mut ndc_max = [f32::NEG_INFINITY; 2];
    for ix in 0..2 {
        let x = if ix == 0 { min.x } else { max.x };
        for iy in 0..2 {
            let y = if iy == 0 { min.y } else { max.y };
            for iz in 0..2 {
                let z = if iz == 0 { min.z } else { max.z };
                let p = clip * Vec3::new(x, y, z).extend(1.0);
                if !p.w.is_finite() || p.w <= 1e-4 {
                    // Straddling or behind the near plane: conservatively request full resolution
                    // without clamping close-up 4K surfaces to a single viewport width.
                    return max_vp * 16.0;
                }
                let inv_w = p.w.recip();
                let nx = (p.x * inv_w).clamp(-16.0, 16.0);
                let ny = (p.y * inv_w).clamp(-16.0, 16.0);
                ndc_min[0] = ndc_min[0].min(nx);
                ndc_min[1] = ndc_min[1].min(ny);
                ndc_max[0] = ndc_max[0].max(nx);
                ndc_max[1] = ndc_max[1].max(ny);
            }
        }
    }
    let px_w = ((ndc_max[0] - ndc_min[0]) * 0.5 * viewport[0]).max(0.0);
    let px_h = ((ndc_max[1] - ndc_min[1]) * 0.5 * viewport[1]).max(0.0);
    px_w.max(px_h).max(1.0)
}

fn material_slot_uv_scale(material: &Material, slot_index: usize) -> f32 {
    let Some(asset) = material.source.as_deref() else {
        return 1.0;
    };
    let d = asset.descriptor();
    let binding = if d.shading_model == nara_asset::model::ShadingModel3d::MToon {
        nara_render_data_3d::surface_packing::mtoon_texture_slots(d)
            .get(slot_index)
            .copied()
            .flatten()
    } else {
        d.texture_slots().get(slot_index).and_then(|&(_, map)| map)
    };
    binding.map_or(1.0, |b| {
        let max_s = b
            .uv_transform
            .scale
            .x
            .abs()
            .max(b.uv_transform.scale.y.abs());
        if max_s.is_finite() && max_s > 1.0 {
            max_s
        } else {
            1.0
        }
    })
}

#[allow(clippy::too_many_arguments)]
fn record_draw_mip_demands(
    draw: &Draw,
    dense_bounds: Option<&[super::gpu_driven::InstanceBounds]>,
    frustum: &Frustum,
    material: &Material,
    clip: Mat4,
    camera_forward: Vec3,
    viewport: [f32; 2],
    demands: &mut HashMap<ImageContentHash, ImageMipDemand>,
) {
    let fallback_px = viewport[0].max(viewport[1]).max(1.0);
    let screen_px = if let Some(all) = dense_bounds {
        let mut max_px = 0.0f32;
        for bounds in all {
            match bounds.aabb() {
                Some(aabb) => {
                    let eff = super::instances::screen_outline_bounds(
                        aabb,
                        clip,
                        camera_forward,
                        draw.route.screen_outline_width,
                    )
                    .unwrap_or(aabb);
                    if frustum.intersects_aabb(eff) {
                        max_px = max_px.max(projected_screen_extent_px(eff, clip, viewport));
                    }
                }
                None => {
                    max_px = max_px.max(fallback_px);
                }
            }
        }
        if max_px > 0.0 {
            max_px
        } else {
            draw.effective_bounds(clip, camera_forward)
                .map_or(fallback_px, |bounds| {
                    projected_screen_extent_px(bounds, clip, viewport)
                })
        }
    } else {
        draw.effective_bounds(clip, camera_forward)
            .map_or(fallback_px, |bounds| {
                projected_screen_extent_px(bounds, clip, viewport)
            })
    };
    let tier = material.tier();
    let priority = screen_px.clamp(1.0, 65_535.0) as u32;
    for (slot_index, slot) in material.images.slots.iter().enumerate() {
        let Some(image) = slot.image.as_ref() else {
            continue;
        };
        let hash = image.content_hash();
        let is_scalar = tier == crate::material::MaterialLayoutTier::FullPbr
            && nara_render_data_3d::surface_packing::SCALAR_MAPS
                .iter()
                .any(|&(s, _)| s == slot_index);
        let demand = if is_scalar
            || slot.sampler.mipmap_filter == MipmapFilterMode::BaseOnly
            || image.mip_level_count() <= 1
        {
            ImageMipDemand::pinned(hash)
        } else {
            let uv_scale = material_slot_uv_scale(material, slot_index);
            let tex_extent = image.extent().width.max(image.extent().height) as f32 * uv_scale;
            let lod = (tex_extent / screen_px).max(1.0).log2().max(0.0);
            ImageMipDemand::from_lod(
                hash,
                lod,
                image.mip_level_count().saturating_sub(1),
                priority,
            )
        };
        demands
            .entry(hash)
            .and_modify(|existing| *existing = existing.merge(demand))
            .or_insert(demand);
    }
    if let Some(custom) = material.custom.as_ref() {
        for entry in custom.resource_layout().bindings() {
            let Some(resource) = custom.resource(entry.binding) else {
                continue;
            };
            if matches!(
                resource,
                crate::material::CustomResource::Storage { .. }
                    | crate::material::CustomResource::Sampler(_)
            ) {
                continue;
            }
            let base_only_sampler = custom_base_only(custom, entry.binding);
            let mut push_custom = |image: &nara_asset::image::ImageAsset| {
                let hash = image.content_hash();
                let demand = if base_only_sampler || image.mip_level_count() <= 1 {
                    ImageMipDemand::pinned(hash)
                } else {
                    let tex_extent = image.extent().width.max(image.extent().height) as f32;
                    let lod = (tex_extent / screen_px).max(1.0).log2().max(0.0);
                    ImageMipDemand::from_lod(
                        hash,
                        lod,
                        image.mip_level_count().saturating_sub(1),
                        priority,
                    )
                };
                demands
                    .entry(hash)
                    .and_modify(|existing| *existing = existing.merge(demand))
                    .or_insert(demand);
            };
            match resource {
                crate::material::CustomResource::Texture { source, resident } => {
                    if let nara_asset::TextureRef::Image(slot) = source
                        && let Some(image) = slot
                            .inline_asset()
                            .map(std::sync::Arc::as_ref)
                            .or(resident.as_ref())
                    {
                        push_custom(image);
                    }
                }
                crate::material::CustomResource::ImageArray(layers) => {
                    for layer in layers.iter() {
                        push_custom(layer);
                    }
                }
                crate::material::CustomResource::Storage { .. }
                | crate::material::CustomResource::Sampler(_) => {}
            }
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/batch/inline_tests.rs"]
mod tests;

fn custom_base_only(custom: &ShaderMaterial3d, binding: u32) -> bool {
    matches!(
        custom.resource_layout().sampler_binding_for_texture(binding).and_then(|binding| custom.resource(binding)),
        Some(crate::material::CustomResource::Sampler(s))
            if s.mipmap_filter == MipmapFilterMode::BaseOnly
    )
}

#[cfg(all(test, feature = "shader-reflect"))]
#[test]
fn descriptor_interleaved_grouped_and_shared_sampler_pinning() {
    use nara_asset::{
        AssetProductRef, Assets, allocate_anonymous_handle,
        model::{CustomShaderBinding3d, CustomShaderTexture3d},
    };
    for (texture, sampler, second) in [(6, 5, 7), (5, 6, 7), (5, 6, 6)] {
        let extra = if second == sampler {
            String::new()
        } else {
            format!("@group(3) @binding({second}) var other: sampler;")
        };
        let second_name = if second == sampler {
            "shared_sampler"
        } else {
            "other"
        };
        let source = format!(
            r#"
            @group(3) @binding(4) var tex_a: texture_2d<f32>;
            @group(3) @binding({texture}) var tex_b: texture_2d<f32>;
            @group(3) @binding({sampler}) var shared_sampler: sampler;
            {extra}
            fn lighting_custom(input: LightingCustomInput) -> vec3f {{
                return input.shaded_color * textureSampleLevel(tex_a, shared_sampler, vec2f(0.5), 0.).rgb
                    * textureSampleLevel(tex_b, {second_name}, vec2f(0.5), 0.).rgb;
            }}"#
        );
        let compiled = ShaderMaterial3d::from_wgsl(&source).unwrap();
        let mut assets = Assets::default();
        let handle = allocate_anonymous_handle().unwrap();
        assets.insert(
            handle,
            crate::Shader3dAsset::from_compiled(compiled.shader().clone()),
        );
        let product = AssetProductRef::from_bytes([1; 32]).unwrap();
        let mut binding = CustomShaderBinding3d {
            shader: product,
            interface_digest: None,
            parameters: Default::default(),
            textures: [texture - 4, 0]
                .into_iter()
                .map(|slot| CustomShaderTexture3d {
                    slot,
                    texture: AssetProductRef::from_bytes([slot as u8 + 2; 32])
                        .unwrap()
                        .into(),
                    sampler: nara_asset::image::SamplerDescriptor {
                        mipmap_filter: MipmapFilterMode::BaseOnly,
                        ..Default::default()
                    },
                })
                .collect(),
        };
        let bound = ShaderMaterial3d::from_descriptor_binding(handle, &assets, &binding).unwrap();
        assert!(custom_base_only(&bound, 4) && custom_base_only(&bound, texture));
        binding.textures[0].sampler = nara_asset::image::SamplerDescriptor::LINEAR_CLAMP;
        binding.textures[0].sampler.mipmap_filter = MipmapFilterMode::Linear;
        let changed = ShaderMaterial3d::from_descriptor_binding(handle, &assets, &binding);
        if second == sampler {
            assert!(changed.is_err());
        } else {
            let changed = changed.unwrap();
            assert!(custom_base_only(&changed, 4));
            assert!(!custom_base_only(&changed, texture));
        }
    }
}
