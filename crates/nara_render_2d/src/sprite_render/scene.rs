use std::{collections::HashMap, sync::Arc};

use nara_core::Affine2;
use nara_ecs::bevy_ecs::{entity::EntityHashMap, world::FromWorld};
use nara_ecs::{Entity, Or, QueryState, Resource, With, Without, World, query_including_disabled};
use nara_render_core::{ExtractedView, ExtractedViews, RenderViewId, ViewMapping2d};
use nara_render_data::{
    BackBufferCopy2d, BackBufferSprite2d, CanvasGroup2d, ClipMask2d, GpuParticleEmitter2d,
    MultiMesh2d, ParallaxLayer2d, RenderLayers, SpriteMask2d, SpriteMaskReceiver2d,
};
use nara_scene::spatial::{
    ChildOf, GlobalTransform, InheritedVisibility, wind3d::EnvironmentSnapshot3d,
};

use crate::{
    camera::{
        Camera2d,
        parallax::{ParallaxAnchor2d, ParallaxPlacement, ParallaxScratch, is_disabled},
    },
    lighting::{LightingSources, LightingView2d},
    mesh2d::Mesh2d,
    sprite::SiblingIndices,
};

type Auxiliary = Or<(With<Mesh2d>, With<MultiMesh2d>, With<GpuParticleEmitter2d>)>;
pub(super) type CanvasEffects = Or<(With<CanvasGroup2d>, With<ClipMask2d>, With<SpriteMask2d>)>;
type Effects = Or<(CanvasEffects, With<BackBufferCopy2d>)>;
type Draws = Or<(super::extract::SpriteFilter, Auxiliary)>;

#[derive(Default, Resource)]
pub(crate) struct ExtractedScene2d {
    pub(crate) lights: LightingSources,
    pub(crate) environment: EnvironmentSnapshot3d,
    views: HashMap<RenderViewId, LightingView2d>,
    anchors: EntityHashMap<ParallaxAnchor2d>,
    pub(crate) canvas: EntityHashMap<CanvasNode>,
    pub(crate) source_orders: Option<Arc<EntityHashMap<u64>>>,
}

impl ExtractedScene2d {
    pub(crate) fn view(&self, view: &ExtractedView) -> LightingView2d {
        self.views.get(&view.id).copied().unwrap_or_default()
    }

    pub(super) fn view_layers(&self, view: &ExtractedView) -> Option<RenderLayers> {
        self.views.get(&view.id).map(|settings| settings.layers)
    }

    pub(crate) fn has_parallax(&self) -> bool {
        !self.anchors.is_empty()
    }

    pub(crate) fn placement(
        &self,
        entity: Entity,
        mapping: ViewMapping2d,
    ) -> Option<ParallaxPlacement> {
        self.anchors.get(&entity)?.placement(mapping)
    }
}

pub(super) fn has_canvas(effects: Option<&super::subtrees::ExtractedSubtrees>) -> bool {
    effects.is_some_and(|effects| effects.has_groups || !effects.copies.is_empty())
}

pub(crate) fn source_order(orders: Option<&EntityHashMap<u64>>, entity: Entity) -> u64 {
    orders
        .and_then(|orders| orders.get(&entity))
        .copied()
        .unwrap_or_else(|| u64::from(entity.index_u32()) << 32)
}

pub(crate) struct CanvasNode {
    pub(crate) parent: Option<Entity>,
    pub(crate) group: Option<CanvasGroup2d>,
    pub(crate) clip: Option<ClipMask2d>,
    pub(crate) affine: Option<Affine2>,
    pub(crate) layers: RenderLayers,
    pub(crate) visible: bool,
    pub(crate) writer: Option<SpriteMask2d>,
    pub(crate) receiver: Option<SpriteMaskReceiver2d>,
    pub(crate) sample: bool,
}

pub(crate) struct SceneCapture {
    draws: QueryState<Entity, Draws>,
    parented: QueryState<Entity, (Draws, With<ChildOf>)>,
    auxiliary: QueryState<(), Auxiliary>,
    effects: QueryState<(), Effects>,
    parallax: QueryState<(), (With<ParallaxLayer2d>, Without<Camera2d>)>,
    scratch: ParallaxScratch,
    siblings: SiblingIndices,
    paths: Vec<(u32, Vec<usize>, Entity)>,
}

impl FromWorld for SceneCapture {
    fn from_world(world: &mut World) -> Self {
        Self {
            draws: world.query_filtered(),
            parented: world.query_filtered(),
            auxiliary: world.query_filtered(),
            effects: query_including_disabled(world),
            parallax: world.query_filtered(),
            scratch: ParallaxScratch::default(),
            siblings: SiblingIndices::default(),
            paths: Vec::new(),
        }
    }
}

impl SceneCapture {
    pub(crate) fn capture(&mut self, world: &mut World) {
        let Some(mut current) = world.get_resource_mut::<ExtractedScene2d>() else {
            return;
        };
        let mut captured = std::mem::take(&mut *current);
        self.read(world, &mut captured);
        *world.resource_mut::<ExtractedScene2d>() = captured;
    }

    fn read(&mut self, world: &World, scene: &mut ExtractedScene2d) {
        scene.views.clear();
        scene.anchors.clear();
        scene.canvas.clear();
        if let Some(orders) = scene.source_orders.as_mut().and_then(Arc::get_mut) {
            orders.clear();
        } else {
            scene.source_orders = None;
        }
        let views = world.get_resource::<ExtractedViews>();
        let views = views
            .into_iter()
            .flat_map(|views| views.as_slice())
            .filter(|view| view.mapping_2d().is_some());
        scene
            .views
            .extend(views.map(|view| (view.id, LightingView2d::capture(world, view))));
        scene.lights = LightingSources::capture(world);
        scene.environment = EnvironmentSnapshot3d::capture(world);

        let effects = self.effects.iter(world).next().is_some();
        let parallax = self.parallax.iter(world).next().is_some();
        let order = effects || self.auxiliary.iter(world).next().is_some();
        if effects || parallax {
            for entity in self.draws.iter(world) {
                if effects {
                    scene.capture_canvas(world, entity, parallax, &mut self.scratch);
                }
                if parallax
                    && !scene.anchors.contains_key(&entity)
                    && let Some(anchor) = self.scratch.world_anchor(world, entity)
                {
                    scene.anchors.insert(entity, anchor);
                }
            }
        }
        if order {
            self.siblings.clear();
            let mut parented = 0;
            for entity in self.parented.iter(world) {
                if parented == self.paths.len() {
                    self.paths.push((0, Vec::new(), entity));
                }
                let (root, path, stored) = &mut self.paths[parented];
                *root = self.siblings.root(world, entity, path);
                *stored = entity;
                parented += 1;
            }
            let paths = &mut self.paths[..parented];
            paths.sort_unstable();
            if !paths.is_empty() {
                Arc::make_mut(scene.source_orders.get_or_insert_with(Arc::default)).extend(
                    paths.iter().enumerate().map(|(index, (root, _, entity))| {
                        (*entity, (u64::from(*root) << 32) | (index as u64 + 1))
                    }),
                );
            }
        }
    }
}

impl ExtractedScene2d {
    fn capture_canvas(
        &mut self,
        world: &World,
        entity: Entity,
        parallax: bool,
        scratch: &mut ParallaxScratch,
    ) {
        let mut current = Some(entity);
        while let Some(entity) = current {
            if self.canvas.contains_key(&entity) {
                break;
            }
            let Ok(node) = world.get_entity(entity) else {
                break;
            };
            current = node.get::<ChildOf>().map(ChildOf::parent);
            let group = node.get::<CanvasGroup2d>().copied();
            let clip = node.get::<ClipMask2d>().copied();
            let affine = if group.is_some_and(|group| group.clip_rect.is_some()) || clip.is_some() {
                node.get::<GlobalTransform>()
                    .and_then(crate::projected_affine)
            } else {
                None
            };
            if parallax
                && affine.is_some()
                && let Some(anchor) = scratch.world_anchor(world, entity)
            {
                self.anchors.insert(entity, anchor);
            }
            self.canvas.insert(
                entity,
                CanvasNode {
                    parent: current,
                    group,
                    clip,
                    affine,
                    layers: node
                        .get::<RenderLayers>()
                        .copied()
                        .unwrap_or(RenderLayers::ALL),
                    visible: !is_disabled(world, node)
                        && node
                            .get::<InheritedVisibility>()
                            .is_none_or(|visibility| visibility.get()),
                    writer: node.get::<SpriteMask2d>().copied(),
                    receiver: node.get::<SpriteMaskReceiver2d>().copied(),
                    sample: node.contains::<BackBufferSprite2d>(),
                },
            );
        }
    }
}
