//! World-space editor overlays for a Nara render target.

mod geometry;
pub mod overlay2d;
pub mod overlay3d;
mod pipeline;
pub(crate) mod shader;

pub use overlay2d::{Skeleton2dOverlayConfig, Skeleton2dOverlayVertex, emit_skeleton2d_overlay};
pub use overlay3d::{
    BoneOverlay3d, CharacterClearanceOverlay3d, ClearanceBlockKind3d, ColliderOverlay3d,
    DepthMode3d, DoorwayCalloutOverlay3d, EditorOverlay3dPass, GizmoVisual3d, JointOverlay3d,
    LightOverlay3d, NavMeshOverlay3d, OrientationTriadLayout, OverlayFrame3d, OverlayGrid3d,
    OverlayPrimitive3d, OverlayState3d, camera_frustum_3d_primitives,
    character_clearance_3d_primitives, collider_3d_primitives, doorway_callout_3d_primitives,
    gizmo_3d_primitives, joint_3d_primitives, light_3d_primitives, navmesh_3d_primitives,
    orientation_triad_layout, skeleton_3d_primitives,
};

#[cfg(all(test, not(target_family = "wasm")))]
mod native_tests;

use std::sync::{Arc, Mutex, PoisonError};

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
    /// `None` uses the last extracted 2D view. An explicit ID absent from the packet draws nothing.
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
    snapshot: Arc<OverlayFrame>,
    instances: Vec<Instance>,
    geometry: Option<PreparedGeometry>,
    pipelines: Option<pipeline::PipelineCache<wgpu::TextureFormat>>,
}

struct PreparedGeometry {
    frame: Arc<OverlayFrame>,
    projection: ProjectedView,
    resident: Option<wgpu::Buffer>,
}

impl EditorOverlayPass {
    pub const ID: PassId = PassId("nara.editor.gizmo");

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
            snapshot: state.snapshot(),
            state,
            instances: Vec::new(),
            geometry: None,
            pipelines: None,
        }
    }
}

impl RenderPass for EditorOverlayPass {
    fn begin_frame(&mut self) {
        self.snapshot = self.state.snapshot();
        if self.snapshot.grid.is_none() && self.snapshot.primitives.is_empty() {
            self.geometry = None;
            self.instances.clear();
        }
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if self
            .pipelines
            .as_ref()
            .is_some_and(|cache| cache.device != *context.device)
        {
            self.clear_caches();
        }
        let frame = Arc::clone(&self.snapshot);
        if frame.grid.is_none() && frame.primitives.is_empty() {
            self.geometry = None;
            return Ok(());
        }
        let packet = context.frame;
        let view = match frame.view {
            Some(id) => packet.views().iter().find(|view| view.id == id),
            None => packet
                .views()
                .iter()
                .rfind(|v| v.dimension() == nara_render_core::ViewDimension::TwoD),
        };
        let Some(view) = view else {
            return Ok(());
        };
        let Some(projection) =
            ProjectedView::new(view, packet.world_canvas(), context.target.extent)
        else {
            return Ok(());
        };

        let [x, y, width, height] = projection.scissor;
        let repeated = self
            .geometry
            .as_ref()
            .is_some_and(|geometry| geometry.projection == projection && geometry.frame == frame);
        if !repeated {
            projection.collect(&frame, &mut self.instances);
            self.geometry = (!self.instances.is_empty()).then_some(PreparedGeometry {
                frame,
                projection,
                resident: None,
            });
        }
        let Some(geometry) = &mut self.geometry else {
            return Ok(());
        };
        let instance_count = u32::try_from(self.instances.len())
            .map_err(|_| WgpuRenderError::Capacity("editor overlay instances"))?;
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| pipeline::cache(context.device));
        let buffer = upload(
            context,
            "nara_editor_overlay_instances",
            bytemuck::cast_slice(&self.instances),
            repeated,
            &mut geometry.resident,
        )?;
        let pipeline = pipelines.variant(
            context.target.format,
            context.pipeline_cache(),
            pipeline::create,
        );
        context.insert_debug_marker("editor.gizmo.overlay");
        let mut pass = context.begin_color_pass("nara_editor_overlay", wgpu::LoadOp::Load);
        pass.set_scissor_rect(x, y, width, height);
        pass.set_pipeline(pipeline);
        pass.set_vertex_buffer(0, buffer.slice(..));
        pass.draw(0..4, 0..instance_count);
        drop(pass);
        context.record_draw_calls(1);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.geometry = None;
        self.instances.clear();
        self.pipelines = None;
    }
}

const MAX_POOLED_UPLOAD: usize = 32 * 1024 * 1024;

/// Changing geometry uses the frame ring. Promote a repeat or an oversized upload to
/// a dedicated immutable buffer. The caller invalidates it with the projection and frame.
fn upload(
    context: &mut RenderPassContext<'_>,
    label: &'static str,
    bytes: &[u8],
    repeated: bool,
    resident: &mut Option<wgpu::Buffer>,
) -> Result<wgpu::Buffer, WgpuRenderError> {
    if let Some(buffer) = resident {
        return Ok(buffer.clone());
    }
    if !repeated && bytes.len() <= MAX_POOLED_UPLOAD {
        return context.upload_buffer(label, wgpu::BufferUsages::VERTEX, bytes);
    }
    let size = bytes.len() as u64;
    if size > context.device.limits().max_buffer_size {
        return Err(WgpuRenderError::Capacity("editor overlay buffer"));
    }
    let buffer = context.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    context.write_buffer(&buffer, 0, bytes);
    *resident = Some(buffer.clone());
    Ok(buffer)
}
