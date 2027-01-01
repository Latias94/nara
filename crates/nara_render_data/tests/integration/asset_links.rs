use nara_app::App;
use nara_asset::{
    AssetPlugin, AssetProductRef, AssetSlot, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::Color;
use nara_reflect::{ComponentRegistryPlugin, ComponentSchemaCatalog};
use nara_render_data::{
    AlphaMode, BlendMode, GpuParticleEmitter2d, LightSurface2d, LocalLightOptics2d, Mesh2dSource,
    MeshSkin2d, MultiMesh2d, ParticleEmitter2d, ParticleEmitterConfig, TextureRef,
    register_render_data_schemas,
};
use nara_scene::{
    SceneAsset, SceneError, ScenePlugin, SceneRegistry,
    authoring::{SceneDocument, SceneEntity},
    components::SceneAssetLinks,
    cook::cook_flattened_scene,
};

fn check<T: SceneAssetLinks>(
    registry: &SceneRegistry,
    component: T,
    expected: &[(&'static str, AssetProductRef, NpakEntryKind)],
) {
    let mut links = Vec::new();
    component.visit_asset_links(&mut |field, product, kind| links.push((field, product, kind)));
    assert_eq!(links, expected);
    let id = "0193f100-2222-7000-8000-000000000011".parse().unwrap();
    let mut doc = SceneDocument::new("681a78dc-b6ab-4f3a-8eb6-4742d2ced237".parse().unwrap());
    let entity_id = "4f99b200-2a5e-4872-8d3d-000000000001".parse().unwrap();
    let mut entity = SceneEntity::new(entity_id, "Render");
    entity.set(&component).unwrap();
    doc.entities.push(entity);
    let schemas = ComponentSchemaCatalog::from_components([T::type_schema().unwrap()]).unwrap();
    let scene =
        SceneAsset::from_cooked(cook_flattened_scene(&doc, &schemas).unwrap().bytes).unwrap();
    // Corrupt one dependency at a time, keeping all other fields valid.
    for invalid in std::iter::once(None).chain(expected.iter().copied().map(Some)) {
        let mut memory = MemoryAssetSource::new();
        let mut kinds = Vec::new();
        for &(_, product, kind) in expected {
            memory
                .insert(&asset_id_path(product.source_id()), b"asset")
                .unwrap();
            let wrong = invalid.is_some_and(|(_, bad, _)| bad == product);
            kinds.push((
                product.source_id(),
                if wrong { NpakEntryKind::Audio } else { kind },
            ));
        }
        let source =
            RuntimeAssetSource::from_memory_with_kinds(RuntimeAssetMode::Cooked, memory, kinds);
        let result = registry.validate_asset(id, &scene, &source, |_| Ok(()));
        if let Some((field, product, kind)) = invalid {
            assert_eq!(
                result.unwrap_err().to_string(),
                SceneError::AssetKindMismatch {
                    scene_id: id,
                    entity: entity_id,
                    component: T::COMPONENT_ID,
                    field,
                    reference: Box::new(product),
                    expected: kind,
                    actual: NpakEntryKind::Audio,
                }
                .to_string()
            );
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn render_links_validate_exact_fields_and_product_kinds_on_cooked_scenes() {
    use NpakEntryKind::{Image, Mesh2d};
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    register_render_data_schemas(&mut app).unwrap();
    let registry = app.world().resource::<SceneRegistry>();
    let product = |id: &str| AssetProductRef::primary(id.parse().unwrap());
    let texture = product("0193f100-2222-7000-8000-000000000013");
    let normal = product("0193f100-2222-7000-8000-000000000014");
    let mask = product("0193f100-2222-7000-8000-000000000015");
    let mesh = product("0193f100-2222-7000-8000-000000000016");
    let slot = |product| Some(AssetSlot::product(product));
    check(
        registry,
        LocalLightOptics2d {
            cookie: slot(texture),
            ..Default::default()
        },
        &[("cookie", texture, Image)],
    );
    check(
        registry,
        LightSurface2d {
            normal_map: slot(normal),
            specular_roughness_map: slot(texture),
            mask_map: slot(mask),
            ..Default::default()
        },
        &[
            ("normal_map", normal, Image),
            ("specular_roughness_map", texture, Image),
            ("mask_map", mask, Image),
        ],
    );
    check(
        registry,
        Mesh2dSource {
            mesh,
            texture: Some(texture),
            tint: Color::WHITE,
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            z_order: 0.,
        },
        &[("mesh", mesh, Mesh2d), ("texture", texture, Image)],
    );
    check(
        registry,
        MeshSkin2d {
            normal_map: slot(normal),
            ..Default::default()
        },
        &[("normal_map", normal, Image)],
    );
    check(
        registry,
        MultiMesh2d {
            texture: Some(TextureRef::product(texture)),
            normal_map: slot(normal),
            ..Default::default()
        },
        &[("texture", texture, Image), ("normal_map", normal, Image)],
    );
    check(
        registry,
        GpuParticleEmitter2d {
            texture: slot(texture),
            ..Default::default()
        },
        &[("texture", texture, Image)],
    );
    check(
        registry,
        ParticleEmitter2d::new(ParticleEmitterConfig {
            texture: Some(texture),
            ..Default::default()
        })
        .unwrap(),
        &[("config.texture", texture, Image)],
    );
}
