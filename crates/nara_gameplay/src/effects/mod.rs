use crate::*;

pub fn apply_effect(
    _catalog: &GameplayCatalogAsset,
    _state: &mut GameplayState,
    _source: ActorKey,
    _target: ActorKey,
    _effect: &EffectId,
) -> Result<Option<EffectInstanceId>, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn expire(
    _catalog: &GameplayCatalogAsset,
    _state: &mut GameplayState,
    _output: &mut GameplayTickOutput,
) -> Result<(), GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn periodic(
    _catalog: &GameplayCatalogAsset,
    _state: &mut GameplayState,
    _output: &mut GameplayTickOutput,
) -> Result<(), GameplayError> {
    Err(GameplayError::InvalidState)
}
