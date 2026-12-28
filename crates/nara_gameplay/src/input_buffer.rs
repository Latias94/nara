use crate::*;

pub fn ingest(
    _state: &mut GameplayState,
    _frame: &GameplayInputFrame,
    _ttl: NonZeroTickSpan,
) -> Result<(), GameplayError> {
    Err(GameplayError::InvalidState)
}

pub fn consume(
    _buffer: &mut GameplayInputBuffer,
    _actor: ActorKey,
    _token: InputToken,
) -> Result<BufferedIntent, GameplayError> {
    Err(GameplayError::InvalidState)
}
