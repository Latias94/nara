#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TileAnimationFrame {
    pub tile_id: u32,
    pub duration_ms: u32,
}

#[derive(Debug, Clone, Copy, thiserror::Error, PartialEq, Eq)]
pub enum TileAnimationError {
    #[error("tile animation needs at least one frame")]
    Empty,
    #[error("tile animation frame {0} has zero duration")]
    ZeroDuration(usize),
    #[error("tile animation duration exceeds u64 milliseconds")]
    DurationOverflow,
    #[error("tile {0} is outside the atlas")]
    OutsideAtlas(u32),
}

/// Validated, immutable loop. Frame ends are exclusive and include the total duration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TileAnimation {
    frames: Vec<TileAnimationFrame>,
    ends: Vec<u64>,
}

impl TileAnimation {
    pub fn new(frames: impl Into<Vec<TileAnimationFrame>>) -> Result<Self, TileAnimationError> {
        let frames = frames.into();
        if frames.is_empty() {
            return Err(TileAnimationError::Empty);
        }
        let mut total = 0u64;
        let mut ends = Vec::with_capacity(frames.len());
        for (index, frame) in frames.iter().enumerate() {
            if frame.duration_ms == 0 {
                return Err(TileAnimationError::ZeroDuration(index));
            }
            total = total
                .checked_add(u64::from(frame.duration_ms))
                .ok_or(TileAnimationError::DurationOverflow)?;
            ends.push(total);
        }
        Ok(Self { frames, ends })
    }
    pub fn frames(&self) -> &[TileAnimationFrame] {
        &self.frames
    }
    pub fn duration_ms(&self) -> u64 {
        self.ends[self.ends.len() - 1]
    }
    pub fn resolve_tile_id(&self, elapsed_ms: u64) -> u32 {
        let phase = elapsed_ms % self.duration_ms();
        self.frames[self.ends.partition_point(|&end| end <= phase)].tile_id
    }
}

/// Immutable per-atlas loops. The CPU resolves a frame for each visible animated
/// instance. Static geometry and the atlas image survive frame changes.
pub type TileAnimationTable = std::collections::BTreeMap<u32, TileAnimation>;

pub fn tile_animation_table(
    set: &nara_asset::tilemap::TileSetAsset,
) -> Result<TileAnimationTable, nara_asset::tilemap::TileSetAssetError> {
    use nara_asset::tilemap::{TileSetAssetError, validate_tile_animations};
    validate_tile_animations(&set.animations, set.tiles.len())?;
    let mut table = TileAnimationTable::new();
    for sequence in &set.animations {
        let frames = sequence
            .frames
            .iter()
            .map(|frame| TileAnimationFrame {
                tile_id: u32::from(frame.tile_id),
                duration_ms: frame.duration_ms,
            })
            .collect::<Vec<_>>();
        let clip = TileAnimation::new(frames)
            .map_err(|_| TileSetAssetError::InvalidAnimation("invalid playback sequence"))?;
        table.insert(u32::from(sequence.tile_id), clip);
    }
    Ok(table)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_and_wraps_uneven_frame_boundaries() {
        let frame = |tile_id, duration_ms| TileAnimationFrame {
            tile_id,
            duration_ms,
        };
        assert_eq!(TileAnimation::new([]), Err(TileAnimationError::Empty));
        assert_eq!(
            TileAnimation::new([frame(1, 5), frame(2, 0)]),
            Err(TileAnimationError::ZeroDuration(1))
        );
        let clip = TileAnimation::new([frame(4, 5), frame(7, 12), frame(3, 3)]).unwrap();
        assert_eq!(clip.duration_ms(), 20);
        assert_eq!(
            [0, 4, 5, 16, 17, 19, 20, 45, u64::MAX].map(|t| clip.resolve_tile_id(t)),
            [4, 4, 7, 7, 3, 3, 4, 7, 7]
        );
    }
}
