use super::*;
use dockspace::{DockPolicy, Dockspace, LayoutDirection, LogicalRect, SolvedSplitter, SolvedTabs};
use fret_core::{
    layout::{Direction, ViewportMetrics},
    text::{ResolvedTextStyle, TextStyle},
};
use fret_dockspace::{
    DockChromeState, DockPainter, PanePlacement, StaticMetrics, TabLabelMeasurer, TabTextNodes,
    dockspace_chrome::SolvedTabStrip,
};
use fret_host::session::DockChromeTheme;
use fret_render::{Affine2d, ClipShape, Color, DrawCmd, DrawList, Rect, SnapMode};

/// Native surfaces belong to the host. Mount a separate set for the default layout,
/// borrowing the actual workspace and renderer without changing the user's dock tree.
pub(super) fn from_host(
    app: &mut EditorApp,
    gpu: &mut SharedGpuContext,
    text: &mut TextLayoutCache,
    path: &Path,
) -> anyhow::Result<()> {
    let (mut capture, mut panes) = EditorApp::build(
        crate::blueprints::compile_editor_blueprint()?,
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

pub(super) fn compose(
    app: &mut EditorApp,
    panes: &mut EditorSurfaces,
    gpu: &mut SharedGpuContext,
    text: &mut TextLayoutCache,
    bottom: SurfaceId,
    size: [u32; 2],
) -> anyhow::Result<DrawList> {
    let (layout, _, items) = docking::default_layout()?;
    let mut dock = Dockspace::from_layout(layout, DockPolicy::default())?;
    dock.config_mut().tabs_chrome.header_height = docking::chrome_metrics().header_height;
    dock.activate_item(items.item_for(bottom).unwrap())?;
    let mut titles = TabTextNodes::new();
    for (id, _, title) in docking::ALL_PANES {
        titles.set_title(
            items.item_for(id).unwrap(),
            app.pane_title(id).unwrap_or(title),
        );
    }
    let style = TextStyle::default();
    let resolved = || ResolvedTextStyle {
        font_size: 13.,
        ..style.resolve(Direction::Ltr, None, 16.)
    };
    let size = size.map(|v| v as f32);
    let work = docking::chrome_slots().work_rect(size);
    let solved = DockChromeState::new().solve(
        &dock,
        docking::DOCK_SURFACE,
        LogicalRect::new(0., work.y.into(), work.width.into(), work.height.into())?,
        LayoutDirection::Ltr,
        &StaticMetrics::default(),
        &mut TabLabelMeasurer::new(text, &mut titles, resolved(), 1.),
    )?;
    let surfaces = [
        (SCENE, &mut panes.scene),
        (HIERARCHY, &mut panes.hierarchy),
        (INSPECTOR, &mut panes.inspector),
        (ASSETS, &mut panes.assets),
        (CONSOLE, &mut panes.console),
    ];
    let mut lists = std::collections::HashMap::new();
    for (id, ui) in surfaces {
        if id != bottom && matches!(id, ASSETS | CONSOLE) {
            continue;
        }
        let item = items.item_for(id).unwrap();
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
        app.dirty_panes |= pane_bit(id);
        app.prepare_frame(id, ui, gpu, input, text);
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
    fret_dockspace::paint_surface(
        &solved,
        &mut Painter {
            list: &mut list,
            panes: lists,
            labels: TabLabelMeasurer::new(text, &mut titles, resolved(), 1.),
            theme: docking::chrome_theme(),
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
    ] {
        let input =
            SurfaceFrameInput::new(ui.root, ViewportMetrics::new([size[0], height]), 1., 0.);
        app.prepare_frame(id, ui, gpu, input, text);
        ui.step_with_app(id, input, text, app)?;
        let bounds = Rect::new(0., y, size[0], height);
        append_surface(&mut list, ui.draw_list(), bounds, bounds)?;
    }
    titles.clear(text);
    Ok(list)
}

struct Painter<'a> {
    list: &'a mut DrawList,
    panes: std::collections::HashMap<dockspace::ItemId, &'a DrawList>,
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
        self.fill(tabs.bounds, self.theme.chrome);
        if let Some(strip) = strip {
            for tab in &strip.tabs {
                if tab.selected {
                    let bounds = tab.visible_bounds;
                    self.fill(bounds, self.theme.selected);
                    let height = f64::from(self.theme.active_tab_indicator_height);
                    self.fill(
                        LogicalRect::new(
                            bounds.x(),
                            bounds.y(),
                            bounds.width(),
                            height.min(bounds.height()),
                        )?,
                        self.theme.resolved_active_tab_indicator(),
                    );
                }
                if let Some(member) = tabs.members.iter().find(|m| m.key == tab.key) {
                    let b = rect(tab.text_layout_bounds);
                    let glyphs = self.labels.glyphs_with_width(member, Some(b.width));
                    self.list
                        .push(DrawCmd::PushClip(ClipShape::rect(rect(tab.text_bounds))));
                    self.list.push_glyph_run_at(
                        glyphs,
                        if tab.selected {
                            self.theme.resolved_active_tab_ink()
                        } else {
                            self.theme.resolved_inactive_tab_ink()
                        },
                        (b.x, b.y + (b.height - 16.).max(0.) * 0.5),
                    );
                    self.list.push(DrawCmd::PopClip);
                }
            }
        }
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
        append_surface(self.list, source, pane.clip, pane.layout_bounds)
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
