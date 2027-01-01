use crate::origin;
use nara_ecs::{
    Children, Entity, Query, SystemParam, With, World,
    bevy_ecs::{
        entity::Entities,
        system::{ParamBuilder, SystemParamBuilder},
    },
};
use nara_render_2d::sprite::PainterHierarchyIndex;
use nara_render_data::{CanvasGroup2d, ClipMask2d, RenderLayers};
use nara_scene::spatial::{
    ChildOf, GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, RenderOrder2d,
};

type AncestorStateQuery<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static ClipMask2d>,
        Option<&'static CanvasGroup2d>,
        Option<&'static GlobalTransform>,
    ),
>;

#[derive(SystemParam)]
#[system_param(builder)]
pub(super) struct PickHierarchy<'w, 's> {
    parents: Query<'w, 's, &'static ChildOf>,
    children: Query<'w, 's, &'static Children>,
    entities: &'w Entities,
    ancestors: AncestorStateQuery<'w, 's>,
    orders: Query<'w, 's, &'static GlobalRenderOrder2d, With<RenderOrder2d>>,
}

impl PickHierarchy<'_, '_> {
    pub(super) fn builder() -> impl SystemParamBuilder<PickHierarchy<'static, 'static>> + Send + Sync
    {
        PickHierarchyBuilder {
            entities: ParamBuilder,
            parents: origin::structural(),
            children: origin::structural(),
            ancestors: origin::structural(),
            orders: origin::structural(),
        }
    }
}

/// Structural traversal ignores candidate filters. Disabled display objects are
/// still excluded by the caller's separate sprite queries.
pub(super) trait Hierarchy {
    fn depth_bound(&self) -> usize;
    fn parent(&self, entity: Entity) -> Option<Entity>;
    fn children(&self, entity: Entity) -> Option<&Children>;
    fn order(&self, entity: Entity) -> Option<GlobalRenderOrder2d>;
    fn masks(&self, entity: Entity) -> Option<MaskNode<'_>>;

    fn path(&self, index: &mut PainterHierarchyIndex, entity: Entity) -> (u32, Vec<usize>) {
        let mut path = Vec::new();
        let root = index.root_with(
            entity,
            &mut path,
            self.depth_bound(),
            |e| self.parent(e),
            |e| self.children(e),
        );
        (root, path)
    }

    fn scene_order(&self, entity: Entity) -> GlobalRenderOrder2d {
        let mut current = entity;
        for _ in 0..self.depth_bound() {
            if let Some(order) = self.order(current) {
                return if current == entity {
                    order
                } else {
                    GlobalRenderOrder2d {
                        sub_order: order.sub_order,
                        ..Default::default()
                    }
                };
            }
            let Some(parent) = self.parent(current) else {
                break;
            };
            current = parent;
        }
        Default::default()
    }

    fn visit_masks(
        &self,
        entity: Entity,
        mut visit: impl FnMut(Entity, ClipMask2d, &GlobalTransform) -> bool,
    ) -> bool {
        let mut current = entity;
        for _ in 0..self.depth_bound() {
            if let Some((clip, group, global)) = self.masks(current) {
                let rect = group
                    .and_then(|group| group.clip_rect)
                    .map(|size| ClipMask2d {
                        size,
                        corner_radius: 0.,
                        inverted: false,
                    });
                for mask in clip.copied().into_iter().chain(rect) {
                    if !visit(current, mask, global) {
                        return false;
                    }
                }
            }
            let Some(parent) = self.parent(current) else {
                break;
            };
            current = parent;
        }
        true
    }
}

type MaskNode<'a> = (
    Option<&'a ClipMask2d>,
    Option<&'a CanvasGroup2d>,
    &'a GlobalTransform,
);
impl Hierarchy for World {
    fn depth_bound(&self) -> usize {
        self.entities().len() as usize
    }

    fn parent(&self, e: Entity) -> Option<Entity> {
        self.get::<ChildOf>(e).map(ChildOf::parent)
    }

    fn children(&self, e: Entity) -> Option<&Children> {
        self.get(e)
    }

    fn order(&self, e: Entity) -> Option<GlobalRenderOrder2d> {
        self.get::<RenderOrder2d>(e)?;
        self.get(e).copied()
    }

    fn masks(&self, e: Entity) -> Option<MaskNode<'_>> {
        Some((self.get(e), self.get(e), self.get(e)?))
    }
}

impl Hierarchy for PickHierarchy<'_, '_> {
    fn depth_bound(&self) -> usize {
        self.entities.len() as usize
    }

    fn parent(&self, e: Entity) -> Option<Entity> {
        self.parents.get(e).ok().map(ChildOf::parent)
    }

    fn children(&self, e: Entity) -> Option<&Children> {
        self.children.get(e).ok()
    }

    fn order(&self, e: Entity) -> Option<GlobalRenderOrder2d> {
        self.orders.get(e).ok().copied()
    }

    fn masks(&self, e: Entity) -> Option<MaskNode<'_>> {
        let (clip, group, global) = self.ancestors.get(e).ok()?;
        Some((clip, group, global?))
    }
}

pub(super) fn visible_on(
    layers: RenderLayers,
    visibility: Option<&InheritedVisibility>,
    mask: Option<&RenderLayers>,
) -> bool {
    visibility.is_none_or(|v| v.get()) && layers.intersects(mask.copied().unwrap_or_default())
}
