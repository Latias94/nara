use crate::*;

pub fn plan_transition(
    _catalog: &GameplayCatalogAsset,
    _state: &GameplayState,
    _request: &TransitionRequest,
) -> Result<TransitionPlan, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn commit_transition(
    _catalog: &GameplayCatalogAsset,
    _state: &mut GameplayState,
    _plan: TransitionPlan,
) -> Result<TransitionOutcome, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn advance(
    _ability: &AbilitySpec,
    _attack: &mut ActiveAttack,
    _ticks: TickSpan,
) -> Result<Vec<GameplayEvent>, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn sample_hits(
    _catalog: &GameplayCatalogAsset,
    _state: &GameplayState,
    _frame: &CombatFrame,
) -> Result<HitBatch, GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn resolve_hits(
    _state: &mut GameplayState,
    _batch: &HitBatch,
    _output: &mut GameplayTickOutput,
) -> Result<(), GameplayError> {
    Err(GameplayError::InvalidState)
}
