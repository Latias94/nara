use nara_animation::AnimationPlugin;
use nara_app::App;
use nara_asset::{AssetPlugin, add_asset};
use nara_scene::spatial::SpatialPlugin;
use std::time::Duration;

#[test]
fn nonfinite_scrub_does_not_move_the_committed_playhead() {
    use nara_animation::timeline::{
        TimelineAsset, TimelinePlaybackError, TimelinePlayer, TimelinePlugin,
    };
    let mut app = App::new();
    app.add_plugins((AssetPlugin, AnimationPlugin, TimelinePlugin, SpatialPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let h = add_asset(world, TimelineAsset::new(1., vec![]).unwrap()).unwrap();
    let mut player = TimelinePlayer::new(h);
    player.pause();
    let owner = world.spawn(player).id();
    for t in [0.25, f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.75] {
        app.world_mut()
            .unwrap()
            .get_mut::<TimelinePlayer>(owner)
            .unwrap()
            .seek(t, true);
        app.update_with_delta(Duration::from_millis(10)).unwrap();
        let player = app.world().get::<TimelinePlayer>(owner).unwrap();
        if t.is_finite() {
            assert_eq!(player.position_secs(), t);
            assert!(player.error().is_none());
        } else {
            assert_eq!(player.position_secs(), 0.25);
            assert!(matches!(
                player.error(),
                Some(TimelinePlaybackError::NonFiniteClock)
            ));
        }
    }
}
