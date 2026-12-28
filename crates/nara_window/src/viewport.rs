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
    pub(crate) fn sync(&mut self, windows: &nara_ecs::Query<&crate::Window>) {
        self.0
            .retain(|id, _| windows.iter().any(|window| window.id == *id));
        for window in windows.iter() {
            if self
                .get(window.id)
                .is_some_and(|m| m.resolution == window.resolution)
            {
                continue;
            }
            if WindowViewportMetrics::from_resolution(window.resolution, 0)
                .and_then(|m| self.publish(window.id, m))
                .is_err()
            {
                self.remove(window.id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn metrics(w: u32, h: u32) -> WindowViewportMetrics {
        WindowViewportMetrics::from_resolution(WindowResolution::new(w, h), 1).unwrap()
    }

    fn region(m: WindowViewportMetrics) -> UsableInteractionRegion {
        m.usable_region(Default::default())
    }

    fn bottom(m: WindowViewportMetrics) -> f64 {
        region(m).largest_rect().unwrap().max[1]
    }

    #[test]
    fn desktop_retina_and_invalid_metrics() {
        let desktop = metrics(1920, 1080);
        assert_eq!(region(desktop).regions(), &[desktop.screen_rect()]);
        let mut retina = metrics(2400, 1800).resolution;
        retina.scale_factor = 2.;
        retina.safe_area_insets.top = 96.;
        let m = WindowViewportMetrics::from_resolution(retina, 7).unwrap();
        assert_eq!(
            region(m).bounds(),
            WindowLogicalRect {
                min: [0., 48.],
                max: [1200., 900.]
            }
        );
        retina.safe_area_insets.bottom = 2000.;
        assert!(
            region(WindowViewportMetrics::from_resolution(retina, 8).unwrap())
                .regions()
                .is_empty()
        );
        assert!(region(metrics(0, 0)).regions().is_empty());
        for scale in [0., -1., f64::NAN, f64::INFINITY] {
            assert_eq!(
                WindowViewportMetrics::from_resolution(retina.with_scale_factor(scale), 1),
                Err(ViewportMetricsError::InvalidScale)
            );
        }
        assert!(WindowLogicalRect::new([1., 0.], [0., 2.]).is_err());
    }

    #[test]
    fn bottom_keyboard_and_resized_viewports_do_not_double_subtract() {
        let mut m = metrics(400, 800);
        m.keyboard_mode = KeyboardOcclusionMode::Overlay;
        m.ime_occlusion = Some(WindowLogicalRect {
            min: [0., 500.],
            max: [400., 800.],
        });
        assert_eq!(bottom(m), 500.);
        m.visible_rect.max[1] = 500.;
        assert_eq!(bottom(m), 500.);
        m.resolution.physical_height = 500;
        m.keyboard_mode = KeyboardOcclusionMode::Resized;
        m.ime_occlusion = Some(WindowLogicalRect {
            min: [0., 200.],
            max: [400., 500.],
        });
        assert_eq!(bottom(m), 500.);
        m.resolution.safe_area_insets.bottom = 20.;
        assert_eq!(bottom(m), 480.);
    }

    #[test]
    fn floating_keyboard_and_half_open_edges() {
        let mut m = metrics(400, 800);
        m.keyboard_mode = KeyboardOcclusionMode::Overlay;
        m.ime_occlusion = Some(WindowLogicalRect {
            min: [100., 300.],
            max: [300., 500.],
        });
        let r = region(m);
        assert_eq!(r.regions().len(), 4);
        assert_eq!(r.regions().iter().map(|a| a.area()).sum::<f64>(), 280_000.);
        assert!(!r.contains([100., 300.]));
        assert!(r.contains([300., 300.]));
        assert!(!r.contains([400., 300.]));
        assert_eq!(r.largest_rect(), Some(r.regions()[0]));
        assert_eq!(r.rect_for_anchor([200., 400.]), r.largest_rect());
        assert_eq!(r.rect_for_anchor([200., 500.]), Some(r.regions()[1]));
    }

    #[test]
    fn canonical_strips_conserve_area_and_never_overlap() {
        let mut m = metrics(400, 800);
        m.visible_rect.min = [12., 17.];
        m.resolution.safe_area_insets.bottom = 20.;
        let base = region(m).bounds();
        let edges = [-10., 0., 12., 17., 200., 400., 780., 800., 900.];
        for x in edges {
            for y in edges {
                for right in edges {
                    for bottom in edges {
                        let Ok(rect) = WindowLogicalRect::new([x, y], [right, bottom]) else {
                            continue;
                        };
                        m.ime_occlusion = Some(rect);
                        m.keyboard_mode = KeyboardOcclusionMode::Overlay;
                        let r = region(m);
                        assert_eq!(
                            r.regions().iter().map(|a| a.area()).sum::<f64>()
                                + base.intersect(rect).area(),
                            base.area()
                        );
                        for (i, a) in r.regions().iter().enumerate() {
                            assert!(!a.is_empty());
                            assert!(a.intersect(rect).is_empty());
                            assert!(r.regions()[..i].iter().all(|b| a.intersect(*b).is_empty()));
                        }
                        m.keyboard_mode = KeyboardOcclusionMode::Resized;
                        assert_eq!(region(m).regions(), &[base]);
                    }
                }
            }
        }
    }
    #[cfg(feature = "runtime")]
    #[test]
    fn duplicate_metrics_preserve_revision() {
        let mut registry = WindowViewportRegistry::default();
        let id = crate::WindowId::new(1);
        let mut m = metrics(400, 800);
        assert_eq!(registry.publish(id, m), Ok(1));
        m.geometry_revision = 42;
        assert_eq!(registry.publish(id, m), Ok(1));
        m.visible_rect.max[1] = 500.;
        assert_eq!(registry.publish(id, m), Ok(2));
    }
}
