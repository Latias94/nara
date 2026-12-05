use std::mem::size_of;

use bytemuck::{Pod, Zeroable};
use nara_core::{Aabb3d, Affine3A, Vec2, Vec3};
use nara_render_core::{ExtractedView, gpu::WgpuRenderError};
use nara_render_data::RenderLayers;
use nara_scene::spatial::Frustum;

use crate::vfx::{QuadFacing, RibbonPoint, VfxGeometry, VfxItem, VfxScene};

use super::super::{
    fog::{FogCamera, ViewFog},
    scene::Camera,
};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ViewUniform {
    world_to_clip: [[f32; 4]; 4],
    clip_to_world: [[f32; 4]; 4],
    viewport: [f32; 4],
    depth_axis: [f32; 4],
    fog_camera: FogCamera,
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
        softness: f32,
        uv_rect: [f32; 4],
    ) -> (Self, Option<Aabb3d>, Vec3) {
        let min = (start.center - start.axis.abs()).min(end.center - end.axis.abs());
        let max = (start.center + start.axis.abs()).max(end.center + end.axis.abs());
        (
            Self {
                start_softness: start.center.extend(softness).to_array(),
                end_scale: end.center.extend(0.0).to_array(),
                start_side_v: start.axis.extend(start.v).to_array(),
                end_side_v: end.axis.extend(end.v).to_array(),
                start_color: start.color,
                end_color: end.color,
                uv_rect,
                orientation: [0.0; 4],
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
}

impl ViewInstances {
    pub(super) fn prepare(
        &mut self,
        scene: &VfxScene,
        (view, layers): (&ExtractedView, RenderLayers),
        fog: ViewFog,
    ) -> Result<ViewUniform, WgpuRenderError> {
        const INVALID: WgpuRenderError =
            WgpuRenderError::InvalidTarget("3D VFX requires a valid camera projection");
        self.items.clear();
        let mapping = view.mapping_3d().ok_or(INVALID)?;
        let camera = Camera::new(mapping).ok_or(INVALID)?;
        let from_world = mapping.world_to_clip_matrix();
        let to_world = mapping.clip_to_world_matrix();
        let frustum = Frustum::from_clip_matrix(from_world).ok_or(INVALID)?;
        let right = to_world.x_axis.truncate().try_normalize().ok_or(INVALID)?;
        let up = to_world.y_axis.truncate().try_normalize().ok_or(INVALID)?;
        let facing = Facing { camera, right, up };
        self.items
            .try_reserve(scene.items.len())
            .map_err(|_| WgpuRenderError::Capacity("3D VFX view instances"))?;
        for (index, item) in scene.items.iter().enumerate() {
            if !layers.intersects(scene.styles[item.style].layers) {
                continue;
            }
            if let Some(prepared) = facing.prepare_item(scene, item, index, &frustum) {
                self.items.push(prepared);
            }
        }
        self.items.sort_unstable_by(|a, b| {
            b.depth
                .total_cmp(&a.depth)
                .then(a.original_index.cmp(&b.original_index))
        });
        let viewport = view.viewport;
        Ok(ViewUniform {
            world_to_clip: from_world.to_cols_array_2d(),
            clip_to_world: to_world.to_cols_array_2d(),
            viewport: [
                viewport.physical_x as f32,
                viewport.physical_y as f32,
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            ],
            depth_axis: camera.depth_axis.extend(0.0).to_array(),
            fog_camera: FogCamera::new(camera, fog),
        })
    }
}

struct Facing {
    camera: Camera,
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
                let (side, vertical) = self.quad_axes(*center, *size, facing);
                Instance::strip(
                    Side {
                        center: *center - vertical,
                        axis: side,
                        color: *color,
                        v: 1.0,
                    },
                    Side {
                        center: *center + vertical,
                        axis: side,
                        color: *color,
                        v: 0.0,
                    },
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
                let transform = Affine3A::from_scale_rotation_translation(
                    Vec3::splat(*scale),
                    *orientation,
                    *center,
                );
                let world_bounds = mesh.bounds().transformed(transform)?;
                (
                    Instance {
                        start_softness: center.extend(soft).to_array(),
                        end_scale: [0.0, 0.0, 0.0, *scale],
                        start_color: *color,
                        uv_rect: item.uv_rect,
                        orientation: orientation.to_array(),
                        ..Instance::zeroed()
                    },
                    Some(world_bounds),
                    world_bounds.center(),
                )
            }
            VfxGeometry::Ribbon { start, end } => Instance::strip(
                self.ribbon_side(*start),
                self.ribbon_side(*end),
                soft,
                item.uv_rect,
            ),
        };
        let depth = self.camera.distance(center);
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
        let side = point
            .tangent
            .cross(self.toward_eye(point.center))
            .try_normalize()
            .or_else(|| point.tangent.cross(self.up).try_normalize())
            .unwrap_or(self.right);
        Side {
            center: point.center,
            axis: side * point.half_width,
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
mod tests {
    use std::mem::offset_of;

    use nara_core::{Color, Mat4};
    use nara_ecs::Entity;
    use nara_render_core::{
        RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
        shader::builtin::{PBR_VFX, PBR_VFX_MSAA},
    };

    use crate::{
        Projection3d,
        vfx::{FULL_UV_RECT, VfxBlendMode, VfxStyle},
    };

    use super::*;

    #[test]
    fn rolled_camera_keeps_screen_axes_and_world_up_for_cylindrical_quads() {
        let rotation = Mat4::from_rotation_z(std::f32::consts::FRAC_PI_2);
        let view = view(rotation);
        let mapping = view.mapping_3d().unwrap();
        let to_world = mapping.clip_to_world_matrix();
        let facing = Facing {
            camera: Camera::new(mapping).unwrap(),
            right: to_world.x_axis.truncate().normalize(),
            up: to_world.y_axis.truncate().normalize(),
        };
        let center = Vec3::new(1.0, 0.0, -3.0);
        let axes = facing.quad_axes(center, Vec2::splat(2.0), &QuadFacing::Screen);
        assert!(axes.0.abs_diff_eq(Vec3::Y, 1e-6));
        assert!(axes.1.abs_diff_eq(Vec3::NEG_X, 1e-6));

        let axes = facing.quad_axes(center, Vec2::splat(2.0), &QuadFacing::YAxis);
        assert_eq!(axes.1, Vec3::Y);
        assert!(axes.0.dot(center).abs() < 1e-6);
        let axes = facing.quad_axes(
            center,
            Vec2::splat(2.0),
            &QuadFacing::Velocity {
                velocity: Vec3::new(2.0, 0.0, 80.0),
                stretch_seconds: 1.0,
            },
        );
        assert!(axes.1.abs_diff_eq(Vec3::X * 2.0, 1e-6));
    }

    #[test]
    fn perspective_view_culls_by_layer_and_frustum_then_sorts_visible_instances() {
        let quad = |z, style| VfxItem {
            geometry: VfxGeometry::Quad {
                center: Vec3::new(0.0, 0.0, z),
                size: Vec2::ONE,
                color: [1.0; 4],
                facing: QuadFacing::Screen,
            },
            soft_depth: 0.0,
            style,
            uv_rect: FULL_UV_RECT,
        };
        let scene = VfxScene {
            items: vec![
                quad(-2.0, 0),
                quad(1.0, 0),
                quad(-5.0, 0),
                quad(-2.0, 0),
                quad(-4.0, 1),
            ],
            styles: [RenderLayers::DEFAULT, RenderLayers::layer(1)]
                .into_iter()
                .map(|layers| VfxStyle {
                    mesh: None,
                    image: None,
                    layers,
                    blend: VfxBlendMode::Alpha,
                })
                .collect(),
        };
        let mut prepared = ViewInstances::default();
        let view = view(Mat4::IDENTITY);
        prepared
            .prepare(&scene, (&view, RenderLayers::DEFAULT), ViewFog::default())
            .unwrap();
        let ordered = prepared
            .items
            .iter()
            .map(|item| item.original_index)
            .collect::<Vec<_>>();
        assert_eq!(ordered, [2, 0, 3]);
        prepared
            .prepare(&scene, (&view, RenderLayers::layer(1)), ViewFog::default())
            .unwrap();
        assert_eq!(prepared.items.len(), 1);
        assert_eq!(prepared.items[0].original_index, 4);
    }

    #[test]
    fn fog_camera_matches_the_vfx_view_uniform_in_both_sample_modes() {
        let offsets = [
            offset_of!(ViewUniform, world_to_clip),
            offset_of!(ViewUniform, clip_to_world),
            offset_of!(ViewUniform, viewport),
            offset_of!(ViewUniform, depth_axis),
            offset_of!(ViewUniform, fog_camera),
        ];
        for shader in [PBR_VFX, PBR_VFX_MSAA] {
            let module = naga::front::wgsl::parse_str(shader).unwrap();
            assert_eq!(module.global_variables.len(), 4);
            let (_, uniform) = module
                .global_variables
                .iter()
                .find(|(_, var)| {
                    var.binding
                        == Some(naga::ResourceBinding {
                            group: 0,
                            binding: 0,
                        })
                })
                .unwrap();
            let naga::TypeInner::Struct { members, span } = &module.types[uniform.ty].inner else {
                panic!("VFX view binding must be a struct");
            };
            assert_eq!(*span as usize, size_of::<ViewUniform>());
            assert!(
                members
                    .iter()
                    .map(|member| member.offset as usize)
                    .eq(offsets)
            );
        }
    }

    fn view(matrix: Mat4) -> ExtractedView {
        let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
        ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: Projection3d::default()
                .view_mapping(matrix, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        }
    }
}
