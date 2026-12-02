use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use fret_data::{DataStore, UiValue};
use fret_render::{AlphaMode, ColorTransfer, MaterialId, TextureId};
use fret_wgpu::{
    ExternalTextureDesc, MaterialDesc, PassTargetKey, TextureSamplerDesc, WgpuUiRenderer,
};
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError, validate_custom_pipeline, wgpu};

use crate::{UiDocument, document::AtlasRegions, mounted_asset::UiResources};

#[derive(Default)]
pub(super) struct RenderResources {
    snapshot: Option<Arc<UiResources>>,
    targets: HashSet<PassTargetKey>,
    texture_count: u32,
    material_ids: BTreeMap<String, MaterialId>,
}

pub(super) struct StagedResources {
    snapshot: Arc<UiResources>,
    targets: Vec<StagedTarget>,
    textures: Option<StagedTextures>,
}

struct StagedTarget {
    key: PassTargetKey,
    pipelines: Vec<(String, wgpu::RenderPipeline)>,
}

#[derive(Default)]
struct StagedTextures {
    views: Vec<wgpu::TextureView>,
    bindings: Vec<(String, TextureId)>,
    regions: AtlasRegions,
}

impl StagedTextures {
    fn next_id(&self) -> Result<TextureId, WgpuRenderError> {
        u32::try_from(self.views.len() + 1)
            .map(TextureId)
            .map_err(|_| WgpuRenderError::InvalidTarget("too many Fret textures"))
    }
}

impl RenderResources {
    pub(super) fn stage(
        &self,
        renderer: &WgpuUiRenderer,
        context: &mut RenderPassContext<'_>,
        target: PassTargetKey,
        current: &Arc<UiResources>,
    ) -> Result<Option<StagedResources>, WgpuRenderError> {
        let changed = self
            .snapshot
            .as_ref()
            .is_none_or(|snapshot| !Arc::ptr_eq(snapshot, current));
        // Layer passes and backdrop replay can draw the same material with different attachments.
        let prefix = PassTargetKey::new(target.color_format()).with_cull_mode(target.cull_mode());
        let mut targets = Vec::<StagedTarget>::new();
        for key in [Some(target), renderer.isolated_layer_target(), Some(prefix)]
            .into_iter()
            .flatten()
        {
            if (!changed && self.targets.contains(&key))
                || targets.iter().any(|entry| entry.key == key)
            {
                continue;
            }
            let pipelines = current
                .shaders
                .iter()
                .map(|(name, shader)| {
                    let pipeline =
                        material_pipeline(renderer, context.device, key, name, shader.wgsl())?;
                    Ok((name.clone(), pipeline))
                })
                .collect::<Result<Vec<_>, WgpuRenderError>>()?;
            targets.push(StagedTarget { key, pipelines });
        }
        if !changed && targets.is_empty() {
            return Ok(None);
        }
        let textures = if changed {
            let mut textures = StagedTextures::default();
            for (name, image) in &current.images {
                textures.bindings.push((name.clone(), textures.next_id()?));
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
                textures.bindings.push((name.clone(), first));
                for (sprite, region) in atlas.sprites() {
                    let page = TextureId(first.0 + u32::from(region.page));
                    sprite_bindings.push((format!("{name}/{sprite}"), page, region));
                }
            }
            for (index, (name, page, region)) in sprite_bindings.into_iter().enumerate() {
                let id = u32::try_from(textures.views.len() + index + 1)
                    .map(TextureId)
                    .map_err(|_| WgpuRenderError::InvalidTarget("too many Fret atlas sprites"))?;
                textures.bindings.push((name, id));
                textures.regions.insert(id, (page, region));
            }
            Some(textures)
        } else {
            None
        };
        Ok(Some(StagedResources {
            snapshot: Arc::clone(current),
            targets,
            textures,
        }))
    }

    pub(super) fn apply(
        &mut self,
        renderer: &mut WgpuUiRenderer,
        document: &mut UiDocument,
        staged: StagedResources,
    ) {
        let StagedResources {
            snapshot,
            targets,
            textures,
        } = staged;
        if let Some(textures) = textures {
            document.set_atlas_regions(textures.regions);
            for (name, id) in textures.bindings {
                set(document.data_mut(), &name, UiValue::Texture(id));
            }
            let mut texture_count = 0;
            for view in textures.views {
                texture_count += 1;
                renderer.register_external_texture(TextureId(texture_count), texture_desc(view));
            }
            for id in texture_count..self.texture_count {
                let _ = renderer.unregister_external_texture(TextureId(id + 1));
            }
            self.texture_count = texture_count;
            self.targets.clear();
            self.material_ids.retain(|name, id| {
                if snapshot.shaders.contains_key(name) {
                    true
                } else {
                    let _ = renderer.unregister_material(*id);
                    false
                }
            });
        }
        for StagedTarget { key, pipelines } in targets {
            for (name, pipeline) in pipelines {
                let material = renderer.register_material(
                    &name,
                    MaterialDesc {
                        target: key,
                        pipeline,
                        shader_clipped: true,
                        batchable: true,
                        extra_layouts: [None; 3],
                    },
                );
                if let std::collections::btree_map::Entry::Vacant(entry) =
                    self.material_ids.entry(name)
                {
                    set(
                        document.data_mut(),
                        entry.key(),
                        UiValue::I64(i64::from(material.0)),
                    );
                    entry.insert(material);
                }
            }
            self.targets.insert(key);
        }
        self.snapshot = Some(snapshot);
    }
}

fn set(data: &mut DataStore, name: &str, value: UiValue) {
    let path = data.path(&format!("$asset::{name}"));
    let _ = data.set(path, value);
}

fn texture_desc(view: wgpu::TextureView) -> ExternalTextureDesc {
    ExternalTextureDesc::new(
        view,
        ColorTransfer::Linear,
        AlphaMode::Straight,
        TextureSamplerDesc::LINEAR,
    )
}

fn material_pipeline(
    renderer: &WgpuUiRenderer,
    device: &wgpu::Device,
    target: PassTargetKey,
    name: &str,
    source: &str,
) -> Result<wgpu::RenderPipeline, WgpuRenderError> {
    validate_custom_pipeline(device, || {
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(name),
            source: wgpu::ShaderSource::Wgsl(source.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some(name),
            bind_group_layouts: &[Some(renderer.material_layout())],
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
    })
}
