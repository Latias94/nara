use std::collections::BTreeMap;

use nara_asset::{AssetProductRef, AssetRef, ImportedProductId};
use nara_core::{AssetId, Color, DocumentId, EntityUuid, Quat, Vec2, Vec3, vfs::VfsPath};
use nara_ecs::{ChildOf, Component, World};
use nara_reflect::{
    ComponentCodecError, ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId,
    ComponentValue, ComponentValueRef, PackedU16, Schema, TypeSchema, validate_component_value,
};
use nara_scene::{
    Name,
    authoring::{
        PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneEntity,
        builtin_component_schemas, prefab::expand_prefabs,
    },
    components::{
        CameraSource, ColliderSource, SpriteSource, TilemapSource, Transform, Visibility,
    },
    cook::{CookSceneError, cook_flattened_scene, cook_prefab, cook_scene},
    cooked::{CookedPrefab, CookedRegistry, CookedScene, CookedSceneError, UnknownComponentPolicy},
    spatial::{GlobalTransform, InheritedVisibility, MorphWeights3d, OriginExempt},
};
use uuid::Uuid;

#[derive(Component, Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "game.CookedGrid", version = 2)]
struct Grid {
    enabled: bool,
    target: EntityUuid,
    masks: BTreeMap<String, Vec<Option<AssetId>>>,
    tile_cells: PackedU16,
}

#[derive(Component, Schema)]
#[schema(crate = "nara_reflect", id = "game.CookedGrid", version = 3)]
struct IncompatibleGrid {
    enabled: bool,
}

#[derive(Component, Schema, Debug, PartialEq)]
#[schema(crate = "nara_reflect", id = "game.ProductRefs", version = 1)]
struct ProductRefs {
    implicit: AssetId,
    explicit: Vec<AssetRef>,
}

fn id(value: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(value)).unwrap()
}

fn asset(value: u128) -> AssetId {
    AssetId::try_from_uuid(Uuid::from_u128(value)).unwrap()
}

fn document(value: u128, entities: Vec<SceneEntity>) -> SceneDocument {
    SceneDocument {
        id: DocumentId::try_from_uuid(Uuid::from_u128(value)).unwrap(),
        assets: BTreeMap::new(),
        entities,
        variant: None,
        animation_targets: Default::default(),
    }
}

fn catalog() -> ComponentSchemaCatalog {
    ComponentSchemaCatalog::from_components([Grid::type_schema().unwrap()]).unwrap()
}

fn registry() -> CookedRegistry {
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<Grid>()
        .unwrap();
    registry
}

fn grid(target: EntityUuid) -> Grid {
    Grid {
        enabled: true,
        target,
        masks: BTreeMap::from([("mask".to_owned(), vec![Some(asset(500)), None])]),
        tile_cells: vec![7, 42, u16::MAX].into(),
    }
}

#[test]
fn retired_spatial_columns_fail_scene_and_prefab_loading_even_with_skip() {
    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "nara.Transform2d", version = 1)]
    struct RetiredPlanar {
        translation: Vec2,
        rotation: f32,
        scale: Vec2,
        z: f32,
    }

    #[derive(Schema)]
    #[schema(crate = "nara_reflect", id = "nara.Transform3d", version = 1)]
    struct RetiredVolume {
        translation: Vec3,
        rotation: Quat,
        scale: Vec3,
    }

    fn rejects<T: Schema>(value: T) {
        let mut root = SceneEntity::new(id(10), "Retired");
        root.set(&value).unwrap();
        let doc = document(30, vec![root]);
        let schemas = ComponentSchemaCatalog::from_components([T::type_schema().unwrap()]).unwrap();
        let scene = cook_flattened_scene(&doc, &schemas).unwrap();
        let prefab = cook_prefab(asset(80), &doc, &schemas, |_| Err("unexpected prefab")).unwrap();
        let registry = registry();
        let skip = UnknownComponentPolicy::Skip;
        let scene = CookedScene::parse(&scene.bytes)
            .and_then(|scene| scene.prepare_with_policy(&registry, skip).map(|_| ()));
        let prefab = CookedPrefab::parse(&prefab.bytes).and_then(|prefab| {
            prefab
                .prepare_with_policy(&registry, id(11), skip)
                .map(|_| ())
        });
        for result in [scene, prefab] {
            assert!(
                matches!(result, Err(CookedSceneError::RetiredComponent { component })
                if component == T::COMPONENT_ID),
                "{result:?}"
            );
        }
    }

    rejects(RetiredPlanar {
        translation: Vec2::ONE,
        rotation: 0.3,
        scale: Vec2::ONE,
        z: 2.0,
    });
    rejects(RetiredVolume {
        translation: Vec3::ONE,
        rotation: Quat::IDENTITY,
        scale: Vec3::ONE,
    });
}

#[test]
fn cooked_instantiation_preflights_origin_domains_including_required_transforms() {
    let mut root = SceneEntity::new(id(10), "Implicit pose");
    root.set(&CameraSource::default()).unwrap();
    let mut child = SceneEntity::new(id(11), "Exempt relay");
    child.parent = Some(root.id);
    child.set(&OriginExempt).unwrap();
    let bytes = cook_flattened_scene(&document(30, vec![root, child]), &catalog())
        .unwrap()
        .bytes;
    let mut world = World::new();
    let existing = world.spawn(Transform::from_xy(8.0, 9.0)).id();
    assert!(matches!(
        CookedScene::parse(&bytes).unwrap().instantiate(&mut world, &registry()),
        Err(CookedSceneError::OriginDomainConflict(entity)) if entity == id(11)
    ));
    assert_eq!(
        world
            .query::<&nara_scene::EntityIdentity>()
            .iter(&world)
            .count(),
        0
    );
    assert_eq!(
        world.get::<Transform>(existing),
        Some(&Transform::from_xy(8.0, 9.0))
    );
}

#[test]
fn direct_cooked_instantiation_rolls_back_origin_conflicts_introduced_by_hooks() {
    let mut root = SceneEntity::new(id(10), "Relay");
    root.set(&grid(id(11))).unwrap();
    let mut child = SceneEntity::new(id(11), "Exempt");
    child.parent = Some(root.id);
    child.set(&OriginExempt).unwrap();
    let bytes = cook_flattened_scene(&document(30, vec![root, child]), &catalog())
        .unwrap()
        .bytes;
    let mut world = World::new();
    world
        .register_component_hooks::<Grid>()
        .on_add(|mut world, context| {
            world
                .commands()
                .entity(context.entity)
                .insert(Transform::IDENTITY);
        });
    let survivor = world.spawn_empty().id();
    let count = world.entity_count();
    assert!(
        matches!(CookedScene::parse(&bytes).unwrap().instantiate(&mut world, &registry()),
        Err(CookedSceneError::OriginDomainConflict(entity)) if entity == id(11))
    );
    assert_eq!(
        world
            .query::<&nara_scene::EntityIdentity>()
            .iter(&world)
            .count(),
        0
    );
    assert_eq!(world.entity_count(), count);
    assert!(world.get_entity(survivor).is_ok());
}

#[test]
fn handwritten_schema_decoders_reject_undeclared_keys() {
    let visibility = ComponentValue::map([
        ("mode", ComponentValue::String("visible".into())),
        ("unexpected", ComponentValue::Bool(true)),
    ]);
    let name = ComponentValue::map([
        ("value", ComponentValue::String("Player".into())),
        ("unexpected", ComponentValue::Bool(true)),
    ]);
    for error in [
        Visibility::decode_component((&visibility).into()).unwrap_err(),
        Name::decode_component((&name).into()).unwrap_err(),
    ] {
        assert!(
            matches!(error, ComponentCodecError::Message(message) if message.contains("'unexpected'"))
        );
    }
    for value in [
        ComponentValue::Map(BTreeMap::new()),
        ComponentValue::map([("mode", ComponentValue::Null)]),
    ] {
        assert_eq!(
            Visibility::decode_component((&value).into()).unwrap(),
            Visibility::Inherited
        );
    }
    let name = Name::new("Player");
    let value = name.encode_component().unwrap();
    assert_eq!(Name::decode_component((&value).into()).unwrap(), name);
}

#[test]
fn authored_tilemap_keeps_packed_cells_and_its_tileset_reference_through_cook() {
    let source = TilemapSource {
        projection: Default::default(),
        tileset: AssetProductRef::named(asset(101), "terrain").unwrap(),
        tile_size: Vec2::new(8.0, 16.0),
        width: 3,
        height: 2,
        origin_x: -1,
        origin_y: -3,
        layer: -2,
        cells: vec![0, 5, 2, 1, 0, u16::MAX].into(),
    };
    let mut row = SceneEntity::new(id(21), "Tilemap");
    let sheet = AssetProductRef::named(asset(101), "sheet").unwrap();
    row.set(&SpriteSource {
        image: Some(sheet),
        ..Default::default()
    })
    .unwrap();
    row.set(&source).unwrap();
    let document = document(31, vec![row]);
    let parsed = SceneDocument::parse(&document.to_ron().unwrap()).unwrap();
    let output = cook_flattened_scene(&parsed, &catalog()).unwrap();
    assert_eq!(output.asset_dependencies, {
        let mut refs = [source.tileset, sheet];
        refs.sort();
        refs
    });
    let scene = CookedScene::parse(&output.bytes).unwrap();
    let prepared = scene.prepare(&registry()).unwrap();
    let map = prepared
        .rows()
        .next()
        .unwrap()
        .get::<TilemapSource>()
        .unwrap();
    assert_eq!(map, &source);
    assert_eq!(
        prepared
            .rows()
            .next()
            .unwrap()
            .get::<SpriteSource>()
            .unwrap()
            .image,
        Some(sheet)
    );
    assert_eq!(map.cell_coordinates(4), Some((0, -2)));

    let mut parsed = parsed;
    let invalid = TilemapSource { width: 2, ..source };
    assert!(parsed.entities[0].set(&invalid).is_err());
    let id_key = nara_reflect::ComponentTypeId::try_new(TilemapSource::COMPONENT_ID).unwrap();
    let SceneComponent::Known { value, .. } =
        parsed.entities[0].components.get_mut(&id_key).unwrap()
    else {
        panic!("expected a known tilemap")
    };
    value
        .set_path(
            &"width".parse().unwrap(),
            nara_reflect::ComponentValue::U64(2),
        )
        .unwrap();
    assert!(matches!(
        cook_flattened_scene(&parsed, &catalog()),
        Err(CookSceneError::Component { entity, component, .. })
            if entity == id(21) && component.as_str() == TilemapSource::COMPONENT_ID
    ));
}

#[test]
fn authored_morph_weights_cook_and_load_with_builtin_schemas() {
    let weights = MorphWeights3d {
        weights: vec![-0.25, 1.5],
    };
    let entity = id(22);
    let mut row = SceneEntity::new(entity, "Morph weights");
    row.set(&weights).unwrap();
    let authored = document(32, vec![row]);
    let parsed = SceneDocument::parse(&authored.to_ron().unwrap()).unwrap();
    let output = cook_flattened_scene(&parsed, &ComponentSchemaCatalog::default()).unwrap();

    let scene = CookedScene::parse(&output.bytes).unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let mut world = World::new();
    let spawned = scene.instantiate(&mut world, &registry).unwrap();
    assert_eq!(
        world.get::<MorphWeights3d>(spawned[&entity]),
        Some(&weights)
    );
}

#[test]
fn prefab_cook_is_deterministic_and_matches_the_native_authored_components() {
    let mut parent = SceneEntity::new(id(11), "Prefab Root");
    parent.set(&Transform::from_xy(1.0, 3.0)).unwrap();
    parent.set(&grid(id(12))).unwrap();
    parent.set(&Visibility::Hidden).unwrap();
    parent
        .set(&SpriteSource {
            size: Vec2::new(4.0, 2.0),
            tint: Color::rgba(0.9, 0.35, 0.1, 1.0),
            image: Some(AssetProductRef::primary(asset(300))),
            material: Some(asset(250)),
            ..Default::default()
        })
        .unwrap();
    let mut child = SceneEntity::new(id(12), "Prefab Child");
    child.parent = Some(parent.id);
    child.components.insert(
        ComponentTypeId::new(Visibility::COMPONENT_ID),
        SceneComponent::known(
            Visibility::type_schema().unwrap().version(),
            ComponentValue::map([("mode", ComponentValue::Null)]),
        ),
    );
    child
        .set(&ColliderSource {
            radius: Some(4.5),
            ..Default::default()
        })
        .unwrap();
    let mut prefab = document(100, vec![child, parent]);
    prefab.assets.insert(
        "gate".into(),
        SceneAssetRecord {
            id: asset(250),
            hint: VfsPath::new("assets/gate.mat2d.ron").unwrap(),
        },
    );
    prefab.assets.insert(
        "unused".into(),
        SceneAssetRecord {
            id: asset(17),
            hint: VfsPath::new("assets/unused.png").unwrap(),
        },
    );
    let schemas = catalog();
    let prefab_ron = prefab.to_ron_with(schemas.components()).unwrap();
    assert!(prefab_ron.contains("material: \"@gate\""));
    prefab = SceneDocument::parse_with(&prefab_ron, schemas.components()).unwrap();
    let mut mount = SceneEntity::new(id(1), "Room");
    mount.parent = Some(id(2));
    let mut instance = PrefabInstance::new(asset(220));
    instance.overrides.insert(
        "nara.Transform.translation".into(),
        RawRon::from_ron("(5.0, -2.0, 0.0)").unwrap(),
    );
    mount.prefab = Some(instance);
    let mut source = document(200, vec![SceneEntity::new(id(2), "Scene root"), mount]);

    let load = |id| {
        (id == asset(220))
            .then(|| prefab.clone())
            .ok_or("missing prefab")
    };
    let output = cook_scene(&source, &schemas, load).unwrap();
    let full = ComponentSchemaCatalog::from_components(
        builtin_component_schemas()
            .unwrap()
            .into_iter()
            .chain(schemas.components().iter().cloned()),
    )
    .unwrap();
    let flattened = expand_prefabs(&source, &full, load).unwrap().document;
    source.entities.reverse();
    prefab.entities.reverse();
    let reordered = cook_scene(&source, &full, |_| Ok::<_, &str>(prefab.clone())).unwrap();
    assert_eq!(output.bytes, reordered.bytes);
    assert_eq!(
        output.bytes,
        cook_flattened_scene(&flattened, &full).unwrap().bytes
    );
    assert_eq!(output.prefab_dependencies, [asset(220)]);
    assert_eq!(
        output.asset_dependencies,
        [250, 300, 500].map(|id| AssetProductRef::primary(asset(id)))
    );
    assert_eq!(&output.bytes[..16], b"NSCN\x01\0\0\0\x03\0\0\0\x06\0\0\0");

    let cooked = CookedScene::parse(&output.bytes).unwrap();
    assert_eq!(cooked.asset_dependencies(), output.asset_dependencies);
    let mut world = World::new();
    let spawned = cooked.instantiate(&mut world, &registry()).unwrap();
    assert_eq!(spawned.len(), 3);
    for row in flattened.entities {
        let entity = world.entity(spawned[&row.id]);
        assert_eq!(entity.get::<Name>().unwrap().as_str(), row.name);
        assert_eq!(
            entity.get::<Transform>().cloned(),
            row.typed::<Transform>().unwrap()
        );
        assert_eq!(
            entity.get::<Visibility>().cloned(),
            row.typed::<Visibility>().unwrap()
        );
        assert_eq!(
            entity.get::<SpriteSource>().cloned(),
            row.typed::<SpriteSource>().unwrap()
        );
        assert_eq!(
            entity.get::<ColliderSource>().cloned(),
            row.typed::<ColliderSource>().unwrap()
        );
        assert_eq!(entity.get::<Grid>(), row.typed::<Grid>().unwrap().as_ref());
        assert_eq!(
            entity.get::<ChildOf>().map(ChildOf::parent),
            row.parent.map(|parent| spawned[&parent])
        );
    }
    let room = world.entity(spawned[&id(1)]);
    assert_eq!(
        room.get::<Transform>().unwrap().translation,
        Vec3::new(5.0, -2.0, 0.0)
    );
    assert!(room.contains::<GlobalTransform>() && room.contains::<InheritedVisibility>());
    let grid = room.get::<Grid>().unwrap();
    assert_eq!(
        world.get::<Name>(spawned[&grid.target]).unwrap().as_str(),
        "Prefab Child"
    );
}

#[test]
fn cooked_product_keys_keep_source_and_product_identity() {
    let source_id = asset(500);
    let product = ImportedProductId::subproduct(Uuid::from_u128(2)).unwrap();
    let primary = AssetProductRef::primary(source_id);
    let auxiliary = AssetProductRef::new(source_id, product);
    let other_source = AssetProductRef::new(asset(501), product);
    let expected = ProductRefs {
        implicit: source_id,
        explicit: [other_source, primary, auxiliary, auxiliary]
            .map(AssetRef::Product)
            .to_vec(),
    };

    let entity = id(1);
    let mut row = SceneEntity::new(entity, "Product references");
    row.set(&expected).unwrap();
    let mut authored = document(201, vec![row]);
    authored.assets.insert(
        "bundle".into(),
        SceneAssetRecord {
            id: source_id,
            hint: VfsPath::new("assets/bundle.glb").unwrap(),
        },
    );
    let schemas =
        ComponentSchemaCatalog::from_components([ProductRefs::type_schema().unwrap()]).unwrap();
    let ron = authored.to_ron_with(schemas.components()).unwrap();
    assert!(ron.contains(r#""product:@bundle/primary""#));
    assert!(ron.contains(&format!(r#""product:@bundle/{product}""#)));
    let authored = SceneDocument::parse_with(&ron, schemas.components()).unwrap();
    let output = cook_flattened_scene(&authored, &schemas).unwrap();
    let dependencies = [primary, auxiliary, other_source];
    assert_eq!(output.asset_dependencies, dependencies);
    let keys = dependencies.map(AssetProductRef::to_bytes).concat();
    assert_eq!(&output.bytes[36..36 + keys.len()], keys.as_slice());

    let mut registry = registry();
    registry.register::<ProductRefs>().unwrap();
    let scene = CookedScene::parse(&output.bytes).unwrap();
    assert_eq!(scene.asset_dependencies(), dependencies);
    let mut world = World::new();
    let spawned = scene.instantiate(&mut world, &registry).unwrap();
    assert_eq!(world.get::<ProductRefs>(spawned[&entity]), Some(&expected));
    let entity_count = world.entity_count();

    let mut changed = output.bytes;
    let sibling = AssetProductRef::new(
        source_id,
        ImportedProductId::subproduct(Uuid::from_u128(3)).unwrap(),
    );
    changed[68..100].copy_from_slice(&sibling.to_bytes());
    let scene = CookedScene::parse(&changed).unwrap();
    assert!(matches!(
        scene.instantiate(&mut world, &registry),
        Err(CookedSceneError::MissingAssetReference { asset, .. }) if asset == auxiliary
    ));
    assert_eq!(world.entity_count(), entity_count);

    changed[68..100].copy_from_slice(&primary.to_bytes());
    assert!(matches!(
        CookedScene::parse(&changed),
        Err(CookedSceneError::Format(
            "asset product references must be strictly ascending"
        ))
    ));
}

fn two_rows() -> SceneDocument {
    let mut leaf = SceneEntity::new(id(3), "Leaf");
    leaf.parent = Some(id(4));
    leaf.set(&grid(id(4))).unwrap();
    document(201, vec![SceneEntity::new(id(4), "Root"), leaf])
}

#[test]
fn rejects_broken_headers_identity_tables_and_truncation() {
    let output = cook_flattened_scene(&two_rows(), &catalog()).unwrap();
    let bytes = output.bytes;
    for prefix in 0..bytes.len() {
        assert!(
            CookedScene::parse(&bytes[..prefix]).is_err(),
            "prefix {prefix}"
        );
    }
    let mut changed = bytes.clone();
    for version in [0_u16, 2, 3, 4] {
        changed[4..6].copy_from_slice(&version.to_le_bytes());
        assert!(matches!(
            CookedScene::parse(&changed),
            Err(CookedSceneError::UnsupportedVersion(found)) if found == version
        ));
    }
    changed.copy_from_slice(&bytes);
    changed[6] = 1;
    assert!(matches!(
        CookedScene::parse(&changed),
        Err(CookedSceneError::UnsupportedFlags(1))
    ));
    changed.copy_from_slice(&bytes);
    changed[16] ^= 1;
    assert!(matches!(
        CookedScene::parse(&changed),
        Err(CookedSceneError::SchemaDigestMismatch)
    ));
    changed.copy_from_slice(&bytes);
    let first_asset = 36;
    changed[first_asset..first_asset + 16].fill(0);
    assert!(matches!(
        CookedScene::parse(&changed),
        Err(CookedSceneError::Format("invalid asset product reference"))
    ));
    changed.copy_from_slice(&bytes);
    let first_parent = first_asset + 32 + 4 + 16;
    changed[first_parent..first_parent + 4].copy_from_slice(&2_i32.to_le_bytes());
    assert!(matches!(
        CookedScene::parse(&changed),
        Err(CookedSceneError::InvalidParent { .. })
    ));
    changed[first_parent..first_parent + 4].copy_from_slice(&0_i32.to_le_bytes());
    assert!(matches!(
        CookedScene::parse(&changed),
        Err(CookedSceneError::HierarchyCycle(_))
    ));
    changed.copy_from_slice(&bytes);
    let first_column = first_asset + 32 + 4 + 2 * 20;
    changed[first_column + 48..first_column + 52].copy_from_slice(&2_u32.to_le_bytes());
    assert!(matches!(
        CookedScene::parse(&changed),
        Err(CookedSceneError::Format(
            "invalid column entity order or index"
        ))
    ));
}

#[test]
fn cooked_animation_scopes_require_an_owner_and_allow_unused_maps() {
    let empty = cook_flattened_scene(&two_rows(), &catalog()).unwrap().bytes;
    assert!(CookedScene::parse(&empty).is_ok());
    let binding_start = empty.len() - 8;
    let mut bytes = empty[..binding_start].to_vec();

    let mut orphan = bytes.clone();
    orphan.extend_from_slice(&1_u32.to_le_bytes());
    orphan.extend_from_slice(&[0; 8]); // empty scope and no owners
    assert!(CookedScene::parse(&orphan).is_err());

    bytes.extend_from_slice(&1_u32.to_le_bytes()); // one scope
    bytes.extend_from_slice(&1_u32.to_le_bytes()); // one UUID pair
    bytes.extend_from_slice(Uuid::from_u128(1).as_bytes());
    bytes.extend_from_slice(Uuid::from_u128(3).as_bytes());
    bytes.extend_from_slice(&0_u32.to_le_bytes()); // no owners
    assert!(matches!(
        CookedScene::parse(&bytes),
        Err(CookedSceneError::Format(
            "animation target scopes have no owners"
        ))
    ));

    bytes[binding_start..binding_start + 4].copy_from_slice(&2_u32.to_le_bytes());
    bytes.truncate(bytes.len() - 4);
    bytes.extend_from_slice(&1_u32.to_le_bytes()); // second scope, unused
    bytes.extend_from_slice(Uuid::from_u128(2).as_bytes());
    bytes.extend_from_slice(Uuid::from_u128(4).as_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes()); // one owner
    bytes.extend_from_slice(Uuid::from_u128(3).as_bytes());
    bytes.extend_from_slice(&1_u32.to_le_bytes()); // one lookup
    bytes.extend_from_slice(&0_u32.to_le_bytes()); // first scope
    assert!(CookedScene::parse(&bytes).is_ok());
}

#[test]
fn invalid_typed_payloads_and_incompatible_registries_leave_existing_world_intact() {
    let output = cook_flattened_scene(&two_rows(), &catalog()).unwrap();
    let mut world = World::new();
    let existing = world.spawn(Name::new("existing")).id();
    let initial_count = world.entity_count();
    let mut wrong = CookedRegistry::new();
    wrong
        .register_builtins()
        .unwrap()
        .register::<IncompatibleGrid>()
        .unwrap();
    let scene = CookedScene::parse(&output.bytes).unwrap();
    assert!(matches!(
        scene.instantiate(&mut world, &wrong),
        Err(CookedSceneError::SchemaMismatch {
            component: "game.CookedGrid"
        })
    ));
    let mut incomplete = CookedRegistry::new();
    incomplete.register_builtins().unwrap();
    assert!(matches!(
        scene.instantiate(&mut world, &incomplete),
        Err(CookedSceneError::MissingSchema { .. })
    ));
    assert!(matches!(
        wrong.register::<Grid>(),
        Err(CookedSceneError::DuplicateType { .. })
    ));

    let grid_payload = grid(id(4)).encode_postcard().unwrap();
    let payload_at = output
        .bytes
        .windows(grid_payload.len())
        .position(|candidate| candidate == grid_payload)
        .unwrap();
    let mut changed = output.bytes.clone();
    changed[payload_at] = 2;
    let scene = CookedScene::parse(&changed).unwrap();
    assert!(matches!(
        scene.instantiate(&mut world, &registry()),
        Err(CookedSceneError::Component {
            component: "game.CookedGrid",
            ..
        })
    ));
    changed.copy_from_slice(&output.bytes);
    changed[payload_at + 1..payload_at + 17].copy_from_slice(id(10).as_uuid().as_bytes());
    let scene = CookedScene::parse(&changed).unwrap();
    assert!(
        matches!(scene.instantiate(&mut world, &registry()), Err(CookedSceneError::MissingEntityReference { target, .. }) if target == id(10))
    );
    changed.copy_from_slice(&output.bytes);
    changed[36..52].copy_from_slice(asset(51).as_uuid().as_bytes());
    let scene = CookedScene::parse(&changed).unwrap();
    assert!(
        matches!(scene.instantiate(&mut world, &registry()), Err(CookedSceneError::MissingAssetReference { asset: missing, .. }) if missing == AssetProductRef::primary(asset(500)))
    );

    assert_eq!(world.entity_count(), initial_count);
    assert_eq!(world.get::<Name>(existing).unwrap().as_str(), "existing");
    assert!(world.component_id::<Grid>().is_none());
}

#[test]
fn cook_requires_resolved_prefabs_schemas_and_entity_references() {
    let mut source = two_rows();
    let serialized = source.to_ron_with(catalog().components()).unwrap();
    let opaque = SceneDocument::parse(&serialized).unwrap();
    assert!(matches!(
        cook_flattened_scene(&opaque, &catalog()),
        Err(CookSceneError::Opaque { component, .. }) if component.as_str() == Grid::COMPONENT_ID
    ));
    source.entities[0].prefab = Some(PrefabInstance::new(asset(123)));
    assert!(matches!(
        cook_flattened_scene(&source, &catalog()),
        Err(CookSceneError::UnexpandedPrefab(_))
    ));
    source.entities[0].prefab = None;
    source.entities[1].set(&grid(id(9))).unwrap();
    assert!(
        matches!(cook_flattened_scene(&source, &catalog()), Err(CookSceneError::MissingEntityReference { target, .. }) if target == id(9))
    );
    assert!(matches!(
        cook_flattened_scene(&source, &ComponentSchemaCatalog::default()),
        Err(CookSceneError::MissingSchema { .. })
    ));

    let empty = document(100, vec![]);
    let output = cook_flattened_scene(&empty, &catalog()).unwrap();
    assert_eq!(output.bytes.len(), 48);
    let scene = CookedScene::parse(&output.bytes).unwrap();
    assert!(
        scene
            .instantiate(&mut World::new(), &CookedRegistry::new())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn source_only_schema_is_rejected_for_cook_and_native_registration() {
    #[derive(Component, Debug, PartialEq)]
    struct SourceOnly;

    impl Schema for SourceOnly {
        const COMPONENT_ID: &'static str = "game.SourceOnly";

        fn type_schema() -> Result<TypeSchema, ComponentCodecError> {
            Ok(TypeSchema::new(
                ComponentTypeId::new(Self::COMPONENT_ID),
                "Source Only",
                ComponentSchemaVersion::ONE,
            ))
        }

        fn encode_component(&self) -> Result<ComponentValue, ComponentCodecError> {
            Ok(ComponentValue::Map(BTreeMap::new()))
        }

        fn decode_component(value: ComponentValueRef<'_>) -> Result<Self, ComponentCodecError> {
            validate_component_value(&Self::type_schema()?, value)?;
            Ok(Self)
        }
    }

    let schemas =
        ComponentSchemaCatalog::from_components([SourceOnly::type_schema().unwrap()]).unwrap();
    let entity = id(1);
    let mut source = document(100, vec![SceneEntity::new(entity, "Authored")]);
    assert!(cook_flattened_scene(&source, &schemas).is_ok());
    source.entities[0].set(&SourceOnly).unwrap();
    let ron = source.to_ron_with(schemas.components()).unwrap();
    let source = SceneDocument::parse_with(&ron, schemas.components()).unwrap();
    assert_eq!(
        source.entities[0].typed::<SourceOnly>().unwrap(),
        Some(SourceOnly)
    );

    assert!(matches!(
        cook_flattened_scene(&source, &schemas),
        Err(CookSceneError::Component {
            entity: row,
            component,
            source: ComponentCodecError::PostcardUnavailable,
        }) if row == entity && component.as_str() == SourceOnly::COMPONENT_ID
    ));
    assert!(matches!(
        CookedRegistry::new().register::<SourceOnly>(),
        Err(CookedSceneError::Schema {
            component: SourceOnly::COMPONENT_ID,
            source: ComponentCodecError::PostcardUnavailable,
        })
    ));
}

#[test]
fn builtins_decode_tags_and_wire_separates_immediate_and_deferred_assets() {
    use nara_scene::{Tags, cook::cook_prefab, cooked::CookedPrefab};

    #[derive(Component, Schema, Debug, PartialEq)]
    #[schema(crate = "nara_reflect", id = "game.DemandSplit", version = 1)]
    struct DemandSplit {
        immediate: Option<AssetId>,
        #[schema(asset_demand = deferred)]
        deferred: Option<AssetId>,
    }

    let immediate_only = asset(601);
    let deferred_only = asset(602);
    let shared = asset(603);
    let schemas =
        ComponentSchemaCatalog::from_components([DemandSplit::type_schema().unwrap()]).unwrap();

    let mut entity_a = SceneEntity::new(id(10), "A");
    entity_a
        .set(&Tags::single("hero").with_tag("playable"))
        .unwrap();
    entity_a
        .set(&DemandSplit {
            immediate: Some(immediate_only),
            deferred: Some(deferred_only),
        })
        .unwrap();
    let mut entity_b = SceneEntity::new(id(11), "B");
    entity_b
        .set(&DemandSplit {
            immediate: Some(shared),
            deferred: Some(shared),
        })
        .unwrap();
    let source = document(600, vec![entity_a.clone(), entity_b]);

    let scene_out = cook_flattened_scene(&source, &schemas).unwrap();
    assert_eq!(
        scene_out.asset_dependencies,
        [
            AssetProductRef::primary(immediate_only),
            AssetProductRef::primary(shared),
        ]
    );
    assert_eq!(
        scene_out.deferred_asset_dependencies,
        [AssetProductRef::primary(deferred_only)]
    );
    let cooked = CookedScene::parse(&scene_out.bytes).unwrap();
    assert_eq!(cooked.asset_dependencies(), scene_out.asset_dependencies);
    assert_eq!(
        cooked.deferred_asset_dependencies(),
        scene_out.deferred_asset_dependencies
    );
    assert_eq!(
        cooked.all_asset_dependencies().collect::<Vec<_>>(),
        [
            AssetProductRef::primary(immediate_only),
            AssetProductRef::primary(shared),
            AssetProductRef::primary(deferred_only),
        ]
    );

    let mut native = CookedRegistry::new();
    native
        .register_builtins()
        .unwrap()
        .register::<DemandSplit>()
        .unwrap();
    let mut world = World::new();
    let spawned = cooked.instantiate(&mut world, &native).unwrap();
    assert_eq!(
        world.get::<Tags>(spawned[&id(10)]),
        Some(&Tags::single("hero").with_tag("playable"))
    );

    // Overlapping immediate & deferred tables must be rejected at parse time.
    let mut overlap = scene_out.bytes.clone();
    let deferred_first = 36 + 2 * 32 + 4;
    overlap[deferred_first..deferred_first + 32]
        .copy_from_slice(&AssetProductRef::primary(shared).to_bytes());
    assert!(matches!(
        CookedScene::parse(&overlap),
        Err(CookedSceneError::Format(
            "asset product reference cannot be both immediate and deferred"
        ))
    ));

    // Moving an immediate reference into only the deferred table must be rejected during decode.
    let mut single_row = SceneEntity::new(id(12), "Single");
    single_row
        .set(&DemandSplit {
            immediate: Some(immediate_only),
            deferred: None,
        })
        .unwrap();
    let mut smuggled = cook_flattened_scene(&document(601, vec![single_row]), &schemas)
        .unwrap()
        .bytes;
    // Immediate table at [32..68] has count=1 + immediate_only; deferred count=0 at [68..72].
    // Rewrite as immediate count=0, deferred count=1 + immediate_only.
    let product_bytes = AssetProductRef::primary(immediate_only).to_bytes();
    smuggled[32..36].copy_from_slice(&0_u32.to_le_bytes());
    smuggled[36..40].copy_from_slice(&1_u32.to_le_bytes());
    smuggled[40..72].copy_from_slice(&product_bytes);
    let parsed = CookedScene::parse(&smuggled).unwrap();
    assert!(parsed.asset_dependencies().is_empty());
    assert_eq!(
        parsed.deferred_asset_dependencies(),
        [AssetProductRef::primary(immediate_only)]
    );
    assert!(matches!(
        parsed.prepare(&native),
        Err(CookedSceneError::MissingAssetReference {
            component: "game.DemandSplit",
            asset: missing,
            ..
        }) if missing == AssetProductRef::primary(immediate_only)
    ));

    // Prefabs preserve identical immediate/deferred separation and native Tags decoding.
    let prefab_doc = document(602, vec![entity_a]);
    let prefab_out = cook_prefab(asset(604), &prefab_doc, &schemas, |_| {
        Err::<SceneDocument, _>("unexpected prefab")
    })
    .unwrap();
    assert_eq!(
        prefab_out.asset_dependencies,
        [AssetProductRef::primary(immediate_only)]
    );
    assert_eq!(
        prefab_out.deferred_asset_dependencies,
        [AssetProductRef::primary(deferred_only)]
    );
    let parsed_prefab = CookedPrefab::parse(&prefab_out.bytes).unwrap();
    assert_eq!(
        parsed_prefab.asset_dependencies(),
        prefab_out.asset_dependencies
    );
    assert_eq!(
        parsed_prefab.deferred_asset_dependencies(),
        prefab_out.deferred_asset_dependencies
    );
    let prepared = parsed_prefab.prepare(&native, id(99)).unwrap();
    assert_eq!(
        prepared.scene().row(id(99)).unwrap().get::<Tags>(),
        Some(&Tags::single("hero").with_tag("playable"))
    );
}

#[test]
fn orientation_planes_and_collider_variants_round_trip_through_ron_and_cook() {
    use nara_scene::components::{ColliderGeometrySource, ColliderShapeSource, TileOrientations};
    let mut plane = TileOrientations::default();
    plane.set(4, true, false, 3);
    let map = TilemapSource {
        projection: Default::default(),
        tileset: AssetProductRef::primary(asset(101)),
        width: 5,
        height: 1,
        tile_size: Vec2::new(8.0, 16.0),
        origin_x: -4,
        origin_y: -1,
        layer: -2,
        cells: vec![1, 0, 0, 0, u16::MAX].into(),
    };
    let shape = ColliderGeometrySource {
        shape: ColliderShapeSource::Polyline {
            vertices: vec![Vec2::ZERO, Vec2::X, Vec2::ONE],
        },
    };
    let mut row = SceneEntity::new(id(21), "Path");
    row.set(&shape).unwrap();
    row.set(&map).unwrap();
    row.set(&plane).unwrap();
    let ron = document(31, vec![row]).to_ron().unwrap();
    let mut parsed = SceneDocument::parse(&ron).unwrap();
    let bytes = cook_flattened_scene(&parsed, &catalog()).unwrap().bytes;
    let scene = CookedScene::parse(&bytes).unwrap();
    let prepared = scene.prepare(&registry()).unwrap();
    let row = prepared.rows().next().unwrap();
    assert_eq!(row.get::<ColliderGeometrySource>(), Some(&shape));
    let grid = row
        .get::<TilemapSource>()
        .unwrap()
        .grid(row.get::<TileOrientations>());
    assert_eq!(grid.ids()[4], u16::MAX);
    assert_eq!(grid.orientation(4), (true, false, 3));
    plane.set(5, true, false, 0);
    assert!(plane.validate_for(&map).is_err());
    assert!(
        parsed.entities[0]
            .set(&ColliderGeometrySource {
                shape: ColliderShapeSource::Segment {
                    a: Vec2::X,
                    b: Vec2::X,
                },
            })
            .is_err()
    );
    parsed.entities[0]
        .components
        .get_mut(&nara_reflect::ComponentTypeId::new(
            ColliderGeometrySource::COMPONENT_ID,
        ))
        .unwrap()
        .value_mut()
        .unwrap()
        .set_path(
            &"shape".parse().unwrap(),
            nara_reflect::ComponentValue::map([(
                "Segment",
                nara_reflect::ComponentValue::map([
                    ("a", nara_reflect::SchemaValue::encode(&Vec2::X).unwrap()),
                    ("b", nara_reflect::SchemaValue::encode(&Vec2::X).unwrap()),
                ]),
            )]),
        )
        .unwrap();
    assert!(cook_flattened_scene(&parsed, &catalog()).is_err());
}

mod retired_camera_columns {
    use super::*;
    fn check<T: Schema>(value: T) {
        let mut row = SceneEntity::new(id(10), "retired camera");
        row.set(&value).unwrap();
        row.set(&nara_scene::components::AnimationSource { clip: asset(103) })
            .unwrap();
        row.set(&CameraSource::default()).unwrap();
        let doc = document(30, vec![row]);
        let schemas = ComponentSchemaCatalog::from_components([T::type_schema().unwrap()]).unwrap();
        let scene = cook_flattened_scene(&doc, &schemas).unwrap();
        let prefab = cook_prefab(asset(80), &doc, &schemas, |_| Err("unexpected prefab")).unwrap();
        let registry = registry();
        for policy in [UnknownComponentPolicy::Reject, UnknownComponentPolicy::Skip] {
            let a = CookedScene::parse(&scene.bytes)
                .and_then(|s| s.prepare_with_policy(&registry, policy).map(|_| ()));
            let b = CookedPrefab::parse(&prefab.bytes)
                .and_then(|s| s.prepare_with_policy(&registry, id(11), policy).map(|_| ()));
            for (kind, result) in [("NSCN", a), ("NPRF", b)] {
                assert!(
                    matches!(result,Err(CookedSceneError::RetiredComponent{component}) if component==T::COMPONENT_ID),
                    "{kind} {policy:?} {} {result:?}",
                    T::COMPONENT_ID
                );
                #[cfg(feature = "runtime")]
                super::super::runtime_prefab::assert_camera_rejected(
                    if kind == "NSCN" {
                        &scene.bytes
                    } else {
                        &prefab.bytes
                    },
                    policy,
                    T::COMPONENT_ID,
                );
            }
        }
    }
    macro_rules! retired {
        ($name:ident,$id:literal) => {
            #[test]
            fn $name() {
                #[derive(Schema)]
                #[schema(crate="nara_reflect",id=$id,version=1)]
                struct Column {
                    enabled: bool,
                }
                check(Column { enabled: false });
            }
        };
    }
    retired!(camera2d_source, "nara.Camera2dSource");
    retired!(camera3d_source, "nara.Camera3dSource");
    retired!(projection3d_source, "nara.Projection3dSource");
    retired!(camera2d, "nara.Camera2d");
    retired!(camera3d, "nara.Camera3d");
    retired!(camera_brain2d, "nara.CameraBrain2d");
    retired!(camera_brain3d, "nara.CameraBrain3d");
    retired!(virtual_camera2d, "nara.VirtualCamera2d");
    retired!(virtual_camera3d, "nara.VirtualCamera3d");
    retired!(camera_rig2d, "nara.CameraRig2d");
    retired!(camera_framing2d, "nara.CameraFraming2d");
    retired!(camera_bounds2d, "nara.CameraBounds2d");
    retired!(camera_shake2d, "nara.CameraShake2d");
    retired!(camera_shake3d, "nara.CameraShake3d");
    retired!(camera_lens3d, "nara.CameraLens3d");

    #[test]
    fn nested_mount_cannot_hide_a_retired_camera() {
        #[derive(Schema)]
        #[schema(id = "nara.CameraBrain3d", version = 1)]
        struct Brain {
            channel: u32,
        }
        let mut row = SceneEntity::new(id(17), "brain");
        row.set(&Brain { channel: 0 }).unwrap();
        let inner = document(32, vec![row]);
        let mut mount = SceneEntity::new(id(12), "nested");
        mount.parent = Some(id(11));
        mount.prefab = Some(PrefabInstance::new(asset(82)));
        let outer = document(31, vec![SceneEntity::new(id(11), "outer"), mount]);
        let schemas =
            ComponentSchemaCatalog::from_components([Brain::type_schema().unwrap()]).unwrap();
        let p = cook_prefab(asset(81), &outer, &schemas, |_| {
            Ok::<_, &str>(inner.clone())
        })
        .unwrap();
        assert!(matches!(
            CookedPrefab::parse(&p.bytes),
            Err(CookedSceneError::RetiredComponent {
                component: Brain::COMPONENT_ID
            })
        ));
    }
    #[test]
    fn digest_mismatch_and_business_skip_stay_distinct() {
        let mut row = SceneEntity::new(id(10), "valid");
        row.set(&CameraSource::pbr_3d()).unwrap();
        row.set(&grid(id(10))).unwrap();
        let doc = document(31, vec![row]);
        let mut bytes = cook_flattened_scene(&doc, &catalog()).unwrap().bytes;
        let mut reg = CookedRegistry::new();
        reg.register_builtins().unwrap();
        let scene = CookedScene::parse(&bytes).unwrap();
        let prepared = scene
            .prepare_with_policy(&reg, UnknownComponentPolicy::Skip)
            .unwrap();
        assert_eq!(prepared.skipped_components().len(), 1);
        assert_eq!(
            prepared.row(id(10)).unwrap().get::<CameraSource>(),
            Some(&CameraSource::pbr_3d())
        );
        bytes[16] ^= 1;
        assert!(matches!(
            CookedScene::parse(&bytes),
            Err(CookedSceneError::SchemaDigestMismatch)
        ));
    }
}

#[test]
fn camera_v1_full_fields_round_trip_through_both_containers() {
    use nara_scene::components::{CameraShadingSource, PixelCanvasSource, RasterRect, UnitRect};
    let flat = CameraSource {
        enabled: false,
        order: -7,
        viewport_clear: true,
        clear_color: Some(Color::WHITE),
        viewport: Some(RasterRect {
            x: 3,
            y: 9,
            width: 143,
            height: 91,
        }),
        render_layers: Some(0x8000_0000_0000_0005),
        pixel_art: Some(PixelCanvasSource {
            width: 640,
            height: 360,
            integer_scaling: false,
            pixel_snap: false,
            nearest_sampling: false,
        }),
        parallax: false,
        zoom: 2.5,
        ..CameraSource::flat_2d()
    };
    let pbr = CameraSource {
        normalized_viewport: Some(UnitRect {
            left: 0.25,
            top: 0.,
            right: 0.75,
            bottom: 1.,
        }),
        orthographic_height: Some(3.),
        fov_y: 1.2,
        near: 0.2,
        far: Some(113.),
        zoom: 1.5,
        aspect_ratio: Some(1.4),
        msaa_4x: true,
        shading: CameraShadingSource::Wireframe,
        exposure: -1.25,
        ..CameraSource::pbr_3d()
    };
    for value in [flat, pbr] {
        let mut row = SceneEntity::new(id(10), "camera");
        row.set(&value).unwrap();
        let doc = document(1, vec![row]);
        let doc = SceneDocument::parse(&doc.to_ron().unwrap()).unwrap();
        assert_eq!(
            doc.entities[0].typed::<CameraSource>().unwrap(),
            Some(value)
        );
        let scene = cook_flattened_scene(&doc, &catalog()).unwrap();
        let prefab = cook_prefab(asset(10), &doc, &catalog(), |_| Err("unexpected")).unwrap();
        let s = CookedScene::parse(&scene.bytes).unwrap();
        let p = CookedPrefab::parse(&prefab.bytes).unwrap();
        let registry = registry();
        assert_eq!(
            s.prepare(&registry)
                .unwrap()
                .row(id(10))
                .unwrap()
                .get::<CameraSource>(),
            Some(&value)
        );
        assert_eq!(
            p.prepare(&registry, id(99))
                .unwrap()
                .scene()
                .row(id(99))
                .unwrap()
                .get::<CameraSource>(),
            Some(&value)
        );
    }
}

#[test]
fn camera_column_schema_mismatch_with_valid_container_digest_is_fatal() {
    let mut row = SceneEntity::new(id(10), "camera");
    row.set(&CameraSource::pbr_3d()).unwrap();
    let doc = document(30, vec![row]);
    let hash = *CameraSource::type_schema()
        .unwrap()
        .postcard_schema_hash()
        .as_bytes();
    let digest = |column: &[u8]| {
        let name = Name::type_schema().unwrap().postcard_schema_hash();
        let mut columns = [
            (CameraSource::COMPONENT_ID, column),
            (Name::COMPONENT_ID, name.as_bytes().as_slice()),
        ]
        .map(|(id, schema)| {
            let mut h = blake3::Hasher::new();
            h.update(b"nara.nscn.component-id.v1\0");
            h.update(id.as_bytes());
            (
                u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap()),
                schema,
            )
        });
        columns.sort_by_key(|v| v.0);
        let mut h = blake3::Hasher::new();
        h.update(b"nara.nscn.schema-set.v1\0");
        for (id, schema) in columns {
            h.update(&id.to_le_bytes());
            h.update(schema);
        }
        h.finalize()
    };
    for (offset, mut bytes) in [
        (16, cook_flattened_scene(&doc, &catalog()).unwrap().bytes),
        (
            20,
            cook_prefab(asset(80), &doc, &catalog(), |_| Err("unexpected"))
                .unwrap()
                .bytes,
        ),
    ] {
        let i = bytes.windows(32).position(|v| v == hash).unwrap();
        assert_eq!(&bytes[offset..offset + 16], &digest(&hash).as_bytes()[..16]);
        bytes[i] ^= 1;
        let header = digest(&bytes[i..i + 32]);
        bytes[offset..offset + 16].copy_from_slice(&header.as_bytes()[..16]);
        for policy in [UnknownComponentPolicy::Reject, UnknownComponentPolicy::Skip] {
            let result = if offset == 16 {
                CookedScene::parse(&bytes)
                    .unwrap()
                    .prepare_with_policy(&registry(), policy)
                    .map(|_| ())
            } else {
                CookedPrefab::parse(&bytes)
                    .unwrap()
                    .prepare_with_policy(&registry(), id(11), policy)
                    .map(|_| ())
            };
            assert!(
                matches!(
                    result,
                    Err(CookedSceneError::SchemaMismatch {
                        component: "nara.Camera"
                    })
                ),
                "{result:?}"
            );
            #[cfg(feature = "runtime")]
            super::runtime_prefab::assert_camera_rejected(&bytes, policy, "nara.Camera");
        }
    }
}

#[test]
fn unrepresentable_camera_matrices_are_rejected_at_decode_and_cook() {
    use nara_reflect::SchemaValue;
    for (name, value) in [("fov_y", f32::from_bits(1)), ("near", f32::MAX * 0.75)] {
        let mut row = SceneEntity::new(id(10), "camera");
        row.set(&CameraSource {
            far: Some(f32::MAX),
            ..CameraSource::pbr_3d()
        })
        .unwrap();
        let record = row
            .components
            .get_mut(&ComponentTypeId::new(CameraSource::COMPONENT_ID))
            .unwrap();
        record
            .value_mut()
            .unwrap()
            .set_path(&name.parse().unwrap(), value.encode().unwrap())
            .unwrap();
        assert!(record.typed::<CameraSource>().is_err());
        let doc = document(30, vec![row]);
        assert!(cook_flattened_scene(&doc, &catalog()).is_err());
        assert!(cook_prefab(asset(80), &doc, &catalog(), |_| Err("unexpected")).is_err());
    }
}

#[test]
fn tilemap_ron_without_projection_defaults_and_projected_edits_round_trip() {
    use nara_asset::{TileGridProjection2d, TileStaggerIndex};
    let mut scene = SceneDocument::parse(r#"Scene(
        version: 1,
        id: "f1c2a96d-38f4-4c7a-92eb-03ab7843dd02",
        assets: {"deck": (id: "0193f100-2222-7000-8000-000000000104", hint: "deck.tileset.ron")},
        entities: [(
            id: "4f99b201-2a5e-4872-8d3d-000000000001",
            name: "Deck",
            components: { "nara.TilemapSource": (tileset: "@deck", tile_size: (32.0, 16.0), width: 1, height: 1, cells: [1]) },
        )],
    )"#).unwrap();
    let mut map = scene.entities[0].typed::<TilemapSource>().unwrap().unwrap();
    assert_eq!(map.projection, TileGridProjection2d::Orthogonal);
    map.projection = TileGridProjection2d::HexPointy {
        stagger_index: TileStaggerIndex::Even,
        hex_side_length: 5.,
    };
    scene.entities[0].set(&map).unwrap();
    let reloaded = SceneDocument::parse(&scene.to_ron().unwrap()).unwrap();
    assert_eq!(
        reloaded.entities[0].typed::<TilemapSource>().unwrap(),
        Some(map)
    );
}
