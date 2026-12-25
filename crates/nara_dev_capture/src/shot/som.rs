use std::sync::Arc;

use nara_asset::model::AlphaMode;
use nara_core::Mat4;
use nara_ecs::World;
use nara_render_3d::{Camera, MsaaSamples};
use nara_render_core::ExtractedView;
use nara_render_core::gpu::{RenderPassContext, begin_color_pass, wgpu};

use crate::shot::{
    scene_meshes::{self, SceneMesh, SceneMeshes},
    wire::{CaptureSomCoverage, CaptureSomIndexEntry, CaptureSomMapping},
};

const MAX_VERTICES: usize = 900_000;
const CULL_BACK: u32 = 1 << 31;
const MSAA: u32 = 1 << 30;

pub struct SomCapture {
    scene: Arc<SceneMeshes>,
    pub mapping: Vec<CaptureSomMapping>,
    pipeline: Option<wgpu::RenderPipeline>,
    prepared: Option<SomView>,
}

struct SomView {
    view: ExtractedView,
    meshes: Vec<SceneMesh>,
    coverage: CaptureSomCoverage,
    multisampled: bool,
}

impl SomCapture {
    pub fn new(scene: Arc<SceneMeshes>) -> Self {
        let mapping = scene.mapping();
        Self {
            scene,
            mapping,
            pipeline: None,
            prepared: None,
        }
    }

    pub fn prepare(&mut self, world: &World, view: ExtractedView) {
        let mut coverage = CaptureSomCoverage {
            raster: "opaque_rigid_3d_meshes".into(),
            unmapped_meshes: 0,
            approximate_meshes: 0,
            truncated: false,
        };
        let wireframe = scene_meshes::wireframe(world, &view);
        let mut meshes = Vec::new();
        for mesh in self.scene.visible(&view) {
            if mesh.unsupported_geometry || mesh.alpha_mode != AlphaMode::Opaque || wireframe {
                coverage.approximate_meshes += 1;
            } else if mesh.uuid.is_some() {
                meshes.push(mesh.clone());
            } else {
                coverage.unmapped_meshes += 1;
            }
        }
        let multisampled = world
            .get::<Camera>(view.camera_entity)
            .and_then(Camera::pbr)
            .is_some_and(|camera| camera.msaa == MsaaSamples::X4);
        self.prepared = Some(SomView {
            view,
            meshes,
            coverage,
            multisampled,
        });
    }

    pub fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view_proj: Option<Mat4>,
        ids: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        scene_depth: &wgpu::TextureView,
    ) -> Result<CaptureSomCoverage, nara_render_core::gpu::WgpuRenderError> {
        let Some(mut input) = self.prepared.take() else {
            return Err(nara_render_core::gpu::WgpuRenderError::InvalidTarget(
                "entity ID pass is missing its 3D view",
            ));
        };
        let world_to_clip = view_proj
            .or_else(|| {
                input
                    .view
                    .mapping_3d()
                    .map(|mapping| mapping.world_to_clip_matrix())
            })
            .ok_or(nara_render_core::gpu::WgpuRenderError::InvalidTarget(
                "entity ID pass requires a 3D projection",
            ))?;
        let mut bytes = Vec::new();
        let mut vertex_count = 0;
        'meshes: for mesh in &input.meshes {
            let Some(id) = mesh.uuid.and_then(|uuid| {
                self.mapping
                    .binary_search_by_key(&uuid, |entry| entry.entity_uuid)
                    .ok()
            }) else {
                continue;
            };
            let tags = (id + 1) as u32
                | if mesh.cull_back { CULL_BACK } else { 0 }
                | if input.multisampled { MSAA } else { 0 };
            let mirrored = mesh.transform.matrix3.determinant() < 0.0;
            for (_, mut points) in mesh.triangles() {
                if vertex_count == MAX_VERTICES {
                    input.coverage.truncated = true;
                    break 'meshes;
                }
                if mirrored {
                    points.swap(1, 2);
                }
                let clip = points.map(|point| world_to_clip * point.extend(1.0));
                if clip.iter().any(|point| !point.is_finite()) {
                    continue;
                }
                for point in clip {
                    for coordinate in point.to_array() {
                        bytes.extend_from_slice(&coordinate.to_le_bytes());
                    }
                    bytes.extend_from_slice(&tags.to_le_bytes());
                }
                vertex_count += 3;
            }
        }
        if bytes.is_empty() {
            begin_color_pass(
                context.encoder,
                ids,
                "nara-shot empty entity_id",
                wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
            );
            return Ok(input.coverage);
        }
        let vertices = context.upload_buffer(
            "nara-shot entity vertices",
            wgpu::BufferUsages::VERTEX,
            &bytes,
        )?;
        let pipeline = self
            .pipeline
            .get_or_insert_with(|| pipeline(context.device));
        let binding = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara-shot entity_id depth input"),
                layout: &pipeline.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(scene_depth),
                }],
            });
        let mut pass = context
            .encoder
            .begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nara-shot entity_id"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: ids,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: depth,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(0.0),
                        store: wgpu::StoreOp::Discard,
                    }),
                    stencil_ops: None,
                }),
                ..Default::default()
            });
        let viewport = input.view.viewport;
        pass.set_viewport(
            viewport.physical_x as f32,
            viewport.physical_y as f32,
            viewport.physical_width as f32,
            viewport.physical_height as f32,
            0.0,
            1.0,
        );
        pass.set_scissor_rect(
            viewport.physical_x,
            viewport.physical_y,
            viewport.physical_width,
            viewport.physical_height,
        );
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, &binding, &[]);
        pass.set_vertex_buffer(0, vertices.slice(..));
        pass.draw(0..vertex_count as u32, 0..1);
        drop(pass);
        context.record_draw_calls(1);
        Ok(input.coverage)
    }
}

fn pipeline(device: &wgpu::Device) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara-shot entity_id"),
        source: wgpu::ShaderSource::Wgsl(crate::som::builtin::SHOT_ENTITY_ID.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("nara-shot entity_id"),
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_id"),
            compilation_options: Default::default(),
            buffers: &[Some(wgpu::VertexBufferLayout {
                array_stride: 20,
                step_mode: wgpu::VertexStepMode::Vertex,
                attributes: &wgpu::vertex_attr_array![0 => Float32x4, 1 => Uint32],
            })],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs_id"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::R32Uint,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: Default::default(),
        depth_stencil: Some(wgpu::DepthStencilState {
            format: wgpu::TextureFormat::Depth32Float,
            depth_write_enabled: Some(true),
            depth_compare: Some(wgpu::CompareFunction::Greater),
            stencil: Default::default(),
            bias: Default::default(),
        }),
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

#[derive(Default)]
struct PixelStats {
    count: u64,
    min: [u32; 2],
    max: [u32; 2],
    sum: [u64; 2],
}

pub fn index(
    pixels: &[u8],
    width: u32,
    mapping: &[CaptureSomMapping],
) -> Vec<CaptureSomIndexEntry> {
    let mut by_id: Vec<PixelStats> = (0..mapping.len()).map(|_| PixelStats::default()).collect();
    let (texels, _) = pixels.as_chunks::<4>();
    for (address, &value) in texels.iter().enumerate() {
        let id = u32::from_le_bytes(value);
        let Some(stats) = id
            .checked_sub(1)
            .and_then(|index| by_id.get_mut(index as usize))
        else {
            continue;
        };
        let x = address as u32 % width;
        let y = address as u32 / width;
        if stats.count == 0 {
            stats.min = [x, y];
        }
        stats.count += 1;
        stats.min = [stats.min[0].min(x), stats.min[1].min(y)];
        stats.max = [stats.max[0].max(x), stats.max[1].max(y)];
        stats.sum[0] += u64::from(x);
        stats.sum[1] += u64::from(y);
    }
    by_id
        .into_iter()
        .zip(mapping)
        .filter(|(stats, _)| stats.count > 0)
        .map(|(stats, entity)| CaptureSomIndexEntry {
            id: entity.id,
            entity_uuid: entity.entity_uuid,
            visible_pixels: stats.count,
            bbox: [
                stats.min[0],
                stats.min[1],
                stats.max[0] - stats.min[0] + 1,
                stats.max[1] - stats.min[1] + 1,
            ],
            centroid: stats
                .sum
                .map(|sum| ((2 * sum + stats.count) as f64) / (2 * stats.count) as f64),
            coverage_ratio: stats.count as f64 / texels.len() as f64,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directed_camera_child_is_visible_in_the_entity_id_pass() {
        use nara_app::FixedTime;
        use nara_camera_rig::{CameraBrain, VirtualCamera};
        use nara_core::Vec3;
        use nara_reflect::ComponentSchemaCatalog;
        use nara_render_3d::{Mesh3d, geometry};
        use nara_render_core::{ExtractedViews, RenderImage2d, RenderTarget, ViewportRect};
        use nara_scene::{
            SceneAsset, SceneManager,
            authoring::{SceneDocument, SceneEntity},
            cook::cook_flattened_scene,
            spatial::{ChildOf, GlobalTransform, Transform},
            switch_scene_asset_sync,
        };
        let mut app = crate::shot::capture::preview_app(&[], FixedTime::DEFAULT_TIMESTEP).unwrap();
        let world = app.world_mut().unwrap();
        let uuid = "0193f300-657f-7000-8000-000000000002".parse().unwrap();
        let mut doc = SceneDocument::new("0193f300-657f-7000-8000-000000000001".parse().unwrap());
        doc.entities.push(SceneEntity::new(uuid, "Camera child"));
        let mut schemas = nara_render_data::builtin_render_data_schemas().unwrap();
        schemas.extend(nara_render_data_3d::builtin_render_data_3d_schemas().unwrap());
        let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
        let asset =
            SceneAsset::from_cooked(cook_flattened_scene(&doc, &catalog).unwrap().bytes).unwrap();
        let instance = switch_scene_asset_sync(
            world,
            "0193f300-657f-7000-8000-000000000001".parse().unwrap(),
            &asset,
        )
        .unwrap();
        let child = world.resource::<SceneManager>().entities(instance).unwrap()[&uuid];
        let camera = world
            .spawn((
                Camera {
                    viewport: ViewportRect::new(0, 0, 100, 100),
                    ..Camera::pbr_3d().with_target(RenderTarget::Image(
                        RenderImage2d::allocate_handle().unwrap(),
                    ))
                },
                CameraBrain::default(),
                Transform::from_xyz(100.0, 0.0, 0.0),
            ))
            .id();
        world.spawn((VirtualCamera::pbr_3d(), Transform::from_xyz(20.0, 0.0, 0.0)));
        world.entity_mut(child).insert((
            ChildOf(camera),
            Transform::from_xyz(0.0, 0.0, -3.0),
            Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
        ));
        let excluded = world
            .spawn((
                ChildOf(camera),
                Transform::from_xyz(0., 0., -3.),
                Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
            ))
            .id();
        world
            .entity_mut(camera)
            .insert(nara_render_3d::CameraEntityExclusions3d([excluded].into()));
        app.update_with_delta(std::time::Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        let view = world.resource::<ExtractedViews>().as_slice()[0];
        assert_eq!(view.camera_entity, camera);
        assert_eq!(
            world.get::<GlobalTransform>(child).unwrap().translation().x,
            100.0
        );
        // Coplanar geometry without a material must remain excluded even after a live edit.
        world
            .entity_mut(camera)
            .remove::<nara_render_3d::CameraEntityExclusions3d>();
        let scene = Arc::new(SceneMeshes::freeze(world));
        assert_eq!(
            scene.visible(&view).map(|m| m.entity).collect::<Vec<_>>(),
            [child]
        );
        let missing = scene.missing_materials(&view, |_| None);
        assert_eq!(missing.checked_meshes, 1);
        assert_eq!(missing.unassigned_meshes, 1);
        assert!(
            crate::shot::probes::coplanar(&scene, &view)
                .unwrap()
                .candidates
                .is_empty()
        );
        let mut capture = SomCapture::new(scene);
        capture.prepare(world, view);
        let prepared = capture.prepared.unwrap();
        assert_eq!(prepared.meshes.len(), 1);
        let mesh = &prepared.meshes[0];
        assert_eq!(mesh.uuid, Some(uuid));
        assert_eq!(capture.mapping[0].entity_uuid, uuid);
        assert_eq!(capture.mapping[0].id, 1);
        let points: Vec<_> = mesh
            .triangles()
            .flat_map(|(_, triangle)| triangle)
            .collect();
        assert_eq!(points.len(), 36);
        assert!(
            points
                .iter()
                .all(|p| (p.x - 20.0).abs() <= 0.5 && (p.z + 3.0).abs() <= 0.5)
        );
    }

    #[test]
    fn summarizes_exposed_pixels_in_frozen_id_order() {
        let mapping = (1..=3)
            .map(|id| CaptureSomMapping {
                id,
                entity_uuid: format!("0193f300-657f-7000-8000-{id:012}").parse().unwrap(),
            })
            .collect::<Vec<_>>();
        let pixels = [2_u32, 0, 1, 2, 2, 0]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let result = index(&pixels, 3, &mapping);
        assert_eq!(
            result.iter().map(|entry| entry.id).collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(result[0].entity_uuid, mapping[0].entity_uuid);
        assert_eq!(result[0].bbox, [2, 0, 1, 1]);
        assert_eq!(result[1].bbox, [0, 0, 2, 2]);
        assert_eq!(result[1].visible_pixels, 3);
        assert_eq!(result[1].coverage_ratio, 0.5);
        assert_eq!(result[1].centroid, [5.0 / 6.0, 7.0 / 6.0]);
    }
}
