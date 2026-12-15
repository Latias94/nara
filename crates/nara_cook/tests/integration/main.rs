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

#[test]
fn source_inspection_skips_binary_leaf_but_cook_still_validates_it() {
    use nara_cook::{
        delivery::cook_project,
        process::ProjectTrust,
        project::AuthoringSession,
        source::{Cancelled, inspection_catalog},
    };
    use std::{fs, sync::atomic::AtomicBool};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let id = "0193f300-657f-7000-8000-000000000101";
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join("assets/test.png"), b"deliberately invalid PNG").unwrap();
    fs::write(
        root.join("assets/test.png.meta"),
        format!("AssetMeta(id: \"{id}\", importer: \"nara.image\", settings: ())"),
    )
    .unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname='Fixture'\nversion='0.1.0'\n[delivery]\nassets=['{id}']\n"),
    )
    .unwrap();
    let session = AuthoringSession::open(root).unwrap();
    let index = session.inspect().unwrap();
    let catalog = inspection_catalog(root, &mut Vec::new()).unwrap();
    let profile = session.manifest().delivery.as_ref();
    let report = index.delivery_dependencies(profile, &[], Some(&catalog));
    assert!(report.diagnostics.is_empty(), "{:?}", report.diagnostics);
    assert!(matches!(
        index.delivery_dependencies_cancellable(
            profile,
            &[],
            Some(&catalog),
            Some(&AtomicBool::new(true))
        ),
        Err(Cancelled)
    ));
    let error = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(error.to_string().contains("test.png"), "{error}");
}
