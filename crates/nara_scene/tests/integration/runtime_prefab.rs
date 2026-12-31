use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetLoadContext, AssetLoader, AssetPlugin, Assets, NpakEntryKind,
    RuntimeAssetMode, RuntimeAssetSource, load_asset_sync,
    source::{MemoryAssetSource, asset_id_path},
};
use nara_core::{AssetId, EntityUuid, Vec3};
use nara_ecs::{
    ChildOf, Children, Component, Entity, EntityRef, Messages, On, Query, Res, ResMut, Resource,
    Without, World, bevy_ecs::resource::IsResource,
};
use nara_reflect::{
    ComponentRegistryPlugin, ComponentSchemaCatalog, ComponentTypeId, ComponentValue, Schema,
    SchemaValue,
};
use nara_scene::{
    Name, PrefabAsset, PrefabCommandsExt, PrefabInstantiateOptions, PrefabMember, PrefabOrigin,
    PrefabParentUnloadPolicy, PrefabReady, RegisterSceneComponent, SceneAsset, SceneError,
    SceneEvent, SceneInstanceId, SceneInstantiateOptions, SceneManager, SceneMember, ScenePlugin,
    authoring::{PrefabInstance, RawRon, SceneDocument, SceneEntity, prefab::PrefabError},
    components::AnimationSource,
    cook::{CookSceneError, CookedPrefabOutput, cook_flattened_scene, cook_prefab},
    cooked::{CookedPrefab, CookedRegistry, CookedSceneError},
    instantiate_prefab_asset_sync, instantiate_prefab_sync, instantiate_scene_asset_sync,
    register_scene_dependency_validator,
    spatial::{OriginExempt, Transform, Visibility},
    switch_scene_asset_sync,
};
use uuid::Uuid;

const ROOT: u128 = u128::MAX;
const MOUNT: u128 = 20;
const ATTACHMENT: u128 = 21;
const TARGET: u128 = 31;
const PLAYER: u128 = 32;
const PREFAB: u128 = 100;
const DELEGATE: u128 = 101;
const INNER: u128 = 102;
const CLIP: u128 = 103;

#[derive(Debug, PartialEq, SchemaValue)]
struct LinkRecord {
    peer: EntityUuid,
}

#[derive(Debug, PartialEq, SchemaValue)]
enum LinkChoice {
    #[schema(discriminant = 1)]
    Local { target: EntityUuid },
    #[schema(discriminant = 2)]
    None,
}

#[derive(Component, Debug, PartialEq, Schema)]
#[schema(id = "fixture.PrefabLinks", version = 1)]
struct Links {
    direct: EntityUuid,
    optional: Option<EntityUuid>,
    list: Vec<EntityUuid>,
    record: LinkRecord,
    choice: LinkChoice,
    dynamic: BTreeMap<String, ComponentValue>,
}

#[derive(Component, Debug, PartialEq, Schema)]
#[schema(id = "fixture.TargetSet", version = 1)]
struct TargetSet {
    targets: BTreeSet<EntityUuid>,
}

#[derive(Component, Debug, PartialEq, Schema)]
#[schema(id = "fixture.Target", version = 1, transparent)]
struct Target(EntityUuid);

impl Links {
    fn new(target: EntityUuid, parent: EntityUuid) -> Self {
        Self {
            direct: target,
            optional: Some(parent),
            list: vec![target, parent],
            record: LinkRecord { peer: target },
            choice: LinkChoice::Local { target: parent },
            dynamic: BTreeMap::from([(
                "links".into(),
                ComponentValue::List(vec![ComponentValue::map([
                    ("target", ComponentValue::EntityReference(target)),
                    ("parent", ComponentValue::EntityReference(parent)),
                    ("text", ComponentValue::String("keep me".into())),
                ])]),
            )]),
        }
    }
}

#[derive(Component, Schema)]
#[schema(id = "fixture.PrefabLinks", version = 2)]
struct IncompatibleLinks {
    wrong: u32,
}

fn entity(number: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::from_u128(number)).unwrap()
}

fn asset(number: u128) -> AssetId {
    AssetId::try_from_uuid(Uuid::from_u128(number)).unwrap()
}

fn child(namespace: EntityUuid, segment: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(Uuid::new_v5(
        &namespace.as_uuid(),
        entity(segment).as_uuid().as_bytes(),
    ))
    .unwrap()
}

fn document(number: u128, entities: Vec<SceneEntity>) -> SceneDocument {
    let mut document = SceneDocument::new(Uuid::from_u128(number).to_string().parse().unwrap());
    document.entities = entities;
    document
}

fn row(number: u128, name: &str, parent: Option<u128>) -> SceneEntity {
    let mut row = SceneEntity::new(entity(number), name);
    row.parent = parent.map(entity);
    row
}

fn mount(number: u128, parent: Option<u128>, prefab: u128) -> SceneEntity {
    let mut row = row(number, "", parent);
    row.prefab = Some(PrefabInstance::new(asset(prefab)));
    row
}

fn catalog() -> ComponentSchemaCatalog {
    let mut schemas = nara_scene::authoring::builtin_component_schemas().unwrap();
    schemas.extend([
        Links::type_schema().unwrap(),
        TargetSet::type_schema().unwrap(),
        Target::type_schema().unwrap(),
    ]);
    ComponentSchemaCatalog::from_components(schemas).unwrap()
}

fn registry() -> CookedRegistry {
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<Links>()
        .unwrap()
        .register::<TargetSet>()
        .unwrap()
        .register::<Target>()
        .unwrap();
    registry
}

#[test]
fn prefab_preflights_an_exempt_root_against_the_attachment_domain() {
    let mut root = row(ROOT, "Exempt root", None);
    root.set(&OriginExempt).unwrap();
    root.set(&Transform::from_xy(1.0, 2.0)).unwrap();
    let output = cook_single(document(700, vec![root]), &catalog());
    let prefab = PrefabAsset::from_cooked(output.bytes).unwrap();
    let mut app = app(cooked_source([]));
    let world = app.world_mut().unwrap();
    let parent = world.spawn(Transform::from_xy(4.0, 5.0)).id();
    let relay = world.spawn(ChildOf(parent)).id();
    let before = world.entity_count();
    let instance = entity(701);
    let options = PrefabInstantiateOptions::default()
        .with_instance_uuid(instance)
        .with_parent(relay);
    assert!(matches!(
        instantiate_prefab_asset_sync(world, asset(PREFAB), &prefab, options),
        Err(SceneError::Cooked(CookedSceneError::OriginDomainConflict(root))) if root == instance
    ));
    assert_eq!(world.entity_count(), before);
    assert!(world.get::<Children>(relay).is_none());

    let domain = world
        .spawn((OriginExempt, Transform::from_xy(4.0, 5.0)))
        .id();
    let options = PrefabInstantiateOptions::default()
        .with_instance_uuid(instance)
        .with_parent(domain);
    let spawned = instantiate_prefab_asset_sync(world, asset(PREFAB), &prefab, options).unwrap();
    assert_eq!(world.get::<ChildOf>(spawned.root).unwrap().parent(), domain);
}

#[test]
fn prefab_hooks_cannot_create_an_invalid_external_origin_domain_before_ready() {
    #[derive(Resource)]
    struct Relay(Entity);

    let mut root = row(ROOT, "Exempt root", None);
    root.set(&OriginExempt).unwrap();
    root.set(&Transform::IDENTITY).unwrap();
    let prefab =
        PrefabAsset::from_cooked(cook_single(document(700, vec![root]), &catalog()).bytes).unwrap();
    let mut app = app(cooked_source([]));
    let world = app.world_mut().unwrap();
    world.init_resource::<ReadyEvents>();
    world.add_observer(|ready: On<PrefabReady>, mut events: ResMut<ReadyEvents>| {
        events.0.push(*ready.event());
    });
    let relay = world.spawn_empty().id();
    world.insert_resource(Relay(relay));
    world
        .register_component_hooks::<PrefabOrigin>()
        .on_add(|mut world, _| {
            let relay = world.resource::<Relay>().0;
            world.commands().entity(relay).insert(Transform::IDENTITY);
        });
    let count = world.entity_count();
    let revision = world.resource::<SceneManager>().revision();
    let instance = entity(701);
    assert!(
        matches!(instantiate_prefab_asset_sync(world, asset(PREFAB), &prefab,
        PrefabInstantiateOptions::default().with_parent(relay).with_instance_uuid(instance)),
        Err(SceneError::Cooked(CookedSceneError::OriginDomainConflict(root))) if root == instance)
    );
    assert!(world.get::<Transform>(relay).is_some());
    assert_eq!(world.entity_count(), count);
    assert!(world.get::<Children>(relay).is_none());
    assert!(world.resource::<ReadyEvents>().0.is_empty());
    assert_eq!(world.resource::<SceneManager>().revision(), revision);
    assert_eq!(
        world.resource::<SceneManager>().ready_instances().count(),
        0
    );
}

#[test]
fn additive_scene_missing_parent_keeps_its_typed_error_before_origin_preflight() {
    let mut app = app(cooked_source([]));
    let scene = SceneAsset::from_cooked(
        cook_flattened_scene(&document(700, vec![row(10, "Root", None)]), &catalog())
            .unwrap()
            .bytes,
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let parent = world.spawn_empty().id();
    world.despawn(parent);
    assert!(
        matches!(instantiate_scene_asset_sync(world, asset(700), &scene, SceneInstantiateOptions { parent: Some(parent), ..Default::default() }),
        Err(SceneError::MissingParent { parent: missing, .. }) if missing == parent)
    );
}

fn nested_prefabs() -> BTreeMap<AssetId, SceneDocument> {
    let mut outer = mount(ROOT, None, DELEGATE);
    outer.prefab.as_mut().unwrap().overrides.insert(
        "nara.Transform::translation.z".into(),
        RawRon::from_ron("3.0").unwrap(),
    );
    let mut delegated_root = row(10, "Delegated root", None);
    delegated_root.set(&Transform::from_xy(2.0, 3.0)).unwrap();
    let mut nested_mount = mount(MOUNT, Some(10), INNER);
    nested_mount
        .set(&Links::new(entity(TARGET), entity(ATTACHMENT)))
        .unwrap();
    let component = ComponentTypeId::new(Links::COMPONENT_ID);
    let added = nested_mount.components.remove(&component).unwrap();
    let placement = nested_mount.prefab.as_mut().unwrap();
    placement.added_components.insert(component, added);
    placement
        .removed_components
        .insert(ComponentTypeId::new(Visibility::COMPONENT_ID));
    placement.overrides.insert(
        format!("child:{}/nara.Transform::translation.y", entity(TARGET)),
        RawRon::from_ron("5.0").unwrap(),
    );
    placement.overrides.insert(
        format!("child:{}/fixture.PrefabLinks::record.peer", entity(TARGET)),
        RawRon::from_ron(&format!("\"{}\"", entity(TARGET))).unwrap(),
    );
    placement.overrides.insert(
        format!("child:{}/nara.AnimationSource::clip", entity(PLAYER)),
        RawRon::from_ron(&format!("\"{}\"", asset(CLIP))).unwrap(),
    );

    let mut inner_root = row(30, "Inner root", None);
    inner_root.set(&Visibility::default()).unwrap();
    let mut target = row(TARGET, "Target", Some(30));
    target.set(&Transform::from_xy(3.0, 4.0)).unwrap();
    target.set(&Links::new(entity(PLAYER), entity(30))).unwrap();
    let mut player = row(PLAYER, "Player", Some(TARGET));
    player.set(&AnimationSource { clip: asset(CLIP) }).unwrap();

    BTreeMap::from([
        (asset(PREFAB), document(PREFAB, vec![outer])),
        (
            asset(DELEGATE),
            document(
                DELEGATE,
                vec![
                    row(ATTACHMENT, "Authored attachment", Some(MOUNT)),
                    nested_mount,
                    delegated_root,
                ],
            ),
        ),
        (
            asset(INNER),
            document(INNER, vec![target, inner_root, player]),
        ),
    ])
}

fn cook_nested(prefabs: &BTreeMap<AssetId, SceneDocument>) -> CookedPrefabOutput {
    cook_prefab(asset(PREFAB), &prefabs[&asset(PREFAB)], &catalog(), |id| {
        prefabs.get(&id).cloned().ok_or("no prefab")
    })
    .unwrap()
}

fn cook_single(doc: SceneDocument, schemas: &ComponentSchemaCatalog) -> CookedPrefabOutput {
    cook_prefab(asset(PREFAB), &doc, schemas, |_| Err("unexpected prefab")).unwrap()
}

struct FixtureClip;

struct FixtureClipLoader;

impl AssetLoader for FixtureClipLoader {
    type Asset = FixtureClip;
    type Error = std::convert::Infallible;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::PropertyAnimation)
    }

    fn load(&self, _: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        Ok(FixtureClip)
    }
}

fn cooked_source(
    entries: impl IntoIterator<Item = (AssetId, NpakEntryKind, Vec<u8>)>,
) -> RuntimeAssetSource {
    let mut files = MemoryAssetSource::new();
    let mut kinds = Vec::new();
    for (id, kind, bytes) in entries {
        files.insert(&asset_id_path(id), bytes).unwrap();
        kinds.push((id, kind));
    }
    RuntimeAssetSource::from_memory_with_kinds(RuntimeAssetMode::Cooked, files, kinds)
}

fn app(source: RuntimeAssetSource) -> App {
    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    app.register_asset_loader(FixtureClipLoader).unwrap();
    app.set_asset_source(source).unwrap();
    app.register_scene_component::<Links>().unwrap();
    app.register_scene_component::<TargetSet>().unwrap();
    app.register_scene_component::<Target>().unwrap();
    app
}

fn nested_source(cooked: CookedPrefabOutput) -> RuntimeAssetSource {
    cooked_source([
        (asset(PREFAB), NpakEntryKind::Prefab, cooked.bytes),
        (asset(CLIP), NpakEntryKind::PropertyAnimation, vec![1]),
    ])
}

#[test]
fn prefab_instance_ids_replay_in_spawn_order_and_restore_from_a_checkpoint() {
    use nara_scene::SceneEntityRef;

    let spawn = |app: &mut App| {
        let world = app.world_mut().unwrap();
        let outcome =
            instantiate_prefab_sync(world, asset(PREFAB), PrefabInstantiateOptions::default())
                .unwrap();
        let manager = world.resource::<SceneManager>();
        assert_eq!(
            manager.resolve_entity_ref(
                world,
                outcome.instance,
                SceneEntityRef::Runtime(outcome.root)
            ),
            Some(outcome.root)
        );
        for (&uuid, &entity) in &outcome.entities {
            assert_eq!(
                manager.resolve_entity_ref(world, outcome.instance, SceneEntityRef::Local(uuid)),
                Some(entity)
            );
        }
        (
            outcome.root_uuid,
            outcome.entities.into_keys().collect::<Vec<_>>(),
        )
    };
    let mut first = app(nested_source(cook_nested(&nested_prefabs())));
    let mut replay = app(nested_source(cook_nested(&nested_prefabs())));
    let first_ids = spawn(&mut first);
    let checkpoint = first
        .world()
        .resource::<SceneManager>()
        .prefab_instance_rng();
    let second_ids = spawn(&mut first);
    let third_ids = spawn(&mut first);
    assert_ne!(first_ids, second_ids);
    assert_ne!(second_ids, third_ids);
    assert_eq!(
        [first_ids, second_ids.clone(), third_ids.clone()],
        [spawn(&mut replay), spawn(&mut replay), spawn(&mut replay)]
    );

    let mut restored = app(nested_source(cook_nested(&nested_prefabs())));
    restored
        .world_mut()
        .unwrap()
        .resource_mut::<SceneManager>()
        .set_prefab_instance_rng(checkpoint);
    assert_eq!(
        [second_ids, third_ids],
        [spawn(&mut restored), spawn(&mut restored)]
    );
}

#[test]
fn chained_variants_cook_and_instantiate_like_the_concrete_document() {
    use nara_scene::authoring::prefab::{
        PrefabVariant, expand_prefabs, resolve_prefab_variant_chain,
    };
    let mut root = row(ROOT, "Base", None);
    root.set(&Transform::default()).unwrap();
    let base = document(
        INNER,
        vec![
            row(2, "Descendant", Some(1)),
            root,
            row(1, "Remove", Some(ROOT)),
        ],
    );
    let mut first = document(DELEGATE, vec![]);
    let a = first.variant.insert(PrefabVariant::new(asset(INNER)));
    a.overrides.insert(
        "nara.Transform::translation.x".into(),
        RawRon::from_ron("3.0").unwrap(),
    );
    a.overrides.insert(
        "nara.Transform::translation.y".into(),
        RawRon::from_ron("4.0").unwrap(),
    );
    let mut added = row(4, "Added", Some(ROOT));
    added.set(&Transform::default()).unwrap();
    a.added_children.push(added);
    let mut leaf = document(PREFAB, vec![]);
    let b = leaf.variant.insert(PrefabVariant::new(asset(DELEGATE)));
    b.removed_children.insert(entity(1));
    b.added_children.push(row(3, "New", Some(4)));
    b.overrides.insert(
        "nara.Transform::translation.x".into(),
        RawRon::from_ron("9.0").unwrap(),
    );
    b.overrides.insert(
        format!("child:{}/nara.Transform::translation.y", entity(4)),
        RawRon::from_ron("7.0").unwrap(),
    );
    let docs = BTreeMap::from([
        (asset(INNER), base),
        (asset(DELEGATE), first),
        (asset(PREFAB), leaf.clone()),
    ]);
    let load = |id| docs.get(&id).cloned().ok_or("missing");
    let schemas = catalog();
    let resolved = resolve_prefab_variant_chain(asset(PREFAB), &leaf, &schemas, load).unwrap();
    assert!(resolved.variant.is_none());
    assert_eq!(resolved.id, leaf.id);
    assert_eq!(
        resolved
            .entities
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>(),
        [entity(3), entity(4), entity(ROOT)]
    );
    assert_eq!(
        resolved,
        resolve_prefab_variant_chain(asset(PREFAB), &leaf, &schemas, load).unwrap()
    );
    let cooked = cook_prefab(asset(PREFAB), &leaf, &schemas, load).unwrap();
    assert_eq!(cooked.prefab_dependencies, [asset(DELEGATE), asset(INNER)]);
    assert_eq!(
        cooked.bytes,
        cook_prefab(asset(PREFAB), &resolved, &schemas, load)
            .unwrap()
            .bytes
    );
    let scene = document(
        500,
        vec![mount(501, None, PREFAB), mount(502, None, DELEGATE)],
    );
    let mut reads = BTreeSet::new();
    let flat = expand_prefabs(&scene, &schemas, |id| {
        assert!(reads.insert(id));
        load(id)
    })
    .unwrap();
    assert_eq!(flat.document.entities.len(), 7);
    assert_eq!(reads.len(), 3);
    let mut files = MemoryAssetSource::new();
    for (id, mut doc) in docs {
        let ron = doc.to_ron().unwrap().replacen("Scene(", "Prefab(", 1);
        doc.entities.sort_by_key(|row| row.id);
        assert_eq!(SceneDocument::parse(&ron).unwrap(), doc);
        files.insert(&asset_id_path(id), ron.into_bytes()).unwrap();
    }
    let mut app = app(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        files,
    ));
    let world = app.world_mut().unwrap();
    for _ in 0..2 {
        let spawn = instantiate_prefab_sync(world, asset(PREFAB), Default::default()).unwrap();
        assert_eq!(spawn.entities.len(), 3);
        assert_eq!(
            world.get::<Transform>(spawn.root).unwrap().translation,
            Vec3::new(9.0, 4.0, 0.0)
        );
        let added = spawn.entities[&child(spawn.root_uuid, 4)];
        assert_eq!(world.get::<Transform>(added).unwrap().translation.y, 7.0);
        let new = spawn.entities[&child(spawn.root_uuid, 3)];
        assert_eq!(world.get::<ChildOf>(new).unwrap().parent(), added);
    }
}

#[test]
fn prefab_source_loader_shares_the_live_scene_schema_catalog() {
    let prefabs = nested_prefabs();
    let mut files = MemoryAssetSource::new();
    for (&id, doc) in &prefabs {
        files
            .insert(
                &asset_id_path(id),
                doc.to_ron_with(catalog().components())
                    .unwrap()
                    .into_bytes(),
            )
            .unwrap();
    }
    let mut app = app(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Source,
        files,
    ));
    let world = app.world_mut().unwrap();
    let handle = load_asset_sync::<PrefabAsset>(world, asset(PREFAB)).unwrap();
    let prefab = world.resource::<Assets<PrefabAsset>>().get(handle).unwrap();
    assert_eq!(prefab.bytes(), cook_nested(&prefabs).bytes);
}

#[cfg(any(unix, windows))]
#[test]
fn project_directory_loads_authored_prefabs_and_their_nested_sources() {
    use std::fs;

    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let mut root = mount(ROOT, None, INNER);
    root.name = "Project prefab".into();
    let mut nested = row(TARGET, "Nested target", Some(30));
    nested.set(&Links::new(entity(TARGET), entity(30))).unwrap();
    let catalog = catalog();
    for (name, id, document) in [
        ("project", PREFAB, document(PREFAB, vec![root])),
        (
            "nested",
            INNER,
            document(INNER, vec![row(30, "Nested root", None), nested]),
        ),
    ] {
        document
            .write_with(
                assets.join(format!("{name}.prefab.ron")),
                catalog.components(),
            )
            .unwrap();
        fs::write(
            assets.join(format!("{name}.prefab.ron.meta")),
            format!(
                r#"AssetMeta(id: "{}", importer: "nara.prefab", settings: ())"#,
                asset(id),
            ),
        )
        .unwrap();
    }
    let mut app = app(RuntimeAssetSource::from_project_dir(directory.path(), "assets").unwrap());
    let world = app.world_mut().unwrap();
    let root_uuid = entity(200);
    let spawned = instantiate_prefab_sync(
        world,
        asset(PREFAB),
        PrefabInstantiateOptions::default().with_instance_uuid(root_uuid),
    )
    .unwrap();
    let nested = child(root_uuid, TARGET);
    assert_eq!(spawned.entities.len(), 2);
    assert_eq!(
        world.get::<Name>(spawned.root).unwrap().as_str(),
        "Project prefab"
    );
    assert_eq!(
        world.get::<Links>(spawned.entities[&nested]),
        Some(&Links::new(nested, root_uuid))
    );
    assert_eq!(
        world
            .get::<ChildOf>(spawned.entities[&nested])
            .unwrap()
            .parent(),
        spawned.root,
    );
}

#[test]
fn a_transparent_entity_reference_can_use_a_root_mount_binding() {
    let mut outer = mount(ROOT, None, INNER);
    outer.set(&Target(entity(TARGET))).unwrap();
    let inner = document(
        800,
        vec![
            row(30, "Nested root", None),
            row(TARGET, "Target", Some(30)),
        ],
    );
    let cooked = cook_prefab(
        asset(PREFAB),
        &document(700, vec![outer]),
        &catalog(),
        |_| Ok::<_, &str>(inner.clone()),
    )
    .unwrap();
    let mut app = app(cooked_source([(
        asset(PREFAB),
        NpakEntryKind::Prefab,
        cooked.bytes,
    )]));
    let world = app.world_mut().unwrap();
    for (root, target) in [
        (entity(200), child(entity(200), TARGET)),
        (entity(TARGET), entity(TARGET)),
    ] {
        let spawned = instantiate_prefab_sync(
            world,
            asset(PREFAB),
            PrefabInstantiateOptions::default().with_instance_uuid(root),
        )
        .unwrap();
        assert_eq!(world.get::<Target>(spawned.root), Some(&Target(target)));
    }
}

fn main_scene(world: &mut World) -> (SceneInstanceId, Entity) {
    let doc = document(700, vec![row(701, "Scene root", None)]);
    let scene =
        SceneAsset::from_cooked(cook_flattened_scene(&doc, &catalog()).unwrap().bytes).unwrap();
    let instance = switch_scene_asset_sync(world, asset(700), &scene).unwrap();
    let root = world.resource::<SceneManager>().entities(instance).unwrap()[&entity(701)];
    (instance, root)
}

#[derive(Default, Resource)]
struct ReadyEvents(Vec<PrefabReady>);

#[test]
fn commands_trigger_prefab_ready_only_after_the_whole_instance_is_live() {
    #[derive(Default, Resource)]
    struct InsertedLinks(Vec<EntityUuid>);

    let mut missing_dependency = row(1, "Unresolved clip", None);
    missing_dependency
        .set(&AnimationSource { clip: asset(999) })
        .unwrap();
    let missing_dependency = cook_single(document(2, vec![missing_dependency]), &catalog());
    let mut incompatible = row(1, "Incompatible schema", None);
    incompatible.set(&IncompatibleLinks { wrong: 0 }).unwrap();
    let incompatible_catalog =
        ComponentSchemaCatalog::from_components([IncompatibleLinks::type_schema().unwrap()])
            .unwrap();
    let incompatible = cook_single(document(2, vec![incompatible]), &incompatible_catalog);
    let source = cooked_source([
        (
            asset(PREFAB),
            NpakEntryKind::Prefab,
            cook_nested(&nested_prefabs()).bytes,
        ),
        (asset(CLIP), NpakEntryKind::PropertyAnimation, vec![1]),
        (asset(401), NpakEntryKind::Prefab, missing_dependency.bytes),
        (asset(402), NpakEntryKind::Prefab, incompatible.bytes),
    ]);
    let mut app = app(source);
    let rejected_root = entity(210);
    register_scene_dependency_validator::<Links>(&mut app, |_, id, links| {
        let mounted = child(entity(210), MOUNT);
        if id == mounted {
            assert_eq!(links.direct, child(mounted, TARGET));
            return Err("fixture vetoed the prepared prefab".into());
        }
        Ok(())
    })
    .unwrap();
    let world = app.world_mut().unwrap();
    world.init_resource::<ReadyEvents>();
    world.init_resource::<InsertedLinks>();
    world
        .register_component_hooks::<Links>()
        .on_add(|mut world, context| {
            let target = world.get::<Links>(context.entity).unwrap().direct;
            world.commands().queue(move |world: &mut World| {
                world.resource_mut::<InsertedLinks>().0.push(target);
            });
        });
    let (main, parent) = main_scene(world);
    let root_uuid = entity(200);
    let mount_uuid = child(root_uuid, MOUNT);
    let target_uuid = child(mount_uuid, TARGET);
    let player_uuid = child(mount_uuid, PLAYER);
    let observer = move |event: On<PrefabReady>,
                         entities: Query<EntityRef, Without<IsResource>>,
                         manager: Res<SceneManager>,
                         inserted: Res<InsertedLinks>,
                         mut ready: ResMut<ReadyEvents>| {
        let root = entities.get(event.entity).unwrap();
        assert_eq!(event.root_uuid, root_uuid);
        assert_eq!(event.prefab, asset(PREFAB));
        assert_eq!(
            root.get::<SceneMember>(),
            Some(&SceneMember(event.instance))
        );
        let origin = root.get::<PrefabOrigin>().unwrap();
        assert_eq!(
            (origin.prefab, origin.instance_uuid),
            (event.prefab, root_uuid)
        );
        assert_eq!(
            PrefabOrigin::decode_postcard(&origin.encode_postcard().unwrap()).unwrap(),
            *origin
        );
        assert!(root.get::<PrefabMember>().is_none());
        assert_eq!(root.get::<ChildOf>().unwrap().parent(), parent);
        assert_eq!(
            root.get::<Transform>().unwrap().translation,
            Vec3::new(12.0, 23.0, 9.0)
        );
        let mapping = manager.entities(event.instance).unwrap();
        assert_eq!(mapping[&root_uuid], event.entity);
        assert_eq!(mapping.len(), 5);
        assert_eq!(
            &root.get::<Children>().unwrap()[..],
            &[mapping[&mount_uuid]]
        );
        for &id in &[
            mount_uuid,
            target_uuid,
            player_uuid,
            child(root_uuid, ATTACHMENT),
        ] {
            let child = entities.get(mapping[&id]).unwrap();
            assert_eq!(
                child.get::<SceneMember>(),
                Some(&SceneMember(event.instance))
            );
            let member = child.get::<PrefabMember>().unwrap();
            assert_eq!((member.root, member.prefab), (root_uuid, event.prefab));
            assert_eq!(
                PrefabMember::decode_postcard(&member.encode_postcard().unwrap()).unwrap(),
                *member
            );
            assert!(child.get::<PrefabOrigin>().is_none());
        }
        let target = entities.get(mapping[&target_uuid]).unwrap();
        assert_eq!(
            target.get::<PrefabMember>().unwrap().child_path,
            [entity(MOUNT), entity(TARGET)]
        );
        assert_eq!(
            target.get::<ChildOf>().unwrap().parent(),
            mapping[&mount_uuid]
        );
        assert_eq!(target.get::<Links>().unwrap().direct, player_uuid);
        assert_eq!(
            entities
                .get(mapping[&player_uuid])
                .unwrap()
                .get::<AnimationSource>()
                .unwrap()
                .clip,
            asset(CLIP)
        );
        assert_eq!(inserted.0.len(), 2);
        assert!(inserted.0.contains(&target_uuid));
        assert!(inserted.0.contains(&player_uuid));
        ready.0.push(*event.event());
    };
    world.add_observer(observer);
    let options = PrefabInstantiateOptions::default()
        .with_instance_uuid(root_uuid)
        .with_parent(parent)
        .with_transform(Transform::from_xyz(10.0, 20.0, 6.0));
    world.commands().instantiate_prefab(asset(PREFAB), options);
    assert!(world.resource::<ReadyEvents>().0.is_empty());
    world.flush();
    let [ready] = world.resource::<ReadyEvents>().0.as_slice() else {
        panic!("expected one prefab")
    };
    let successful_root = ready.entity;
    let count = world.query::<Entity>().iter(world).count();
    let stale_parent = world.spawn_empty().id();
    world.despawn(stale_parent);
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    for (prefab, options) in [
        (asset(401), PrefabInstantiateOptions::default()),
        (asset(402), PrefabInstantiateOptions::default()),
        (
            asset(PREFAB),
            PrefabInstantiateOptions::default().with_parent(stale_parent),
        ),
        (asset(PREFAB), options),
        (
            asset(PREFAB),
            PrefabInstantiateOptions::default().with_instance_uuid(rejected_root),
        ),
    ] {
        world.commands().instantiate_prefab(prefab, options);
    }
    world.flush();
    let failures = events
        .read(world.resource::<Messages<SceneEvent>>())
        .map(|event| {
            let SceneEvent::Failed {
                scene_id, message, ..
            } = event
            else {
                panic!("unexpected {event:?}")
            };
            (*scene_id, message.as_str())
        })
        .collect::<Vec<_>>();
    assert_eq!(failures.len(), 5);
    assert_eq!(failures[0].0, asset(401));
    assert!(failures[1].1.contains("schema hash"));
    assert!(failures[2].1.contains("does not exist"));
    assert!(failures[3].1.contains("reuse the UUID"));
    assert!(failures[4].1.contains("fixture vetoed the prepared prefab"));
    assert_eq!(world.query::<Entity>().iter(world).count(), count);
    assert_eq!(world.resource::<ReadyEvents>().0.len(), 1);
    assert!(world.get_entity(successful_root).is_ok());
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.main_instance(), Some(main));
    assert_eq!(manager.ready_instances().count(), 2);
}

#[test]
fn a_cancelled_prefab_reclaims_its_slots_even_if_a_hook_removed_membership() {
    #[derive(Default, Resource)]
    struct Cancelled(Option<(SceneInstanceId, Entity)>);

    let mut app = app(nested_source(cook_nested(&nested_prefabs())));
    let world = app.world_mut().unwrap();
    world.init_resource::<Cancelled>();
    world.init_resource::<ReadyEvents>();
    world.add_observer(|ready: On<PrefabReady>, mut events: ResMut<ReadyEvents>| {
        events.0.push(*ready.event())
    });
    world
        .register_component_hooks::<Links>()
        .on_add(|mut world, context| {
            let entity = context.entity;
            let instance = world.get::<SceneMember>(entity).unwrap().0;
            world.commands().queue(move |world: &mut World| {
                world.entity_mut(entity).remove::<(ChildOf, SceneMember)>();
                world.resource_mut::<Cancelled>().0 = Some((instance, entity));
                world.resource_mut::<SceneManager>().despawn_scene(instance);
            });
        });
    let count = world.query::<Entity>().iter(world).count();
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    world
        .commands()
        .instantiate_prefab(asset(PREFAB), PrefabInstantiateOptions::default());
    world.flush();
    let (instance, entity) = world.resource::<Cancelled>().0.unwrap();
    assert!(world.get_entity(entity).is_err());
    assert_eq!(world.query::<Entity>().iter(world).count(), count);
    assert!(world.resource::<ReadyEvents>().0.is_empty());
    assert_eq!(world.resource::<SceneManager>().state(instance), None);
    let received = events
        .read(world.resource::<Messages<SceneEvent>>())
        .collect::<Vec<_>>();
    assert!(
        matches!(received[..], [SceneEvent::Unloaded { instance: unloaded, .. }, SceneEvent::Failed { instance: failed, .. }]
        if *unloaded == instance && *failed == instance)
    );
}

#[test]
fn hooks_that_change_the_prepared_prefab_roll_back_before_ready() {
    #[derive(Resource, Clone, Copy)]
    enum Strip {
        Origin,
        Member,
        Parent,
        RemoveTransform,
        ReplaceTransform,
        Component,
    }

    for strip in [
        Strip::Origin,
        Strip::Member,
        Strip::Parent,
        Strip::RemoveTransform,
        Strip::ReplaceTransform,
        Strip::Component,
    ] {
        let mut app = app(nested_source(cook_nested(&nested_prefabs())));
        let world = app.world_mut().unwrap();
        world.init_resource::<ReadyEvents>();
        world.add_observer(|ready: On<PrefabReady>, mut events: ResMut<ReadyEvents>| {
            events.0.push(*ready.event());
        });
        world
            .register_component_hooks::<PrefabOrigin>()
            .on_add(|mut world, context| {
                let Some(&strip) = world.get_resource::<Strip>() else {
                    return;
                };
                world.commands().queue(move |world: &mut World| {
                    let root = context.entity;
                    match strip {
                        Strip::Origin => {
                            world.entity_mut(root).remove::<PrefabOrigin>();
                        }
                        Strip::Member => {
                            let member = world.get::<Children>(root).unwrap()[0];
                            world.entity_mut(member).remove::<PrefabMember>();
                        }
                        Strip::Parent => {
                            world.entity_mut(root).remove::<ChildOf>();
                        }
                        Strip::RemoveTransform => {
                            world.entity_mut(root).remove::<Transform>();
                        }
                        Strip::ReplaceTransform => {
                            world.entity_mut(root).insert(Transform::IDENTITY);
                        }
                        Strip::Component => {
                            let member = world.get::<Children>(root).unwrap()[0];
                            world.entity_mut(member).remove::<Links>();
                        }
                    }
                });
            });
        world.insert_resource(strip);
        let parent = world.spawn_empty().id();
        world.flush();
        let count = world.iter_entities().count();
        let revision = world.resource::<SceneManager>().revision();
        let mut events = world
            .resource::<Messages<SceneEvent>>()
            .get_cursor_current();
        let options = PrefabInstantiateOptions::default()
            .with_parent(parent)
            .with_transform(Transform::from_xyz(5.0, 6.0, 7.0))
            .with_instance_uuid(entity(200));
        assert!(matches!(
            instantiate_prefab_sync(world, asset(PREFAB), options),
            Err(SceneError::ActivationCancelled { scene_id }) if scene_id == asset(PREFAB)
        ));
        assert_eq!(world.resource::<SceneManager>().revision(), revision);
        assert_eq!(
            world.resource::<SceneManager>().ready_instances().count(),
            0
        );
        assert_eq!(world.iter_entities().count(), count);
        assert!(world.get::<Children>(parent).is_none());
        assert!(world.resource::<ReadyEvents>().0.is_empty());
        assert!(matches!(
            events
                .read(world.resource::<Messages<SceneEvent>>())
                .collect::<Vec<_>>()[..],
            [SceneEvent::Unloaded { .. }]
        ));

        world.remove_resource::<Strip>();
        let spawned = instantiate_prefab_sync(world, asset(PREFAB), options).unwrap();
        assert_eq!(world.resource::<ReadyEvents>().0[0].entity, spawned.root);
    }
}

#[test]
fn prefab_uuid_index_includes_staged_instances_and_checks_each_live_candidate() {
    #[derive(Default, Resource)]
    struct StagedCollision(bool);

    let prefab = PrefabAsset::from_cooked(
        cook_single(document(800, vec![row(ROOT, "Prefab", None)]), &catalog()).bytes,
    )
    .unwrap();
    let mut app = app(cooked_source([(
        asset(PREFAB),
        NpakEntryKind::Prefab,
        prefab.bytes().to_vec(),
    )]));
    let world = app.world_mut().unwrap();
    let shared = entity(700);
    let options = PrefabInstantiateOptions::default().with_instance_uuid(shared);
    let scene = SceneAsset::from_cooked(
        cook_flattened_scene(&document(700, vec![row(700, "Scene", None)]), &catalog())
            .unwrap()
            .bytes,
    )
    .unwrap();
    let mut add_scene = || {
        let outcome = instantiate_scene_asset_sync(
            world,
            asset(700),
            &scene,
            SceneInstantiateOptions::default(),
        )
        .unwrap();
        (
            outcome.instance,
            world
                .resource::<SceneManager>()
                .entities(outcome.instance)
                .unwrap()[&shared],
        )
    };
    let (first, left) = add_scene();
    let (second, right) = add_scene();
    assert_ne!(left, right);
    let check_collision = |world: &mut World| {
        assert!(
            matches!(instantiate_prefab_sync(world, asset(PREFAB), options), Err(SceneError::PrefabUuidInUse(id)) if id == shared)
        );
    };
    check_collision(world);
    assert!(world.despawn(left));
    check_collision(world);
    assert!(world.despawn(right));

    world.init_resource::<StagedCollision>();
    world
        .register_component_hooks::<PrefabOrigin>()
        .on_add(|mut world, context| {
            let uuid = world
                .get::<PrefabOrigin>(context.entity)
                .unwrap()
                .instance_uuid;
            world.commands().queue(move |world: &mut World| {
                let result = instantiate_prefab_sync(
                    world,
                    asset(PREFAB),
                    PrefabInstantiateOptions::default().with_instance_uuid(uuid),
                );
                assert!(matches!(result, Err(SceneError::PrefabUuidInUse(id)) if id == uuid));
                world.resource_mut::<StagedCollision>().0 = true;
            });
        });
    let spawn = instantiate_prefab_sync(world, asset(PREFAB), options).unwrap();
    assert!(world.resource::<StagedCollision>().0);
    let mut manager = world.resource_mut::<SceneManager>();
    manager.despawn_scene(first);
    manager.despawn_scene(second);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    check_collision(world);
    assert_eq!(
        world
            .resource::<SceneManager>()
            .ready_instances()
            .collect::<Vec<_>>(),
        [(spawn.instance, asset(PREFAB))]
    );
    world
        .resource_mut::<SceneManager>()
        .despawn_scene(spawn.instance);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(
        instantiate_prefab_asset_sync(app.world_mut().unwrap(), asset(PREFAB), &prefab, options)
            .is_ok()
    );
}

#[test]
fn a_reentrant_additive_scene_can_claim_a_prefab_uuid_before_commit() {
    #[derive(Default, Resource)]
    struct ReentrantSpawn(Option<(Entity, SceneInstanceId)>);

    let mut app = app(nested_source(cook_nested(&nested_prefabs())));
    let world = app.world_mut().unwrap();
    world.init_resource::<ReadyEvents>();
    world.init_resource::<ReentrantSpawn>();
    world.add_observer(|ready: On<PrefabReady>, mut events: ResMut<ReadyEvents>| {
        events.0.push(*ready.event());
    });
    world
        .register_component_hooks::<PrefabOrigin>()
        .on_add(|mut world, context| {
            world.commands().queue(move |world: &mut World| {
                let source = document(700, vec![row(200, "Additive root", None)]);
                let scene = SceneAsset::from_cooked(
                    cook_flattened_scene(&source, &catalog()).unwrap().bytes,
                )
                .unwrap();
                let additive = instantiate_scene_asset_sync(
                    world,
                    asset(700),
                    &scene,
                    SceneInstantiateOptions::default(),
                )
                .unwrap();
                world.resource_mut::<ReentrantSpawn>().0 =
                    Some((context.entity, additive.instance));
            });
        });
    world.flush();
    let count = world.iter_entities().count();
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    let options = PrefabInstantiateOptions::default().with_instance_uuid(entity(200));
    assert!(matches!(
        instantiate_prefab_sync(world, asset(PREFAB), options),
        Err(SceneError::PrefabUuidInUse(id)) if id == entity(200)
    ));
    let (staged_root, additive) = world.resource::<ReentrantSpawn>().0.unwrap();
    assert!(world.get_entity(staged_root).is_err());
    assert_eq!(world.iter_entities().count(), count + 1);
    assert!(world.resource::<ReadyEvents>().0.is_empty());
    let manager = world.resource::<SceneManager>();
    assert_eq!(
        manager.ready_instances().collect::<Vec<_>>(),
        [(additive, asset(700))]
    );
    let root = manager.entities(additive).unwrap()[&entity(200)];
    assert_eq!(world.get::<Name>(root).unwrap().as_str(), "Additive root");
    assert!(matches!(
        events.read(world.resource::<Messages<SceneEvent>>()).collect::<Vec<_>>()[..],
        [SceneEvent::Ready { instance, .. }, SceneEvent::Unloaded { scene_id, .. }]
            if *instance == additive && *scene_id == asset(PREFAB)
    ));
    assert!(matches!(
        instantiate_prefab_sync(world, asset(PREFAB), options),
        Err(SceneError::PrefabUuidInUse(id)) if id == entity(200)
    ));
}

#[test]
fn unloading_a_parent_scene_applies_prefab_policies_across_unmarked_ancestors() {
    let mut app = app(nested_source(cook_nested(&nested_prefabs())));
    let world = app.world_mut().unwrap();
    let (main, parent) = main_scene(world);
    let intermediate = world.spawn(ChildOf(parent)).id();
    let deeper = world.spawn(ChildOf(intermediate)).id();
    let despawn = instantiate_prefab_sync(
        world,
        asset(PREFAB),
        PrefabInstantiateOptions::default().with_parent(intermediate),
    )
    .unwrap();
    let survive = instantiate_prefab_sync(
        world,
        asset(PREFAB),
        PrefabInstantiateOptions::default()
            .with_parent(deeper)
            .with_parent_unload_policy(PrefabParentUnloadPolicy::DetachAndSurvive),
    )
    .unwrap();
    let cascade = instantiate_prefab_sync(
        world,
        asset(PREFAB),
        PrefabInstantiateOptions::default().with_parent(despawn.root),
    )
    .unwrap();
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    world.resource_mut::<SceneManager>().despawn_scene(main);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    for entity in [parent, intermediate, deeper] {
        assert!(world.get_entity(entity).is_err());
    }
    assert!(
        despawn
            .entities
            .values()
            .chain(cascade.entities.values())
            .all(|&entity| world.get_entity(entity).is_err())
    );
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.state(despawn.instance), None);
    assert_eq!(manager.state(cascade.instance), None);
    assert_eq!(manager.entities(survive.instance), Some(&survive.entities));
    assert!(world.get::<ChildOf>(survive.root).is_none());
    assert!(
        survive
            .entities
            .values()
            .all(|&entity| world.get_entity(entity).is_ok())
    );
    for (child, parent) in [
        (MOUNT, survive.root_uuid),
        (ATTACHMENT, child(survive.root_uuid, MOUNT)),
    ] {
        let child = survive.entities[&self::child(survive.root_uuid, child)];
        assert_eq!(
            world.get::<ChildOf>(child).unwrap().parent(),
            survive.entities[&parent]
        );
    }
    let unloaded = events
        .read(world.resource::<Messages<SceneEvent>>())
        .map(|event| {
            let SceneEvent::Unloaded { instance, .. } = event else {
                panic!("unexpected {event:?}")
            };
            *instance
        })
        .collect::<Vec<_>>();
    assert_eq!(unloaded, [main, despawn.instance, cascade.instance]);
}

#[test]
fn retirement_hooks_cannot_parent_instances_to_another_retiring_root() {
    #[derive(Resource)]
    struct Retirement {
        first: Entity,
        second: Entity,
        cascading_member: Entity,
        scene: SceneAsset,
        tested: bool,
    }

    let mut app = app(nested_source(cook_nested(&nested_prefabs())));
    let world = app.world_mut().unwrap();
    world.init_resource::<ReadyEvents>();
    world.add_observer(|ready: On<PrefabReady>, mut events: ResMut<ReadyEvents>| {
        events.0.push(*ready.event());
    });
    world.register_component_hooks::<Name>().on_remove(|mut world, context| {
        if !world.get_resource::<Retirement>().is_some_and(|retirement| retirement.first == context.entity) {
            return;
        }
        let retirement = world.resource::<Retirement>();
        let (second, cascading_member, scene) = (retirement.second, retirement.cascading_member, retirement.scene.clone());
        world.commands().queue(move |world: &mut World| {
            assert!(world.get_entity(second).is_ok());
            let intermediate = world.spawn(ChildOf(second)).id();
            world.entity_mut(cascading_member).remove::<ChildOf>();
            assert!(world.get::<ChildOf>(cascading_member).is_none());
            for (parent, policy) in [
                (second, PrefabParentUnloadPolicy::DespawnWithParent),
                (intermediate, PrefabParentUnloadPolicy::DetachAndSurvive),
                (cascading_member, PrefabParentUnloadPolicy::DetachAndSurvive),
            ] {
                let options = PrefabInstantiateOptions::default().with_parent(parent).with_parent_unload_policy(policy);
                assert!(matches!(instantiate_prefab_sync(world, asset(PREFAB), options), Err(SceneError::RetiringParent { parent: rejected, .. }) if rejected == parent));
            }
            for parent in [intermediate, cascading_member] {
                assert!(matches!(instantiate_scene_asset_sync(world, asset(700), &scene, SceneInstantiateOptions::default().with_parent(parent)), Err(SceneError::RetiringParent { parent: rejected, .. }) if rejected == parent));
            }
            world.resource_mut::<Retirement>().tested = true;
        });
    });
    let (scene, instance, [first, second]) = two_root_scene(world);
    let cascade = instantiate_prefab_sync(
        world,
        asset(PREFAB),
        PrefabInstantiateOptions::default().with_parent(second),
    )
    .unwrap();
    let cascading_member = cascade.entities[&child(cascade.root_uuid, ATTACHMENT)];
    world.resource_mut::<ReadyEvents>().0.clear();
    world.insert_resource(Retirement {
        first,
        second,
        cascading_member,
        scene,
        tested: false,
    });
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    world.resource_mut::<SceneManager>().despawn_scene(instance);
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert!(world.resource::<Retirement>().tested);
    assert!(world.resource::<ReadyEvents>().0.is_empty());
    assert_eq!(
        world.resource::<SceneManager>().ready_instances().count(),
        0
    );
    assert!(
        [first, second]
            .into_iter()
            .chain(cascade.entities.values().copied())
            .all(|entity| world.get_entity(entity).is_err())
    );
    assert_eq!(
        events
            .read(world.resource::<Messages<SceneEvent>>())
            .cloned()
            .collect::<Vec<_>>(),
        [
            SceneEvent::Unloaded {
                instance,
                scene_id: asset(700)
            },
            SceneEvent::Unloaded {
                instance: cascade.instance,
                scene_id: asset(PREFAB)
            },
        ]
    );
}

#[test]
fn unload_waits_for_follow_on_members_beyond_one_cleanup_budget() {
    #[derive(Component, Clone, Copy)]
    struct FollowOn(SceneInstanceId, u8);

    let mut app = app(nested_source(cook_nested(&nested_prefabs())));
    let world = app.world_mut().unwrap();
    world
        .register_component_hooks::<FollowOn>()
        .on_remove(|mut world, context| {
            let FollowOn(instance, remaining) = *world.get::<FollowOn>(context.entity).unwrap();
            if remaining > 0 {
                world
                    .commands()
                    .spawn((SceneMember(instance), FollowOn(instance, remaining - 1)));
            }
        });
    let (_, instance, _) = two_root_scene(world);
    world.spawn((SceneMember(instance), FollowOn(instance, 12)));
    let mut events = world
        .resource::<Messages<SceneEvent>>()
        .get_cursor_current();
    world.resource_mut::<SceneManager>().despawn_scene(instance);

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert_eq!(events.read(world.resource()).count(), 0);
    assert!(
        world
            .iter_entities()
            .any(|entity| entity.get::<SceneMember>() == Some(&SceneMember(instance)))
    );
    assert!(world.resource::<SceneManager>().state(instance).is_none());

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    assert!(
        !world
            .iter_entities()
            .any(|entity| entity.get::<SceneMember>() == Some(&SceneMember(instance)))
    );
    assert_eq!(
        events.read(world.resource()).cloned().collect::<Vec<_>>(),
        [SceneEvent::Unloaded {
            instance,
            scene_id: asset(700),
        }]
    );
}

fn two_root_scene(world: &mut World) -> (SceneAsset, SceneInstanceId, [Entity; 2]) {
    let source = document(700, vec![row(701, "First", None), row(702, "Second", None)]);
    let scene =
        SceneAsset::from_cooked(cook_flattened_scene(&source, &catalog()).unwrap().bytes).unwrap();
    let instance = switch_scene_asset_sync(world, asset(700), &scene).unwrap();
    let entities = world.resource::<SceneManager>().entities(instance).unwrap();
    let mut roots = [entities[&entity(701)], entities[&entity(702)]];
    roots.sort_unstable();
    (scene, instance, roots)
}

#[test]
fn retirement_rechecks_ancestry_after_a_hook_moves_an_unmarked_subtree() {
    #[derive(Resource)]
    struct Reparent {
        first: Entity,
        branch: Entity,
        survivor: Entity,
    }

    let mut app = app(cooked_source([]));
    let world = app.world_mut().unwrap();
    world
        .register_component_hooks::<Name>()
        .on_remove(|mut world, context| {
            let &Reparent {
                first,
                branch,
                survivor,
            } = world.resource::<Reparent>();
            if context.entity == first {
                world.commands().entity(branch).insert(ChildOf(survivor));
            }
        });
    let (_, instance, [first, second]) = two_root_scene(world);
    let survivor = world.spawn_empty().id();
    let branch = world.spawn(ChildOf(second)).id();
    let leaf = world.spawn(ChildOf(branch)).id();
    let stationary = world.spawn(ChildOf(second)).id();
    world.insert_resource(Reparent {
        first,
        branch,
        survivor,
    });
    world.resource_mut::<SceneManager>().despawn_scene(instance);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    assert_eq!(
        world.get::<ChildOf>(branch).map(ChildOf::parent),
        Some(survivor)
    );
    assert_eq!(
        world.get::<ChildOf>(leaf).map(ChildOf::parent),
        Some(branch)
    );
    assert!(
        [first, second, stationary]
            .into_iter()
            .all(|entity| world.get_entity(entity).is_err())
    );
}

#[test]
fn a_deep_prefab_hierarchy_unloads_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(512 * 1024)
        .spawn(|| {
            const DEPTH: u128 = 4096;
            let entities = (1..=DEPTH)
                .map(|id| row(id, "", (id > 1).then_some(id - 1)))
                .collect();
            let cooked = cook_single(document(700, entities), &catalog());
            let mut app = app(cooked_source([(
                asset(PREFAB),
                NpakEntryKind::Prefab,
                cooked.bytes,
            )]));
            let world = app.world_mut().unwrap();
            let spawned =
                instantiate_prefab_sync(world, asset(PREFAB), PrefabInstantiateOptions::default())
                    .unwrap();
            assert_eq!(spawned.entities.len() as u128, DEPTH);
            assert_eq!(
                world
                    .get::<PrefabMember>(spawned.entities[&child(spawned.root_uuid, DEPTH)])
                    .unwrap()
                    .child_path,
                [entity(DEPTH)]
            );
            world
                .resource_mut::<SceneManager>()
                .despawn_scene(spawned.instance);
            app.update_with_delta(Duration::ZERO).unwrap();
            let world = app.world();
            assert!(
                spawned
                    .entities
                    .values()
                    .all(|&entity| world.get_entity(entity).is_err())
            );
            assert_eq!(
                world.resource::<SceneManager>().state(spawned.instance),
                None
            );
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn nprf_rejects_malformed_records_and_invalid_references_before_spawning() {
    const ASSET_HEADER: usize = 40;
    const HEADER: usize = 44;
    const SLOT: usize = 40;
    let source = document(
        700,
        vec![
            row(ROOT, "Root", None),
            row(1, "Child", Some(ROOT)),
            row(2, "Sibling", Some(ROOT)),
        ],
    );
    let bytes = cook_single(source, &catalog()).bytes;
    let prefab = CookedPrefab::parse(&bytes).unwrap();
    assert_eq!(prefab.root_slot(), 2);
    for end in 0..bytes.len() {
        assert!(
            CookedPrefab::parse(&bytes[..end]).is_err(),
            "prefix of length {end}"
        );
    }
    let mut trailing = bytes.clone();
    trailing.push(0);
    assert!(CookedPrefab::parse(&trailing).is_err());
    for (offset, value) in [
        (12, 3),
        (20, 0),
        (HEADER + 16, -1),
        (HEADER + 16, 0),
        (HEADER + 16, 3),
        (HEADER + 20, -1),
        (HEADER + 20, 0),
        (HEADER + 20, 3),
        (HEADER + SLOT * 2 + 16, 0),
        (HEADER + SLOT * 2 + 20, 0),
    ] {
        let mut invalid = bytes.clone();
        invalid[offset..offset + 4].copy_from_slice(&i32::to_le_bytes(value));
        assert!(
            CookedPrefab::parse(&invalid).is_err(),
            "invalid field at {offset}"
        );
    }
    let mut duplicate = bytes.clone();
    duplicate.copy_within(HEADER..HEADER + 16, HEADER + SLOT);
    assert!(CookedPrefab::parse(&duplicate).is_err());
    let mut collision = bytes.clone();
    collision.copy_within(HEADER + 24..HEADER + SLOT, HEADER + SLOT + 24);
    assert!(matches!(
        CookedPrefab::parse(&collision),
        Err(CookedSceneError::DuplicateNamespaceSegment { parent_slot: 2, segment }) if segment == entity(1)
    ));
    assert!(matches!(
        PrefabAsset::from_cooked(collision),
        Err(CookedSceneError::DuplicateNamespaceSegment { .. })
    ));

    let mut root = row(ROOT, "Root", None);
    root.set(&Links::new(entity(1), entity(ROOT))).unwrap();
    root.set(&AnimationSource { clip: asset(CLIP) }).unwrap();
    let source = document(700, vec![root.clone(), row(1, "Child", Some(ROOT))]);
    let with_refs = cook_single(source, &catalog()).bytes;
    let mut bad_asset = with_refs.clone();
    bad_asset[ASSET_HEADER..ASSET_HEADER + 16].copy_from_slice(asset(104).as_uuid().as_bytes());
    assert!(matches!(
        CookedPrefab::parse(&bad_asset)
            .unwrap()
            .prepare(&registry(), entity(999)),
        Err(CookedSceneError::MissingAssetReference { .. })
    ));
    root.components
        .remove(&ComponentTypeId::new(AnimationSource::COMPONENT_ID));
    let mut bad_entity = cook_single(
        document(700, vec![root.clone(), row(1, "Child", Some(ROOT))]),
        &catalog(),
    )
    .bytes;
    let root_record = HEADER + SLOT;
    bad_entity[root_record..root_record + 16]
        .copy_from_slice(entity(ROOT - 1).as_uuid().as_bytes());
    let mut app = app(cooked_source([]));
    let world = app.world_mut().unwrap();
    let prefab = PrefabAsset::from_cooked(bad_entity).unwrap();
    assert!(matches!(
        instantiate_prefab_asset_sync(
            world,
            asset(PREFAB),
            &prefab,
            PrefabInstantiateOptions::default()
        ),
        Err(SceneError::Cooked(
            CookedSceneError::MissingEntityReference { .. }
        ))
    ));

    root.set(&Links::new(entity(999), entity(ROOT))).unwrap();
    let source = document(700, vec![root]);
    assert!(
        matches!(cook_prefab(asset(PREFAB), &source, &catalog(), |_| Err("unexpected prefab")),
        Err(CookSceneError::MissingEntityReference { target, .. }) if target == entity(999))
    );

    // A reference with no authored binding remains external if it happens to
    // equal the slot UUID in the template's chosen namespace.
    let mut root = row(ROOT, "Root", None);
    let coincidental = child(entity(ROOT), 1);
    root.set(&Links::new(coincidental, entity(ROOT))).unwrap();
    let source = document(700, vec![root, row(1, "Child", Some(ROOT))]);
    assert!(
        matches!(cook_prefab(asset(PREFAB), &source, &catalog(), |_| Err("unexpected prefab")),
        Err(CookSceneError::MissingEntityReference { target, .. }) if target == coincidental)
    );
}

#[test]
fn prefab_lineage_is_reserved_in_cook_and_decode() {
    fn reject<T: Schema + PartialEq + std::fmt::Debug>(component: T) {
        let mut root = row(ROOT, "Root", None);
        root.set(&component).unwrap();
        assert_eq!(root.typed::<T>().unwrap(), Some(component));
        let catalog = ComponentSchemaCatalog::from_components([T::type_schema().unwrap()]).unwrap();
        let document = document(700, vec![root]);
        assert!(
            matches!(cook_prefab(asset(PREFAB), &document, &catalog, |_| Err("unexpected prefab")), Err(CookSceneError::ReservedComponent(id)) if id.as_str() == T::COMPONENT_ID)
        );

        // Reframe a valid NSCN column so NPRF encounters the reserved type with a valid digest.
        let scene = cook_flattened_scene(&document, &catalog).unwrap().bytes;
        let dependencies = u32::from_le_bytes(scene[32..36].try_into().unwrap()) as usize;
        let deferred_offset = 36 + dependencies * 32;
        let deferred = u32::from_le_bytes(
            scene[deferred_offset..deferred_offset + 4]
                .try_into()
                .unwrap(),
        ) as usize;
        let row_end = deferred_offset + 4 + deferred * 32 + 20;
        let mut prefab = b"NPRF".to_vec();
        prefab.extend_from_slice(&scene[4..12]);
        prefab.extend_from_slice(&0_u32.to_le_bytes());
        prefab.extend_from_slice(&scene[12..row_end]);
        prefab.extend_from_slice(&(-1_i32).to_le_bytes());
        prefab.extend_from_slice(entity(ROOT).as_uuid().as_bytes());
        prefab.extend_from_slice(&scene[row_end..]);
        assert!(
            matches!(CookedPrefab::parse(&prefab), Err(CookedSceneError::ReservedPrefabComponent(id)) if id == T::COMPONENT_ID)
        );
    }
    reject(PrefabOrigin {
        prefab: asset(PREFAB),
        instance_uuid: entity(ROOT),
    });
    reject(PrefabMember {
        root: entity(ROOT),
        prefab: asset(PREFAB),
        slot: 1,
        child_path: vec![entity(ROOT)],
    });
}

#[test]
fn prefab_cook_bounds_cumulative_mount_binding_paths() {
    let mut outer = mount(ROOT, None, INNER);
    let mut links = Links::new(entity(TARGET), entity(TARGET));
    links.dynamic.insert(
        "x".repeat(16_384),
        ComponentValue::List(vec![ComponentValue::EntityReference(entity(TARGET)); 600]),
    );
    outer.set(&links).unwrap();
    let inner = document(800, vec![row(TARGET, "Nested root", None)]);
    let result = cook_prefab(
        asset(PREFAB),
        &document(700, vec![outer]),
        &catalog(),
        |_| Ok::<_, &str>(inner.clone()),
    );
    assert!(matches!(
        result,
        Err(CookSceneError::Prefab(
            PrefabError::BindingPathByteLimit { .. }
        ))
    ));
}

#[test]
fn standalone_scene_plugin_cooks_and_loads_scene_and_prefab_with_tags() {
    use nara_scene::{Tags, switch_scene_sync};

    let scene_id = asset(901);
    let prefab_id = asset(902);
    let scene_entity = entity(903);
    let prefab_root = entity(904);
    let instance_uuid = entity(905);

    let mut scene_row = row(903, "Tagged Scene Entity", None);
    scene_row
        .set(&Tags::single("scene-tag").with_tag("common"))
        .unwrap();
    let scene_doc = document(901, vec![scene_row]);

    let mut prefab_row = row(904, "Tagged Prefab Root", None);
    prefab_row
        .set(&Tags::single("prefab-tag").with_tag("common"))
        .unwrap();
    let prefab_doc = document(902, vec![prefab_row]);

    let builtins = nara_scene::authoring::builtin_component_schemas().unwrap();
    let scene_ron = scene_doc.to_ron_with(&builtins).unwrap();
    let prefab_ron = prefab_doc.to_ron_with(&builtins).unwrap();

    let mut source = MemoryAssetSource::new();
    source
        .insert(&asset_id_path(scene_id), scene_ron.into_bytes())
        .unwrap();
    source
        .insert(&asset_id_path(prefab_id), prefab_ron.into_bytes())
        .unwrap();

    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    assert!(
        nara_reflect::component_registry(app.world())
            .unwrap()
            .components()
            .iter()
            .any(|schema| schema.id().as_str() == Tags::COMPONENT_ID)
    );
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Source,
        source,
        [
            (scene_id, NpakEntryKind::Scene),
            (prefab_id, NpakEntryKind::Prefab),
        ],
    ))
    .unwrap();

    let world = app.world_mut().unwrap();
    let scene_instance = switch_scene_sync(world, scene_id).unwrap();
    let live_scene_entity = world
        .resource::<SceneManager>()
        .entities(scene_instance)
        .unwrap()[&scene_entity];
    assert_eq!(
        world.get::<Tags>(live_scene_entity),
        Some(&Tags::single("scene-tag").with_tag("common"))
    );

    let prefab_outcome = instantiate_prefab_sync(
        world,
        prefab_id,
        PrefabInstantiateOptions::default().with_instance_uuid(instance_uuid),
    )
    .unwrap();
    assert_eq!(prefab_outcome.root_uuid, instance_uuid);
    assert_eq!(
        world.get::<Tags>(prefab_outcome.root),
        Some(&Tags::single("prefab-tag").with_tag("common"))
    );
    assert_ne!(prefab_root, instance_uuid);
}

#[test]
fn retirement_detaches_detach_and_survive_prefab_reparented_by_unload_hook() {
    #[derive(Resource)]
    struct ReparentSurviving {
        first: Entity,
        second: Entity,
        prefab_root: Entity,
    }

    let cooked_prefab =
        cook_single(document(920, vec![row(ROOT, "Survivor", None)]), &catalog()).bytes;
    let mut app = app(cooked_source([(
        asset(PREFAB),
        NpakEntryKind::Prefab,
        cooked_prefab,
    )]));
    let world = app.world_mut().unwrap();
    world
        .register_component_hooks::<Name>()
        .on_remove(|mut world, context| {
            let Some(&ReparentSurviving {
                first,
                second,
                prefab_root,
            }) = world.get_resource::<ReparentSurviving>()
            else {
                return;
            };
            if context.entity == first {
                world.commands().entity(prefab_root).insert(ChildOf(second));
            }
        });
    let (_, scene_instance, [first, second]) = two_root_scene(world);
    let prefab = instantiate_prefab_sync(
        world,
        asset(PREFAB),
        PrefabInstantiateOptions::default()
            .with_instance_uuid(entity(921))
            .with_parent_unload_policy(PrefabParentUnloadPolicy::DetachAndSurvive),
    )
    .unwrap();
    world.insert_resource(ReparentSurviving {
        first,
        second,
        prefab_root: prefab.root,
    });
    world
        .resource_mut::<SceneManager>()
        .despawn_scene(scene_instance);
    app.update_with_delta(Duration::ZERO).unwrap();

    let world = app.world();
    assert!(world.get_entity(first).is_err());
    assert!(world.get_entity(second).is_err());
    assert!(world.get_entity(prefab.root).is_ok());
    assert!(world.get::<ChildOf>(prefab.root).is_none());
    assert_eq!(
        world.resource::<SceneManager>().state(prefab.instance),
        Some(&nara_scene::SceneLoadState::Ready)
    );
}

#[test]
fn register_builtin_scene_component_does_not_pollute_reflection_on_native_id_conflict() {
    #[derive(Component, Schema)]
    #[schema(id = "nara.Name", version = 1)]
    struct BogusName {
        wrong_field: u32,
    }

    let mut app = App::new();
    app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
        .unwrap();
    let error = nara_scene::register_builtin_scene_component::<BogusName>(&mut app).unwrap_err();
    assert!(matches!(
        *error,
        SceneError::Cooked(CookedSceneError::DuplicateType {
            registered: "nara.Name",
            ..
        })
    ));
    let catalog = nara_reflect::component_registry(app.world()).unwrap();
    assert!(
        catalog
            .components()
            .iter()
            .all(|schema| schema.id().as_str() != "nara.Name"),
        "failed native registration must not leave a bogus schema in ComponentRegistry"
    );
}

#[test]
fn builder_publishes_final_root_overrides_before_ready() {
    use nara_core::Quat;
    use nara_scene::prelude::PrefabSpawnBuilder;
    #[derive(Component)]
    struct Score(u32);
    #[derive(Resource, Default)]
    struct Seen(bool);
    let mut app = app(nested_source(cook_nested(&nested_prefabs())));
    let world = app.world_mut().unwrap();
    let parent = world.spawn_empty().id();
    world.init_resource::<Seen>();
    world.add_observer(
        move |event: On<PrefabReady>,
              roots: Query<(&Name, &ChildOf, &Transform, &Score)>,
              mut seen: ResMut<Seen>| {
            let (name, child, transform, score) = roots.get(event.entity).unwrap();
            assert_eq!(child.parent(), parent);
            assert_eq!(name.as_str(), "Overridden");
            assert_eq!(score.0, 42);
            assert_eq!(transform.translation, Vec3::Y);
            assert_eq!(transform.rotation, Quat::from_rotation_x(0.2));
            assert_eq!(transform.scale, Vec3::splat(3.));
            seen.0 = true;
        },
    );
    let outcome = PrefabSpawnBuilder::new(asset(PREFAB))
        .with_parent(parent)
        .with_name("Overridden")
        .with_transform(Transform::from_xy(5., 6.))
        .with_translation(Vec3::Y)
        .with_rotation(Quat::from_rotation_x(0.2))
        .with_scale(Vec3::splat(3.))
        .with_component(Score(42))
        .spawn(world)
        .unwrap();
    assert!(world.resource::<Seen>().0);
    assert_eq!(
        world.resource::<SceneManager>().state(outcome.instance),
        Some(&nara_scene::SceneLoadState::Ready)
    );
}

#[test]
fn builder_rejects_invalid_overrides_and_missing_parent_before_publication() {
    use nara_scene::PrefabSpawnBuilder;
    let cooked = cook_nested(&nested_prefabs());
    let mut app = app(nested_source(cooked));
    let world = app.world_mut().unwrap();
    let parent = world.spawn_empty().id();
    world.despawn(parent);
    let id = asset(PREFAB);
    let baseline = world.entity_count();
    assert!(
        PrefabSpawnBuilder::new(id)
            .with_parent(parent)
            .spawn(world)
            .is_err()
    );
    for builder in [
        PrefabSpawnBuilder::new(id).with_translation(Vec3::NAN),
        PrefabSpawnBuilder::new(id).with_component(ChildOf(parent)),
    ] {
        assert!(matches!(
            builder.spawn(world),
            Err(SceneError::InvalidPrefabOverride(_))
        ));
    }
    assert_eq!(world.entity_count(), baseline);
    assert_eq!(
        world.resource::<SceneManager>().ready_instances().count(),
        0
    );
    assert!(
        world
            .resource::<nara_asset::AssetServer>()
            .leases()
            .leased_products()
            .is_empty()
    );
}

#[test]
fn builder_replaces_authored_components_in_a_supplied_snapshot() {
    let mut root = row(1, "Original", None);
    root.set(&Target(entity(2))).unwrap();
    root.set(&Transform::from_xy(1., 2.)).unwrap();
    let cooked = cook_single(
        document(3, vec![root, row(2, "Child", Some(1))]),
        &catalog(),
    );
    let prefab = PrefabAsset::from_cooked(cooked.bytes).unwrap();
    let mut app = app(cooked_source([]));
    let world = app.world_mut().unwrap();
    let spawned = nara_scene::PrefabSpawnBuilder::from_asset(asset(PREFAB), &prefab)
        .with_component(Target(entity(55)))
        .with_scale(Vec3::new(2., 3., 1.))
        .spawn(world)
        .unwrap();
    assert_eq!(world.get::<Target>(spawned.root), Some(&Target(entity(55))));
    let pose = world.get::<Transform>(spawned.root).unwrap();
    assert_eq!(pose.translation, Vec3::new(1., 2., 0.));
    assert_eq!(pose.scale, Vec3::new(2., 3., 1.));
}

pub(super) fn assert_camera_rejected(
    bytes: &[u8],
    policy: nara_scene::cooked::UnknownComponentPolicy,
    component: &str,
) {
    use nara_asset::{AssetProductRef, AssetServer};
    let scene = bytes.starts_with(b"NSCN");
    let kind = if scene {
        NpakEntryKind::Scene
    } else {
        NpakEntryKind::Prefab
    };
    let mut app = app(cooked_source([
        (asset(80), kind, bytes.to_vec()),
        (asset(CLIP), NpakEntryKind::PropertyAnimation, vec![1]),
    ]));
    let world = app.world_mut().unwrap();
    let sentinel = world.spawn_empty().id();
    let count = world.entities().len();
    let error = if scene {
        nara_scene::instantiate_scene_sync(
            world,
            asset(80),
            SceneInstantiateOptions {
                unknown_components: policy,
                ..Default::default()
            },
        )
        .err()
    } else {
        instantiate_prefab_sync(
            world,
            asset(80),
            PrefabInstantiateOptions {
                unknown_components: policy,
                ..Default::default()
            },
        )
        .err()
    }
    .expect("retired column reached spawn");
    assert!(error.to_string().contains(component), "{error:?}");
    assert_eq!(world.entities().len(), count);
    assert!(world.get_entity(sentinel).is_ok());
    let manager = world.resource::<SceneManager>();
    assert_eq!(manager.ready_instances().count(), 0);
    assert!(manager.state(SceneInstanceId::from_raw(1)).is_none());
    assert!(
        world
            .resource::<AssetServer>()
            .get_product_handle::<FixtureClip>(AssetProductRef::primary(asset(CLIP)))
            .is_none()
    );
}

#[test]
fn builder_admits_missing_schema_columns_before_asset_validation_and_pinning() {
    use nara_scene::{
        PersistentPlacement, PersistentPlacementId, PersistentWorldMember, PrefabSpawnBuilder,
        RegionId,
    };
    let cooked = cook_single(document(PREFAB, vec![row(1, "Root", None)]), &catalog());
    let mut app = app(nested_source(cooked));
    nara_scene::register_scene_dependency_kinds::<AnimationSource>(&mut app, |source, visit| {
        visit(
            "clip",
            nara_asset::AssetProductRef::primary(source.clip),
            NpakEntryKind::PropertyAnimation,
        );
    })
    .unwrap();
    let placement = PersistentPlacementId::new(RegionId::new(asset(500), [0; 3]), entity(1));
    let world = app.world_mut().unwrap();
    for builder in [
        PrefabSpawnBuilder::new(asset(PREFAB)).with_component(PersistentPlacement(placement)),
        PrefabSpawnBuilder::new(asset(PREFAB)).with_component(PersistentWorldMember { placement }),
    ] {
        assert!(matches!(
            builder.spawn(world),
            Err(SceneError::InvalidPrefabOverride(_))
        ));
    }
    let spawn =
        |clip| PrefabSpawnBuilder::new(asset(PREFAB)).with_component(AnimationSource { clip });
    assert!(spawn(asset(PREFAB)).spawn(world).is_err());
    let outcome = spawn(asset(CLIP)).spawn(world).unwrap();
    assert_eq!(
        world.get::<AnimationSource>(outcome.root).unwrap().clip,
        asset(CLIP)
    );
    assert!(
        world
            .resource::<SceneManager>()
            .asset_lease(outcome.instance)
            .unwrap()
            .products()
            .contains(&nara_asset::AssetProductRef::primary(asset(CLIP)))
    );
}

#[test]
fn replacing_a_published_prefab_link_pins_only_the_effective_clip() {
    use nara_asset::AssetProductRef;
    let mut root = row(ROOT, "Root", None);
    root.set(&AnimationSource { clip: asset(CLIP) }).unwrap();
    let cooked = cook_single(document(PREFAB, vec![root]), &catalog());
    let replacement = asset(999);
    let mut app = app(cooked_source([
        (asset(PREFAB), NpakEntryKind::Prefab, cooked.bytes),
        (asset(CLIP), NpakEntryKind::PropertyAnimation, vec![1]),
        (replacement, NpakEntryKind::PropertyAnimation, vec![2]),
    ]));
    nara_scene::register_scene_dependency_kinds::<AnimationSource>(&mut app, |source, visit| {
        visit(
            "clip",
            AssetProductRef::primary(source.clip),
            NpakEntryKind::PropertyAnimation,
        );
    })
    .unwrap();
    let world = app.world_mut().unwrap();
    let outcome = nara_scene::PrefabSpawnBuilder::new(asset(PREFAB))
        .with_component(AnimationSource { clip: replacement })
        .spawn(world)
        .unwrap();
    let products = world
        .resource::<SceneManager>()
        .asset_lease(outcome.instance)
        .unwrap()
        .products();
    assert!(products.contains(&AssetProductRef::primary(replacement)));
    assert!(!products.contains(&AssetProductRef::primary(asset(CLIP))));
    assert_eq!(
        world.get::<AnimationSource>(outcome.root).unwrap().clip,
        replacement
    );
}
