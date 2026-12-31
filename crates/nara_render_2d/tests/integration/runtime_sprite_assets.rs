use std::sync::Arc;

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetPlugin, Assets, NpakEntryKind, RuntimeAssetSource,
    cooked::{NpakArchive, NpakCompression, NpakInput, encode_npak},
};
use nara_core::AssetId;
use nara_render_2d::material::{Material2dAsset, Material2dBindingAsset, ShaderMaterial2d};
use nara_render_core::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};

const SHADER: &str = include_str!("../fixtures/sprite_hook.txt");
const COOKED_SHADER: &[u8] = SHADER.as_bytes();
#[path = "../fixtures/material.rs"]
mod fixture;
fn id(suffix: u128) -> AssetId {
    AssetId::try_from_uuid(uuid::Uuid::from_u128(
        0x0193_a100_1111_7000_8000_0000_0000_0000 | suffix,
    ))
    .unwrap()
}

fn image(red: u8) -> ImageAsset {
    ImageAsset::new(
        ImageExtent::new(1, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![red, 0, 0, 255],
    )
    .unwrap()
}

fn material(red: f32) -> Material2dAsset {
    Material2dAsset::from_cooked(&fixture::color(id(5), [red, 1., 1., 1.])).unwrap()
}
fn material_red(binding: &ShaderMaterial2d) -> f32 {
    f32::from_le_bytes(binding.uniform_bytes()[..4].try_into().unwrap())
}

fn archive(shader_kind: NpakEntryKind, shader: &[u8]) -> RuntimeAssetSource {
    let first_image = image(17).encode_cooked().unwrap();
    let second_image = image(42).encode_cooked().unwrap();
    let first_material = fixture::color(id(5), [0.25, 1., 1., 1.]);
    let second_material = fixture::color(id(5), [0.5, 1., 1., 1.]);
    let entries = [
        (id(1), NpakEntryKind::Image, first_image.as_slice()),
        (id(2), NpakEntryKind::Image, second_image.as_slice()),
        (id(3), NpakEntryKind::Material2d, first_material.as_slice()),
        (id(4), NpakEntryKind::Material2d, second_material.as_slice()),
        (id(5), shader_kind, shader),
    ]
    .map(|(id, kind, bytes)| NpakInput::new(id, kind, bytes, NpakCompression::None));
    let archive = NpakArchive::from_bytes(encode_npak(&entries).unwrap()).unwrap();
    RuntimeAssetSource::from_npak_archive(Arc::new(archive))
}

#[cfg(feature = "sprite-render")]
mod loader {
    use nara_asset::{AssetLoadError, AssetStates, cooked::NpakError, load_asset_sync};
    use nara_render_2d::{
        material::{CookedSpriteShaderError, Material2dAssetError, Material2dLoaderError},
        sprite_render::SpriteRenderPlugin,
    };
    use nara_render_core::{RenderPlugin, image::ImagePreparePlugin};
    use nara_scene::SpatialPlugin;

    use super::*;

    fn render_app(source: RuntimeAssetSource) -> App {
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            RenderPlugin::default(),
            nara_render_2d::FlatViewPlugin,
            ImagePreparePlugin,
            SpriteRenderPlugin,
        ))
        .unwrap();
        app.set_asset_source(source).unwrap();
        app
    }

    fn assert_binding(mut app: App) {
        let world = app.world_mut().unwrap();
        let handle = load_asset_sync::<Material2dBindingAsset>(world, id(3)).unwrap();
        let binding = &world
            .resource::<Assets<Material2dBindingAsset>>()
            .get(handle)
            .unwrap()
            .0;
        assert_eq!(material_red(binding), 0.25);
        assert_eq!(
            world
                .resource::<AssetStates>()
                .state(handle.id())
                .unwrap()
                .dependencies(),
            &[nara_asset::AssetProductRef::primary(id(5))]
        );
    }

    #[test]
    fn cooked_dissolve_tracks_its_texture_and_rejects_damaged_proofs() {
        use nara_asset::{AssetProductRef, TextureRef};
        use nara_render_data::{
            AlphaMode, BlendMode, Material2dData, Material2dParameter as Value,
        };
        let data = Material2dData::new(
            id(5),
            AlphaMode::Blend(BlendMode::Straight),
            [
                ("progress".into(), Value::F32(0.45)),
                ("edge_color".into(), Value::Vec4([1., 0., 0., 1.])),
            ]
            .into(),
            [("noise".into(), id(1))].into(),
        )
        .unwrap();
        let mut bytes = fixture::with_proof(
            data,
            include_bytes!(concat!(env!("OUT_DIR"), "/dissolve_fixture.ns2s")),
        );
        let hook = include_bytes!("../fixtures/dissolve_hook.txt");
        let noise = image(17).encode_cooked().unwrap();
        let entries = [
            (id(1), NpakEntryKind::Image, noise.as_slice()),
            (id(3), NpakEntryKind::Material2d, bytes.as_slice()),
            (id(5), NpakEntryKind::Shader2d, hook.as_slice()),
        ]
        .map(|(id, kind, bytes)| NpakInput::new(id, kind, bytes, NpakCompression::None));
        let archive = NpakArchive::from_bytes(encode_npak(&entries).unwrap()).unwrap();
        let mut app = render_app(RuntimeAssetSource::from_npak_archive(Arc::new(archive)));
        let world = app.world_mut().unwrap();
        let handle = load_asset_sync::<Material2dBindingAsset>(world, id(3)).unwrap();
        let binding = &world
            .resource::<Assets<Material2dBindingAsset>>()
            .get(handle)
            .unwrap()
            .0;
        assert_eq!(
            binding.get_texture("noise"),
            Some(&TextureRef::product(AssetProductRef::primary(id(1))))
        );
        assert_eq!(&binding.uniform_bytes()[16..20], &0.45_f32.to_le_bytes());
        let deps = world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .dependencies();
        assert_eq!(deps.len(), 2);
        for id in [id(1), id(5)] {
            assert!(deps.contains(&AssetProductRef::primary(id)));
        }
        for i in 0..6 {
            let index = bytes.len() - 1 - i * 32;
            bytes[index] ^= 1;
            assert!(
                Material2dAsset::from_cooked(&bytes)
                    .unwrap()
                    .bind_cooked_shader(hook)
                    .is_err()
            );
            bytes[index] ^= 1;
        }
    }

    #[test]
    fn sprite_render_loads_cooked_materials_and_checks_the_shader_kind() {
        assert_binding(render_app(archive(NpakEntryKind::Shader2d, COOKED_SHADER)));

        let mut app = render_app(archive(NpakEntryKind::Raw, COOKED_SHADER));
        let error =
            load_asset_sync::<Material2dBindingAsset>(app.world_mut().unwrap(), id(3)).unwrap_err();
        let AssetLoadError::Decode { source, .. } = error else {
            panic!("expected a material load error, got {error}");
        };
        assert!(matches!(
            source.downcast_ref::<Material2dLoaderError>(),
            Some(Material2dLoaderError::Dependency(AssetLoadError::Archive(
                NpakError::WrongKind {
                    expected: NpakEntryKind::Shader2d,
                    actual: NpakEntryKind::Raw,
                    ..
                }
            )))
        ));
    }

    #[test]
    fn sprite_render_rejects_cooked_shader_with_changed_hook_bytes() {
        let mut shader = COOKED_SHADER.to_vec();
        *shader.last_mut().unwrap() = b' ';
        let mut app = render_app(archive(NpakEntryKind::Shader2d, &shader));
        let error =
            load_asset_sync::<Material2dBindingAsset>(app.world_mut().unwrap(), id(3)).unwrap_err();
        let AssetLoadError::Decode { source, .. } = error else {
            panic!("expected a material load error, got {error}");
        };
        assert!(matches!(
            source.downcast_ref::<Material2dLoaderError>(),
            Some(Material2dLoaderError::Material(
                Material2dAssetError::CookedShader(CookedSpriteShaderError::ProgramDigest("flat"))
            ))
        ));
    }

    #[test]
    fn authored_point_and_spot_cookies_request_and_publish_their_image_products() {
        use nara_asset::{AssetProductRef, AssetResolver, AssetServer, AssetSlot};
        use nara_render_2d::sprite_render::ExtractSpritesWithoutViews;
        use nara_render_data::{LocalLightOptics2d, PointLight2d, SpotLight2d};
        use std::time::{Duration, Instant};

        let mut app = render_app(archive(NpakEntryKind::Shader2d, COOKED_SHADER));
        app.add_plugins(nara_render_core::image::ImagePlugin)
            .unwrap();
        app.insert_resource(ExtractSpritesWithoutViews).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let products = [id(1), id(2)].map(AssetProductRef::primary);
        let cookies = products.map(AssetSlot::<ImageAsset>::product);
        let requested = |app: &App, product| {
            app.world()
                .resource::<AssetServer>()
                .get_product_handle::<ImageAsset>(product)
                .is_some()
        };
        assert!(products.iter().all(|&product| !requested(&app, product)));

        let world = app.world_mut().unwrap();
        let optics = |index: usize| LocalLightOptics2d {
            cookie: Some(cookies[index].clone()),
            ..Default::default()
        };
        world.spawn((PointLight2d::default(), optics(0)));
        world.spawn((SpotLight2d::default(), optics(1)));
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(products.iter().all(|&product| requested(&app, product)));

        let expected = [image(17), image(42)];
        let deadline = Instant::now() + Duration::from_secs(4);
        while !cookies.iter().zip(&expected).all(|(slot, expected)| {
            AssetResolver::resolve(app.world(), Some(slot)).value == Some(expected)
        }) {
            assert!(
                Instant::now() < deadline,
                "light cookies were never published"
            );
            app.update_with_delta(Duration::ZERO).unwrap();
            std::thread::yield_now();
        }
    }

    #[cfg(feature = "wgpu")]
    #[test]
    fn dynamically_spawned_multimeshes_load_and_reload_exact_image_products() {
        use nara_asset::{
            AssetProductRef, AssetServer, RuntimeAssetMode, source::asset_product_path,
        };
        use nara_core::vfs::MemoryAssetSource;
        use nara_render_2d::{MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances};
        use std::time::{Duration, Instant};

        let refs = ["color", "normal"].map(|name| AssetProductRef::named(id(6), name).unwrap());
        let mut files = MemoryAssetSource::new();
        for (reference, red) in refs.into_iter().zip([17, 42]) {
            files
                .insert(
                    &asset_product_path(reference),
                    image(red).encode_cooked().unwrap(),
                )
                .unwrap();
        }
        let mut app = render_app(RuntimeAssetSource::from_memory_products(
            RuntimeAssetMode::Cooked,
            files,
            refs.map(|reference| (reference, NpakEntryKind::Image)),
        ));
        app.add_plugins(nara_render_core::image::ImagePlugin)
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        app.world_mut().unwrap().spawn(MultiMesh2d {
            instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default()]).unwrap(),
            texture: Some(refs[0].into()),
            normal_map: Some(refs[1].into()),
            ..Default::default()
        });
        let drive = |app: &mut App| {
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                app.update_with_delta(Duration::ZERO).unwrap();
                let world = app.world();
                let server = world.resource::<AssetServer>();
                let images = world.resource::<Assets<ImageAsset>>();
                let handles =
                    refs.map(|reference| server.get_product_handle::<ImageAsset>(reference));
                if let [Some(color), Some(normal)] = handles
                    && images.get(color) == Some(&image(17))
                    && images.get(normal) == Some(&image(42))
                {
                    break [color, normal];
                }
                assert!(
                    Instant::now() < deadline,
                    "MultiMesh2d image products were never loaded"
                );
                std::thread::yield_now();
            }
        };
        let handles = drive(&mut app);
        let states = app.world().resource::<AssetStates>();
        let versions = handles.map(|handle| states.version(handle.id()).unwrap());
        let world = app.world_mut().unwrap();
        for handle in handles {
            assert!(
                world
                    .resource_mut::<Assets<ImageAsset>>()
                    .remove(handle)
                    .is_some()
            );
        }
        assert_eq!(drive(&mut app), handles);
        let states = app.world().resource::<AssetStates>();
        for (handle, version) in handles.into_iter().zip(versions) {
            assert!(states.version(handle.id()).unwrap() > version);
        }
    }

    #[cfg(feature = "material-authoring")]
    #[test]
    fn sprite_render_loads_source_materials_and_tracks_the_same_shader_dependency() {
        use nara_asset::{RuntimeAssetMode, source::asset_id_path};
        use nara_core::vfs::MemoryAssetSource;

        let mut files = MemoryAssetSource::new();
        let descriptor = format!(
            r#"Material2d(shader: "{}", parameters: {{"color": Vec4((0.25, 1.0, 1.0, 1.0))}})"#,
            id(5)
        );
        files
            .insert(&asset_id_path(id(3)), descriptor.into_bytes())
            .unwrap();
        files
            .insert(&asset_id_path(id(5)), SHADER.as_bytes())
            .unwrap();
        assert_binding(render_app(RuntimeAssetSource::from_memory(
            RuntimeAssetMode::Source,
            files,
        )));
    }
}

#[cfg(feature = "sprite-source-hydration")]
mod hydration {
    use std::time::{Duration, Instant};

    use nara_asset::{
        Asset, AssetProductRef, AssetServer, AssetStates, LoadState, RuntimeAssetMode, add_asset,
        load_asset_sync,
        source::{MemoryAssetSource, asset_product_path},
    };
    use nara_core::{Color, Vec2, vfs::VfsPath};
    use nara_ecs::{Entity, World};
    use nara_reflect::{ComponentCapability, ComponentSchemaCatalog, Schema};
    use nara_render_2d::{
        material::{MaterialParameterValue, SamplerDescriptor},
        sprite::{Sprite, SpriteSourceHydrationPlugin, TextureRegion},
    };
    use nara_render_core::image::ImagePlugin;
    use nara_scene::{
        authoring::{SceneAssetRecord, SceneDocument, SceneEntity},
        components::{SpriteSource, Transform, builtin_component_schemas},
        cook::cook_scene,
    };

    use super::*;

    const REGION: TextureRegion = TextureRegion::new(Vec2::ZERO, Vec2::new(0.5, 1.0));
    const RUNTIME_TINT: Color = Color::rgb(0.1, 0.2, 0.3);

    #[cfg(feature = "material-authoring")]
    #[test]
    fn cold_scene_preload_publishes_both_material_only_images_before_ready() {
        use nara_asset::TextureRef;
        use nara_reflect::ComponentRegistryPlugin;
        use nara_render_2d::material::Shader2dAsset;
        use nara_scene::{SceneLoadProgress, SceneManager, ScenePlugin};

        let mut doc = SceneDocument::new("4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap());
        doc.assets.insert(
            "paint".into(),
            SceneAssetRecord {
                id: id(3),
                hint: VfsPath::new("paint.mat2d.ron").unwrap(),
            },
        );
        let mut row = SceneEntity::new(
            "4f99b200-2a5e-4872-8d3d-000000000002".parse().unwrap(),
            "Sprite",
        );
        row.set(&SpriteSource {
            material: Some(id(3)),
            ..Default::default()
        })
        .unwrap();
        doc.entities.push(row);
        let schemas =
            ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
        let scene = cook_scene(&doc, &schemas, |_| {
            Err::<SceneDocument, _>("unexpected prefab")
        })
        .unwrap();
        assert_eq!(scene.asset_dependencies, [AssetProductRef::primary(id(3))]);
        let hook = b"fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
            return sampled * tint * textureSample(noise, sprite_sampler, uv) * textureSample(mask, sprite_sampler, uv);
        }";
        let material = Material2dAsset::from_ron(&format!(
            r#"Material2d(shader: "{}", textures: {{"noise": "{}", "mask": "{}"}})"#,
            id(5),
            id(1),
            id(2)
        ))
        .unwrap()
        .cook(Shader2dAsset::from_cooked(hook).unwrap())
        .unwrap();
        let noise = image(17).encode_cooked().unwrap();
        let mask = image(42).encode_cooked().unwrap();
        let entries = [
            (id(1), NpakEntryKind::Image, noise.as_slice()),
            (id(2), NpakEntryKind::Image, mask.as_slice()),
            (id(3), NpakEntryKind::Material2d, material.as_slice()),
            (id(4), NpakEntryKind::Scene, scene.bytes.as_slice()),
            (id(5), NpakEntryKind::Shader2d, hook.as_slice()),
        ]
        .map(|(id, kind, bytes)| NpakInput::new(id, kind, bytes, NpakCompression::None));
        let mut app = App::new();
        app.add_plugins((
            ComponentRegistryPlugin,
            AssetPlugin,
            ScenePlugin,
            ImagePlugin,
            SpriteSourceHydrationPlugin,
        ))
        .unwrap();
        app.set_asset_source(
            RuntimeAssetSource::from_npak_bytes(encode_npak(&entries).unwrap()).unwrap(),
        )
        .unwrap();
        assert!(app.world().resource::<Assets<ImageAsset>>().is_empty());
        let preload = app
            .world_mut()
            .unwrap()
            .resource_mut::<SceneManager>()
            .preload_scene(id(4));
        drive_until(&mut app, |world| {
            match world
                .resource::<SceneManager>()
                .preload_progress(preload)
                .unwrap()
            {
                SceneLoadProgress::Ready => true,
                SceneLoadProgress::Failed(message) => panic!("{message}"),
                _ => false,
            }
        });
        let world = app.world();
        let server = world.resource::<AssetServer>();
        let handle = server
            .get_product_handle(AssetProductRef::primary(id(3)))
            .unwrap();
        let binding = &world
            .resource::<Assets<Material2dBindingAsset>>()
            .get(handle)
            .unwrap()
            .0;
        for (slot, texture, red) in [("noise", id(1), 17), ("mask", id(2), 42)] {
            let product = AssetProductRef::primary(texture);
            assert_eq!(
                binding.get_texture(slot),
                Some(&TextureRef::product(product))
            );
            let handle = server.get_product_handle(product).unwrap();
            assert_eq!(
                world
                    .resource::<Assets<ImageAsset>>()
                    .get(handle)
                    .unwrap()
                    .content_hash(),
                image(red).content_hash()
            );
        }
    }

    fn headless_app() -> App {
        let mut app = App::new();
        app.add_plugins((AssetPlugin, ImagePlugin, SpriteSourceHydrationPlugin))
            .unwrap();
        app.set_asset_source(archive(NpakEntryKind::Shader2d, COOKED_SHADER))
            .unwrap();
        app
    }

    fn source() -> SpriteSource {
        SpriteSource {
            size: Vec2::new(20.0, 10.0),
            tint: Color::BLACK,
            layer: 5,
            image: Some(AssetProductRef::primary(id(1))),
            material: Some(id(3)),
            ..Default::default()
        }
    }

    fn tick(app: &mut App) {
        app.update_with_delta(Duration::ZERO).unwrap();
    }

    fn drive_until(app: &mut App, ready: impl Fn(&World) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready(app.world()) {
            assert!(Instant::now() < deadline, "sprite assets never settled");
            tick(app);
            std::thread::yield_now();
        }
    }

    fn image_red(world: &World, entity: Entity) -> Option<u8> {
        let Some(nara_asset::TextureRef::Image(nara_asset::AssetSlot::Handle(handle))) =
            world.get::<Sprite>(entity)?.material.texture.as_ref()
        else {
            return None;
        };
        let image = world.resource::<Assets<ImageAsset>>().get(*handle)?;
        Some(image.pixels()[0])
    }

    fn bound_red(world: &World, entity: Entity) -> Option<f32> {
        world.get::<ShaderMaterial2d>(entity).map(material_red)
    }

    fn load_failed<T: Asset>(world: &World, reference: AssetProductRef) -> bool {
        world
            .resource::<AssetServer>()
            .get_product_handle::<T>(reference)
            .and_then(|handle| world.resource::<AssetStates>().state(handle.id()))
            .is_some_and(|state| matches!(state.load_state(), LoadState::Failed { .. }))
    }

    fn publish_material(
        world: &mut World,
        handle: nara_asset::Handle<Material2dBindingAsset>,
        red: f32,
    ) {
        let value =
            Material2dBindingAsset(material(red).bind_cooked_shader(COOKED_SHADER).unwrap());
        world.resource_scope(
            |world, mut assets: nara_ecs::Mut<Assets<Material2dBindingAsset>>| {
                world.resource_scope(|world, mut states: nara_ecs::Mut<AssetStates>| {
                    assets
                        .commit_loaded(
                            handle,
                            value,
                            &mut states,
                            &mut world.resource_mut::<nara_asset::AssetEvents>(),
                        )
                        .unwrap();
                });
            },
        );
    }

    #[test]
    fn hydration_rejects_unpublished_replacements_at_cached_handles() {
        let mut app = headless_app();
        let world = app.world_mut().unwrap();
        let texture = load_asset_sync::<ImageAsset>(world, id(1)).unwrap();
        let binding = load_asset_sync::<Material2dBindingAsset>(world, id(3)).unwrap();
        let entity = world.spawn(source()).id();
        tick(&mut app);
        assert_eq!(bound_red(app.world(), entity), Some(0.25));
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<Assets<ImageAsset>>()
            .insert(texture, image(91));
        world
            .resource_mut::<Assets<Material2dBindingAsset>>()
            .insert(
                binding,
                Material2dBindingAsset(material(0.75).bind_cooked_shader(COOKED_SHADER).unwrap()),
            );
        tick(&mut app);
        assert_ne!(image_red(app.world(), entity), Some(91));
        assert_ne!(bound_red(app.world(), entity), Some(0.75));
        drive_until(&mut app, |world| {
            image_red(world, entity) == Some(17) && bound_red(world, entity) == Some(0.25)
        });
    }

    #[test]
    fn evicted_sprite_image_and_material_reload_from_the_same_mount() {
        let mut app = headless_app();
        let world = app.world_mut().unwrap();
        let image = load_asset_sync::<ImageAsset>(world, id(1)).unwrap();
        let material_handle = load_asset_sync::<Material2dBindingAsset>(world, id(3)).unwrap();
        publish_material(world, material_handle, 0.75);
        let entity = world.spawn(source()).id();
        tick(&mut app);
        assert_eq!(image_red(app.world(), entity), Some(17));
        assert_eq!(bound_red(app.world(), entity), Some(0.75));

        let world = app.world_mut().unwrap();
        assert!(
            world
                .resource_mut::<Assets<ImageAsset>>()
                .remove(image)
                .is_some()
        );
        assert!(
            world
                .resource_mut::<Assets<Material2dBindingAsset>>()
                .remove(material_handle)
                .is_some()
        );
        for id in [image.id(), material_handle.id()] {
            assert_eq!(
                world
                    .resource::<AssetStates>()
                    .state(id)
                    .unwrap()
                    .load_state(),
                &LoadState::Loaded
            );
        }
        drive_until(&mut app, |world| {
            image_red(world, entity) == Some(17) && bound_red(world, entity) == Some(0.25)
        });
    }

    #[test]
    fn headless_hydration_follows_authored_changes_and_preserves_runtime_effects() {
        let mut app = headless_app();
        let entity = app.world_mut().unwrap().spawn(source()).id();
        tick(&mut app);
        let sprite = app.world().get::<Sprite>(entity).unwrap();
        assert_eq!(
            app.world().get::<Transform>(entity),
            Some(&Transform::default())
        );
        assert_eq!(sprite.size, source().size);
        assert_eq!(sprite.material.tint, Color::BLACK);
        assert_eq!(sprite.material.texture, None);
        drive_until(&mut app, |world| {
            image_red(world, entity) == Some(17) && bound_red(world, entity) == Some(0.25)
        });

        let world = app.world_mut().unwrap();
        {
            let mut sprite = world.get_mut::<Sprite>(entity).unwrap();
            sprite.texture_region = Some(REGION);
            sprite.material.sampler = SamplerDescriptor::NEAREST_CLAMP;
            sprite.material.tint = RUNTIME_TINT;
        }
        *world.get_mut::<SpriteSource>(entity).unwrap() = SpriteSource {
            size: Vec2::splat(40.0),
            layer: 7,
            tint: Color::WHITE,
            image: Some(AssetProductRef::primary(id(2))),
            material: Some(id(4)),
            ..Default::default()
        };
        tick(&mut app);
        assert_eq!(image_red(app.world(), entity), Some(17));
        assert_eq!(bound_red(app.world(), entity), Some(0.25));
        drive_until(&mut app, |world| {
            image_red(world, entity) == Some(42) && bound_red(world, entity) == Some(0.5)
        });
        let sprite = app.world().get::<Sprite>(entity).unwrap();
        assert_eq!(sprite.size, Vec2::splat(40.0));
        assert_eq!(sprite.layer, 7);
        assert_eq!(sprite.texture_region, Some(REGION));
        assert_eq!(sprite.material.tint, RUNTIME_TINT);
        assert_eq!(sprite.material.sampler, SamplerDescriptor::NEAREST_CLAMP);

        let world = app.world_mut().unwrap();
        let handle = world.resource_mut::<AssetServer>().load_id(id(4)).unwrap();
        publish_material(world, handle, 0.75);
        tick(&mut app);
        assert_eq!(bound_red(app.world(), entity), Some(0.75));

        {
            let mut source = app
                .world_mut()
                .unwrap()
                .get_mut::<SpriteSource>(entity)
                .unwrap();
            source.image = Some(AssetProductRef::primary(id(6)));
            source.material = Some(id(7));
        }
        drive_until(&mut app, |world| {
            load_failed::<ImageAsset>(world, AssetProductRef::primary(id(6)))
                && load_failed::<Material2dBindingAsset>(world, AssetProductRef::primary(id(7)))
        });
        assert_eq!(image_red(app.world(), entity), Some(42));
        assert_eq!(bound_red(app.world(), entity), Some(0.75));

        {
            let mut source = app
                .world_mut()
                .unwrap()
                .get_mut::<SpriteSource>(entity)
                .unwrap();
            source.image = None;
            source.material = None;
        }
        tick(&mut app);
        assert_eq!(image_red(app.world(), entity), None);
        assert_eq!(bound_red(app.world(), entity), None);
        assert_eq!(
            app.world().get::<Sprite>(entity).unwrap().texture_region,
            Some(REGION)
        );
    }

    #[test]
    fn headless_hydration_leaves_manual_sprites_and_bindings_under_game_control() {
        let mut app = headless_app();
        let world = app.world_mut().unwrap();
        let handle = add_asset(world, image(80)).unwrap();
        let sprite = Sprite::from_image(handle, Vec2::splat(8.0)).with_texture_region(REGION);
        let binding = material(1.0).bind_cooked_shader(COOKED_SHADER).unwrap();
        let manual = world
            .spawn((source(), sprite.clone(), binding.clone()))
            .id();
        let generated = world.spawn(source()).id();
        let overridden = world.spawn(source()).id();
        drive_until(&mut app, |world| {
            image_red(world, generated) == Some(17) && bound_red(world, generated) == Some(0.25)
        });
        assert_eq!(app.world().get::<Sprite>(manual), Some(&sprite));
        assert_eq!(app.world().get::<ShaderMaterial2d>(manual), Some(&binding));

        let world = app.world_mut().unwrap();
        let authored_binding = world.get::<ShaderMaterial2d>(overridden).unwrap();
        let mut parameters = authored_binding.parameters().clone();
        parameters.insert(
            "color".into(),
            MaterialParameterValue::Vec4([0.75, 1.0, 1.0, 1.0]),
        );
        let override_binding = authored_binding
            .generation()
            .bind_values(parameters, authored_binding.textures().clone())
            .unwrap();
        world
            .entity_mut(overridden)
            .insert(override_binding.clone());
        world
            .get_mut::<Sprite>(overridden)
            .unwrap()
            .material
            .texture = Some(nara_asset::TextureRef::handle(handle));
        *world.get_mut::<SpriteSource>(overridden).unwrap() = SpriteSource::default();
        world.entity_mut(manual).remove::<SpriteSource>();
        world.entity_mut(generated).remove::<SpriteSource>();
        tick(&mut app);
        assert_eq!(app.world().get::<Sprite>(manual), Some(&sprite));
        assert_eq!(app.world().get::<ShaderMaterial2d>(manual), Some(&binding));
        assert!(app.world().get::<Sprite>(generated).is_none());
        assert!(app.world().get::<ShaderMaterial2d>(generated).is_none());
        assert_eq!(image_red(app.world(), overridden), Some(80));
        assert_eq!(
            app.world().get::<ShaderMaterial2d>(overridden),
            Some(&override_binding)
        );
    }

    #[test]
    fn sprite_normal_map_hydrates_exact_products_and_recovers_failed_replacements() {
        let first = AssetProductRef::named(id(1), "first-normal").unwrap();
        let replacement = AssetProductRef::named(id(1), "replacement-normal").unwrap();
        let mount = |replacement_bytes: Vec<u8>| {
            let mut files = MemoryAssetSource::new();
            files
                .insert(
                    &asset_product_path(first),
                    image(17).encode_cooked().unwrap(),
                )
                .unwrap();
            files
                .insert(&asset_product_path(replacement), replacement_bytes)
                .unwrap();
            RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, files)
        };

        let mut app = headless_app();
        app.set_asset_source(mount(b"invalid image".to_vec()))
            .unwrap();
        let entity = app
            .world_mut()
            .unwrap()
            .spawn(SpriteSource {
                normal_map: Some(first),
                normal_scale: 0.75,
                ..Default::default()
            })
            .id();
        drive_until(&mut app, |world| {
            world
                .get::<Sprite>(entity)
                .is_some_and(|sprite| sprite.normal_map.is_some())
        });
        let first_handle = app
            .world()
            .get::<Sprite>(entity)
            .unwrap()
            .normal_map
            .unwrap();
        assert_eq!(
            app.world()
                .resource::<AssetServer>()
                .get_product_handle(first),
            Some(first_handle)
        );
        assert_eq!(
            app.world().get::<Sprite>(entity).unwrap().normal_scale,
            0.75
        );

        {
            let mut source = app
                .world_mut()
                .unwrap()
                .get_mut::<SpriteSource>(entity)
                .unwrap();
            source.normal_map = Some(replacement);
            source.normal_scale = -2.0;
        }
        drive_until(&mut app, |world| {
            load_failed::<ImageAsset>(world, replacement)
        });
        let sprite = app.world().get::<Sprite>(entity).unwrap();
        assert_eq!(sprite.normal_map, Some(first_handle));
        assert_eq!(sprite.normal_scale, 0.0);

        app.set_asset_source(mount(image(42).encode_cooked().unwrap()))
            .unwrap();
        drive_until(&mut app, |world| {
            let sprite = world.get::<Sprite>(entity).unwrap();
            sprite
                .normal_map
                .is_some_and(|handle| handle != first_handle)
        });
        let sprite = app.world().get::<Sprite>(entity).unwrap();
        assert_eq!(
            sprite.normal_map,
            app.world()
                .resource::<AssetServer>()
                .get_product_handle(replacement)
        );
        assert_eq!(
            app.world()
                .resource::<Assets<ImageAsset>>()
                .get(sprite.normal_map.unwrap()),
            Some(&image(42))
        );

        app.world_mut()
            .unwrap()
            .get_mut::<SpriteSource>(entity)
            .unwrap()
            .normal_map = None;
        tick(&mut app);
        assert_eq!(app.world().get::<Sprite>(entity).unwrap().normal_map, None);
    }

    #[test]
    fn sprite_normal_map_detaches_managed_textures_and_preserves_runtime_overrides() {
        let mut app = headless_app();
        let world = app.world_mut().unwrap();
        let authored_map = load_asset_sync::<ImageAsset>(world, id(1)).unwrap();
        let runtime_map = add_asset(world, image(80)).unwrap();
        let source = SpriteSource {
            normal_map: Some(AssetProductRef::primary(id(1))),
            normal_scale: f32::INFINITY,
            ..Default::default()
        };
        let generated = world.spawn(source.clone()).id();
        let retained = world.spawn(source.clone()).id();
        let overridden = world.spawn(source).id();
        tick(&mut app);

        let world = app.world_mut().unwrap();
        let mut sprite = world.get_mut::<Sprite>(retained).unwrap();
        assert_eq!(sprite.normal_map, Some(authored_map));
        assert_eq!(sprite.normal_scale, 1.0);
        sprite.normal_scale = 3.0;
        let sprite = world
            .get::<Sprite>(overridden)
            .unwrap()
            .clone()
            .with_normal_map(runtime_map)
            .with_normal_scale(2.0);
        world.entity_mut(overridden).insert(sprite);
        *world.get_mut::<SpriteSource>(overridden).unwrap() = SpriteSource::default();
        tick(&mut app);

        let world = app.world_mut().unwrap();
        for entity in [generated, retained, overridden] {
            world.entity_mut(entity).remove::<SpriteSource>();
        }
        tick(&mut app);

        assert!(app.world().get::<Sprite>(generated).is_none());
        let sprite = app.world().get::<Sprite>(retained).unwrap();
        assert_eq!(sprite.normal_map, None);
        assert_eq!(sprite.normal_scale, 3.0);
        let sprite = app.world().get::<Sprite>(overridden).unwrap();
        assert_eq!(sprite.normal_map, Some(runtime_map));
        assert_eq!(sprite.normal_scale, 2.0);
    }

    #[test]
    fn sprite_normal_map_round_trips_builtin_scene_schema_and_cook_dependencies() {
        let schemas = builtin_component_schemas().unwrap();
        let schema = schemas
            .iter()
            .find(|schema| schema.id.as_str() == SpriteSource::COMPONENT_ID)
            .unwrap();
        let initial = SpriteSource::default().encode_component().unwrap();
        assert_eq!(schema.authoring_initial_value(), Some(&initial));
        let field = schema
            .field_at_path(&"normal_map".parse().unwrap())
            .unwrap();
        assert!(field.capabilities.contains(&ComponentCapability::AssetRef));

        let reference = AssetProductRef::named(id(1), "normal").unwrap();
        let source = SpriteSource {
            normal_map: Some(reference),
            normal_scale: 0.5,
            ..Default::default()
        };
        let mut scene = SceneDocument::new("4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap());
        scene.assets.insert(
            "sprite_texture".into(),
            SceneAssetRecord {
                id: reference.source_id(),
                hint: VfsPath::new("sprite.png").unwrap(),
            },
        );
        let mut row = SceneEntity::new(
            "4f99b200-2a5e-4872-8d3d-000000000002".parse().unwrap(),
            "Sprite",
        );
        row.set(&source).unwrap();
        scene.entities.push(row);
        let parsed = SceneDocument::parse(&scene.to_ron().unwrap()).unwrap();
        assert_eq!(
            parsed.entities[0].typed::<SpriteSource>().unwrap(),
            Some(source)
        );

        let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
        let cooked = cook_scene(&parsed, &catalog, |_| {
            Err::<SceneDocument, _>("unexpected prefab")
        })
        .unwrap();
        assert_eq!(cooked.asset_dependencies, [reference]);
    }
}
