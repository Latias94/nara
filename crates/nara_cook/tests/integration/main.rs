#![cfg(any(target_os = "linux", target_os = "macos", windows))]

mod check;
#[cfg(all(feature = "2d", feature = "3d"))]
mod delivery;
#[cfg(feature = "delivery")]
mod fonts;
#[cfg(feature = "3d")]
mod graphs;
mod import_2d;
mod sprite_atlas;
#[cfg(feature = "delivery")]
mod streaming;

#[cfg(feature = "2d")]
#[path = "../fixtures/aseprite.rs"]
mod aseprite;
#[cfg(feature = "delivery")]
mod asset_identity;
#[cfg(all(feature = "2d", feature = "3d"))]
mod authored_hot_reload;
#[cfg(feature = "baozi-importer")]
#[cfg(all(feature = "2d", feature = "3d"))]
mod baozi_delivery;
#[cfg(feature = "3d")]
mod biome_cook;
#[cfg(all(feature = "2d", not(feature = "3d")))]
mod cook_2d;
#[cfg(all(feature = "2d", feature = "3d"))]
mod delivery_material_uv;
#[cfg(unix)]
#[cfg(feature = "delivery")]
mod external_companions;
#[cfg(feature = "delivery")]
mod external_validation;
#[cfg(feature = "delivery")]
mod gameplay_delivery;
#[cfg(feature = "baozi-importer")]
#[cfg(all(feature = "2d", feature = "3d"))]
mod geometry_cook;
#[cfg(all(feature = "2d", feature = "3d"))]
mod heightfield_delivery;
#[cfg(feature = "2d")]
mod hot_reload_2d;
#[cfg(all(feature = "2d", any(target_os = "linux", target_os = "macos", windows)))]
mod import_2d_pipeline;
#[cfg(feature = "baozi-importer")]
#[cfg(all(feature = "2d", feature = "3d"))]
mod import_cache_sharing;
#[cfg(all(feature = "2d", feature = "3d"))]
mod mobile_textures;
#[cfg(any(feature = "2d", feature = "3d"))]
mod nav_delivery;
#[cfg(any(feature = "2d", feature = "3d"))]
mod preview_dependencies;
#[cfg(feature = "spine2d")]
mod spine2d_hot_reload;
#[cfg(all(
    feature = "delivery",
    any(target_os = "linux", target_os = "macos", windows)
))]
mod sprite_delivery;
#[cfg(feature = "delivery")]
mod sprite_tools;
#[cfg(all(feature = "2d", feature = "3d"))]
mod tier2_material_delivery;

#[cfg(any(feature = "2d", feature = "3d"))]
use std::{
    thread,
    time::{Duration, Instant},
};

#[cfg(any(feature = "2d", feature = "3d"))]
use nara_app::App;
#[cfg(any(feature = "2d", feature = "3d"))]
use nara_asset::AssetStates;

#[cfg(any(feature = "2d", feature = "3d"))]
fn update_until(
    app: &mut App,
    delta: Option<Duration>,
    timeout: Duration,
    description: &str,
    mut ready: impl FnMut(&App) -> bool,
) {
    let mut delay = Duration::from_millis(1);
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
        thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = Duration::from_millis(2);
    }
}

#[cfg(any(feature = "2d", feature = "3d"))]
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
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='fixture'\nversion='0.1.0'\n",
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
    use nara_cook::source::InspectionMode;
    let validation = index
        .inspect_dependencies(
            profile,
            &[],
            Some(&catalog),
            InspectionMode::Validate,
            &mut || false,
        )
        .unwrap();
    assert!(
        validation
            .diagnostics
            .iter()
            .any(|d| d.message.contains("test.png"))
    );
    let check = nara_cook::check::check_project(root).unwrap();
    assert!(check.iter().any(|d| d.message.contains("test.png")));
    for catalog in [None, Some(catalog.as_ref())] {
        let mut count = 0;
        index
            .inspect_dependencies(
                profile,
                &[],
                catalog,
                InspectionMode::MetadataOnly,
                &mut || {
                    count += 1;
                    false
                },
            )
            .unwrap();
        assert!(count > 1);
        let mut polls = 0;
        assert!(matches!(
            index.inspect_dependencies(
                profile,
                &[],
                catalog,
                InspectionMode::MetadataOnly,
                &mut || {
                    polls += 1;
                    polls == count
                }
            ),
            Err(Cancelled)
        ));
    }
    let error = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(error.to_string().contains("test.png"), "{error}");
    fs::write(root.join("assets/test.png.meta"),format!(r#"AssetMeta(id: "{id}", importer: "nara.image", settings: (srgb:true, normal_map:true))"#)).unwrap();
    let report = session
        .inspect()
        .unwrap()
        .delivery_dependencies(profile, &[], Some(&catalog));
    assert!(
        report
            .diagnostics
            .iter()
            .any(|d| d.message.to_lowercase().contains("normal")),
        "{:?}",
        report.diagnostics
    );
}

#[cfg(feature = "web-export")]
#[test]
fn web_segment_budget_can_be_matched_by_delivery_callers() {
    use nara_asset::cooked::SegmentId;
    use nara_cook::delivery::{DeliveryError, WebSegmentBudgetError, WebSegmentLimit};
    let error = DeliveryError::from(std::io::Error::new(
        std::io::ErrorKind::FileTooLarge,
        WebSegmentBudgetError {
            segment: SegmentId(1),
            budget: WebSegmentLimit::Decode,
            bytes: 2,
            limit: 1,
            largest: "fixture".into(),
        },
    ));
    assert!(matches!(
        error.web_segment_budget(),
        Some(WebSegmentBudgetError {
            budget: WebSegmentLimit::Decode,
            ..
        })
    ));
}
