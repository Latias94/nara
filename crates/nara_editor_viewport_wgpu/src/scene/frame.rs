use super::*;
use nara_render_core::gpu::RenderInput;
use nara_render_core::{
    ExtractedViews, RenderImagePacket, ViewMapping2d, build_image_render_frame_packet,
};

impl PreviewScene {
    pub fn render_input_3d(
        &mut self,
        camera: ViewportCamera3D,
        extent: Extent2d,
        shading: CameraShading3d,
        selection: &[EntityUuid],
    ) -> Result<RenderInput, PreviewError> {
        self.runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    self.shaded.prepare_view(
                        world,
                        camera,
                        extent,
                        shading,
                        selection,
                        &self.entities,
                    )?;
                    world
                        .entity_mut(self.camera)
                        .get_mut::<Camera>()
                        .ok_or(PreviewError::MissingCamera)?
                        .enabled = false;
                    Ok::<(), PreviewError>(())
                })
            })?
            .output?;
        self.projection = None;
        self.drive_preview(Duration::ZERO)?;
        self.refresh_parity_3d();
        self.capture(extent)
    }

    pub fn render_input(
        &mut self,
        camera: ViewportCamera2D,
        extent: Extent2d,
    ) -> Result<RenderInput, PreviewError> {
        if self.projection != Some((camera, extent)) {
            let (transform, viewport, viewport_height) = camera_geometry(camera, extent)?;
            self.runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        world
                            .entity_mut(self.shaded.camera)
                            .get_mut::<Camera>()
                            .ok_or(PreviewError::MissingCamera)?
                            .enabled = false;
                        let mut entity = world
                            .get_entity_mut(self.camera)
                            .map_err(|_| PreviewError::MissingCamera)?;
                        let mut camera = entity
                            .get_mut::<Camera>()
                            .ok_or(PreviewError::MissingCamera)?;
                        camera.enabled = true;
                        camera.viewport = Some(viewport);
                        let CameraProjection::Orthographic { height, .. } = &mut camera.projection
                        else {
                            return Err(PreviewError::InvalidCamera);
                        };
                        *height = viewport_height;
                        entity.insert(transform);
                        Ok::<(), PreviewError>(())
                    })
                })?
                .output?;
            self.drive_preview(Duration::ZERO)?;
            self.projection = Some((camera, extent));
        }
        self.capture(extent)
    }

    fn capture(&self, extent: Extent2d) -> Result<RenderInput, PreviewError> {
        let world = self.runtime.world();
        let packet = build_image_render_frame_packet(
            self.runtime.generation().into(),
            world.resource::<RealTime>().frame,
            world.resource::<ExtractedViews>(),
            RenderImagePacket::new(self.target, extent)?,
        )?
        .ok_or(PreviewError::MissingCamera)?;
        Ok(RenderInput::capture(world, packet))
    }
}

fn camera_geometry(
    camera: ViewportCamera2D,
    extent: Extent2d,
) -> Result<(Transform, ViewportRect, f32), PreviewError> {
    let viewport = ViewportRect::from_extent(extent).ok_or(PreviewError::InvalidExtent)?;
    let logical = camera.panel_size().as_vec2().as_dvec2();
    let aspect_adjustment =
        (logical.x * f64::from(extent.height)) / (logical.y * f64::from(extent.width));
    let viewport_height = (logical.y / f64::from(camera.zoom())) as f32;
    let transform = Transform {
        translation: camera.center().0.extend(0.0),
        scale: Vec3::new(aspect_adjustment as f32, 1.0, 1.0),
        ..Transform::IDENTITY
    };
    let affine = projected_affine(&GlobalTransform::from_transform(transform))
        .ok_or(PreviewError::InvalidCamera)?;
    ViewMapping2d::orthographic(affine.into(), viewport_height, viewport)
        .ok_or(PreviewError::InvalidCamera)?;
    Ok((transform, viewport, viewport_height))
}
