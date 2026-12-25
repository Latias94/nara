use super::*;
use anyhow::Context as _;
use dockspace::{Dockspace, LayoutDirection, LogicalRect, SolvedSplitter, SolvedTabs};
use fret_core::{
    layout::{Direction, ViewportMetrics},
    text::{ResolvedTextStyle, TextStyle},
};
use fret_dockspace::{
    DockChromeState, DockPainter, PanePlacement, StaticMetrics, TabLabelMeasurer, TabTextNodes,
    dockspace_chrome::SolvedTabStrip,
};
use fret_render::{
    Affine2d, BorderWidths, ClipShape, Color, Corners, DrawCmd, DrawList, QuadPaint, Rect, SnapMode,
};
use std::collections::HashMap;

/// Native surfaces belong to the host. Mount a separate set for the default layout,
/// borrowing the actual workspace and renderer without changing the user's dock tree.
pub(super) fn from_host(
    app: &mut EditorApp,
    gpu: &mut SharedGpuContext,
    text: &mut TextLayoutCache,
    path: &Path,
) -> anyhow::Result<()> {
    let (mut capture, mut panes) = EditorApp::build(
        crate::blueprints::load_editor_module()?,
        text,
        app.instance.clone(),
        app.gpu_errors
            .clone()
            .ok_or_else(|| anyhow::anyhow!("GPU unavailable"))?,
        None,
        app.trust_default,
        None,
    )?;
    std::mem::swap(&mut capture.workspace, &mut app.workspace);
    std::mem::swap(&mut capture.viewport, &mut app.viewport);
    let camera = capture.viewport.camera_2d;
    let result = capture
        .capture_workbench_composite_png(&mut panes, gpu, text, ASSETS, path)
        .and_then(|()| {
            capture.capture_workbench_composite_png(
                &mut panes,
                gpu,
                text,
                CONSOLE,
                &path.with_file_name("workbench_console.png"),
            )
        });
    std::mem::swap(&mut capture.viewport, &mut app.viewport);
    std::mem::swap(&mut capture.workspace, &mut app.workspace);
    app.viewport.camera_2d = camera;
    app.viewport.mark_dirty();
    result
}

pub(super) fn capture_dock(
    bottom: SurfaceId,
) -> anyhow::Result<(Dockspace, docking::DockBindings)> {
    let (layout, _, items) = docking::default_layout()?;
    let mut dock = Dockspace::from_layout(layout, docking::workspace_policy())?;
    docking::configure_layout(dock.config_mut());
    dock.activate_item(items[&bottom])?;
    Ok((dock, items))
}

pub(super) fn capture_metrics() -> anyhow::Result<StaticMetrics> {
    Ok(StaticMetrics::with_min_pane_size(
        dockspace::LogicalSize::new(96., 68.)?,
    ))
}

pub(super) fn compose(
    app: &mut EditorApp,
    panes: &mut EditorSurfaces,
    gpu: &mut SharedGpuContext,
    text: &mut TextLayoutCache,
    bottom: SurfaceId,
    size: [u32; 2],
) -> anyhow::Result<DrawList> {
    let (dock, items) = capture_dock(bottom)?;
    let mut chrome = DockChromeState::new();
    for item in [items[&CONSOLE], items[&INSPECTOR]] {
        let group = dock
            .item_location(item)
            .context("Missing capture group")?
            .node;
        chrome.set_header_actions(
            group,
            &[],
            &docking::header_actions(item == items[&INSPECTOR]),
        );
    }
    let theme = app
        .dock_chrome_theme()
        .unwrap_or_else(docking::chrome_theme);
    let mut titles = TabTextNodes::new();
    let mut decorations = HashMap::new();
    for factory in docking::builtin_factories() {
        let id = factory.reserved.unwrap();
        let key = factory.key();
        let title = factory.title.as_str();
        let item = items[&id];
        titles.set_title(item, app.pane_title(id).unwrap_or(title));
        let decoration = docking::tab_decoration(key, id == SCENE && app.scene_dirty());
        let (leading, trailing) = tab_insets(&decoration, theme);
        // Reserve the same dirty indicator slot as the live scene tab.
        let trailing = if id == SCENE { 12. } else { trailing };
        titles.set_decoration_width(item, f64::from(leading + trailing));
        decorations.insert(item, decoration);
    }
    let style = TextStyle::default();
    let resolved = || ResolvedTextStyle {
        font_size: 13.,
        ..style.resolve(Direction::Ltr, None, 16.)
    };
    let size = size.map(|v| v as f32);
    let work = docking::chrome_slots().work_rect(size);
    let solved = chrome.solve(
        &dock,
        docking::DOCK_SURFACE,
        LogicalRect::new(0., work.y.into(), work.width.into(), work.height.into())?,
        LayoutDirection::Ltr,
        &capture_metrics()?,
        &mut TabLabelMeasurer::new(text, &mut titles, resolved(), 1.),
    )?;
    let surfaces = [
        (SCENE, &mut panes.scene),
        (HIERARCHY, &mut panes.hierarchy),
        (INSPECTOR, &mut panes.inspector),
        (ASSETS, &mut panes.assets),
        (CONSOLE, &mut panes.console),
        (ANIMATION, &mut panes.animation),
    ];
    let mut lists = std::collections::HashMap::new();
    for (id, ui) in surfaces {
        if id != bottom && matches!(id, ASSETS | CONSOLE | ANIMATION) {
            continue;
        }
        let item = items[&id];
        let bounds = solved
            .panes()
            .iter()
            .find(|p| p.item == item)
            .ok_or_else(|| anyhow::anyhow!("Missing dock pane {id:?}"))?
            .layout_bounds;
        let input = SurfaceFrameInput::new(
            ui.root,
            ViewportMetrics::new([bounds.width, bounds.height]),
            1.,
            0.,
        );
        // Settle dynamic rows before sizing the external texture against the final viewport.
        app.panels.mark(id);
        app.prepare_frame(id, ui, gpu, input, text);
        // The first sync queues the visible generation. Drain every bounded batch
        // before mounting tile captions and binding the uploaded external textures.
        if id == ASSETS
            && let Some(ws) = &app.workspace
        {
            app.assets_panel
                .flush_thumbnails(&mut ui.store, ws)
                .context("Thumbnail worker stopped during capture")?;
            app.assets_panel.upload_thumbnails(gpu);
        }
        ui.step_with_app(id, input, text, app)?;
        if id == SCENE {
            if app.viewport.mode == crate::viewport::ViewportMode::TwoD && bottom == ASSETS {
                app.viewport.frame_selection(&[]);
            }
            let before = app.viewport.stats().rendered_frames;
            app.viewport.request_frames(1);
            for _ in 0..60 {
                app.prepare_frame(id, ui, gpu, input, text);
                ui.step_with_app(id, input, text, app)?;
                if app.viewport.stats().rendered_frames > before
                    || app.viewport.last_error.is_some()
                {
                    break;
                }
                gpu.device.poll(wgpu::PollType::Poll)?;
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            anyhow::ensure!(
                app.viewport.last_error.is_none() && app.viewport.stats().rendered_frames > before,
                "No fresh scene frame after layout: {:?}",
                app.viewport.last_error
            );
        } else {
            app.prepare_frame(id, ui, gpu, input, text);
            ui.step_with_app(id, input, text, app)?;
        }
        lists.insert(item, ui.draw_list());
    }
    let mut list = DrawList::new();
    list.set_font_scope(text.font_scope());
    list.push_quad(
        Rect::new(0., work.y, work.width, work.height),
        theme.canvas_backdrop.unwrap_or(theme.chrome),
        Default::default(),
        1.,
        Default::default(),
    );
    fret_dockspace::paint_surface(
        &solved,
        &mut Painter {
            list: &mut list,
            panes: lists,
            labels: TabLabelMeasurer::new(
                text,
                &mut titles,
                ResolvedTextStyle {
                    alignment: fret_core::text::Alignment::Left,
                    wrap: false,
                    text_overflow: fret_core::text::TextOverflow::Ellipsis,
                    ..resolved()
                },
                1.,
            ),
            theme,
            decorations,
            cards: HashMap::new(),
        },
    )?;
    for (id, ui, y, height) in [
        (HEADER, &mut panes.header, 0., work.y),
        (
            STATUS_BAR,
            &mut panes.status_bar,
            work.y + work.height,
            size[1] - work.y - work.height,
        ),
        (OVERLAY, &mut panes.overlay, 0., size[1]),
    ] {
        let input =
            SurfaceFrameInput::new(ui.root, ViewportMetrics::new([size[0], height]), 1., 0.);
        app.prepare_frame(id, ui, gpu, input, text);
        ui.step_with_app(id, input, text, app)?;
        let bounds = Rect::new(0., y, size[0], height);
        append_surface(&mut list, ui.draw_list(), bounds, bounds)?;
        if id == HEADER {
            app.align_menu(ui);
        }
    }
    titles.clear(text);
    Ok(list)
}

// Match fret-host's logical TabInsets for the leading SVG and 6dp dirty cue.
fn tab_insets(tab: &fret_host::DockTabDecoration, theme: DockChromeTheme) -> (f32, f32) {
    (
        if tab.icon().is_some() {
            theme.tab_icon_size + 5.
        } else {
            0.
        },
        if tab.is_dirty() { 12. } else { 0. },
    )
}

struct Painter<'a> {
    list: &'a mut DrawList,
    decorations: HashMap<dockspace::ItemId, fret_host::DockTabDecoration>,
    cards: HashMap<dockspace::ItemId, Rect>,
    panes: HashMap<dockspace::ItemId, &'a DrawList>,
    labels: TabLabelMeasurer<'a>,
    theme: DockChromeTheme,
}
fn rect(b: LogicalRect) -> Rect {
    Rect::new(
        b.x() as f32,
        b.y() as f32,
        b.width() as f32,
        b.height() as f32,
    )
}
impl Painter<'_> {
    fn card_clip(&self, bounds: Rect) -> ClipShape {
        ClipShape::host_padding_box(
            bounds,
            Corners::all(self.theme.group_corner_radius),
            BorderWidths::all(self.theme.group_border_width),
        )
    }

    fn centered_icon(&mut self, slot: Rect, icon: &fret_render::Icon, size: f32, ink: Color) {
        let size = size.min(slot.width).min(slot.height);
        let bounds = Rect::new(
            slot.x + (slot.width - size) * 0.5,
            slot.y + (slot.height - size) * 0.5,
            size,
            size,
        );
        self.list.push_icon(icon, bounds, ink);
    }

    fn fill(&mut self, b: LogicalRect, color: Color) {
        self.list
            .push_quad(rect(b), color, Default::default(), 1., Default::default());
    }
}
impl DockPainter for Painter<'_> {
    type Error = anyhow::Error;
    fn paint_tabs_chrome(
        &mut self,
        _: dockspace::SurfaceId,
        tabs: &SolvedTabs,
        strip: Option<&SolvedTabStrip>,
    ) -> anyhow::Result<()> {
        let card = rect(tabs.bounds);
        let theme = self.theme;
        let mut card_paint = QuadPaint::default();
        card_paint.corners = Corners::all(theme.group_corner_radius);
        card_paint.border_color = theme.group_border.unwrap_or(Color::TRANSPARENT);
        self.list.push_quad(
            card,
            theme.chrome,
            BorderWidths::all(theme.group_border_width),
            1.,
            card_paint,
        );
        if let Some(item) = tabs.selected.and_then(|key| key.item()) {
            self.cards.insert(item, card);
        }
        self.list.push(DrawCmd::PushClip(self.card_clip(card)));
        if let Some(strip) = strip {
            for tab in &strip.tabs {
                if tab.selected {
                    let bounds = tab.visible_bounds;
                    self.fill(bounds, self.theme.selected);
                    let height = f64::from(self.theme.active_tab_indicator_height);
                    self.fill(
                        LogicalRect::new(
                            bounds.x(),
                            bounds.y() + f64::from(theme.group_border_width),
                            bounds.width(),
                            height.min(bounds.height()),
                        )?,
                        self.theme.resolved_active_tab_indicator(),
                    );
                }
                let member = &tabs.members[tab.ordinal];
                let Some(decoration) = member.item.and_then(|item| self.decorations.get(&item))
                else {
                    continue;
                };
                let ink = if tab.selected {
                    theme.resolved_active_tab_ink()
                } else {
                    theme.resolved_inactive_tab_ink()
                };
                let b = rect(tab.text_layout_bounds());
                let (leading, trailing) = tab_insets(decoration, theme);
                self.list
                    .push(DrawCmd::PushClip(ClipShape::rect(rect(tab.visible_bounds))));
                if let Some(icon) = decoration.icon() {
                    let size = theme.tab_icon_size;
                    self.list.push_icon(
                        icon,
                        Rect::new(b.x, b.y + (b.height - size) * 0.5, size, size),
                        ink,
                    );
                }
                if decoration.is_dirty() {
                    let mut dirty_paint = QuadPaint::default();
                    dirty_paint.corners = Corners::all(3.);
                    self.list.push_quad(
                        Rect::new(b.x + b.width - 6., b.y + b.height * 0.5 - 3., 6., 6.),
                        theme.resolved_dirty_indicator(),
                        Default::default(),
                        1.,
                        dirty_paint,
                    );
                }
                let width = (b.width - leading - trailing).max(0.);
                if width > 0. {
                    let glyphs = self.labels.glyphs_with_width(member, Some(width));
                    self.list.push(DrawCmd::PushClip(ClipShape::rect(Rect::new(
                        b.x + leading,
                        b.y,
                        width,
                        b.height,
                    ))));
                    self.list.push_glyph_run_at(
                        glyphs,
                        ink,
                        (b.x + leading, b.y + (b.height - 16.).max(0.) * 0.5),
                    );
                    self.list.push(DrawCmd::PopClip);
                }
                self.list.push(DrawCmd::PopClip);
                if let Some(close) = tab.close_bounds()
                    && let Some(icon) = crate::icons::dock_icon("nara.window_close")
                {
                    self.centered_icon(rect(close), &icon, 12., ink);
                }
            }
            for action in &strip.trailing_actions {
                if let Some(icon) = docking::header_visual(action.id).icon() {
                    self.centered_icon(rect(action.bounds), icon, 16., theme.ink);
                }
            }
        }
        self.list.push(DrawCmd::PopClip);
        Ok(())
    }
    fn paint_splitter(
        &mut self,
        _: dockspace::SurfaceId,
        splitter: &SolvedSplitter,
    ) -> anyhow::Result<()> {
        self.fill(splitter.draw_bounds, self.theme.resolved_splitter());
        Ok(())
    }
    fn paint_pane(&mut self, pane: PanePlacement) -> anyhow::Result<()> {
        let source = self
            .panes
            .get(&pane.item)
            .ok_or_else(|| anyhow::anyhow!("Missing pane draw list"))?;
        let card = self
            .cards
            .get(&pane.item)
            .copied()
            .unwrap_or(pane.layout_bounds);
        self.list.push(DrawCmd::PushClip(self.card_clip(card)));
        append_surface(self.list, source, pane.clip, pane.layout_bounds)?;
        self.list.push(DrawCmd::PopClip);
        Ok(())
    }
}

fn append_surface(
    list: &mut DrawList,
    source: &DrawList,
    clip: Rect,
    bounds: Rect,
) -> anyhow::Result<()> {
    list.push(DrawCmd::PushClip(ClipShape::host_rect(clip)));
    let offset = Affine2d::translation([bounds.x, bounds.y]).matrix();
    list.append_remapped(source, Some((offset, SnapMode::Pixel)), |slot| slot)
        .map_err(|_| anyhow::anyhow!("Invalid surface draw list"))?;
    list.push(DrawCmd::PopClip);
    Ok(())
}
