use bevy_ecs::component::Component;

/// Per-instance weights for a 3D mesh's morph targets. Put these on a mesh entity or its model node.
#[derive(Component, Clone, Debug, Default, PartialEq)]
#[cfg_attr(
    any(feature = "authoring", feature = "cooked"),
    derive(nara_reflect::Schema),
    schema(
        crate = "nara_reflect",
        id = "nara.MorphWeights3d",
        version = 1,
        default,
        alias = "Morph Weights 3D",
        component_capabilities(scene, inspect, edit),
        field_capabilities(scene, inspect, edit)
    )
)]
#[component(summary_tick)]
pub struct MorphWeights3d {
    /// One weight per target in mesh order. An omitted or nonfinite weight uses the mesh default.
    /// Initialize the list before playing indexed tracks.
    pub weights: Vec<f32>,
}
