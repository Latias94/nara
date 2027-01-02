use std::mem::size_of;

use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Affine3A, Vec2, Vec3};
use nara_render_core::{ExtractedView, ViewMapping3d, gpu::WgpuRenderError};
#[cfg(test)]
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::vfx::{
    MAX_VFX_INSTANCES_PER_FRAME, QuadFacing, RibbonPoint, VfxGeometry, VfxItem, VfxScene,
};

use nara_render_3d::{
    CameraGeometry3d as Camera, ViewJitter3d,
    view_fog::{FogCamera, ViewFog},
};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ViewUniform {
    relative_to_clip: [[f32; 4]; 4],
    clip_to_relative: [[f32; 4]; 4],
    pub(super) region: nara_render_core::gpu::RegionUniform,
    depth_axis: [f32; 4],
    fog_camera: FogCamera,
    pub(super) atmosphere: nara_render_3d::AtmosphereLut,
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct Instance {
    start_softness: [f32; 4],
    end_scale: [f32; 4],
    start_side_v: [f32; 4],
    end_side_v: [f32; 4],
    start_color: [f32; 4],
    end_color: [f32; 4],
    uv_rect: [f32; 4],
    orientation: [f32; 4],
}

impl Instance {
    pub(super) const LAYOUT: wgpu::VertexBufferLayout<'static> = wgpu::VertexBufferLayout {
        array_stride: size_of::<Self>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![
            8 => Float32x4, 9 => Float32x4, 10 => Float32x4,
            11 => Float32x4, 12 => Float32x4, 13 => Float32x4,
            14 => Float32x4, 15 => Float32x4,
        ],
    };

    fn strip(
        start: Side,
        end: Side,
        vertical: Vec3,
        softness: f32,
        uv_rect: [f32; 4],
    ) -> (Self, Option<Aabb3d>, Vec3) {
        let min =
            (start.center - start.axis.abs()).min(end.center - end.axis.abs()) - vertical.abs();
        let max =
            (start.center + start.axis.abs()).max(end.center + end.axis.abs()) + vertical.abs();
        (
            Self {
                start_softness: start.center.extend(softness).to_array(),
                end_scale: end.center.extend(0.0).to_array(),
                start_side_v: start.axis.extend(start.v).to_array(),
                end_side_v: end.axis.extend(end.v).to_array(),
                start_color: start.color,
                end_color: end.color,
                uv_rect,
                orientation: vertical.extend(0.0).to_array(),
            },
            Aabb3d::new(min, max).filter(|_| start.axis.is_finite() && end.axis.is_finite()),
            start.center * 0.5 + end.center * 0.5,
        )
    }
}

struct Side {
    center: Vec3,
    axis: Vec3,
    v: f32,
    color: [f32; 4],
}

pub(super) struct PreparedItem {
    pub(super) instance: Instance,
    pub(super) style: usize,
    pub(super) depth: f32,
    original_index: usize,
}

#[derive(Default)]
pub(super) struct ViewInstances {
    pub(super) items: Vec<PreparedItem>,
    // Counts refer to the captured candidates for this view. Submitted count is items.len().
    pub(super) culled: usize,
    pub(super) dropped: usize,
}

impl ViewInstances {
    #[cfg(test)]
    pub(super) fn prepare(
        &mut self,
        scene: &VfxScene,
        view_state: (
            &ExtractedView,
            &nara_render_3d::ViewVisibility,
            ViewJitter3d,
        ),
        fog: ViewFog,
    ) -> Result<ViewUniform, WgpuRenderError> {
        self.prepare_with_origin(scene, view_state, None, fog)
    }

    pub(super) fn prepare_with_origin(
        &mut self,
        scene: &VfxScene,
        (view, visibility, jitter): (
            &ExtractedView,
            &nara_render_3d::ViewVisibility,
            ViewJitter3d,
        ),
        raster_origin: Option<Vec3>,
        fog: ViewFog,
    ) -> Result<ViewUniform, WgpuRenderError> {
        const INVALID: WgpuRenderError =
            WgpuRenderError::InvalidTarget("3D VFX requires a valid camera projection");
        self.items.clear();
        self.culled = 0;
        self.dropped = 0;
        let mapping = view.mapping_3d().ok_or(INVALID)?;
        let camera = Camera::new(mapping).ok_or(INVALID)?;
        let origin = raster_origin.unwrap_or_else(|| camera.relative_origin(None));
        let relative = ViewMapping3d::new(camera.relative_clip(origin)).ok_or(INVALID)?;
        let camera = Camera::new(relative).ok_or(INVALID)?;
        let sort_near = camera.near_center;
        let mut relative_fog = fog.relative_to(origin);
        relative_fog.set_near_center(camera.near_center);
        let relative_to_clip = jitter.raster_clip(relative.world_to_clip_matrix());
        let clip_to_relative = jitter.raster_clip_inverse(relative.clip_to_world_matrix());
        let frustum = Frustum::from_clip_matrix(relative_to_clip).ok_or(INVALID)?;
        let right = clip_to_relative
            .x_axis
            .truncate()
            .try_normalize()
            .ok_or(INVALID)?;
        let up = clip_to_relative
            .y_axis
            .truncate()
            .try_normalize()
            .ok_or(INVALID)?;
        let facing = Facing {
            camera,
            origin,
            sort_near,
            right,
            up,
        };
        self.items
            .try_reserve(scene.items.len().min(MAX_VFX_INSTANCES_PER_FRAME))
            .map_err(|_| WgpuRenderError::Capacity("3D VFX view instances"))?;
        for (index, item) in scene.items.iter().enumerate() {
            let style = &scene.styles[item.style];
            if visibility.sees(style.entity, style.layers)
                && let Some(prepared) = facing.prepare_item(scene, item, index, &frustum)
            {
                if self.items.len() < MAX_VFX_INSTANCES_PER_FRAME {
                    self.items.push(prepared);
                } else {
                    self.dropped += 1;
                }
            } else {
                self.culled += 1;
            }
        }
        debug_assert_eq!(
            self.items.len() + self.culled + self.dropped,
            scene.items.len()
        );
        self.items.sort_unstable_by(|a, b| {
            b.depth
                .total_cmp(&a.depth)
                .then(a.original_index.cmp(&b.original_index))
        });
        let viewport = view.viewport;
        Ok(ViewUniform {
            relative_to_clip: relative_to_clip.to_cols_array_2d(),
            clip_to_relative: clip_to_relative.to_cols_array_2d(),
            region: nara_render_core::gpu::RegionUniform::try_from(nara_render_core::ImageRegion {
                active: viewport,
                allocation: nara_render_core::Extent2d {
                    width: viewport.physical_x.saturating_add(viewport.physical_width),
                    height: viewport.physical_y.saturating_add(viewport.physical_height),
                },
            })
            .map_err(|_| INVALID)?,
            depth_axis: camera.depth_axis.extend(0.0).to_array(),
            fog_camera: FogCamera::new(camera, relative_fog),
            atmosphere: Default::default(),
        })
    }
}

struct Facing {
    camera: Camera,
    origin: Vec3,
    sort_near: Vec3,
    right: Vec3,
    up: Vec3,
}

impl Facing {
    fn prepare_item(
        &self,
        scene: &VfxScene,
        item: &VfxItem,
        original_index: usize,
        frustum: &Frustum,
    ) -> Option<PreparedItem> {
        let soft = item.soft_depth;
        let (instance, bounds, center) = match &item.geometry {
            VfxGeometry::Quad {
                center,
                size,
                color,
                facing,
            } => {
                let center = self.relative_center(*center);
                let (side, vertical) = self.quad_axes(center, *size, facing);
                Instance::strip(
                    Side {
                        center,
                        axis: side,
                        color: *color,
                        v: 1.0,
                    },
                    Side {
                        center,
                        axis: side,
                        color: *color,
                        v: 0.0,
                    },
                    vertical,
                    soft,
                    item.uv_rect,
                )
            }
            VfxGeometry::Mesh {
                center,
                orientation,
                scale,
                color,
            } => {
                let mesh = scene.styles[item.style].mesh.as_ref()?;
                let center = self.relative_center(*center);
                let transform = Affine3A::from_scale_rotation_translation(
                    Vec3::splat(*scale),
                    *orientation,
                    center,
                );
                let relative_bounds = mesh.bounds().transformed(transform)?;
                (
                    Instance {
                        start_softness: center.extend(soft).to_array(),
                        end_scale: [0.0, 0.0, 0.0, *scale],
                        start_color: *color,
                        uv_rect: item.uv_rect,
                        orientation: orientation.to_array(),
                        ..Instance::zeroed()
                    },
                    Some(relative_bounds),
                    relative_bounds.center(),
                )
            }
            VfxGeometry::Ribbon { start, end } => Instance::strip(
                self.ribbon_side(*start),
                self.ribbon_side(*end),
                Vec3::ZERO,
                soft,
                item.uv_rect,
            ),
        };
        // Transparent meshes use the extracted near center as their depth origin.
        let depth = (center - self.sort_near).dot(self.camera.depth_axis);
        if !depth.is_finite() || !frustum.intersects_aabb(bounds?) {
            return None;
        }
        Some(PreparedItem {
            instance,
            style: item.style,
            depth,
            original_index,
        })
    }

    fn relative_center(&self, center: [f64; 3]) -> Vec3 {
        Vec3::from_array(std::array::from_fn(|axis| {
            (center[axis] - f64::from(self.origin[axis])) as f32
        }))
    }

    fn quad_axes(&self, center: Vec3, size: Vec2, facing: &QuadFacing) -> (Vec3, Vec3) {
        let half = size * 0.5;
        match facing {
            QuadFacing::Screen => (self.right * half.x, self.up * half.y),
            QuadFacing::YAxis => {
                let right = Vec3::Y
                    .cross(self.toward_eye(center))
                    .try_normalize()
                    .or_else(|| (self.right * Vec3::new(1.0, 0.0, 1.0)).try_normalize())
                    .unwrap_or(Vec3::X);
                (right * half.x, Vec3::Y * half.y)
            }
            QuadFacing::Velocity {
                velocity,
                stretch_seconds,
            } => {
                let normal = self.camera.depth_axis.as_dvec3();
                let velocity = velocity.as_dvec3();
                let projected = velocity - normal * velocity.dot(normal);
                let speed = projected.length();
                if *stretch_seconds == 0.0 || speed <= 1e-6 {
                    return (self.right * half.x, self.up * half.y);
                }
                let long_axis = (projected / speed).as_vec3();
                let side = long_axis.cross(-self.camera.depth_axis).normalize_or_zero();
                let half_length = f64::from(half.y) + 0.5 * speed * f64::from(*stretch_seconds);
                (side * half.x, long_axis * half_length as f32)
            }
        }
    }

    fn ribbon_side(&self, point: RibbonPoint) -> Side {
        let center = (point.center.as_dvec3() - self.origin.as_dvec3()).as_vec3();
        let side = point
            .tangent
            .cross(self.toward_eye(center))
            .try_normalize()
            .or_else(|| point.tangent.cross(self.up).try_normalize())
            .unwrap_or(self.right);
        Side {
            center,
            axis: point.axis.unwrap_or(side * point.half_width),
            v: point.v,
            color: point.color,
        }
    }

    fn toward_eye(&self, position: Vec3) -> Vec3 {
        if self.camera.eye.w != 0.0 {
            (self.camera.eye.truncate().as_dvec3() - position.as_dvec3())
                .try_normalize()
                .map_or(-self.camera.depth_axis, |direction| direction.as_vec3())
        } else {
            -self.camera.depth_axis
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/vfx/geometry/inline_tests.rs"]
mod tests;
