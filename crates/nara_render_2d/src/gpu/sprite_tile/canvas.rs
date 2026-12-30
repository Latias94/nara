use std::{collections::HashMap, ops::Range, sync::Arc};

use bytemuck::{Pod, Zeroable};
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, bevy_ecs::entity::EntityHashMap};
use nara_render_core::{ExtractedView, RenderFramePacket, ViewMapping2d, gpu::WgpuRenderError};
use nara_render_data::{
    CanvasBlendMode2d, ClipMask2d, RenderLayers, SpriteMask2d, SpriteMaskReceiver2d,
};

use crate::{
    sprite::PainterOrder,
    sprite_render::{
        SpriteBatches,
        clip::{ClipEntry, Mask, ViewClip},
        scene::{CanvasNode, ExtractedScene2d, source_order},
        subtrees::ExtractedSubtrees,
    },
};

use super::{
    Draw, DrawPosition, DrawSource, PreparedView, SpriteBatchKind, append_uniform,
    meshes::QueuedGeometry,
};

mod composite;
mod mask;
pub(super) use composite::{CanvasComposite, stencil_state};

/// Maximum number of nested canvas groups in a single view.
pub const MAX_CANVAS_GROUP_DEPTH: usize = 4;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct CompositeUniform {
    tint: [f32; 4],
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Placement {
    scope: usize,
    clip: ViewClip,
}

impl Placement {
    fn root(view: &ExtractedView) -> Self {
        Self {
            scope: 0,
            clip: ViewClip {
                scissor: view.viewport.into(),
                mask: None,
            },
        }
    }
}

#[derive(Clone, Copy)]
struct DrawOrder {
    painter: PainterOrder,
    entity: Option<Entity>,
    barrier: bool,
}

impl DrawOrder {
    fn cmp(self, other: Self, orders: Option<&EntityHashMap<u64>>) -> std::cmp::Ordering {
        self.painter
            .compare(&other.painter)
            .then(self.barrier.cmp(&other.barrier))
            .then_with(|| {
                self.entity
                    .map(|entity| source_order(orders, entity))
                    .cmp(&other.entity.map(|entity| source_order(orders, entity)))
            })
    }
}

struct Scope {
    parent: Placement,
    blend: CanvasBlendMode2d,
    composite: CompositeUniform,
    effective_opacity: f32,
    order: Option<DrawOrder>,
    visible: bool,
    depth: usize,
    offset: u64,
}

/// The mask pass always reads the sprite alpha, even if its visible color samples a copy.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PrimarySource {
    Original,
    Snapshot,
    SnapshotWithMask,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct PainterRun {
    pub(super) range: Range<usize>,
    source: PrimarySource,
    placement: Placement,
    receiver: Option<SpriteMaskReceiver2d>,
    writer: Option<Entity>,
}

impl PainterRun {
    #[cfg(test)]
    pub(super) fn has_mask_effect(&self) -> bool {
        self.writer.is_some() || self.receiver.is_some()
    }

    pub(super) fn samples_snapshot(&self) -> bool {
        self.source != PrimarySource::Original
    }

    pub(super) fn needs_original(&self) -> bool {
        self.source != PrimarySource::Snapshot
    }
}

#[derive(Default)]
pub(super) struct CanvasViews {
    views: Vec<CanvasView>,
    owners: Vec<Range<usize>>,
    batches: Vec<Range<usize>>,
    runs: Vec<PainterRun>,
    active: bool,
    ancestry: Vec<Entity>,
    source_orders: Option<Arc<EntityHashMap<u64>>>,
}

impl CanvasViews {
    pub(super) fn clear(&mut self) {
        self.active = false;
        self.owners.clear();
        self.batches.clear();
        self.runs.clear();
        self.source_orders = None;
        for view in &mut self.views {
            view.clear();
        }
    }

    pub(super) fn capture(
        &mut self,
        scene: &ExtractedScene2d,
        effects: Option<&ExtractedSubtrees>,
        frame: &RenderFramePacket,
        sprites: &SpriteBatches,
    ) {
        self.clear();
        let Some(effects) = effects.filter(|effects| effects.has_effects) else {
            return;
        };
        self.active = true;
        self.source_orders = scene.source_orders.clone();
        if self.views.len() < frame.views().len() {
            self.views
                .resize_with(frame.views().len(), CanvasView::default);
        }
        if !effects.copies.is_empty() {
            for (index, view) in frame.views().iter().enumerate() {
                let layers = RenderLayers::from(view.view_layers);
                let canvas = &mut self.views[index];
                canvas.copies.extend(
                    effects
                        .copies
                        .iter()
                        .filter_map(|&(order, mask)| layers.intersects(mask).then_some(order)),
                );
                canvas.copies.sort_unstable_by(PainterOrder::compare);
                canvas.active |= !canvas.copies.is_empty();
            }
        }
        // Each entity contributes its first painter key before viewport culling. This
        // includes an offscreen child that still anchors a visible group's composite.
        for &(view, entity, order) in sprites.canvas_orders.iter() {
            let Some(index) = frame.local_view_index(view) else {
                continue;
            };
            if let Some(mut capture) = self.view_capture(scene, index, &frame.views()[index]) {
                capture.candidate(entity, order);
            }
        }
        let mut end = 0;
        for batch in sprites.as_slice() {
            let range = end..end + batch.instances.len();
            end = range.end;
            self.owners.push(range.clone());
            let Some(index) = frame.local_view_index(batch.view_index) else {
                continue;
            };
            let Some(owners) = sprites
                .owners
                .as_deref()
                .and_then(|owners| owners.get(range.clone()))
            else {
                continue;
            };
            let orders = sprites.painter_orders.get(range);
            let fallback = batch.painter_order();
            let Some(mut capture) = self.view_capture(scene, index, &frame.views()[index]) else {
                continue;
            };
            for (instance, &entity) in owners.iter().enumerate() {
                capture.candidate(entity, orders.map_or(fallback, |orders| orders[instance]));
                capture.draw(entity);
                if batch.kind == SpriteBatchKind::Sprite
                    && capture.canvas.visible(entity)
                    && let Some(node) = scene.canvas.get(&entity)
                {
                    capture.canvas.capture_sprite(node, entity);
                }
            }
        }
        for canvas in &mut self.views {
            // A view without a writer keeps the ordinary raster path, even if
            // it contains receivers or uses a canvas for unrelated effects.
            if canvas.writers.is_empty() {
                canvas.receivers.clear();
            } else if !canvas.receivers.is_empty() {
                canvas.stencil = true;
            }
        }
    }

    pub(super) fn view_capture<'a>(
        &'a mut self,
        scene: &'a ExtractedScene2d,
        index: usize,
        view: &'a ExtractedView,
    ) -> Option<ViewCapture<'a>> {
        if !self.active {
            return None;
        }
        Some(ViewCapture {
            scene,
            view,
            mapping: view.mapping_2d()?,
            layers: RenderLayers::from(view.view_layers),
            canvas: &mut self.views[index],
            ancestry: &mut self.ancestry,
        })
    }

    pub(super) fn get(&self, index: usize) -> Option<&CanvasView> {
        self.views.get(index).filter(|view| view.active)
    }

    pub(super) fn needs_linear_scene(&self) -> bool {
        self.views
            .iter()
            .any(|v| v.depth != 0 || !v.copies.is_empty())
    }

    /// Freeze ownership only after auxiliary geometry has contributed group anchors.
    /// Copies are root barriers ordered after equal painter keys. An atomic subtree
    /// sees exactly the snapshot available at its outermost composite.
    pub(super) fn plan(&mut self, frame: &RenderFramePacket, sprites: &SpriteBatches) {
        for (index, batch) in sprites.as_slice().iter().enumerate() {
            let start = self.runs.len();
            if let Some(local) = frame.local_view_index(batch.view_index) {
                let root = Placement::root(&frame.views()[local]);
                let count = batch.instances.len();
                let position = DrawPosition(index, 0);
                if let Some((canvas, owners)) = self
                    .views
                    .get(local)
                    .filter(|v| v.active)
                    .zip(self.sprite_owners(sprites, position, count))
                {
                    let orders = self
                        .sprite_range(position, count)
                        .and_then(|range| sprites.painter_orders.get(range));
                    let sprite = batch.kind == SpriteBatchKind::Sprite;
                    for (i, &entity) in owners.iter().enumerate() {
                        let Some(placement) = canvas
                            .placements
                            .get(&entity)
                            .copied()
                            .unwrap_or(Some(root))
                        else {
                            continue;
                        };
                        if placement.clip.scissor.is_empty() {
                            continue;
                        }
                        let writer = sprite.then(|| canvas.writers.get(&entity)).flatten();
                        let writes = writer.is_some() && !canvas.receivers.is_empty();
                        let color = writer.is_none_or(|w| w.mask.visible);
                        if !color && !writes {
                            continue;
                        }
                        let source = if sprite
                            && color
                            && canvas.samples.contains(&entity)
                            && canvas.after_copy(
                                placement.scope,
                                orders.map_or_else(|| batch.painter_order(), |o| o[i]),
                            ) {
                            if writes {
                                PrimarySource::SnapshotWithMask
                            } else {
                                PrimarySource::Snapshot
                            }
                        } else {
                            PrimarySource::Original
                        };
                        let receiver = if sprite {
                            canvas.receivers.get(&entity).copied()
                        } else {
                            None
                        };
                        let writer = writes.then_some(entity);
                        if self.runs.len() > start
                            && let Some(last) = self.runs.last_mut()
                            && last.range.end == i
                            && last.source == source
                            && last.placement == placement
                            && last.receiver == receiver
                            && last.writer == writer
                        {
                            last.range.end += 1;
                        } else {
                            self.runs.push(PainterRun {
                                range: i..i + 1,
                                source,
                                placement,
                                receiver,
                                writer,
                            });
                        }
                    }
                } else if count != 0 {
                    self.runs.push(PainterRun {
                        range: 0..count,
                        source: PrimarySource::Original,
                        placement: root,
                        receiver: None,
                        writer: None,
                    });
                }
            }
            self.batches.push(start..self.runs.len());
        }
    }

    pub(super) fn runs(&self, batch: usize) -> &[PainterRun] {
        &self.runs[self.batches[batch].clone()]
    }

    pub(super) fn run(&self, position: DrawPosition) -> &PainterRun {
        let runs = self.runs(position.0);
        &runs[runs.partition_point(|run| run.range.end <= position.1)]
    }

    pub(super) fn sprite_runs(
        &self,
        start: DrawPosition,
        count: usize,
    ) -> impl Iterator<Item = Range<usize>> + '_ {
        let end = start.1 + count;
        let runs = self
            .batches
            .get(start.0)
            .map(|range| &self.runs[range.clone()]);
        let unsplit = runs.is_none().then_some(0..count);
        let runs = runs.unwrap_or_default();
        let first = runs.partition_point(|run| run.range.end <= start.1);
        unsplit.into_iter().chain(
            runs[first..]
                .iter()
                .take_while(move |run| run.range.start < end)
                .map(move |run| {
                    let lo = start.1.max(run.range.start);
                    let hi = end.min(run.range.end);
                    lo - start.1..hi - start.1
                }),
        )
    }

    fn sprite_range(&self, start: DrawPosition, count: usize) -> Option<Range<usize>> {
        let offset = self.owners.get(start.0)?.start + start.1;
        Some(offset..offset + count)
    }

    fn sprite_owners<'a>(
        &self,
        sprites: &'a SpriteBatches,
        start: DrawPosition,
        count: usize,
    ) -> Option<&'a [Entity]> {
        sprites
            .owners
            .as_deref()?
            .get(self.sprite_range(start, count)?)
    }

    pub(super) fn pack_uniforms(
        &mut self,
        bytes: &mut Vec<u8>,
        alignment: usize,
    ) -> Result<(), WgpuRenderError> {
        for canvas in &mut self.views {
            for scope in canvas.scopes.iter_mut().filter(|scope| scope.visible) {
                scope.offset =
                    append_uniform(bytes, alignment, bytemuck::bytes_of(&scope.composite))?;
            }
            if !canvas.receivers.is_empty() {
                for writer in canvas.writers.values_mut() {
                    writer.offset = append_uniform(
                        bytes,
                        alignment,
                        bytemuck::bytes_of(&writer.mask.alpha_threshold),
                    )?;
                }
            }
            if canvas.stencil {
                for entry in &mut canvas.masks {
                    entry.offset =
                        append_uniform(bytes, alignment, bytemuck::bytes_of(&entry.mask))?;
                }
            }
        }
        Ok(())
    }
}

struct Writer {
    mask: SpriteMask2d,
    offset: u64,
}

#[derive(Default)]
pub(super) struct CanvasView {
    writers: HashMap<Entity, Writer>,
    receivers: HashMap<Entity, SpriteMaskReceiver2d>,
    samples: std::collections::HashSet<Entity>,
    pub(super) copies: Vec<PainterOrder>,
    active: bool,
    placements: HashMap<Entity, Option<Placement>>,
    scopes: Vec<Scope>,
    pub(super) masks: Vec<ClipEntry>,
    pub depth: usize,
    pub stencil: bool,
}

impl CanvasView {
    fn after_copy(&self, mut scope: usize, mut order: PainterOrder) -> bool {
        while scope != 0 {
            let group = &self.scopes[scope - 1];
            if let Some(anchor) = group.order {
                order = anchor.painter;
            }
            scope = group.parent.scope;
        }
        self.copies
            .first()
            .is_some_and(|copy| copy.compare(&order).is_lt())
    }

    fn capture_sprite(&mut self, node: &CanvasNode, entity: Entity) {
        if let Some(mask) = node.writer.filter(|m| m.channel != 0) {
            self.writers.insert(entity, Writer { mask, offset: 0 });
            self.active = true;
        }
        if let Some(receiver) = node.receiver.filter(|r| r.channel != 0) {
            self.receivers.insert(entity, receiver);
        }
        if !self.copies.is_empty() && node.sample {
            self.samples.insert(entity);
        }
    }

    fn clear(&mut self) {
        self.writers.clear();
        self.receivers.clear();
        self.samples.clear();
        self.copies.clear();
        self.active = false;
        self.placements.clear();
        self.scopes.clear();
        self.masks.clear();
        self.depth = 0;
        self.stencil = false;
    }

    fn visible(&self, entity: Entity) -> bool {
        self.placements.get(&entity).is_none_or(|placement| {
            placement.is_some_and(|placement| !placement.clip.scissor.is_empty())
        })
    }
}

pub(super) struct ViewCapture<'a> {
    scene: &'a ExtractedScene2d,
    view: &'a ExtractedView,
    mapping: ViewMapping2d,
    layers: RenderLayers,
    canvas: &'a mut CanvasView,
    ancestry: &'a mut Vec<Entity>,
}

impl ViewCapture<'_> {
    pub(super) fn candidate(&mut self, entity: Entity, painter: PainterOrder) -> bool {
        let Some(placement) = self.placement(entity) else {
            return false;
        };
        let key = DrawOrder {
            painter,
            entity: Some(entity),
            barrier: false,
        };
        let mut scope = placement.scope;
        while scope != 0 {
            let group = &mut self.canvas.scopes[scope - 1];
            if group.order.is_some_and(|previous| {
                !key.cmp(previous, self.scene.source_orders.as_deref())
                    .is_lt()
            }) {
                break;
            }
            group.order = Some(key);
            scope = group.parent.scope;
        }
        !placement.clip.scissor.is_empty()
    }

    pub(super) fn samples_snapshot(&self, entity: Entity, order: PainterOrder) -> bool {
        self.scene
            .canvas
            .get(&entity)
            .is_some_and(|node| node.sample)
            && self
                .canvas
                .placements
                .get(&entity)
                .copied()
                .flatten()
                .is_some_and(|placement| self.canvas.after_copy(placement.scope, order))
    }

    pub(super) fn draw(&mut self, entity: Entity) {
        let Some(placement) = self
            .placement(entity)
            .filter(|placement| !placement.clip.scissor.is_empty())
        else {
            return;
        };
        self.canvas.stencil |= placement.clip.mask.is_some();
        if placement.scope != 0 {
            self.canvas.depth = self
                .canvas
                .depth
                .max(self.canvas.scopes[placement.scope - 1].depth);
        }
        let mut scope = placement.scope;
        while scope != 0 {
            let group = &mut self.canvas.scopes[scope - 1];
            if group.visible {
                break;
            }
            group.visible = true;
            scope = group.parent.scope;
        }
    }

    fn placement(&mut self, entity: Entity) -> Option<Placement> {
        self.ancestry.clear();
        let mut current = entity;
        let mut placement = loop {
            if let Some(captured) = self.canvas.placements.get(&current) {
                break *captured;
            }
            self.ancestry.push(current);
            let Some(parent) = self.scene.canvas.get(&current).and_then(|node| node.parent) else {
                break Some(Placement::root(self.view));
            };
            if self.ancestry.len() > self.scene.canvas.len() {
                break None;
            }
            current = parent;
        };
        while let Some(entity) = self.ancestry.pop() {
            placement = placement.and_then(|parent| self.node(entity, parent));
            self.canvas.placements.insert(entity, placement);
        }
        placement
    }

    fn node(&mut self, entity: Entity, mut placement: Placement) -> Option<Placement> {
        let Some(node) = self.scene.canvas.get(&entity) else {
            return Some(placement);
        };
        let (group, mask) = (node.group, node.clip);
        if group.is_none() && mask.is_none() {
            return Some(placement);
        }
        self.canvas.active = true;
        if !node.visible || !self.layers.intersects(node.layers) {
            return None;
        }
        let effect = group.unwrap_or_default();
        let opacity = saturate_opacity(effect.opacity) * saturate_opacity(effect.tint.a);
        let effective_opacity = opacity
            * placement
                .scope
                .checked_sub(1)
                .map_or(1.0, |parent| self.canvas.scopes[parent].effective_opacity);
        if effective_opacity == 0.0 {
            return None;
        }
        if effect.clip_rect.is_some() || mask.is_some() {
            let pixel_from_local = self.pixel_transform(entity, node.affine?)?;
            let group_clip = effect.clip_rect.map(|size| ClipMask2d {
                size,
                ..Default::default()
            });
            for clip in group_clip.into_iter().chain(mask) {
                let mask = Mask::clip(pixel_from_local, clip, &mut placement.clip.scissor)?;
                if mask.uses_stencil() {
                    let index = self.canvas.masks.len();
                    self.canvas.masks.push(ClipEntry {
                        mask,
                        parent: placement.clip.mask,
                        offset: 0,
                    });
                    placement.clip.mask = Some(index);
                }
            }
        }
        if group.is_some() {
            let depth = if placement.scope == 0 {
                1
            } else {
                self.canvas.scopes[placement.scope - 1].depth + 1
            };
            self.canvas.scopes.push(Scope {
                parent: placement,
                blend: effect.blend_mode,
                composite: CompositeUniform {
                    tint: [effect.tint.r, effect.tint.g, effect.tint.b, opacity],
                },
                effective_opacity,
                order: None,
                visible: false,
                depth,
                offset: 0,
            });
            placement.scope = self.canvas.scopes.len();
        }
        Some(placement)
    }

    fn pixel_transform(&self, entity: Entity, mut affine: Affine2) -> Option<Affine2> {
        if !self.scene.view(self.view).disable_parallax
            && let Some(pose) = self.scene.placement(entity, self.mapping)
        {
            affine.translation = pose.presented;
        }
        let scale = Vec2::new(
            self.view.viewport.physical_width as f32,
            -(self.view.viewport.physical_height as f32),
        ) * 0.5;
        let origin = Vec2::new(
            self.view.viewport.physical_x as f32,
            self.view.viewport.physical_y as f32,
        ) + scale.abs();
        let pixel_from_local = Affine2::from_cols(
            self.mapping.world_vector_to_clip(affine.matrix2.x_axis) * scale,
            self.mapping.world_vector_to_clip(affine.matrix2.y_axis) * scale,
            self.mapping.world_to_clip(affine.translation) * scale + origin,
        );
        pixel_from_local.is_finite().then_some(pixel_from_local)
    }
}

fn saturate_opacity(opacity: f32) -> f32 {
    if opacity.is_nan() {
        0.0
    } else {
        opacity.clamp(0.0, 1.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Clip {
    view: ViewClip,
    receiver: Option<SpriteMaskReceiver2d>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Child {
    Group(usize),
    Copy(usize),
}

impl From<Child> for Command {
    fn from(child: Child) -> Self {
        match child {
            Child::Group(index) => Self::Composite(index),
            Child::Copy(_) => Self::Copy,
        }
    }
}

enum Command {
    Copy,
    Draws(Clip, Range<usize>),
    Composite(usize),
}

#[derive(Default)]
struct ScopeCommands {
    commands: Vec<Command>,
    draws: Vec<Draw>,
    children: Vec<Child>,
    next_child: usize,
    used: bool,
}

impl ScopeCommands {
    fn clear(&mut self) {
        self.commands.clear();
        self.draws.clear();
        self.children.clear();
        self.next_child = 0;
        self.used = false;
    }

    fn push(&mut self, clip: Clip, draw: Draw) {
        let index = self.draws.len();
        self.draws.push(draw);
        if let Some(Command::Draws(previous, range)) = self.commands.last_mut()
            && *previous == clip
        {
            range.end += 1;
        } else {
            self.commands.push(Command::Draws(clip, index..index + 1));
        }
        self.used = true;
    }
}

#[derive(Default)]
pub(super) struct CanvasCommands {
    scopes: Vec<ScopeCommands>,
    writers: Vec<MaskDraw>,
}

struct MaskDraw {
    channel: u8,
    offset: u64,
    normal: bool,
    draw: Draw,
}

impl CanvasCommands {
    pub(super) fn clear(&mut self) {
        self.writers.clear();
        for scope in &mut self.scopes {
            scope.clear();
        }
    }

    pub(super) fn color_draws(&mut self) -> impl Iterator<Item = &mut Draw> {
        self.scopes.iter_mut().flat_map(|scope| &mut scope.draws)
    }

    pub(super) fn visit_draws(&self, scope: usize, visit: &mut impl FnMut(ViewClip, &[Draw])) {
        let scope = &self.scopes[scope];
        for command in &scope.commands {
            match command {
                Command::Draws(clip, range) => visit(clip.view, &scope.draws[range.clone()]),
                Command::Composite(child) if self.scopes[*child].used => {
                    self.visit_draws(*child, visit)
                }
                Command::Composite(_) | Command::Copy => {}
            }
        }
    }
}

impl CanvasViews {
    pub(super) fn snapshot_sampler(
        &self,
        source: DrawSource,
        sprites: &SpriteBatches,
        auxiliary: &[QueuedGeometry],
    ) -> Option<crate::material::SamplerDescriptor> {
        match source {
            DrawSource::Sprite(start) if self.run(start).samples_snapshot() => {
                Some(sprites.as_slice()[start.0].material.sampler)
            }
            DrawSource::Aux(i) if auxiliary[i].samples_snapshot() => {
                Some(crate::material::SamplerDescriptor::LINEAR_CLAMP)
            }
            _ => None,
        }
    }

    pub(super) fn build_commands(
        &self,
        index: usize,
        view: &ExtractedView,
        sprites: &SpriteBatches,
        auxiliary: &[QueuedGeometry],
        prepared: &mut PreparedView,
    ) {
        let canvas = &self.views[index];
        let commands = &mut prepared.canvas_commands;
        commands.clear();
        let count = canvas.scopes.len() + 1;
        if commands.scopes.len() < count {
            commands.scopes.resize_with(count, ScopeCommands::default);
        }
        let scopes = &mut commands.scopes[..count];
        let group_order = |child: Child| match child {
            Child::Group(group) => canvas.scopes[group - 1].order,
            Child::Copy(index) => Some(DrawOrder {
                painter: canvas.copies[index],
                entity: None,
                barrier: true,
            }),
        };
        scopes[0]
            .children
            .extend((0..canvas.copies.len()).map(Child::Copy));
        let compare =
            |left: DrawOrder, right: DrawOrder| left.cmp(right, self.source_orders.as_deref());
        for (index, group) in canvas.scopes.iter().enumerate() {
            if group.visible {
                scopes[group.parent.scope]
                    .children
                    .push(Child::Group(index + 1));
            }
        }
        for scope in scopes.iter_mut() {
            scope.children.sort_unstable_by(|&left, &right| {
                match (group_order(left), group_order(right)) {
                    (Some(left), Some(right)) => compare(left, right),
                    (left, right) => left.is_some().cmp(&right.is_some()),
                }
                .then_with(|| left.cmp(&right))
            });
        }
        let root = Placement::root(view);
        let placement = |entity| {
            canvas
                .placements
                .get(&entity)
                .copied()
                .unwrap_or(Some(root))
        };
        for draw in &prepared.draws {
            match draw.source {
                DrawSource::Sprite(start) => {
                    let batch = &sprites.as_slice()[start.0];
                    let fallback = batch.painter_order();
                    let range = self.sprite_range(start, draw.instances.len());
                    let orders = range.and_then(|range| sprites.painter_orders.get(range));
                    let owners = self.sprite_owners(sprites, start, draw.instances.len());
                    let order = |index| DrawOrder {
                        painter: orders.map_or(fallback, |orders| orders[index]),
                        entity: owners.map(|owners| owners[index]),
                        barrier: false,
                    };
                    let run = self.run(start);
                    let placement = run.placement;
                    let mut cursor = 0;
                    let end = draw.instances.len();
                    let scope = &mut scopes[placement.scope];
                    while cursor < end {
                        let next = scope.merge_children(order(cursor), group_order, compare);
                        let stop = next.map_or(end, |next| {
                            (cursor + 1..end)
                                .find(|&index| compare(next, order(index)).is_lt())
                                .unwrap_or(end)
                        });
                        let part = Draw {
                            instances: draw.instances.start + cursor as u32
                                ..draw.instances.start + stop as u32,
                            source: DrawSource::Sprite(DrawPosition(start.0, start.1 + cursor)),
                            ..draw.clone()
                        };
                        let writer = run.writer.and_then(|entity| canvas.writers.get(&entity));
                        if let Some(writer) = writer
                            && !canvas.receivers.is_empty()
                        {
                            commands.writers.push(MaskDraw {
                                channel: writer.mask.channel,
                                offset: writer.offset,
                                normal: part.lighting.is_some() && batch.normal_candidate(),
                                draw: part.clone(),
                            });
                        }
                        if writer.is_none_or(|writer| writer.mask.visible) {
                            scope.push(
                                Clip {
                                    view: placement.clip,
                                    receiver: run.receiver,
                                },
                                part,
                            );
                        }
                        cursor = stop;
                    }
                }
                DrawSource::Aux(index) => {
                    let aux = &auxiliary[index];
                    if let Some(placement) = placement(aux.entity) {
                        let scope = &mut scopes[placement.scope];
                        scope.merge_children(
                            DrawOrder {
                                painter: aux.order,
                                entity: Some(aux.entity),
                                barrier: false,
                            },
                            group_order,
                            compare,
                        );
                        scope.push(
                            Clip {
                                view: placement.clip,
                                receiver: None,
                            },
                            draw.clone(),
                        );
                    }
                }
            }
        }
        for index in (0..scopes.len()).rev() {
            let scope = &mut scopes[index];
            scope.commands.extend(
                scope.children[scope.next_child..]
                    .iter()
                    .copied()
                    .map(Command::from),
            );
            if index != 0 && scope.used {
                scopes[canvas.scopes[index - 1].parent.scope].used = true;
            }
        }
    }
}

impl ScopeCommands {
    fn merge_children(
        &mut self,
        current: DrawOrder,
        group_order: impl Fn(Child) -> Option<DrawOrder>,
        compare: impl Fn(DrawOrder, DrawOrder) -> std::cmp::Ordering,
    ) -> Option<DrawOrder> {
        while let Some(&child) = self.children.get(self.next_child) {
            if let Some(next) = group_order(child)
                && !compare(next, current).is_lt()
            {
                return Some(next);
            }
            self.commands.push(child.into());
            self.next_child += 1;
        }
        None
    }
}

#[test]
fn webgpu_core_canvas_and_sprite_mask_layouts() {
    use crate::gpu::binding_budget::check_layout;
    check_layout("clip mask", &[&composite::stencil_entries()]);
    check_layout("canvas", &[&composite::composite_entries()]);
    check_layout(
        "sprite mask",
        &[
            &super::textures::sprite_entries(),
            &mask::threshold_entries(),
        ],
    );
}

#[test]
fn water_mesh_snapshot_obeys_copy_barriers_and_group_anchors() {
    use crate::{
        BackBufferSprite2d, CanvasGroup2d,
        material::{SamplerDescriptor, water_2d},
        mesh2d::{Mesh2d, Mesh2dAsset},
    };
    use nara_core::Color;
    use nara_render_core::{
        ExtractedViews, RenderFrameSourceGeneration, build_image_render_frame_packet,
        gpu::RenderViewPass,
    };
    use nara_scene::spatial::ChildOf;
    let (mut app, target) = crate::water2d::tests::scene();
    let world = app.world_mut().unwrap();
    let rect = nara_asset::add_asset(
        world,
        Mesh2dAsset::try_rect(Vec2::ONE, Color::WHITE).unwrap(),
    )
    .unwrap();
    let mat = water_2d(Default::default()).unwrap();
    let mesh = Mesh2d::new(rect);
    let equal = world
        .spawn((mesh.clone(), mat.clone(), BackBufferSprite2d))
        .id();
    let later = world
        .spawn((
            mesh.clone().with_z_order(2.).with_texture(target.image()),
            mat.clone(),
            BackBufferSprite2d,
        ))
        .id();
    let group = world.spawn(CanvasGroup2d::default()).id();
    let child = world
        .spawn((
            mesh.clone().with_z_order(3.),
            mat.clone(),
            BackBufferSprite2d,
            ChildOf(group),
        ))
        .id();
    world.spawn((mesh.with_z_order(-1.), ChildOf(group)));
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let world = app.world();
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        world.resource::<ExtractedViews>(),
        target,
    )
    .unwrap()
    .unwrap();
    let mut pass = super::SpriteTilePass::default();
    pass.begin_frame_extraction(world, &[&packet], true);
    pass.extract(world, &packet, &|_, _| false);
    let capture = &pass.captures[&packet.target().logical_id()];
    assert!(capture.geometry_error.is_none());
    let aux = capture.auxiliary.for_view(0);
    let sampler = |entity| {
        let i = aux.iter().position(|draw| draw.entity == entity).unwrap();
        capture
            .canvas
            .snapshot_sampler(DrawSource::Aux(i), &capture.sprites, aux)
    };
    assert_eq!(sampler(equal), None);
    assert_eq!(sampler(child), None);
    assert_eq!(sampler(later), Some(SamplerDescriptor::LINEAR_CLAMP));
    assert_eq!(capture.auxiliary.custom_meshes(0).count(), 3);
    capture.auxiliary.read_frame_images(|_| true, &mut |_| {
        panic!("replaced primary created a target cycle")
    });
    let mut prepared = PreparedView::default();
    capture
        .canvas
        .build_commands(0, &packet.views()[0], &capture.sprites, aux, &mut prepared);
    assert!(matches!(
        &prepared.canvas_commands.scopes[0].commands[..],
        [Command::Composite(_), Command::Copy]
    ));
}

#[test]
fn water_reflection_is_projected_for_each_view() {
    use nara_render_core::{
        ExtractedViews, RenderFrameSourceGeneration, ViewportRect, build_image_render_frame_packet,
        gpu::RenderViewPass,
    };
    use nara_scene::spatial::Transform;
    let (mut app, target) = crate::water2d::tests::scene();
    let world = app.world_mut().unwrap();
    let camera = *world.query::<&crate::Camera>().single(world).unwrap();
    world.spawn((
        camera
            .with_order(1)
            .with_viewport(ViewportRect::new(32, 40, 400, 300).unwrap())
            .with_viewport_clear(true),
        Transform::from_xy(0., 2.),
    ));
    world.spawn((
        crate::WaterSurface2d::new(8., 3.),
        Transform::from_xy(0., 1.),
    ));
    app.update_with_delta(std::time::Duration::from_millis(20))
        .unwrap();
    let world = app.world();
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        world.resource::<ExtractedViews>(),
        target,
    )
    .unwrap()
    .unwrap();
    let mut pass = super::SpriteTilePass::default();
    pass.begin_frame_extraction(world, &[&packet], true);
    pass.extract(world, &packet, &|_, _| false);
    let capture = &pass.captures[&packet.target().logical_id()];
    for (index, line) in [0.4, 0.6].into_iter().enumerate() {
        let mesh = capture.auxiliary.custom_meshes(index).next().unwrap();
        let binding = mesh.material.as_ref().unwrap();
        assert!((binding.get_f32("surface_screen_y").unwrap() - line).abs() < 1e-6);
        assert!((binding.get_f32("screen_height_uv").unwrap() - 0.3).abs() < 1e-6);
        assert!(capture.auxiliary.for_view(index)[0].samples_snapshot());
    }
}
