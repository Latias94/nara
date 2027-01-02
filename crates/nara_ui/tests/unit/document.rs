use fret_base::{ControlEvent, ControlInput};
#[cfg(feature = "wgpu")]
use fret_core::{AtlasRegion, DirtyFlags, NodeKind, TextureResolution};
use fret_core::{ChangeSource, HapticKind, InputEvent, PointerButton, PointerId, SeatId, UiAction};
use fret_data::{BlueprintError, SurfaceEnvironment, UiValue, parse_blueprint};
#[cfg(feature = "wgpu")]
use fret_render::{DrawCmd, TextureId, UiSurface, UvRect};

use super::{frame::FIRA_SANS, *};

#[cfg(feature = "wgpu")]
use crate::test_support::package;
use crate::test_support::{CALLSIGN_FONT, SOURCE, blueprint, center, metrics};

#[test]
fn concurrent_transfers_keep_ownership_until_each_pointer_releases() -> Result<(), BlueprintError> {
    use fret_core::input::{DragKindId, DragPayload};

    let source = r#"@fret(1)

export component Hud() {
    row(gap: 16px) {
        button(key: "first", label: "First", w: 100px, h: 44px)
        button(key: "second", label: "Second", w: 100px, h: 44px)
    }
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let pointers = [PointerId::Mouse, PointerId::Touch(2)];
    let mut points = [[0.0; 2]; 2];
    for (index, (id, key)) in pointers.into_iter().zip(["first", "second"]).enumerate() {
        let node = document
            .inner
            .tree
            .find_by_key(document.root(), key)
            .unwrap();
        document
            .inner
            .tree
            .set_drag_source(node, Some(DragPayload::new(DragKindId(1), index as u64)));
        let point = center(&document, node);
        document.dispatch(InputEvent::PointerDown {
            id,
            point,
            button: PointerButton::Primary,
        });
        points[index] = [point[0] + 24.0, point[1]];
        document.dispatch(InputEvent::PointerMove {
            id,
            point: points[index],
            delta: [24.0, 0.0],
        });
    }
    for id in pointers {
        assert!(document.has_transfer(id), "{id:?} lost its transfer");
        assert!(document.captures_pointer(id));
    }
    assert_eq!(
        document.mouse_capture_button(),
        Some(PointerButton::Primary)
    );
    document.dispatch(InputEvent::PointerUp {
        id: pointers[0],
        point: points[0],
        button: PointerButton::Primary,
    });
    assert!(!document.captures_pointer(pointers[0]));
    assert!(document.captures_pointer(pointers[1]));
    document.dispatch(InputEvent::PointerUp {
        id: pointers[1],
        point: points[1],
        button: PointerButton::Primary,
    });
    assert!(!document.captures_pointer(pointers[1]));
    Ok(())
}

#[test]
fn secondary_transfer_reports_its_actual_capture_button() -> Result<(), BlueprintError> {
    use fret_core::input::{DragKindId, DragPayload};
    use fret_core::{InputDeviceId, PhysicalSequenceId, PointerSequenceKey};

    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let root = document.root();
    let node = document.inner.tree.find_by_key(root, "pulse").unwrap();
    let point = center(&document, node);
    document
        .inner
        .tree
        .set_drag_source(node, Some(DragPayload::new(DragKindId(1), 1)));
    let key = PointerSequenceKey {
        device: InputDeviceId(1),
        pointer: PointerId::Mouse,
        button: PointerButton::Secondary,
        sequence: PhysicalSequenceId(1),
    };
    let gesture = document
        .inner
        .tree
        .begin_pointer_sequence(root, SeatId::PRIMARY, key, point, 1)
        .unwrap();
    document
        .inner
        .tree
        .register_transfer_drag_candidate(gesture, node, 1, 6.0, false)
        .unwrap();
    let _ = document.inner.tree.seal_pointer_sequence(gesture);
    let _ = document
        .inner
        .tree
        .advance_pointer_sequence(key, [point[0] + 24.0, point[1]], 2);
    assert!(document.captures_pointer(PointerId::Mouse));
    assert_eq!(
        document.mouse_capture_button(),
        Some(PointerButton::Secondary)
    );
    let _ = document.inner.tree.cancel_pointer_sequence(key);
    assert!(!document.captures_pointer(PointerId::Mouse));
    Ok(())
}

#[test]
fn redundant_paint_keeps_the_draw_list_cache_key() -> Result<(), BlueprintError> {
    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let initial = document.draw_list().cache_key();
    let root = document.root();
    let panel = document.tree().children(root)[0];
    let [title, _, button] = document.tree().children(panel).try_into().unwrap();
    assert_eq!(document.tree().hit_test(root, [340.0, 200.0]), None);
    let glyph = document.draw_list().glyphs()[0];
    assert_eq!(
        document
            .inner
            .text
            .font(glyph.key.font_id)
            .unwrap()
            .face
            .data
            .data(),
        FIRA_SANS
    );

    let point = center(&document, title);
    let hover = document.dispatch(InputEvent::PointerMove {
        id: PointerId::Mouse,
        point,
        delta: [8.0, 0.0],
    });
    assert_eq!(hover.target, Some(title));
    assert!(document.tree().has_dirty_visuals());
    document.prepare(metrics(), 1.0, 0.016)?;
    assert_eq!(document.draw_list().cache_key(), initial);

    let point = center(&document, button);
    let hover = document.dispatch(InputEvent::PointerMove {
        id: PointerId::Mouse,
        point,
        delta: [0.0, 8.0],
    });
    assert_eq!(hover.target, Some(button));
    document.prepare(metrics(), 1.0, 0.016)?;
    let hovered = document.draw_list().cache_key();
    assert_ne!(hovered, initial);
    document.prepare(metrics(), 1.0, 0.016)?;
    assert_eq!(document.draw_list().cache_key(), hovered);

    assert!(
        document
            .dispatch(InputEvent::PointerDown {
                id: PointerId::Mouse,
                point,
                button: PointerButton::Primary,
            })
            .consumed
    );
    assert_eq!(
        document.mouse_capture_button(),
        Some(PointerButton::Primary)
    );
    assert!(
        document
            .dispatch(InputEvent::PointerUp {
                id: PointerId::Mouse,
                point,
                button: PointerButton::Primary,
            })
            .consumed
    );
    assert_eq!(document.mouse_capture_button(), None);
    let actions = document.drain_actions();
    assert!(
        matches!(&actions[..], [UiAction::Trigger { source, action, .. }]
        if *source == button && document.data().action_interner().resolve(*action) == Some("hud.pulse"))
    );
    let cues = document.drain_cues();
    assert!(matches!(&cues[..], [cue] if cue.source() == button
        && cue.cue().0.as_str() == "audio/click" && cue.haptic() == HapticKind::Light));
    Ok(())
}

#[test]
fn patch_rolls_back_when_retained_switch_value_rejects_the_new_layout() -> Result<(), BlueprintError>
{
    let source = r#"@fret(1)

extern readonly rows: List<Int>

export component Hud() {
    row {
        switch &power(key: "power", default_value: false) {
            frame(key: "trigger", w: 80px, h: 30px) @wire(headless::Switch::Trigger) as part trigger
        }
        button(key: "previous", label: "Previous")
    }
}"#;
    let split = r#"split_pane &divider {
        frame @wire(headless::SplitPane::First) as part first
        frame @wire(headless::SplitPane::Handle) as part handle
        frame @wire(headless::SplitPane::Second) as part second
    }
    if (&power.value == true && &divider.value == 0.5) {
        for group in [0] key group {
            for row in rows key row @bounded(max: 1) { text(f"{row}") }
        }
    }
    frame(key: "candidate")"#;
    let candidate =
        parse_blueprint(&source.replace(r#"button(key: "previous", label: "Previous")"#, split))?;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let rows = document.data_mut().path("rows");
    assert!(
        document
            .data_mut()
            .set(rows, vec![1_i64.into(), 2_i64.into()].into())
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    let root = document.root();
    let switch = document.inner.tree.find_by_key(root, "power").unwrap();
    let trigger = document.inner.tree.find_by_key(root, "trigger").unwrap();
    let previous = document.inner.tree.find_by_key(root, "previous").unwrap();
    let control = document.inner.controls.control(switch).unwrap();
    assert!(
        document
            .inner
            .controls
            .handle(
                &mut document.inner.tree,
                &mut document.inner.data,
                root,
                ControlInput::new(
                    trigger,
                    ChangeSource::Programmatic,
                    SeatId::PRIMARY,
                    ControlEvent::Commit(UiValue::Bool(true)),
                ),
            )
            .is_some()
    );
    document.publish_actions()?;
    document.set_focus(Some(previous));
    let before = document.inner.data.snapshot();
    let error = document.patch(candidate).unwrap_err();
    assert!(error.to_string().contains("@bounded maximum"), "{error}");
    assert_eq!(document.root(), root);
    assert_eq!(
        document.inner.tree.find_by_key(root, "previous"),
        Some(previous)
    );
    assert_eq!(document.inner.tree.find_by_key(root, "candidate"), None);
    assert_eq!(document.inner.tree.focused(), Some(previous));
    assert_eq!(document.inner.controls.control(switch), Some(control));
    assert_eq!(
        document
            .inner
            .controls
            .state(control)
            .unwrap()
            .accepted_value(),
        &UiValue::Bool(true)
    );
    assert_eq!(document.inner.data.snapshot(), before);
    Ok(())
}

#[test]
fn detached_mount_initializes_with_live_environment() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

export component Hud() {
    frame(w: 100vw)
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    let environment = SurfaceEnvironment::new(metrics(), 2.0, 2.0).with(|env| {
        env.hud_scale = 1.75;
        env.keyboard_inset_bottom = 24.0;
        env.pointer_coarse = true;
        env.high_contrast = true;
        env.sdr_white_scale = 0.75;
    });
    document
        .inner
        .data
        .set_surface_environment(&document.inner.tree, document.root(), environment);
    let copy = document.detached()?;
    assert_eq!(copy.live_environment(), Some(environment));
    Ok(())
}

#[test]
fn idle_frame_observes_the_published_draw_list() -> Result<(), BlueprintError> {
    use fret_core::observe::{CoreFrameStats, UiObserver};
    use std::sync::Mutex;

    #[derive(Default)]
    struct Observer(Mutex<Vec<CoreFrameStats>>);
    impl UiObserver for Observer {
        fn on_frame(&self, stats: CoreFrameStats) {
            self.0.lock().unwrap().push(stats);
        }
    }
    let observer = Arc::new(Observer::default());
    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.inner.tree.set_observer(Some(observer.clone()));
    document.prepare(metrics(), 1.0, 0.0)?;
    let revision = document.prepared_revision();
    document.prepare(metrics(), 1.0, 0.0)?;
    assert_eq!(document.prepared_revision(), revision);
    let observed = observer.0.lock().unwrap();
    let [painted, idle] = observed.as_slice() else {
        panic!("expected two observed frames")
    };
    assert!(painted.draw_commands > 0 && painted.glyphs > 0);
    assert_eq!(idle.draw_commands, painted.draw_commands);
    assert_eq!(idle.glyphs, painted.glyphs);
    assert_eq!(idle.draw_list_fingerprint, painted.draw_list_fingerprint);
    Ok(())
}

#[cfg(feature = "wgpu")]
#[test]
fn retrying_an_extraction_does_not_advance_the_clock_twice() -> Result<(), BlueprintError> {
    use nara_render_core::{RenderFrameSourceGeneration, RenderPresentationStamp};
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: std::num::NonZeroU64::new(1),
    };
    let surface = UiSurface::Offscreen {
        width: 360.0,
        height: 240.0,
        scale_factor: 1.0,
    };
    let mut document = UiDocument::new(blueprint(SOURCE)?, "Hud")?;
    document.prepare_render_frame(metrics(), surface, 0.25, stamp)?;
    document.prepare_render_frame(
        metrics(),
        surface,
        0.25,
        RenderPresentationStamp {
            submission_id: std::num::NonZeroU64::new(2),
            ..stamp
        },
    )?;
    assert_eq!(document.inner.clock.frame_epoch, 1);
    assert_eq!(document.inner.clock.monotonic_ns, 250_000_000);
    document.prepare_render_frame(
        metrics(),
        surface,
        0.25,
        RenderPresentationStamp {
            frame_index: 2,
            ..stamp
        },
    )?;
    assert_eq!(document.inner.clock.frame_epoch, 2);
    assert_eq!(document.inner.clock.monotonic_ns, 500_000_000);
    Ok(())
}

#[test]
fn registered_fallback_and_dpi_changes_refresh_existing_glyphs() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

export component Hud() {
    text("航路", font_size: 16px)
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Hud")?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let initial = document.draw_list().cache_key();

    document.register_font(Blob::new(Arc::new(CALLSIGN_FONT)));
    document.prepare(metrics(), 1.0, 0.0)?;
    let updated = document.draw_list().cache_key();
    assert_ne!(updated, initial);
    let glyphs = document.draw_list().glyphs();
    assert_eq!(glyphs.len(), 2);
    for glyph in glyphs {
        assert_ne!(glyph.key.glyph_id, 0);
        let id = glyph.key.font_id;
        assert_eq!(
            document.inner.text.font(id).unwrap().face.data.data(),
            CALLSIGN_FONT
        );
        #[cfg(feature = "wgpu")]
        assert_eq!(document.font(id).unwrap().data(), CALLSIGN_FONT);
    }
    let size = glyphs[0].key.size_px_q4;

    document.prepare(metrics(), 2.0, 0.0)?;
    assert_ne!(document.draw_list().cache_key(), updated);
    assert_eq!(document.draw_list().glyphs()[0].key.size_px_q4, 2 * size);
    Ok(())
}

#[cfg(feature = "wgpu")]
#[test]
fn atlas_sprite_binding_uses_the_page_region_and_slice_insets() -> Result<(), BlueprintError> {
    let source = r#"@fret(1)

export component Hud() {
    nine_slice(key: "atlas_panel", w: 60px, h: 40px, texture: asset("hud.atlas.json/panel"))
}"#;
    let mut document = UiDocument::new(
        package::blueprint(
            source,
            &[(
                "hud.atlas.json/panel",
                include_bytes!("../fixtures/power-cell.png"),
            )],
        )?,
        "Hud",
    )?;
    let sprite = TextureId(7);
    let page = TextureId(2);
    let uri = fret_data::asset::AssetUri::new("hud.atlas.json/panel").unwrap();
    assert!(
        document
            .data_mut()
            .set_texture_resolution(&uri, fret_core::TextureResolution::Ready(sprite),)
    );
    document.set_atlas_regions(AtlasRegions::from([(
        sprite,
        (
            page,
            AtlasRegion {
                uv: UvRect {
                    u0: 0.125,
                    v0: 0.25,
                    u1: 0.5,
                    v1: 0.75,
                },
                source_size: [24, 32],
                trim_offset: [0, 0],
                visible_size: [24, 32],
                rotated: false,
                nine_slice: Some(fret_render::NineSliceInsets {
                    left: 2.0,
                    right: 3.0,
                    top: 4.0,
                    bottom: 5.0,
                    inset_scale: 1.0,
                }),
            },
        ),
    )]));

    document.prepare(metrics(), 1.0, 0.0)?;
    assert!(
        document
            .draw_list()
            .commands()
            .iter()
            .any(|cmd| matches!(cmd,
        DrawCmd::Sprite { texture, uv, paint: Some(paint), .. }
        if *texture == page
            && [uv.u0, uv.v0, uv.u1, uv.v1] == [0.125, 0.25, 0.5, 0.75]
            && document.draw_list().texture_paint(*paint).unwrap().nine_slice.is_some_and(|slice|
                [slice.left, slice.right, slice.top, slice.bottom] == [2.0, 3.0, 4.0, 5.0])))
    );
    let node = document
        .inner
        .tree
        .find_by_key(document.root(), "atlas_panel")
        .unwrap();
    let kind = document.inner.tree.kind(node).cloned();
    assert!(document.inner.tree.atlas_region(node).is_some());
    assert_eq!(
        document
            .inner
            .tree
            .texture_resource(node)
            .unwrap()
            .resolution,
        Some(TextureResolution::Ready(page))
    );
    let key = document.draw_list().cache_key();
    let revision = document.prepared_revision();
    document.prepare(metrics(), 1.0, 0.0)?;
    assert_eq!(document.draw_list().cache_key(), key);
    assert_eq!(document.prepared_revision(), revision);
    assert_eq!(document.inner.tree.kind(node), kind.as_ref());

    let regular = TextureId(3);
    assert!(
        document
            .data_mut()
            .set_texture_resolution(&uri, TextureResolution::Ready(regular))
    );
    document.prepare(metrics(), 1.0, 0.0)?;
    assert!(document.inner.tree.atlas_region(node).is_none());
    assert_eq!(
        document
            .inner
            .tree
            .texture_resource(node)
            .unwrap()
            .resolution,
        Some(TextureResolution::Ready(regular))
    );
    Ok(())
}

#[cfg(feature = "wgpu")]
fn viewport_with_atlas_fallback() -> Result<(UiDocument, NodeId, TextureId), BlueprintError> {
    let source = r#"@fret(1)

export component Hud() {
    viewport(key: "preview", w: 60px, h: 40px, fallback_texture: asset("hud.atlas.json/panel"))
}"#;
    let mut document = UiDocument::new(
        package::blueprint(
            source,
            &[(
                "hud.atlas.json/panel",
                include_bytes!("../fixtures/power-cell.png"),
            )],
        )?,
        "Hud",
    )?;
    let node = document
        .inner
        .tree
        .find_by_key(document.root(), "preview")
        .unwrap();
    let sprite = TextureId(7);
    let page = TextureId(2);
    let uri = fret_data::asset::AssetUri::new("hud.atlas.json/panel").unwrap();
    assert!(
        document
            .data_mut()
            .set_texture_resolution(&uri, TextureResolution::Ready(sprite))
    );
    document.set_atlas_regions(AtlasRegions::from([(
        sprite,
        (
            page,
            AtlasRegion {
                uv: UvRect {
                    u0: 0.125,
                    v0: 0.25,
                    u1: 0.5,
                    v1: 0.75,
                },
                source_size: [24, 32],
                trim_offset: [0, 0],
                visible_size: [24, 32],
                rotated: false,
                nine_slice: None,
            },
        ),
    )]));
    Ok((document, node, page))
}

#[cfg(feature = "wgpu")]
#[test]
fn viewport_atlas_fallback_uses_page_texture_and_uv_without_primary_texture()
-> Result<(), BlueprintError> {
    let (mut document, node, page) = viewport_with_atlas_fallback()?;
    document.prepare(metrics(), 1.0, 0.0)?;
    assert!(matches!(
        document.inner.tree.kind(node),
        Some(NodeKind::Viewport { texture: None, .. })
    ));
    assert!(
        document
            .draw_list()
            .commands()
            .iter()
            .any(|command| matches!(command,
            DrawCmd::ExternalTexture { texture, uv, .. } if *texture == page
            && [uv.u0, uv.v0, uv.u1, uv.v1] == [0.125, 0.25, 0.5, 0.75]))
    );
    Ok(())
}

#[cfg(feature = "wgpu")]
#[test]
fn atlas_mapping_restores_node_and_resource_when_observer_panics() -> Result<(), BlueprintError> {
    use fret_core::observe::{CoreFrameStats, UiObserver};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct PanicObserver;
    impl UiObserver for PanicObserver {
        fn on_frame(&self, _: CoreFrameStats) {
            panic!("observer unwind");
        }
    }
    let (mut document, node, _) = viewport_with_atlas_fallback()?;
    document.prepare(metrics(), 1.0, 0.0)?;
    let logical = document.inner.tree.kind(node).cloned();
    let resource = document.inner.tree.texture_resource(node).copied();
    document
        .inner
        .tree
        .set_observer(Some(Arc::new(PanicObserver)));
    document.inner.tree.mark_dirty(node, DirtyFlags::PAINT);
    assert!(catch_unwind(AssertUnwindSafe(|| document.prepare(metrics(), 1.0, 0.0))).is_err());
    assert_eq!(document.inner.tree.kind(node), logical.as_ref());
    assert_eq!(
        document.inner.tree.texture_resource(node),
        resource.as_ref()
    );
    document.inner.tree.set_observer(None);
    document.prepare(metrics(), 1.0, 0.0)?;
    Ok(())
}

#[cfg(feature = "wgpu")]
#[test]
fn repeated_atlas_feedback_restores_each_viewport_once() -> Result<(), BlueprintError> {
    let (mut doc, template, _) = viewport_with_atlas_fallback()?;
    doc.prepare(metrics(), 1., 0.)?;
    let root = doc.root();
    let inner = &mut *doc.inner;
    let kind = inner.tree.kind(template).unwrap().clone();
    let texture = *inner.tree.texture_resource(template).unwrap();
    let mut nodes = Vec::new();
    for _ in 0..2048 {
        let id = inner.tree.spawn(kind.clone(), Default::default());
        inner.tree.append_child(root, id).unwrap();
        inner.tree.set_texture_resource(id, texture).unwrap();
        nodes.push(id);
    }
    let restore = atlas::ViewportAtlasRestore {
        tree: &mut inner.tree,
        scratch: &mut inner.atlas_scratch,
    };
    for _ in 0..3 {
        atlas::map_atlas_nodes(
            restore.tree,
            root,
            &inner.atlas_regions,
            &mut inner.sprite_resources,
            restore.scratch,
        );
        assert_eq!(restore.scratch.originals.len(), 2049);
    }
    drop(restore);
    for id in nodes {
        assert!(matches!(
            inner.tree.kind(id),
            Some(NodeKind::Viewport { texture: None, .. })
        ));
    }
    Ok(())
}

#[test]
fn private_editor_writeback_is_excluded_from_public_contract_and_snapshot()
-> Result<(), BlueprintError> {
    let source = r#"@fret(1)
extern password: String = "login.password"
extern name: String = "login.name"
export component Login() {
    col {
        text_input(key: "password", value <=> password, secret: true)
        text_input(key: "name", value <=> name)
    }
}"#;
    let mut document = UiDocument::new(parse_blueprint(source)?, "Login")?;
    let path = document.data().find_path("login.password").unwrap();
    assert_eq!(
        document.data().privacy(path),
        Some(fret_data::PathPrivacy::Secret)
    );
    assert!(document.data_mut().set_secret_str(path, "private fixture"));
    document.prepare(metrics(), 1., 0.)?;
    for doc in [&document, &document.detached()?] {
        let contract = doc.host_contract();
        assert!(contract.paths.contains("login.name"));
        assert!(!contract.paths.contains("login.password"));
        let path = doc.data().find_path("login.password").unwrap();
        assert!(doc.data().public_value(path).is_none());
        assert_eq!(doc.data().secret_str(path), Some("private fixture"));
    }
    Ok(())
}

#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
#[test]
fn conditional_password_paths_survive_rebinding_and_detached_snapshots()
-> Result<(), Box<dyn std::error::Error>> {
    let source = r#"@fret(1)
import { PasswordInput } from "@fret_ui/app/components/password_input.fret"
extern readonly show: Bool?
extern readonly swap: Bool?
extern first: String = "login.first"
extern second: String = "login.second"
extern name: String = "login.name"
component Nested(inout value: String) { PasswordInput(value <=> value) }
export component Login() {
    col {
        text_input(key: "name", value <=> name)
        if show == true {
            if swap == true { text_input(key: "alternate", value <=> second, secret: true) }
            else { Nested(value <=> first) }
        }
    }
}"#;
    let blueprint = crate::compile_fret_project_blueprint("login.fret", |path| {
        Ok((path == "login.fret").then(|| source.as_bytes().to_vec()))
    })?;
    let compiled = blueprint.clone().compile(fret_base::CONTROL_TAGS)?;
    for mut doc in [
        UiDocument::new(blueprint, "Login")?,
        UiDocument::from_fretb(compiled.fretb_bytes().unwrap(), "Login")?,
    ] {
        let show = doc.data_mut().path("show");
        let swap = doc.data_mut().path("swap");
        let mut protected = Vec::new();
        for (name, key, alternate) in [
            ("login.first", "password_input", false),
            ("login.second", "alternate", true),
        ] {
            let path = doc.data_mut().path(name);
            let before = doc.contract_revision();
            assert!(doc.data_mut().set(swap, UiValue::Bool(alternate)));
            assert!(doc.data_mut().set(show, UiValue::Bool(true)));
            if alternate {
                doc.publish_actions()?;
            } else {
                doc.prepare(metrics(), 1., 0.)?;
            }
            assert_ne!(before, doc.contract_revision());
            assert!(doc.data_mut().set_secret_str(path, "private-canary"));
            protected.push(name);
            for visible in [true, false, true, false] {
                doc.data_mut().try_set(show, UiValue::Bool(visible))?;
                doc.publish_actions()?;
                doc.prepare(metrics(), 1., 0.)?;
                assert_eq!(
                    doc.tree().find_unique_by_key(doc.root(), key).is_some(),
                    visible
                );
                for current in [&doc, &doc.detached()?] {
                    let contract = current.host_contract();
                    assert!(contract.paths.contains("login.name"));
                    let snapshot = current.data().snapshot();
                    let mut public = fret_data::DataStore::new();
                    public.hydrate(&snapshot);
                    assert!(!format!("{snapshot:?}").contains("private-canary"));
                    assert!(!format!("{current:?}").contains("private-canary"));
                    for &name in &protected {
                        assert!(!contract.paths.contains(name));
                        assert!(public.find_path(name).is_none());
                        let path = current.data().find_path(name).unwrap();
                        assert!(current.data().public_value(path).is_none());
                        assert_eq!(current.data().secret_str(path), Some("private-canary"));
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn present_surface_alternates_two_draw_list_ids_without_cloning_and_keeps_noop_repaint_stable()
-> Result<(), BlueprintError> {
    use std::collections::HashSet;

    let source = r#"@fret(1)
extern active: Bool = "state.active"
export component Panel() {
    col(w: 160px, h: 80px, bg: active ? #224466 : #664422) {
        text(active ? "Alpha" : "Beta", color: #ffffff)
    }
}"#;
    let mut doc = UiDocument::new(parse_blueprint(source)?, "Panel")?;
    let active = doc.data().find_path("state.active").unwrap();
    let viewport = metrics();

    assert!(doc.data_mut().set(active, UiValue::Bool(false)));
    doc.prepare(viewport, 1.0, 0.0)?;
    let mut prev_key = doc.draw_list().cache_key();
    let mut seen_keys = HashSet::from([prev_key]);
    let mut seen_ids = HashSet::from([prev_key.id()]);
    assert!(!doc.inner.scratch_synced);

    for frame in 0..20 {
        assert!(doc.data_mut().set(active, UiValue::Bool(frame % 2 == 0)));
        doc.prepare(viewport, 1.0, 0.0)?;
        let key = doc.draw_list().cache_key();
        assert_ne!(key, prev_key, "frame {frame} must advance draw list key");
        assert_ne!(
            key.id(),
            prev_key.id(),
            "frame {frame} must swap between the two reusable draw lists"
        );
        assert!(
            seen_keys.insert(key),
            "frame {frame} must produce a strictly distinct cache key"
        );
        seen_ids.insert(key.id());
        prev_key = key;
    }
    assert_eq!(
        seen_ids.len(),
        2,
        "double-buffering must ping-pong strictly between 2 DrawList IDs"
    );

    // Visually-identical repaints (such as hover invalidation with no style change) must
    // repaint without disturbing the published DrawListCacheKey.
    for _ in 0..2 {
        let rev_before = doc.prepared_revision();
        let root = doc.root();
        doc.inner
            .tree
            .mark_dirty(root, fret_core::DirtyFlags::PAINT);
        doc.prepare(viewport, 1.0, 0.0)?;
        assert!(doc.prepared_revision() > rev_before);
        assert_eq!(doc.draw_list().cache_key(), prev_key);
        assert!(doc.inner.scratch_synced);
    }
    Ok(())
}

#[test]
fn observer_idle_frame_after_visual_change_matches_published_draw_list()
-> Result<(), BlueprintError> {
    use std::sync::{Arc, Mutex};

    use fret_core::observe::{CoreFrameStats, UiObserver};

    #[derive(Default)]
    struct RecordingObserver(Mutex<Vec<CoreFrameStats>>);

    impl UiObserver for RecordingObserver {
        fn on_frame(&self, stats: CoreFrameStats) {
            self.0.lock().unwrap().push(stats);
        }
    }

    let source = r#"@fret(1)
extern active: Bool = "state.active"
export component Panel() {
    col(w: 160px, h: 80px, bg: active ? #224466 : #664422) {
        text(active ? "FrameOne" : "FrameZero", color: #ffffff)
    }
}"#;
    let mut doc = UiDocument::new(parse_blueprint(source)?, "Panel")?;
    let active = doc.data().find_path("state.active").unwrap();
    let viewport = metrics();
    let observer = Arc::new(RecordingObserver::default());
    doc.focus_tree().set_observer(Some(observer.clone()));

    // Frame 1: visual change -> repainted, swapped, scratch left unsynced.
    assert!(doc.data_mut().set(active, UiValue::Bool(true)));
    doc.prepare(viewport, 1.0, 0.0)?;
    let expected_cmds = doc.draw_list().commands().len();
    let expected_glyphs = doc.draw_list().glyphs().len();
    let expected_fp = doc.draw_list().fingerprint();
    assert!(expected_cmds > 0 && expected_glyphs > 0);
    assert!(!doc.inner.scratch_synced);

    // Frame 2: idle (!repainted) -> must lazily sync scratch so observer sees the published list.
    let rev_after_frame_1 = doc.prepared_revision();
    doc.prepare(viewport, 1.0, 0.0)?;
    assert_eq!(doc.prepared_revision(), rev_after_frame_1);
    assert!(doc.inner.scratch_synced);

    // Frame 3: second consecutive idle frame reuses the already-synced scratch list.
    doc.prepare(viewport, 1.0, 0.0)?;
    assert_eq!(doc.prepared_revision(), rev_after_frame_1);

    let frames = observer.0.lock().unwrap().clone();
    assert_eq!(frames.len(), 3);
    for (idx, stats) in frames.iter().enumerate() {
        assert_eq!(stats.draw_commands, expected_cmds, "frame {idx} commands");
        assert_eq!(stats.glyphs, expected_glyphs, "frame {idx} glyphs");
        assert_eq!(
            stats.draw_list_fingerprint, expected_fp,
            "frame {idx} fingerprint"
        );
    }

    // Attaching a fresh observer after a visual change (while scratch_synced == false)
    // must still observe the published draw list on the immediately following idle frame.
    doc.focus_tree().set_observer(None);
    assert!(doc.data_mut().set(active, UiValue::Bool(false)));
    doc.prepare(viewport, 1.0, 0.0)?;
    assert!(!doc.inner.scratch_synced);
    let late_observer = Arc::new(RecordingObserver::default());
    doc.focus_tree().set_observer(Some(late_observer.clone()));
    let rev_before_late_idle = doc.prepared_revision();
    doc.prepare(viewport, 1.0, 0.0)?;
    assert_eq!(doc.prepared_revision(), rev_before_late_idle);
    let late_frames = late_observer.0.lock().unwrap().clone();
    assert_eq!(late_frames.len(), 1);
    assert_eq!(
        late_frames[0].draw_commands,
        doc.draw_list().commands().len()
    );
    assert_eq!(late_frames[0].glyphs, doc.draw_list().glyphs().len());
    assert_eq!(
        late_frames[0].draw_list_fingerprint,
        doc.draw_list().fingerprint()
    );
    Ok(())
}
