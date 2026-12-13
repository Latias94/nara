use std::{collections::HashMap, ops::Range};

use bytemuck::{Pod, Zeroable};
use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, World, bevy_ecs::entity_disabling::Disabled};
use nara_render_core::{ExtractedView, RenderFramePacket, ViewMapping2d, gpu::WgpuRenderError};
use nara_render_data::{CanvasBlendMode2d, CanvasGroup2d, ClipMask2d, RenderLayers};
use nara_scene::spatial::{ChildOf, GlobalTransform2d, InheritedVisibility};

use crate::{
    camera::{CameraLayers2d, parallax::ParallaxScratch},
    sprite::PainterOrder,
    sprite_render::{
        SpriteBatches,
        clip::{ClipEntry, Mask, ViewClip},
        subtrees::ExtractedSubtrees,
    },
};

use super::{
    Draw, DrawPosition, DrawSource, PreparedView, append_uniform,
    meshes::{HierarchyOrders, QueuedGeometry},
};

mod composite;
pub(super) use composite::{CanvasComposite, stencil_state};

/// Maximum number of nested canvas groups in a single view.
pub const MAX_CANVAS_GROUP_DEPTH: usize = 4;
pub(super) const STENCIL_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Stencil8;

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
}

impl DrawOrder {
    fn cmp(self, other: Self, hierarchy: &HierarchyOrders) -> std::cmp::Ordering {
        self.painter.compare(&other.painter).then_with(|| {
            self.entity
                .map(|entity| hierarchy.order(entity))
                .cmp(&other.entity.map(|entity| hierarchy.order(entity)))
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

#[derive(Default)]
pub(super) struct CanvasViews {
    views: Vec<CanvasView>,
    owners: Vec<Range<usize>>,
    active: bool,
    group_ordering: bool,
    ancestry: Vec<Entity>,
    parallax: ParallaxScratch,
    hierarchy: HierarchyOrders,
}

impl CanvasViews {
    pub(super) fn clear(&mut self) {
        self.active = false;
        self.owners.clear();
        self.hierarchy.clear();
        for view in &mut self.views {
            view.clear();
        }
    }

    pub(super) fn capture(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        sprites: &SpriteBatches,
    ) {
        self.clear();
        let Some(effects) = world
            .get_resource::<ExtractedSubtrees>()
            .filter(|effects| effects.has_effects)
        else {
            return;
        };
        self.active = true;
        self.group_ordering = effects.has_groups;
        if self.views.len() < frame.views().len() {
            self.views
                .resize_with(frame.views().len(), CanvasView::default);
        }
        // Each entity contributes its first painter key before viewport culling. This
        // includes an offscreen child that still anchors a visible group's composite.
        for &(view, entity, order) in sprites.canvas_orders.iter() {
            let Some(index) = frame.local_view_index(view) else {
                continue;
            };
            if let Some(mut capture) = self.view_capture(world, index, &frame.views()[index]) {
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
            let Some(mut capture) = self.view_capture(world, index, &frame.views()[index]) else {
                continue;
            };
            for (instance, &entity) in owners.iter().enumerate() {
                if let Some(orders) = orders {
                    capture.candidate(entity, orders[instance]);
                }
                capture.draw(entity);
            }
        }
    }

    pub(super) fn view_capture<'a>(
        &'a mut self,
        world: &'a World,
        index: usize,
        view: &'a ExtractedView,
    ) -> Option<ViewCapture<'a>> {
        if !self.active {
            return None;
        }
        Some(ViewCapture {
            world,
            view,
            mapping: view.mapping_2d()?,
            layers: CameraLayers2d::for_view(world.get_resource(), view, |entity| {
                world.get(entity).copied()
            }),
            canvas: &mut self.views[index],
            ancestry: &mut self.ancestry,
            parallax: &mut self.parallax,
            hierarchy: &mut self.hierarchy,
            group_ordering: self.group_ordering,
        })
    }

    pub(super) fn get(&self, index: usize) -> Option<&CanvasView> {
        self.views.get(index).filter(|view| view.active)
    }

    pub(super) fn has_groups(&self) -> bool {
        self.views.iter().any(|view| view.depth != 0)
    }

    pub(super) fn sprite_runs<'a>(
        &'a self,
        view: usize,
        sprites: &'a SpriteBatches,
        start: DrawPosition,
        count: usize,
    ) -> impl Iterator<Item = Range<usize>> + 'a {
        let captured = self
            .get(view)
            .zip(self.sprite_owners(sprites, start, count));
        let mut cursor = 0;
        std::iter::from_fn(move || {
            if let Some((canvas, owners)) = captured {
                while cursor < count && !canvas.visible(owners[cursor]) {
                    cursor += 1;
                }
                let start = cursor;
                while cursor < count && canvas.visible(owners[cursor]) {
                    cursor += 1;
                }
                (start < cursor).then_some(start..cursor)
            } else if cursor < count {
                cursor = count;
                Some(0..count)
            } else {
                None
            }
        })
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

#[derive(Default)]
pub(super) struct CanvasView {
    active: bool,
    placements: HashMap<Entity, Option<Placement>>,
    scopes: Vec<Scope>,
    pub(super) masks: Vec<ClipEntry>,
    pub depth: usize,
    pub stencil: bool,
}

impl CanvasView {
    fn clear(&mut self) {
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
    world: &'a World,
    view: &'a ExtractedView,
    mapping: ViewMapping2d,
    layers: RenderLayers,
    canvas: &'a mut CanvasView,
    ancestry: &'a mut Vec<Entity>,
    parallax: &'a mut ParallaxScratch,
    hierarchy: &'a mut HierarchyOrders,
    group_ordering: bool,
}

impl ViewCapture<'_> {
    pub(super) fn candidate(&mut self, entity: Entity, painter: PainterOrder) -> bool {
        let Some(placement) = self.placement(entity) else {
            return false;
        };
        let key = DrawOrder {
            painter,
            entity: Some(entity),
        };
        let mut scope = placement.scope;
        if self.group_ordering {
            self.hierarchy.capture(self.world, entity);
        }
        while scope != 0 {
            let group = &mut self.canvas.scopes[scope - 1];
            if group
                .order
                .is_some_and(|previous| !key.cmp(previous, self.hierarchy).is_lt())
            {
                break;
            }
            group.order = Some(key);
            scope = group.parent.scope;
        }
        !placement.clip.scissor.is_empty()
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
            if self.ancestry.len() > self.world.entities().len() as usize {
                break None;
            }
            let Some(parent) = self.world.get::<ChildOf>(current) else {
                break Some(Placement::root(self.view));
            };
            current = parent.parent();
        };
        while let Some(entity) = self.ancestry.pop() {
            placement = placement.and_then(|parent| self.node(entity, parent));
            self.canvas.placements.insert(entity, placement);
        }
        placement
    }

    fn node(&mut self, entity: Entity, mut placement: Placement) -> Option<Placement> {
        let node = self.world.get_entity(entity).ok()?;
        let group = node.get::<CanvasGroup2d>();
        let mask = node.get::<ClipMask2d>();
        if group.is_none() && mask.is_none() {
            return Some(placement);
        }
        self.canvas.active = true;
        if node.contains::<Disabled>()
            || node
                .get::<InheritedVisibility>()
                .is_some_and(|visibility| !visibility.get())
            || node
                .get::<RenderLayers>()
                .is_some_and(|layers| !self.layers.intersects(*layers))
        {
            return None;
        }
        let effect = group.copied().unwrap_or_default();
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
            let pixel_from_local =
                self.pixel_transform(entity, node.get::<GlobalTransform2d>()?)?;
            let group_clip = effect.clip_rect.map(|size| ClipMask2d {
                size,
                ..Default::default()
            });
            for clip in group_clip.into_iter().chain(mask.copied()) {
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

    fn pixel_transform(&mut self, entity: Entity, global: &GlobalTransform2d) -> Option<Affine2> {
        let mut affine = global.affine();
        if let Some(pose) = self
            .parallax
            .world_placement(self.world, entity, self.mapping)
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

enum Command {
    Draws(ViewClip, Range<usize>),
    Composite(usize),
}

#[derive(Default)]
struct ScopeCommands {
    commands: Vec<Command>,
    draws: Vec<Draw>,
    children: Vec<usize>,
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

    fn push(&mut self, clip: ViewClip, draw: Draw) {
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
pub(super) struct CanvasCommands(Vec<ScopeCommands>);

impl CanvasCommands {
    pub(super) fn clear(&mut self) {
        for scope in &mut self.0 {
            scope.clear();
        }
    }

    pub(super) fn visit_draws(&self, scope: usize, visit: &mut impl FnMut(ViewClip, &[Draw])) {
        let scope = &self.0[scope];
        for command in &scope.commands {
            match command {
                Command::Draws(clip, range) => visit(*clip, &scope.draws[range.clone()]),
                Command::Composite(child) if self.0[*child].used => self.visit_draws(*child, visit),
                Command::Composite(_) => {}
            }
        }
    }
}

impl CanvasViews {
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
        if commands.0.len() < count {
            commands.0.resize_with(count, ScopeCommands::default);
        }
        let scopes = &mut commands.0[..count];
        let group_order = |group: usize| canvas.scopes[group - 1].order;
        let compare = |left: DrawOrder, right: DrawOrder| left.cmp(right, &self.hierarchy);
        for (index, group) in canvas.scopes.iter().enumerate() {
            if group.visible {
                scopes[group.parent.scope].children.push(index + 1);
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
                    let fallback = PainterOrder {
                        layer: batch.layer,
                        z: 0.0,
                        sort_key: batch.sort_key,
                        sort_y: 0.0,
                    };
                    let range = self.sprite_range(start, draw.instances.len());
                    let orders = range.and_then(|range| sprites.painter_orders.get(range));
                    let owners = self.sprite_owners(sprites, start, draw.instances.len());
                    let order = |index| DrawOrder {
                        painter: orders.map_or(fallback, |orders| orders[index]),
                        entity: owners.map(|owners| owners[index]),
                    };
                    if let Some(owners) = owners {
                        let mut offset = 0;
                        for run in
                            owners.chunk_by(|&left, &right| placement(left) == placement(right))
                        {
                            let end = offset + run.len();
                            if let Some(placement) = placement(run[0]) {
                                let mut cursor = offset;
                                let scope = &mut scopes[placement.scope];
                                while cursor < end {
                                    let next =
                                        scope.merge_children(order(cursor), group_order, compare);
                                    let stop = next.map_or(end, |next| {
                                        (cursor + 1..end)
                                            .find(|&index| compare(next, order(index)).is_lt())
                                            .unwrap_or(end)
                                    });
                                    scope.push(
                                        placement.clip,
                                        Draw {
                                            instances: draw.instances.start + cursor as u32
                                                ..draw.instances.start + stop as u32,
                                            source: DrawSource::Sprite(DrawPosition(
                                                start.0,
                                                start.1 + cursor,
                                            )),
                                            ..draw.clone()
                                        },
                                    );
                                    cursor = stop;
                                }
                            }
                            offset = end;
                        }
                    } else {
                        scopes[0].merge_children(order(0), group_order, compare);
                        scopes[0].push(root.clip, draw.clone());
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
                            },
                            group_order,
                            compare,
                        );
                        scope.push(placement.clip, draw.clone());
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
                    .map(Command::Composite),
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
        group_order: impl Fn(usize) -> Option<DrawOrder>,
        compare: impl Fn(DrawOrder, DrawOrder) -> std::cmp::Ordering,
    ) -> Option<DrawOrder> {
        while let Some(&child) = self.children.get(self.next_child) {
            if let Some(next) = group_order(child)
                && !compare(next, current).is_lt()
            {
                return Some(next);
            }
            self.commands.push(Command::Composite(child));
            self.next_child += 1;
        }
        None
    }
}
