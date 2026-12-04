//! World-space geometry and rendering for 3D editor overlays.

pub mod debug;
mod geometry;
mod gizmo;
mod pipeline;

#[cfg(all(test, not(target_family = "wasm")))]
mod native_tests;

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

use nara_core::{Color, Mat4, Quat, Vec3};
use nara_render_core::{
    RenderViewId, ViewDimension, ViewportRect,
    gpu::{RenderPass, RenderPassContext, RenderPassRegistry, WgpuRenderError},
    graph::{GraphError, PassId},
};

use crate::OverlayStroke;

pub use debug::{
    BoneOverlay3d, ColliderOverlay3d, LightOverlay3d, NavMeshOverlay3d,
    camera_frustum_3d_primitives, collider_3d_primitives, light_3d_primitives,
    navmesh_3d_primitives, skeleton_3d_primitives,
};
use geometry::Vertex;
pub use gizmo::{GizmoHighlight3d, GizmoShape3d, GizmoVisual3d, gizmo_3d_primitives};
use pipeline::{PipelineCache, Stage};

/// Visibility of an overlay primitive against the current view's read-only reverse-Z depth.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum DepthMode3d {
    #[default]
    DepthTested,
    DepthDimmed {
        /// Multiplier on straight alpha in occluded regions, clamped to `0..=1`.
        occluded_alpha_scale: f32,
    },
    AlwaysOnTop,
}

/// A grid on world `Y = 0`, with lines anchored to the world origin.
/// Fade distances are measured on the ground from the perspective camera's projected position,
/// or from the orthographic center ray's forward ground hit when available. The orthographic
/// fallback is the center of the near plane. Grid spacing must be at least `1e-5` world units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OverlayGrid3d {
    pub minor_spacing: f32,
    pub major_spacing: f32,
    pub fade_start: f32,
    pub fade_end: f32,
    pub minor: OverlayStroke,
    pub major: OverlayStroke,
    pub x_axis: OverlayStroke,
    pub z_axis: OverlayStroke,
}

impl Default for OverlayGrid3d {
    fn default() -> Self {
        Self {
            minor_spacing: 1.0,
            major_spacing: 10.0,
            fade_start: 32.0,
            fade_end: 96.0,
            minor: OverlayStroke::new(Color::rgba(0.28, 0.32, 0.38, 0.28), 1.0),
            major: OverlayStroke::new(Color::rgba(0.36, 0.42, 0.50, 0.5), 1.0),
            x_axis: OverlayStroke::new(Color::rgba(0.85, 0.10, 0.10, 0.75), 1.5),
            z_axis: OverlayStroke::new(Color::rgba(0.12, 0.32, 0.92, 0.75), 1.5),
        }
    }
}

/// World-space overlay geometry. Stroke widths are measured in physical pixels of the view raster.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OverlayPrimitive3d {
    Line {
        from: Vec3,
        to: Vec3,
        stroke: OverlayStroke,
        depth: DepthMode3d,
    },
    Triangle {
        corners: [Vec3; 3],
        color: Color,
        depth: DepthMode3d,
    },
    /// Four coplanar perimeter corners in winding order.
    Quad {
        corners: [Vec3; 4],
        color: Color,
        depth: DepthMode3d,
    },
    Arrow {
        origin: Vec3,
        direction: Vec3,
        length: f32,
        head_length: f32,
        head_radius: f32,
        shaft_width_px: f32,
        color: Color,
        depth: DepthMode3d,
    },
    Ring {
        center: Vec3,
        normal: Vec3,
        radius: f32,
        stroke: OverlayStroke,
        depth: DepthMode3d,
    },
    BoxWire {
        min: Vec3,
        max: Vec3,
        transform: Mat4,
        stroke: OverlayStroke,
        depth: DepthMode3d,
    },
    Cube {
        center: Vec3,
        half_extent: f32,
        rotation: Quat,
        color: Color,
        depth: DepthMode3d,
    },
}

impl OverlayPrimitive3d {
    fn depth(self) -> DepthMode3d {
        match self {
            Self::Line { depth, .. }
            | Self::Triangle { depth, .. }
            | Self::Quad { depth, .. }
            | Self::Arrow { depth, .. }
            | Self::Ring { depth, .. }
            | Self::BoxWire { depth, .. }
            | Self::Cube { depth, .. } => depth,
        }
    }
}

/// Overlay content for one 3D view. The grid draws first, followed by depth-tested, dimmed, and
/// on-top primitives. Within each depth mode, primitives draw in frame order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OverlayFrame3d {
    /// `None` selects the last 3D view of each target. An absent explicit ID draws nothing.
    pub view: Option<RenderViewId>,
    pub grid: Option<OverlayGrid3d>,
    pub primitives: Vec<OverlayPrimitive3d>,
}

#[derive(Clone, Default)]
struct OverlaySnapshot3d {
    frame: Arc<OverlayFrame3d>,
    spatial_diffs: Arc<SpatialDiffs>,
}

impl OverlaySnapshot3d {
    fn spatial_diffs_for(&self, view: RenderViewId) -> &[OverlayPrimitive3d] {
        self.spatial_diffs
            .views
            .get(&view)
            .map_or(&[], Vec::as_slice)
    }
}

#[derive(Default)]
struct SpatialDiffs {
    generation: u64,
    views: HashMap<RenderViewId, Vec<OverlayPrimitive3d>>,
}

#[derive(Default)]
struct OverlayPublisher {
    current: Mutex<OverlaySnapshot3d>,
    recyclable: Mutex<Arc<SpatialDiffs>>,
}

/// Publisher for immutable 3D overlay snapshots. The caller schedules a render after updating.
#[derive(Clone, Default)]
pub struct OverlayState3d(Arc<OverlayPublisher>);

impl OverlayState3d {
    /// Replaces the regular overlay frame without changing the spatial diff packets.
    pub fn update(&self, frame: OverlayFrame3d) {
        let previous = std::mem::replace(
            &mut self
                .0
                .current
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .frame,
            Arc::new(frame),
        );
        drop(previous);
    }

    /// Atomically replaces all spatial diff lines without changing the regular overlay frame.
    /// Packets for the same exact view append in input order. An empty input clears all diffs.
    /// Lines use two physical pixels and a quarter of their original alpha when occluded.
    pub fn update_spatial_diffs(
        &self,
        packets: impl IntoIterator<Item = (RenderViewId, Vec<(Vec3, Vec3, Color)>)>,
    ) {
        let mut recyclable = self
            .0
            .recyclable
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut packets = packets
            .into_iter()
            .filter(|(_, lines)| !lines.is_empty())
            .peekable();
        if packets.peek().is_none() && self.snapshot().spatial_diffs.views.is_empty() {
            return;
        }
        if Arc::get_mut(&mut recyclable).is_none() {
            *recyclable = Arc::default();
        }
        let staged = Arc::get_mut(&mut recyclable).expect("exclusive staging buffer");
        for primitives in staged.views.values_mut() {
            primitives.clear();
        }
        for (view, lines) in packets {
            let primitives = staged.views.entry(view).or_default();
            primitives.extend(lines.into_iter().map(|(from, to, color)| {
                OverlayPrimitive3d::Line {
                    from,
                    to,
                    stroke: OverlayStroke::new(color, 2.0),
                    depth: DepthMode3d::DepthDimmed {
                        occluded_alpha_scale: 0.25,
                    },
                }
            }));
        }
        staged.views.retain(|_, primitives| !primitives.is_empty());
        let current = self.snapshot();
        if staged.views != current.spatial_diffs.views {
            staged.generation = current.spatial_diffs.generation.wrapping_add(1);
            let mut current = self
                .0
                .current
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            std::mem::swap(&mut current.spatial_diffs, &mut recyclable);
        }
    }

    fn snapshot(&self) -> OverlaySnapshot3d {
        self.0
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Draws editor geometry over a 3D view before the scene is composited.
/// A custom view without a depth attachment draws all its primitives unoccluded.
pub struct EditorOverlay3dPass {
    state: OverlayState3d,
    snapshot: OverlaySnapshot3d,
    vertices: Vec<Vertex>,
    pipelines: Option<PipelineCache>,
    retained_diffs: HashMap<RenderViewId, RetainedDiff>,
}

const MAX_POOLED_UPLOAD: usize = 32 * 1024 * 1024;

struct RetainedDiff {
    world_to_clip: Mat4,
    viewport: ViewportRect,
    buffer: wgpu::Buffer,
    count: u32,
}

fn spatial_upload(
    context: &mut RenderPassContext<'_>,
    retained: &mut HashMap<RenderViewId, RetainedDiff>,
    view: RenderViewId,
    diffs: &[OverlayPrimitive3d],
    world_to_clip: Mat4,
    viewport: ViewportRect,
    vertices: &mut Vec<Vertex>,
) -> Result<Option<(wgpu::Buffer, u32)>, WgpuRenderError> {
    if diffs.is_empty() {
        return Ok(None);
    }
    if let Some(cached) = retained.get(&view)
        && cached.world_to_clip == world_to_clip
        && cached.viewport == viewport
    {
        return Ok(Some((cached.buffer.clone(), cached.count)));
    }
    geometry::collect(diffs.iter(), world_to_clip, viewport, vertices);
    let count = u32::try_from(vertices.len())
        .map_err(|_| WgpuRenderError::Capacity("editor spatial diff vertices"))?;
    if count == 0 {
        retained.remove(&view);
        return Ok(None);
    }
    let bytes = bytemuck::cast_slice(vertices);
    let label = "nara_editor_spatial_diff_vertices";
    if bytes.len() <= MAX_POOLED_UPLOAD {
        retained.remove(&view);
        return Ok(Some((
            context.upload_buffer(label, wgpu::BufferUsages::VERTEX, bytes)?,
            count,
        )));
    }
    let size = bytes.len() as u64;
    if size > context.device.limits().max_buffer_size {
        return Err(WgpuRenderError::Capacity("editor spatial diff buffer"));
    }
    let buffer = context.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    context.write_buffer(&buffer, 0, bytes);
    retained.insert(
        view,
        RetainedDiff {
            world_to_clip,
            viewport,
            buffer: buffer.clone(),
            count,
        },
    );
    Ok(Some((buffer, count)))
}

impl EditorOverlay3dPass {
    pub const ID: PassId = PassId("nara.editor.gizmo3d");

    pub fn register(self, passes: &mut RenderPassRegistry) -> Result<(), GraphError> {
        passes.register_view_overlay(ViewDimension::ThreeD, Self::ID, self)
    }

    /// Creates a pass and its frame publisher.
    #[must_use]
    pub fn new() -> (Self, OverlayState3d) {
        let state = OverlayState3d::default();
        (Self::with_state(state.clone()), state)
    }

    /// Attaches a new pass to an existing publisher.
    #[must_use]
    pub fn with_state(state: OverlayState3d) -> Self {
        Self {
            snapshot: state.snapshot(),
            state,
            vertices: Vec::new(),
            pipelines: None,
            retained_diffs: HashMap::new(),
        }
    }
}

impl RenderPass for EditorOverlay3dPass {
    fn begin_frame(&mut self) {
        let snapshot = self.state.snapshot();
        if snapshot.spatial_diffs.generation != self.snapshot.spatial_diffs.generation {
            self.retained_diffs.retain(|&view, _| {
                snapshot.spatial_diffs_for(view) == self.snapshot.spatial_diffs_for(view)
            });
        }
        self.snapshot = snapshot;
    }

    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let Some(view) = context.active_view().copied() else {
            return Ok(());
        };
        let Some(mapping) = view.mapping_3d() else {
            return Ok(());
        };
        let diffs = self.snapshot.spatial_diffs_for(view.id);
        let frame = &self.snapshot.frame;
        let draws_frame = (frame.grid.is_some() || !frame.primitives.is_empty())
            && frame.view.or_else(|| {
                context
                    .frame
                    .views()
                    .iter()
                    .rfind(|view| view.dimension() == ViewDimension::ThreeD)
                    .map(|view| view.id)
            }) == Some(view.id);
        if !draws_frame && diffs.is_empty() {
            return Ok(());
        }

        let viewport = view.viewport;
        let extent = context.target.extent;
        if viewport.extent().is_empty()
            || viewport.physical_width > extent.width.saturating_sub(viewport.physical_x)
            || viewport.physical_height > extent.height.saturating_sub(viewport.physical_y)
        {
            return Err(WgpuRenderError::InvalidTarget("editor overlay viewport"));
        }
        let depth = context.view_depth();
        if depth.is_some_and(|depth| {
            depth.extent != extent
                || depth.view.texture().sample_count() != 1
                || !depth
                    .view
                    .texture()
                    .usage()
                    .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
                || !depth.format.has_depth_aspect()
        }) {
            return Err(WgpuRenderError::InvalidTarget("editor overlay view depth"));
        }
        let depth = depth.map(|depth| depth.format);
        let color = context.target.format;

        let (grid, primitives) = if draws_frame {
            (frame.grid, frame.primitives.as_slice())
        } else {
            (None, &[][..])
        };
        let grid = grid.and_then(|grid| geometry::grid_vertices(mapping, viewport, grid));
        if self
            .pipelines
            .as_ref()
            .is_some_and(|cache| cache.device != *context.device)
        {
            self.pipelines = None;
            self.retained_diffs.clear();
        }
        let world_to_clip = mapping.world_to_clip_matrix();
        let [tested, dimmed, on_top] = geometry::collect(
            primitives.iter(),
            world_to_clip,
            viewport,
            &mut self.vertices,
        );
        let count = u32::try_from(self.vertices.len())
            .map_err(|_| WgpuRenderError::Capacity("editor overlay 3D vertices"))?;
        if grid.is_none() && count == 0 && diffs.is_empty() {
            return Ok(());
        }
        let grid = grid
            .map(|vertices| {
                context.upload_buffer(
                    "nara_editor_grid_3d",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&vertices),
                )
            })
            .transpose()?;
        let vertices = (count != 0)
            .then(|| {
                context.upload_buffer(
                    "nara_editor_overlay_3d_vertices",
                    wgpu::BufferUsages::VERTEX,
                    bytemuck::cast_slice(&self.vertices),
                )
            })
            .transpose()?;
        let spatial = spatial_upload(
            context,
            &mut self.retained_diffs,
            view.id,
            diffs,
            world_to_clip,
            viewport,
            &mut self.vertices,
        )?;
        let pipelines = self
            .pipelines
            .get_or_insert_with(|| PipelineCache::new(context.device));
        let label = "nara.editor.gizmo3d";
        let mut pass = if depth.is_some() {
            context
                .begin_color_pass_with_view_depth(label, wgpu::LoadOp::Load)
                .ok_or(WgpuRenderError::InvalidTarget("editor overlay view depth"))?
        } else {
            context.begin_color_pass(label, wgpu::LoadOp::Load)
        };
        set_viewport(&mut pass, viewport);

        let mut draws = 0;
        if let Some(grid) = grid.as_ref() {
            pass.set_pipeline(pipelines.get(color, depth, Stage::Grid));
            pass.set_vertex_buffer(0, grid.slice(..));
            pass.draw(0..6, 0..1);
            draws += 1;
        }
        let batches = [
            (Stage::Visible, tested),
            (Stage::Occluded, dimmed.clone()),
            (Stage::Visible, dimmed),
            (Stage::OnTop, on_top),
        ];
        for (index, (stage, range)) in batches.into_iter().enumerate() {
            if stage == Stage::Occluded && depth.is_none() {
                continue;
            }
            if let Some(vertices) = vertices.as_ref().filter(|_| !range.is_empty()) {
                pass.set_vertex_buffer(0, vertices.slice(..));
                pass.set_pipeline(pipelines.get(color, depth, stage));
                pass.draw(range.start as u32..range.end as u32, 0..1);
                draws += 1;
            }
            if matches!(index, 1 | 2)
                && let Some((buffer, count)) = &spatial
            {
                pass.set_pipeline(pipelines.get(color, depth, stage));
                pass.set_vertex_buffer(0, buffer.slice(..));
                pass.draw(0..*count, 0..1);
                draws += 1;
            }
        }
        drop(pass);
        context.record_draw_calls(draws);
        Ok(())
    }

    fn clear_caches(&mut self) {
        self.pipelines = None;
        self.retained_diffs.clear();
    }
}

fn set_viewport(pass: &mut wgpu::RenderPass<'_>, viewport: ViewportRect) {
    let ViewportRect {
        physical_x: x,
        physical_y: y,
        physical_width: width,
        physical_height: height,
    } = viewport;
    pass.set_viewport(x as f32, y as f32, width as f32, height as f32, 0.0, 1.0);
    pass.set_scissor_rect(x, y, width, height);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_state_publication_recycles_two_line_buffers_and_skips_empty_frames() {
        let view = RenderViewId::try_acquire().unwrap();
        let (mut pass, state) = EditorOverlay3dPass::new();
        let mut buffers = Vec::new();
        for frame in 0..8 {
            let from = Vec3::new(frame as f32, 0.0, 0.0);
            state.update_spatial_diffs([(view, vec![(from, from + Vec3::X, Color::BLACK); 16])]);
            pass.begin_frame();
            buffers.push(pass.snapshot.spatial_diffs_for(view).as_ptr());
        }
        assert_ne!(buffers[0], buffers[1]);
        assert!(
            buffers
                .iter()
                .enumerate()
                .all(|(index, ptr)| *ptr == buffers[index % 2])
        );
        state.update_spatial_diffs([]);
        pass.begin_frame();
        state.update_spatial_diffs([(view, Vec::new())]);
        assert!(Arc::ptr_eq(
            &pass.snapshot.spatial_diffs,
            &state.snapshot().spatial_diffs
        ));
    }

    #[test]
    fn spatial_diff_updates_replace_all_views_without_changing_the_base_frame() {
        let root = RenderViewId::try_acquire().unwrap();
        let first = root.subview(0);
        let second = root.subview(1);
        let other_root = RenderViewId::try_acquire().unwrap();
        let red = (Vec3::ZERO, Vec3::X, Color::rgb(1.0, 0.0, 0.0));
        let green = (Vec3::ZERO, Vec3::Y, Color::rgb(0.0, 1.0, 0.0));
        let blue = (Vec3::ZERO, Vec3::Z, Color::rgb(0.0, 0.0, 1.0));
        let (mut pass, state) = EditorOverlay3dPass::new();
        state.update_spatial_diffs(
            [
                (first, vec![red]),
                (second, vec![green]),
                (first, vec![blue]),
            ]
            .into_iter()
            .inspect(|_| {
                assert!(state.snapshot().spatial_diffs_for(first).is_empty());
                assert!(state.snapshot().spatial_diffs_for(second).is_empty());
            }),
        );
        let frame = OverlayFrame3d {
            view: Some(second),
            grid: Some(OverlayGrid3d::default()),
            primitives: Vec::new(),
        };
        state.update(frame.clone());
        pass.begin_frame();

        let styled = |(from, to, color)| OverlayPrimitive3d::Line {
            from,
            to,
            stroke: OverlayStroke::new(color, 2.0),
            depth: DepthMode3d::DepthDimmed {
                occluded_alpha_scale: 0.25,
            },
        };
        assert_eq!(*pass.snapshot.frame, frame);
        assert_eq!(
            pass.snapshot.spatial_diffs_for(first),
            [styled(red), styled(blue)]
        );
        assert_eq!(pass.snapshot.spatial_diffs_for(second), [styled(green)]);
        assert!(pass.snapshot.spatial_diffs_for(root).is_empty());
        assert!(
            pass.snapshot
                .spatial_diffs_for(other_root.subview(0))
                .is_empty()
        );

        state.update_spatial_diffs([(first, vec![blue])]);
        assert_eq!(pass.snapshot.spatial_diffs_for(second), [styled(green)]);
        pass.begin_frame();
        assert_eq!(*pass.snapshot.frame, frame);
        assert_eq!(pass.snapshot.spatial_diffs_for(first), [styled(blue)]);
        assert!(pass.snapshot.spatial_diffs_for(second).is_empty());

        state.update_spatial_diffs([]);
        pass.begin_frame();
        assert_eq!(*pass.snapshot.frame, frame);
        assert!(pass.snapshot.spatial_diffs_for(first).is_empty());
    }
}
