#![cfg(all(
    feature = "2d",
    feature = "3d",
    any(target_os = "linux", target_os = "macos", windows)
))]

mod authored_hot_reload;
#[cfg(feature = "baozi-importer")]
mod baozi_delivery;
mod delivery_material_uv;
#[cfg(feature = "baozi-importer")]
mod geometry_cook;
mod heightfield_delivery;
#[cfg(feature = "baozi-importer")]
mod import_cache_sharing;
mod preview_dependencies;
mod tier2_material_delivery;

use std::{
    thread,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::AssetStates;

fn update_until(
    app: &mut App,
    delta: Option<Duration>,
    timeout: Duration,
    description: &str,
    mut ready: impl FnMut(&App) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        match delta {
            Some(delta) => app.update_with_delta(delta),
            None => app.update(),
        }
        .unwrap();
        if ready(app) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{description}: {:?}",
            app.world().get_resource::<AssetStates>()
        );
        // The app observes external filesystem batches and worker results on its next update.
        thread::sleep(Duration::from_millis(2));
    }
}
