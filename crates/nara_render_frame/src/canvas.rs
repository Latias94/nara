use nara_core::Color;
#[cfg(feature = "runtime")]
use nara_ecs::{Resource, bevy_ecs::error::BevyError};

use crate::{DisplayMapping2d, Extent2d};
#[cfg(feature = "runtime")]
use crate::{DisplayRect, DisplayScale};

/// Optional fixed raster extent for the world, independent of the native window and runtime UI.
///
/// By default the finished world uses nearest sampling and integer physical scaling when it fits. Smaller
/// windows downscale the complete image fractionally. Simulation and camera coordinates remain
/// fractional. With `runtime`, insert this resource directly or supply it to `nara_render_frame::plugin`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "runtime", derive(Resource))]
pub struct WorldCanvas {
    automatic: bool,
    extent: Extent2d,
    bar_color: Color,
    scale: DisplayScale,
    sampling: crate::DisplaySampling,
}

impl WorldCanvas {
    pub fn from_pixel_art(preset: crate::PixelArtPreset2d) -> Option<Self> {
        let v = preset.virtual_resolution;
        Some(Self {
            scale: preset.display_scale(),
            sampling: preset.display_sampling(),
            ..Self::new(v.x, v.y)?
        })
    }
    pub const fn scale(self) -> DisplayScale {
        self.scale
    }
    pub const fn sampling(self) -> crate::DisplaySampling {
        self.sampling
    }

    #[must_use]
    pub const fn new(width: u32, height: u32) -> Option<Self> {
        match Extent2d::new(width, height) {
            Some(extent) => Some(Self {
                automatic: false,
                extent,
                bar_color: Color::BLACK,
                scale: DisplayScale::IntegerFit,
                sampling: crate::DisplaySampling::Nearest,
            }),
            None => None,
        }
    }

    /// Selects the window clear behind the fitted world. Every channel must be finite.
    #[must_use]
    pub fn with_bar_color(mut self, color: Color) -> Option<Self> {
        if ![color.r, color.g, color.b, color.a]
            .into_iter()
            .all(f32::is_finite)
        {
            return None;
        }
        self.bar_color = color;
        Some(self)
    }

    #[must_use]
    pub const fn extent(self) -> Extent2d {
        self.extent
    }

    #[must_use]
    pub const fn bar_color(self) -> Color {
        self.bar_color
    }
}

/// Validated world-to-window composition facts captured with one immutable frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldCanvasFrame {
    canvas: WorldCanvas,
    mapping: DisplayMapping2d,
}

impl WorldCanvasFrame {
    #[cfg(feature = "runtime")]
    pub fn new(canvas: WorldCanvas, resolution: nara_window::WindowResolution) -> Option<Self> {
        let pixels_per_point = resolution.scale_factor as f32;
        let mapping = DisplayMapping2d::fit_physical(
            canvas.extent,
            DisplayRect {
                min: [0.0, 0.0],
                max: [
                    resolution.physical_width as f32 / pixels_per_point,
                    resolution.physical_height as f32 / pixels_per_point,
                ],
            },
            pixels_per_point,
            canvas.scale,
            Some([resolution.physical_width, resolution.physical_height]),
        )?;
        Some(Self { canvas, mapping })
    }

    #[must_use]
    pub const fn extent(self) -> Extent2d {
        self.canvas.extent
    }

    /// Mapping in native-window logical points, with the captured physical pixels per point.
    #[must_use]
    pub const fn mapping(self) -> DisplayMapping2d {
        self.mapping
    }

    #[must_use]
    pub const fn bar_color(self) -> Color {
        self.canvas.bar_color
    }

    #[cfg(feature = "runtime")]
    pub const fn canvas(self) -> WorldCanvas {
        self.canvas
    }
}

#[cfg(test)]
#[path = "../tests/unit/canvas.rs"]
mod tests;

#[derive(thiserror::Error, Debug)]
#[error("camera {0:?} requests a pixel canvas incompatible with its target")]
struct CanvasConflict(nara_ecs::Entity);
/// Window raster resolved for this extraction, before presentation commits it.
#[derive(Resource, Default)]
pub struct CanvasCandidate {
    canvas: Option<WorldCanvas>,
    failed: bool,
}

impl CanvasCandidate {
    /// A successful extraction without a fixed canvas uses the physical window extent.
    pub fn canvas(&self) -> Option<WorldCanvas> {
        self.canvas
    }

    /// Failed preparation or resolution invalidates all producers for this extraction.
    pub fn failed(&self) -> bool {
        self.failed
    }
}

pub(crate) fn publish_canvas(world: &mut nara_ecs::World, canvas: Option<WorldCanvas>) {
    let current = world.get_resource::<WorldCanvas>().copied();
    if current == canvas || current.is_some_and(|c| !c.automatic) {
        return;
    }
    match canvas {
        Some(candidate) if candidate.automatic => {
            world.insert_resource(candidate);
        }
        None => {
            world.remove_resource::<WorldCanvas>();
        }
        _ => {}
    }
}

pub(crate) fn resolve_canvas(
    inputs: Option<nara_ecs::Res<crate::view_values::CameraCanvasInputs>>,
    canvas: Option<nara_ecs::Res<WorldCanvas>>,
    primary_window: Option<nara_ecs::Res<nara_window::PrimaryWindowId>>,
    windows: nara_ecs::Query<&nara_window::Window>,
    images: nara_ecs::Res<crate::RenderImageTargets>,
    mut status: nara_ecs::ResMut<CanvasCandidate>,
    mut extents: nara_ecs::ResMut<crate::view_values::ResolvedViewExtents>,
) -> Result<(), BevyError> {
    let current = canvas.as_deref().copied();
    let mut target = current.filter(|c| !c.automatic);
    status.canvas = None;
    status.failed = true;
    extents.primary_window = primary_window.as_deref().map(|resource| resource.0);
    extents.window_extents.clear();
    for window in &windows {
        let extent = (!window.resolution.is_zero_sized()).then_some(Extent2d {
            width: window.resolution.physical_width,
            height: window.resolution.physical_height,
        });
        extents.window_extents.entry(window.id).or_insert(extent);
    }
    extents.image_extents.clear();
    extents.image_extents.extend(images.extents());
    extents.canvas_extent = None;
    extents.canvas_failed = true;
    if inputs.as_deref().is_some_and(|input| input.failed) {
        // Preparation reported a typed error. Neither canvas nor views may advance.
        return Ok(());
    }
    for &(entity, destination, preset) in inputs.iter().flat_map(|v| &v.declarations) {
        let mut wanted = WorldCanvas::from_pixel_art(preset)
            .ok_or_else(|| BevyError::error(CanvasConflict(entity)))?;
        if let crate::RenderTarget::Image(handle) = destination {
            if images
                .get(handle)
                .is_none_or(|image| image.extent() != wanted.extent)
            {
                return Err(BevyError::error(CanvasConflict(entity)));
            }
        } else if let Some(active) = target {
            if active.extent != wanted.extent
                || active.scale != wanted.scale
                || active.sampling != wanted.sampling
            {
                return Err(BevyError::error(CanvasConflict(entity)));
            }
        } else {
            wanted.automatic = true;
            target = Some(wanted);
        }
    }
    status.canvas = target;
    status.failed = false;
    extents.canvas_extent = target.map(WorldCanvas::extent);
    extents.canvas_failed = false;
    Ok(())
}
