use crate::*;

pub fn plan_tick(
    _catalog: &GameplayCatalogAsset,
    _state: &GameplayState,
    _input: &GameplayTickInput,
) -> Result<TickPlan, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn commit_tick(
    _state: &mut GameplayState,
    _plan: TickPlan,
) -> Result<GameplayTickOutput, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn step_tick(
    catalog: &GameplayCatalogAsset,
    state: &mut GameplayState,
    input: &GameplayTickInput,
) -> Result<GameplayTickOutput, GameplayError> {
    let plan = plan_tick(catalog, state, input)?;
    commit_tick(state, plan)
}
