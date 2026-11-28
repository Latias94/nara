use super::UiRect;

/// Requested scroll offset and overlay scrollbar policy for a keyed UI node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiScrollOptions {
    offset: [f32; 2],
    show_scrollbar: bool,
    axes: [bool; 2],
}

impl UiScrollOptions {
    /// Scrolls on both axes by default. Offsets are authored units in horizontal, vertical order.
    #[must_use]
    pub fn new(offset: [f32; 2], show_scrollbar: bool) -> Self {
        Self {
            offset: offset.map(|requested| {
                if requested.is_finite() {
                    requested.max(0.0)
                } else {
                    0.0
                }
            }),
            show_scrollbar,
            axes: [true; 2],
        }
    }

    #[must_use]
    pub const fn with_axes(mut self, horizontal: bool, vertical: bool) -> Self {
        self.axes = [horizontal, vertical];
        self
    }

    pub(super) fn resolve_offsets(self, overflow: [f32; 2]) -> ([f32; 2], [f32; 2]) {
        let max_offset = std::array::from_fn(|axis| {
            if self.axes[axis] && overflow[axis].is_finite() {
                overflow[axis].max(0.0)
            } else {
                0.0
            }
        });
        let offset = std::array::from_fn(|axis| self.offset[axis].min(max_offset[axis]));
        (offset, max_offset)
    }

    pub(super) const fn show_scrollbar(self) -> bool {
        self.show_scrollbar
    }
}

/// Scroll geometry resolved from one frame's layout, in authored coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiScrollFact {
    pub(super) viewport: UiRect,
    pub(super) full_viewport: UiRect,
    pub(super) offset: [f32; 2],
    pub(super) max_offset: [f32; 2],
    pub(super) show_scrollbar: bool,
}

impl UiScrollFact {
    /// The viewport intersected with its inherited clip and the authored surface.
    #[must_use]
    pub const fn viewport(&self) -> UiRect {
        self.viewport
    }

    /// The offset applied to descendants after layout, in horizontal, vertical order.
    #[must_use]
    pub const fn offset(&self) -> [f32; 2] {
        self.offset
    }

    /// The nonnegative offset limit on each axis. Zero indicates no scroll range.
    #[must_use]
    pub const fn max_offset(&self) -> [f32; 2] {
        self.max_offset
    }

    #[must_use]
    pub fn horizontal(&self) -> Option<UiScrollbarFact> {
        self.scrollbar(false)
    }

    #[must_use]
    pub fn vertical(&self) -> Option<UiScrollbarFact> {
        self.scrollbar(true)
    }

    pub(super) fn can_reveal(&self, rect: UiRect) -> bool {
        let before = [rect.origin().x(), rect.origin().y()];
        let after = [rect.max().x(), rect.max().y()];
        let start = [self.viewport.origin().x(), self.viewport.origin().y()];
        let end = [self.viewport.max().x(), self.viewport.max().y()];
        (0..2).all(|axis| {
            before[axis] - (self.max_offset[axis] - self.offset[axis]) < end[axis]
                && after[axis] + self.offset[axis] > start[axis]
        })
    }

    fn scrollbar(&self, vertical: bool) -> Option<UiScrollbarFact> {
        let axis = usize::from(vertical);
        let max_offset = self.max_offset[axis];
        if !self.show_scrollbar || max_offset <= 0.0 {
            return None;
        }
        let viewport = self.full_viewport;
        let [width, height] = [viewport.size().width(), viewport.size().height()];
        let [extent, cross_extent] = if vertical {
            [height, width]
        } else {
            [width, height]
        };
        let thickness = 6.0_f32.min(width * 0.5).min(height * 0.5);
        let track_extent = if self.max_offset[1 - axis] > 0.0 {
            extent - thickness
        } else {
            extent
        };
        let min_thumb = 12.0_f32.min(track_extent * 0.5);
        let min_travel = 1.0_f32.min(track_extent * 0.5);
        let thumb_extent = (track_extent * (extent / (extent + max_offset)))
            .max(min_thumb)
            .min(track_extent - min_travel);
        let thumb_start = (track_extent - thumb_extent) * (self.offset[axis] / max_offset);
        let rect = |start, length| {
            let x = viewport.origin().x();
            let y = viewport.origin().y();
            let cross_start = cross_extent - thickness;
            if vertical {
                UiRect::from_origin_size(x + cross_start, y + start, thickness, length)
            } else {
                UiRect::from_origin_size(x + start, y + cross_start, length, thickness)
            }
        };
        let track = rect(0.0, track_extent)?;
        track.intersect(self.viewport)?;
        Some(UiScrollbarFact {
            track,
            thumb: rect(thumb_start, thumb_extent)?,
        })
    }
}

/// Full authored rectangles of an overlay scrollbar. Intersect with [`UiScrollFact::viewport`]
/// for pointer targeting. Keep the full dimensions when mapping a drag to offset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UiScrollbarFact {
    track: UiRect,
    thumb: UiRect,
}

impl UiScrollbarFact {
    #[must_use]
    pub const fn track(self) -> UiRect {
        self.track
    }

    #[must_use]
    pub const fn thumb(self) -> UiRect {
        self.thumb
    }
}
