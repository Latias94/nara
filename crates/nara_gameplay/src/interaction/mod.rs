use crate::*;

pub fn plan_interactions(
    _catalog: &GameplayCatalogAsset,
    _state: &GameplayState,
    _frame: &InteractionFrame,
) -> Result<InteractionPlan, GameplayError> {
    Err(GameplayError::InvalidState)
}
