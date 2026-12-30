use super::*;
use crate::WorldTextDensity;

// Immediate recording prepares one target at a time. The dependency walk visits
// every target before begin_frame, while pipelined hosts also freeze them together.
#[derive(Default)]
pub(super) struct PlannedViews {
    stamp: Option<RenderPresentationStamp>,
    views: Vec<ExtractedView>,
}

impl PlannedViews {
    pub(super) fn observe(&mut self, frame: &RenderFramePacket) {
        let stamp = frame.presentation_stamp().extracted();
        if self.stamp != Some(stamp) {
            self.views.clear();
            self.stamp = Some(stamp);
        }
        self.views.extend_from_slice(frame.composited_views());
    }

    pub(super) fn take_for(
        &mut self,
        frame: &RenderFramePacket,
        prepared: &mut Vec<ExtractedView>,
    ) {
        if self.stamp.take() == Some(frame.presentation_stamp().extracted()) {
            std::mem::swap(&mut self.views, prepared);
        }
        self.views.clear();
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct PanelDensity {
    resolved: Option<f32>,
    frame_max: f32,
    late_max: f32,
    scanned: usize,
}

impl PanelDensity {
    pub(super) fn begin_frame(&mut self) {
        self.frame_max = 0.;
        self.scanned = 0;
    }

    pub(super) fn for_panel(
        &mut self,
        surface: &Surface,
        prepared: &[ExtractedView],
        frame: &RenderFramePacket,
    ) -> (f32, bool) {
        let policy = surface.text_settings.world_density;
        let projected = match policy {
            WorldTextDensity::Fixed(_) => 1.,
            WorldTextDensity::Quantized { .. } => {
                // prepare only appends views. Project each camera once per panel and submission.
                let views = if prepared.is_empty() {
                    frame.composited_views()
                } else {
                    let new = &prepared[self.scanned..];
                    self.scanned = prepared.len();
                    new
                };
                OverlayKind::World.max_density(surface, views)
            }
        };
        self.select(policy, projected)
    }

    pub(super) fn select(&mut self, policy: WorldTextDensity, projected: f32) -> (f32, bool) {
        if self.frame_max == 0. {
            self.frame_max = projected;
            let hint = std::mem::take(&mut self.late_max);
            let scale = policy.resolve(self.resolved, projected.max(hint));
            self.resolved = Some(scale);
            return (scale, false);
        }
        let scale = self.resolved.expect("first view selected a scale");
        if projected <= self.frame_max {
            return (scale, false);
        }
        self.frame_max = projected;
        // A sequential host can reveal a higher-density target after extraction.
        // Keep this submission consistent and remember that view for the next one.
        let wake = policy.resolve(Some(scale), self.late_max) <= scale
            && policy.resolve(Some(scale), projected) > scale;
        self.late_max = projected;
        (scale, wake)
    }
}

impl WorldTextDensity {
    // Settings are canonicalized at both public storage entry points.
    pub(super) fn resolve(self, previous: Option<f32>, projected: f32) -> f32 {
        match self {
            Self::Fixed(scale) => scale,
            Self::Quantized {
                min,
                max,
                hysteresis,
            } => {
                // Fret's half steps switch at quarter pixels. Extend the current
                // interval on either side to avoid re-extraction near a boundary.
                if let Some(last) = previous
                    && (min..=max).contains(&last)
                    && hysteresis > 0.0
                    && (projected - last).abs() < 0.25 + hysteresis
                {
                    return last;
                }
                UiSurface::world_raster_scale(projected).clamp(min, max)
            }
        }
    }
}

impl OverlayKind {
    pub(super) fn max_density(self, surface: &Surface, views: &[ExtractedView]) -> f32 {
        views
            .iter()
            .filter(|view| self.visible_in(surface, Some(view)))
            .filter_map(|view| projected_density(panel_mode(surface, view), view))
            .fold(1.0, f32::max)
    }
}

pub(super) fn panel_mode(surface: &Surface, _view: &ExtractedView) -> UiSurfaceMode {
    #[cfg(feature = "world-ui")]
    {
        let mut mode = surface.mode;
        if surface.world.billboard != crate::WorldUiBillboard::None
            && mode.world_surface().is_some()
            && let UiSurfaceMode::WorldSpace3d { transform, .. } = &mut mode
        {
            let camera = _view.mapping_3d().and_then(BillboardCamera::from_mapping);
            *transform = billboard_transform(*transform, surface.world.billboard, camera);
        }
        mode
    }
    #[cfg(not(feature = "world-ui"))]
    surface.mode
}

fn projected_density(mode: UiSurfaceMode, view: &ExtractedView) -> Option<f32> {
    let UiSurfaceMode::WorldSpace3d {
        transform,
        size_meters,
        resolution,
        double_sided,
        ..
    } = mode
    else {
        return None;
    };
    if !size_meters.is_finite()
        || size_meters.min_element() <= 0.0
        || resolution.is_empty()
        || crate::surface::world_panel_normal(transform).is_none()
    {
        return None;
    }
    let matrix = view.mapping_3d()?.world_to_clip_matrix();
    let clip = matrix * transform;
    if !panel_visible(clip, size_meters) || (!double_sided && !front_facing(matrix, transform)) {
        return None;
    }
    let half = Vec2::new(
        view.viewport.physical_width as f32,
        view.viewport.physical_height as f32,
    ) * 0.5;
    let x = clip.x_axis * (size_meters.x * 0.5);
    let y = clip.y_axis * (size_meters.y * 0.5);
    let c = clip.w_axis;
    let points = [c - x - y, c + x - y, c - x + y, c + x + y];
    // A visible panel straddling the eye plane has unbounded projected density.
    if points.iter().any(|p| p.w <= 0.0) {
        return Some(f32::INFINITY);
    }
    let [a, b, c, d] = points.map(|p| Vec2::new(p.x, p.y) / p.w * half);
    let horizontal = a.distance(b).max(c.distance(d)) / resolution.width as f32;
    let vertical = a.distance(c).max(b.distance(d)) / resolution.height as f32;
    Some(horizontal.max(vertical))
}
