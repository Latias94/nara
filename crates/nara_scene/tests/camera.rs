#![cfg(feature = "authoring")]

use nara_core::Color;
use nara_scene::{authoring::SceneDocument, components::Camera2dSource};

#[path = "support/camera.rs"]
mod fixture;
use fixture::SCENE;

#[test]
fn camera_defaults_and_linear_clear_round_trip_through_ron() {
    let document = SceneDocument::parse(SCENE).unwrap();
    assert_eq!(
        document.entities[0].typed::<Camera2dSource>().unwrap(),
        Some(Camera2dSource::default())
    );
    assert_eq!(
        document.entities[1].typed::<Camera2dSource>().unwrap(),
        Some(Camera2dSource {
            viewport_height: 180.0,
            clear_color: Some(Color::rgba(0.25, 0.5, 0.75, 1.0)),
            order: -2,
            active: false,
        })
    );
    let compact = document.to_ron().unwrap();
    assert!(compact.contains(r#""nara.Camera2dSource": ()"#));
    assert_eq!(SceneDocument::parse(&compact).unwrap(), document);
    assert!(SceneDocument::parse(&SCENE.replace("180.0", "0.0")).is_err());
}
