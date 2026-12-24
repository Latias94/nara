use nara_reflect::ComponentTypeId;
use nara_render_data::{LightingRaster2d, LightingSnap2d, Msaa2d};
use nara_scene::components::CameraSource;

use super::*;

fn update_rows(
    scene: &mut PreviewScene,
    doc: &SceneDocument,
    assets: &PreviewAssets,
    updated: Vec<EntityUuid>,
) {
    scene
        .install_changes(
            doc,
            assets,
            &SceneChangeSet {
                updated,
                ..Default::default()
            },
        )
        .unwrap();
}

fn assert_synced<T: Component + Schema + PartialEq + std::fmt::Debug>(
    scene: &PreviewScene,
    row: &SceneEntity,
) {
    assert_eq!(
        scene.world().get::<T>(scene.entity(row.id).unwrap()),
        row.typed::<T>().unwrap().as_ref(),
        "{}",
        T::COMPONENT_ID
    );
}

#[test]
fn camera_ambient_and_raster_follow_the_same_visible_active_camera() {
    let [first_id, second_id, scene_id] = [442, 443, 444].map(entity_id);
    let mut first = SceneEntity::new(first_id, "Gameplay camera");
    first.set(&CameraSource::flat_2d()).unwrap();
    let scene_ambient = Lighting2d {
        ambient: Color::rgb(0.1, 0.2, 0.3),
    };
    let camera_ambient = Lighting2d {
        ambient: Color::rgb(0.5, 0.6, 0.7),
    };
    let mut ambient_row = SceneEntity::new(scene_id, "Scene ambient");
    ambient_row.set(&scene_ambient).unwrap();
    let mut second = SceneEntity::new(second_id, "Secondary camera");
    let mut source = CameraSource {
        order: 2,
        ..Default::default()
    };
    let raster = LightingRaster2d {
        snap: LightingSnap2d::WorldTexel {
            size: 2.0,
            origin: Vec2::splat(0.5),
        },
        msaa: Msaa2d::X4,
    };
    second.set(&source).unwrap();
    second.set(&raster).unwrap();
    second.set(&camera_ambient).unwrap();
    let mut doc = document(vec![first, second, ambient_row]);
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let editor_camera = scene.camera_2d();
    let settings = |scene: &PreviewScene| {
        (
            scene.world().get::<Lighting2d>(editor_camera).copied(),
            scene
                .world()
                .get::<LightingRaster2d>(editor_camera)
                .copied(),
        )
    };
    assert_synced::<LightingRaster2d>(&scene, &doc.entities[1]);
    assert_eq!(settings(&scene), (None, None));

    assert!(!scene.sync_hidden(&[first_id].into()).unwrap());
    assert_eq!(settings(&scene), (Some(camera_ambient), Some(raster)));
    assert!(!scene.sync_hidden(&Default::default()).unwrap());
    assert_eq!(settings(&scene), (None, None));

    source.order = 0;
    doc.entities[1].set(&source).unwrap();
    update_rows(&mut scene, &doc, &assets, vec![second_id]);
    assert_eq!(settings(&scene), (None, None));
    doc.entities[1]
        .set(&CameraSource {
            order: -10,
            ..CameraSource::pbr_3d()
        })
        .unwrap();
    update_rows(&mut scene, &doc, &assets, vec![second_id]);
    assert_eq!(settings(&scene), (None, None));
    source.order = -1;
    doc.entities[1].set(&source).unwrap();
    update_rows(&mut scene, &doc, &assets, vec![second_id]);
    assert_eq!(settings(&scene), (Some(camera_ambient), Some(raster)));
    source.enabled = false;
    doc.entities[1].set(&source).unwrap();
    update_rows(&mut scene, &doc, &assets, vec![second_id]);
    assert_eq!(settings(&scene), (None, None));
    assert!(!scene.sync_hidden(&[first_id].into()).unwrap());
    assert_eq!(settings(&scene), (Some(scene_ambient), None));
    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(LightingRaster2d::COMPONENT_ID));
    update_rows(&mut scene, &doc, &assets, vec![second_id]);
    assert_synced::<LightingRaster2d>(&scene, &doc.entities[1]);
}

#[test]
fn removing_explicit_occluder_extents_restores_shape_defaults() {
    let id = entity_id(445);
    let mut row = SceneEntity::new(id, "Wall");
    let explicit = LightOccluder2d::rect(Vec2::new(6.0, 10.0));
    row.set(&explicit).unwrap();
    row.set(&LightOccluderShape2d::Rect).unwrap();
    let mut doc = document(vec![row]);
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let extents = |scene: &PreviewScene| {
        scene
            .world()
            .get::<LightOccluder2d>(scene.entity(id).unwrap())
            .copied()
    };
    assert_eq!(extents(&scene), Some(explicit));

    doc.entities[0]
        .components
        .remove(&ComponentTypeId::new(LightOccluder2d::COMPONENT_ID));
    update_rows(&mut scene, &doc, &assets, vec![id]);
    assert_eq!(extents(&scene), Some(LightOccluder2d::default()));
}
