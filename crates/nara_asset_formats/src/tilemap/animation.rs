use super::{MAX_TILESET_TILES, TileSetAssetError};
use TileSetAssetError::InvalidAnimation;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct TileAnimationFrame {
    pub tile_id: u16,
    pub duration_ms: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
pub struct TileAnimationSequence {
    pub tile_id: u16,
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "super::source::bounded_list::<_, _, MAX_TILESET_TILES>")
    )]
    pub frames: Vec<TileAnimationFrame>,
}

/// Validates animation IDs, frame bounds and durations against the tile count.
pub fn validate_tile_animations(
    sequences: &[TileAnimationSequence],
    count: usize,
) -> Result<(), TileSetAssetError> {
    let mut seen = std::collections::BTreeSet::new();
    let mut budget = MAX_TILESET_TILES;
    for sequence in sequences {
        if usize::from(sequence.tile_id) >= count || !seen.insert(sequence.tile_id) {
            return Err(InvalidAnimation("invalid or duplicate base tile"));
        }
        budget = budget
            .checked_sub(sequence.frames.len())
            .ok_or(InvalidAnimation("too many frames"))?;
        if sequence.frames.is_empty()
            || sequence
                .frames
                .iter()
                .any(|frame| frame.duration_ms == 0 || usize::from(frame.tile_id) >= count)
        {
            return Err(InvalidAnimation(
                "empty clip, zero duration or invalid frame tile",
            ));
        }
    }
    Ok(())
}
