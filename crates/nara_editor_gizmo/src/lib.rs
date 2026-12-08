//! World-space editor overlays for a Nara render target.

mod geometry;
pub mod overlay3d;
mod pipeline;
pub(crate) mod shader;

pub use overlay3d::{
    BoneOverlay3d, ColliderOverlay3d, DepthMode3d, EditorOverlay3dPass, GizmoHighlight3d,
    GizmoShape3d, GizmoVisual3d, LightOverlay3d, NavMeshOverlay3d, OverlayFrame3d, OverlayGrid3d,
    OverlayPrimitive3d, OverlayState3d, camera_frustum_3d_primitives, collider_3d_primitives,
    gizmo_3d_primitives, light_3d_primitives, navmesh_3d_primitives, skeleton_3d_primitives,
};

#[cfg(all(test, not(target_family = "wasm")))]
mod native_tests;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use nara_core::{Color, Vec2};
use nara_render_core::{
    RenderViewId,
    gpu::{RenderPass, RenderPassContext, RenderPassRegistry, WgpuRenderError},
    graph::{GraphError, PassId},
};

use geometry::{Instance, ProjectedView};

/// A stroke in linear sRGB with straight alpha and a width in final target pixels.
/// Finite color channels are clamped to the unit interval. Empty strokes are skipped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayStroke {
    pub color: Color,
    pub width_px: f32,
}

impl OverlayStroke {
    #[must_use]
    pub const fn new(color: Color, width_px: f32) -> Self {
        Self { color, width_px }
    }
}

/// An outline in world coordinates. Draw order follows the frame's primitive order.
/// Use segments, quadrilaterals and circles for selection, collider, and Gizmo geometry.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OverlayPrimitive {
    /// A round-capped segment. Coincident endpoints make a round marker.
    Line {
        from: Vec2,
        to: Vec2,
        stroke: OverlayStroke,
    },
    /// Four perimeter corners in order. The first and last corners are connected.
    Rect {
        corners: [Vec2; 4],
        stroke: OverlayStroke,
    },
    Circle {
        center: Vec2,
        radius: f32,
        stroke: OverlayStroke,
    },
}

impl OverlayPrimitive {
    /// Builds an axis-aligned rectangle in world space.
    #[must_use]
    pub fn rectangle(min: Vec2, max: Vec2, stroke: OverlayStroke) -> Self {
        Self::Rect {
            corners: [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)],
            stroke,
        }
    }
}

/// A world-aligned grid anchored at `origin`. The visible spacing doubles as needed at low zoom.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayGrid {
    pub origin: Vec2,
    pub spacing: f32,
    pub line: OverlayStroke,
    pub x_axis: OverlayStroke,
    pub y_axis: OverlayStroke,
}

impl Default for OverlayGrid {
    fn default() -> Self {
        Self {
            origin: Vec2::ZERO,
            spacing: 32.0,
            line: OverlayStroke::new(Color::rgba(0.030, 0.038, 0.053, 0.85), 1.0),
            x_axis: OverlayStroke::new(Color::rgba(0.807, 0.309, 0.309, 0.5), 1.0),
            y_axis: OverlayStroke::new(Color::rgba(0.361, 0.631, 0.332, 0.5), 1.0),
        }
    }
}

/// Overlay content for one view. The grid is drawn first, followed by `primitives` in order.
/// An empty frame clears the overlay on the next render.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayFrame {
    /// `None` uses the last extracted view. An explicit ID absent from the packet draws nothing.
    pub view: Option<RenderViewId>,
    pub grid: Option<OverlayGrid>,
    pub primitives: Vec<OverlayPrimitive>,
}

/// A cloneable producer handle. Each render observes one whole published snapshot.
/// The caller schedules a render after publishing changes.
#[derive(Clone, Default)]
pub struct OverlayState(Arc<Mutex<Arc<OverlayFrame>>>);

impl OverlayState {
    pub fn update(&self, frame: OverlayFrame) {
        let frame = Arc::new(frame);
        let previous = std::mem::replace(
            &mut *self.0.lock().unwrap_or_else(PoisonError::into_inner),
            frame,
        );
        drop(previous);
    }

    fn snapshot(&self) -> Arc<OverlayFrame> {
        Arc::clone(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// Blends world-space overlay geometry over the renderer's final blendable color attachment.
/// Register it on the render host's [`RenderPassRegistry`].
pub struct EditorOverlayPass {
    state: OverlayState,
    instances: Vec<Instance>,
    geometry: Option<PreparedGeometry>,
    device: Option<wgpu::Device>,
    pipelines: HashMap<wgpu::TextureFormat, wgpu::RenderPipeline>,
}

struct PreparedGeometry {
    frame: Arc<OverlayFrame>,
    projection: ProjectedView,
    resident: Option<wgpu::Buffer>,
}

impl EditorOverlayPass {
    const ID: PassId = PassId("nara.editor.gizmo");

    pub fn register(self, passes: &mut RenderPassRegistry) -> Result<(), GraphError> {
        passes.register_overlay(Self::ID, self)
    }

    /// Creates a pass and its frame publisher.
    #[must_use]
    pub fn new() -> (Self, OverlayState) {
        let state = OverlayState::default();
        (Self::with_state(state.clone()), state)
    }

    /// Attaches a new pass to an existing publisher, for example when replacing a renderer.
    #[must_use]
    pub fn with_state(state: OverlayState) -> Self {
        Self {
            state,
            instances: Vec::new(),
            geometry: None,
            device: None,
            pipelines: HashMap::new(),
        }
    }
}

impl RenderPass for EditorOverlayPass {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let frame = self.state.snapshot();
        if frame.grid.is_none() && frame.primitives.is_empty() {
            self.geometry = None;
            return Ok(());
        }
        let packet = context.frame;
        let view = match frame.view {
            Some(id) => packet.views().iter().find(|view| view.id == id),
            None => packet.views().last(),
        };
        let Some(view) = view else {
            return Ok(());
        };
        let Some(projection) =
            ProjectedView::new(view, packet.world_canvas(), context.target.extent)
        else {
            return Ok(());
        };
        if self.device.as_ref() != Some(context.device) {
            self.clear_caches();
            self.device = Some(context.device.clone());
        }
        let [x, y, width, height] = projection.scissor;
        let existing = self
            .geometry
            .as_mut()
            .filter(|geometry| geometry.projection == projection && geometry.frame == frame);
        let buffer = if let Some(geometry) = existing {
            // Promote repeated geometry once. Moving overlays keep using the frame ring.
            geometry
                .resident
                .get_or_insert_with(|| {
                    let bytes = bytemuck::cast_slice(&self.instances);
                    let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("nara_editor_overlay_resident"),
                        size: bytes.len() as u64,
                        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    context.write_buffer(&buffer, 0, bytes);
                    buffer
                })
                .clone()
        } else {
            self.geometry = None;
            projection.collect(&frame, &mut self.instances);
            if self.instances.is_empty() {
                return Ok(());
            }
            let buffer = context.upload_buffer(
                "nara_editor_overlay_instances",
                wgpu::BufferUsages::VERTEX,
                bytemuck::cast_slice(&self.instances),
            )?;
            self.geometry = Some(PreparedGeometry {
                frame,
                projection,
                resident: None,
            });
            buffer
        };
        let instance_count = u32::try_from(self.instances.len())
            .map_err(|_| WgpuRenderError::Capacity("editor overlay instances"))?;
        let pipeline = self
            .pipelines
            .entry(context.target.format)
            .or_insert_with(|| pipeline::create(context.device, context.target.format));
        let mut pass = context.begin_color_pass("nara_editor_overlay", wgpu::LoadOp::Load);
        pass.set_scissor_rect(x, y, width, height);
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, buffer.slice(..));
        pass.draw(0..4, 0..instance_count);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.geometry = None;
        self.pipelines.clear();
        self.device = None;
    }
}
