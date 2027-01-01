//! Reusable shapes, material palette and parent-relative modeling helpers.

use crate::DemoResult;
use nara::prelude::*;
use std::sync::Arc;

pub(super) struct Shapes {
    pub(super) cube: Arc<MeshAsset>,
    pub(super) sphere: Arc<MeshAsset>,
    pub(super) cylinder: Arc<MeshAsset>,
}

impl Shapes {
    pub(super) fn new() -> DemoResult<Self> {
        Ok(Self {
            cube: geometry::cuboid(Vec3::ONE)?,
            sphere: geometry::sphere(1.0, 16, 12)?,
            cylinder: geometry::cylinder(1.0, 1.0, 16)?,
        })
    }
}

pub(super) struct Palette {
    pub(super) plaster: StandardMaterial,
    pub(super) timber: StandardMaterial,
    pub(super) cedar: StandardMaterial,
    pub(super) roof: StandardMaterial,
    pub(super) roof_ridge: StandardMaterial,
    pub(super) stone: StandardMaterial,
    pub(super) porcelain: StandardMaterial,
    pub(super) metal: StandardMaterial,
    pub(super) rubber: StandardMaterial,
    pub(super) shoji: StandardMaterial,
    pub(super) lantern: StandardMaterial,
    pub(super) red: StandardMaterial,
    pub(super) green: StandardMaterial,
    pub(super) sky_blue: StandardMaterial,
    pub(super) trousers: StandardMaterial,
    pub(super) straw: StandardMaterial,
    pub(super) skin: StandardMaterial,
    pub(super) cream: StandardMaterial,
}

impl Palette {
    pub(super) fn new() -> Self {
        let matte = |hex| StandardMaterial::matte(Color::from_hex(hex), 0.79);
        Self {
            plaster: matte(0xe6c69c),
            timber: matte(0x654033),
            cedar: matte(0xa97850),
            roof: StandardMaterial::from_color(Color::from_hex(0x243649))
                .roughness(0.61)
                .metallic(0.04),
            roof_ridge: StandardMaterial::from_color(Color::from_hex(0x3d5970))
                .roughness(0.53)
                .metallic(0.04),
            stone: matte(0x928979),
            porcelain: matte(0xece2c9),
            metal: StandardMaterial::from_color(Color::from_hex(0x666461))
                .roughness(0.40)
                .metallic(0.60),
            rubber: matte(0x252631),
            shoji: StandardMaterial::matte(Color::from_hex(0xf7d5a2), 0.63)
                .emissive(Vec3::new(0.52, 0.234, 0.071)),
            lantern: StandardMaterial::matte(Color::from_hex(0xffbb5c), 0.42)
                .emissive(Vec3::new(4.25, 1.52, 0.26)),
            red: StandardMaterial::from_color(Color::from_hex(0xbc3533))
                .roughness(0.49)
                .metallic(0.10),
            green: matte(0x326d66),
            sky_blue: matte(0x599edb),
            trousers: matte(0x394861),
            straw: matte(0xe7bf6f),
            skin: matte(0xd7986d),
            cream: matte(0xfbebc8),
        }
    }
}

pub(super) struct Group<'a> {
    pub(super) world: &'a mut World,
    pub(super) shapes: &'a Shapes,
    pub(super) parent: Entity,
    pub(super) mobility: ShadowMobility3d,
}

impl<'a> Group<'a> {
    pub(super) fn new(
        world: &'a mut World,
        shapes: &'a Shapes,
        name: &'static str,
        position: Vec3,
    ) -> Self {
        let parent = world
            .spawn((Name::new(name), Transform::from_translation(position)))
            .id();
        Self {
            world,
            shapes,
            parent,
            mobility: ShadowMobility3d::Static,
        }
    }

    pub(super) fn mesh(
        &mut self,
        mesh: Arc<MeshAsset>,
        material: &StandardMaterial,
        transform: Transform,
    ) -> Entity {
        self.world
            .spawn((
                ChildOf(self.parent),
                Mesh3d::from_mesh(mesh),
                self.mobility,
                material.clone(),
                transform,
            ))
            .id()
    }

    pub(super) fn block(&mut self, p: Vec3, size: Vec3, material: &StandardMaterial) -> Entity {
        self.mesh(
            self.shapes.cube.clone(),
            material,
            local_pose(p, Quat::IDENTITY, size),
        )
    }

    pub(super) fn ellipsoid(
        &mut self,
        p: Vec3,
        radii: Vec3,
        material: &StandardMaterial,
    ) -> Entity {
        self.mesh(
            self.shapes.sphere.clone(),
            material,
            local_pose(p, Quat::IDENTITY, radii),
        )
    }

    pub(super) fn column(
        &mut self,
        p: Vec3,
        radius: f32,
        height: f32,
        material: &StandardMaterial,
    ) -> Entity {
        self.mesh(
            self.shapes.cylinder.clone(),
            material,
            local_pose(p, Quat::IDENTITY, Vec3::new(radius, height, radius)),
        )
    }

    pub(super) fn strut(
        &mut self,
        a: Vec3,
        b: Vec3,
        radius: f32,
        material: &StandardMaterial,
    ) -> Entity {
        self.mesh(
            self.shapes.cylinder.clone(),
            material,
            span(a, b, radius, radius),
        )
    }

    pub(super) fn beam(
        &mut self,
        a: Vec3,
        b: Vec3,
        width: f32,
        material: &StandardMaterial,
    ) -> Entity {
        self.mesh(self.shapes.cube.clone(), material, span(a, b, width, width))
    }
}

pub(super) fn local_pose(translation: Vec3, rotation: Quat, scale: Vec3) -> Transform {
    Transform {
        translation,
        rotation,
        scale,
    }
}

pub(super) fn span(a: Vec3, b: Vec3, width: f32, depth: f32) -> Transform {
    let axis = b - a;
    local_pose(
        (a + b) * 0.5,
        Quat::from_rotation_arc(Vec3::Y, axis.normalize()),
        Vec3::new(width, axis.length(), depth),
    )
}
