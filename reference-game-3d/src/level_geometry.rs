use std::fmt::Write as _;

use nara::{
    core::Vec3,
    ecs::{Entity, World},
    nav::{NavAreaId, OffMeshLink3d},
    physics3d::{Collider3d, CollisionGroups3d},
    scene::spatial::Transform3d,
};

/// Tag identifying the security doorway off-mesh link in cooked vault navmeshes.
pub(crate) const SECURITY_DOOR_LINK_TAG: u32 = 101;

/// World-space center of the hinged/interlocked security door leaf when closed.
pub(crate) const GATE_CENTER: Vec3 = Vec3::new(0.0, 1.10, -2.20);
/// Half extents of the security door leaf cuboid.
pub(crate) const GATE_HALF: Vec3 = Vec3::new(1.22, 1.075, 0.105);
/// Fixed world-space hinge pivot on the west edge of the security doorway.
pub(crate) const GATE_HINGE_PIVOT: Vec3 =
    Vec3::new(GATE_CENTER.x - GATE_HALF.x, GATE_CENTER.y, GATE_CENTER.z);

/// Axis-aligned cuboid descriptor shared across rendering, physics, and navmesh baking.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StaticCuboid {
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) name: &'static str,
    pub(crate) center: Vec3,
    pub(crate) half_extents: Vec3,
}

impl StaticCuboid {
    #[must_use]
    pub(crate) const fn new(name: &'static str, center: Vec3, half_extents: Vec3) -> Self {
        Self {
            name,
            center,
            half_extents,
        }
    }
}

/// Authored off-mesh link specification connecting two disconnected walkable chambers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DoorwayLinkSpec {
    pub(crate) start: Vec3,
    pub(crate) end: Vec3,
    pub(crate) bidirectional: bool,
    pub(crate) cost_multiplier: f32,
    pub(crate) area: u8,
    pub(crate) tag: u32,
    pub(crate) max_snap_distance: f32,
}

impl DoorwayLinkSpec {
    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) const fn to_off_mesh_link(self) -> OffMeshLink3d {
        OffMeshLink3d {
            start: self.start,
            end: self.end,
            bidirectional: self.bidirectional,
            cost_multiplier: self.cost_multiplier,
            area: NavAreaId(self.area),
            tag: self.tag,
        }
    }
}

/// Navigation bake envelope parameters for `vault.nav3d.ron`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct VaultNavSettings {
    pub(crate) agent_radius: f32,
    pub(crate) agent_height: f32,
    pub(crate) max_step_height: f32,
}

/// Single source of truth for Relay Vault's static floor, ridge, perimeter/partition walls,
/// doorway navmesh threshold seal, and gated doorway off-mesh link.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct VaultLevelGeometry {
    pub(crate) floor: StaticCuboid,
    pub(crate) ridge: StaticCuboid,
    pub(crate) walls: [StaticCuboid; 6],
    /// Navmesh-bake-only threshold barrier across the security doorway so static baking
    /// never bridges `z = -2.20` with a continuous walkable polygon. Runtime physics uses
    /// the dynamic security gate leaf instead of this static barrier.
    pub(crate) nav_doorway_seal: StaticCuboid,
    pub(crate) security_door_link: DoorwayLinkSpec,
    pub(crate) nav_settings: VaultNavSettings,
}

pub(crate) const VAULT_GEOMETRY: VaultLevelGeometry = VaultLevelGeometry {
    floor: StaticCuboid::new(
        "floor",
        Vec3::new(0.0, -0.20, 0.0),
        Vec3::new(3.60, 0.20, 6.50),
    ),
    ridge: StaticCuboid::new(
        "ridge",
        Vec3::new(0.0, 0.22, 2.30),
        Vec3::new(3.43, 0.22, 0.32),
    ),
    walls: [
        StaticCuboid::new(
            "west_wall",
            Vec3::new(-3.50, 0.76, 0.0),
            Vec3::new(0.12, 0.76, 6.50),
        ),
        StaticCuboid::new(
            "east_wall",
            Vec3::new(3.50, 0.76, 0.0),
            Vec3::new(0.12, 0.76, 6.50),
        ),
        StaticCuboid::new(
            "south_wall",
            Vec3::new(0.0, 0.76, 6.40),
            Vec3::new(3.60, 0.76, 0.10),
        ),
        StaticCuboid::new(
            "north_wall",
            Vec3::new(0.0, 0.76, -6.40),
            Vec3::new(3.60, 0.76, 0.10),
        ),
        StaticCuboid::new(
            "partition_west",
            Vec3::new(-2.47, 1.10, GATE_CENTER.z),
            Vec3::new(1.13, 1.10, 0.14),
        ),
        StaticCuboid::new(
            "partition_east",
            Vec3::new(2.47, 1.10, GATE_CENTER.z),
            Vec3::new(1.13, 1.10, 0.14),
        ),
    ],
    nav_doorway_seal: StaticCuboid::new(
        "nav_doorway_seal",
        Vec3::new(0.0, 1.10, GATE_CENTER.z),
        Vec3::new(1.40, 1.10, 0.14),
    ),
    security_door_link: DoorwayLinkSpec {
        start: Vec3::new(0.0, 0.0, -1.45),
        end: Vec3::new(0.0, 0.0, -2.95),
        bidirectional: true,
        cost_multiplier: 1.0,
        area: 0,
        tag: SECURITY_DOOR_LINK_TAG,
        max_snap_distance: 0.5,
    },
    nav_settings: VaultNavSettings {
        agent_radius: 0.24,
        agent_height: 0.72,
        max_step_height: 0.16,
    },
};

impl VaultLevelGeometry {
    #[must_use]
    pub(crate) const fn canonical() -> Self {
        VAULT_GEOMETRY
    }

    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn with_moved_wall(&self, wall_index: usize, center: Vec3) -> Self {
        let mut next = self.clone();
        next.walls[wall_index].center = center;
        next
    }

    /// Returns the static floor, ridge, 6 walls, and doorway nav threshold seal in recipe order.
    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) const fn nav_bake_cuboids(&self) -> [StaticCuboid; 9] {
        [
            self.floor,
            self.ridge,
            self.walls[0],
            self.walls[1],
            self.walls[2],
            self.walls[3],
            self.walls[4],
            self.walls[5],
            self.nav_doorway_seal,
        ]
    }

    /// Spawns the canonical static physics colliders for floor (TriMesh), ridge (ConvexHull),
    /// and the 6 perimeter/partition walls (Cuboid). Returns `[floor, ridge, wall_0..wall_5]`.
    pub(crate) fn spawn_physics(
        &self,
        world: &mut World,
        solid_groups: CollisionGroups3d,
    ) -> [Entity; 8] {
        let Vec3 { x, y, z } = self.floor.half_extents;
        let floor = world
            .spawn((
                Collider3d::TriMesh {
                    vertices: [
                        Vec3::new(-x, y, -z),
                        Vec3::new(x, y, -z),
                        Vec3::new(x, y, z),
                        Vec3::new(-x, y, z),
                    ]
                    .into(),
                    indices: [[0, 2, 1], [0, 3, 2]].into(),
                },
                Transform3d::from_translation(self.floor.center),
                solid_groups,
            ))
            .id();

        let ridge_points = [
            Vec3::new(-1.0, -1.0, -1.0),
            Vec3::new(1.0, -1.0, -1.0),
            Vec3::new(-1.0, 1.0, -1.0),
            Vec3::new(1.0, 1.0, -1.0),
            Vec3::new(-1.0, -1.0, 1.0),
            Vec3::new(1.0, -1.0, 1.0),
            Vec3::new(-1.0, 1.0, 1.0),
            Vec3::new(1.0, 1.0, 1.0),
        ]
        .map(|corner| corner * self.ridge.half_extents);
        let ridge = world
            .spawn((
                Collider3d::ConvexHull {
                    points: ridge_points.into(),
                },
                Transform3d::from_translation(self.ridge.center),
                solid_groups,
            ))
            .id();

        let walls = self.walls.map(|wall| {
            world
                .spawn((
                    Collider3d::Cuboid {
                        half_extents: wall.half_extents,
                    },
                    Transform3d::from_translation(wall.center),
                    solid_groups,
                ))
                .id()
        });

        [
            floor, ridge, walls[0], walls[1], walls[2], walls[3], walls[4], walls[5],
        ]
    }

    /// Formats the canonical `.nav3d.ron` recipe directly from this single geometry definition.
    #[must_use]
    #[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
    pub(crate) fn to_nav_recipe_ron(&self, scenes: &[&str]) -> String {
        let mut out = String::new();
        out.push_str("(\n");
        let _ = writeln!(
            out,
            "    settings: (agent_radius: {}, agent_height: {}, max_step_height: {}),",
            fmt_f32(self.nav_settings.agent_radius),
            fmt_f32(self.nav_settings.agent_height),
            fmt_f32(self.nav_settings.max_step_height),
        );
        out.push_str("    scenes: [");
        for (index, scene) in scenes.iter().enumerate() {
            if index > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "\"{scene}\"");
        }
        out.push_str("],\n");
        out.push_str("    geometry: [\n");
        out.push_str(
            "        // Single-source static deck, ridge, perimeter, partition, and doorway nav seal.\n",
        );
        for cuboid in self.nav_bake_cuboids() {
            let _ = writeln!(
                out,
                "        Cuboid(center: {}, half_extents: {}),",
                fmt_vec3(cuboid.center),
                fmt_vec3(cuboid.half_extents),
            );
        }
        out.push_str("    ],\n");
        out.push_str("    off_mesh_links: [\n");
        let link = self.security_door_link;
        out.push_str("        (\n");
        let _ = writeln!(out, "            start: {},", fmt_vec3(link.start));
        let _ = writeln!(out, "            end: {},", fmt_vec3(link.end));
        let _ = writeln!(out, "            bidirectional: {},", link.bidirectional);
        let _ = writeln!(
            out,
            "            cost_multiplier: {},",
            fmt_f32(link.cost_multiplier)
        );
        let _ = writeln!(out, "            area: {},", link.area);
        let _ = writeln!(out, "            tag: {},", link.tag);
        let _ = writeln!(
            out,
            "            max_snap_distance: {},",
            fmt_f32(link.max_snap_distance)
        );
        out.push_str("        ),\n");
        out.push_str("    ],\n");
        out.push_str(")\n");
        out
    }
}

#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
fn fmt_f32(value: f32) -> String {
    let value = if value == 0.0 { 0.0 } else { value };
    let text = format!("{value:.2}");
    if text == "0.00" {
        "0.0".to_owned()
    } else {
        text
    }
}

#[cfg_attr(any(not(test), target_arch = "wasm32"), allow(dead_code))]
fn fmt_vec3(value: Vec3) -> String {
    format!(
        "({}, {}, {})",
        fmt_f32(value.x),
        fmt_f32(value.y),
        fmt_f32(value.z)
    )
}
