use std::{collections::BTreeMap, path::Path, sync::Arc};

use dockspace::{Axis, DockLayout, DockNode, DockRoot, DockSurface, Dockspace, ItemKeyMap, RootId};
use fret_core::UiValue;
use fret_data::DataStore;
use nara_asset::cooked::{NpakArchive, NpakCompression, NpakEntryKind, NpakInput, encode_npak};
use nara_core::{AssetId, DocumentId, EntityUuid};
use nara_ecs::Component;
use nara_editor::{
    docking::{self, PanelInstanceKey, PanelStore},
    inspector::InspectorPanel,
    workspace::{DocumentTab, Workspace},
};
use nara_editor_core::{
    EditorCommand, EditorDocument, EditorExtensionBundle, EditorExtensionId, EditorMenuExtension,
    EditorPanelDescriptor, EditorPanelDock, EditorRegistry, EditorSession, EditorValidationCommand,
    ExtensionCommandBinding, ExtensionContribution, ExtensionEditGrant, ExtensionHostError,
    ExtensionInput, InspectorControlSpec, InspectorExtensionMode, InspectorFieldContext,
    InspectorFieldExtension, InspectorFieldMatcher,
};
use nara_project::workflow::{ProjectTrust, create_project};
use nara_reflect::{
    ComponentFieldPath, ComponentSchemaCatalog, ComponentTypeId, ComponentValue, Schema,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    cook::cook_flattened_scene,
    cooked::{CookedRegistry, CookedScene},
};
use uuid::Uuid;

#[derive(Component, Schema)]
#[schema(id = "sample.loot.Entry", version = 1)]
struct LootEntry {
    item: u64,
    #[schema(range = 1..=1000)]
    weight: u32,
}

const OWNER: &str = "sample.loot";
const PANELS: [&str; 2] = ["ext/sample.loot/weights/one", "ext/sample.loot/weights/two"];
type Items = BTreeMap<u64, &'static str>;

fn id(name: &str) -> EditorExtensionId {
    EditorExtensionId::new(format!("{OWNER}.{name}")).unwrap()
}

fn component() -> ComponentTypeId {
    ComponentTypeId::new(LootEntry::COMPONENT_ID)
}

fn weight() -> ComponentFieldPath {
    ComponentFieldPath::from_fields(["weight"])
}

fn set_weight(entities: &[EntityUuid], value: u64) -> EditorCommand {
    EditorCommand::SetField {
        entities: entities.to_vec(),
        component: component(),
        path: weight(),
        value: ComponentValue::U64(value),
    }
}

fn entries(document: &SceneDocument) -> impl Iterator<Item = LootEntry> + '_ {
    document
        .entities
        .iter()
        .filter_map(|row| row.typed::<LootEntry>().unwrap())
}

fn probability(context: &InspectorFieldContext<'_>) -> Option<InspectorControlSpec> {
    let ComponentValue::U64(value) = context.value? else {
        return None;
    };
    let total: u64 = entries(context.document)
        .map(|entry| u64::from(entry.weight))
        .sum();
    let percent = 100.0 * *value as f64 / total as f64;
    let text = if percent.fract() == 0.0 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.2}%")
    };
    Some(InspectorControlSpec::ReadOnlyBadge {
        label: "Probability".into(),
        text,
    })
}

fn plugin(items: &Items) -> ExtensionContribution {
    let items = items.clone();
    let matcher = InspectorFieldMatcher::ExactField {
        component: component(),
        path: weight(),
    };
    ExtensionContribution {
        owner: OWNER.into(),
        bundle: EditorExtensionBundle {
            menu_items: vec![EditorMenuExtension {
                id: id("menu"),
                menu_path: "Loot".into(),
                label: "Set weight to 30".into(),
                shortcut: None,
                command_id: id("set_weight"),
            }],
            validation_commands: vec![EditorValidationCommand {
                id: id("validate"),
                label: "Validate loot".into(),
                description: "Check item references".into(),
                command_id: id("check_items"),
            }],
            panels: vec![EditorPanelDescriptor {
                id: id("weights"),
                title: "Weights".into(),
                blueprint_asset: None,
                default_dock: EditorPanelDock::Right,
            }],
            ..Default::default()
        },
        commands: vec![
            ExtensionCommandBinding {
                id: id("set_weight"),
                available: Some(Arc::new(|session, _| {
                    !session.selection().entities().is_empty()
                })),
                grant: ExtensionEditGrant::FieldWriteSelected {
                    component: component(),
                    path: weight(),
                },
                handler: Arc::new(|session, _| {
                    Ok(vec![set_weight(session.selection().entities(), 30)])
                }),
            },
            ExtensionCommandBinding {
                id: id("check_items"),
                available: None,
                grant: ExtensionEditGrant::ReadOnly,
                handler: Arc::new(move |session, _| {
                    for entry in entries(session.preview_scene()) {
                        if !items.contains_key(&entry.item) {
                            return Err(format!("Missing item {}", entry.item));
                        }
                    }
                    Ok(vec![])
                }),
            },
        ],
        inspector_fields: vec![
            InspectorFieldExtension {
                id: id("slider"),
                owner: OWNER.into(),
                mode: InspectorExtensionMode::Replace,
                matcher: matcher.clone(),
                priority_override: None,
                compute: Arc::new(|context| {
                    assert!(context.range.is_some() && context.is_writable);
                    Some(InspectorControlSpec::Slider {
                        min: 1.,
                        max: 1000.,
                        step: 1.,
                        unit: None,
                    })
                }),
            },
            InspectorFieldExtension {
                id: id("probability"),
                owner: OWNER.into(),
                mode: InspectorExtensionMode::Decorate,
                matcher,
                priority_override: None,
                compute: Arc::new(probability),
            },
        ],
    }
}

fn loot_session(item: u64) -> EditorSession {
    let mut scene = SceneDocument::new(DocumentId::try_from_uuid(Uuid::from_u128(10)).unwrap());
    for (index, item, weight) in [(1, item, 60), (2, 2, 40)] {
        let mut row = SceneEntity::new(
            EntityUuid::try_from_uuid(Uuid::from_u128(index)).unwrap(),
            "Drop",
        );
        row.set(&LootEntry { item, weight }).unwrap();
        scene.entities.push(row);
    }
    let catalog =
        ComponentSchemaCatalog::from_components([LootEntry::type_schema().unwrap()]).unwrap();
    EditorSession::new(
        EditorDocument::new(scene).unwrap(),
        EditorRegistry::new([], catalog).unwrap(),
    )
}

fn layout() -> Vec<u8> {
    let mut keys = ItemKeyMap::new();
    let builtins: Vec<_> = docking::builtin_factories()
        .map(|factory| keys.ensure_item(factory.key()))
        .collect();
    let [one, two] = PANELS.map(|key| keys.ensure_item(key));
    let pinned = builtins.len();
    let split = DockNode::split(
        Axis::Horizontal,
        [
            (
                DockNode::central_tabs(builtins.into_iter().chain([one])).with_pinned_count(pinned),
                0.68,
            ),
            (DockNode::tabs([two]), 0.32),
        ],
    )
    .unwrap();
    let layout = DockLayout::new([DockSurface::new(
        docking::DOCK_SURFACE,
        DockRoot::new(RootId::const_new::<1>(), split),
    )])
    .unwrap();
    Dockspace::from_layout(layout, Default::default())
        .unwrap()
        .save_document(&keys, None)
        .unwrap()
        .to_json_bytes()
        .unwrap()
}

fn check_runtime(session: &EditorSession, items: &Items) {
    let asset = AssetId::try_from_uuid(Uuid::from_u128(20)).unwrap();
    let pack = || {
        let output =
            cook_flattened_scene(session.document().scene(), session.registry().catalog()).unwrap();
        encode_npak(&[NpakInput::new(
            asset,
            NpakEntryKind::Scene,
            &output.bytes,
            NpakCompression::None,
        )])
        .unwrap()
    };
    let bytes = pack();
    assert_eq!(bytes, pack());
    let archive = NpakArchive::from_bytes(bytes).unwrap();
    let payload = archive.read_kind(asset, NpakEntryKind::Scene).unwrap();
    let scene = CookedScene::parse(&payload).unwrap();
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<LootEntry>()
        .unwrap();
    let prepared = scene.prepare(&registry).unwrap();
    let sample = |mut ticket: u32| {
        for row in prepared.rows() {
            let entry = row.get::<LootEntry>().unwrap();
            if ticket < entry.weight {
                return Some(items[&entry.item]);
            }
            ticket -= entry.weight;
        }
        None
    };
    assert!((0..60).all(|t| sample(t) == Some("Coin")));
    assert!((60..100).all(|t| sample(t) == Some("Gem")));
    assert_eq!(sample(100), None);
}

fn weight_row(panel: &mut InspectorPanel, store: &mut DataStore, ws: &Workspace) -> UiValue {
    panel.sync(store, ws, false, false);
    store
        .get(store.find_path("nara.inspector.rows").unwrap())
        .unwrap()
        .as_list()
        .unwrap()
        .iter()
        .find(|row| row.as_object().unwrap()["id"].as_str() == Some("sample.loot.Entry::weight"))
        .unwrap()
        .clone()
}

fn check_probabilities(
    ws: &mut Workspace,
    panel: &mut InspectorPanel,
    store: &mut DataStore,
    entities: [EntityUuid; 2],
    expected: [&str; 2],
) {
    for (entity, text) in entities.into_iter().zip(expected) {
        ws.select([entity]);
        let row = weight_row(panel, store, ws);
        let fields = row.as_object().unwrap();
        assert_eq!(fields["kind"].as_str(), Some("slider"));
        assert_eq!(fields["slider_min"].as_f64(), Some(1.));
        assert_eq!(fields["slider_max"].as_f64(), Some(1000.));
        assert_eq!(fields["slider_step"].as_f64(), Some(1.));
        let badges = fields["decorations"].as_list().unwrap();
        assert_eq!(badges.len(), 1);
        assert_eq!(badges[0].as_object().unwrap()["text"].as_str(), Some(text));
    }
}

#[test]
fn external_loot_table_survives_unload_restore_and_cook() {
    nara_editor::blueprints::with_workbench_stack(exercise_plugin).unwrap();
}

fn exercise_plugin() {
    use nara_editor::blueprints::{
        editor_text_cache, find_key, load_editor_module, mount_pane_surface,
    };
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("loot");
    create_project(
        &project,
        "loot",
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
    )
    .unwrap();
    let mut ws = Workspace::open(&project, ProjectTrust::Untrusted, None).unwrap();
    let doc = ws.documents.open_scene(loot_session(1)).unwrap();
    ws.active_tab = ws.tabs.len();
    ws.tabs.push(DocumentTab {
        id: doc,
        title: "Loot".into(),
        opened_asset: None,
    });
    let entities = [0, 1].map(|index| ws.session().preview_scene().entities[index].id);
    let items = Items::from([(1, "Coin"), (2, "Gem")]);
    let mut panel = InspectorPanel::default();
    let mut store = DataStore::new();
    nara_editor::panels::seed_shared(&mut store, "Loot", true, false);
    InspectorPanel::seed(&mut store);
    ws.select(entities);
    let drag = ws.documents.begin_gesture(doc).unwrap();
    let stamp = ws.session().stamp();
    let lease = ws.extensions.install(plugin(&items)).unwrap();
    assert_eq!(stamp, ws.session().stamp());
    let row = weight_row(&mut panel, &mut store, &ws);
    assert_eq!(row.as_object().unwrap()["kind"].as_str(), Some("slider"));
    assert_eq!(row.as_object().unwrap()["mixed"], UiValue::Bool(true));
    assert!(
        ws.documents
            .apply_gesture(doc, &drag, set_weight(&entities, 0))
            .is_err()
    );
    for value in [50, 45, 30] {
        assert!(
            ws.documents
                .apply_gesture(doc, &drag, set_weight(&entities, value))
                .unwrap()
        );
    }
    let stamp = ws.session().stamp();
    assert!(ws.extensions.remove(&lease).unwrap());
    assert_eq!(stamp, ws.session().stamp());
    assert!(ws.session().owns_gesture(&drag));
    assert!(ws.documents.end_gesture(doc, &drag).unwrap());
    assert_eq!(ws.documents.undo_status(doc).depth, 1);
    let weights = |ws: &Workspace| {
        entries(ws.session().document().scene())
            .map(|e| e.weight)
            .collect::<Vec<_>>()
    };
    assert_eq!(weights(&ws), [30, 30]);
    assert!(ws.documents.undo(doc).unwrap());
    assert_eq!(weights(&ws), [60, 40]);
    assert!(ws.documents.redo(doc).unwrap());
    assert_eq!(weights(&ws), [30, 30]);
    assert!(ws.documents.undo(doc).unwrap());

    let lease = ws.extensions.install(plugin(&items)).unwrap();
    check_probabilities(
        &mut ws,
        &mut panel,
        &mut store,
        entities,
        ["60.0%", "40.0%"],
    );
    let (surface, _mount) = mount_pane_surface(
        &load_editor_module().unwrap(),
        "InspectorPane",
        store,
        &mut editor_text_cache(false),
    )
    .unwrap();
    find_key(&surface, "extension-slider").unwrap();
    find_key(&surface, "extension-decoration").unwrap();
    let mut store = surface.store;
    let validate = |session: &EditorSession| {
        ws.extensions
            .plan(&id("validate"), session, ExtensionInput::default())
    };
    assert!(validate(ws.session()).is_ok());
    assert!(
        matches!(validate(&loot_session(9)), Err(ExtensionHostError::Handler(message)) if message == "Missing item 9")
    );
    ws.select([entities[0]]);
    let proposal = ws
        .extensions
        .plan(&id("menu"), ws.session(), ExtensionInput::default())
        .unwrap();
    assert!(
        ws.extensions
            .commit(&mut ws.documents, doc, proposal)
            .unwrap()
    );
    assert_eq!(weights(&ws), [30, 40]);
    check_probabilities(
        &mut ws,
        &mut panel,
        &mut store,
        entities,
        ["42.86%", "57.14%"],
    );

    let mut panels = PanelStore::default();
    panels.sync_extensions(&ws.extensions, None);
    let handles = PANELS.map(|key| panels.open(PanelInstanceKey::parse(key).unwrap()).unwrap());
    let surfaces = handles.map(|handle| panels.get(handle).unwrap().surface);
    assert_ne!(surfaces[0], surfaces[1]);
    let bytes = layout();
    let stamp = ws.session().stamp();
    assert!(ws.extensions.remove(&lease).unwrap());
    assert_eq!(stamp, ws.session().stamp());
    let row = weight_row(&mut panel, &mut store, &ws);
    assert_eq!(row.as_object().unwrap()["kind"].as_str(), Some("number"));
    assert!(
        row.as_object().unwrap()["decorations"]
            .as_list()
            .unwrap()
            .is_empty()
    );
    panels.sync_extensions(&ws.extensions, None);
    let (dock, keys, _) = docking::validate_document_json(&bytes).unwrap();
    let save = || {
        dock.save_document(&keys, None)
            .unwrap()
            .to_json_bytes()
            .unwrap()
    };
    assert_eq!(save(), bytes);
    for handle in handles {
        let panel = panels.get(handle).unwrap();
        assert!(panel.placeholder);
        assert_eq!(panel.title, "Extension Disabled");
    }
    assert!(ws.documents.undo(doc).unwrap());
    assert_eq!(weights(&ws), [60, 40]);
    check_runtime(ws.session(), &items);
    ws.extensions.install(plugin(&items)).unwrap();
    panels.sync_extensions(&ws.extensions, None);
    for (handle, surface) in handles.into_iter().zip(surfaces) {
        let panel = panels.get(handle).unwrap();
        assert!(!panel.placeholder);
        assert_eq!(panel.title, "Weights");
        assert_eq!(panel.surface, surface);
    }
    assert_eq!(save(), bytes);
}
