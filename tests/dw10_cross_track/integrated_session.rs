use super::{
    cloud_conflict, fixture::Game, media_clock, overlay_pause, rollback_achievement, telemetry,
};
use nara_app::SessionPauseMode;

pub fn run(mode: SessionPauseMode, during_cutscene: impl FnOnce(&mut Game)) {
    let mut game = Game::new(mode);
    rollback_achievement::offline_victory(&mut game);
    telemetry::correlate(&mut game);
    media_clock::start(&mut game);
    during_cutscene(&mut game);
    overlay_pause::interrupt(&mut game);
    assert_eq!(game.sdk.physical_attempts(), 0);
    rollback_achievement::reconnect(&mut game);
    cloud_conflict::resolve(&mut game);
    telemetry::parity(&mut game);
    media_clock::recover(&mut game);
}

#[test]
fn victory_to_cloud_single_player() {
    run(SessionPauseMode::SinglePlayer, |_| {});
}

#[test]
fn victory_to_cloud_multiplayer() {
    run(SessionPauseMode::MultiplayerKeepSim, |_| {});
}
