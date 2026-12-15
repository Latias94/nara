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

            #[must_use]
            pub const fn from_memberships(memberships: CollisionLayerMask) -> Self {
                Self {
                    memberships,
                    ..Self::ALL
                }
            }

            #[must_use]
            pub const fn with_filters(mut self, filters: CollisionLayerMask) -> Self {
                self.filters = filters;
                self
            }

            #[must_use]
            pub const fn interacts_with(self, other: Self) -> bool {
                self.memberships.intersects(other.filters)
                    && other.memberships.intersects(self.filters)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_groups_require_both_filters_to_accept_the_other_membership() {
        let actor = CollisionLayerMask(1);
        let terrain = CollisionLayerMask(2);
        let actor_2d = CollisionGroups2d::from_memberships(actor).with_filters(terrain);
        let terrain_2d = CollisionGroups2d::from_memberships(terrain);
        assert!(actor_2d.interacts_with(terrain_2d));
        assert!(!actor_2d.interacts_with(terrain_2d.with_filters(terrain)));
        let actor_3d = CollisionGroups3d::from_memberships(actor).with_filters(terrain);
        let terrain_3d = CollisionGroups3d::from_memberships(terrain);
        assert!(terrain_3d.interacts_with(actor_3d));
        assert!(!terrain_3d.with_filters(terrain).interacts_with(actor_3d));
    }
}
