use super::{TileRotation, TileRuleSymmetry, TileTransform};

impl TileTransform {
    // R^k H^h is unique because V = R² H. Keep all 16 authored encodings on disk.
    #[must_use]
    pub const fn canonical(self) -> Self {
        Self::from_turns(
            self.flip_h ^ self.flip_v,
            false,
            self.rotation as u8 + 2 * self.flip_v as u8,
        )
    }

    /// Returns the canonical D4 product, applying `inner` first, then `self`.
    #[must_use]
    pub const fn compose(self, inner: Self) -> Self {
        let outer = self.canonical();
        let inner = inner.canonical();
        // H R^k = R^-k H.
        let turns = inner.rotation as u8;
        let turns = if outer.flip_h { 4 - turns } else { turns };
        Self::from_turns(
            outer.flip_h ^ inner.flip_h,
            false,
            outer.rotation as u8 + turns,
        )
    }

    #[must_use]
    pub const fn inverse(self) -> Self {
        let t = self.canonical();
        if t.flip_h {
            t
        } else {
            Self::from_turns(false, false, 4 - t.rotation as u8)
        }
    }

    /// Applies local flips before rotating around the origin in positive-Y-up space.
    /// Negation wraps for the unrepresentable opposite of `i8::MIN`.
    #[must_use]
    pub const fn transform_offset(self, dx: i8, dy: i8) -> (i8, i8) {
        let x = if self.flip_h { dx.wrapping_neg() } else { dx };
        let y = if self.flip_v { dy.wrapping_neg() } else { dy };
        match self.rotation {
            TileRotation::None => (x, y),
            TileRotation::Ccw90 => (y.wrapping_neg(), x),
            TileRotation::Ccw180 => (x.wrapping_neg(), y.wrapping_neg()),
            TileRotation::Ccw270 => (y, x.wrapping_neg()),
        }
    }

    /// Permutes a clockwise ring starting at north, as in `TILE_NEIGHBOR_OFFSETS`.
    #[must_use]
    pub fn transform_neighbors_8<T: Copy>(self, neighbors: [T; 8]) -> [T; 8] {
        let t = self.canonical();
        let mut output = neighbors;
        for (i, value) in neighbors.into_iter().enumerate() {
            let flipped = if t.flip_h { 8 - i } else { i };
            output[(flipped + 8 - 2 * t.rotation as usize) % 8] = value;
        }
        output
    }

    /// Permutes SW, SE, NW, NE about the half-tile center of the square.
    #[must_use]
    pub fn transform_dual_corners_4<T: Copy>(self, corners: [T; 4]) -> [T; 4] {
        let mut output = corners;
        for (i, value) in corners.into_iter().enumerate() {
            let (x, y) =
                self.transform_offset(if i & 1 == 0 { -1 } else { 1 }, if i < 2 { -1 } else { 1 });
            output[usize::from(x > 0) + 2 * usize::from(y > 0)] = value;
        }
        output
    }
}

impl TileRuleSymmetry {
    pub(super) fn elements(self) -> &'static [TileTransform] {
        const I: TileTransform = TileTransform::IDENTITY;
        const X: TileTransform = TileTransform::from_turns(true, false, 0);
        const Y: TileTransform = TileTransform::from_turns(false, true, 0);
        const R: TileTransform = TileTransform::from_turns(false, false, 1);
        const HALF: TileTransform = R.compose(R);
        const ALL: [TileTransform; 8] = [
            I,
            R,
            HALF,
            R.inverse(),
            X,
            R.compose(X),
            Y,
            R.inverse().compose(X),
        ];
        match self {
            Self::None => &[I],
            Self::MirrorX => &[I, X],
            Self::MirrorY => &[I, Y],
            Self::MirrorXY => &[I, X, Y, HALF],
            Self::Rotate4 => &ALL[..4],
            Self::All8 => &ALL,
        }
    }
}
