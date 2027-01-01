use super::*;
use nara::asset::AssetResolver;

#[test]
fn groves_share_wind_records_and_replace_both_parts_at_96_metres() -> DemoResult {
    let mut app = App::new();
    app.add_plugin(AssetPlugin)?;
    let world = app.world_mut()?;
    spawn_trees(world, &build_heightfield()?)?;

    assert_eq!(world.query::<&MultiMesh3d>().iter(world).count(), 10);
    let mut groves = std::collections::HashMap::new();
    for (parent, batch) in world.query::<(&ChildOf, &MultiMesh3d)>().iter(world) {
        groves
            .entry(parent.parent())
            .or_insert_with(Vec::new)
            .push(batch);
    }
    assert_eq!(groves.len(), 5);
    for mut parts in groves.into_values() {
        parts.sort_by_key(|batch| batch.lods.len());
        let [bark, canopy] = parts.as_slice() else {
            panic!("expected one bark and one canopy batch per grove");
        };
        assert_eq!(bark.max_distance, Some(96.0));
        assert_eq!(canopy.max_distance, None);
        assert_eq!(bark.lods.len(), 2);
        assert_eq!(canopy.lods.len(), 3);
        for batch in [bark, canopy] {
            assert_eq!(batch.lods[0].min_distance, 30.0);
            assert_eq!(batch.lods[1].min_distance, 62.0);
        }
        assert_eq!(bark.visible_instances(), canopy.visible_instances());
        let trees = canopy.visible_instances();
        assert_eq!(trees.len(), 10);
        for tree in trees {
            let [phase, sway, flutter, height] = tree.custom.to_array();
            assert!((0.0..=std::f32::consts::TAU).contains(&phase));
            assert!((0.25..=0.64).contains(&sway));
            assert!((0.055..=0.14).contains(&flutter));
            assert!(height > 0.0);
        }
        let terminal = &canopy.lods[2];
        assert_eq!(terminal.min_distance, 96.0);
        let material = AssetResolver::resolve(world, terminal.material.as_ref())
            .value
            .expect("published impostor material");
        let shader = material
            .custom_shader()
            .expect("impostor custom shader product");
        assert!(
            AssetResolver::resolve(
                world,
                Some(&nara::asset::AssetSlot::<Shader3dAsset>::Product(shader))
            )
            .value
            .is_some(),
            "published impostor shader must resolve under AssetPlugin"
        );
        assert_eq!(material.textures().count(), 2);
        for texture in material.textures() {
            let image = texture.resolve(world).expect("published impostor atlas");
            assert_eq!(image.extent(), ImageExtent::new(512, 512));
        }
    }
    let mut checked_textures = 0usize;
    for material in world.query::<&StandardMaterial>().iter(world) {
        let Some(asset) = AssetResolver::resolve(world, Some(&material.0)).value else {
            continue;
        };
        for texture in asset.textures() {
            assert!(
                texture.resolve(world).is_some(),
                "tree stock textures must resolve under AssetPlugin"
            );
            checked_textures += 1;
        }
    }
    assert!(
        checked_textures >= 15,
        "expected bark/normal/canopy textures across 5 groves"
    );
    Ok(())
}

#[test]
fn island_material_and_aerial_perspective_survive_origin_shift() -> DemoResult {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin)?;
    let world = app.world_mut()?;
    let field = Arc::new(build_heightfield()?);
    let island = spawn_terrain(world, &field)?;
    world.insert_resource(Island {
        heightfield: field,
        world_position: [0.0; 3],
    });
    spawn_atmosphere(world, RenderTarget::PrimaryWindow, Preset::Noon, false)?;
    let settings = world.get::<Terrain3d>(island).unwrap().settings.clone();
    assert_eq!(settings.steep_triplanar_start, 0.24);
    assert_eq!(settings.steep_triplanar_end, 0.54);
    assert_eq!(settings.macro_uv_scale, 0.012);
    assert_eq!(settings.macro_blend_strength, 0.22);
    assert!(
        settings
            .layers
            .iter()
            .all(|layer| layer.albedo_texture.is_some())
    );
    assert_eq!(settings.far_shadow_steps, 12);
    assert_eq!(settings.far_shadow_max_distance, 320.0);

    place_far_from_origin(world);
    world.resource_mut::<FloatingOriginSettings3d>().enabled = true;
    app.update_with_delta(std::time::Duration::ZERO)?;
    let world = app.world_mut()?;
    assert_eq!(
        world.resource::<WorldOriginOffset3d>().last_delta,
        Vec3::X * REBASE_METRES
    );
    assert_eq!(
        world.get::<Transform>(island).unwrap().translation,
        Vec3::ZERO
    );
    assert_eq!(world.get::<Terrain3d>(island).unwrap().settings, settings);
    assert_eq!(world.query::<&Fog3d>().iter(world).count(), 0);
    let fog = world.query::<&VolumetricFog3d>().single(world).unwrap();
    assert!(fog.enabled && fog.aerial_perspective.enabled);
    assert_eq!(fog.base_density, 0.0);
    assert_eq!(fog.max_distance, 160.0);
    assert_eq!(fog.grid_dimensions.0, [64, 36, 32]);
    assert_eq!(fog.aerial_perspective.horizon_blend_start, 0.0);
    assert_eq!(fog.aerial_perspective.horizon_blend_end, 0.16);
    assert_eq!(fog.aerial_perspective.horizon_blend_strength, 0.80);
    Ok(())
}
