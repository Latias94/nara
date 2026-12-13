use nara_ecs::Component;
use nara_reflect::Schema;

pub use nara_core::CollisionLayerMask;

macro_rules! collision_groups {
    ($name:ident, $id:literal, $alias:literal) => {
        /// Layer membership and bilateral interaction masks for a collider.
        /// A collider without this component uses [`Self::ALL`].
        #[derive(Component, Schema, Clone, Copy, Debug, PartialEq, Eq)]
        #[component(summary_tick)]
        #[schema(id = $id, alias = $alias)]
        #[schema(version = 1, group = "Physics", default, authoring_initial)]
        pub struct $name {
            /// Layers this collider belongs to, one bit per layer.
            pub memberships: CollisionLayerMask,
            /// Layers this collider accepts, one bit per layer.
            pub filters: CollisionLayerMask,
        }

        impl $name {
            /// Participates in and accepts every layer.
            pub const ALL: Self = Self::new(u32::MAX, u32::MAX);

            #[must_use]
            pub const fn new(memberships: u32, filters: u32) -> Self {
                Self {
                    memberships: CollisionLayerMask(memberships),
                    filters: CollisionLayerMask(filters),
                }
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self::ALL
            }
        }
    };
}

collision_groups!(
    CollisionGroups2d,
    "nara.CollisionGroups2d",
    "Collision Groups 2D"
);
collision_groups!(
    CollisionGroups3d,
    "nara.CollisionGroups3d",
    "Collision Groups 3D"
);
