use nara_core::{Affine2, Vec2};
use nara_ecs::{
    Entity, Has, Query, Res, SystemParam, With, World,
    bevy_ecs::{entity::Entities, entity_disabling::DefaultQueryFilters},
};
use nara_render_core::{ExtractedView, ViewMapping2d};
use nara_render_data::{ParallaxLayer2d, RenderLayers};
use nara_scene::spatial::{
    ChildOf, GlobalTransform, InheritedVisibility, OriginExempt, SpatialAffineOverride, Transform,
    WorldOriginOffset3d,
};

use super::{Camera, PreparedFlatViews};
use crate::inclusive_query::InclusiveQuery;

pub(crate) fn is_disabled(world: &World, node: nara_ecs::bevy_ecs::world::EntityRef<'_>) -> bool {
    world
        .get_resource::<DefaultQueryFilters>()
        .is_some_and(|filters| filters.disabling_ids().any(|id| node.contains_id(id)))
}

pub(crate) fn entity_transform(
    world: &World,
    entity: Entity,
    view: &ExtractedView,
) -> Option<Affine2> {
    let mapping = view.mapping_2d()?;
    let node = world.get_entity(entity).ok()?;
    let layers = RenderLayers::from(view.view_layers);
    if is_disabled(world, node)
        || node
            .get::<InheritedVisibility>()
            .is_some_and(|visibility| !visibility.get())
        || !layers.intersects(node.get::<RenderLayers>().copied().unwrap_or_default())
    {
        return None;
    }
    let mut transform = crate::projected_affine(node.get::<GlobalTransform>()?)?;
    if enabled(world, view)
        && let Some(placement) = world_placement(world, entity, mapping)
    {
        transform.translation = placement.presented;
    }
    Some(transform)
}

#[derive(Clone, Copy)]
pub struct ParallaxPlacement {
    #[cfg(feature = "sprite-render")]
    pub(crate) authored: Vec2,
    pub presented: Vec2,
}

#[cfg(feature = "sprite-render")]
impl ParallaxPlacement {
    pub(crate) fn place(self, point: Vec2) -> Vec2 {
        ((point.as_dvec2() - self.authored.as_dvec2()) + self.presented.as_dvec2()).as_vec2()
    }
}

/// A sampled world-space translation and its response to the current view's camera center.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct ParallaxAnchor2d {
    authored_origin: [f64; 2],
    presented_origin: [f64; 2],
    factor: [f64; 2],
    root_layer: bool,
}

impl ParallaxAnchor2d {
    #[cfg(feature = "sprites")]
    pub(crate) fn encode(self, out: &mut nara_app::FixedBytes<'_>) {
        for pair in [self.authored_origin, self.presented_origin, self.factor] {
            out.f64(pair[0]);
            out.f64(pair[1]);
        }
        out.flag(self.root_layer);
    }

    /// Applies the sampled parallax translation to a world-space point for one view.
    #[must_use]
    pub fn place(self, point: Vec2, camera_center: Vec2) -> Vec2 {
        let placed = Vec2::from_array(
            self.place_precise(point, camera_center)
                .map(|axis| axis as f32),
        );
        if placed.is_finite() { placed } else { point }
    }

    pub(crate) fn place_precise(self, point: Vec2, camera_center: Vec2) -> [f64; 2] {
        let point = point.to_array().map(f64::from);
        let camera = camera_center.to_array().map(f64::from);
        std::array::from_fn(|axis| {
            (point[axis] - self.authored_origin[axis])
                + self.presented_origin[axis]
                + camera[axis] * self.factor[axis]
        })
    }

    #[cfg(feature = "sprites")]
    pub(crate) fn rebase(&mut self, shift: [f64; 2], camera_delta: Vec2) {
        for (axis, shift) in shift.into_iter().enumerate() {
            self.authored_origin[axis] += shift;
            let delta = f64::from(camera_delta[axis]);
            let parallax_shift = if self.root_layer { -delta } else { shift };
            self.presented_origin[axis] += parallax_shift + delta * self.factor[axis];
        }
    }

    pub(crate) fn placement(self, mapping: ViewMapping2d) -> Option<ParallaxPlacement> {
        let authored = Vec2::from_array(self.authored_origin.map(|axis| axis as f32));
        let presented = Vec2::from_array(
            self.place_precise(authored, mapping.clip_to_world(Vec2::ZERO))
                .map(|axis| axis as f32),
        );
        presented.is_finite().then_some(ParallaxPlacement {
            #[cfg(feature = "sprite-render")]
            authored,
            presented,
        })
    }
}

struct Node {
    parent: Option<Entity>,
    global: Option<GlobalTransform>,
    local: Option<[f64; 3]>,
    layer: Option<ParallaxLayer2d>,
    exempt: bool,
}

fn origin_offset(origin: Option<&WorldOriginOffset3d>) -> [f64; 2] {
    origin.map_or([0.0; 2], |origin| {
        let [x, y, _] = origin.accumulated_offset;
        [x, y]
    })
}

fn local_origin(
    local: Option<&Transform>,
    exact: Option<&SpatialAffineOverride>,
) -> Option<[f64; 3]> {
    exact
        .map(|affine| affine.0.translation.to_array())
        .or_else(|| local.map(|transform| transform.translation.to_array().map(f64::from)))
}

/// Manual views without a physical flat camera use the default parallax policy.
pub fn enabled(world: &World, view: &ExtractedView) -> bool {
    world
        .get_resource::<PreparedFlatViews>()
        .is_none_or(|views| views.parallax_enabled(view.id))
}

pub fn world_placement(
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
        self.world_anchor(world, entity)?.placement(mapping)
    }

    pub(crate) fn world_anchor(
        &mut self,
        world: &World,
        entity: Entity,
    ) -> Option<ParallaxAnchor2d> {
        self.anchor(
            entity,
            world.entities().len() as usize,
            origin_offset(world.get_resource()),
            |entity| {
                let node = world.get_entity(entity).ok()?;
                Some(Node {
                    parent: node.get::<ChildOf>().map(ChildOf::parent),
                    global: node.get::<GlobalTransform>().copied(),
                    local: local_origin(
                        node.get::<Transform>(),
                        node.get::<SpatialAffineOverride>(),
                    ),
                    layer: node.get::<ParallaxLayer2d>().copied().filter(|_| {
                        node.get::<Camera>().and_then(Camera::flat).is_none()
                            && !is_disabled(world, node)
                    }),
                    exempt: node.contains::<OriginExempt>(),
                })
            },
        )
    }

    fn anchor(
        &mut self,
        entity: Entity,
        mut remaining: usize,
        origin_offset: [f64; 2],
        read: impl Fn(Entity) -> Option<Node>,
    ) -> Option<ParallaxAnchor2d> {
        self.0.clear();
        let mut current = Some(entity);
        let mut has_layer = false;
        while let Some(node) = current.and_then(&read) {
            remaining = remaining.checked_sub(1)?;
            has_layer |= node.layer.is_some();
            current = node.parent;
            self.0.push(node);
        }
        if !has_layer {
            return None;
        }
        let authored = self.0.first()?.global?.translation().truncate().as_dvec2();
        let mut parent = GlobalTransform::IDENTITY;
        let mut origin = None;
        let mut factor = Vec2::ZERO.as_dvec2();
        let mut has_parent_pose = false;
        let mut root_layer = false;
        let exempt = self.0.iter().any(|node| node.exempt);
        for node in self.0.iter().rev() {
            let (Some(global), Some([lx, ly, lz])) = (node.global, node.local) else {
                continue;
            };
            let (translation, x, y, _) = parent.affine_2d_axes();
            let z = nara_core::Vec3::from(parent.affine().matrix3.z_axis)
                .truncate()
                .as_dvec2();
            let (x, y) = (x.as_dvec2(), y.as_dvec2());
            if let Some(layer) = node.layer.filter(|layer| {
                layer.offset.is_finite()
                    && layer.factor.is_finite()
                    && translation.is_finite()
                    && x.is_finite()
                    && y.is_finite()
                    && z.is_finite()
            }) {
                let mut parent_origin = origin.unwrap_or_else(|| translation.as_dvec2());
                if !has_parent_pose {
                    root_layer = true;
                    if !exempt {
                        parent_origin.x -= origin_offset[0];
                        parent_origin.y -= origin_offset[1];
                    }
                }
                origin = Some(
                    parent_origin
                        + x * f64::from(layer.offset.x)
                        + y * f64::from(layer.offset.y)
                        + z * lz,
                );
                factor += layer.factor.as_dvec2();
            } else if let Some(origin) = &mut origin {
                *origin += x * lx + y * ly + z * lz;
            }
            parent = global;
            has_parent_pose = true;
        }
        let mut origin = origin?;
        if !exempt {
            origin.x += origin_offset[0] * factor.x;
            origin.y += origin_offset[1] * factor.y;
        }
        (origin.is_finite() && authored.is_finite()).then_some(ParallaxAnchor2d {
            authored_origin: authored.to_array(),
            presented_origin: origin.to_array(),
            factor: factor.to_array(),
            root_layer,
        })
    }
}

type ParallaxNodes<'w, 's> = InclusiveQuery<
    'w,
    's,
    (
        Option<&'static ChildOf>,
        Option<&'static GlobalTransform>,
        Option<&'static Transform>,
        Option<&'static SpatialAffineOverride>,
        Option<&'static ParallaxLayer2d>,
        Has<OriginExempt>,
    ),
>;

#[derive(SystemParam)]
pub struct ParallaxScene<'w, 's> {
    layers: Query<'w, 's, Option<&'static Camera>, With<ParallaxLayer2d>>,
    views: Option<Res<'w, PreparedFlatViews>>,
    nodes: ParallaxNodes<'w, 's>,
    entities: &'w Entities,
    origin: Option<Res<'w, WorldOriginOffset3d>>,
}

impl ParallaxScene<'_, '_> {
    pub fn enabled(&self, view: &ExtractedView) -> bool {
        self.views
            .as_deref()
            .is_none_or(|views| views.parallax_enabled(view.id))
    }

    pub fn is_empty(&self) -> bool {
        self.layers
            .iter()
            .all(|camera| camera.and_then(Camera::flat).is_some())
    }

    pub fn placement(&self, entity: Entity, mapping: ViewMapping2d) -> Option<ParallaxPlacement> {
        self.anchor(entity, &mut ParallaxScratch::default())?
            .placement(mapping)
    }

    pub(crate) fn anchor(
        &self,
        entity: Entity,
        scratch: &mut ParallaxScratch,
    ) -> Option<ParallaxAnchor2d> {
        if self.is_empty() {
            return None;
        }
        scratch.anchor(
            entity,
            self.entities.len() as usize,
            origin_offset(self.origin.as_deref()),
            |entity| {
                let (parent, global, local, exact, layer, exempt) =
                    self.nodes.0.get(entity).ok()?;
                Some(Node {
                    parent: parent.map(ChildOf::parent),
                    global: global.copied(),
                    local: local_origin(local, exact),
                    layer: layer
                        .filter(|_| {
                            self.layers
                                .get(entity)
                                .is_ok_and(|camera| camera.and_then(Camera::flat).is_none())
                        })
                        .copied(),
                    exempt,
                })
            },
        )
    }
}

#[cfg(test)]
#[path = "../../tests/unit/camera/parallax/tests.rs"]
mod tests;

#[cfg(all(test, feature = "sprites"))]
#[path = "../../tests/unit/particles/anchor_tests.rs"]
mod anchor_tests;
