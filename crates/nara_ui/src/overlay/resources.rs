use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use fret_core::{AtlasRegion, TextureResolution, layout::ViewportMetrics};
use fret_data::{
    DataStore, UiValue,
    asset::{
        AssetUri,
        material::{MaterialGeneration, MaterialLayoutDigest},
    },
};
use fret_render::{AlphaMode, ColorTransfer, MaterialId, TextureId, UiSurface};
use fret_wgpu::{
    ExternalTextureDesc, MaterialDesc, PassTargetKey, TextureSamplerDesc, TextureTransaction,
    UiPassState, WgpuUiRenderer,
};
use nara_render_core::RenderPresentationStamp;
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError, wgpu};

use super::{BackdropFallback, SurfaceGpu, apply_renderer_policy, validation};
use crate::{
    UiDocument,
    document::{AtlasRegions, material_path},
    mounted_asset::{UiResources, ValidatedUiBundlePatch},
    surface::Surface,
};

#[cfg(any(test, target_family = "wasm"))]
mod browser;

#[derive(Clone, Copy)]
pub(super) struct RenderAdmission {
    pub(super) key: PassTargetKey,
    pub(super) budget: super::FretBudget,
    pub(super) settings: crate::UiTextRenderSettings,
    pub(super) attachment_size: [u32; 2],
    pub(super) viewport: [f32; 6],
    pub(super) surface: UiSurface,
    pub(super) metrics: ViewportMetrics,
    pub(super) custom_projection: bool,
    pub(super) stamp: RenderPresentationStamp,
    pub(super) elapsed: f32,
}

impl RenderAdmission {
    // Warmup takes the run mode but has no PrepareConfig. World Auto runs
    // always use the distance field selected for this prepare.
    pub(super) fn prewarm_mode(
        self,
        mode: fret_render::TextRenderMode,
    ) -> fret_render::TextRenderMode {
        use fret_render::TextRenderMode;
        if mode == TextRenderMode::Auto && matches!(self.surface, UiSurface::WorldSpace3D { .. }) {
            match self.settings.distance_field {
                crate::DistanceFieldMode::Mtsdf => TextRenderMode::Mtsdf,
                _ => TextRenderMode::Sdf,
            }
        } else {
            mode
        }
    }

    pub(super) fn config(
        self,
        fonts: &dyn fret_render::FontResolver,
    ) -> fret_wgpu::PrepareConfig<'_> {
        fret_wgpu::PrepareConfig::new()
            .with_fonts(fonts)
            .with_budget_preset(self.budget.preset)
            .with_distance_field_mode(self.settings.distance_field)
            .with_attachment_extent(self.attachment_size)
    }

    pub(super) fn allows_backdrop(self, renderer: &WgpuUiRenderer) -> bool {
        let backdrop = renderer.backdrop_capabilities();
        backdrop.supports_pass(self.key, self.attachment_size, self.viewport)
            && (!self.custom_projection || backdrop.supports_custom_projection)
    }

    pub(super) fn configure_state(self, state: &mut UiPassState) {
        let (encoding, display, white) = output_transfers(
            self.surface,
            self.key.color_format(),
            self.settings.coverage,
        );
        state.set_target_encoding(encoding);
        state.set_glyph_display_transfer(display);
        state.set_hdr_white_scale(white);
    }
}

fn output_transfers(
    surface: UiSurface,
    format: wgpu::TextureFormat,
    coverage: crate::UiGlyphCoveragePolicy,
) -> (ColorTransfer, ColorTransfer, f32) {
    let white = coverage.hdr_white_scale;
    let white = if white.is_finite() && white > 0.0 {
        white
    } else {
        1.0
    };
    match surface {
        // The consumer applies display compensation and HDR white on composition.
        UiSurface::Offscreen { .. } => (ColorTransfer::Linear, ColorTransfer::Linear, 1.0),
        UiSurface::WorldSpace3D { .. } => (
            ColorTransfer::Linear,
            coverage.world_display_transfer,
            white,
        ),
        UiSurface::ScreenOverlay { .. } => {
            let encoding = match format {
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm => {
                    ColorTransfer::Srgb
                }
                _ => ColorTransfer::Linear,
            };
            (encoding, coverage.screen_display_transfer, white)
        }
    }
}

#[derive(Default)]
pub(super) struct RenderResources {
    frames: Vec<FrameView>,
    retry_glyph_validation: bool,
    snapshot: Option<Arc<UiResources>>,
    targets: HashSet<PassTargetKey>,
    texture_count: u32,
    texture_bindings: BTreeMap<String, TextureId>,
    material_ids: BTreeMap<String, (MaterialId, MaterialGeneration)>,
    #[cfg(target_family = "wasm")]
    validating: Vec<browser::PendingResources>,
}

// RenderFramePacket owns input leases during encoding and the submission
// retains them through completion. Cache only the view identity here. A
// selected view must not be evicted by another binding in this same pass.
struct FrameView {
    key: (
        nara_render_core::gpu::GpuEpoch,
        nara_render_core::gpu::GpuAllocationId,
    ),
    id: TextureId,
    selected: bool,
}
struct StagedResources {
    reset_materials: bool,
    snapshot: Arc<UiResources>,
    targets: HashSet<PassTargetKey>,
    pipelines: Vec<StagedMaterial>,
    textures: Option<StagedTextures>,
    #[cfg(any(test, target_family = "wasm"))]
    renderer: Option<WgpuUiRenderer>,
}

struct StagedMaterial {
    target: PassTargetKey,
    name: String,
    pipeline: wgpu::RenderPipeline,
}

#[derive(Default)]
struct StagedTextures {
    views: Vec<wgpu::TextureView>,
    bindings: BTreeMap<String, TextureId>,
    regions: AtlasRegions,
}

impl StagedTextures {
    fn new(
        context: &mut RenderPassContext<'_>,
        current: &UiResources,
    ) -> Result<Self, WgpuRenderError> {
        let mut textures = Self::default();
        for (name, image) in &current.images {
            let id = textures.next_id()?;
            textures.bindings.insert(name.clone(), id);
            textures.views.push(context.sampled_image(image)?);
        }
        let mut sprite_bindings = Vec::new();
        for (name, atlas) in &current.atlases {
            let first = textures.next_id()?;
            for page in atlas.pages() {
                let image = current
                    .pages
                    .get(&page.image)
                    .ok_or(WgpuRenderError::InvalidTarget("missing Fret atlas page"))?;
                textures.next_id()?;
                textures.views.push(context.sampled_image(image)?);
            }
            textures.bindings.insert(name.clone(), first);
            for (sprite, region) in atlas.sprites() {
                let page = TextureId(first.0 + u32::from(region.page));
                let extent = atlas.pages()[usize::from(region.page)].size;
                let [u0, v0, u1, v1] = region.uv;
                let size = [
                    ((u1 - u0) * extent.width as f32).round().max(1.0) as u32,
                    ((v1 - v0) * extent.height as f32).round().max(1.0) as u32,
                ];
                let region = AtlasRegion {
                    uv: fret_render::UvRect { u0, v0, u1, v1 },
                    source_size: size,
                    trim_offset: [0, 0],
                    visible_size: size,
                    rotated: false,
                    nine_slice: region.nine_slice.map(|[left, right, top, bottom]| {
                        fret_render::NineSliceInsets {
                            left,
                            right,
                            top,
                            bottom,
                            inset_scale: 1.0,
                        }
                    }),
                };
                sprite_bindings.push((format!("{name}/{sprite}"), page, region));
            }
        }
        for (index, (name, page, region)) in sprite_bindings.into_iter().enumerate() {
            let id = static_texture_id(textures.views.len(), index)?;
            textures.bindings.insert(name, id);
            textures.regions.insert(id, (page, region));
        }
        Ok(textures)
    }

    fn next_id(&self) -> Result<TextureId, WgpuRenderError> {
        static_texture_id(self.views.len(), 0)
    }

    fn descriptors(&self) -> impl Iterator<Item = (TextureId, ExternalTextureDesc)> + '_ {
        (1..).zip(&self.views).map(|(id, view)| {
            (
                TextureId(id),
                ExternalTextureDesc::new(
                    view.clone(),
                    ColorTransfer::Linear,
                    AlphaMode::Straight,
                    TextureSamplerDesc::LINEAR,
                ),
            )
        })
    }

    fn stage(
        &self,
        transaction: &mut TextureTransaction<'_>,
        previous_count: u32,
    ) -> Result<(), WgpuRenderError> {
        for (id, desc) in self.descriptors() {
            transaction.stage(id, Some(desc)).map_err(validation)?;
        }
        for id in self.views.len() as u32..previous_count {
            transaction
                .stage(TextureId(id + 1), None)
                .map_err(validation)?;
        }
        Ok(())
    }
}

// Static descriptors and sprite aliases grow up from 1. Frame views grow
// down from MAX - 1. Reserve disjoint ranges even on 32-bit hosts.
fn static_texture_id(views: usize, offset: usize) -> Result<TextureId, WgpuRenderError> {
    views
        .checked_add(offset)
        .and_then(|i| i.checked_add(1))
        .and_then(|i| u32::try_from(i).ok())
        .filter(|&id| id <= u32::MAX / 2)
        .map(TextureId)
        .ok_or(WgpuRenderError::InvalidTarget("too many Fret textures"))
}

fn frame_texture_id(index: usize) -> Result<TextureId, WgpuRenderError> {
    u32::try_from(index)
        .ok()
        .and_then(|i| (u32::MAX - 1).checked_sub(i))
        .filter(|&id| id > u32::MAX / 2)
        .map(TextureId)
        .ok_or(WgpuRenderError::InvalidTarget(
            "too many Fret frame textures",
        ))
}

impl SurfaceGpu {
    pub(super) fn bind_frames(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        doc: &mut UiDocument,
    ) -> Result<(), WgpuRenderError> {
        let Some(snapshot) = &self.resources.snapshot else {
            return Ok(());
        };
        let cache = &mut self.resources.frames;
        let capacity = snapshot.frames.len().saturating_mul(3);
        for view in cache.iter_mut() {
            view.selected = false;
        }
        if cache.len() > capacity
            || cache
                .iter()
                .any(|v| v.key.0 != ctx.epoch || !v.key.1.is_live())
        {
            let mut tx = self.renderer.texture_transaction();
            for v in cache.iter() {
                tx.stage(v.id, None).map_err(validation)?;
            }
            tx.commit().map_err(validation)?;
            cache.clear();
        }
        for (name, &handle) in &snapshot.frames {
            let Some(out) = ctx.frame_image_output(handle) else {
                publish_texture(doc.data_mut(), name, TextureResolution::Loading);
                continue;
            };
            let key = (ctx.epoch, out.allocation_id());
            let index = if let Some(i) = cache.iter().position(|v| v.key == key) {
                i
            } else {
                let i = if cache.len() < capacity {
                    cache.len()
                } else {
                    cache
                        .iter()
                        .position(|v| !v.selected)
                        .ok_or(WgpuRenderError::TargetsBusy)?
                };
                let id = frame_texture_id(i)?;
                let desc = ExternalTextureDesc::new(
                    out.native_view()
                        .ok_or(WgpuRenderError::TargetsBusy)?
                        .clone(),
                    ColorTransfer::Linear,
                    AlphaMode::Premultiplied,
                    TextureSamplerDesc::LINEAR,
                );
                let mut tx = self.renderer.texture_transaction();
                tx.stage(id, Some(desc)).map_err(validation)?;
                tx.commit().map_err(validation)?;
                snapshot
                    .frame_registrations
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let v = FrameView {
                    key,
                    id,
                    selected: false,
                };
                if i == cache.len() {
                    cache.push(v)
                } else {
                    cache[i] = v
                }
                i
            };
            let entry = &mut cache[index];
            entry.selected = true;
            publish_texture(doc.data_mut(), name, TextureResolution::Ready(entry.id));
        }
        Ok(())
    }
    pub(super) fn update_resources(
        &mut self,
        context: &mut RenderPassContext<'_>,
        admission: RenderAdmission,
        surface: &mut Surface,
        prepare_layout: bool,
    ) -> Result<(), WgpuRenderError> {
        let key = admission.key;
        #[cfg(target_family = "wasm")]
        self.resources.validating.retain(|pending| {
            pending.matches_snapshot(surface.document.resources())
                || surface
                    .pending_patch
                    .as_ref()
                    .is_some_and(|patch| pending.matches_snapshot(&patch.resources))
        });

        let had_patch = surface.pending_patch.is_some();
        if prepare_layout && let Some(patch) = &surface.pending_patch {
            match self
                .resources
                .stage(&self.renderer, context, admission, &patch.resources)
            {
                Ok(mut staged) => {
                    // Keep the original patch pending until validation is conclusive.
                    let patch = patch.clone();
                    let previous = surface.document.contract_revision();
                    let result = patch
                        .validate(&surface.document, validation, |candidate| {
                            self.validate_candidate(context, admission, candidate, staged.as_mut())
                        })
                        .and_then(|validated| {
                            self.publish_resources(&mut surface.document, staged, Some(validated))
                        });
                    // The render pass cannot borrow the ECS world. Wake the projection and
                    // diagnostic systems at this same frame's cleanup after a committed reload.
                    if !matches!(result, Err(WgpuRenderError::TargetsBusy)) {
                        surface.pending_patch = None;
                        surface.notify_gpu_contract(previous);
                        surface.reload_error = result.err().map(|error| error.to_string());
                    }
                }
                Err(WgpuRenderError::TargetsBusy) => {}
                Err(error) => {
                    surface.pending_patch = None;
                    surface.reload_error = Some(error.to_string());
                }
            }
        }
        let document = &mut surface.document;
        // A world panel shares its draw list across the views of a submission. Later views can
        // add pipelines for the published resources while the next revision waits for layout.
        let published = self
            .resources
            .snapshot
            .as_ref()
            .filter(|_| !prepare_layout)
            .cloned();
        let current = published.as_ref().unwrap_or_else(|| document.resources());
        let replacing = self
            .resources
            .snapshot
            .as_ref()
            .is_some_and(|old| !old.same_static_resources(current));
        let result = self
            .resources
            .stage(&self.renderer, context, admission, current)
            .and_then(|mut staged| {
                if replacing {
                    let mut candidate = document.detached().map_err(validation)?;
                    self.validate_candidate(context, admission, &mut candidate, staged.as_mut())?;
                }
                self.publish_resources(document, staged, None)
            });
        match result {
            Ok(()) => {
                if replacing && !had_patch {
                    surface.reload_error = None;
                }
                Ok(())
            }
            Err(WgpuRenderError::TargetsBusy) if self.resources.targets.contains(&key) => Ok(()),
            Err(
                error @ (WgpuRenderError::Validation(_)
                | WgpuRenderError::InvalidTarget(_)
                | WgpuRenderError::Capacity(_)),
            ) if replacing => {
                if let Some(previous) = &self.resources.snapshot {
                    document.replace_resources(Arc::clone(previous));
                }
                surface.reload_error = Some(error.to_string());
                let staged = self.resources.stage(
                    &self.renderer,
                    context,
                    admission,
                    document.resources(),
                )?;
                self.publish_resources(document, staged, None)
            }
            Err(error) => Err(error),
        }
    }

    fn validate_candidate(
        &mut self,
        context: &RenderPassContext<'_>,
        admission: RenderAdmission,
        candidate: &mut UiDocument,
        staged: Option<&mut StagedResources>,
    ) -> Result<(), WgpuRenderError> {
        if let Some(textures) = staged
            .as_deref()
            .and_then(|staged| staged.textures.as_ref())
        {
            self.resources.project_textures(candidate, textures);
        } else {
            for (name, &id) in &self.resources.texture_bindings {
                publish_texture(candidate.data_mut(), name, TextureResolution::Ready(id));
            }
            for (name, &(id, _)) in &self.resources.material_ids {
                publish_material(candidate.data_mut(), name, id)?;
            }
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(staged) = staged
            .as_deref()
            .filter(|staged| !staged.pipelines.is_empty())
        {
            let mut renderer = admission
                .budget
                .create_renderer(context.device, context.adapter)?;
            apply_renderer_policy(
                context.device,
                &mut renderer,
                admission.settings,
                admission.budget,
            );
            let pipelines = validate_custom_pipeline(context.device, || {
                staged.create_pipelines(context.device, renderer.material_layout())
            })?;
            for (name, id) in register_pipelines(&mut renderer, &pipelines) {
                publish_material(candidate.data_mut(), name, id)?;
            }
            return validate_prepared(
                &mut renderer,
                context.queue,
                admission,
                candidate,
                staged.textures.as_ref(),
                0,
            );
        }
        #[cfg(target_family = "wasm")]
        if let Some(staged) = staged
            && let Some(renderer) = &mut staged.renderer
        {
            apply_renderer_policy(
                context.device,
                renderer,
                admission.settings,
                admission.budget,
            );
            for (name, id) in register_pipelines(renderer, &staged.pipelines) {
                publish_material(candidate.data_mut(), name, id)?;
            }
            return validate_prepared(renderer, context.queue, admission, candidate, None, 0);
        }
        #[cfg(not(target_family = "wasm"))]
        let textures = staged.and_then(|staged| staged.textures.as_ref());
        #[cfg(target_family = "wasm")]
        let textures = None;
        // A failed probe leaves the live pass drawable. On retry, retire its prepared
        // pins before checking capacity again. The encoder still owns any in-flight leases.
        if std::mem::take(&mut self.resources.retry_glyph_validation) {
            self.renderer.purge_vram(&mut self.states, false);
            self.wakes.reset_stalls();
        }
        let result = validate_prepared(
            &mut self.renderer,
            context.queue,
            admission,
            candidate,
            textures,
            self.resources.texture_count,
        );
        if matches!(result, Err(WgpuRenderError::TargetsBusy)) {
            self.resources.retry_glyph_validation = true;
            self.wakes.after_submit(context);
        }
        result
    }

    fn publish_resources(
        &mut self,
        document: &mut UiDocument,
        staged: Option<StagedResources>,
        patch: Option<ValidatedUiBundlePatch>,
    ) -> Result<(), WgpuRenderError> {
        let patch_document = |document: &mut UiDocument| {
            if let Some(patch) = patch {
                patch.commit(document).map_err(validation)?;
            }
            Ok(())
        };
        let Some(staged) = staged else {
            return patch_document(document);
        };
        #[cfg(any(test, target_family = "wasm"))]
        let mut staged = staged;
        #[cfg(any(test, target_family = "wasm"))]
        if let Some(mut renderer) = staged.renderer.take() {
            // Settings may have changed while browser validation was pending.
            apply_renderer_policy(
                &self.device,
                &mut renderer,
                self.applied_settings,
                self.budget,
            );

            patch_document(document)?;
            // The old renderer drops its entire texture registry. Its IDs
            // cannot be unregistered on (or reused with) the new renderer.
            self.renderer = renderer;
            self.resources.frames.clear();
            self.prewarm = None;
            self.wakes = Default::default();
            self.states.clear();
            self.prepared_targets = 0;
            self.target_slots.clear();
            return self.resources.install(&mut self.renderer, document, staged);
        }
        if let Some(textures) = &staged.textures {
            let mut transaction = self.renderer.texture_transaction();
            textures.stage(&mut transaction, self.resources.texture_count)?;
            patch_document(document)?;
            transaction.commit().map_err(validation)?;
        } else {
            patch_document(document)?;
        }
        self.resources.install(&mut self.renderer, document, staged)
    }
}

impl RenderResources {
    fn project_textures(&self, document: &mut UiDocument, textures: &StagedTextures) {
        if let Some(old) = &self.snapshot {
            for name in old.frames.keys() {
                publish_texture(document.data_mut(), name, TextureResolution::Loading)
            }
        }
        for name in self.texture_bindings.keys() {
            if !textures.bindings.contains_key(name) {
                publish_texture(document.data_mut(), name, TextureResolution::Loading);
            }
        }
        document.set_atlas_regions(textures.regions.clone());
        for (name, &id) in &textures.bindings {
            publish_texture(document.data_mut(), name, TextureResolution::Ready(id));
        }
    }
    // A frame rotation needs bind_frames only. Do this before preparing any
    // texture descriptors, atlases or material pipelines.
    fn refresh_frames(&mut self, current: &Arc<UiResources>, target: PassTargetKey) -> bool {
        let Some(previous) = &self.snapshot else {
            return false;
        };
        if !previous.same_static_resources(current) {
            return false;
        }
        if !Arc::ptr_eq(&previous.frame_version, &current.frame_version) {
            self.snapshot = Some(current.clone());
        }
        self.targets.contains(&target)
    }
    fn stage(
        &mut self,
        renderer: &WgpuUiRenderer,
        context: &mut RenderPassContext<'_>,
        admission: RenderAdmission,
        current: &Arc<UiResources>,
    ) -> Result<Option<StagedResources>, WgpuRenderError> {
        let target = admission.key;
        if self.refresh_frames(current, target) {
            return Ok(None);
        }
        let previous = self.snapshot.as_ref();
        let textures_changed =
            previous.is_none_or(|old| !Arc::ptr_eq(&old.texture_version, &current.texture_version));
        // Only the asynchronous WebGPU validation path stages textures on
        // a candidate renderer (see PendingResources::new). Its layout
        // invalidates all material IDs, even when shader sources match.
        let reset_materials = (cfg!(target_family = "wasm") && textures_changed)
            || previous
                .is_none_or(|old| !Arc::ptr_eq(&old.material_version, &current.material_version));
        let mut targets = material_targets(renderer, target);
        if reset_materials {
            // A revision is shared by all views, including the targets already using these shaders.
            targets.extend(self.targets.iter().copied());
        } else {
            targets.retain(|key| !self.targets.contains(key));
        }
        #[cfg(target_family = "wasm")]
        {
            if let Some(index) = self
                .validating
                .iter()
                .position(|pending| pending.matches_snapshot(current) && pending.targets == targets)
            {
                let pending = self.validating.swap_remove(index);
                return self.poll_validation(context, pending, current);
            }
            self.validating.retain(|pending| {
                !pending.matches_snapshot(current) || !pending.targets.is_subset(&targets)
            });
        }
        let textures = textures_changed
            .then(|| StagedTextures::new(context, current))
            .transpose()?;
        let staged = StagedResources {
            reset_materials,
            snapshot: Arc::clone(current),
            targets,
            pipelines: Vec::new(),
            textures,
            #[cfg(any(test, target_family = "wasm"))]
            renderer: None,
        };
        #[cfg(not(target_family = "wasm"))]
        {
            let mut staged = staged;
            if !current.shaders.is_empty() {
                staged.pipelines = validate_custom_pipeline(context.device, || {
                    staged.create_pipelines(context.device, renderer.material_layout())
                })?;
            }
            Ok(Some(staged))
        }
        #[cfg(target_family = "wasm")]
        {
            let pending = browser::PendingResources::new(staged, renderer, context, admission)?;
            self.poll_validation(context, pending, current)
        }
    }

    fn install(
        &mut self,
        renderer: &mut WgpuUiRenderer,
        document: &mut UiDocument,
        staged: StagedResources,
    ) -> Result<(), WgpuRenderError> {
        let StagedResources {
            reset_materials,
            snapshot,
            targets,
            pipelines,
            textures,
            #[cfg(any(test, target_family = "wasm"))]
                renderer: _,
        } = staged;
        if reset_materials {
            for (name, (id, generation)) in std::mem::take(&mut self.material_ids) {
                let data = document.data_mut();
                let _ = data.material_registry_mut().retire(id, generation);
                if !snapshot.shaders.contains_key(&name) {
                    #[cfg(not(target_family = "wasm"))]
                    let _ = renderer.unregister_material(id);
                    let path = material_path(data, &name);
                    let _ = data.set(path, UiValue::I64(0));
                }
            }
            self.targets.clear();
        }
        if let Some(textures) = textures {
            self.project_textures(document, &textures);
            self.texture_count = textures.views.len() as u32;
            self.texture_bindings = textures.bindings;
            #[cfg(target_family = "wasm")]
            self.validating.clear();
        }
        for (name, id) in register_pipelines(renderer, &pipelines) {
            if !self.material_ids.contains_key(name) {
                let generation = publish_material(document.data_mut(), name, id)?;
                self.material_ids.insert(name.to_owned(), (id, generation));
            }
        }
        self.targets.extend(targets);
        self.snapshot = Some(snapshot);
        Ok(())
    }
}

impl StagedMaterial {
    fn register(&self, renderer: &mut WgpuUiRenderer) -> MaterialId {
        renderer.register_material(
            &self.name,
            MaterialDesc::new(self.target, self.pipeline.clone())
                .with_shader_clipping(true)
                .with_batching(true),
        )
    }
}

fn validate_prepared(
    renderer: &mut WgpuUiRenderer,
    queue: &wgpu::Queue,
    admission: RenderAdmission,
    candidate: &mut UiDocument,
    textures: Option<&StagedTextures>,
    previous: u32,
) -> Result<(), WgpuRenderError> {
    use fret_wgpu::GlyphAtlasPressure;
    let guard = super::glyphs::GlyphQuota::override_for(
        renderer,
        admission.settings,
        std::num::NonZeroU32::MAX,
    );
    let mut transaction = guard.renderer.texture_transaction();
    if let Some(textures) = textures {
        textures.stage(&mut transaction, previous)?;
    }
    candidate
        .prepare_render_frame(
            admission.metrics,
            admission.surface,
            admission.elapsed,
            admission.stamp,
        )
        .map_err(validation)?;
    let mut state = transaction.create_pass_state();
    let mut fallback = BackdropFallback::default();
    admission.configure_state(&mut state);
    let list = fallback.draw_list(
        candidate.draw_list(),
        admission.allows_backdrop(&transaction),
    );
    let mut deferred = super::atlas::DeferredGlyphs::default();
    let list = if super::atlas::drawable(admission.settings) {
        list
    } else {
        deferred.without_text(list)
    };
    transaction
        .prepare_with(
            &mut state,
            queue,
            list,
            admission.key,
            admission.surface,
            admission.config(candidate.fonts()),
        )
        .map_err(validation)?;
    if state.has_budget_dropped_glyphs() {
        return Err(validation("Fret reload exceeded glyph atlas budget"));
    }
    match state.glyph_atlas_pressure() {
        GlyphAtlasPressure::None => Ok(()),
        GlyphAtlasPressure::WorkQuota => {
            Err(validation("Fret reload exceeded glyph validation capacity"))
        }
        GlyphAtlasPressure::AwaitingSubmit | GlyphAtlasPressure::PinnedByPeer => {
            Err(WgpuRenderError::TargetsBusy)
        }
        _ => Err(validation("Fret reload exceeded glyph atlas budget")),
    }
}

fn material_targets(renderer: &WgpuUiRenderer, target: PassTargetKey) -> HashSet<PassTargetKey> {
    // Layer passes and backdrop replay may draw the same material with different attachments.
    let prefix = PassTargetKey::new(target.color_format()).with_cull_mode(target.cull_mode());
    let mut targets = HashSet::from([target, prefix]);
    if let Some(layer) = renderer.isolated_layer_target() {
        // Compact SDR can switch formats without a static resource revision.
        targets.insert(layer);
        targets.insert(PassTargetKey::new(wgpu::TextureFormat::Rgba8UnormSrgb));
    }
    targets
}

impl StagedResources {
    fn create_pipelines(
        &self,
        device: &wgpu::Device,
        material_layout: &wgpu::BindGroupLayout,
    ) -> Vec<StagedMaterial> {
        self.targets
            .iter()
            .flat_map(|&target| {
                self.snapshot
                    .shaders
                    .iter()
                    .map(move |(name, shader)| StagedMaterial {
                        target,
                        name: name.clone(),
                        pipeline: material_pipeline(
                            material_layout,
                            device,
                            target,
                            name,
                            shader.wgsl(),
                        ),
                    })
            })
            .collect()
    }
}

fn register_pipelines<'a>(
    renderer: &mut WgpuUiRenderer,
    pipelines: &'a [StagedMaterial],
) -> BTreeMap<&'a str, MaterialId> {
    pipelines
        .iter()
        .map(|pipeline| (pipeline.name.as_str(), pipeline.register(renderer)))
        .collect()
}

fn publish_material(
    data: &mut DataStore,
    name: &str,
    id: MaterialId,
) -> Result<MaterialGeneration, WgpuRenderError> {
    let path = material_path(data, name);
    let layout = MaterialLayoutDigest::from_uniforms(&[]).map_err(validation)?;
    let generation = data
        .material_registry_mut()
        .register(id, layout)
        .map_err(validation)?;
    data.set_registered_material(path, id, generation)
        .map_err(validation)?;
    Ok(generation)
}

fn publish_texture(data: &mut DataStore, name: &str, resolution: TextureResolution) {
    if let Ok(uri) = AssetUri::new(name) {
        let _ = data.set_texture_resolution(&uri, resolution);
    }
}

fn material_pipeline(
    material_layout: &wgpu::BindGroupLayout,
    device: &wgpu::Device,
    target: PassTargetKey,
    name: &str,
    source: &str,
) -> wgpu::RenderPipeline {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(name),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(name),
        bind_group_layouts: &[Some(material_layout)],
        immediate_size: 0,
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(name),
        layout: Some(&layout),
        vertex: wgpu::VertexState {
            module: &module,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            cull_mode: target.cull_mode(),
            ..Default::default()
        },
        depth_stencil: target.depth_stencil(),
        multisample: wgpu::MultisampleState {
            count: target.sample_count(),
            ..Default::default()
        },
        fragment: Some(wgpu::FragmentState {
            module: &module,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: target.color_format(),
                blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/render_resources.rs"]
mod tests;

#[test]
fn static_sprite_and_frame_ids_never_alias_or_wrap() {
    let middle = (u32::MAX / 2) as usize;
    assert_eq!(static_texture_id(0, 0).unwrap(), TextureId(1));
    assert_eq!(frame_texture_id(0).unwrap(), TextureId(u32::MAX - 1));
    assert_eq!(
        static_texture_id(middle - 2, 1).unwrap().0 + 1,
        frame_texture_id(middle - 1).unwrap().0
    );
    assert!(static_texture_id(middle, 0).is_err());
    assert!(static_texture_id(usize::MAX, 1).is_err());
    assert!(frame_texture_id(middle).is_err());
    assert!(frame_texture_id(usize::MAX).is_err());
}
