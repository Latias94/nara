use nara_scene::bridge::{
    RuntimeBridgeLimits, RuntimeBridgeSession,
    live::{
        LiveReceiptLimits, LiveSampleStamp, SamplePhase, execute_live_bridge_json_observed,
        execute_live_bridge_postcard_observed, observe_live_startup,
    },
};
use nara_window::winit::supervised::{
    DevFrameEncoding, LiveBridgePlugin as WindowLiveBridgePlugin, LiveSamplePhase,
};

/// Scene-backed Live Play bridge for a native supervised runner. Grants are game-owned.
#[derive(Clone, Copy, Debug, Default)]
pub struct LiveBridgePlugin;

impl nara_app::Plugin for LiveBridgePlugin {
    fn declaration() -> &'static nara_app::PluginDeclaration {
        WindowLiveBridgePlugin::declaration()
    }

    fn build(&self, app: &mut nara_app::App) -> Result<(), nara_app::PluginError> {
        WindowLiveBridgePlugin::new(
            |world, epoch| {
                Ok(RuntimeBridgeSession::open_live(
                    world,
                    epoch,
                    RuntimeBridgeLimits::default(),
                    LiveReceiptLimits::default(),
                )?)
            },
            |world, boundary, encoding, bytes| {
                let stamp = LiveSampleStamp {
                    session_epoch: boundary.session_epoch,
                    control_gen: boundary.control_gen,
                    fixed_tick: boundary.fixed_tick,
                    sample_phase: match boundary.sample_phase {
                        LiveSamplePhase::PreFixed => SamplePhase::PreFixed,
                        LiveSamplePhase::PostFixed => SamplePhase::PostFixed,
                        LiveSamplePhase::Paused => SamplePhase::Paused,
                        LiveSamplePhase::PostPresent => SamplePhase::PostPresent,
                    },
                };
                Ok(match encoding {
                    DevFrameEncoding::Json => {
                        execute_live_bridge_json_observed(world, stamp, bytes)?
                    }
                    DevFrameEncoding::Binary => {
                        execute_live_bridge_postcard_observed(world, stamp, bytes)?
                    }
                })
            },
        )
        .with_observer(observe_live_startup)
        .build(app)
    }
}
