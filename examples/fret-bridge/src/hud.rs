use std::{fs, mem, path::PathBuf, sync::Arc};

use fret_core::{
    DirtyFlags, InputEvent, NodeStyle, PointerButton, PointerEvents, PointerId, UiAction, UiTree,
    input::{InputResponse, UiCue},
    layout::{
        AvailableSpace, EdgeInsets, Edges, Length, SafeEdge, Size, ViewportMetrics, layout_tree,
    },
    paint::extract_draw_list,
    text::{Blob, GenericFamily, TextLayoutCache},
};
use fret_data::{
    DataStore, UiValue, parse_blueprint,
    patch::{MountedBlueprint, mount_blueprint, patch_blueprint},
};
use fret_render::{DrawList, UiSurface};
use fret_wgpu::atlas::FontSource;
use nara::{
    asset_watch::AssetWatcher,
    window::{WindowImeRect, WindowImeState, WindowSafeAreaInsets},
};

use crate::BridgeResult;

const EMBEDDED_HUD: &str = include_str!("../assets/hud.fret");
const CALLSIGN_FONT: &[u8] =
    include_bytes!("../../../reference-game/assets/fonts/NotoSansSC-Callsign.otf");
const CALLSIGN_PATH: &str = "hud.callsign";
const TEMPLATE: &str = "Hud";

struct LiveSource {
    path: PathBuf,
    watcher: AssetWatcher,
    last_attempt: Option<String>,
}

impl LiveSource {
    fn new(path: PathBuf) -> BridgeResult<Self> {
        let path = std::path::absolute(path)?;
        let parent = path
            .parent()
            .ok_or_else(|| format!("HUD path {} has no parent directory", path.display()))?;
        let watcher = AssetWatcher::new(parent).map_err(|error| {
            format!(
                "could not watch HUD directory {}: {error}",
                parent.display()
            )
        })?;
        Ok(Self {
            path,
            watcher,
            last_attempt: None,
        })
    }
}

pub(crate) struct Hud {
    tree: UiTree,
    store: DataStore,
    mounted: MountedBlueprint,
    text: TextLayoutCache,
    draw_list: DrawList,
    scratch_draw_list: DrawList,
    prepared_layout: Option<(ViewportMetrics, f32)>,
    source: Option<LiveSource>,
}

impl Hud {
    pub(crate) fn new(source: Option<PathBuf>) -> BridgeResult<Self> {
        let mut tree = UiTree::new();
        let mut store = DataStore::new();
        let callsign = store.path(CALLSIGN_PATH);
        store.set(callsign, UiValue::Str("".into()));
        let mounted = mount_blueprint(
            &mut tree,
            &mut store,
            parse_blueprint(EMBEDDED_HUD)?,
            TEMPLATE,
            None,
        )?;
        tree.set_style(
            mounted.root(),
            NodeStyle {
                pointer_events: PointerEvents::BoxNone,
                padding: EdgeInsets {
                    left: Some(Length::SafeInset(SafeEdge::Left, 0.0)),
                    top: Length::SafeInset(SafeEdge::Top, 0.0),
                    right: Some(Length::SafeInset(SafeEdge::Right, 0.0)),
                    bottom: Length::SafeInset(SafeEdge::Bottom, 0.0),
                    ..EdgeInsets::ZERO
                },
                ..NodeStyle::default()
            },
        )?;

        let mut text = TextLayoutCache::new();
        let fonts = text.font_collection_mut();
        let families: Vec<_> = [ttf_noto_sans::REGULAR, CALLSIGN_FONT]
            .into_iter()
            .flat_map(|data| fonts.register_fonts(Blob::new(Arc::new(data)), None))
            .map(|(id, _)| id)
            .collect();
        fonts.set_generic_families(GenericFamily::SansSerif, families.into_iter());

        let mut hud = Self {
            tree,
            store,
            mounted,
            text,
            draw_list: DrawList::new(),
            scratch_draw_list: DrawList::new(),
            prepared_layout: None,
            source: source.map(LiveSource::new).transpose()?,
        };
        hud.reload_source(true);
        Ok(hud)
    }

    pub(crate) fn prepare(
        &mut self,
        surface: UiSurface,
        safe_area: Option<WindowSafeAreaInsets>,
    ) -> BridgeResult<()> {
        self.reload_source(false);
        self.mounted.flush(&mut self.tree, &mut self.store)?;
        for node in self.mounted.take_delta().removed {
            self.text.remove(node);
        }

        let scale = surface.scale_factor();
        let viewport = ViewportMetrics {
            safe_area: logical_safe_area(safe_area.unwrap_or_default(), scale),
            ..ViewportMetrics::new(surface.logical_size())
        };
        if self
            .prepared_layout
            .is_some_and(|(_, previous_scale)| previous_scale != scale)
        {
            let mut nodes = vec![self.mounted.root()];
            while let Some(node) = nodes.pop() {
                if self
                    .tree
                    .kind(node)
                    .is_some_and(|kind| kind.text_content().is_some())
                {
                    self.tree.mark_dirty(node, DirtyFlags::LAYOUT);
                }
                nodes.extend_from_slice(self.tree.children(node));
            }
        }
        let metrics = (viewport, scale);
        if self.prepared_layout != Some(metrics) || self.tree.has_dirty_visuals() {
            layout_tree(
                &mut self.tree,
                viewport,
                |node, kind, style, known, available| {
                    let Some(content) = kind.text_content() else {
                        return Size::ZERO;
                    };
                    let width = known
                        .width
                        .map_or(available.width, AvailableSpace::Definite);
                    let (width, height) = self
                        .text
                        .measure_intrinsic(node, content, style, width, scale);
                    Size { width, height }
                },
            );
            extract_draw_list(
                &self.tree,
                self.mounted.root(),
                &mut self.text,
                scale,
                &mut self.scratch_draw_list,
            );
            // Fret also invalidates paint for interactions without an authored visual change.
            if self.draw_list.commands() != self.scratch_draw_list.commands()
                || self.draw_list.glyphs() != self.scratch_draw_list.glyphs()
            {
                mem::swap(&mut self.draw_list, &mut self.scratch_draw_list);
            }
            self.prepared_layout = Some(metrics);
        }
        self.tree.clear_dirty();
        Ok(())
    }

    pub(crate) fn draw_list(&self) -> &DrawList {
        &self.draw_list
    }

    pub(crate) fn font(&self, id: u32) -> Option<FontSource<'_>> {
        let font = self.text.font(id)?;
        Some(FontSource {
            data: font.face.data.data(),
            index: font.face.index,
            normalized_coords: &font.normalized_coords,
            embolden: font.synthesis.embolden(),
            skew_degrees: font.synthesis.skew(),
        })
    }

    /// Returns the candidate area in logical pixels after preparing the frame.
    pub(crate) fn ime_state(&self) -> WindowImeState {
        let Some(query) = self.tree.ime_query() else {
            return WindowImeState::default();
        };
        let rect = query.cursor_area;
        let candidate_rect = [rect.x, rect.y, rect.width, rect.height]
            .into_iter()
            .all(f32::is_finite)
            .then(|| WindowImeRect::new([rect.x, rect.y], [rect.width, rect.height]));
        WindowImeState {
            enabled: true,
            candidate_rect,
        }
    }

    pub(crate) fn dispatch(&mut self, event: InputEvent) -> InputResponse {
        self.tree.dispatch_input(self.mounted.root(), event)
    }

    pub(crate) fn mouse_capture_button(&self) -> Option<PointerButton> {
        mouse_capture_button(&self.tree)
    }

    pub(crate) fn drain_actions(&mut self) -> Vec<(UiAction, Option<String>)> {
        self.store
            .drain_actions(&mut self.tree)
            .into_iter()
            .map(|event| {
                let name = match &event {
                    UiAction::Trigger { action, .. } => self
                        .store
                        .action_interner()
                        .resolve(*action)
                        .map(str::to_owned),
                    UiAction::SetPath { path, value, .. }
                        if self.store.resolve_path(*path) == Some(CALLSIGN_PATH) =>
                    {
                        self.store.set(*path, value.clone());
                        None
                    }
                    _ => None,
                };
                let status = match name.as_deref() {
                    Some("hud.pulse") => Some("Pulse sent"),
                    Some("hud.reset") => Some("Ready"),
                    _ => None,
                };
                if let Some(status) = status
                    && let Some(path) = self.store.find_path("hud.status")
                {
                    self.store.set(path, UiValue::Str(status.into()));
                }
                (event, name)
            })
            .collect()
    }

    pub(crate) fn drain_cues(&mut self) -> Vec<UiCue> {
        self.tree.drain_cues()
    }

    fn reload_source(&mut self, startup: bool) {
        let Some(source) = &mut self.source else {
            return;
        };
        let result = (|| {
            if !startup && !source.watcher.take_changed()? {
                return Ok(());
            }
            let contents = fs::read_to_string(&source.path)?;
            if source.last_attempt.as_deref() == Some(contents.as_str()) {
                return Ok(());
            }
            let result = patch_source(
                &mut self.tree,
                &mut self.store,
                &mut self.mounted,
                &contents,
            );
            source.last_attempt = Some(contents);
            result
        })();
        if let Err(error) = result {
            eprintln!("HUD reload failed for {}: {error}", source.path.display());
        }
    }
}

pub(crate) fn mouse_capture_button(tree: &UiTree) -> Option<PointerButton> {
    let mouse = PointerId::Mouse;
    if tree
        .drag_session()
        .is_some_and(|drag| drag.pointer() == mouse)
    {
        Some(PointerButton::Primary)
    } else {
        tree.pointer_capture(mouse).map(|capture| capture.button)
    }
}

pub(crate) fn logical_safe_area(insets: WindowSafeAreaInsets, scale: f32) -> Edges<f32> {
    Edges {
        left: insets.left / scale,
        top: insets.top / scale,
        right: insets.right / scale,
        bottom: insets.bottom / scale,
    }
}

fn patch_source(
    tree: &mut UiTree,
    store: &mut DataStore,
    mounted: &mut MountedBlueprint,
    source: &str,
) -> BridgeResult<()> {
    patch_blueprint(tree, store, mounted, parse_blueprint(source)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        thread,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use super::*;
    use fret_core::{
        PointerButton, PointerId,
        input::{HapticKind, KeyCode, KeyStroke, Modifiers},
    };
    use fret_render::DrawCmd;

    const SURFACE: UiSurface = UiSurface::ScreenOverlay {
        width: 480.0,
        height: 320.0,
        scale_factor: 1.0,
    };

    fn patch(hud: &mut Hud, source: &str) -> BridgeResult<()> {
        patch_source(&mut hud.tree, &mut hud.store, &mut hud.mounted, source)
    }

    fn click(hud: &mut Hud, [x, y]: [f32; 2]) -> InputResponse {
        let down = hud.dispatch(InputEvent::PointerDown {
            id: PointerId::Mouse,
            x,
            y,
            button: PointerButton::Primary,
        });
        assert!(down.consumed);
        let up = hud.dispatch(InputEvent::PointerUp {
            id: PointerId::Mouse,
            x,
            y,
            button: PointerButton::Primary,
        });
        assert!(up.consumed);
        up
    }

    #[test]
    fn hover_reuses_the_draw_list_until_the_paint_changes() -> BridgeResult<()> {
        let mut hud = Hud::new(None)?;
        hud.prepare(SURFACE, None)?;
        let initial = hud.draw_list().cache_key();

        for (y, key, repaint) in [(42.0, "title", false), (100.0, "pulse", true)] {
            let hover = hud.dispatch(InputEvent::PointerMove {
                id: PointerId::Mouse,
                x: 72.0,
                y,
                delta: [0.0, 1.0],
            });
            assert_eq!(hover.target.and_then(|node| hud.tree.key(node)), Some(key));
            hud.prepare(SURFACE, None)?;
            assert_eq!(hud.draw_list().cache_key() != initial, repaint);
        }
        Ok(())
    }

    #[test]
    fn changed_blueprint_repaints_and_retains_focus_and_scroll() -> BridgeResult<()> {
        let mut hud = Hud::new(None)?;
        hud.prepare(SURFACE, None)?;
        let tab = hud.dispatch(InputEvent::KeyDown {
            stroke: KeyStroke {
                key: KeyCode::Tab,
                modifiers: Modifiers::default(),
            },
            repeat: false,
        });
        assert!(tab.consumed);
        let focused = tab.target.expect("Tab should focus Pulse");
        assert_eq!(hud.tree.key(focused), Some("pulse"));

        let wheel = hud.dispatch(InputEvent::Wheel {
            id: PointerId::Mouse,
            x: 72.0,
            y: 160.0,
            delta: [0.0, 24.0],
        });
        assert!(wheel.consumed);
        let guide = wheel.target.expect("wheel should hit the guide");
        assert_eq!(hud.tree.key(guide), Some("guide"));
        let scroll = hud.tree.scroll_offset(guide);
        assert!(scroll[1] > 0.0);
        hud.prepare(SURFACE, None)?;
        let draw_key = hud.draw_list().cache_key();
        let before = hud.draw_list().fingerprint();

        let changed = EMBEDDED_HUD.replace("Beacon controls", "Flight controls");
        patch(&mut hud, &changed)?;
        hud.prepare(SURFACE, None)?;
        assert_eq!(hud.tree.focused(), Some(focused));
        assert_eq!(hud.tree.scroll_offset(guide), scroll);
        assert_ne!(hud.draw_list().fingerprint(), before);
        let changed_key = hud.draw_list().cache_key();
        assert_ne!(changed_key, draw_key);

        patch(&mut hud, &format!("// Comment-only change\n{changed}"))?;
        hud.prepare(SURFACE, None)?;
        assert_eq!(hud.draw_list().cache_key(), changed_key);
        hud.prepare(SURFACE, None)?;
        assert_eq!(hud.draw_list().cache_key(), changed_key);
        Ok(())
    }

    #[test]
    fn invalid_blueprint_keeps_last_draw_list_and_action() -> BridgeResult<()> {
        let mut hud = Hud::new(None)?;
        let changed = EMBEDDED_HUD.replace("hud.pulse", "hud.transmit");
        patch(&mut hud, &changed)?;
        hud.prepare(SURFACE, None)?;
        let draw_key = hud.draw_list().cache_key();
        let fingerprint = hud.draw_list().fingerprint();
        let glyphs = hud.draw_list().glyphs();
        assert!(!glyphs.is_empty());
        assert!(
            glyphs
                .iter()
                .all(|glyph| hud.font(glyph.key.font_id).is_some())
        );

        for invalid in ["template Hud {", "template Wrong { box; }"] {
            assert!(patch(&mut hud, invalid).is_err());
            hud.prepare(SURFACE, None)?;
            assert_eq!(hud.draw_list().cache_key(), draw_key);
            assert_eq!(hud.draw_list().fingerprint(), fingerprint);
        }

        click(&mut hud, [72.0, 100.0]);
        let actions = hud.drain_actions();
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].1.as_deref(), Some("hud.transmit"));
        let cues = hud.drain_cues();
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].cue.0.as_str(), "audio/click.wav");
        assert_eq!(cues[0].haptic, HapticKind::Light);
        Ok(())
    }

    #[test]
    fn watched_file_recovers_after_a_broken_edit() -> BridgeResult<()> {
        struct FixtureDirectory(PathBuf);

        impl Drop for FixtureDirectory {
            fn drop(&mut self) {
                let _ = fs::remove_file(self.0.join("hud.fret"));
                let _ = fs::remove_dir(&self.0);
            }
        }

        fn wait_for_edit(hud: &mut Hud, expected: &str) -> BridgeResult<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                hud.prepare(SURFACE, None)?;
                let attempted = hud
                    .source
                    .as_ref()
                    .and_then(|source| source.last_attempt.as_deref());
                if attempted == Some(expected) {
                    return Ok(());
                }
                assert!(
                    Instant::now() < deadline,
                    "the watcher missed the HUD file edit"
                );
                thread::sleep(Duration::from_millis(10));
            }
        }

        const INITIAL: &str = r##"template Hud { box id=panel width=64 height=24 bg="#334455"; }"##;
        const BROKEN: &str = "template Hud {";
        const UPDATED: &str = r##"template Hud { box id=panel width=96 height=32 bg="#445566"; }"##;
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let directory =
            std::env::temp_dir().join(format!("nara-fret-hud-{}-{stamp}", std::process::id()));
        fs::create_dir(&directory)?;
        let directory = FixtureDirectory(directory);
        let path = directory.0.join("hud.fret");
        fs::write(&path, INITIAL)?;
        let mut hud = Hud::new(Some(path.clone()))?;
        hud.prepare(SURFACE, None)?;
        assert!(
            matches!(hud.draw_list().commands(), [DrawCmd::SdfQuad { bounds, .. }] if bounds.width == 64.0)
        );
        let draw_key = hud.draw_list().cache_key();
        let fingerprint = hud.draw_list().fingerprint();

        fs::write(&path, BROKEN)?;
        wait_for_edit(&mut hud, BROKEN)?;
        assert_eq!(hud.draw_list().cache_key(), draw_key);
        assert_eq!(hud.draw_list().fingerprint(), fingerprint);

        fs::write(&path, UPDATED)?;
        wait_for_edit(&mut hud, UPDATED)?;
        assert_ne!(hud.draw_list().cache_key(), draw_key);
        assert!(
            matches!(hud.draw_list().commands(), [DrawCmd::SdfQuad { bounds, .. }] if bounds.width == 96.0)
        );
        Ok(())
    }

    #[test]
    fn safe_area_updates_root_padding_hits_and_ime_at_the_same_scale() -> BridgeResult<()> {
        let surface = UiSurface::ScreenOverlay {
            width: 480.0,
            height: 320.0,
            scale_factor: 2.0,
        };
        let mut hud = Hud::new(None)?;
        hud.prepare(surface, None)?;
        let field = click(&mut hud, [72.0, 240.0]).target.unwrap();
        assert_eq!(hud.tree.key(field), Some("callsign"));
        hud.prepare(surface, None)?;
        let initial_bounds = hud.tree.visual_bounds(field).unwrap();
        let initial_caret = hud.ime_state().candidate_rect.unwrap();

        let insets = WindowSafeAreaInsets::new(40.0, 72.0, 28.0, 18.0).unwrap();
        hud.prepare(surface, Some(insets))?;
        let [_, _, padding, content] = hud.tree.box_model(hud.mounted.root()).unwrap();
        let actual = [
            content.x - padding.x,
            content.y - padding.y,
            padding.x + padding.width - content.x - content.width,
            padding.y + padding.height - content.y - content.height,
        ];
        for (actual, expected) in actual.into_iter().zip([20.0, 36.0, 14.0, 9.0]) {
            assert!(
                (actual - expected).abs() < 0.01,
                "inset {actual} != {expected}"
            );
        }
        let caret = hud.ime_state().candidate_rect.unwrap();
        for ((before, after), inset) in initial_caret
            .position
            .into_iter()
            .zip(caret.position)
            .zip([20.0, 36.0])
        {
            assert!((after - before - inset).abs() < 0.01);
        }
        assert_eq!(click(&mut hud, [92.0, 276.0]).target, Some(field));
        assert!(!hud.tree.visual_bounds(field).unwrap().contains(72.0, 240.0));

        hud.prepare(surface, None)?;
        assert_eq!(hud.tree.visual_bounds(field), Some(initial_bounds));
        Ok(())
    }

    #[test]
    fn ime_candidate_rect_covers_cjk_preedit() -> BridgeResult<()> {
        let surface = UiSurface::ScreenOverlay {
            width: 480.0,
            height: 320.0,
            scale_factor: 2.0,
        };
        let mut hud = Hud::new(None)?;
        hud.prepare(surface, None)?;
        assert_eq!(hud.ime_state(), WindowImeState::default());
        let field = click(&mut hud, [72.0, 240.0])
            .target
            .expect("click should hit the callsign field");
        assert_eq!(hud.tree.key(field), Some("callsign"));
        let bounds = hud.tree.visual_bounds(field).expect("laid out callsign");

        let mut areas = Vec::new();
        for (text, caret, marked) in [("中", 1, 1), ("中继", 1, 2), ("中继", 2, 2)] {
            let preedit = hud.dispatch(InputEvent::ImePreedit {
                text: text.into(),
                selection_utf16: Some(caret..caret),
            });
            assert!(preedit.consumed);
            hud.prepare(surface, None)?;
            assert_eq!(hud.tree.selected_range_utf16(field), Some(caret..caret));
            assert_eq!(hud.tree.marked_range_utf16(field), Some(0..marked));
            let ime = hud.ime_state();
            assert!(ime.enabled);
            let rect = ime
                .candidate_rect
                .expect("preedit should have a candidate area");
            let [x, y] = rect.position;
            let [width, height] = rect.size;
            assert!(bounds.contains(x, y));
            assert!(bounds.contains(x + width, y + height));
            assert!(
                rect.size
                    .into_iter()
                    .all(|size| size.is_finite() && size > 0.0)
            );
            areas.push(rect);
        }
        assert_eq!(areas[1].position, areas[0].position);
        assert!(areas[1].size[0] > areas[0].size[0]);
        assert_eq!(areas[2], areas[1]);
        assert!(hud.draw_list().glyphs().iter().any(|glyph| {
            glyph.key.glyph_id != 0
                && hud
                    .font(glyph.key.font_id)
                    .is_some_and(|font| font.data == CALLSIGN_FONT)
        }));

        assert!(hud.dispatch(InputEvent::TextCommit("航路".into())).consumed);
        let actions = hud.drain_actions();
        assert!(matches!(
            actions.as_slice(),
            [(UiAction::SetPath { value: UiValue::Str(value), .. }, None)] if value.as_ref() == "航路"
        ));
        hud.prepare(surface, None)?;
        assert_eq!(hud.tree.text_for_range(field, 0..2), Some("航路"));
        assert_eq!(hud.tree.marked_range_utf16(field), None);
        let caret = hud.ime_state().candidate_rect.expect("post-commit caret");
        assert!(caret.size[0] > 0.0 && caret.size[0] < areas[1].size[0]);
        assert!(bounds.contains(caret.position[0], caret.position[1]));

        let outside = hud.dispatch(InputEvent::PointerDown {
            id: PointerId::Mouse,
            x: 400.0,
            y: 100.0,
            button: PointerButton::Primary,
        });
        assert!(!outside.consumed);
        hud.prepare(surface, None)?;
        assert_eq!(hud.ime_state(), WindowImeState::default());
        Ok(())
    }
}
