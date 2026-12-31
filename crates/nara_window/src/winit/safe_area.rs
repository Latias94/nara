use crate::{WindowResolution, WindowSafeAreaInsets};

/// Last valid OS observation, in physical pixels, independent of game padding.
#[derive(Clone, Copy, Default)]
pub(super) struct SystemSafeArea {
    extent: (u32, u32),
    insets: WindowSafeAreaInsets,
}

impl SystemSafeArea {
    #[cfg(any(test, target_os = "android"))]
    pub(super) fn android(&mut self, resolution: WindowResolution, content: [i32; 4]) {
        // Allow small native layout/rounding discrepancies at the trailing edges.
        const OVERSHOOT_PX: i64 = 8;
        let [left, top, right, bottom] = content.map(i64::from);
        let extent = resolution.physical_extent();
        let (width, height) = (i64::from(extent.0), i64::from(extent.1));
        // A rotation or expansion can arrive a callback ahead of its content rect.
        // Reject the old trailing edges even when they fit inside a larger window.
        let stale_edge = |end: i64, current: u32, previous: u32, inset: f32| {
            previous != 0 && current != previous && end == i64::from(previous) - inset as i64
        };
        if stale_edge(right, extent.0, self.extent.0, self.insets.right)
            || stale_edge(bottom, extent.1, self.extent.1, self.insets.bottom)
            || right > width + OVERSHOOT_PX
            || bottom > height + OVERSHOOT_PX
        {
            return;
        }
        self.intersect(extent, [left, top, right, bottom]);
    }

    /// UIKit touch locations are relative to the entire window. Both positions
    /// are screen coordinates, so subtract the outer origin before clipping.
    #[cfg(any(test, target_os = "ios"))]
    pub(super) fn ios(
        &mut self,
        outer: (u32, u32),
        origin: (i32, i32),
        inner: (u32, u32),
        position: (i32, i32),
    ) {
        let left = i64::from(position.0) - i64::from(origin.0);
        let top = i64::from(position.1) - i64::from(origin.1);
        self.intersect(
            outer,
            [
                left,
                top,
                left + i64::from(inner.0),
                top + i64::from(inner.1),
            ],
        );
    }

    fn intersect(&mut self, extent: (u32, u32), [left, top, right, bottom]: [i64; 4]) {
        let (width, height) = (i64::from(extent.0), i64::from(extent.1));
        let (left, top) = (left.max(0), top.max(0));
        let (right, bottom) = (right.min(width), bottom.min(height));
        if left >= right || top >= bottom {
            return;
        }
        self.extent = extent;
        self.insets = WindowSafeAreaInsets {
            left: left as f32,
            top: top as f32,
            right: (width - right) as f32,
            bottom: (height - bottom) as f32,
        };
    }

    pub(super) fn apply(
        &self,
        resolution: WindowResolution,
        padding: WindowSafeAreaInsets,
    ) -> WindowResolution {
        resolution.with_safe_area_insets(WindowSafeAreaInsets {
            left: padding.left.max(self.insets.left),
            top: padding.top.max(self.insets.top),
            right: padding.right.max(self.insets.right),
            bottom: padding.bottom.max(self.insets.bottom),
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/winit/safe_area.rs"]
mod tests;
