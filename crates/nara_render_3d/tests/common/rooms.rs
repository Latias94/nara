use nara_core::{Aabb3d, Vec3};
use nara_ecs::World;
use nara_render_3d::{PortalLink3d, PortalRoom3d, PortalRoomId, PortalVisibilityConfig};
pub(super) fn rooms(world: &mut World) -> nara_ecs::Entity {
    world.insert_resource(PortalVisibilityConfig);
    for i in [0, 1] {
        world.spawn(PortalRoom3d {
            id: PortalRoomId(i),
            bounds: Aabb3d::from_center_half_extents(
                Vec3::NEG_Z * (4. * i as f32),
                Vec3::splat(2.),
            )
            .unwrap(),
        });
    }
    world
        .spawn(PortalLink3d {
            from: PortalRoomId(0),
            to: PortalRoomId(1),
            corners: [(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)]
                .map(|(x, y)| Vec3::new(x, y, -2.)),
            open: false,
            two_way: true,
        })
        .id()
}
