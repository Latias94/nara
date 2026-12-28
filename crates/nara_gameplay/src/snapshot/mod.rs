use crate::*;

pub fn capture_snapshot(_state: &GameplayState) -> Result<GameplaySnapshot, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn restore_snapshot(
    _catalog: &GameplayCatalogAsset,
    _snapshot: &GameplaySnapshot,
) -> Result<GameplayState, GameplayError> {
    Err(GameplayError::InvalidState)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameplaySnapshot {
    pub binding: ContentBinding,
    pub records: Vec<u8>,
}
