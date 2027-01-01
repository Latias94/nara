use super::*;

pub(super) struct StagedMaterial {
    target: PassTargetKey,
    name: String,
    pipeline: wgpu::RenderPipeline,
}

// A probe uses the actual target layout and texture registry without overwriting live
// pipelines. The private names cannot collide with authored asset paths. Release every
// target on rejection, retry, or success, before committing the real registrations.
pub(super) struct MaterialProbe<'a> {
    pub(super) renderer: &'a mut WgpuUiRenderer,
    pub(super) ids: BTreeMap<&'a str, MaterialId>,
}

impl Drop for MaterialProbe<'_> {
    fn drop(&mut self) {
        for &id in self.ids.values() {
            let _ = self.renderer.unregister_material(id);
        }
    }
}

impl RenderResources {
    pub(super) fn probe_materials<'a>(
        &self,
        renderer: &'a mut WgpuUiRenderer,
        candidate: &mut UiDocument,
        pipelines: &'a [StagedMaterial],
        reset: bool,
    ) -> Result<MaterialProbe<'a>, WgpuRenderError> {
        let mut probe = MaterialProbe {
            renderer,
            ids: BTreeMap::new(),
        };
        for pipeline in pipelines {
            let id = pipeline.register(probe.renderer, &format!("\0probe/{}", pipeline.name));
            probe.ids.insert(&pipeline.name, id);
        }
        let data = candidate.data_mut();
        if reset {
            self.retire_materials(data, &probe.ids, None);
        } else {
            for (name, &(id, _)) in &self.material_ids {
                if !probe.ids.contains_key(name.as_str()) {
                    publish_material(data, name, id)?;
                }
            }
        }
        for (&name, &id) in &probe.ids {
            publish_material(data, name, id)?;
        }
        Ok(probe)
    }

    // The document drops every previous lease on reset. A retained name keeps its
    // renderer ID across target replacements. Only removed names lose their pipelines.
    fn retire_materials(
        &self,
        data: &mut DataStore,
        next: &BTreeMap<&str, MaterialId>,
        mut reused: Option<&mut WgpuUiRenderer>,
    ) {
        for (name, &(id, generation)) in &self.material_ids {
            let _ = data.material_registry_mut().retire(id, generation);
            if !next.contains_key(name.as_str()) {
                if let Some(renderer) = reused.as_deref_mut() {
                    let _ = renderer.unregister_material(id);
                }
                let path = material_path(data, name);
                let _ = data.set(path, UiValue::I64(0));
            }
        }
    }

    pub(super) fn install_materials(
        &mut self,
        renderer: &mut WgpuUiRenderer,
        document: &mut UiDocument,
        pipelines: &[StagedMaterial],
        reset: bool,
        reuse_renderer: bool,
    ) -> Result<(), WgpuRenderError> {
        let ids = register_pipelines(renderer, pipelines);
        if reset {
            self.retire_materials(
                document.data_mut(),
                &ids,
                reuse_renderer.then_some(renderer),
            );
            self.material_ids.clear();
        }
        for (name, id) in ids {
            if !self.material_ids.contains_key(name) {
                let generation = publish_material(document.data_mut(), name, id)?;
                self.material_ids.insert(name.to_owned(), (id, generation));
            }
        }
        Ok(())
    }
}

impl StagedMaterial {
    fn register(&self, renderer: &mut WgpuUiRenderer, name: &str) -> MaterialId {
        renderer.register_material(
            name,
            MaterialDesc::new(self.target, self.pipeline.clone())
                .with_shader_clipping(true)
                .with_batching(true),
        )
    }
}

pub(super) fn material_targets(
    renderer: &WgpuUiRenderer,
    target: PassTargetKey,
) -> HashSet<PassTargetKey> {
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
    pub(super) fn create_pipelines(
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
        .map(|pipeline| {
            (
                pipeline.name.as_str(),
                pipeline.register(renderer, &pipeline.name),
            )
        })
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
