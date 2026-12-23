use nara_asset::{AssetResolver, image::ImageColorSpace};
use nara_reflect::{ComponentTypeId, PackedU16};
use nara_render_2d::{
    lighting::{ExtractedLightOccluder2d, TilemapOccluder2d, capture_lighting_2d},
    material::SamplerDescriptor,
    tilemap::{TileAtlasLayout, TileSetAsset},
};
use nara_render_data::{
    DirectionalLight2d, Emissive2d, LightBlendMode2d, LightInfluence2d, LightMaskChannel2d,
    LightOccluderOptions2d, LightReceiver2d, LightSurface2d, LightTransmittance2d, LightZRange2d,
    LightingRaster2d, LightingSnap2d, LocalLightOptics2d, Msaa2d, SelfShadow2d,
    TilemapOccluderSource2d,
};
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
        scene.world().get::<T>(scene.entities[&row.id]),
        row.typed::<T>().unwrap().as_ref(),
        "{}",
        T::COMPONENT_ID
    );
}

#[test]
fn tier1_lighting_components_follow_incremental_edits_and_visibility() {
    let [light_id, wall_id] = [440, 441].map(entity_id);
    let mut wall = sprite_entity(wall_id, 0, None);
    wall.set(&Transform::from_xy(12.0, 0.0)).unwrap();
    wall.set(&LightOccluder2d::rect(Vec2::new(16.0, 8.0)))
        .unwrap();
    let mut doc = document(vec![SceneEntity::new(light_id, "Key"), wall]);
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let rebuilds = scene.full_rebuilds();

    let light = &mut doc.entities[0];
    light
        .set(&DirectionalLight2d::default().with_intensity(2.0))
        .unwrap();
    light
        .set(&PointLight2d::default().with_intensity(1.0))
        .unwrap();
    let mut influence = LightInfluence2d {
        light_mask: 4,
        shadow_cull_mask: 8,
        z_range: Some(LightZRange2d {
            min: -2.0,
            max: 3.0,
        }),
        blend_mode: LightBlendMode2d::Mix,
        mix_weight: 0.75,
        order: 6,
        mask_channel: LightMaskChannel2d::G,
    };
    light.set(&influence).unwrap();
    light
        .set(&LocalLightOptics2d {
            height: Some(8.0),
            falloff_exponent: 4.0,
            ..Default::default()
        })
        .unwrap();
    let wall = &mut doc.entities[1];
    wall.set(&LightOccluderOptions2d {
        occluder_mask: 8,
        self_shadow: SelfShadow2d::ExcludeOwner,
        trim_scale: 0.5,
        top: Some(5.0),
    })
    .unwrap();
    wall.set(&LightReceiver2d {
        light_mask: 4,
        receives_shadows: false,
        height: 2.0,
    })
    .unwrap();
    wall.set(&LightSurface2d {
        normal_scale: 0.5,
        specular: Color::WHITE,
        roughness: 0.25,
        ..Default::default()
    })
    .unwrap();
    wall.set(&Emissive2d {
        color: Color::rgb(0.2, 0.5, 0.8),
        intensity: 2.0,
        ..Default::default()
    })
    .unwrap();
    wall.set(&LightTransmittance2d {
        opacity: 0.75,
        tint: Color::rgb(0.2, 0.8, 0.4),
        reference_thickness: 4.0,
    })
    .unwrap();
    update_rows(&mut scene, &doc, &assets, vec![light_id, wall_id]);
    assert_eq!(scene.full_rebuilds(), rebuilds);

    assert_synced::<DirectionalLight2d>(&scene, &doc.entities[0]);
    assert_synced::<LightInfluence2d>(&scene, &doc.entities[0]);
    assert_synced::<LocalLightOptics2d>(&scene, &doc.entities[0]);
    assert_synced::<LightReceiver2d>(&scene, &doc.entities[1]);
    assert_synced::<LightOccluderOptions2d>(&scene, &doc.entities[1]);
    assert_synced::<LightSurface2d>(&scene, &doc.entities[1]);
    assert_synced::<Emissive2d>(&scene, &doc.entities[1]);
    assert_synced::<LightTransmittance2d>(&scene, &doc.entities[1]);
    let capture = capture_lighting_2d(scene.world()).unwrap();
    assert_eq!(capture.directional_lights().len(), 1);
    assert_eq!(capture.stats().bvh_occluders.applied, 1);
    let blocker = ExtractedLightOccluder2d::for_entity(scene.world(), scene.entities[&wall_id])
        .expect("visible wall contour");
    assert_eq!(blocker.min, Vec2::new(8.0, -2.0));
    assert_eq!(blocker.max, Vec2::new(16.0, 2.0));
    let mut overlay = OverlayFrame::default();
    scene.append_light_occluder(wall_id, &mut overlay);
    let points = blocker.vertices().collect::<Vec<_>>();
    assert_eq!(overlay.primitives.len(), points.len());
    for (index, edge) in overlay.primitives.iter().enumerate() {
        assert!(matches!(edge, OverlayPrimitive::Line { from, to, .. }
            if *from == points[index] && *to == points[(index + 1) % points.len()]));
    }

    assert!(!scene.sync_hidden(&[wall_id].into()).unwrap());
    assert_eq!(
        capture_lighting_2d(scene.world())
            .unwrap()
            .stats()
            .bvh_occluders
            .applied,
        0
    );
    assert!(!scene.sync_hidden(&[light_id].into()).unwrap());
    assert!(capture_lighting_2d(scene.world()).is_none_or(|capture| {
        capture.directional_lights().is_empty() && capture.point_lights().is_empty()
    }));
    assert!(!scene.sync_hidden(&Default::default()).unwrap());

    influence.order = -2;
    doc.entities[0].set(&influence).unwrap();
    update_rows(&mut scene, &doc, &assets, vec![light_id]);
    assert_synced::<LightInfluence2d>(&scene, &doc.entities[0]);
    for component in [
        DirectionalLight2d::COMPONENT_ID,
        LightInfluence2d::COMPONENT_ID,
        LocalLightOptics2d::COMPONENT_ID,
    ] {
        doc.entities[0]
            .components
            .remove(&ComponentTypeId::new(component));
    }
    for component in [
        LightReceiver2d::COMPONENT_ID,
        LightOccluderOptions2d::COMPONENT_ID,
        LightSurface2d::COMPONENT_ID,
        Emissive2d::COMPONENT_ID,
        LightTransmittance2d::COMPONENT_ID,
    ] {
        doc.entities[1]
            .components
            .remove(&ComponentTypeId::new(component));
    }
    update_rows(&mut scene, &doc, &assets, vec![light_id, wall_id]);
    assert_eq!(scene.full_rebuilds(), rebuilds);
    assert_synced::<DirectionalLight2d>(&scene, &doc.entities[0]);
    assert_synced::<LightInfluence2d>(&scene, &doc.entities[0]);
    assert_synced::<LocalLightOptics2d>(&scene, &doc.entities[0]);
    assert_synced::<LightReceiver2d>(&scene, &doc.entities[1]);
    assert_synced::<LightOccluderOptions2d>(&scene, &doc.entities[1]);
    assert_synced::<LightSurface2d>(&scene, &doc.entities[1]);
    assert_synced::<Emissive2d>(&scene, &doc.entities[1]);
    assert_synced::<LightTransmittance2d>(&scene, &doc.entities[1]);
    assert!(
        capture_lighting_2d(scene.world())
            .unwrap()
            .directional_lights()
            .is_empty()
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
    let editor_camera = scene.camera;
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
            .get::<LightOccluder2d>(scene.entities[&id])
            .copied()
    };
    assert_eq!(extents(&scene), Some(explicit));

    doc.entities[0]
        .components
        .remove(&ComponentTypeId::new(LightOccluder2d::COMPONENT_ID));
    update_rows(&mut scene, &doc, &assets, vec![id]);
    assert_eq!(extents(&scene), Some(LightOccluder2d::default()));
}

#[test]
fn tilemap_shadow_hydration_tracks_cells_and_collision_only_tileset_reload() {
    let [sun_id, map_id] = [444, 445].map(entity_id);
    let [image_id, tileset_id] = [444, 445].map(asset_id);
    let mut assets = PreviewAssets::default();
    assets.images.insert(
        image_id,
        ImageAsset::from_png(PNG, ImageColorSpace::Srgb).unwrap(),
    );
    assets.tilesets.insert(
        tileset_id,
        TileSetAsset {
            animations: Vec::new(),
            image: image_id,
            layout: TileAtlasLayout::new(Vec2::splat(8.0), 2, 1).unwrap(),
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            tiles: vec![
                TileDefinition {
                    solid: true,
                    ..Default::default()
                },
                TileDefinition {
                    solid: true,
                    one_way: true,
                    ..Default::default()
                },
            ],
            terrains: Vec::new(),
            rules: Vec::new(),
        },
    );

    let mut sun = SceneEntity::new(sun_id, "Sun");
    sun.set(&DirectionalLight2d::default()).unwrap();
    let mut tilemap = SceneEntity::new(map_id, "Wall tiles");
    let mut source = TilemapSource {
        tileset: tileset_id,
        tile_size: Vec2::splat(8.0),
        width: 2,
        height: 1,
        origin_x: 1,
        origin_y: 0,
        layer: 0,
        cells: PackedU16(vec![1, 2]),
    };
    tilemap.set(&source).unwrap();
    tilemap.set(&TilemapOccluderSource2d).unwrap();
    tilemap
        .set(&LightSurface2d {
            specular: Color::WHITE,
            ..Default::default()
        })
        .unwrap();
    tilemap
        .set(&LightOccluderOptions2d {
            trim_scale: 0.5,
            ..Default::default()
        })
        .unwrap();
    let mut doc = document(vec![sun, tilemap]);
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, None).unwrap();
    let entity = scene.entities[&map_id];
    assert_synced::<TilemapOccluderSource2d>(&scene, &doc.entities[1]);
    assert!(scene.world().get::<TilemapOccluder2d>(entity).is_none());
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert_synced::<LightSurface2d>(&scene, &doc.entities[1]);
    assert!(scene.world().get::<TilemapOccluder2d>(entity).is_some());
    let bounds = |scene: &PreviewScene| {
        capture_lighting_2d(scene.world())
            .unwrap()
            .occluders()
            .iter()
            .map(|caster| (caster.min, caster.max))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        bounds(&scene),
        [(Vec2::new(8.0, 0.0), Vec2::new(16.0, 8.0))]
    );
    assert!(!scene.sync_hidden(&[map_id].into()).unwrap());
    assert!(bounds(&scene).is_empty());
    assert!(!scene.sync_hidden(&Default::default()).unwrap());

    source.cells.0.swap(0, 1);
    doc.entities[1].set(&source).unwrap();
    update_rows(&mut scene, &doc, &assets, vec![map_id]);
    assert_eq!(
        bounds(&scene),
        [(Vec2::new(16.0, 0.0), Vec2::new(24.0, 8.0))]
    );

    scene.install_document(&doc, Some(&assets)).unwrap();
    assets.tilesets.get_mut(&tileset_id).unwrap().tiles[0].solid = false;
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert_eq!(scene.entities[&map_id], entity);
    assert!(bounds(&scene).is_empty());
    assets.tilesets.get_mut(&tileset_id).unwrap().tiles[0].solid = true;
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert_eq!(bounds(&scene).len(), 1);

    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(TilemapOccluderSource2d::COMPONENT_ID));
    update_rows(&mut scene, &doc, &assets, vec![map_id]);
    assert!(scene.world().get::<Tilemap>(entity).is_some());
    assert!(scene.world().get::<TilemapOccluder2d>(entity).is_none());
    assert!(bounds(&scene).is_empty());

    doc.entities[1].set(&TilemapOccluderSource2d).unwrap();
    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(TilemapSource::COMPONENT_ID));
    update_rows(&mut scene, &doc, &assets, vec![map_id]);
    assert_synced::<TilemapOccluderSource2d>(&scene, &doc.entities[1]);
    assert!(scene.world().get::<Tilemap>(entity).is_none());
    assert!(scene.world().get::<TilemapOccluder2d>(entity).is_none());
}

#[test]
fn cookie_and_surface_products_publish_and_reload_without_changing_authored_slots() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let [cookie, normal, specular, mask] = [446, 447, 448, 449].map(asset_id);
    write_image(root, "assets/cookie.png", cookie, PNG);
    write_image(root, "assets/normal.png", normal, PNG);
    write_image(root, "assets/specular.png", specular, PNG);
    let id = entity_id(446);
    let mut row = sprite_entity(id, 0, None);
    row.set(&PointLight2d::default()).unwrap();
    let mut optics = LocalLightOptics2d {
        cookie: Some(cookie.into()),
        ..Default::default()
    };
    let surface = LightSurface2d {
        normal_map: Some(normal.into()),
        specular_roughness_map: Some(specular.into()),
        mask_map: Some(mask.into()),
        ..Default::default()
    };
    row.set(&optics).unwrap();
    row.set(&surface).unwrap();
    let mut doc = document(vec![row]);
    let source = DirAssetSource::new(root).unwrap();
    let load = |doc: &SceneDocument, previous: &PreviewAssets| {
        PreviewAssets::load(doc, &source, &scan(root), previous).unwrap()
    };
    let pending = load(&doc, &PreviewAssets::default());
    assert_eq!(
        pending.errors.keys().copied().collect::<Vec<_>>(),
        [AssetProductRef::primary(mask)]
    );
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&pending)).unwrap();
    let resolve = |scene: &PreviewScene, id: AssetId| {
        AssetResolver::<ImageAsset>::resolve(scene.world(), Some(&AssetSlot::from(id)))
            .value
            .map(ImageAsset::content_hash)
    };
    for id in [cookie, normal, specular] {
        assert!(resolve(&scene, id).is_some());
    }
    assert_eq!(resolve(&scene, mask), None);
    assert_synced::<LocalLightOptics2d>(&scene, &doc.entities[0]);
    assert_synced::<LightSurface2d>(&scene, &doc.entities[0]);

    assert!(!scene.sync_hidden(&[id].into()).unwrap());
    optics.falloff_exponent = 3.0;
    doc.entities[0].set(&optics).unwrap();
    update_rows(&mut scene, &doc, &pending, vec![id]);
    assert_synced::<LocalLightOptics2d>(&scene, &doc.entities[0]);
    doc.entities[0]
        .components
        .remove(&ComponentTypeId::new(LightSurface2d::COMPONENT_ID));
    update_rows(&mut scene, &doc, &pending, vec![id]);
    assert_synced::<LightSurface2d>(&scene, &doc.entities[0]);
    doc.entities[0].set(&surface).unwrap();
    update_rows(&mut scene, &doc, &pending, vec![id]);
    assert_synced::<LightSurface2d>(&scene, &doc.entities[0]);
    assert!(!scene.sync_hidden(&Default::default()).unwrap());

    write_image(root, "assets/mask.png", mask, PNG);
    let ready = load(&doc, &pending);
    assert!(ready.errors.is_empty());
    scene.install_document(&doc, Some(&ready)).unwrap();
    assert!(resolve(&scene, mask).is_some());
    let original_cookie = resolve(&scene, cookie);
    fs::write(root.join("assets/cookie.png"), b"partial image edit").unwrap();
    let corrupt = load(&doc, &ready);
    assert!(
        corrupt
            .errors
            .contains_key(&AssetProductRef::primary(cookie))
    );
    scene.install_document(&doc, Some(&corrupt)).unwrap();
    assert_eq!(resolve(&scene, cookie), original_cookie);
    let changed = nara_render_host::encode_rgba8_png(1, 1, &[255, 64, 32, 128]).unwrap();
    fs::write(root.join("assets/cookie.png"), changed).unwrap();
    let reloaded = load(&doc, &corrupt);
    assert!(reloaded.errors.is_empty());
    scene.install_document(&doc, Some(&reloaded)).unwrap();
    let reloaded_cookie = resolve(&scene, cookie);
    assert!(reloaded_cookie.is_some());
    assert_ne!(reloaded_cookie, original_cookie);
    assert_synced::<LocalLightOptics2d>(&scene, &doc.entities[0]);
    assert_synced::<LightSurface2d>(&scene, &doc.entities[0]);

    let indexed = scan(root);
    for path in ["assets/cookie.png", "assets/mask.png"] {
        fs::remove_file(root.join(path)).unwrap();
        fs::remove_file(root.join(format!("{path}.meta"))).unwrap();
    }
    let before_rescan = PreviewAssets::load(&doc, &source, &indexed, &reloaded).unwrap();
    scene.install_document(&doc, Some(&before_rescan)).unwrap();
    for id in [cookie, mask] {
        assert_eq!(resolve(&scene, id), None);
    }
    let deleted = load(&doc, &reloaded);
    scene.install_document(&doc, Some(&deleted)).unwrap();
    for id in [cookie, mask] {
        assert_eq!(resolve(&scene, id), None);
    }
    assert!(resolve(&scene, normal).is_some());
    assert_synced::<LocalLightOptics2d>(&scene, &doc.entities[0]);
    assert_synced::<LightSurface2d>(&scene, &doc.entities[0]);

    for component in [
        LocalLightOptics2d::COMPONENT_ID,
        LightSurface2d::COMPONENT_ID,
    ] {
        doc.entities[0]
            .components
            .remove(&ComponentTypeId::new(component));
    }
    let removed = load(&doc, &deleted);
    scene.install_document(&doc, Some(&removed)).unwrap();
    assert_synced::<LocalLightOptics2d>(&scene, &doc.entities[0]);
    assert_synced::<LightSurface2d>(&scene, &doc.entities[0]);
    for id in [cookie, normal, specular, mask] {
        assert_eq!(resolve(&scene, id), None);
    }
}
