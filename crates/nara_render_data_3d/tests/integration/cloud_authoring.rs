use nara_asset::AssetProductRef;
use nara_core::{Vec2, Vec3};
use nara_ecs::World;
use nara_reflect::Schema;
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    AtmosphericSky3d, CloudWeatherMap3d, HeroCloudVolume3d, builtin_render_data_3d_schemas,
};
use nara_scene::spatial::Transform;

#[test]
fn cloud_weather_map_and_hero_cloud_use_v1_schemas() {
    fn round_trip<T: Schema + PartialEq + std::fmt::Debug>(value: T) {
        let schema = T::type_schema().unwrap();
        assert_eq!(schema.version().0, 1);
        assert!(builtin_render_data_3d_schemas().unwrap().contains(&schema));
        let authored = value.encode_component().unwrap();
        assert_eq!(T::decode_component((&authored).into()).unwrap(), value);
        #[cfg(feature = "cooked")]
        {
            let cooked = value.encode_postcard().unwrap();
            assert_eq!(T::decode_postcard(&cooked).unwrap(), value);
        }
    }
    round_trip(CloudWeatherMap3d {
        image: Some(AssetProductRef::from_bytes([8; 32]).unwrap().into()),
        world_extent: Vec2::new(6000.0, 4000.0),
        world_origin: Vec2::new(-2000.0, 1500.0),
        blend: 0.6,
    });
    let cloud = HeroCloudVolume3d {
        radii: Vec3::new(400.0, 950.0, 450.0),
        density: 2.8,
        billow_strength: 0.7,
        anvil_flatten: 0.9,
        silver_lining_boost: 1.5,
        render_layers: RenderLayers::layer(5),
        enabled: true,
    };
    round_trip(cloud);
    let mut world = World::new();
    assert!(world.spawn(cloud).contains::<Transform>());
    let mut sky = AtmosphericSky3d::noon();
    let clear = sky.encode_component().unwrap();
    sky.cloud_ibl.hero_lobes[0] = cloud.ibl_lobe(Vec3::new(-10.0, 650.0, 1500.0));
    assert_eq!(sky.encode_component().unwrap(), clear);
}

#[test]
fn cloud_authoring_rejects_invalid_dimensions() {
    for world_extent in [
        Vec2::new(0.009, 1.0),
        Vec2::new(1.0, f32::INFINITY),
        Vec2::new(f32::NAN, 1.0),
    ] {
        let map = CloudWeatherMap3d {
            world_extent,
            ..Default::default()
        };
        assert!(map.encode_component().is_err(), "{world_extent:?}");
        #[cfg(feature = "cooked")]
        assert!(map.encode_postcard().is_err(), "{world_extent:?}");
    }
    for radii in [
        Vec3::new(1.0, 0.0, 1.0),
        Vec3::new(-1.0, 1.0, 1.0),
        Vec3::new(1.0, 1.0, f32::NAN),
    ] {
        let cloud = HeroCloudVolume3d {
            radii,
            ..Default::default()
        };
        assert!(cloud.encode_component().is_err(), "{radii:?}");
        #[cfg(feature = "cooked")]
        assert!(cloud.encode_postcard().is_err(), "{radii:?}");
    }
    assert!(
        CloudWeatherMap3d {
            world_extent: Vec2::splat(0.01),
            ..Default::default()
        }
        .encode_component()
        .is_ok()
    );
}
