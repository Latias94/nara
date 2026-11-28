use nara_core::{Vec2, Vec4};

use crate::{Extent2d, ViewportRect, WorldCanvasFrame, gpu::post_process::CanvasViewport};

pub(super) struct OverlayViewport {
    pub(super) scissor: ViewportRect,
    clip_scale: Vec2,
    clip_offset: Vec2,
}

impl OverlayViewport {
    pub(super) fn new(
        viewport: ViewportRect,
        canvas: Option<WorldCanvasFrame>,
        extent: Extent2d,
    ) -> Option<Self> {
        let target_size = Vec2::new(extent.width as f32, extent.height as f32);
        let raster_min = Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
        let raster_size = Vec2::new(
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        );
        let (origin, scale) = canvas.map_or((Vec2::ZERO, Vec2::ONE), |canvas| {
            let [left, top, right, bottom] = CanvasViewport::new(canvas).edges();
            let origin = Vec2::new(left, top);
            let size = Vec2::new(right, bottom) - origin;
            let canvas = canvas.extent();
            (
                origin,
                size / Vec2::new(canvas.width as f32, canvas.height as f32),
            )
        });
        let min = origin + raster_min * scale;
        let size = raster_size * scale;
        // Match the world composite's rule for covered pixel centers on fractional canvas edges.
        let pixel_edge = |edge: Vec2| {
            (edge - Vec2::splat(0.5))
                .ceil()
                .clamp(Vec2::ZERO, target_size)
        };
        let begin = pixel_edge(min);
        let end = pixel_edge(min + size);
        let scissor = ViewportRect::new(
            begin.x as u32,
            begin.y as u32,
            (end.x - begin.x) as u32,
            (end.y - begin.y) as u32,
        )?;
        let center = (min + size * 0.5) / target_size;
        Some(Self {
            scissor,
            clip_scale: size / target_size,
            clip_offset: (center - Vec2::splat(0.5)) * Vec2::new(2.0, -2.0),
        })
    }

    pub(super) fn to_target_clip(&self, point: Vec2) -> Vec2 {
        point * self.clip_scale + self.clip_offset
    }
}

/// Clips in homogeneous WGPU coordinates before dividing by `w`.
pub(super) fn clip_line(points: [Vec4; 2]) -> Option<[Vec2; 2]> {
    if !points.into_iter().all(Vec4::is_finite) {
        return None;
    }
    let [mut from, mut to] = points.map(|point| point.as_dvec4());
    for (axis, edge) in [(0, -1.0), (0, 1.0), (1, -1.0), (1, 1.0), (2, 0.0), (2, 1.0)] {
        let inward = if edge == 1.0 { -1.0 } else { 1.0 };
        let start = (from[axis] - edge * from.w) * inward;
        let end = (to[axis] - edge * to.w) * inward;
        if start >= 0.0 && end >= 0.0 {
            continue;
        }
        if start <= 0.0 && end <= 0.0 {
            return None;
        }
        // Keep the two plane terms separate to preserve an edge near the center of a long line.
        let numerator = (from * to[axis] - to * from[axis]) - edge * (from * to.w - to * from.w);
        let denominator = (end - start) * inward;
        let mut intersection = numerator / denominator;
        intersection[axis] = edge * intersection.w;
        if start < 0.0 {
            from = intersection;
        } else {
            to = intersection;
        }
    }
    if from.w <= 0.0 || to.w <= 0.0 || !from.is_finite() || !to.is_finite() {
        return None;
    }
    let [from, to] = [from, to].map(|point| {
        Vec2::new((point.x / point.w) as f32, (point.y / point.w) as f32)
            .clamp(Vec2::NEG_ONE, Vec2::ONE)
    });
    (from != to).then_some([from, to])
}
