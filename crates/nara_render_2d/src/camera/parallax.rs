use nara_core::{Affine2, Vec2};
use nara_ecs::{Entity, World, bevy_ecs::entity_disabling::Disabled};
use nara_render_core::{ExtractedView, ViewMapping2d};
use nara_render_data::{ParallaxLayer2d, RenderLayers};
use nara_scene::spatial::{ChildOf, GlobalTransform2d, InheritedVisibility, Transform2d};

use super::{Camera2d, CameraLayers2d};

pub(crate) fn entity_transform(
    world: &World,
    entity: Entity,
    view: &ExtractedView,
) -> Option<Affine2> {
    let mapping = view.mapping_2d()?;
    let node = world.get_entity(entity).ok()?;
    let layers = CameraLayers2d::for_view(world.get_resource(), view, |camera| {
        world.get::<RenderLayers>(camera).copied()
    });
    if node.contains::<Disabled>()
        || node
            .get::<InheritedVisibility>()
            .is_some_and(|visibility| !visibility.get())
        || !layers.intersects(node.get::<RenderLayers>().copied().unwrap_or_default())
    {
        return None;
    }
    let mut transform = node.get::<GlobalTransform2d>()?.affine();
    if let Some(placement) = world_placement(world, entity, mapping) {
        transform.translation = placement.place(transform.translation);
    }
    transform.is_finite().then_some(transform)
}

#[derive(Clone, Copy)]
pub(crate) struct ParallaxPlacement {
    pub(crate) authored: Vec2,
    pub(crate) presented: Vec2,
}

impl ParallaxPlacement {
    pub(crate) fn place(self, point: Vec2) -> Vec2 {
        ((point.as_dvec2() - self.authored.as_dvec2()) + self.presented.as_dvec2()).as_vec2()
    }
}

struct Node {
    parent: Option<Entity>,
    global: Option<Affine2>,
    local: Option<Vec2>,
    layer: Option<ParallaxLayer2d>,
}

pub(crate) fn world_placement(
    world: &World,
    entity: Entity,
    mapping: ViewMapping2d,
) -> Option<ParallaxPlacement> {
    ParallaxScratch::default().world_placement(world, entity, mapping)
}

#[derive(Default)]
pub(crate) struct ParallaxScratch(Vec<Node>);

impl ParallaxScratch {
    pub(crate) fn world_placement(
        &mut self,
        world: &World,
        entity: Entity,
        mapping: ViewMapping2d,
    ) -> Option<ParallaxPlacement> {
        placement(
            entity,
            mapping,
            world.entities().len() as usize,
            &mut self.0,
            |entity| {
                let node = world.get_entity(entity).ok()?;
                Some(Node {
                    parent: node.get::<ChildOf>().map(ChildOf::parent),
                    global: node
                        .get::<GlobalTransform2d>()
                        .map(GlobalTransform2d::affine),
                    local: node
                        .get::<Transform2d>()
                        .map(|transform| transform.translation),
                    layer: (!node.contains::<Camera2d>() && !node.contains::<Disabled>())
                        .then(|| node.get::<ParallaxLayer2d>().copied())
                        .flatten(),
                })
            },
        )
    }
}

fn placement(
    entity: Entity,
    mapping: ViewMapping2d,
    mut remaining: usize,
    ancestry: &mut Vec<Node>,
    read: impl Fn(Entity) -> Option<Node>,
) -> Option<ParallaxPlacement> {
    let center = mapping.clip_to_world(Vec2::ZERO);
    ancestry.clear();
    let mut current = Some(entity);
    let mut has_layer = false;
    while let Some(node) = current.and_then(&read) {
        remaining = remaining.checked_sub(1)?;
        has_layer |= node.layer.is_some();
        current = node.parent;
        ancestry.push(node);
    }
    if !has_layer {
        return None;
    }
    let authored = ancestry.first()?.global?.translation;
    let mut parent = Affine2::IDENTITY;
    let mut presented = None;
    for node in ancestry.iter().rev() {
        let Some(global) = node.global else { continue };
        let matrix = parent.matrix2.as_dmat2();
        let determinant = matrix.determinant();
        let valid_parent = parent.is_finite() && determinant.is_finite() && determinant != 0.0;
        let parent_position = presented.unwrap_or_else(|| parent.translation.as_dvec2());
        let layered = node.layer.filter(|layer| {
            valid_parent
                && node.local.is_some()
                && layer.offset.is_finite()
                && layer.factor.is_finite()
                && center.is_finite()
        });
        presented = if let Some(layer) = layered {
            Some(
                parent_position
                    + matrix * layer.offset.as_dvec2()
                    + center.as_dvec2() * layer.factor.as_dvec2(),
            )
        } else if presented.is_some() {
            let offset = node.local.map_or_else(
                || global.translation.as_dvec2() - parent.translation.as_dvec2(),
                |local| matrix * local.as_dvec2(),
            );
            Some(parent_position + offset)
        } else {
            None
        };
        parent = global;
    }
    let presented = presented?.as_vec2();
    presented.is_finite().then_some(ParallaxPlacement {
        authored,
        presented,
    })
}

#[cfg(any(feature = "sprite-render", feature = "picking-input"))]
mod ecs {
    use nara_ecs::{
        Has, Query, SystemParam, With, Without,
        bevy_ecs::{entity::Entities, query::Allow},
    };

    use super::*;

    type Nodes<'w, 's> = Query<
        'w,
        's,
        (
            Option<&'static ChildOf>,
            Option<&'static GlobalTransform2d>,
            Option<&'static Transform2d>,
            Option<&'static ParallaxLayer2d>,
            Has<Camera2d>,
            Has<Disabled>,
        ),
        Allow<Disabled>,
    >;

    #[derive(SystemParam)]
    pub(crate) struct ParallaxScene<'w, 's> {
        layers: Query<'w, 's, (), (With<ParallaxLayer2d>, Without<Camera2d>)>,
        nodes: Nodes<'w, 's>,
        entities: &'w Entities,
    }

    impl ParallaxScene<'_, '_> {
        pub(crate) fn is_empty(&self) -> bool {
            self.layers.is_empty()
        }

        pub(crate) fn placement(
            &self,
            entity: Entity,
            mapping: ViewMapping2d,
        ) -> Option<ParallaxPlacement> {
            placement(
                entity,
                mapping,
                self.entities.len() as usize,
                &mut Vec::new(),
                |entity| {
                    let (parent, global, local, layer, camera, disabled) =
                        self.nodes.get(entity).ok()?;
                    Some(Node {
                        parent: parent.map(ChildOf::parent),
                        global: global.map(GlobalTransform2d::affine),
                        local: local.map(|transform| transform.translation),
                        layer: layer.filter(|_| !camera && !disabled).copied(),
                    })
                },
            )
        }
    }
}

#[cfg(any(feature = "sprite-render", feature = "picking-input"))]
pub(crate) use ecs::ParallaxScene;

#[cfg(test)]
#[path = "../../tests/unit/camera/parallax/tests.rs"]
mod tests;
