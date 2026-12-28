use crate::WindowResolution;

/// Window-local logical pixels. Bounds include min and exclude max.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WindowLogicalRect {
    pub min: [f64; 2],
    pub max: [f64; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyboardOcclusionMode {
    Unknown,
    Hidden,
    Resized,
    Overlay,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowViewportMetrics {
    pub resolution: WindowResolution,
    pub visible_rect: WindowLogicalRect,
    pub ime_occlusion: Option<WindowLogicalRect>,
    pub keyboard_mode: KeyboardOcclusionMode,
    pub geometry_revision: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InteractionRegionPolicy {
    pub apply_safe_area: bool,
    pub clip_to_visible_viewport: bool,
    pub avoid_keyboard: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsableInteractionRegion {
    geometry_revision: u64,
    bounds: WindowLogicalRect,
    regions: [WindowLogicalRect; 4],
    region_count: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewportMetricsError {
    InvalidScale,
    InvalidInsets,
    InvalidRect,
    RevisionExhausted,
}

impl std::fmt::Display for ViewportMetricsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "invalid viewport metrics ({self:?})")
    }
}

impl std::error::Error for ViewportMetricsError {}
impl From<crate::WindowImeRect> for WindowLogicalRect {
    fn from(rect: crate::WindowImeRect) -> Self {
        let min = rect.position.map(f64::from);
        Self {
            min,
            max: std::array::from_fn(|i| min[i] + f64::from(rect.size[i])),
        }
    }
}
impl WindowLogicalRect {
    pub fn new(min: [f64; 2], max: [f64; 2]) -> Result<Self, ViewportMetricsError> {
        let rect = Self { min, max };
        rect.validate()?;
        Ok(rect)
    }

    pub fn validate(self) -> Result<(), ViewportMetricsError> {
        if (0..2).all(|i| {
            self.min[i].is_finite() && self.max[i].is_finite() && self.min[i] <= self.max[i]
        }) && self.area().is_finite()
        {
            Ok(())
        } else {
            Err(ViewportMetricsError::InvalidRect)
        }
    }

    pub fn width(self) -> f64 {
        self.max[0] - self.min[0]
    }

    pub fn height(self) -> f64 {
        self.max[1] - self.min[1]
    }

    pub fn area(self) -> f64 {
        self.width() * self.height()
    }

    pub fn is_empty(self) -> bool {
        self.width() <= 0. || self.height() <= 0.
    }

    pub fn contains(self, point: [f64; 2]) -> bool {
        (0..2).all(|i| self.min[i] <= point[i] && point[i] < self.max[i])
    }

    pub fn intersect(self, other: Self) -> Self {
        let min = std::array::from_fn(|i| self.min[i].max(other.min[i]));
        Self {
            min,
            max: std::array::from_fn(|i| self.max[i].min(other.max[i]).max(min[i])),
        }
    }

    fn distance(self, p: [f64; 2]) -> f64 {
        let delta = |i: usize| p[i] - p[i].clamp(self.min[i], self.max[i]);
        delta(0).hypot(delta(1))
    }
}

impl Default for InteractionRegionPolicy {
    fn default() -> Self {
        Self {
            apply_safe_area: true,
            clip_to_visible_viewport: true,
            avoid_keyboard: true,
        }
    }
}

impl WindowViewportMetrics {
    /// Preserve a host-supplied clip across inset edits. Full viewports follow the extent.
    pub fn with_resolution(mut self, resolution: WindowResolution) -> Self {
        let full = self.visible_rect == self.screen_rect();
        self.resolution = resolution;
        if full {
            self.visible_rect = self.screen_rect();
        }
        self
    }

    pub fn with_keyboard(
        mut self,
        mode: KeyboardOcclusionMode,
        frame: Option<WindowLogicalRect>,
    ) -> Self {
        self.keyboard_mode = mode;
        self.ime_occlusion = frame;
        self
    }

    pub fn from_resolution(
        resolution: WindowResolution,
        geometry_revision: u64,
    ) -> Result<Self, ViewportMetricsError> {
        let mut metrics = Self {
            resolution,
            geometry_revision,
            visible_rect: WindowLogicalRect::default(),
            keyboard_mode: KeyboardOcclusionMode::Unknown,
            ime_occlusion: None,
        };
        metrics.visible_rect = metrics.screen_rect();
        metrics.validate()?;
        Ok(metrics)
    }

    pub fn validate(&self) -> Result<(), ViewportMetricsError> {
        let scale = self.resolution.scale_factor;
        if !scale.is_finite() || scale <= 0. {
            return Err(ViewportMetricsError::InvalidScale);
        }
        if !self.resolution.safe_area_insets.is_valid() {
            return Err(ViewportMetricsError::InvalidInsets);
        }
        self.screen_rect().validate()?;
        self.visible_rect.validate()?;
        if let Some(rect) = self.ime_occlusion {
            rect.validate()?;
        }
        Ok(())
    }

    pub fn screen_rect(&self) -> WindowLogicalRect {
        let r = self.resolution;
        WindowLogicalRect {
            min: [0.; 2],
            max: [r.physical_width, r.physical_height].map(|n| f64::from(n) / r.scale_factor),
        }
    }

    pub fn safe_content_rect(&self) -> WindowLogicalRect {
        let size = self.screen_rect().max;
        let scale = self.resolution.scale_factor;
        let insets = self.resolution.safe_area_insets;
        let min = [
            (f64::from(insets.left) / scale).min(size[0]),
            (f64::from(insets.top) / scale).min(size[1]),
        ];
        let max = [
            (size[0] - f64::from(insets.right) / scale).max(min[0]),
            (size[1] - f64::from(insets.bottom) / scale).max(min[1]),
        ];
        WindowLogicalRect { min, max }
    }

    /// Overlay subtraction yields disjoint top, bottom, left-middle and right-middle
    /// strips in that order, omitting empty strips. Resized viewports are already clipped.
    /// Invalid externally constructed metrics fail closed.
    pub fn usable_region(&self, policy: InteractionRegionPolicy) -> UsableInteractionRegion {
        let mut result = UsableInteractionRegion {
            geometry_revision: self.geometry_revision,
            bounds: WindowLogicalRect::default(),
            regions: [WindowLogicalRect::default(); 4],
            region_count: 0,
        };
        if self.validate().is_err() {
            return result;
        }
        let mut base = if policy.apply_safe_area {
            self.safe_content_rect()
        } else {
            self.screen_rect()
        };
        if policy.clip_to_visible_viewport {
            base = base.intersect(self.visible_rect)
        }
        result.bounds = base;
        if policy.avoid_keyboard
            && self.keyboard_mode == KeyboardOcclusionMode::Overlay
            && let Some(overlap) = self
                .ime_occlusion
                .map(|r| base.intersect(r))
                .filter(|r| !r.is_empty())
        {
            let x = base.min[0];
            let right = base.max[0];
            let [l, t] = overlap.min;
            let [r, b] = overlap.max;
            for (min, max) in [
                (base.min, [right, t]),
                ([x, b], base.max),
                ([x, t], [l, b]),
                ([r, t], [right, b]),
            ] {
                result.push(WindowLogicalRect { min, max })
            }
        } else {
            result.push(base)
        }
        result
    }
}

impl UsableInteractionRegion {
    fn push(&mut self, rect: WindowLogicalRect) {
        if !rect.is_empty() {
            self.regions[self.region_count as usize] = rect;
            self.region_count += 1;
        }
    }

    pub fn regions(&self) -> &[WindowLogicalRect] {
        &self.regions[..self.region_count as usize]
    }

    pub fn geometry_revision(&self) -> u64 {
        self.geometry_revision
    }

    /// Clipped bounds before overlay subtraction. Use contains for hit testing.
    pub fn bounds(&self) -> WindowLogicalRect {
        self.bounds
    }

    pub fn contains(&self, point: [f64; 2]) -> bool {
        self.regions().iter().any(|r| r.contains(point))
    }

    /// Largest canonical strip. Ties prefer smaller y, then x, then top/bottom/left/right order.
    pub fn largest_rect(&self) -> Option<WindowLogicalRect> {
        self.regions().iter().copied().min_by(|a, b| {
            b.area()
                .total_cmp(&a.area())
                .then_with(|| a.min[1].total_cmp(&b.min[1]))
                .then_with(|| a.min[0].total_cmp(&b.min[0]))
        })
    }

    pub fn rect_for_anchor(&self, anchor: [f64; 2]) -> Option<WindowLogicalRect> {
        if !anchor.into_iter().all(f64::is_finite) {
            return None;
        }
        self.regions().iter().copied().min_by(|a, b| {
            b.contains(anchor)
                .cmp(&a.contains(anchor))
                .then_with(|| a.distance(anchor).total_cmp(&b.distance(anchor)))
        })
    }
}

#[cfg(feature = "runtime")]
#[derive(Default, nara_ecs::Resource)]
pub struct WindowViewportRegistry(
    std::collections::BTreeMap<crate::WindowId, WindowViewportMetrics>,
);
#[cfg(feature = "runtime")]
impl WindowViewportRegistry {
    pub fn get(&self, id: crate::WindowId) -> Option<&WindowViewportMetrics> {
        self.0.get(&id)
    }

    /// Ignore caller-proposed revisions. Only effective geometry changes advance the host revision.
    pub fn publish(
        &mut self,
        id: crate::WindowId,
        mut metrics: WindowViewportMetrics,
    ) -> Result<u64, ViewportMetricsError> {
        metrics.validate()?;
        metrics.geometry_revision = 1;
        if let Some(old) = self.get(id) {
            metrics.geometry_revision = old.geometry_revision;
            if old == &metrics {
                return Ok(old.geometry_revision);
            }
            metrics.geometry_revision = old
                .geometry_revision
                .checked_add(1)
                .ok_or(ViewportMetricsError::RevisionExhausted)?;
        }
        self.0.insert(id, metrics);
        Ok(metrics.geometry_revision)
    }

    pub fn remove(&mut self, id: crate::WindowId) {
        self.0.remove(&id);
    }
    pub(crate) fn install_native(&mut self, id: crate::WindowId, metrics: WindowViewportMetrics) {
        self.0.insert(id, metrics);
    }
    pub(crate) fn sync(
        &mut self,
        windows: &nara_ecs::Query<&crate::Window>,
        handles: &crate::backend::BackendWindowHandles,
    ) {
        self.0
            .retain(|id, _| windows.iter().any(|window| window.id == *id));
        for window in windows.iter() {
            if let Some(metrics) = handles.viewport_metrics(window.id) {
                self.install_native(window.id, metrics);
                continue;
            }
            if self
                .get(window.id)
                .is_some_and(|m| m.resolution == window.resolution)
            {
                continue;
            }
            let next = self
                .get(window.id)
                .map(|m| m.with_resolution(window.resolution));
            if next
                .map_or_else(
                    || WindowViewportMetrics::from_resolution(window.resolution, 0),
                    Ok,
                )
                .and_then(|m| self.publish(window.id, m))
                .is_err()
            {
                self.remove(window.id);
            }
        }
    }
}
