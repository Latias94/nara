//! Record the four view steps, preserving storage-buffer indices across filtered draws.

use super::{
    DEPTH, NORMAL, SHADOW, STEP_CEL, STEP_OUTLINE, STEP_SHADOW, STEP_SKY, ToonShrinePipeline,
    frame::CapturedDraw, view_loads,
};
use nara::{
    render_core::ExtractedView,
    render_wgpu::{
        GpuMesh, GraphResourceKey, RenderPassContext, ViewPassResources, ViewStepId,
        WgpuRenderError, mesh_asset::index_ranges, wgpu,
    },
};

fn draw_meshes(
    pass: &mut wgpu::RenderPass<'_>,
    meshes: &[GpuMesh],
    draws: &[CapturedDraw],
    include: impl Fn(&CapturedDraw) -> bool,
) -> usize {
    debug_assert_eq!(meshes.len(), draws.len());
    let mut calls = 0;
    for (index, (mesh, draw)) in meshes.iter().zip(draws).enumerate() {
        if !include(draw) {
            continue;
        }
        let Some(indices) = &mesh.indices else {
            continue;
        };
        pass.set_vertex_buffer(0, mesh.vertex_buffer.slice(..));
        pass.set_index_buffer(indices.buffer.slice(..), indices.format);
        for range in index_ranges(&draw.mesh) {
            pass.draw_indexed(range, 0, index as u32..index as u32 + 1);
            calls += 1;
        }
    }
    calls
}

impl ToonShrinePipeline {
    pub(super) fn record_step(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (_, scene_bg) = self.prepared_view.as_ref().expect("view GPU data prepared");
        let meshes = &self.frame_meshes;
        let cache = self.cache.as_mut().expect("pipeline cache initialized");
        match step {
            STEP_SHADOW => {
                let shadow_target = pass.write(SHADOW)?.target;

                let mut rpass = context.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("toon.shadow_map"),
                    color_attachments: &[],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: shadow_target.view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(1.0),
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });
                rpass.set_pipeline(&cache.shadow_pipeline);
                rpass.set_bind_group(0, scene_bg, &[]);
                let draws = draw_meshes(&mut rpass, meshes, &self.draws, |d| d.cast_shadow);
                drop(rpass);
                context.record_draw_calls(draws);
            }
            STEP_SKY => {
                let color_target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;

                let pipeline = cache.sky_pipeline(context.device, color_target.format);

                let mut rpass = context.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("toon.sky_dome"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: color_target.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: view_loads(view.load, view.viewport, color_target.extent).sky,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
                nara::render_wgpu::set_viewport(&mut rpass, view.viewport);
                rpass.set_pipeline(pipeline);
                rpass.set_bind_group(0, scene_bg, &[]);
                rpass.draw(0..3, 0..1);
                drop(rpass);
                context.record_draw_calls(1);
            }
            STEP_CEL => {
                let planned_shadow_view = if self.settings.shadows_enabled {
                    Some(pass.read(SHADOW)?.target.view)
                } else {
                    None
                };
                let color_target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
                let depth_target = pass.write(DEPTH)?.target;
                let with_normals = pass.has_write(NORMAL);
                let normal_target = with_normals.then(|| pass.write(NORMAL)).transpose()?;
                let load_depth = pass.has_read(DEPTH);
                let load_normal = pass.has_read(NORMAL);

                let shadow_view = planned_shadow_view.unwrap_or(&cache.dummy_shadow_view);
                let shadow_bg = self
                    .shadow_groups
                    .get_or_create(shadow_view, self.frame, || {
                        nara::render_wgpu::GpuContext::create_bind_group(
                            context.device,
                            &wgpu::BindGroupDescriptor {
                                label: Some("toon_shrine.shadow_bg"),
                                layout: &cache.shadow_bgl,
                                entries: &[
                                    wgpu::BindGroupEntry {
                                        binding: 0,
                                        resource: wgpu::BindingResource::TextureView(shadow_view),
                                    },
                                    wgpu::BindGroupEntry {
                                        binding: 1,
                                        resource: wgpu::BindingResource::Sampler(
                                            &cache.shadow_sampler,
                                        ),
                                    },
                                ],
                            },
                        )
                    });
                let reset = (load_depth || load_normal).then(|| {
                    cache
                        .viewport_reset(context.device, color_target.format, with_normals)
                        .clone()
                });
                let pipeline =
                    cache.cel_pipeline(context.device, color_target.format, with_normals);

                let attachments = [
                    Some(wgpu::RenderPassColorAttachment {
                        view: color_target.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                    normal_target.map(|normal| wgpu::RenderPassColorAttachment {
                        view: normal.target.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: if load_normal {
                                wgpu::LoadOp::Load
                            } else {
                                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                            },
                            store: wgpu::StoreOp::Store,
                        },
                    }),
                ];
                let attachment_count = if with_normals { 2 } else { 1 };

                let mut rpass = context.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("toon.cel_main"),
                    color_attachments: &attachments[..attachment_count],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: depth_target.view,
                        depth_ops: Some(wgpu::Operations {
                            load: if load_depth {
                                wgpu::LoadOp::Load
                            } else {
                                wgpu::LoadOp::Clear(0.0)
                            },
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });
                nara::render_wgpu::set_viewport(&mut rpass, view.viewport);
                // The viewport and scissor confine the reset to this camera, even on overlap.
                if let Some(reset) = &reset {
                    rpass.set_pipeline(reset);
                    rpass.draw(0..3, 0..1);
                }
                rpass.set_pipeline(pipeline);
                rpass.set_bind_group(0, scene_bg, &[]);
                rpass.set_bind_group(1, shadow_bg, &[]);
                let draws = draw_meshes(&mut rpass, meshes, &self.draws, |_| true);
                drop(rpass);
                context.record_world_instances(meshes.len());
                context.record_draw_calls(draws + usize::from(reset.is_some()));
            }
            STEP_OUTLINE => {
                let color_target = pass.write(GraphResourceKey::SCENE_COLOR)?.target;
                let depth_target = pass.write(DEPTH)?.target;

                let pipeline = cache.outline_pipeline(context.device, color_target.format);

                let mut rpass = context.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("toon.inverted_hull"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: color_target.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: depth_target.view,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Load,
                            store: wgpu::StoreOp::Store,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });
                nara::render_wgpu::set_viewport(&mut rpass, view.viewport);
                rpass.set_pipeline(pipeline);
                rpass.set_bind_group(0, scene_bg, &[]);
                let draws = draw_meshes(&mut rpass, meshes, &self.draws, |d| d.has_outline);
                drop(rpass);
                context.record_draw_calls(draws);
            }
            _ => return Err(WgpuRenderError::InvalidTarget("unknown toon view step")),
        }
        Ok(())
    }
}
