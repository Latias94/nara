//! Material selection, transparent effects and parallel camera depth replay.

use super::*;

impl Gpu3dPass {
    pub(super) fn select_target_materials(
        &mut self,
        context: &mut RenderPassContext<'_>,
    ) -> GpuResult {
        self.device_data(context.gpu_context())?;
        let gpu = self.gpu.as_mut().required("missing 3D device data")?;
        gpu.ibl
            .pin_batch(context.device, self.target_captures.scenes());
        let capture = self.target_captures.active_mut();
        let scene = self.scene.view(&capture.scene);
        let mut requests = capture.material_requests.borrow_mut();
        gpu.pipelines.probe_demands(requests.probes.drain());
        requests.finish(&scene);
        let mut fallback = gpu.pipelines.select_groups(
            &requests,
            &mut capture.selection,
            &scene,
            context,
            &mut gpu.images,
            self.frame,
        );
        gpu.images.prepare_bindless(
            context,
            &self.scene.instances.materials,
            &mut capture.scene.bindless,
            gpu.pipelines.material_lean_bindless_layout.as_ref(),
            self.frame,
        )?;
        if capture.scene.bindless.rebatch
            && let Some(concrete) = &requests.concrete
        {
            fallback.extend(concrete.bindful_fallbacks());
        }
        drop(requests);
        if !fallback.is_empty() {
            self.prepare_fallbacks(context.gpu_context(), fallback)?;
        }
        let gpu = self.gpu.as_mut().required("missing 3D device data")?;
        let capture = self.target_captures.active_mut();
        let scene = self.scene.view(&capture.scene);
        capture
            .draws
            .select_materials(&scene, Some(&self.driven.pool), |entity, material| {
                gpu.pipelines.frame_material(entity, material)
            });
        capture
            .draws
            .admit_lods(&scene, &gpu.pipelines, self.mesh_presentation.enabled);
        crate::gpu::gpu_driven::record_counts(
            &mut self.driven,
            context.frame,
            &capture.draws,
            &scene,
        );
        capture.selected = true;

        Ok(())
    }
}

impl ViewRecord<'_> {
    pub(super) fn draw_transparent(
        self,
        gpu: &mut crate::gpu::DeviceData,
        context: &mut RenderPassContext<'_>,
        pass: ViewPassResources<'_>,
        effects: &mut Option<Box<dyn crate::RenderEffects3d>>,
        effect_view: EffectView3d<'_>,
    ) -> GpuResult {
        let record = self;
        let batches = record.batches;
        let topology = record.plan;
        let view = record.view;
        let data = record.data;

        let effects = if let Some(effects) = effects
            && topology.steps.transparency_effects
        {
            let depth = pass.read(texture::DEPTH)?;
            let key = crate::gpu::pipeline::PbrViewLayoutKey::LIT;
            let mut color = record.recording.color.borrow_mut();
            let group = if batches.effect_lighting {
                let bindings = color.as_mut().required("missing transparent lighting")?;
                bindings.ensure_lit(context, &gpu.pipelines, data, view.id)?;
                Some(bindings.groups.get(key)?)
            } else {
                None
            };
            effects.prepare_transparency(
                context,
                EffectView3d {
                    scene_lighting_layout: group.map(|_| gpu.pipelines.view_layout(key)),
                    scene_lighting_group: group,
                    ..effect_view
                },
                pass.write(texture::COLOR)?.target,
                depth.target,
                depth.allocation_id,
            )?
        } else {
            None
        };
        gpu.record_transparent(context, record, pass, effects)
    }
}

pub(super) fn uses_indirect(step: ViewStepId) -> bool {
    matches!(
        step,
        schedule::DEPTH
            | schedule::DEPTH_LOAD
            | schedule::DEPTH_RECOVER
            | schedule::OPAQUE
            | schedule::MTOON_OUTLINE
            | schedule::MOTION_OPAQUE
            | schedule::MOTION
            | schedule::REFLECTANCE
            | schedule::SHADING_NORMALS
            | schedule::FINAL_SHADING_NORMALS
            | schedule::BLOOM_MASK_FIRST
            | schedule::BLOOM_MASK_NEXT
    )
}
#[cfg(not(target_family = "wasm"))]
pub(super) fn eligible_depth(
    batches: &crate::gpu::batch::ViewBatches,
    plan: &schedule::chains::ViewPlan3d,
) -> bool {
    !plan.steps.feature_depth
        && !plan.steps.indirect
        && plan.steps.empty_step.is_none()
        && batches.shading != crate::CameraShading3d::Wireframe
        && batches.opaque().len() >= 16
}

/// Freeze the direct depth replay after pipeline selection and uploads. Other
/// camera steps may now reuse the owner's command scratch and change lighting.
#[cfg(not(target_family = "wasm"))]
pub(super) fn record_camera_depth(
    gpu: &mut crate::gpu::DeviceData,
    context: &mut RenderPassContext<'_>,
    record: ViewRecord<'_>,
    graph: ViewPassResources<'_>,
    clear: Option<wgpu::RenderPipeline>,
    stats: std::sync::Arc<std::sync::OnceLock<crate::gpu::MaterialSubmissionStats>>,
) -> GpuResult {
    let batches = record.batches.opaque();
    let groups = gpu.prepare_camera_replay(
        context,
        record,
        batches,
        crate::gpu::DrawPass::Depth(record.samples, false),
        (None, None),
    )?;
    let depth = graph.write(texture::DEPTH)?.target.view.clone();
    let viewport = record.view.viewport;
    let geometry = record.data.geometry.clone();
    let commands = std::mem::take(&mut gpu.commands);
    let meshes: Vec<_> = batches
        .iter()
        .map(|batch| {
            (
                record.scene.instances.draws[batch.draw].mesh.0.clone(),
                batch.instances.clone(),
            )
        })
        .collect();
    graph.record_view_commands(
        context,
        "3d.depth",
        2,
        commands.len(),
        dispatch_commands,
        move |encoder| {
            let load = if clear.is_some() {
                wgpu::LoadOp::Load
            } else {
                wgpu::LoadOp::Clear(0.)
            };
            let mut pass =
                begin_depth_pass_with_load(encoder, "nara_3d_depth_prepass", &depth, load);
            set_viewport(&mut pass, viewport);
            let mut draws = 0;
            if let Some(clear) = clear {
                pass.set_pipeline(&clear);
                pass.draw(0..3, 0..1);
                draws += 1;
            }
            pass.set_bind_group(1, geometry.as_ref(), &[]);
            let mut state = crate::gpu::draw::DrawState::default();
            for command in &commands {
                let (mesh, instances) = &meshes[command.batch];
                if let Some(cpu) = &command.cpu {
                    draws += cpu.draw(command, &mut state, &mut pass, mesh, &groups)?;
                    continue;
                }
                if let Some(view_key) = command.view(0) {
                    state.bind_view(&mut pass, &groups, view_key)?;
                }
                for (command, instances) in command.direct_commands(instances.clone()) {
                    if !command.bind_mesh_level(&mut state, &mut pass, 0, None) {
                        continue;
                    }
                    for range in nara_render_core::gpu::mesh_asset::index_ranges(mesh) {
                        pass.draw_indexed(range, 0, instances.clone());
                        state.stats.direct_draw_calls += 1;
                        draws += 1;
                    }
                }
            }
            stats.set(state.stats).expect("single depth replay");
            Ok(draws)
        },
    )
}
