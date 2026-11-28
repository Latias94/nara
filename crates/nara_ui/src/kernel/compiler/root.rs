use std::{collections::BTreeSet, sync::Arc};

use taffy::{
    AlignItems, Dimension, Display, FlexDirection, FlexWrap, JustifyContent, LengthPercentage,
    LengthPercentageAuto, Overflow, Point as TaffyPoint, Position, Rect as TaffyRect,
    Size as TaffySize, Style as TaffyStyle,
};

use crate::kernel::{
    UiAlign, UiColor, UiDimension, UiEnvironment, UiFlexDirection, UiFlexWrap, UiFocusFact,
    UiHitRegion, UiJustify, UiKey, UiLimits, UiNode, UiOverflow, UiPaintPrimitive, UiPoint,
    UiPositionMode, UiRect, UiResolvedBorder, UiResolvedBrush, UiRoot, UiRootDiagnostic, UiRootKey,
    UiScrollFact, UiSemanticNode, UiSemanticRole, UiTextOverflow, UiTheme,
};

use super::{
    UiCompileWorkStats,
    cache::{RootLayoutFact, RootVisual},
    order::{RootOrder, RootOrdered},
    text::{TextCompileError, TextCompileSession},
};
use crate::kernel::mesh::MeshCounts;
use crate::kernel::tree::UiNodeText;
use crate::text::{TextEngine, TextLayoutError, TextRect};

const IME_UNDERLINE_HEIGHT: f32 = 2.0;

#[derive(Clone, Debug)]
pub(super) struct CompiledRoot {
    pub(super) visual: Arc<RootVisual>,
    pub(super) hits: Vec<RootOrdered<UiHitRegion>>,
    pub(super) focus: Vec<RootOrdered<UiFocusFact>>,
    pub(super) semantics: Vec<RootOrdered<UiSemanticNode>>,
}

#[derive(Debug)]
pub(super) enum RootCompileError {
    Local(UiRootDiagnostic),
    TextWorkLimitExceeded { actual: usize, maximum: usize },
    ShapedGlyphLimitExceeded { actual: usize, maximum: usize },
    LogicalPaintLimitExceeded { actual: usize, maximum: usize },
    LayoutWorkLimitExceeded { actual: usize, maximum: usize },
    MeshCountOverflow,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct RootBudget {
    used_shaped_glyphs: usize,
    max_shaped_glyphs: usize,
    used_paint: usize,
    max_paint: usize,
}

impl RootBudget {
    pub(super) const fn new(
        used_shaped_glyphs: usize,
        max_shaped_glyphs: usize,
        used_paint: usize,
        max_paint: usize,
    ) -> Self {
        Self {
            used_shaped_glyphs,
            max_shaped_glyphs,
            used_paint,
            max_paint,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compile_root(
    text_engine: &mut TextEngine,
    work_stats: &mut UiCompileWorkStats,
    root: &UiRoot,
    environment: UiEnvironment,
    theme: UiTheme,
    limits: UiLimits,
    text_session: &mut TextCompileSession,
    layout_work: &mut super::LayoutWorkBudget,
    budget: RootBudget,
) -> Result<CompiledRoot, RootCompileError> {
    let flat = flatten_root(root, limits).map_err(RootCompileError::Local)?;
    // Admit complete prepared sources even when fixed sizes avoid measurement or the final
    // geometry is fully clipped. Immutable source reuse pays once across the whole candidate.
    for node in &flat {
        if let Some(UiNodeText::Prepared(text)) = &node.node.text {
            text_session
                .admit_prepared(text_engine, &text.snapshot, environment.scale_factor())
                .map_err(text_compile_error)?;
        }
    }
    let layouts = super::layout::compute_layout(
        &flat,
        text_engine,
        work_stats,
        environment,
        text_session,
        layout_work,
    )?;
    let scale_factor = environment.scale_factor();
    let content_transform = environment.content_transform();
    let surface_bounds = content_transform.authored_bounds();
    let surface_pixel_bounds = environment.physical_clip_rect(None);
    let snap_clipped =
        |rect| content_transform.clipped_authored_rect_to_physical(rect, environment.snap_policy());

    let mut layout_entries = Vec::with_capacity(flat.len());
    let mut paint_entries = Vec::new();
    let mut hit_entries = Vec::new();
    let mut focus_entries = Vec::new();
    let mut semantic_entries = Vec::new();
    let mut shaped_glyphs = 0usize;
    let mut mesh_counts = MeshCounts::default();
    let mut geometry: Vec<NodeGeometry> = Vec::with_capacity(flat.len());
    let mut semantic_ancestors = vec![None; flat.len()];

    for (index, node) in flat.iter().enumerate() {
        let semantic_parent = node.parent.and_then(|parent| semantic_ancestors[parent]);
        semantic_ancestors[index] = semantic_parent;
        let layout = &layouts[index];
        let parent = node.parent.map(|parent| &geometry[parent]);
        let parent_origin = parent.map_or(UiPoint::default(), |parent| parent.child_origin);
        let origin = UiPoint::new(
            parent_origin.x() + layout.location.x,
            parent_origin.y() + layout.location.y,
        );
        let rect = UiRect::from_origin_size(
            origin.x(),
            origin.y(),
            layout.size.width,
            layout.size.height,
        )
        .ok_or_else(|| {
            RootCompileError::Local(UiRootDiagnostic::LayoutRejected {
                message: "Taffy produced non-finite or negative geometry".to_owned(),
            })
        })?;
        let inherited_clip = parent.map_or(ClipState::Unclipped, |parent| parent.child_clip);
        let parent_style_visible = parent.is_none_or(|parent| parent.style_visible);
        let style_visible = parent_style_visible && node.node.style.visible;
        let clipped = inherited_clip.intersect(rect);
        let node_visible =
            style_visible && !rect.size().is_empty() && !matches!(clipped, ClipState::Empty);
        let surface_rect = rect.intersect(surface_bounds);
        let physical_rect = surface_rect.and_then(snap_clipped);
        let visible_bounds = if node_visible {
            clipped.rect().and_then(|clipped_rect| {
                let visible_rect = if clipped_rect == rect {
                    surface_rect?
                } else {
                    clipped_rect.intersect(surface_bounds)?
                };
                let physical_clip = if let Some(clip) = inherited_clip.rect() {
                    environment.physical_clip_rect(Some(clip))?
                } else {
                    surface_pixel_bounds?
                };
                let visible_physical_rect = physical_rect?.intersect(physical_clip)?;
                Some((visible_rect, visible_physical_rect))
            })
        } else {
            None
        };
        let physical_rect = physical_rect.unwrap_or_default();
        let inside_scroll = parent.is_some_and(|parent| parent.inside_scroll);
        let scroll_options = node.node.scroll;
        let (offset, max_offset) = scroll_options.map_or(([0.0; 2], [0.0; 2]), |options| {
            options.resolve_offsets([layout.scroll_width(), layout.scroll_height()])
        });
        let scroll = scroll_options
            .zip(visible_bounds)
            .map(|(options, (viewport, _))| UiScrollFact {
                viewport,
                full_viewport: rect,
                offset,
                max_offset,
                show_scrollbar: options.show_scrollbar(),
            });
        let clips_children =
            scroll_options.is_some() || node.node.style.overflow == UiOverflow::Clip;
        geometry.push(NodeGeometry {
            rect,
            child_origin: UiPoint::new(origin.x() - offset[0], origin.y() - offset[1]),
            child_clip: if clips_children {
                clipped
            } else {
                inherited_clip
            },
            style_visible,
            clips_children,
            inside_scroll: inside_scroll || scroll_options.is_some(),
            scroll,
        });

        let order = root_order(node, 0);
        layout_entries.push(RootOrdered::new(
            order.clone(),
            RootLayoutFact {
                key: node.key.clone(),
                root_key: root.key.clone(),
                structural_index: node.structural_index,
                local_z: node.node.style.z_index,
                rect,
                physical_rect,
                clip_rect: inherited_clip.rect(),
                visible: node_visible,
                visible_on_surface: visible_bounds.is_some(),
                interaction: node.node.interaction,
                scroll,
            },
        ));

        if style_visible && !rect.size().is_empty() && node.node.interaction.focusable {
            let scroll_parent = if inside_scroll {
                focus_scroll_parent(&flat, &geometry, node.parent, rect).cloned()
            } else {
                None
            };
            if visible_bounds.is_some() || scroll_parent.is_some() {
                focus_entries.push(RootOrdered::new(
                    root_order(node, u8::MAX),
                    UiFocusFact {
                        key: node.key.clone().expect("required focus key is validated"),
                        rect,
                        visible_rect: visible_bounds.map_or(UiRect::default(), |(rect, _)| rect),
                        enabled: node.node.interaction.enabled,
                        scroll_parent,
                    },
                ));
            }
        }

        let content_rect = (node.node.text.is_some() || node.node.mesh.is_some())
            .then(|| {
                UiRect::from_origin_size(
                    parent_origin.x() + layout.content_box_x(),
                    parent_origin.y() + layout.content_box_y(),
                    layout.content_box_width().max(0.0),
                    layout.content_box_height().max(0.0),
                )
                .ok_or_else(|| {
                    RootCompileError::Local(UiRootDiagnostic::LayoutRejected {
                        message: "Taffy produced invalid content geometry".to_owned(),
                    })
                })
            })
            .transpose()?;
        let text_geometry = node.node.text.as_ref().zip(content_rect).map(
            |(text, content_rect)| {
                let text_clip = if matches!(text, UiNodeText::Prepared(_))
                    || matches!(text, UiNodeText::Plain(text) if text.overflow == UiTextOverflow::Clip)
                {
                    inherited_clip.intersect(content_rect)
                } else {
                    inherited_clip
                };
                (content_rect, text_clip)
            },
        );
        // A hidden or empty draw still admits every raster under the receiving policy. Use its
        // resolved origin so subpixel extents agree with an otherwise identical visible draw.
        let prepared_layout =
            if let (Some(UiNodeText::Prepared(text)), Some((content_rect, text_clip))) =
                (&node.node.text, text_geometry)
            {
                let clip = (node_visible && !matches!(text_clip, ClipState::Empty))
                    .then(|| {
                        text_clip
                            .rect()
                            .unwrap_or(content_rect)
                            .intersect(surface_bounds)
                    })
                    .flatten();
                let clip = clip.map_or(TextRect::default(), |clip| TextRect {
                    x0: clip.origin().x(),
                    y0: clip.origin().y(),
                    x1: clip.max().x(),
                    y1: clip.max().y(),
                });
                let physical_origin = content_transform.physical_content_origin();
                Some(
                    text_engine
                        .prepare_window_at(
                            &text.snapshot,
                            clip,
                            scale_factor,
                            [
                                content_rect.origin().x() + text.draw_offset.x(),
                                content_rect.origin().y() + text.draw_offset.y(),
                            ],
                            [physical_origin.x(), physical_origin.y()],
                        )
                        .map_err(|error| text_compile_error(TextCompileError::Window(error)))?,
                )
            } else {
                None
            };
        if !node_visible {
            continue;
        }
        if visible_bounds.is_some()
            && let Some(visual) = &node.node.visual
        {
            let brush = visual
                .background
                .as_ref()
                .map(|background| background.resolve(theme));
            let border = visual.border.as_ref().map(|border| {
                let UiResolvedBrush::Solid(color) = border.brush().resolve(theme) else {
                    unreachable!("image brushes are not admitted for borders")
                };
                UiResolvedBorder::new(border.width(), color)
            });
            if brush.is_some() || border.is_some() {
                // Keep the original shape and image mapping when the scissor cuts through it.
                let paint_bounds = environment.snap_unclipped(rect).unwrap_or(physical_rect);
                paint_entries.push(RootOrdered::new(
                    order.clone(),
                    UiPaintPrimitive::Rect {
                        key: node.key.clone(),
                        rect,
                        physical_rect: paint_bounds,
                        clip_rect: inherited_clip.rect(),
                        brush,
                        border,
                        radii: visual.radii,
                    },
                ));
                ensure_paint_capacity(budget.used_paint, paint_entries.len(), budget.max_paint)?;
            }
        }
        if let Some(scroll) = scroll {
            for bar in [scroll.horizontal(), scroll.vertical()]
                .into_iter()
                .flatten()
            {
                let palette = theme.palette();
                for (fragment, rect, color) in [
                    (0, bar.track(), palette.panel),
                    (1, bar.thumb(), palette.secondary_text),
                ] {
                    if let Some(primitive) =
                        clipped_solid_rect(node, environment, rect, scroll.viewport(), color)
                    {
                        paint_entries.push(RootOrdered::new(
                            root_order(node, fragment).after_descendants(),
                            primitive,
                        ));
                        ensure_paint_capacity(
                            budget.used_paint,
                            paint_entries.len(),
                            budget.max_paint,
                        )?;
                    }
                }
            }
        }
        if let (Some(mesh), Some(content_rect)) = (&node.node.mesh, content_rect) {
            let mesh_clip = inherited_clip.intersect(content_rect);
            if !content_rect.size().is_empty() && !matches!(mesh_clip, ClipState::Empty) {
                mesh_counts = mesh_counts
                    .checked_add(MeshCounts::of(mesh))
                    .ok_or(RootCompileError::MeshCountOverflow)?;
                paint_entries.push(RootOrdered::new(
                    root_order(node, 1),
                    UiPaintPrimitive::Mesh {
                        key: node.key.clone(),
                        rect: content_rect,
                        physical_rect: environment.snap(content_rect),
                        clip_rect: mesh_clip.rect(),
                        mesh: mesh.clone(),
                    },
                ));
                ensure_paint_capacity(budget.used_paint, paint_entries.len(), budget.max_paint)?;
            }
        }
        if let (Some(text), Some((content_rect, text_clip))) = (&node.node.text, text_geometry) {
            if !content_rect.size().is_empty() && !matches!(text_clip, ClipState::Empty) {
                let draw_rect = match text {
                    UiNodeText::Plain(_) => content_rect,
                    UiNodeText::Prepared(text) => UiRect::from_origin_size(
                        content_rect.origin().x() + text.draw_offset.x(),
                        content_rect.origin().y() + text.draw_offset.y(),
                        content_rect.size().width(),
                        content_rect.size().height(),
                    )
                    .ok_or_else(|| {
                        RootCompileError::Local(UiRootDiagnostic::LayoutRejected {
                            message: "Prepared text draw origin exceeds finite logical geometry"
                                .into(),
                        })
                    })?,
                };
                let text_layout = match text {
                    UiNodeText::Plain(text) => {
                        let wrap_width = (text.overflow == UiTextOverflow::Wrap)
                            .then_some(content_rect.size().width())
                            .filter(|width| *width > 0.0);
                        let request = text
                            .request(wrap_width, scale_factor)
                            .map_err(|error| text_compile_error(TextCompileError::Layout(error)))?;
                        text_session
                            .layout(text_engine, request)
                            .map_err(text_compile_error)?
                    }
                    UiNodeText::Prepared(_) => {
                        prepared_layout.expect("prepared text was admitted before visibility")
                    }
                };
                let candidate_glyphs = budget
                    .used_shaped_glyphs
                    .saturating_add(shaped_glyphs)
                    .saturating_add(text_layout.glyphs().len());
                if candidate_glyphs > budget.max_shaped_glyphs {
                    return Err(RootCompileError::ShapedGlyphLimitExceeded {
                        actual: candidate_glyphs,
                        maximum: budget.max_shaped_glyphs,
                    });
                }
                shaped_glyphs = shaped_glyphs.saturating_add(text_layout.glyphs().len());
                paint_entries.push(RootOrdered::new(
                    root_order(node, 3),
                    UiPaintPrimitive::Text {
                        key: node.key.clone(),
                        rect: draw_rect,
                        physical_rect: environment.snap(draw_rect),
                        clip_rect: text_clip.rect(),
                        color: match text.brush().resolve(theme) {
                            UiResolvedBrush::Solid(color) => color,
                            UiResolvedBrush::Image { .. } => {
                                return Err(RootCompileError::Local(
                                    UiRootDiagnostic::InvalidStyle {
                                        message: "text brushes cannot reference images".to_owned(),
                                    },
                                ));
                            }
                        },
                        layout: text_layout,
                    },
                ));
                ensure_paint_capacity(budget.used_paint, paint_entries.len(), budget.max_paint)?;
                if let UiNodeText::Prepared(text) = text
                    && let Some(editing) = &text.editing
                    && let Some(clip) = text_clip.rect()
                {
                    let palette = theme.palette();
                    let [r, g, b, a] = palette.accent.components();
                    let selection = UiColor::rgba(r, g, b, a * 0.35);
                    let underlines = editing.composition.iter().map(|rect| TextRect {
                        y0: (rect.y1 - IME_UNDERLINE_HEIGHT).max(rect.y0),
                        ..*rect
                    });
                    let segments = editing
                        .selection
                        .iter()
                        .map(|rect| (2, *rect, selection))
                        .chain(
                            underlines
                                .chain(editing.caret)
                                .map(|rect| (4, rect, palette.focus)),
                        );
                    for (fragment, segment, color) in segments {
                        if let Some(rect) = UiRect::from_origin_size(
                            draw_rect.origin().x() + segment.x0,
                            draw_rect.origin().y() + segment.y0,
                            segment.x1 - segment.x0,
                            segment.y1 - segment.y0,
                        ) && let Some(primitive) =
                            clipped_solid_rect(node, environment, rect, clip, color)
                        {
                            paint_entries
                                .push(RootOrdered::new(root_order(node, fragment), primitive));
                            ensure_paint_capacity(
                                budget.used_paint,
                                paint_entries.len(),
                                budget.max_paint,
                            )?;
                        }
                    }
                }
            }
        }
        let Some((visible_rect, visible_physical_rect)) = visible_bounds else {
            continue;
        };
        if node.node.interaction.hit_testable {
            let minimum = content_transform.physical_to_authored_unclipped(UiPoint::new(
                visible_physical_rect.min_x() as f32,
                visible_physical_rect.min_y() as f32,
            ));
            let maximum = content_transform.physical_to_authored_unclipped(UiPoint::new(
                visible_physical_rect.max_x() as f32,
                visible_physical_rect.max_y() as f32,
            ));
            hit_entries.push(RootOrdered::new(
                root_order(node, u8::MAX),
                UiHitRegion {
                    key: node
                        .key
                        .clone()
                        .expect("required interaction key is validated"),
                    rect,
                    clip_rect: inherited_clip.rect(),
                    minimum,
                    maximum,
                    enabled: node.node.interaction.enabled,
                },
            ));
        }
        if let Some(semantics) = &node.node.semantics {
            let key = node
                .key
                .as_ref()
                .expect("required semantic key is validated");
            semantic_ancestors[index] = Some(key);
            semantic_entries.push(RootOrdered::new(
                root_order(node, u8::MAX),
                UiSemanticNode {
                    key: key.clone(),
                    parent: semantic_parent.cloned(),
                    role: semantics.role,
                    name: semantics.name.clone(),
                    value: semantics.value.clone(),
                    enabled: semantic_enabled(node.node),
                    selected: semantics.selected,
                    expanded: semantics.expanded,
                    actions: semantics.actions.clone(),
                    rect,
                    clip_rect: inherited_clip.rect(),
                    visible_rect,
                    visible_physical_rect,
                },
            ));
        } else if let (Some(text), Some(key)) = (&node.node.text, &node.key) {
            semantic_ancestors[index] = Some(key);
            semantic_entries.push(RootOrdered::new(
                root_order(node, u8::MAX),
                UiSemanticNode {
                    key: key.clone(),
                    parent: semantic_parent.cloned(),
                    role: UiSemanticRole::Text,
                    name: text.semantic_text().to_owned(),
                    value: None,
                    enabled: true,
                    selected: None,
                    expanded: None,
                    actions: Vec::new(),
                    rect,
                    clip_rect: inherited_clip.rect(),
                    visible_rect,
                    visible_physical_rect,
                },
            ));
        }
    }

    Ok(CompiledRoot {
        visual: Arc::new(RootVisual {
            layouts: layout_entries,
            paint: paint_entries,
            shaped_glyphs,
            mesh_counts,
        }),
        hits: hit_entries,
        focus: focus_entries,
        semantics: semantic_entries,
    })
}

#[derive(Clone, Copy)]
struct NodeGeometry {
    rect: UiRect,
    child_origin: UiPoint,
    child_clip: ClipState,
    style_visible: bool,
    clips_children: bool,
    inside_scroll: bool,
    scroll: Option<UiScrollFact>,
}

fn focus_scroll_parent<'a>(
    flat: &'a [FlatNode<'_>],
    geometry: &[NodeGeometry],
    mut parent: Option<usize>,
    mut reveal_rect: UiRect,
) -> Option<&'a UiKey> {
    while let Some(index) = parent {
        let ancestor = &geometry[index];
        if ancestor
            .scroll
            .is_some_and(|scroll| scroll.max_offset() != [0.0; 2] && scroll.can_reveal(reveal_rect))
        {
            return flat[index].key.as_ref();
        }
        if ancestor.clips_children {
            // An outer scroll moves this clip and its contents together.
            reveal_rect = reveal_rect.intersect(ancestor.rect)?;
        }
        parent = flat[index].parent;
    }
    None
}

fn clipped_solid_rect(
    node: &FlatNode<'_>,
    environment: UiEnvironment,
    rect: UiRect,
    clip: UiRect,
    color: UiColor,
) -> Option<UiPaintPrimitive> {
    let physical_rect = environment.physical_rect(rect)?;
    physical_rect.intersect(environment.physical_clip_rect(Some(clip))?)?;
    Some(UiPaintPrimitive::Rect {
        key: node.key.clone(),
        rect,
        physical_rect,
        clip_rect: Some(clip),
        brush: Some(UiResolvedBrush::Solid(color)),
        border: None,
        radii: Default::default(),
    })
}

fn ensure_paint_capacity(
    used_paint: usize,
    root_paint: usize,
    maximum: usize,
) -> Result<(), RootCompileError> {
    let actual = used_paint.saturating_add(root_paint);
    if actual > maximum {
        return Err(RootCompileError::LogicalPaintLimitExceeded { actual, maximum });
    }
    Ok(())
}

fn text_error(error: TextLayoutError) -> RootCompileError {
    match error {
        TextLayoutError::GlyphLimitExceeded { actual, maximum } => {
            RootCompileError::ShapedGlyphLimitExceeded { actual, maximum }
        }
        error => RootCompileError::Local(UiRootDiagnostic::TextRejected {
            message: error.to_string(),
        }),
    }
}

pub(super) fn text_compile_error(error: TextCompileError) -> RootCompileError {
    match error {
        TextCompileError::SourceBytesLimitExceeded { actual, maximum } => {
            RootCompileError::TextWorkLimitExceeded { actual, maximum }
        }
        TextCompileError::ShapedGlyphLimitExceeded { actual, maximum } => {
            RootCompileError::ShapedGlyphLimitExceeded { actual, maximum }
        }
        TextCompileError::Layout(error) => text_error(error),
        TextCompileError::Window(error) => {
            RootCompileError::Local(UiRootDiagnostic::TextRejected {
                message: error.to_string(),
            })
        }
    }
}

fn flatten_root<'a>(
    root: &'a UiRoot,
    limits: UiLimits,
) -> Result<Vec<FlatNode<'a>>, UiRootDiagnostic> {
    let root_key =
        UiKey::root(root.key.clone()).map_err(|error| UiRootDiagnostic::KeyRejected {
            message: error.to_string(),
        })?;
    let mut nodes = Vec::new();
    let mut keys = BTreeSet::new();
    visit_node(
        &root.node,
        &root.key,
        Some(root_key),
        None,
        1,
        Vec::new(),
        &mut nodes,
        &mut keys,
        limits,
    )?;
    Ok(nodes)
}

#[allow(clippy::too_many_arguments)]
fn visit_node<'a>(
    node: &'a UiNode,
    root_key: &UiRootKey,
    forced_key: Option<UiKey>,
    parent: Option<usize>,
    depth: usize,
    stacking_ancestors: Vec<(i32, usize)>,
    nodes: &mut Vec<FlatNode<'a>>,
    keys: &mut BTreeSet<UiKey>,
    limits: UiLimits,
) -> Result<usize, UiRootDiagnostic> {
    if depth > limits.max_depth {
        return Err(UiRootDiagnostic::DepthLimitExceeded {
            maximum: limits.max_depth,
        });
    }
    node.style
        .validate()
        .map_err(|error| UiRootDiagnostic::InvalidStyle {
            message: error.to_string(),
        })?;
    if let Some(visual) = &node.visual {
        visual
            .validate()
            .map_err(|error| UiRootDiagnostic::InvalidStyle {
                message: error.to_string(),
            })?;
    }
    if let Some(text) = &node.text {
        text.validate()
            .map_err(|error| UiRootDiagnostic::InvalidStyle {
                message: error.to_string(),
            })?;
    }
    let key = match forced_key {
        Some(key) => Some(key),
        None => node
            .key
            .as_ref()
            .map(|local| UiKey::scoped(root_key.clone(), local.clone()))
            .transpose()
            .map_err(|error| UiRootDiagnostic::KeyRejected {
                message: error.to_string(),
            })?,
    };
    if key
        .as_ref()
        .is_some_and(|key| key.encoded_len() > limits.max_key_bytes)
    {
        return Err(UiRootDiagnostic::KeyRejected {
            message: format!("key exceeds {} encoded bytes", limits.max_key_bytes),
        });
    }
    if node.requires_key() && key.is_none() {
        return Err(UiRootDiagnostic::MissingRequiredKey {
            structural_index: nodes.len(),
        });
    }
    if let Some(key) = &key
        && !keys.insert(key.clone())
    {
        return Err(UiRootDiagnostic::DuplicateNodeKey { key: key.clone() });
    }

    let index = nodes.len();
    let mut child_stacking = stacking_ancestors.clone();
    if node.style.stacking_context || node.scroll.is_some() {
        child_stacking.push((node.style.z_index, index));
    }
    nodes.push(FlatNode {
        node,
        parent,
        children: Vec::new(),
        key,
        structural_index: index,
        stacking_ancestors,
    });
    for child in &node.children {
        let child_index = visit_node(
            child,
            root_key,
            None,
            Some(index),
            depth + 1,
            child_stacking.clone(),
            nodes,
            keys,
            limits,
        )?;
        nodes[index].children.push(child_index);
    }
    Ok(index)
}

fn root_order(node: &FlatNode<'_>, fragment_index: u8) -> RootOrder {
    let mut stacking_path = node.stacking_ancestors.clone();
    stacking_path.push((node.node.style.z_index, node.structural_index));
    RootOrder::new(stacking_path, fragment_index)
}

pub(super) fn taffy_style(node: &UiNode, is_root: bool, environment: UiEnvironment) -> TaffyStyle {
    let style = node.style;
    let width = if is_root && style.width == UiDimension::Auto {
        Dimension::length(environment.logical_size().width())
    } else {
        dimension(style.width)
    };
    let height = if is_root && style.height == UiDimension::Auto {
        Dimension::length(environment.logical_size().height())
    } else {
        dimension(style.height)
    };
    let overflow = if node.scroll.is_some() {
        Overflow::Hidden
    } else {
        match style.overflow {
            UiOverflow::Visible => Overflow::Visible,
            UiOverflow::Clip => Overflow::Clip,
        }
    };
    TaffyStyle {
        display: if style.visible {
            Display::Flex
        } else {
            Display::None
        },
        position: match style.position_mode {
            UiPositionMode::Flow => Position::Relative,
            UiPositionMode::Absolute => Position::Absolute,
        },
        inset: TaffyRect {
            left: inset(style.left),
            right: inset(style.right),
            top: inset(style.top),
            bottom: inset(style.bottom),
        },
        size: TaffySize { width, height },
        min_size: TaffySize {
            width: dimension(style.min_width),
            height: dimension(style.min_height),
        },
        max_size: TaffySize {
            width: dimension(style.max_width),
            height: dimension(style.max_height),
        },
        padding: TaffyRect {
            left: LengthPercentage::length(style.padding.left()),
            right: LengthPercentage::length(style.padding.right()),
            top: LengthPercentage::length(style.padding.top()),
            bottom: LengthPercentage::length(style.padding.bottom()),
        },
        margin: TaffyRect {
            left: LengthPercentageAuto::length(style.margin.left()),
            right: LengthPercentageAuto::length(style.margin.right()),
            top: LengthPercentageAuto::length(style.margin.top()),
            bottom: LengthPercentageAuto::length(style.margin.bottom()),
        },
        gap: TaffySize {
            width: LengthPercentage::length(style.gap),
            height: LengthPercentage::length(style.gap),
        },
        align_items: Some(align(style.align_items)),
        align_self: style.align_self.map(align),
        justify_content: Some(match style.justify_content {
            UiJustify::Start => JustifyContent::Start,
            UiJustify::Center => JustifyContent::Center,
            UiJustify::End => JustifyContent::End,
            UiJustify::SpaceBetween => JustifyContent::SpaceBetween,
        }),
        flex_direction: match style.flex_direction {
            UiFlexDirection::Row => FlexDirection::Row,
            UiFlexDirection::Column => FlexDirection::Column,
        },
        flex_wrap: match style.flex_wrap {
            UiFlexWrap::NoWrap => FlexWrap::NoWrap,
            UiFlexWrap::Wrap => FlexWrap::Wrap,
        },
        flex_grow: style.flex_grow,
        flex_shrink: style.flex_shrink,
        overflow: TaffyPoint {
            x: overflow,
            y: overflow,
        },
        ..Default::default()
    }
}

fn align(value: UiAlign) -> AlignItems {
    match value {
        UiAlign::Start => AlignItems::Start,
        UiAlign::Center => AlignItems::Center,
        UiAlign::End => AlignItems::End,
        UiAlign::Stretch => AlignItems::Stretch,
    }
}

fn dimension(value: UiDimension) -> Dimension {
    match value {
        UiDimension::Auto => Dimension::auto(),
        UiDimension::Px(value) => Dimension::length(value),
        UiDimension::Percent(value) => Dimension::percent(value),
    }
}

fn inset(value: UiDimension) -> LengthPercentageAuto {
    match value {
        UiDimension::Auto => LengthPercentageAuto::auto(),
        UiDimension::Px(value) => LengthPercentageAuto::length(value),
        UiDimension::Percent(value) => LengthPercentageAuto::percent(value),
    }
}

fn semantic_enabled(node: &UiNode) -> bool {
    if node.interaction.requires_key() {
        node.interaction.enabled
    } else {
        true
    }
}

#[derive(Clone, Debug)]
pub(super) struct FlatNode<'a> {
    pub(super) node: &'a UiNode,
    parent: Option<usize>,
    pub(super) children: Vec<usize>,
    key: Option<UiKey>,
    structural_index: usize,
    stacking_ancestors: Vec<(i32, usize)>,
}

#[derive(Clone, Copy, Debug)]
enum ClipState {
    Unclipped,
    Rect(UiRect),
    Empty,
}

impl ClipState {
    fn intersect(self, rect: UiRect) -> Self {
        match self {
            Self::Unclipped if !rect.size().is_empty() => Self::Rect(rect),
            Self::Unclipped => Self::Empty,
            Self::Rect(clip) => clip.intersect(rect).map_or(Self::Empty, Self::Rect),
            Self::Empty => Self::Empty,
        }
    }

    const fn rect(self) -> Option<UiRect> {
        match self {
            Self::Rect(rect) => Some(rect),
            Self::Unclipped | Self::Empty => None,
        }
    }
}
