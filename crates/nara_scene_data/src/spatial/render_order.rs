use nara_ecs::{
    Component, Resource,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};

#[derive(Resource)]
pub(super) struct ActiveRenderOrders(pub(super) usize);

fn order_added(mut world: DeferredWorld<'_>, _: HookContext) {
    if let Some(mut count) = world.get_resource_mut::<ActiveRenderOrders>() {
        count.0 += 1;
    }
}

fn order_removed(mut world: DeferredWorld<'_>, _: HookContext) {
    if let Some(mut count) = world.get_resource_mut::<ActiveRenderOrders>() {
        count.0 = count.0.saturating_sub(1);
    }
}

/// Optional local painter order. Only `sub_order` is inherited additively.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick, on_add = order_added, on_remove = order_removed)]
#[require(GlobalRenderOrder2d)]
#[cfg_attr(
    feature = "schema",
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.RenderOrder2d",
        version = 1,
        default,
        authoring_initial,
        component_capabilities(scene, inspect, edit),
        field_capabilities(scene, inspect, edit)
    )
)]
pub struct RenderOrder2d {
    pub layer: i32,
    pub sub_order: f32,
    pub y_sort_offset: Option<f32>,
    pub sort_group: Option<i32>,
}

/// Published order for an entity with a local painter-order component.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
#[component(summary_tick)]
pub struct GlobalRenderOrder2d {
    pub layer: i32,
    pub sub_order: f32,
    pub y_sort_offset: Option<f32>,
    pub sort_group: Option<i32>,
}
