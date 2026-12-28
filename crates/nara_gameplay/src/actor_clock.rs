use crate::*;

pub fn advance_clock(_clock: &mut ActorClock) -> Result<ActorStep, GameplayError> {
    Err(GameplayError::InvalidState)
}
