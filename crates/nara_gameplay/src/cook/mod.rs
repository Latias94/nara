use crate::*;

pub fn compile_ron(_source: &str) -> Result<Vec<u8>, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn compile_catalog(_spec: &GameplayCatalogSpec) -> Result<GameplayCatalogAsset, GameplayError> {
    Err(GameplayError::InvalidState)
}
