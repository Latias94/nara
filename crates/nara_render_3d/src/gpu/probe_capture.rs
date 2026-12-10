use std::{collections::HashMap, f32::consts::FRAC_PI_2};

use bytemuck::Zeroable;
use nara_core::{Affine3A, BoundingSphere, Mat4, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderViewId, ViewportRect,
    gpu::{GraphPass, RenderPassContext, ViewGraph, WgpuRenderError},
    graph::PassId,
};
use nara_scene::{WorldOriginOffset3d, spatial::Frustum};

use crate::{MaterialLayoutTier, Projection3d, WorldWind3dView, wind::WindNoise};

use super::super::{
    DeviceData, DrawPass, Gpu3dPass, MeshPool, Scene, ShadowFallback,
    batch::{BatchScratch, ViewBatches},
    clusters::{ClusterGrid, ClusterLists},
    ibl::{self, CaptureWork, IblCache},
    lighting::{LightData, ViewLights},
    local_shadows::TileData,
    material::SurfaceData,
    reflections::CaptureRequest,
    scene::{Camera, ViewData},
};
use super::{
    FrameData, SurfaceView, ViewBindings, append, append_lighting, append_storage, nonempty,
};

// Match pbr/ibl_bake.wesl. Projecting to cube addressing flips the raster's horizontal axis.
const FACE_AXES: [(Vec3, Vec3); 6] = [
    (Vec3::X, Vec3::Y),
    (Vec3::NEG_X, Vec3::Y),
    (Vec3::Y, Vec3::NEG_Z),
    (Vec3::NEG_Y, Vec3::Z),
    (Vec3::Z, Vec3::Y),
    (Vec3::NEG_Z, Vec3::Y),
];

impl Gpu3dPass {
    pub(in crate::gpu) fn extract_probe_lods(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
    ) {
        if world.component_id::<crate::ReflectionCapture3d>().is_none() {
            return;
        }
        let frusta: Vec<_> = frames
            .iter()
            .flat_map(|frame| frame.views())
            .filter_map(|view| Frustum::from_clip_matrix(view.mapping_3d()?.world_to_clip_matrix()))
            .collect();
        let mut probes = Vec::new();
        self.scene
            .reflection_extractor
            .capture(world, frusta.iter(), &mut probes);
        let ibl = self.gpu.as_ref().map(|gpu| &gpu.ibl);
        let basis = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        self.lod_views
            .probes
            .extend(probes.iter().filter_map(|probe| {
                let (request, _) = IblCache::plan_capture(ibl, probe.capture_request()?)?;
                Some((request, basis.world_f64_to_local(request.absolute_origin)))
            }));
    }

    pub(in crate::gpu) fn plan_lightmaps(&self, batches: &ViewBatches, directional_cookies: bool) {
        let lit = batches.needs_lighting();
        if !lit && !directional_cookies {
            return;
        }
        let mut lightmaps = self.lightmap_views.borrow_mut();
        lightmaps.add_cookies(
            self.scene
                .lighting(batches.layers)
                .visible_cookies(|center, radius| {
                    lit && BoundingSphere::new(center, radius)
                        .is_none_or(|sphere| batches.frustum.intersects_sphere(sphere))
                }),
            true,
        );
        if !lit {
            return;
        }
        for index in batches.mesh_slots(&self.draws.instances) {
            let draw = &self.scene.instances.draws[index];
            if draw.lightmap.is_some()
                && draw
                    .bounds
                    .is_none_or(|bounds| batches.frustum.intersects_aabb(bounds))
            {
                lightmaps.add_draw(index, true);
            }
        }
    }

    pub(in crate::gpu) fn plan_probe_capture(
        &self,
        graph: &mut ViewGraph<'_>,
        view: RenderViewId,
        step: u8,
    ) -> Result<(), WgpuRenderError> {
        let ibl = self
            .gpu
            .as_ref()
            .filter(|gpu| gpu.device == *graph.device())
            .map(|gpu| &gpu.ibl);
        let environments = self.scene.environments(graph.device(), ibl);
        if environments.bake_view != Some(view) {
            return Ok(());
        }
        let mut materials = self.material_requests.borrow_mut();
        let mut lightmaps = self.lightmap_views.borrow_mut();
        let mut scheduled = false;
        for request in environments.captures(&self.scene) {
            let Some((request, faces)) = IblCache::plan_capture(ibl, request) else {
                continue;
            };
            scheduled = true;
            let origin = self
                .scene
                .world_origin
                .world_f64_to_local(request.absolute_origin);
            let faces = faces
                .map(|index| face_camera(request, origin, index))
                .collect::<Result<Vec<_>, _>>()?;
            let lights = self.scene.capture_lighting(request.settings.capture_layers);
            lightmaps.add_cookies(
                lights.visible_cookies(|center, radius| {
                    let relative = center - origin;
                    BoundingSphere::new(relative, radius).is_none_or(|sphere| {
                        faces
                            .iter()
                            .any(|(_, frustum)| frustum.intersects_sphere(sphere))
                    })
                }),
                false,
            );
            for &index in &self.scene.instances.order {
                if captures_draw(&self.scene, index, request)
                    && faces
                        .iter()
                        .any(|(_, frustum)| face_sees(&self.scene, index, origin, frustum))
                {
                    if self.scene.instances.draws[index].lightmap.is_some() {
                        lightmaps.add_draw(index, false);
                    }
                    materials.add(&self.scene, index, DrawPass::Probe, false);
                }
            }
        }
        if scheduled {
            let scratch = graph.transient("3d.probe_radiance", ibl::radiance_descriptor());
            graph.add_pass(PassId("3d.probe_capture"), step, &[], &[scratch]);
        }
        Ok(())
    }

    pub(in crate::gpu) fn record_probe_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let gpu = self.gpu.as_mut().expect("3D device data initialized");
        let environments = self.scene.environments(context.device, Some(&gpu.ibl));
        let Some(view) = environments.bake_view else {
            return Ok(());
        };
        let mut captures = Vec::new();
        for request in environments.captures(&self.scene) {
            if let Some(work) = gpu.ibl.prepare_capture(context, request) {
                captures.push(work);
            }
        }
        if captures.is_empty() {
            return Ok(());
        }
        let radiance = graph.write(0)?.texture.ok_or(WgpuRenderError::DeviceLost)?;
        if self
            .wind_noise
            .as_ref()
            .is_none_or(|noise| noise.epoch != context.epoch)
        {
            self.wind_noise = Some(WindNoise::new(context));
        }
        let wind = self
            .wind_noise
            .as_ref()
            .expect("3D wind texture initialized")
            .view(self.wind, self.wind_time);
        gpu.lightmaps.prepare(
            context,
            &mut self.scene.instances,
            self.lightmap_views.get_mut(),
        );
        let draws = gpu
            .instances
            .upload(context, &mut self.scene.instances)?
            .clone();
        for work in captures {
            gpu.capture_probe(
                context,
                (&self.scene, &self.driven.pool, self.frame, view),
                (
                    &draws,
                    &wind,
                    &mut self.light_clusters,
                    &mut self.upload_bytes,
                ),
                &work,
            )?;
            gpu.ibl.finish_capture(context, &work, radiance)?;
        }
        Ok(())
    }
}

fn captures_draw(scene: &Scene, index: usize, request: CaptureRequest) -> bool {
    let draw = &scene.instances.draws[index];
    let material = scene.instances.materials.get(draw.material);
    draw.entity != request.key.1
        && request.settings.capture_layers.intersects(draw.layers)
        && scene.instances.shows_probe(request.key.1, draw)
        && !draw.route.scene_color
        && material.images.render_image.is_none()
        && material
            .custom
            .as_ref()
            .is_none_or(|custom| !custom.options().uses_scene_color)
}

fn face_sees(scene: &Scene, index: usize, origin: Vec3, frustum: &Frustum) -> bool {
    scene.instances.draws[index]
        .bounds
        .and_then(|bounds| bounds.transformed(Affine3A::from_translation(-origin)))
        .is_none_or(|bounds| frustum.intersects_aabb(bounds))
}

struct CaptureFace {
    index: u32,
    view: ViewBindings,
    batches: Vec<super::super::batch::DrawBatch>,
}

impl DeviceData {
    fn capture_probe(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (scene, pool, frame, view): (&Scene, &MeshPool, u64, RenderViewId),
        (draws, wind, clusters, bytes): (
            &wgpu::Buffer,
            &WorldWind3dView<'_>,
            &mut ClusterLists,
            &mut Vec<u8>,
        ),
        work: &CaptureWork,
    ) -> Result<(), WgpuRenderError> {
        let request = work.request;
        let origin = scene
            .world_origin
            .world_f64_to_local(request.absolute_origin);
        let limits = context.device.limits();
        let lights = scene.capture_lighting(request.settings.capture_layers);
        bytes.clear();
        let tiles = append_storage(bytes, bytemuck::bytes_of(&TileData::zeroed()), &limits)?;
        let lighting = append_lighting(
            bytes,
            &limits,
            (&lights, origin, &self.lightmaps),
            None,
            tiles,
            &mut Vec::new(),
        )?;
        let mut faces = Vec::new();
        let mut indices = Vec::new();
        let mut scratch = BatchScratch::default();
        let candidates: Vec<_> = scene
            .instances
            .order
            .iter()
            .copied()
            .filter(|&index| captures_draw(scene, index, request))
            .collect();
        for index in work.faces.clone() {
            let (camera, frustum) = face_camera(request, origin, index)?;
            let direction = FACE_AXES[index as usize].0;
            let mut batches = Vec::new();
            scratch
                .append_probe(
                    scene,
                    candidates
                        .iter()
                        .copied()
                        .filter(|&draw| face_sees(scene, draw, origin, &frustum))
                        .map(|draw| {
                            (
                                draw,
                                (scene.instances.draws[draw].center - origin).dot(direction),
                            )
                        }),
                    |entity, material| self.pipelines.frame_material(entity, material),
                    &mut indices,
                    &mut batches,
                )
                .map_err(WgpuRenderError::Capacity)?;
            let view = capture_face(
                bytes,
                clusters,
                &limits,
                (&lights, &lighting, wind),
                request,
                (camera, direction, origin),
            )?;
            faces.push(CaptureFace {
                index,
                view,
                batches,
            });
        }
        let joints = append_storage(
            bytes,
            nonempty(&scene.instances.joints, &[[0.0f32; 4]; 4]),
            &limits,
        )?;
        let instances = append_storage(bytes, nonempty(&indices, &0), &limits)?;
        let surfaces = append_storage(
            bytes,
            nonempty(&scene.instances.materials.surfaces, &SurfaceData::zeroed()),
            &limits,
        )?;
        let morph = append_storage(bytes, nonempty(&scene.instances.morph.words, &0), &limits)?;
        let (buffer, residency) = context.upload_buffer_with_residency(
            "nara_3d_probe_frame",
            wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::STORAGE,
            bytes,
        )?;
        let geometry = self.geometry.get(
            context,
            &self.pipelines.geometry_layout,
            draws,
            (&buffer, residency),
            [joints, instances, surfaces, morph],
            wind,
        );
        let mut data = FrameData {
            buffer,
            views: HashMap::new(),
            shadow_views: Vec::new(),
            geometry,
        };
        let ibl = self.ibl.capture_bindings(context)?;
        let probes = self.probe_buffer.empty(context);
        let white = context.white_image()?;
        let lightmaps = self.lightmaps.view(context, true).clone();
        let shadow = self
            .shadow_fallback
            .get_or_insert_with(|| ShadowFallback::new(context));
        let shadows = [shadow.cascades.clone(), shadow.atlas.clone()];
        for face in faces {
            data.views.insert(view, face.view);
            self.commands.clear();
            for batch in &face.batches {
                let command = self.command_for(
                    context,
                    (scene, Some(pool), frame, false),
                    batch.draw,
                    DrawPass::Probe,
                    (None, None),
                    false,
                )?;
                self.commands.push(command);
            }
            let device = context.device;
            let lit_view = |cloud| {
                data.view(
                    device,
                    &self.pipelines,
                    view,
                    [&shadows[0], &shadows[1], &self.empty_froxel_lut],
                    (&ibl, Some(&white), &lightmaps, &probes, cloud),
                )
            };
            let full = lit_view(Some(&white))?;
            let lean = lit_view(None)?;
            let unlit = data.unlit_view(
                device,
                &self.pipelines.unlit_view_layout,
                view,
                &self.empty_froxel_lut,
            )?;
            let mut pass = context
                .encoder
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("nara_3d_probe_face"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &work.targets.color[face.index as usize],
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                        view: &work.targets.depth,
                        depth_ops: Some(wgpu::Operations {
                            load: wgpu::LoadOp::Clear(0.0),
                            store: wgpu::StoreOp::Discard,
                        }),
                        stencil_ops: None,
                    }),
                    ..Default::default()
                });
            pass.set_bind_group(1, &data.geometry, &[]);
            let mut calls = 0;
            for (command, batch) in self.commands.iter().zip(face.batches) {
                let bindings = match command.view_tier {
                    MaterialLayoutTier::FullPbr => &full,
                    MaterialLayoutTier::LeanPbr => &lean,
                    MaterialLayoutTier::UnlitCustom => &unlit,
                };
                pass.set_bind_group(0, bindings, &[]);
                calls += command.draw(&mut pass, scene, batch.instances);
            }
            drop(pass);
            context.record_draw_calls(calls);
        }
        self.commands.clear();
        Ok(())
    }
}

const CAPTURE_CAMERA: WgpuRenderError =
    WgpuRenderError::InvalidTarget("invalid reflection capture camera");

fn face_viewport(request: CaptureRequest) -> Result<(Extent2d, ViewportRect), WgpuRenderError> {
    let side = request.settings.resolution;
    let extent = Extent2d::new(side, side).ok_or(CAPTURE_CAMERA)?;
    let viewport = ViewportRect::from_extent(extent).ok_or(CAPTURE_CAMERA)?;
    Ok((extent, viewport))
}

fn face_camera(
    request: CaptureRequest,
    origin: Vec3,
    index: u32,
) -> Result<(Camera, Frustum), WgpuRenderError> {
    let (_, viewport) = face_viewport(request)?;
    let (direction, up) = FACE_AXES[index as usize];
    let transform =
        Mat4::from_translation(origin) * look_to_mat4(Vec3::ZERO, direction, up).inverse();
    let projection = Projection3d::Perspective {
        fov_y: FRAC_PI_2,
        near: request.settings.near,
        far: Some(request.settings.far),
    };
    let camera = projection
        .view_mapping(transform, viewport)
        .and_then(Camera::new)
        .ok_or(CAPTURE_CAMERA)?;
    let clip = camera.relative_clip(origin);
    let frustum = Frustum::from_clip_matrix(clip).ok_or(CAPTURE_CAMERA)?;
    Ok((camera, frustum))
}

fn capture_face(
    bytes: &mut Vec<u8>,
    clusters: &mut ClusterLists,
    limits: &wgpu::Limits,
    (lights, lighting, wind): (&ViewLights, &super::LightBindings, &WorldWind3dView<'_>),
    request: CaptureRequest,
    (camera, direction, origin): (Camera, Vec3, Vec3),
) -> Result<ViewBindings, WgpuRenderError> {
    let (extent, viewport) = face_viewport(request)?;
    let side = request.settings.resolution;
    let clip = camera.relative_clip(origin);
    let mut data = ViewData::zeroed();
    data.world_to_clip = clip.to_cols_array_2d();
    data.clip_to_world = clip.inverse().to_cols_array_2d();
    data.prev_world_to_clip = data.world_to_clip;
    data.camera_world_origin = origin.extend(0.0).to_array();
    data.eye = origin.extend(1.0).to_array();
    data.forward = direction.extend(0.0).to_array();
    data.ambient = lights.ambient.extend(0.0).to_array();
    data.fog = super::super::fog::ViewFog::default();
    data.counts = [
        lights.data.len() as u32,
        0,
        0,
        lights.directional_count as u32,
    ];
    data.set_scene_color_viewport(viewport, extent);
    let (params, time) = (wind.params, wind.time_seconds);
    data.wind_params = [
        params.direction.x,
        params.direction.y,
        params.speed,
        params.gust_strength,
    ];
    data.wind_motion = [
        params.gust_frequency,
        params.noise_scale,
        time,
        params.turbulence,
    ];
    data.wind_uv_origin = crate::wind::vertex_wind_phase(request.absolute_origin, params, time);
    let local = &lights.data[lights.directional_count..];
    let grid = ClusterGrid::new(camera, viewport, Default::default());
    data.cluster = grid.view;
    let (words, _) = clusters.pack_view(
        (!local.is_empty()).then(|| {
            grid.assign(
                lights.directional_count,
                local.iter().map(LightData::sphere),
            )
        }),
        None::<std::iter::Empty<_>>,
        limits.max_storage_buffer_binding_size,
    )?;
    let cluster_words = append_storage(bytes, nonempty(words, &0), limits)?;
    let surface = SurfaceView {
        world_to_view_normal: camera
            .world_to_view_normal()
            .to_cols_array_2d()
            .map(|axis| Vec3::from_array(axis).extend(0.0).to_array()),
        fog_range: [0.0; 4],
        viewport: [0.0, 0.0, side as f32, side as f32],
    };
    let alignment = limits.min_uniform_buffer_offset_alignment as usize;
    Ok(ViewBindings {
        main: append(bytes, bytemuck::bytes_of(&data), alignment)?,
        surface: append(bytes, bytemuck::bytes_of(&surface), alignment)?,
        shadow_camera: None,
        atmosphere: None,
        cluster_words,
        first_cascade: None,
        lighting: lighting.clone(),
    })
}
