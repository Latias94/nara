use nara_scene::WorldOriginOffset3d;
#[derive(Clone, Copy, Default)]
pub(crate) struct WorldCoordResolver {
    pub offset: [f64; 3],
}
impl WorldCoordResolver {
    pub fn new(offset: [f64; 3], exempt: bool) -> Self {
        Self {
            offset: if exempt { [0.; 3] } else { offset },
        }
    }
    #[cfg(feature = "render")]
    pub fn entity(world: &nara_ecs::World, entity: nara_ecs::Entity) -> Self {
        Self::new(
            world
                .get_resource::<WorldOriginOffset3d>()
                .copied()
                .unwrap_or_default()
                .accumulated_offset,
            nara_scene::spatial::is_origin_exempt(world, entity),
        )
    }
    #[cfg(any(feature = "render", feature = "physics"))]
    pub fn absolute(self, local: nara_core::Vec3) -> [f64; 3] {
        std::array::from_fn(|i| self.offset[i] + f64::from(local[i]))
    }
    pub fn origin(self) -> WorldOriginOffset3d {
        WorldOriginOffset3d {
            accumulated_offset: self.offset,
            ..Default::default()
        }
    }
}
