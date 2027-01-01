use bytemuck::{Pod, Zeroable};
use nara_ecs::World;
use nara_render_3d::{Camera, CameraShading3d, RenderDebugView3d, RenderFeature3dView};
use nara_render_core::{Extent2d, ExtractedView};

pub(super) fn is_lit_view(world: &World, view: &ExtractedView) -> bool {
    view.mapping_3d().is_some()
        && world
            .get::<RenderDebugView3d>(view.camera_entity)
            .is_none_or(|&mode| mode == RenderDebugView3d::None)
        && world
            .get::<Camera>(view.camera_entity)
            .and_then(Camera::pbr)
            .is_none_or(|camera| camera.shading == CameraShading3d::Lit)
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ScreenCamera {
    relative_to_clip: [[f32; 4]; 4],
    clip_to_relative: [[f32; 4]; 4],
    viewport: [u32; 4],
    forward: [f32; 4],
    eye: [f32; 4],
}

impl ScreenCamera {
    pub(super) fn new(view: &RenderFeature3dView<'_>) -> Self {
        let projection = view.raster_relative_world_to_clip;
        let viewport = view.viewport;
        Self {
            relative_to_clip: projection.to_cols_array_2d(),
            clip_to_relative: projection.inverse().to_cols_array_2d(),
            viewport: [
                viewport.physical_x,
                viewport.physical_y,
                viewport.physical_width,
                viewport.physical_height,
            ],
            forward: view.forward.extend(0.0).to_array(),
            eye: (view.eye.truncate() - view.raster_origin())
                .extend(view.eye.w)
                .to_array(),
        }
    }
}

pub(super) fn viewport_extent(view: &ExtractedView) -> Option<Extent2d> {
    let viewport = view.viewport;
    Extent2d::new(
        viewport.physical_x.checked_add(viewport.physical_width)?,
        viewport.physical_y.checked_add(viewport.physical_height)?,
    )
}
pub(super) fn dispatch_extent(view: &ExtractedView) -> Option<Extent2d> {
    Extent2d::new(view.viewport.physical_width, view.viewport.physical_height)
}
