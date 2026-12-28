use crate::*;

pub fn simulation_digest(_state: &GameplayState) -> Result<[u8; 32], GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn export_portable(_state: &GameplayState) -> Result<Vec<u8>, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn import_portable(
    _catalog: &GameplayCatalogAsset,
    _bytes: &[u8],
) -> Result<GameplayState, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub const PORTABLE_SECTION_ID: &str = "nara.gameplay.state.v1";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameplayCheckpoint {
    pub state: GameplayState,
}

#[derive(nara_ecs::Component, Clone, Debug)]
pub struct GameplayCheckpointHook;
