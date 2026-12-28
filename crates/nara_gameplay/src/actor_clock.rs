use crate::*;

pub fn advance_clock(clock: &mut ActorClock) -> Result<ActorStep, GameplayError> {
    let remaining = clock.remaining.max(clock.pending_freeze);
    let step = if remaining.0 > 0 {
        clock.remaining = TickSpan(remaining.0 - 1);
        ActorStep::Frozen
    } else {
        clock.tick.0 = clock.tick.0.checked_add(1).ok_or(GameplayError::Overflow)?;
        ActorStep::Advance
    };
    clock.pending_freeze = TickSpan(0);
    Ok(step)
}
