//! Read-only inspection of retained Fret surfaces and revision-checked input.
//! All geometry is in logical pixels. Node identities are local to each surface.

use std::{collections::HashMap, iter::successors};

use fret_core::{NodeId, NodeKind, UiTree};
use fret_devtools::{LayoutBlame, LayoutIssue};
use fret_render::Rect;
use nara_dev_protocol::ui_inspect::{
    UiClippedTextIssue, UiInspectReport, UiLayoutBlame, UiNodeSnapshot, UiObserveSummary,
    UiOverlapIssue, UiSurfaceSummary,
};

use crate::{Ui, UiId, UiSurfaceMode, surface::Surface};

const ISSUE_LIMIT: usize = 128;

mod input;
pub use input::{dispatch_synthetic_click, dispatch_synthetic_key, ui_hit_test};

/// Visits one mounted surface in pre-order. Diagnostics cover the returned prefix.
pub fn inspect_surface(ui: &Ui, id: UiId, max_nodes: usize) -> Option<UiInspectReport> {
    let mut sweep = Sweep::report(max_nodes);
    sweep.visit(id, ui.surfaces.borrow().get(&id)?);
    Some(sweep.finish())
}

/// Shares a single node budget across surfaces in ascending identity order.
pub fn inspect_all_surfaces(ui: &Ui, max_nodes: usize) -> UiInspectReport {
    let mut sweep = Sweep::report(max_nodes);
    for (&id, surface) in ui.surfaces.borrow().iter() {
        if !surface.is_internal_world_hud() {
            sweep.visit(id, surface);
        }
    }
    sweep.finish()
}

/// Counts all diagnostics without materializing snapshots, action names or issue lists.
pub fn observe_ui_summary(ui: &Ui) -> UiObserveSummary {
    let mut sweep = Sweep {
        limit: usize::MAX,
        ..Default::default()
    };
    for (&id, surface) in ui.surfaces.borrow().iter() {
        if !surface.is_internal_world_hud() {
            sweep.visit(id, surface);
        }
    }
    sweep.summary
}

#[derive(Default)]
struct Sweep {
    summary: UiObserveSummary,
    details: Option<UiInspectReport>,
    limit: usize,
}

impl Sweep {
    fn report(limit: usize) -> Self {
        Self {
            limit,
            details: Some(UiInspectReport::default()),
            ..Default::default()
        }
    }

    fn finish(self) -> UiInspectReport {
        let mut report = self.details.unwrap_or_default();
        report.surfaces = self.summary.surfaces;
        report.total_nodes = self.summary.total_nodes;
        report.total_overlaps = self.summary.overlap_count;
        report.total_clipped_text = self.summary.clipped_text_count;
        report.total_layout_blames = self.summary.layout_blame_count;
        report.truncated = report.nodes.len() < report.total_nodes
            || report.overlaps.len() < report.total_overlaps
            || report.clipped_text.len() < report.total_clipped_text
            || report.layout_blames.len() < report.total_layout_blames;
        report
    }

    fn visit(&mut self, id: UiId, surface: &Surface) {
        let document = &surface.document;
        let tree = document.tree();
        let root = document.root();
        let ui_id = id.raw();
        let [logical_width, logical_height] = document.logical_extent();
        let viewport = Rect::new(0., 0., logical_width, logical_height);
        let start = self.summary.total_nodes;
        let mut pending = vec![(root, 0u16, None, true)];
        let mut siblings = HashMap::<NodeId, Vec<(NodeId, Rect)>>::new();
        let mut text_cache = None;
        while let Some((node, depth, mut clip, mut painted)) = pending.pop() {
            self.summary.total_nodes += 1;
            let children = tree.children(node);
            if self.summary.total_nodes > self.limit {
                pending.extend(children.iter().rev().map(|&child| (child, 0, None, false)));
                continue;
            }
            if tree.layers().is_layer_root(node) {
                clip = None;
                painted = true;
            }
            painted &= tree.is_painted(node) && tree.style(node).is_some_and(|s| s.opacity > 0.);
            if !children.is_empty() {
                let child_clip = descendant_clip(tree, node, clip, viewport);
                pending.extend(
                    children
                        .iter()
                        .rev()
                        .map(|&child| (child, depth.saturating_add(1), child_clip, painted)),
                );
            }
            let bounds = tree.visual_bounds(node).unwrap_or_default();
            let rect = xywh(bounds);
            let visible_rect = bounds.intersection(clip.unwrap_or(viewport));
            let visible = painted && visible_rect.is_some();
            let interactive = input::interactive(tree, root, node);
            let parent = tree.parent(node);
            let node_id = tree.semantics_id(node);
            let text = tree.text_content(node).map(|content| content.as_str());
            let clipped_by_ancestor = self.inspect_layout(ui_id, tree, node, rect);
            let (clipped_text, overflow_px) =
                if let Some(value) = text.filter(|s| visible && !s.is_empty()) {
                    let cache = text_cache.get_or_insert_with(|| document.inspection_text_cache());
                    self.inspect_text(ui_id, tree, node, value, cache, clipped_by_ancestor)
                } else {
                    (false, [0.; 2])
                };
            if painted
                && (interactive
                    || text.is_some()
                    || (children.is_empty() && !matches!(tree.kind(node), Some(NodeKind::Box))))
                && let (Some(parent), Some(area)) = (parent, visible_rect)
            {
                let peers = siblings.entry(parent).or_default();
                self.inspect_overlaps(ui_id, tree, node, area, peers);
                peers.push((node, area));
            }
            if let Some(report) = &mut self.details {
                report.nodes.push(UiNodeSnapshot {
                    node_id,
                    parent_id: parent.map(|id| tree.semantics_id(id)),
                    kind: kind(tree.kind(node)).into(),
                    key: tree.key(node).map(str::to_owned),
                    text: text.map(str::to_owned),
                    rect,
                    clip_rect: clip.map(xywh),
                    visible,
                    interactive,
                    clipped_text,
                    overflow_px,
                    depth,
                });
            }
        }
        let (presented_frame, stale_geometry) = surface.inspection_geometry();
        self.summary.surface_count += 1;
        self.summary.stale_surface_count += usize::from(stale_geometry);
        self.summary.surfaces.push(UiSurfaceSummary {
            ui_id,
            mode: match surface.mode {
                UiSurfaceMode::ScreenOverlay { .. } => "screen_overlay",
                UiSurfaceMode::Offscreen(_) => "offscreen",
                UiSurfaceMode::WorldSpace3d { .. } => "world_space_3d",
            }
            .into(),
            logical_width,
            logical_height,
            scale_factor: document.scale_factor(),
            node_count: self.summary.total_nodes - start,
            layout_revision: document.layout_revision(),
            prepared_revision: document.prepared_revision(),
            presented_frame,
            stale_geometry,
        });
    }

    fn inspect_layout(&mut self, ui_id: u64, tree: &UiTree, node: NodeId, rect: [f32; 4]) -> bool {
        let mut clipped_by_ancestor = false;
        if let Some(blame) = LayoutBlame::inspect(tree, node) {
            self.summary.layout_blame_count += blame.issues().len();
            for &issue in blame.issues() {
                clipped_by_ancestor |= matches!(issue, LayoutIssue::Clipped { .. })
                    || matches!(issue, LayoutIssue::ClipPath { by } if by != node);
                if let Some(report) = &mut self.details
                    && report.layout_blames.len() < ISSUE_LIMIT
                {
                    report.layout_blames.push(UiLayoutBlame {
                        ui_id,
                        node_id: tree.semantics_id(node),
                        key: tree.key(node).map(str::to_owned),
                        rect,
                        reason: issue.explanation().into(),
                        ancestor_chain: successors(tree.parent(node), |&id| tree.parent(id))
                            .map(|id| tree.semantics_id(id))
                            .collect(),
                    });
                }
            }
        }
        clipped_by_ancestor
    }

    fn inspect_text(
        &mut self,
        ui_id: u64,
        tree: &UiTree,
        node: NodeId,
        value: &str,
        cache: &mut fret_core::text::TextLayoutCache,
        clipped_by_ancestor: bool,
    ) -> (bool, [f32; 2]) {
        let content = tree
            .content_bounds(node)
            .or_else(|| tree.bounds(node))
            .unwrap_or_default();
        let box_size = [content.width, content.height];
        let metrics = cache.full_text_metrics(tree, node);
        let content_size = metrics.as_ref().map_or([0.; 2], |m| m.size());
        let overflow_px = std::array::from_fn(|i| (content_size[i] - box_size[i]).max(0.));
        let clipped_text = clipped_by_ancestor
            || overflow_px.iter().any(|&v| v > 0.001)
            || metrics.is_some_and(|m| m.max_lines().is_some_and(|limit| m.lines() > limit));
        if clipped_text {
            self.summary.clipped_text_count += 1;
            if let Some(report) = &mut self.details
                && report.clipped_text.len() < ISSUE_LIMIT
            {
                report.clipped_text.push(UiClippedTextIssue {
                    ui_id,
                    node_id: tree.semantics_id(node),
                    key: tree.key(node).map(str::to_owned),
                    text_preview: value.chars().take(96).collect(),
                    content_size,
                    box_size,
                    clipped_by_ancestor,
                });
            }
        }
        (clipped_text, overflow_px)
    }

    fn inspect_overlaps(
        &mut self,
        ui_id: u64,
        tree: &UiTree,
        node: NodeId,
        area: Rect,
        peers: &[(NodeId, Rect)],
    ) {
        for &(other, previous) in peers {
            let Some(intersection) = previous.intersection(area) else {
                continue;
            };
            let area_px2 = intersection.width * intersection.height;
            if area_px2 > 0.5 {
                self.summary.overlap_count += 1;
                if let Some(report) = &mut self.details
                    && report.overlaps.len() < ISSUE_LIMIT
                {
                    report.overlaps.push(UiOverlapIssue {
                        ui_id,
                        first_node: tree.semantics_id(other),
                        second_node: tree.semantics_id(node),
                        first_key: tree.key(other).map(str::to_owned),
                        second_key: tree.key(node).map(str::to_owned),
                        intersection_rect: xywh(intersection),
                        area_px2,
                    });
                }
            }
        }
    }
}

fn xywh(rect: Rect) -> [f32; 4] {
    [rect.x, rect.y, rect.width, rect.height]
}

fn descendant_clip(
    tree: &UiTree,
    node: NodeId,
    inherited: Option<Rect>,
    viewport: Rect,
) -> Option<Rect> {
    let [x, y] = tree.clip_axes(node);
    if !x && !y {
        return inherited;
    }
    let parent = inherited.unwrap_or(viewport);
    let mut clip = tree
        .scroll_viewport_rect(node)
        .and_then(|local| tree.visual_rect(node, local))
        .or_else(|| tree.box_model(node).map(|model| model.padding()))?;
    if !x {
        clip.x = parent.x;
        clip.width = parent.width;
    }
    if !y {
        clip.y = parent.y;
        clip.height = parent.height;
    }
    Some(parent.intersection(clip).unwrap_or_default())
}

fn kind(kind: Option<&NodeKind>) -> &'static str {
    match kind {
        Some(NodeKind::Box) => "box",
        Some(NodeKind::Text(_)) => "text",
        Some(NodeKind::RichText(_)) => "rich_text",
        Some(NodeKind::Sprite { .. }) => "sprite",
        Some(NodeKind::Icon(_)) => "icon",
        Some(NodeKind::Viewport { .. }) => "viewport",
        Some(NodeKind::RenderSlot { .. }) => "render_slot",
        Some(NodeKind::Custom { .. }) => "custom",
        None => "unknown",
    }
}
