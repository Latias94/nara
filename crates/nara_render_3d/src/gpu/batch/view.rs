//! Camera-relative visibility, shadow admission and per-view batch partitions.

use super::*;

/// All internal view tests consume coordinates measured from this camera origin.
#[derive(Clone, Copy)]
pub(in crate::gpu) struct RelativeViewCull {
    pub(in crate::gpu) origin: Vec3,
    pub(in crate::gpu) clip: Mat4,
    pub(in crate::gpu) visibility_clip: Mat4,
    pub(in crate::gpu) frustum: Frustum,
}

impl RelativeViewCull {
    pub(in crate::gpu) fn new(
        camera: ViewGeometry,
        viewport: nara_render_core::ViewportRect,
        position: Option<Vec3>,
        jitter: Option<crate::TemporalJitter3d>,
    ) -> Option<Self> {
        let origin = camera.relative_origin(position);
        let clip = camera.relative_clip(origin);
        let visibility_clip = visibility_clip(clip, viewport, jitter);
        Some(Self {
            origin,
            clip,
            visibility_clip,
            frustum: Frustum::from_clip_matrix(visibility_clip)?,
        })
    }

    pub(in crate::gpu) fn relative(&self, bounds: Aabb3d) -> Option<Aabb3d> {
        relative_bounds(bounds, self.origin)
    }

    pub(in crate::gpu) fn intersects_aabb(&self, bounds: Aabb3d) -> bool {
        self.relative(bounds)
            .is_none_or(|b| self.frustum.intersects_aabb(b))
    }

    pub(in crate::gpu) fn decal_frustum(&self) -> crate::DecalFrustum3d {
        crate::DecalFrustum3d {
            origin: self.origin,
            frustum: self.frustum,
        }
    }

    pub(in crate::gpu) fn intersects_sphere(&self, bounds: nara_core::BoundingSphere) -> bool {
        self.decal_frustum().intersects_sphere(bounds)
    }
}

pub(super) fn relative_bounds(bounds: Aabb3d, origin: Vec3) -> Option<Aabb3d> {
    Aabb3d::new(bounds.min() - origin, bounds.max() - origin)
}

fn visibility_clip(
    clip: nara_core::Mat4,
    viewport: nara_render_core::ViewportRect,
    jitter: Option<crate::TemporalJitter3d>,
) -> nara_core::Mat4 {
    // Capture precedes admission. Cover half a render pixel at the minimum 25% scale
    // (including integer rounding) and any wider authored native jitter. Keep clip stable.
    let native = jitter
        .filter(|j| j.enabled)
        .map_or(0., |j| j.finite_scale().abs());
    let scale = |extent: u32| {
        let margin = (native / extent as f32).max(1.0 / (extent / 4).max(1) as f32);
        (1.0 + margin).recip()
    };
    nara_core::Mat4::from_scale(nara_core::Vec3::new(
        scale(viewport.physical_width),
        scale(viewport.physical_height),
        1.0,
    )) * clip
}
pub(in crate::gpu) struct ViewBatches {
    /// Number of resident transitions after material admission. Missing keys are unrestricted.
    pub(in crate::gpu) lod_history: crate::gpu::draw::cpu::LodHistory,
    pub(super) lod_limits: HashMap<Entity, usize>,
    pub(in crate::gpu) replacements: HashSet<Entity>,
    pub(in crate::gpu) effect_lighting: bool,
    pub(in crate::gpu) view_reflected: bool,
    pub(in crate::gpu) materials: Vec<MaterialSample>,
    pub(in crate::gpu) shadow_materials: Vec<usize>,
    pub(in crate::gpu) outline_materials: HashMap<(Entity, MeshPipeline), usize>,
    pub(in crate::gpu) xray_materials: HashMap<(Entity, MeshPipeline), usize>,
    pub(in crate::gpu) bloom_mask_materials: HashMap<(Entity, MeshPipeline), usize>,
    pub(in crate::gpu) viewport: nara_render_core::ViewportRect,
    pub(in crate::gpu) min_screen_pixels: f32,
    pub(in crate::gpu) camera: ViewGeometry,
    pub(in crate::gpu) cull: RelativeViewCull,
    pub(in crate::gpu) frustum: Frustum,
    pub(in crate::gpu) shading: CameraShading3d,
    pub(in crate::gpu) debug: crate::RenderDebugView3d,
    pub(in crate::gpu) visibility: ViewVisibility,
    pub(in crate::gpu) has_decal_exclusions: bool,
    pub(in crate::gpu) uses_scene_color: bool,
    pub(in crate::gpu) stock_transmission: bool,
    pub(in crate::gpu) has_pbr: bool,
    pub(in crate::gpu) decals: std::cell::RefCell<crate::gpu::frame::decals::DecalScratch>,
    pub(in crate::gpu) lit_decal_receiver: bool,
    pub(super) has_visible_pbr: bool,
    pub(in crate::gpu) has_unlit: bool,
    pub(super) batches: Vec<DrawBatch>,
    pub(in crate::gpu) outlines: Vec<DrawBatch>,
    pub(in crate::gpu) mtoon_outlines: Vec<DrawBatch>,
    pub(in crate::gpu) xray_silhouettes: Vec<DrawBatch>,
    pub(in crate::gpu) bloom_masks: Vec<DrawBatch>,
    pub(super) scene_color_opaque: usize,
    pub(super) transmission_opaque: usize,
    pub(super) transparent_z_write: usize,
    pub(super) transparent: usize,
    pub(super) post_oit_transparent: usize,
    pub(super) oit: usize,
    pub(in crate::gpu) indirect_arguments: u32,
    pub(in crate::gpu) shadows: ShadowPlan,
    pub(super) shadow_casters: bool,
    pub(super) projection: Option<CascadeProjection>,
}
#[derive(Default, PartialEq)]
pub(super) struct ShadowDemand {
    pub(super) resolution: u32,
    pub(super) local_enabled: bool,
    pub(super) publish: bool,
    pub(super) flags: FeatureFlags,
    pub(super) conditional: FeatureFlags,
    pub(super) bounds: Vec<Aabb3d>,
}

#[derive(Default)]
pub(in crate::gpu) struct ShadowPlan {
    pub(super) demand: Option<ShadowDemand>,
    pub(in crate::gpu) cascades: Option<Cascades>,
    pub(in crate::gpu) local: Option<LocalShadows>,
    pub(in crate::gpu) feature_lighting: bool,
    pub(super) feature_local: bool,
    pub(super) eye: nara_core::Vec3,
    pub(in crate::gpu) raw_lighting_cut: Option<u64>,
}
impl ShadowPlan {
    pub(in crate::gpu) fn lod(&self, scene: &Scene, draw: &Draw) -> u8 {
        if draw.multi.is_none() {
            return 0;
        }
        crate::gpu::shadow_pass::distance_lod(
            draw.bounds,
            self.eye,
            scene.shadow_config.lod_distance_scale,
            scene
                .instances
                .multi_lods(draw.entity)
                .map(|lod| lod.transition[0]),
        )
    }
    pub(in crate::gpu) fn eye(&self) -> nara_core::Vec3 {
        self.eye
    }

    pub(in crate::gpu) fn frusta(&self, local_only: bool) -> impl Iterator<Item = Frustum> + '_ {
        self.cascades
            .iter()
            .filter(move |_| !local_only)
            .flat_map(|c| &c.matrices)
            .chain(self.local.iter().flat_map(|l| &l.matrices))
            .filter_map(|p| Frustum::from_clip_matrix(p.relative_to(self.eye)))
    }
    pub(in crate::gpu) fn intersects(
        &self,
        draw: &Draw,
        frusta: &[Frustum],
        proxy_padding: f32,
    ) -> bool {
        !frusta.is_empty()
            && draw
                .bounds
                .and_then(|b| b.transformed(nara_core::Affine3A::from_translation(-self.eye)))
                .is_none_or(|b| {
                    frusta.iter().enumerate().any(|(i, f)| {
                        if self.cascades.is_some() && i == 2 && proxy_padding > 0.0 {
                            crate::gpu::instances::pad_vertex_bounds(b, proxy_padding)
                                .is_none_or(|b| f.intersects_aabb(b))
                        } else {
                            f.intersects_aabb(b)
                        }
                    })
                })
    }
}
impl ViewBatches {
    pub(in crate::gpu) fn lod_limit(&self, draw: &Draw) -> usize {
        self.lod_limits.get(&draw.entity).copied().unwrap_or(3)
    }
    pub(in crate::gpu) fn max_distance(&self, draw: &Draw) -> f32 {
        draw.multi.map_or(0., |multi| {
            if multi
                .distance_link
                .is_some_and(|target| !self.replacements.contains(&target))
            {
                0.
            } else {
                multi.max_distance
            }
        })
    }

    pub(in crate::gpu) fn shadow_lod(&self, scene: &Scene, draw: &Draw) -> Option<u8> {
        let distance = draw
            .bounds
            .map_or(0., |b| b.center().distance(self.shadows.eye));
        let max = self.max_distance(draw);
        if max > 0. && distance >= max {
            return None;
        }
        let lod = self
            .shadows
            .lod(scene, draw)
            .min(self.lod_limit(draw) as u8);
        if self.replacements.contains(&draw.entity)
            && let Some(last) = scene.instances.multi_lods(draw.entity).last()
        {
            let terminal = draw.multi?.lod_count as u8;
            return Some(if distance >= last.transition[0] {
                terminal
            } else {
                lod.min(terminal - 1)
            });
        }
        Some(lod)
    }

    pub(super) fn atlas_lods_match(&self, scene: &Scene, other: &Self) -> bool {
        if self.shadows.eye == other.shadows.eye {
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
                    && crate::gpu::shadows::casts_shadow(scene, draw)
                    && self.shadows.intersects(draw, &frusta, 0.0)
            })
            .all(|draw| {
                if self.shadow_lod(scene, draw) != other.shadow_lod(scene, draw) {
                    return false;
                }
                // `shared_atlas_owner` can be queried during graph planning before
                // `admit_lods` populates `replacements`. Also check the post-admission
                // compound-replacement cutoffs so two views on opposite sides of a linked
                // `max_distance` or terminal replacement distance never share an atlas.
                let Some(multi) = draw.multi else {
                    return true;
                };
                let self_dist = draw
                    .bounds
                    .map_or(0., |b| b.center().distance(self.shadows.eye));
                let other_dist = draw
                    .bounds
                    .map_or(0., |b| b.center().distance(other.shadows.eye));
                if multi.distance_link.is_some()
                    && multi.max_distance > 0.
                    && (self_dist >= multi.max_distance) != (other_dist >= multi.max_distance)
                {
                    return false;
                }
                if multi.lod_count > 0
                    && let Some(last) = scene.instances.multi_lods(draw.entity).last()
                    && last.material_id().is_some()
                    && (self_dist >= last.transition[0]) != (other_dist >= last.transition[0])
                {
                    return false;
                }
                true
            })
    }
    pub(super) fn finish_layers(
        &mut self,
        scene: &Scene,
        indices: &[u32],
        outline: bool,
    ) -> Result<(), &'static str> {
        self.outlines.clear();
        self.outline_materials.clear();
        self.xray_silhouettes.clear();
        self.xray_materials.clear();
        self.bloom_masks.clear();
        self.bloom_mask_materials.clear();
        if outline {
            outline_batches(
                scene,
                &self.cull,
                &self.batches,
                indices,
                &mut self.outlines,
                &mut self.outline_materials,
            )?;
        }
        if scene.has_xrays && self.shading != CameraShading3d::Wireframe {
            xray_silhouette_batches(
                scene,
                &self.cull,
                self.camera.forward,
                &self.batches,
                indices,
                &mut self.xray_silhouettes,
                &mut self.xray_materials,
            )?;
        }
        self.partition_layers(scene);
        if scene.instances.materials.has_bloom_exempt()
            && self.shading != CameraShading3d::Wireframe
        {
            bloom_mask_batches(
                scene,
                &self.cull,
                self.camera.forward,
                &self.batches,
                indices,
                &mut self.bloom_masks,
                &mut self.bloom_mask_materials,
            )?;
        }
        self.mtoon_outlines.clear();
        if draws_mtoon_outlines(self.shading) {
            mtoon_outline_batches(
                scene,
                &self.batches[..self.transparent_z_write],
                &mut self.mtoon_outlines,
            )?;
        }
        Ok(())
    }

    fn partition_layers(&mut self, scene: &Scene) {
        let first = |layer| self.batches.partition_point(|batch| batch.layer < layer);
        self.scene_color_opaque = first(DrawLayer::SceneColorOpaque);
        self.transmission_opaque = first(DrawLayer::TransmissionOpaque);
        self.transparent_z_write = first(DrawLayer::TransparentWithZWrite);
        self.transparent = first(DrawLayer::Transparent);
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

    pub(in crate::gpu) fn direct_draws(&self, scene: &Scene) -> usize {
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

    pub(in crate::gpu) fn is_empty(&self) -> bool {
        self.batches.is_empty()
    }

    pub(in crate::gpu) fn effective_shading(&self) -> crate::gpu::scene::EffectiveShading {
        crate::gpu::scene::EffectiveShading {
            camera: self.shading,
            debug: self.debug,
        }
    }

    pub(in crate::gpu) fn needs_lighting(&self) -> bool {
        self.shadows.feature_lighting
            || (self.effective_shading().uses_clusters() && self.mesh_needs_lighting())
    }

    pub(super) fn mesh_needs_lighting(&self) -> bool {
        self.effective_shading().uses_pbr_lit_layout() && self.has_visible_pbr
    }

    pub(in crate::gpu) fn has_decal_receivers(&self, after_opaque: bool) -> bool {
        self.effective_shading().is_lit() && (!self.all_opaque().is_empty() || after_opaque)
    }

    pub(in crate::gpu) fn mesh_slots<'a>(
        &'a self,
        instances: &'a [u32],
    ) -> impl Iterator<Item = (usize, bool)> + 'a {
        self.batches.iter().flat_map(|batch| {
            batch
                .slots(instances)
                .iter()
                .map(move |&index| (index as usize, batch.indirect.is_some()))
        })
    }

    pub(in crate::gpu) fn opaque(&self) -> &[DrawBatch] {
        &self.batches[..self.scene_color_opaque]
    }

    pub(in crate::gpu) fn scene_color_opaque(&self) -> &[DrawBatch] {
        &self.batches[self.scene_color_opaque..self.transmission_opaque]
    }

    pub(in crate::gpu) fn transmission_opaque(&self) -> &[DrawBatch] {
        &self.batches[self.transmission_opaque..self.transparent_z_write]
    }

    pub(in crate::gpu) fn transmission_writes_depth(&self) -> bool {
        self.transmission_opaque < self.transparent_z_write
    }

    // Keep the upload stream contiguous. Only the replay iterator follows color order.
    pub(in crate::gpu) fn surface_replay(
        &self,
        final_surface: bool,
        reactive: bool,
    ) -> impl Iterator<Item = &DrawBatch> + Clone {
        let early = if reactive {
            &[][..]
        } else {
            self.surface_batches(false)
        };
        let late = final_surface || reactive;
        early
            .iter()
            .chain(
                late.then(|| self.transparent_z_write())
                    .into_iter()
                    .flatten(),
            )
            .chain(
                late.then(|| self.transmission_opaque())
                    .into_iter()
                    .flatten(),
            )
            .chain(
                reactive
                    .then(|| &self.batches[self.transparent..self.oit])
                    .into_iter()
                    .flatten(),
            )
    }
    pub(in crate::gpu) fn surface_batches(&self, final_surface: bool) -> &[DrawBatch] {
        &self.batches[..if final_surface {
            self.transparent
        } else {
            self.transmission_opaque
        }]
    }

    pub(in crate::gpu) fn reactive_materials(&self) -> &[DrawBatch] {
        &self.batches[self.transmission_opaque..self.oit]
    }

    pub(in crate::gpu) fn all_opaque(&self) -> &[DrawBatch] {
        &self.batches[..self.transparent_z_write]
    }

    pub(in crate::gpu) fn all(&self) -> &[DrawBatch] {
        &self.batches
    }

    pub(in crate::gpu) fn transparent_z_write(&self) -> &[DrawBatch] {
        &self.batches[self.transparent_z_write..self.transparent]
    }

    pub(in crate::gpu) fn pre_oit_transparent(&self) -> &[DrawBatch] {
        &self.batches[self.transparent..self.post_oit_transparent]
    }

    pub(in crate::gpu) fn has_pre_oit_transparent(&self) -> bool {
        self.transparent < self.post_oit_transparent
    }

    pub(in crate::gpu) fn sorted_transparent(&self) -> &[DrawBatch] {
        &self.batches[self.post_oit_transparent..self.oit]
    }

    pub(in crate::gpu) fn has_sorted(&self) -> bool {
        self.transmission_writes_depth() || self.post_oit_transparent < self.oit
    }

    pub(in crate::gpu) fn oit(&self) -> &[DrawBatch] {
        &self.batches[self.oit..]
    }
}
