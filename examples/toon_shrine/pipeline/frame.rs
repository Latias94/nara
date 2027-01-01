//! Capture visible draws in world order and upload view-specific lighting and draw data.

use super::{PipelineCache, ToonMaterial, ToonSettings, ToonShrinePipeline};
use nara::{
    prelude::*,
    render_core::{ExtractedView, RenderFramePacket},
    render_wgpu::{RenderPassContext, ViewFrameInputs3d, ViewTemporalCuts, WgpuRenderError, wgpu},
};
use std::sync::Arc;

const SHADOW_HALF_WIDTH: f32 = 15.5;
const SHADOW_HALF_HEIGHT: f32 = 13.5;
const SHADOW_NEAR: f32 = 1.0;
const SHADOW_FAR: f32 = 52.0;
const MAX_POINT_LIGHTS: usize = 8;
const FOG_START: f32 = 14.0;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct GpuPointLight {
    pos_range: [f32; 4],
    color_intensity: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct ToonSceneUniform {
    view_proj: [[f32; 4]; 4],
    inv_view_proj: [[f32; 4]; 4],
    view_rot: [[f32; 4]; 4],
    shadow_view_proj: [[f32; 4]; 4],
    camera_pos: [f32; 4],
    sun_dir_shadow: [f32; 4],
    penumbra_scale: [f32; 4],
    sun_color_style: [f32; 4],
    shadow_tint_time: [f32; 4],
    bounce_tint_fog: [f32; 4],
    fog_color_star: [f32; 4],
    sky_zenith: [f32; 4],
    sky_mid: [f32; 4],
    sky_horizon: [f32; 4],
    cloud_lit: [f32; 4],
    cloud_shadow: [f32; 4],
    sun_disc_color: [f32; 4],
    viewport_counts: [f32; 4],
    lights: [GpuPointLight; MAX_POINT_LIGHTS],
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
pub(super) struct ToonDrawRecord {
    model: [[f32; 4]; 4],
    normal_matrix: [[f32; 4]; 4],
    base_color: [f32; 4],
    shadow_color: [f32; 4],
    emissive_spec: [f32; 4],
    outline_color_width: [f32; 4],
    params: [f32; 4], // x=spec_threshold, y=rim_strength, z=foliage_lift, w=cast_shadow
}

pub(super) struct CapturedDraw {
    pub(super) mesh: Arc<MeshAsset>,
    pub(super) cast_shadow: bool,
    pub(super) has_outline: bool,
}

// This showcase authors the cel palette in sRGB, including the derived ink and shadow tints.
fn srgb_to_linear(c: Color) -> [f32; 4] {
    Color::srgba(
        c.r.clamp(0.0, 1.0),
        c.g.clamp(0.0, 1.0),
        c.b.clamp(0.0, 1.0),
        c.a,
    )
    .to_array()
}

impl ToonShrinePipeline {
    pub(super) fn capture(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        for view in frames.iter().flat_map(|f| f.views()) {
            let camera = view.camera_entity;
            let cut = world
                .get::<Camera>(camera)
                .and_then(Camera::pbr)
                .and_then(|c| c.history_cut)
                .into_iter()
                .chain(world.get::<nara::render3d::CameraCut3d>(camera).copied())
                .map(nara::render3d::CameraCut3d::revision)
                .max();
            self.cuts.insert(camera, cut);
        }
        self.settings = world
            .get_resource::<ToonSettings>()
            .cloned()
            .unwrap_or_default();

        for (mesh, transform, mat, vis) in world.iter_entities().filter_map(|e| {
            Some((
                e.get::<Mesh3d>()?.0.inline_asset()?,
                e.get::<GlobalTransform>()?,
                e.get::<ToonMaterial>()?,
                e.get::<InheritedVisibility>(),
            ))
        }) {
            if vis.is_some_and(|v| !v.get()) {
                continue;
            }
            let model = Mat4::from(transform.affine());
            let normal_matrix = model.inverse().transpose();
            let base_lin = srgb_to_linear(mat.base_color);
            let shadow_lin = srgb_to_linear(mat.shadow_color);
            let outline_lin = srgb_to_linear(mat.outline_color);
            self.records.push(ToonDrawRecord {
                model: model.to_cols_array_2d(),
                normal_matrix: normal_matrix.to_cols_array_2d(),
                base_color: base_lin,
                shadow_color: shadow_lin,
                emissive_spec: [
                    mat.emissive.x,
                    mat.emissive.y,
                    mat.emissive.z,
                    mat.specular_strength,
                ],
                outline_color_width: [
                    outline_lin[0],
                    outline_lin[1],
                    outline_lin[2],
                    mat.outline_width,
                ],
                params: [
                    mat.specular_threshold,
                    mat.rim_strength,
                    mat.foliage_lift,
                    if mat.cast_shadow { 1.0 } else { 0.0 },
                ],
            });
            self.draws.push(CapturedDraw {
                mesh: Arc::clone(mesh),
                cast_shadow: mat.cast_shadow,
                has_outline: mat.outline_width > 0.01,
            });
        }

        // A storage binding needs a non-empty range even when only the sky is visible.
        if self.records.is_empty() {
            self.records.push(bytemuck::Zeroable::zeroed());
        }

        for e in world.iter_entities() {
            if self.point_lights.len() >= MAX_POINT_LIGHTS {
                break;
            }
            if let (Some(light), Some(tr)) = (e.get::<PointLight>(), e.get::<GlobalTransform>()) {
                let p = tr.translation();
                self.point_lights.push(GpuPointLight {
                    pos_range: [p.x, p.y, p.z, light.range],
                    color_intensity: [light.color.r, light.color.g, light.color.b, light.intensity],
                });
            }
        }
    }

    fn build_shadow_matrix(sun_dir: Vec3) -> Mat4 {
        let target = Vec3::new(0.0, 1.5, -0.5);
        let forward = sun_dir.normalize();
        let eye = target - forward * 24.0;
        let up_hint = if forward.y.abs() > 0.95 {
            Vec3::Z
        } else {
            Vec3::Y
        };
        let right = forward.cross(up_hint).normalize();
        let up = right.cross(forward);
        let view = Mat4::from_cols(
            Vec4::new(right.x, up.x, -forward.x, 0.0),
            Vec4::new(right.y, up.y, -forward.y, 0.0),
            Vec4::new(right.z, up.z, -forward.z, 0.0),
            Vec4::new(-right.dot(eye), -up.dot(eye), forward.dot(eye), 1.0),
        );
        // Symmetric orthographic projection mapping [-near, -far] -> [0, 1] for wgpu depth.
        let inv_depth = 1.0 / (SHADOW_FAR - SHADOW_NEAR);
        let proj = Mat4::from_cols(
            Vec4::new(1.0 / SHADOW_HALF_WIDTH, 0.0, 0.0, 0.0),
            Vec4::new(0.0, 1.0 / SHADOW_HALF_HEIGHT, 0.0, 0.0),
            Vec4::new(0.0, 0.0, -inv_depth, 0.0),
            Vec4::new(0.0, 0.0, -SHADOW_NEAR * inv_depth, 1.0),
        );
        proj * view
    }

    pub(super) fn prepare_view_gpu_data(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
    ) -> Result<(ViewFrameContext3d, wgpu::BindGroup), WgpuRenderError> {
        // Every view of this frame shares the same captured geometry and draw order.
        if self.frame_meshes.len() != self.draws.len() {
            self.frame_meshes.clear();
            let cache = self
                .meshes
                .get_or_insert_with(|| nara::render_wgpu::GpuMeshCache::new(context.device, 512));
            for draw in &self.draws {
                self.frame_meshes.push(super::mesh::ensure_mesh(
                    context, cache, &draw.mesh, self.frame,
                )?);
            }
        }
        let settings = &self.settings;
        let preset = settings.time_of_day.lighting();

        let frame = ViewFrameContext3d::build(
            context,
            view,
            ViewFrameInputs3d {
                cuts: ViewTemporalCuts {
                    geometry: self.cuts.get(&view.camera_entity).copied().flatten(),
                    lighting: None,
                    upscaler: None,
                },
                sun_direction: preset.sun_dir,
                sun_radiance: preset.sun_color.into(),
                ambient_color: preset.bounce_tint.into(),
                sky_horizon: preset.sky_horizon.into(),
                sky_zenith: preset.sky_zenith.into(),
                fog_color: preset.fog_color.into(),
                fog_params: Vec4::new(0.0, 0.0, preset.fog_density, FOG_START),
                fog_mode: 2,
                ..Default::default()
            },
        )?;
        let view_rot = Mat4::from_mat3(
            view.mapping_3d()
                .and_then(|mapping| mapping.world_to_view_normal_matrix())
                .unwrap_or(Mat3::IDENTITY),
        );
        let shadow_view_proj = Self::build_shadow_matrix(preset.sun_dir);

        let mut lights = [GpuPointLight {
            pos_range: [0.0; 4],
            color_intensity: [0.0; 4],
        }; MAX_POINT_LIGHTS];
        for (dst, src) in lights.iter_mut().zip(&self.point_lights) {
            *dst = *src;
        }

        let uniform = ToonSceneUniform {
            view_proj: frame.view_proj.to_cols_array_2d(),
            inv_view_proj: frame.inv_view_proj.to_cols_array_2d(),
            view_rot: view_rot.to_cols_array_2d(),
            shadow_view_proj: shadow_view_proj.to_cols_array_2d(),
            camera_pos: frame.camera_position.extend(1.0).to_array(),
            sun_dir_shadow: [
                preset.sun_dir.x,
                preset.sun_dir.y,
                preset.sun_dir.z,
                if settings.shadows_enabled { 1.0 } else { 0.0 },
            ],
            penumbra_scale: match settings.shadow_filter {
                ShadowFilterMode::Pcf => [0.0; 4],
                ShadowFilterMode::Pcss {
                    light_angular_radius,
                    pcss_penumbra_scale,
                } => {
                    let radius = (SHADOW_FAR - SHADOW_NEAR)
                        * light_angular_radius.tan()
                        * pcss_penumbra_scale;
                    [
                        radius / (2.0 * SHADOW_HALF_WIDTH),
                        radius / (2.0 * SHADOW_HALF_HEIGHT),
                        0.0,
                        0.0,
                    ]
                }
            },
            sun_color_style: [
                preset.sun_color.x,
                preset.sun_color.y,
                preset.sun_color.z,
                settings.style as u32 as f32,
            ],
            shadow_tint_time: [
                preset.shadow_tint.x,
                preset.shadow_tint.y,
                preset.shadow_tint.z,
                settings.time_seconds,
            ],
            bounce_tint_fog: [
                preset.bounce_tint.x,
                preset.bounce_tint.y,
                preset.bounce_tint.z,
                preset.fog_density,
            ],
            fog_color_star: [
                preset.fog_color.x,
                preset.fog_color.y,
                preset.fog_color.z,
                preset.star_strength,
            ],
            sky_zenith: [
                preset.sky_zenith.x,
                preset.sky_zenith.y,
                preset.sky_zenith.z,
                1.0,
            ],
            sky_mid: [preset.sky_mid.x, preset.sky_mid.y, preset.sky_mid.z, 1.0],
            sky_horizon: [
                preset.sky_horizon.x,
                preset.sky_horizon.y,
                preset.sky_horizon.z,
                FOG_START,
            ],
            cloud_lit: [
                preset.cloud_lit.x,
                preset.cloud_lit.y,
                preset.cloud_lit.z,
                1.0,
            ],
            cloud_shadow: [
                preset.cloud_shadow.x,
                preset.cloud_shadow.y,
                preset.cloud_shadow.z,
                1.0,
            ],
            sun_disc_color: [
                preset.sun_disc_color.x,
                preset.sun_disc_color.y,
                preset.sun_disc_color.z,
                1.0,
            ],
            viewport_counts: [
                view.viewport.physical_width as f32,
                view.viewport.physical_height as f32,
                self.point_lights.len() as f32,
                preset.lantern_scale,
            ],
            lights,
        };

        let scene_ub = context.upload_buffer(
            "toon_shrine.scene_ub",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::bytes_of(&uniform),
        )?;
        let draws_sb = context.upload_buffer(
            "toon_shrine.draws_sb",
            wgpu::BufferUsages::STORAGE,
            bytemuck::cast_slice(&self.records),
        )?;

        let cache = self
            .cache
            .get_or_insert_with(|| PipelineCache::new(context));
        let scene_bg = self
            .scene_groups
            .get_or_create(&(scene_ub.clone(), draws_sb.clone()), self.frame, || {
                nara::render_wgpu::GpuContext::create_bind_group(
                    context.device,
                    &wgpu::BindGroupDescriptor {
                        label: Some("toon_shrine.scene_bg"),
                        layout: &cache.scene_bgl,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: scene_ub.as_entire_binding(),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: draws_sb.as_entire_binding(),
                            },
                        ],
                    },
                )
            })
            .clone();
        Ok((frame, scene_bg))
    }
}
