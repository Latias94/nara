use nara_core::source::AssetRef;
use nara_ecs::Component;
use nara_reflect::Schema;

#[derive(Component, Schema)]
#[schema(
    id = "nara.test.AssetDemandString",
    version = 1,
    alias = "Asset demand string",
    component_capabilities(scene),
    field_capabilities(scene, asset_ref)
)]
struct AssetDemandString {
    #[schema(id = "target", alias = "Target", asset_demand = "deferred")]
    target: AssetRef,
}

fn main() {}
