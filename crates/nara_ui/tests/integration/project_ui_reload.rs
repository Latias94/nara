#![cfg(all(feature = "fret-authoring", feature = "runtime", any(unix, windows)))]

use std::{
    error::Error,
    fs, io,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetHandleId, AssetPlugin, AssetProductRef, AssetServer, AssetSlotRevision,
    AssetState, AssetStates, AssetVersion, ImporterRegistry, LoadState, RuntimeAssetSource,
    watch::ProjectImportWatchPlugin,
};
use nara_input::InputPlugin;
use nara_render_core::RenderTarget;
use nara_ui::{
    FontFace, FretAction, Ui, UiDocument, UiId, UiPlugin, UiSurfaceMode, UiValue,
    authoring::register_fret_importers,
    core::{
        ChangeSource, EditMode, EditPhase, ImeQuery, InputEvent, KeyCode, KeyStroke, NavDirection,
        Utf16Range, layout::ViewportMetrics,
    },
    mount_ui_asset,
};
use skrifa::{FontRef, MetadataProvider};

const HUD_FILE: &str = "hud.fret";
const STATUS_FILE: &str = "panels/status.fret";
const HUD_ID: &str = "0193a100-1111-7000-8000-000000000031";
const STATUS_ID: &str = "0193a100-1111-7000-8000-000000000032";
const CALLSIGN_FONT: &[u8] = include_bytes!("../fixtures/NotoSansSC-Callsign.otf");

fn hud(title: &str) -> String {
    format!(
        r#"@fret(1)

import "./panels/status.fret" as panel

extern callsign: String

export component Hud() {{
    col(key: "panel", w: 280px, h: 140px) {{
        text("{title}", key: "title", h: 24px)
        panel::Status()
        text_input(key: "callsign", w: 240px, h: 36px, value <=> callsign)
    }}
}}"#
    )
}

fn status(label: &str) -> String {
    format!(
        r#"@fret(1)

export component Status() {{
    text("{label}", key: "status", h: 24px)
}}"#
    )
}

fn write_fixture(
    assets: &Path,
    file: &str,
    id: &str,
    importer: &str,
    source: impl AsRef<[u8]>,
) -> io::Result<()> {
    fs::write(assets.join(file), source)?;
    fs::write(
        assets.join(format!("{file}.meta")),
        format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
    )
}

fn watch_project(project: &Path) -> Result<App, Box<dyn Error>> {
    let mut importers = ImporterRegistry::new();
    register_fret_importers(&mut importers)?;
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        project,
        "assets",
        importers,
        "development",
    )?;
    let mut app = App::new();
    app.add_plugin(AssetPlugin)?
        .add_plugin(InputPlugin)?
        .add_plugin(UiPlugin)?
        .set_asset_source(source)?
        .add_plugin(ProjectImportWatchPlugin)?;
    Ok(app)
}

fn press(key: KeyCode) -> InputEvent {
    InputEvent::KeyDown {
        stroke: KeyStroke::logical(key, Default::default()),
        repeat: false,
    }
}

fn metrics() -> ViewportMetrics {
    ViewportMetrics::new([360.0, 240.0])
}

fn labels(document: &UiDocument) -> [&str; 2] {
    let tree = document.tree();
    let [panel] = *tree.children(document.root()) else {
        panic!("expected the HUD panel")
    };
    let [title, status, _] = *tree.children(panel) else {
        panic!("expected two labels and the callsign")
    };
    [title, status].map(|node| tree.text_content(node).unwrap().as_str())
}

fn bundle_id(app: &App, reference: AssetProductRef) -> AssetHandleId {
    let world = app.world();
    let server = world.resource::<AssetServer>();
    world
        .resource::<AssetStates>()
        .iter()
        .find_map(|(id, _)| (server.product(id) == Some(reference)).then_some(id))
        .expect("mount should publish the HUD bundle")
}

fn publication(app: &App, asset: AssetHandleId) -> (AssetVersion, AssetSlotRevision) {
    let states = app.world().resource::<AssetStates>();
    (
        states.state(asset).unwrap().usable_version().unwrap(),
        *states.published_slot_revision(asset).unwrap(),
    )
}

fn wait_for(
    app: &mut App,
    asset: AssetHandleId,
    description: &str,
    ready: impl Fn(&App, &AssetState) -> bool,
) -> Result<(), Box<dyn Error>> {
    let mut delay = Duration::from_millis(1);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        app.update_with_delta(Duration::ZERO)?;
        let state = app.world().resource::<AssetStates>().state(asset).unwrap();
        if ready(app, state) {
            return Ok(());
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {description}: {state:?}"
        );
        thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = Duration::from_millis(2);
    }
}

fn assert_composition(document: &mut UiDocument, ime: &ImeQuery) {
    let tree = document.tree();
    assert_eq!(tree.focused(), Some(ime.node()));
    assert_eq!(tree.key(ime.node()), Some("callsign"));
    assert_eq!(
        tree.selected_range_utf16(ime.node()),
        Some(Utf16Range::new(6, 6))
    );
    assert_eq!(document.ime_query().as_ref(), Some(ime));

    let fallback = FontRef::new(CALLSIGN_FONT).unwrap();
    let charmap = fallback.charmap();
    let expected = ['中', '继'].map(|ch| u16::try_from(charmap.map(ch).unwrap().to_u32()).unwrap());
    let drawn: Vec<_> = document
        .draw_list()
        .glyphs()
        .iter()
        .filter_map(|glyph| {
            let font = document.font(glyph.key.font_id)?;
            (font.data() == CALLSIGN_FONT).then_some(glyph.key.glyph_id)
        })
        .collect();
    assert_eq!(drawn, expected);
}

fn wait_for_reload(
    app: &mut App,
    asset: AssetHandleId,
    surface: UiId,
    before: &(AssetVersion, AssetSlotRevision),
    expected: [&str; 2],
) -> Result<(AssetVersion, AssetSlotRevision), Box<dyn Error>> {
    wait_for(
        app,
        asset,
        &format!("HUD labels {expected:?}"),
        |app, state| {
            if state.load_state() != &LoadState::Loaded || state.version() <= before.0 {
                return false;
            }
            let ui = app.world().non_send::<Ui>();
            let document = ui.document(surface).unwrap();
            labels(&document) == expected
        },
    )?;
    let after = publication(app, asset);
    assert_ne!(after.1, before.1);
    Ok(after)
}

#[test]
fn project_watch_patches_entry_and_companion_without_losing_cjk_composition()
-> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let assets = project.path().join("assets");
    fs::create_dir_all(assets.join("panels"))?;
    write_fixture(&assets, HUD_FILE, HUD_ID, "nara.fret", hud("Relay"))?;
    write_fixture(
        &assets,
        STATUS_FILE,
        STATUS_ID,
        "nara.fret",
        status("Ready"),
    )?;

    let mut app = watch_project(project.path())?;

    let reference = AssetProductRef::primary(HUD_ID.parse()?);
    let surface = mount_ui_asset(
        app.world_mut()?,
        reference,
        "Hud",
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    )?;
    let asset = bundle_id(&app, reference);
    let mut published = publication(&app, asset);

    let (path, ime, mut painted) = {
        let mut ui = app.world_mut()?.non_send_mut::<Ui>();
        let mut document = ui.document_mut(surface).unwrap();
        document.register_font_face(&FontFace::from_bytes(CALLSIGN_FONT.to_vec(), 0)?);
        let data = document.data_mut();
        let path = data.path("callsign");
        assert!(data.set(path, UiValue::Str("Beacon".into())));
        document.prepare(metrics(), 1.0, 0.0)?;
        assert_eq!(labels(&document), ["Relay", "Ready"]);

        let input = document.dispatch(press(KeyCode::Tab)).target.unwrap();
        assert!(
            document
                .dispatch(press(KeyCode::Arrow(NavDirection::Left)))
                .consumed
        );
        assert_eq!(
            document.tree().selected_range_utf16(input),
            Some(Utf16Range::new(5, 5))
        );
        assert!(
            document
                .dispatch(InputEvent::ImePreedit {
                    text: "中继".into(),
                    selection_utf16: Some(Utf16Range::new(1, 1)),
                })
                .consumed
        );
        document.prepare(metrics(), 1.0, 0.0)?;
        let ime = document.ime_query().expect("focused CJK composition");
        assert_eq!(ime.node(), input);
        assert_eq!(ime.marked_range_utf16(), Some(Utf16Range::new(5, 7)));
        assert!(ime.cursor_area().width > 0.0 && ime.cursor_area().height > 0.0);
        assert_composition(&mut document, &ime);
        (path, ime, document.draw_list().cache_key())
    };

    for (file, text, expected) in [
        (
            HUD_FILE,
            hud("Flight controls"),
            ["Flight controls", "Ready"],
        ),
        (
            STATUS_FILE,
            status("Check in"),
            ["Flight controls", "Check in"],
        ),
    ] {
        fs::write(assets.join(file), text)?;
        published = wait_for_reload(&mut app, asset, surface, &published, expected)?;
        let mut ui = app.world_mut()?.non_send_mut::<Ui>();
        let mut document = ui.document_mut(surface).unwrap();
        document.prepare(metrics(), 1.0, 0.0)?;
        assert_composition(&mut document, &ime);
        let current = document.draw_list().cache_key();
        assert_ne!(current, painted);
        painted = current;
    }

    fs::write(
        assets.join(STATUS_FILE),
        "@fret(1)\nexport component Status() { text(",
    )?;
    wait_for(
        &mut app,
        asset,
        "invalid companion Fret module to fail",
        |_, state| matches!(state.load_state(), LoadState::Failed { .. }),
    )?;
    assert_eq!(publication(&app, asset), published);
    {
        let mut ui = app.world_mut()?.non_send_mut::<Ui>();
        let mut document = ui.document_mut(surface).unwrap();
        document.prepare(metrics(), 1.0, 0.0)?;
        assert_eq!(labels(&document), ["Flight controls", "Check in"]);
        assert_eq!(document.draw_list().cache_key(), painted);
        assert_composition(&mut document, &ime);
    }

    fs::write(assets.join(STATUS_FILE), status("Cleared"))?;
    wait_for_reload(
        &mut app,
        asset,
        surface,
        &published,
        ["Flight controls", "Cleared"],
    )?;
    {
        let mut ui = app.world_mut()?.non_send_mut::<Ui>();
        let mut document = ui.document_mut(surface).unwrap();
        document.prepare(metrics(), 1.0, 0.0)?;
        assert_ne!(document.draw_list().cache_key(), painted);
        assert_composition(&mut document, &ime);
        assert!(
            document
                .dispatch(InputEvent::TextCommit("航路".into()))
                .consumed
        );
        assert!(matches!(
            document.drain_actions().as_slice(),
            [FretAction::SetPath {
                source,
                path: edited_path,
                mode: EditMode::Absolute(UiValue::Str(value)),
                phase: EditPhase::Commit,
                source_kind: ChangeSource::Keyboard,
                ..
            }] if *source == ime.node() && *edited_path == path && value.as_ref() == "Beaco航路n"
        ));
    }
    app.finish()?;
    Ok(())
}

fn mount_app_kit(project: &Path) -> Result<(App, UiId), Box<dyn Error>> {
    let assets = project.join("assets");
    fs::create_dir(&assets)?;
    write_fixture(
        &assets,
        HUD_FILE,
        HUD_ID,
        "nara.fret",
        r#"@fret(1)
import { Button } from "@fret_ui/app"
import { Icon, Icons } from "@fret_ui/icons"
action confirm() = "hud.confirm"
export component Hud() {
    Button(label: "Confirm", w: 140px) {
        on activate => emit confirm()
        fill prefix { Icon(glyph: $Icons.check) }
    }
}"#,
    )?;

    let mut app = watch_project(project)?;
    let surface = mount_ui_asset(
        app.world_mut()?,
        AssetProductRef::primary(HUD_ID.parse()?),
        "Hud",
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    )?;
    Ok((app, surface))
}

#[test]
fn project_mount_loads_the_v1_app_kit() -> Result<(), Box<dyn Error>> {
    let project = tempfile::tempdir()?;
    let (mut app, surface) = mount_app_kit(project.path())?;
    let mut ui = app.world_mut()?.non_send_mut::<Ui>();
    let mut document = ui.document_mut(surface).unwrap();
    document.prepare(metrics(), 1.0, 0.0)?;
    assert!(!document.draw_list().commands().is_empty());
    assert!(document.dispatch(press(KeyCode::Tab)).consumed);
    assert!(document.dispatch(press(KeyCode::Enter)).consumed);
    assert!(matches!(
        document.drain_actions().as_slice(),
        [FretAction::Trigger { .. }]
    ));
    assert!(
        document
            .drain_cues()
            .iter()
            .any(|cue| cue.cue().0 == "cues/click")
    );
    Ok(())
}

#[cfg(feature = "wgpu")]
#[test]
fn app_kit_button_publishes_click_with_optional_playback() -> Result<(), Box<dyn Error>> {
    use nara_ecs::bevy_ecs::message::Messages;
    use nara_ui::UiCueEvent;

    let project = tempfile::tempdir()?;
    let (mut app, surface) = mount_app_kit(project.path())?;
    #[cfg(feature = "audio")]
    app.world_mut()?
        .insert_resource(nara_audio::AudioMixer::mock()?);
    {
        let mut ui = app.world_mut()?.non_send_mut::<Ui>();
        let mut document = ui.document_mut(surface).unwrap();
        document.prepare(metrics(), 1.0, 0.0)?;
        assert!(document.dispatch(press(KeyCode::Tab)).consumed);
        assert!(document.dispatch(press(KeyCode::Enter)).consumed);
    }
    app.update_with_delta(Duration::ZERO)?;
    let mut cues = app.world_mut()?.resource_mut::<Messages<UiCueEvent>>();
    let click = cues
        .drain()
        .find(|event| event.ui == surface && event.cue.cue().0 == "cues/click")
        .expect("the mounted button must publish its cue");
    assert_eq!(click.audio_started, cfg!(feature = "audio"));
    Ok(())
}

#[cfg(feature = "world-ui")]
#[test]
fn world_panel_selects_its_only_public_template_and_rejects_an_internal_row()
-> Result<(), Box<dyn Error>> {
    use nara_asset::load_asset_product_sync;
    use nara_scene::spatial::{SpatialPlugin, Transform};
    use nara_ui::{Extent2d, UiAssetError, UiDocumentAsset, WorldUiMount};

    let project = tempfile::tempdir()?;
    let assets = project.path().join("assets");
    fs::create_dir_all(assets.join("panels"))?;
    write_fixture(
        &assets,
        HUD_FILE,
        HUD_ID,
        "nara.fret",
        r#"@fret(1)
import { Row } from "./panels/status.fret"
export component Hud() {
    tree_view(key: "outline", row_height: 20, row_template: "Row", row_capacity: 4) {
        scroll_view(w: 80px, h: 60px, axis: .y) {
            host_slot(key: "rows") @wire(headless::TreeView::Content) as export part content
        }
    }
}"#,
    )?;
    write_fixture(
        &assets,
        STATUS_FILE,
        STATUS_ID,
        "nara.fret",
        r#"@fret(1)
export component Row() {
    frame(w: 80px, h: 20px) as export part item
}"#,
    )?;
    let mut app = watch_project(project.path())?;
    app.add_plugin(SpatialPlugin)?;
    let world = app.world_mut()?;
    let reference = AssetProductRef::primary(HUD_ID.parse()?);
    let handle = load_asset_product_sync::<UiDocumentAsset>(world, reference)?;
    let panel = WorldUiMount::from_document(
        handle,
        nara_core::Vec2::ONE,
        Extent2d::new(100, 100).unwrap(),
    );
    let automatic = world.spawn((panel.clone(), Transform::default())).id();
    let explicit = world
        .spawn((panel.0, panel.1.with_template("Row"), Transform::default()))
        .id();
    app.update_with_delta(Duration::ZERO)?;
    let ui = app.world().non_send::<Ui>();
    let id = ui.world_ui_id(automatic).unwrap_or_else(|| {
        panic!(
            "the public entry should mount: {:?}",
            ui.world_ui_mount_error(automatic)
        )
    });
    let document = ui.document(id).unwrap();
    assert!(
        document
            .tree()
            .find_by_key(document.root(), "outline")
            .is_some()
    );
    assert!(
        matches!(ui.world_ui_mount_error(explicit), Some(UiAssetError::UnknownTemplate(name)) if name == "Row")
    );
    Ok(())
}

#[test]
fn project_watch_rebinds_an_imported_document_with_a_broken_previous_shader()
-> Result<(), Box<dyn Error>> {
    const OLD: &str = "previous.ui.wgsl";
    const NEW: &str = "replacement.ui.wgsl";
    const OLD_ID: &str = "0193a100-1111-7000-8000-000000000030";
    const NEW_ID: &str = "0193a100-1111-7000-8000-000000000033";
    const SHADER: &str = r#"
@vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> FretVertex {
    return fret_quad_vertex(vertex, instance, 0.0);
}
@fragment fn fs_main(input: FretVertex) -> @location(0) vec4f {
    let item = fret_instances[input.instance];
    return fret_target_color(vec4f(fret_clip_coverage(input, item.clip) * fret_material_opacity(item)));
}
"#;
    let template = |shader| {
        format!(
            r#"@fret(1)

export component Hud() {{
    frame(w: 20px, h: 20px) @material("{shader}")
}}"#
        )
    };
    let project = tempfile::tempdir()?;
    let assets = project.path().join("assets");
    fs::create_dir(&assets)?;
    write_fixture(&assets, HUD_FILE, HUD_ID, "nara.fret", template(OLD))?;
    for (file, id) in [(OLD, OLD_ID), (NEW, NEW_ID)] {
        write_fixture(&assets, file, id, "nara.fret-shader", SHADER)?;
    }

    let mut app = watch_project(project.path())?;
    let reference = AssetProductRef::primary(HUD_ID.parse()?);
    mount_ui_asset(
        app.world_mut()?,
        reference,
        "Hud",
        UiSurfaceMode::ScreenOverlay {
            target: RenderTarget::PrimaryWindow,
        },
    )?;
    let asset = bundle_id(&app, reference);
    let before = publication(&app, asset);
    let old = AssetProductRef::primary(OLD_ID.parse()?);
    let new = AssetProductRef::primary(NEW_ID.parse()?);
    assert_eq!(
        app.world()
            .resource::<AssetStates>()
            .state(asset)
            .unwrap()
            .dependencies(),
        &[old]
    );

    fs::write(assets.join(OLD), "broken shader")?;
    wait_for(&mut app, asset, "the active shader to fail", |_, state| {
        matches!(state.load_state(), LoadState::Failed { .. })
    })?;
    assert_eq!(publication(&app, asset), before);

    fs::write(assets.join(HUD_FILE), template(NEW))?;
    wait_for(&mut app, asset, "the new shader to publish", |_, state| {
        state.load_state() == &LoadState::Loaded && state.dependencies() == [new]
    })?;
    assert!(publication(&app, asset).0 > before.0);
    app.finish()?;
    Ok(())
}
