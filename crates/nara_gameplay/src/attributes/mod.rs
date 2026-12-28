use crate::*;

pub fn evaluate(
    _spec: &AttributeSpec,
    _base: GameplayValue,
    _modifiers: &[AppliedModifier],
) -> Result<GameplayValue, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn recompute(
    _catalog: &GameplayCatalogAsset,
    _actor: &mut GameplayActor,
) -> Result<(), GameplayError> {
    Err(GameplayError::InvalidState)
}
