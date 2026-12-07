use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use fret_core::{AtlasRegion, layout::ViewportMetrics};
use fret_data::{DataStore, UiValue};
use fret_render::{AlphaMode, ColorTransfer, MaterialId, TextureId, UiSurface, font_resolver};
use fret_wgpu::{
    ExternalTextureDesc, MaterialDesc, PassTargetKey, TextureSamplerDesc, TextureTransaction,
    UiPassState, WgpuUiRenderer,
};
use nara_render_core::RenderPresentationStamp;
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError, wgpu};

use super::{BackdropFallback, SurfaceGpu, validation};
use crate::{
    UiDocument,
    document::AtlasRegions,
    mounted_asset::{UiBundlePatch, UiResources},
    surface::Surface,
};

#[cfg(target_family = "wasm")]
mod browser;

#[derive(Clone, Copy)]
pub(super) struct RenderAdmission {
    pub(super) key: PassTargetKey,
    pub(super) attachment_size: [u32; 2],
    pub(super) viewport: [f32; 6],
    pub(super) surface: UiSurface,
    pub(super) metrics: ViewportMetrics,
    pub(super) custom_projection: bool,
    pub(super) stamp: RenderPresentationStamp,
    pub(super) elapsed: f32,
}

impl RenderAdmission {
    pub(super) fn allows_backdrop(self, renderer: &WgpuUiRenderer) -> bool {
        let backdrop = renderer.backdrop_capabilities();
        backdrop.supports_pass(self.key, self.attachment_size, self.viewport)
            && (!self.custom_projection || backdrop.supports_custom_projection)
    }

    pub(super) fn configure_state(self, state: &mut UiPassState) {
        state.set_target_encoding(match self.key.color_format() {
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm => {
                ColorTransfer::Srgb
            }
            _ => ColorTransfer::Linear,
        });
        state.set_glyph_display_transfer(ColorTransfer::Srgb);
    }
}

#[derive(Default)]
pub(super) struct RenderResources {
    snapshot: Option<Arc<UiResources>>,
    targets: HashSet<PassTargetKey>,
    texture_count: u32,
    texture_bindings: BTreeMap<String, TextureId>,
    material_ids: BTreeMap<String, MaterialId>,
    #[cfg(target_family = "wasm")]
    validating: Vec<browser::PendingResources>,
}

struct StagedResources {
    snapshot: Arc<UiResources>,
    targets: HashSet<PassTargetKey>,
    pipelines: Vec<StagedMaterial>,
    textures: Option<StagedTextures>,
    #[cfg(target_family = "wasm")]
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
            let id = u32::try_from(textures.views.len() + index + 1)
                .map(TextureId)
                .map_err(|_| WgpuRenderError::InvalidTarget("too many Fret atlas sprites"))?;
            textures.bindings.insert(name, id);
            textures.regions.insert(id, (page, region));
        }
        Ok(textures)
    }

    fn next_id(&self) -> Result<TextureId, WgpuRenderError> {
        u32::try_from(self.views.len() + 1)
            .map(TextureId)
            .map_err(|_| WgpuRenderError::InvalidTarget("too many Fret textures"))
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

impl SurfaceGpu {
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
                .stage(&self.renderer, context, key, &patch.resources)
            {
                Ok(mut staged) => {
                    let patch = surface
                        .pending_patch
                        .take()
                        .expect("staged the pending patch");
                    let result = self
                        .validate_candidate(
                            context,
                            admission,
                            &surface.document,
                            staged.as_mut(),
                            Some(&patch),
                        )
                        .and_then(|()| {
                            self.publish_resources(&mut surface.document, staged, Some(patch))
                        });
                    surface.reload_error = result.err().map(|error| error.to_string());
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
            .is_some_and(|old| !Arc::ptr_eq(old, current));
        let result = self
            .resources
            .stage(&self.renderer, context, key, current)
            .and_then(|mut staged| {
                if replacing {
                    self.validate_candidate(context, admission, document, staged.as_mut(), None)?;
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
                let staged =
                    self.resources
                        .stage(&self.renderer, context, key, document.resources())?;
                self.publish_resources(document, staged, None)
            }
            Err(error) => Err(error),
        }
    }

    fn validate_candidate(
        &mut self,
        context: &RenderPassContext<'_>,
        admission: RenderAdmission,
        document: &UiDocument,
        staged: Option<&mut StagedResources>,
        patch: Option<&UiBundlePatch>,
    ) -> Result<(), WgpuRenderError> {
        let mut candidate = match patch {
            Some(patch) => document.patch_candidate(patch.blueprint.clone()),
            None => document.detached(),
        }
        .map_err(validation)?;
        if let Some(patch) = patch {
            candidate.replace_resources(Arc::clone(&patch.resources));
        }
        if let Some(textures) = staged
            .as_deref()
            .and_then(|staged| staged.textures.as_ref())
        {
            self.resources.project_textures(&mut candidate, textures);
        } else {
            for (name, &id) in &self.resources.texture_bindings {
                set(candidate.data_mut(), name, UiValue::Texture(id));
            }
            for (name, &id) in &self.resources.material_ids {
                set(candidate.data_mut(), name, UiValue::I64(i64::from(id.0)));
            }
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(staged) = staged
            .as_deref()
            .filter(|staged| !staged.pipelines.is_empty())
        {
            let mut renderer =
                WgpuUiRenderer::new(context.device, context.adapter).map_err(validation)?;
            let pipelines = validate_custom_pipeline(context.device, || {
                staged.create_pipelines(context.device, renderer.material_layout())
            })?;
            for pipeline in pipelines {
                let id = pipeline.register(&mut renderer);
                set(
                    candidate.data_mut(),
                    &pipeline.name,
                    UiValue::I64(i64::from(id.0)),
                );
            }
            let mut transaction = renderer.texture_transaction();
            if let Some(textures) = &staged.textures {
                textures.stage(&mut transaction, 0)?;
            }
            return validate_prepared(&mut transaction, context.queue, admission, &mut candidate);
        }
        #[cfg(target_family = "wasm")]
        if let Some(staged) = staged
            && let Some(renderer) = &mut staged.renderer
        {
            for pipeline in &staged.pipelines {
                let id = pipeline.register(renderer);
                set(
                    candidate.data_mut(),
                    &pipeline.name,
                    UiValue::I64(i64::from(id.0)),
                );
            }
            return validate_prepared(
                &mut renderer.texture_transaction(),
                context.queue,
                admission,
                &mut candidate,
            );
        }
        let mut transaction = self.renderer.texture_transaction();
        #[cfg(not(target_family = "wasm"))]
        if let Some(textures) = staged.and_then(|staged| staged.textures.as_ref()) {
            textures.stage(&mut transaction, self.resources.texture_count)?;
        }
        validate_prepared(&mut transaction, context.queue, admission, &mut candidate)
    }

    fn publish_resources(
        &mut self,
        document: &mut UiDocument,
        staged: Option<StagedResources>,
        patch: Option<UiBundlePatch>,
    ) -> Result<(), WgpuRenderError> {
        let patch_document = |document: &mut UiDocument| {
            if let Some(patch) = patch {
                document.patch(patch.blueprint).map_err(validation)?;
                document.replace_resources(patch.resources);
            }
            Ok(())
        };
        let Some(staged) = staged else {
            return patch_document(document);
        };
        #[cfg(target_family = "wasm")]
        let mut staged = staged;
        #[cfg(target_family = "wasm")]
        if let Some(renderer) = staged.renderer.take() {
            patch_document(document)?;
            self.renderer = renderer;
            self.states.clear();
            self.prepared_targets = 0;
            self.target_slots.clear();
            self.resources.install(&mut self.renderer, document, staged);
            return Ok(());
        }
        if let Some(textures) = &staged.textures {
            let mut transaction = self.renderer.texture_transaction();
            textures.stage(&mut transaction, self.resources.texture_count)?;
            patch_document(document)?;
            transaction.commit().map_err(validation)?;
        } else {
            patch_document(document)?;
        }
        self.resources.install(&mut self.renderer, document, staged);
        Ok(())
    }
}

impl RenderResources {
    fn project_textures(&self, document: &mut UiDocument, textures: &StagedTextures) {
        for name in self.texture_bindings.keys() {
            if !textures.bindings.contains_key(name) {
                set(document.data_mut(), name, UiValue::Null);
            }
        }
        document.set_atlas_regions(textures.regions.clone());
        for (name, &id) in &textures.bindings {
            set(document.data_mut(), name, UiValue::Texture(id));
        }
    }
    fn stage(
        &mut self,
        renderer: &WgpuUiRenderer,
        context: &mut RenderPassContext<'_>,
        target: PassTargetKey,
        current: &Arc<UiResources>,
    ) -> Result<Option<StagedResources>, WgpuRenderError> {
        let changed = self
            .snapshot
            .as_ref()
            .is_none_or(|snapshot| !Arc::ptr_eq(snapshot, current));
        if !changed && self.targets.contains(&target) {
            return Ok(None);
        }
        // Layer passes and backdrop replay may draw the same material with different attachments.
        let prefix = PassTargetKey::new(target.color_format()).with_cull_mode(target.cull_mode());
        let mut targets = HashSet::from([target, prefix]);
        targets.extend(renderer.isolated_layer_target());
        if changed {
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
                return self.poll_validation(context, pending);
            }
            self.validating.retain(|pending| {
                !pending.matches_snapshot(current) || !pending.targets.is_subset(&targets)
            });
        }
        let textures = changed
            .then(|| StagedTextures::new(context, current))
            .transpose()?;
        let staged = StagedResources {
            snapshot: Arc::clone(current),
            targets,
            pipelines: Vec::new(),
            textures,
            #[cfg(target_family = "wasm")]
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
            let pending = browser::PendingResources::new(staged, renderer, context)?;
            self.poll_validation(context, pending)
        }
    }

    fn install(
        &mut self,
        renderer: &mut WgpuUiRenderer,
        document: &mut UiDocument,
        staged: StagedResources,
    ) {
        let StagedResources {
            snapshot,
            targets,
            pipelines,
            textures,
            #[cfg(target_family = "wasm")]
                renderer: _,
        } = staged;
        if let Some(textures) = textures {
            self.material_ids.retain(|name, id| {
                if snapshot.shaders.contains_key(name) {
                    true
                } else {
                    let _ = renderer.unregister_material(*id);
                    set(document.data_mut(), name, UiValue::Null);
                    false
                }
            });
            self.project_textures(document, &textures);
            self.texture_count = textures.views.len() as u32;
            self.texture_bindings = textures.bindings;
            self.targets.clear();
            #[cfg(target_family = "wasm")]
            self.validating.clear();
        }
        for pipeline in pipelines {
            let material = pipeline.register(renderer);
            let name = pipeline.name;
            if self.material_ids.get(&name) != Some(&material) {
                set(
                    document.data_mut(),
                    &name,
                    UiValue::I64(i64::from(material.0)),
                );
                self.material_ids.insert(name, material);
            }
        }
        self.targets.extend(targets);
        self.snapshot = Some(snapshot);
    }
}

impl StagedMaterial {
    fn register(&self, renderer: &mut WgpuUiRenderer) -> MaterialId {
        renderer.register_material(
            &self.name,
            MaterialDesc {
                target: self.target,
                pipeline: self.pipeline.clone(),
                shader_clipped: true,
                batchable: true,
                extra_layouts: [None; 3],
            },
        )
    }
}

fn validate_prepared(
    transaction: &mut TextureTransaction<'_>,
    queue: &wgpu::Queue,
    admission: RenderAdmission,
    candidate: &mut UiDocument,
) -> Result<(), WgpuRenderError> {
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
        admission.allows_backdrop(transaction),
    );
    transaction
        .prepare_with_resolver(
            &mut state,
            queue,
            list,
            admission.key,
            admission.surface,
            &font_resolver(|id| candidate.font(id)),
        )
        .map_err(validation)?;
    Ok(())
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

fn set(data: &mut DataStore, name: &str, value: UiValue) {
    let path = data.path(&format!("$asset::{name}"));
    let _ = data.set(path, value);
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
mod tests;
