use std::{collections::HashMap, f32::consts::FRAC_PI_2};

use bytemuck::Zeroable;
use nara_core::{Affine3A, Mat4, Vec2, Vec3, camera::rh::view::look_to_mat4};
use nara_render_core::{
    Extent2d, RenderViewId, ViewportRect,
    gpu::{GraphPass, RenderPassContext, ViewGraph, WgpuRenderError},
    graph::PassId,
};
use nara_scene::spatial::Frustum;

use crate::{MaterialLayoutTier, Projection3d, WorldWind3dView, wind::WindNoise};

use super::super::{
    Alpha, DeviceData, DrawPass, Gpu3dPass, MeshPool, Scene, ShadowFallback,
    clusters::{ClusterGrid, ClusterLists},
    ibl::{self, CaptureWork},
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
    pub(in crate::gpu) fn plan_probe_capture(
        &self,
        graph: &mut ViewGraph<'_>,
        view: RenderViewId,
        step: u8,
    ) -> Result<(), WgpuRenderError> {
        let environments = self.scene.environments(graph.device());
        let captures = environments.captures(&self.scene);
        if environments.bake_view != Some(view) || captures.clone().next().is_none() {
            return Ok(());
        }
        let mut materials = self.material_requests.borrow_mut();
        for &index in &self.scene.instances.order {
            if captures
                .clone()
                .any(|request| captures_draw(&self.scene, index, request))
            {
                materials.add(&self.scene, index, DrawPass::Probe, false);
            }
        }
        let scratch = graph.transient("3d.probe_radiance", ibl::radiance_descriptor());
        graph.add_pass(PassId("3d.probe_capture"), step, &[], &[scratch]);
        Ok(())
    }

    pub(in crate::gpu) fn record_probe_capture(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let environments = self.scene.environments(context.device);
        let Some(view) = environments.bake_view else {
            return Ok(());
        };
        let gpu = self.gpu.as_mut().expect("3D device data initialized");
        let mut captures = Vec::new();
        for request in environments.captures(&self.scene) {
            if let Some(work) = gpu
                .ibl
                .prepare_capture(context, request, environments.keys())?
            {
                captures.push((request, work));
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
        gpu.lightmaps
            .prepare(context, &mut self.scene.instances, &self.lightmap_views);
        let draws = gpu
            .instances
            .upload(context, &mut self.scene.instances)?
            .clone();
        for (request, work) in captures {
            gpu.capture_probe(
                context,
                (&self.scene, &self.driven.pool, self.frame, view),
                (
                    &draws,
                    &wind,
                    &mut self.light_clusters,
                    &mut self.upload_bytes,
                ),
                request,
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
        && !draw.dithered
        && !draw.route.scene_color
        && material.images.render_image.is_none()
        && material
            .custom
            .as_ref()
            .is_none_or(|custom| !custom.options().uses_scene_color)
}

struct CaptureFace {
    index: u32,
    frustum: Frustum,
    view: ViewBindings,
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
        request: CaptureRequest,
        work: &CaptureWork,
    ) -> Result<(), WgpuRenderError> {
        let limits = context.device.limits();
        let lights = scene.capture_lighting(request.settings.capture_layers);
        bytes.clear();
        let tiles = append_storage(bytes, bytemuck::bytes_of(&TileData::zeroed()), &limits)?;
        let lighting = append_lighting(
            bytes,
            &limits,
            (&lights, request.origin, &self.lightmaps),
            None,
            tiles,
            &mut Vec::new(),
        )?;
        let mut faces = Vec::new();
        for index in work.faces.clone() {
            faces.push(capture_face(
                bytes,
                clusters,
                &limits,
                (&lights, &lighting, wind),
                request,
                index,
            )?);
        }
        let indices: Vec<_> = (0..scene.instances.draws.len() as u32).collect();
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
        let relative = Affine3A::from_translation(-request.origin);
        self.commands.clear();
        for &index in &scene.instances.order {
            if captures_draw(scene, index, request) {
                let command = self.command_for(
                    context,
                    (scene, Some(pool), frame, false),
                    index,
                    DrawPass::Probe,
                    (None, None),
                    false,
                )?;
                self.commands.push(command);
            }
        }
        self.commands.sort_by(|a, b| {
            let a = &scene.instances.draws[a.index];
            let b = &scene.instances.draws[b.index];
            let blended = |draw: &super::super::instances::Draw| {
                scene.instances.materials.get(draw.material).alpha == Alpha::Blend
            };
            let distance = |position: Vec3| {
                request
                    .origin
                    .as_dvec3()
                    .distance_squared(position.as_dvec3())
            };
            blended(a).cmp(&blended(b)).then_with(|| {
                if blended(a) {
                    distance(b.center).total_cmp(&distance(a.center))
                } else {
                    std::cmp::Ordering::Equal
                }
            })
        });
        for face in faces {
            data.views.insert(view, face.view);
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
            for command in &self.commands {
                let draw = &scene.instances.draws[command.index];
                if draw
                    .bounds
                    .and_then(|bounds| bounds.transformed(relative))
                    .is_some_and(|bounds| !face.frustum.intersects_aabb(bounds))
                {
                    continue;
                }
                let bindings = match command.view_tier {
                    MaterialLayoutTier::FullPbr => &full,
                    MaterialLayoutTier::LeanPbr => &lean,
                    MaterialLayoutTier::UnlitCustom => &unlit,
                };
                pass.set_bind_group(0, bindings, &[]);
                let slot = command.index as u32;
                calls += command.draw(&mut pass, scene, slot..slot + 1);
            }
            drop(pass);
            context.record_draw_calls(calls);
        }
        self.commands.clear();
        Ok(())
    }
}

fn capture_face(
    bytes: &mut Vec<u8>,
    clusters: &mut ClusterLists,
    limits: &wgpu::Limits,
    (lights, lighting, wind): (&ViewLights, &super::LightBindings, &WorldWind3dView<'_>),
    request: CaptureRequest,
    index: u32,
) -> Result<CaptureFace, WgpuRenderError> {
    const CAMERA: WgpuRenderError =
        WgpuRenderError::InvalidTarget("invalid reflection capture camera");
    let side = request.settings.resolution;
    let extent = Extent2d::new(side, side).ok_or(CAMERA)?;
    let viewport = ViewportRect::from_extent(extent).ok_or(CAMERA)?;
    let (direction, up) = FACE_AXES[index as usize];
    let transform =
        Mat4::from_translation(request.origin) * look_to_mat4(Vec3::ZERO, direction, up).inverse();
    let projection = Projection3d::Perspective {
        fov_y: FRAC_PI_2,
        near: request.settings.near,
        far: Some(request.settings.far),
    };
    let camera = projection
        .view_mapping(transform, viewport)
        .and_then(Camera::new)
        .ok_or(CAMERA)?;
    let clip = camera.relative_clip(request.origin);
    let frustum = Frustum::from_clip_matrix(clip).ok_or(CAMERA)?;
    let mut data = ViewData::zeroed();
    data.world_to_clip = clip.to_cols_array_2d();
    data.clip_to_world = clip.inverse().to_cols_array_2d();
    data.prev_world_to_clip = data.world_to_clip;
    data.camera_world_origin = request.origin.extend(0.0).to_array();
    data.eye = request.origin.extend(1.0).to_array();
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
    let phase = (Vec2::new(request.origin.x, request.origin.z).as_dvec2()
        - params.direction.as_dvec2() * (f64::from(params.speed) * f64::from(time)))
        / f64::from(params.noise_scale);
    data.wind_uv_origin = [
        phase.x.rem_euclid(1.0) as f32,
        phase.y.rem_euclid(1.0) as f32,
        0.0,
        0.0,
    ];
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
    Ok(CaptureFace {
        index,
        frustum,
        view: ViewBindings {
            main: append(bytes, bytemuck::bytes_of(&data), alignment)?,
            surface: append(bytes, bytemuck::bytes_of(&surface), alignment)?,
            shadow_camera: None,
            atmosphere: None,
            cluster_words,
            first_cascade: None,
            lighting: lighting.clone(),
        },
    })
}
