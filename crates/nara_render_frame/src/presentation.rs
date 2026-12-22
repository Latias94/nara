use crate::Extent2d;

/// A rectangle in logical panel coordinates, or normalized image coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayRect {
    pub min: [f32; 2],
    pub max: [f32; 2],
}

impl DisplayRect {
    pub const UNIT: Self = Self {
        min: [0.0, 0.0],
        max: [1.0, 1.0],
    };

    #[must_use]
    pub fn is_valid(self) -> bool {
        self.min.into_iter().chain(self.max).all(f32::is_finite)
            && self.max[0] > self.min[0]
            && self.max[1] > self.min[1]
    }

    #[must_use]
    pub fn contains(self, point: [f32; 2]) -> bool {
        point.into_iter().enumerate().all(|(axis, value)| {
            value.is_finite() && value >= self.min[axis] && value <= self.max[axis]
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DisplayScale {
    #[default]
    Fit,
    /// Use whole physical pixels per target pixel when the panel can fit the target.
    /// Smaller panels use a fractional downscale so the complete image remains visible.
    IntegerFit,
}

/// Sampling of the completed target while it is scaled into a panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplaySampling {
    Linear,
    Nearest,
}

impl DisplayScale {
    #[must_use]
    pub const fn sampling(self) -> DisplaySampling {
        match self {
            Self::Fit => DisplaySampling::Linear,
            Self::IntegerFit => DisplaySampling::Nearest,
        }
    }
}

/// One shared forward/inverse mapping between a rendered target and its displayed image.
///
/// Coordinates are logical panel points; integer scaling is measured in physical pixels.
/// This policy never changes simulation or camera coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DisplayMapping2d {
    target: Extent2d,
    panel: DisplayRect,
    content: DisplayRect,
    uv: DisplayRect,
    pixels_per_point: f32,
    pub(crate) physical_min: [f64; 2],
    pub(crate) physical_size: [f64; 2],
    pub(crate) available: [u32; 2],
    pub(crate) factor: f64,
    pub(crate) integer_scale: u32,
}

impl DisplayMapping2d {
    #[must_use]
    pub fn fit(
        target: Extent2d,
        panel: DisplayRect,
        pixels_per_point: f32,
        scale: DisplayScale,
    ) -> Option<Self> {
        Self::fit_physical(target, panel, pixels_per_point, scale, None)
    }
    pub(crate) fn fit_physical(
        target: Extent2d,
        panel: DisplayRect,
        pixels_per_point: f32,
        scale: DisplayScale,
        physical: Option<[u32; 2]>,
    ) -> Option<Self> {
        if target.is_empty()
            || !panel.is_valid()
            || !pixels_per_point.is_finite()
            || pixels_per_point <= 0.0
        {
            return None;
        }
        // Match the rounded physical window used by pixel-art camera layouts.
        let dpi = f64::from(pixels_per_point);
        let available =
            [0, 1].map(|i| ((f64::from(panel.max[i]) - f64::from(panel.min[i])) * dpi).round());
        let available = physical
            .map(|size| size.map(f64::from))
            .unwrap_or(available);
        if !available
            .iter()
            .all(|n| (1.0..=f64::from(u32::MAX)).contains(n))
        {
            return None;
        }
        let [w, h] = [target.width, target.height].map(f64::from);
        let fit = (available[0] / w).min(available[1] / h);
        let integer = scale == DisplayScale::IntegerFit && fit >= 1.0;
        let fit = if integer { fit.floor() } else { fit };
        let size = [w * fit, h * fit];
        let min = [0, 1].map(|i| {
            let p = f64::from(panel.min[i]) * dpi + (available[i] - size[i]) * 0.5;
            if integer { p.round() } else { p }
        });
        let logical = |p: f64| {
            let value = (p / dpi) as f32;
            if f64::from(value) * dpi < p {
                value.next_up()
            } else if f64::from(value.next_down()) * dpi >= p {
                value.next_down()
            } else {
                value
            }
        };
        let content = DisplayRect {
            min: min.map(logical),
            max: [0, 1].map(|i| logical(min[i] + size[i])),
        };
        content.is_valid().then_some(Self {
            target,
            physical_min: min,
            physical_size: size,
            available: available.map(|n| n as u32),
            factor: fit,
            integer_scale: if integer { fit as u32 } else { 0 },
            panel,
            content,
            uv: DisplayRect::UNIT,
            pixels_per_point,
        })
    }

    #[must_use]
    pub fn with_uv(mut self, uv: DisplayRect) -> Option<Self> {
        if !uv.is_valid()
            || !DisplayRect::UNIT.contains(uv.min)
            || !DisplayRect::UNIT.contains(uv.max)
        {
            return None;
        }
        self.uv = uv;
        Some(self)
    }

    #[must_use]
    pub const fn target(self) -> Extent2d {
        self.target
    }
    #[must_use]
    pub const fn content_rect(self) -> DisplayRect {
        self.content
    }
    #[must_use]
    pub const fn panel_rect(self) -> DisplayRect {
        self.panel
    }
    #[must_use]
    pub const fn uv_rect(self) -> DisplayRect {
        self.uv
    }
    #[must_use]
    pub const fn pixels_per_point(self) -> f32 {
        self.pixels_per_point
    }

    #[must_use]
    pub fn panel_to_uv(self, point: [f32; 2]) -> Option<[f32; 2]> {
        self.panel_to_target(point).map(|v| {
            [
                v[0] / self.target.width as f32,
                v[1] / self.target.height as f32,
            ]
        })
    }
    pub fn uv_to_panel(self, uv: [f32; 2]) -> Option<[f32; 2]> {
        (0..2)
            .all(|i| (self.uv.min[i]..self.uv.max[i]).contains(&uv[i]))
            .then(|| {
                [0, 1].map(|i| {
                    let u = (f64::from(uv[i]) - f64::from(self.uv.min[i]))
                        / (f64::from(self.uv.max[i]) - f64::from(self.uv.min[i]));
                    let point = ((self.physical_min[i] + u * self.physical_size[i])
                        / f64::from(self.pixels_per_point)) as f32;
                    point.clamp(self.content.min[i], self.content.max[i].next_down())
                })
            })
    }
    pub fn panel_to_target(self, point: [f32; 2]) -> Option<[f32; 2]> {
        self.panel_to_target_physical(
            point.map(|x| f64::from(x) * f64::from(self.pixels_per_point)),
        )
    }

    /// Half-open physical edges before logical point conversion.
    pub fn physical_edges(self) -> [f64; 4] {
        let [x, y] = self.physical_min;
        [x, y, x + self.physical_size[0], y + self.physical_size[1]]
    }
    /// Maps physical pixel coordinates without rounding via logical points.
    pub fn panel_to_target_physical(self, point: [f64; 2]) -> Option<[f32; 2]> {
        if !(0..2).all(|i| {
            (self.physical_min[i]..self.physical_min[i] + self.physical_size[i]).contains(&point[i])
        }) {
            return None;
        }
        let mut out = self.physical_to_target_unclipped(point);
        for (i, size) in [self.target.width, self.target.height]
            .into_iter()
            .enumerate()
        {
            out[i] = out[i].min((self.uv.max[i] * size as f32).next_down());
        }
        Some(out)
    }
    pub(crate) fn physical_to_target_unclipped(self, point: [f64; 2]) -> [f32; 2] {
        [0, 1].map(|i| {
            let v = (point[i] - self.physical_min[i]) / self.factor;
            let min = f64::from(self.uv.min[i]);
            (min * f64::from([self.target.width, self.target.height][i])
                + v * (f64::from(self.uv.max[i]) - min)) as f32
        })
    }
}

#[cfg(test)]
#[path = "../tests/unit/presentation.rs"]
mod tests;
