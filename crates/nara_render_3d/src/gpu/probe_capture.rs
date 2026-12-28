use nara_render_core::gpu::ViewStepId;
use std::{collections::HashMap, f32::consts::FRAC_PI_2};

use bytemuck::Zeroable;
use nara_core::{Affine3A, BoundingSphere, Mat4, Vec3, camera::rh::view::look_to_mat4};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderViewId, ViewportRect,
    gpu::{
        RenderPassContext, ViewGraph, ViewPassResources, WgpuRenderError, begin_raster_pass,
        color_attachment, depth_attachment,
    },
    graph::PassId,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::{CameraProjection, WindField3d, wind::WindNoise};

use super::super::{
    DeviceData, DrawPass, Gpu3dPass, MeshDrawContext, MeshPool, Scene, ShadowFallback,
    batch::{BatchScratch, ViewBatches},
    clusters::{ClusterGrid, ClusterLists},
    ibl::{self, CaptureWork, IblCache},
    lighting::{LightData, ViewLights},
    local_shadows::TileData,
    material::SurfaceData,
    reflections::{CaptureRequest, Probe},
    scene::{ViewData, ViewGeometry},
};
use super::{
    FrameData, PbrLightingBindings, PbrViewGroups, SurfaceView, ViewBindings, WindBindings, append,
    append_lighting, append_storage, nonempty,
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
        self.scene
            .reflection_extractor
            .sync_capture_domains(world, self.gpu.as_mut().map(|gpu| &mut gpu.ibl));
        if world.component_id::<crate::ReflectionCapture3d>().is_none() {
            return;
        }
        let views = frames
            .iter()
            .flat_map(|frame| frame.views())
            .filter_map(|view| {
                let frustum = Frustum::from_clip_matrix(view.mapping_3d()?.world_to_clip_matrix())?;
                let layers = RenderLayers::from_mask(view.view_layers);
                // This pass plans captures across all targets and only needs their combined admission.
                Some((1, layers, frustum))
            });
        let mut probes = Vec::new();
        self.scene
            .reflection_extractor
            .capture(world, views, &mut probes);
        let ibl = self.gpu.as_ref().map(|gpu| &gpu.ibl);
        self.lod_views
            .probes
            .extend(
                probes
                    .iter()
                    .filter_map(Probe::dynamic_capture)
                    .filter_map(|capture| {
                        let (request, _) = IblCache::plan_capture(ibl, capture.request())?;
                        Some((request, capture.local_origin(request.absolute_origin())))
                    }),
            );
    }

    pub(in crate::gpu) fn plan_lightmaps(
        &self,
        batches: &ViewBatches,
        directional_cookies: bool,
        view: &nara_render_core::ExtractedView,
        limit: u64,
    ) {
        // Retain indices into the immutable target capture, then use the jittered
        // raster grid for exact cell coverage at upload time.
        if let Some(effects) = &self.effects {
            let mut requests = self.lightmap_views.borrow_mut();
            batches.decals.borrow_mut().plan(
                batches,
                view,
                effects.lit_decals_snapshot(),
                limit,
                |item| requests.add_decal(item),
            );
        }
        let lit = batches.needs_lighting();
        if !lit && !directional_cookies {
            return;
        }
        let mut lightmaps = self.lightmap_views.borrow_mut();
        lightmaps.add_cookies(
            self.target_captures
                .active()
                .scene
                .lighting(batches.visibility.layers)
                .visible_cookies(|center, radius| {
                    lit && BoundingSphere::new(center, radius)
                        .is_none_or(|sphere| batches.frustum.intersects_sphere(sphere))
                }),
            true,
        );
        if !lit {
            return;
        }
        for (index, _) in batches.mesh_slots(&self.target_captures.active().draws.instances) {
            let draw = &self.scene.instances.draws[index];
            if draw.has_lightmap_request()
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
        step: ViewStepId,
        first_declaration: bool,
    ) -> Result<(), WgpuRenderError> {
        let ibl = self
            .gpu
            .as_ref()
            .filter(|gpu| gpu.device == *graph.device())
            .map(|gpu| &gpu.ibl);
        let capture = self.target_captures.active();
        let scene = self.scene.view(&capture.scene);
        let environments = scene.environments(graph.device(), ibl);
        if environments.bake_view != Some(view) {
            return Ok(());
        }
        let mut materials = capture.material_requests.borrow_mut();
        let mut lightmaps = self.lightmap_views.borrow_mut();
        let mut scheduled = false;
        for capture in environments.probes().filter_map(Probe::dynamic_capture) {
            let Some((request, faces)) = IblCache::plan_capture(ibl, capture.request()) else {
                continue;
            };
            scheduled = true;
            let origin = capture.local_origin(request.absolute_origin());
            let faces = faces
                .map(|index| face_camera(request, origin, index))
                .collect::<Result<Vec<_>, _>>()?;
            if first_declaration {
                let lights = scene.capture_lighting(request.settings().capture_layers);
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
            }
            let visible = scene
                .instances
                .order
                .iter()
                .copied()
                .filter(|&index| {
                    captures_draw(&scene, index, request)
                        && faces.iter().any(|(camera, frustum)| {
                            face_sees(&scene, index, origin, *camera, frustum)
                        })
                })
                .inspect(|&index| {
                    if first_declaration && scene.instances.draws[index].has_lightmap_request() {
                        lightmaps.add_draw(index, false);
                    }
                });
            for index in scene.instances.host_variants(visible) {
                materials.add(&scene, index, DrawPass::Probe, (false, false, false), false);
            }
        }
        if scheduled {
            let scratch = graph.transient(
                crate::gpu::schedule::texture::PROBE_RADIANCE,
                ibl::radiance_descriptor(),
            );
            graph.add_pass(PassId("3d.probe_capture"), step, &[], &[scratch]);
        }
        Ok(())
    }

    pub(in crate::gpu) fn record_probe_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: ViewPassResources<'_>,
        time_seconds: f64,
    ) -> Result<(), WgpuRenderError> {
        let gpu = self.gpu.as_mut().expect("3D device data initialized");
        let capture = self.target_captures.active();
        let environments = capture.scene.environments(context.device, Some(&gpu.ibl));
        let Some(view) = environments.bake_view else {
            return Ok(());
        };
        let mut captures = Vec::new();
        for capture in environments.probes().filter_map(Probe::dynamic_capture) {
            if let Some(work) = gpu.ibl.prepare_capture(context, capture.request()) {
                let origin = capture.local_origin(work.request.absolute_origin());
                captures.push((work, origin));
            }
        }
        if captures.is_empty() {
            return Ok(());
        }
        let radiance = graph
            .write(crate::gpu::schedule::texture::PROBE_RADIANCE)?
            .texture
            .ok_or(WgpuRenderError::DeviceLost)?;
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
            .view(capture.wind.at_time(time_seconds));
        gpu.lightmaps.prepare(
            context,
            &mut self.scene.instances,
            self.lightmap_views.get_mut(),
        );
        let draws = gpu
            .instances
            .upload(context, &mut self.scene.instances)?
            .clone();
        for (work, origin) in captures {
            gpu.capture_probe(
                context,
                (
                    &self.scene.view(&capture.scene),
                    &self.driven.pool,
                    self.frame,
                    view,
                ),
                (
                    &draws,
                    &wind,
                    &mut self.light_clusters,
                    &mut self.upload_bytes,
                ),
                &work,
                origin,
            )?;
            gpu.ibl.finish_capture(context, &work, radiance)?;
        }
        Ok(())
    }
}

fn captures_draw(scene: &Scene, index: usize, request: CaptureRequest) -> bool {
    let draw = &scene.instances.draws[index];
    let material = scene.instances.materials.get(draw.material);
    draw.entity != request.key().1
        && request.settings().capture_layers.intersects(draw.layers)
        && scene.instances.shows_probe(request.key().1, draw)
        && !draw.route.scene_color
        && material.images.targets().next().is_none()
        && material.custom.as_ref().is_none_or(|custom| {
            !custom.options().uses_scene_color
                && custom.textures().all(|texture| texture.target().is_none())
        })
}

fn face_sees(
    scene: &Scene,
    index: usize,
    origin: Vec3,
    camera: ViewGeometry,
    frustum: &Frustum,
) -> bool {
    let draw = &scene.instances.draws[index];
    draw.bounds
        .and_then(|bounds| bounds.transformed(Affine3A::from_translation(-origin)))
        .and_then(|bounds| {
            crate::gpu::instances::screen_outline_bounds(
                bounds,
                camera.relative_clip(origin),
                camera.forward,
                draw.route.screen_outline_width,
            )
        })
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
            &super::InstanceStreams,
            &WindField3d,
            &mut ClusterLists,
            &mut Vec<u8>,
        ),
        work: &CaptureWork,
        origin: Vec3,
    ) -> Result<(), WgpuRenderError> {
        let request = work.request;
        let limits = context.device.limits();
        let lights = scene.capture_lighting(request.settings().capture_layers);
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
                        .filter(|&draw| face_sees(scene, draw, origin, camera, &frustum))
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
        let (buffer, residency) = context.upload_buffer_with_allocation(
            "nara_3d_probe_frame",
            wgpu::BufferUsages::COPY_SRC
                | wgpu::BufferUsages::UNIFORM
                | wgpu::BufferUsages::STORAGE,
            bytes,
        )?;
        let geometry = self.geometry.get(
            context,
            &self.pipelines.geometry_layout,
            draws,
            (&buffer, residency),
            [joints, instances, surfaces, morph],
            &scene.instances.morph,
        )?;
        let mut data = FrameData {
            buffer,
            buffer_residency: residency,
            views: HashMap::new(),
            shadow_views: Vec::new(),
            geometry,
            wind: WindBindings::new(context, wind),
            irradiance_grids: Vec::new(),
        };
        let ibl = self.ibl.capture_bindings(context)?;
        let probes = self.probe_buffer.empty(context);
        let fallback = self.screen_fallbacks.get_or_insert_with(|| {
            crate::ScreenLightingFallbacks::new(context.device, context.queue)
        });
        let (lightmaps, lightmap_id) = self.lightmaps.view(context, true);
        let shadow = self
            .shadow_fallback
            .get_or_insert_with(|| ShadowFallback::new(context));
        let lighting = PbrLightingBindings {
            ibl,
            probes,
            shadows: [shadow.cascades.clone(), shadow.atlas.clone()],
            lightmaps: lightmaps.clone(),
            screen_indirect_ao: fallback.indirect.clone(),
            contact_shadows: fallback.contact_shadows.clone(),
            cloud_shadow: None,
            residency: [None, None, None, None, None, Some(lightmap_id)],
        };
        for face in faces {
            data.views.insert(view, face.view);
            self.commands.clear();
            for batch in &face.batches {
                let command = self.command(
                    context,
                    MeshDrawContext::new(scene, Some(pool), frame),
                    batch.draw,
                    DrawPass::Probe,
                    (None, None),
                    false,
                )?;
                self.commands.push(command);
            }
            let mut views = PbrViewGroups::default();
            views.prepare(self.commands.iter().map(|command| command.view), |key| {
                data.material_view(
                    context,
                    &self.pipelines,
                    view,
                    key,
                    (&self.empty_froxel_lut, None),
                    (Some(&lighting), None),
                )
            })?;
            context.insert_debug_marker("3d.ibl.probe_capture");
            let mut pass = begin_raster_pass(
                context.encoder,
                "nara_3d_probe_face",
                &[color_attachment(
                    &work.targets.color[face.index as usize],
                    wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    None,
                )],
                Some(depth_attachment(
                    &work.targets.depth,
                    Some(wgpu::LoadOp::Clear(0.0)),
                    wgpu::StoreOp::Discard,
                )),
            );
            pass.set_bind_group(1, &data.geometry, &[]);
            let mut calls = 0;
            let mut state = crate::gpu::draw::DrawState::default();
            let mut bound_view = None;
            for (command, batch) in self.commands.iter().zip(face.batches) {
                if bound_view != Some(command.view) {
                    pass.set_bind_group(0, views.get(command.view)?, &[]);
                    bound_view = Some(command.view);
                }
                calls += command.draw(&mut state, &mut pass, scene, batch.instances);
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
    let side = request.settings().resolution;
    let extent = Extent2d::new(side, side).ok_or(CAPTURE_CAMERA)?;
    let viewport = ViewportRect::from_extent(extent).ok_or(CAPTURE_CAMERA)?;
    Ok((extent, viewport))
}

fn face_camera(
    request: CaptureRequest,
    origin: Vec3,
    index: u32,
) -> Result<(ViewGeometry, Frustum), WgpuRenderError> {
    let (_, viewport) = face_viewport(request)?;
    let (direction, up) = FACE_AXES[index as usize];
    let transform =
        Mat4::from_translation(origin) * look_to_mat4(Vec3::ZERO, direction, up).inverse();
    let projection = CameraProjection::Perspective {
        fov_y: FRAC_PI_2,
        near: request.settings().near,
        far: Some(request.settings().far),
    };
    let camera = projection
        .view_mapping(transform, viewport)
        .and_then(ViewGeometry::new)
        .ok_or(CAPTURE_CAMERA)?;
    let clip = camera.relative_clip(origin);
    let frustum = Frustum::from_clip_matrix(clip).ok_or(CAPTURE_CAMERA)?;
    Ok((camera, frustum))
}

fn capture_face(
    bytes: &mut Vec<u8>,
    clusters: &mut ClusterLists,
    limits: &wgpu::Limits,
    (lights, lighting, wind): (&ViewLights, &super::LightBindings, &WindField3d),
    request: CaptureRequest,
    (camera, direction, origin): (ViewGeometry, Vec3, Vec3),
) -> Result<ViewBindings, WgpuRenderError> {
    let (extent, viewport) = face_viewport(request)?;
    let side = request.settings().resolution;
    let clip = camera.relative_clip(origin);
    let mut data = ViewData::zeroed();
    data.world_to_clip = clip.to_cols_array_2d();
    data.clip_to_world = clip.inverse().to_cols_array_2d();
    data.prev_world_to_clip = data.world_to_clip;
    data.camera_world_origin = origin.extend(0.0).to_array();
    data.eye = origin.extend(1.0).to_array();
    data.forward = direction.extend(0.0).to_array();
    data.ambient = lights.ambient().extend(0.0).to_array();
    data.fog = super::super::fog::ViewFog::default();
    data.counts = [
        lights.data().len() as u32,
        0,
        0,
        lights.directional_count() as u32,
    ];
    data.set_scene_color_viewport(viewport, extent);
    data.globals = wind.globals(request.absolute_origin());
    let local = &lights.data()[lights.directional_count()..];
    let grid = ClusterGrid::new(camera, viewport, Default::default());
    data.cluster = grid.view;
    data.decal_view = [0; 4];
    let (words, _) = clusters.pack_view(
        (!local.is_empty()).then(|| {
            grid.assign(
                lights.directional_count(),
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
        atmosphere: None,
        cluster_words,
        first_cascade: None,
        lighting: lighting.clone(),
    })
}
