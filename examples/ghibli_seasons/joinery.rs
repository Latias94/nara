//! Batch by finish and rigid body. Coordinates for lathed pieces run from foot to crown.
use crate::{
    DemoResult,
    materials::{
        Finish::{self, *},
        dress,
    },
    world_layout::*,
};
use nara::{
    asset::model::{AuxVertexStream3d, MeshAsset, MeshAttributes, MeshAuxVertex},
    prelude::*,
    render_data::geometry::{self, MeshBuilder3d},
};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Default)]
pub(super) struct Model(BTreeMap<Finish, MeshBuilder3d>);
impl Model {
    pub fn add(
        &mut self,
        k: Finish,
        mesh: &MeshAsset,
        p: Vec3,
        q: Quat,
        scale: Vec3,
    ) -> DemoResult<()> {
        self.0.entry(k).or_default().add_mesh(
            mesh,
            Affine3A::from_scale_rotation_translation(scale, q, p),
            0,
        )?;
        Ok(())
    }
    pub fn block(&mut self, k: Finish, p: Vec3, size: Vec3) -> DemoResult<()> {
        self.rotated(k, p, size, Quat::IDENTITY)
    }
    pub fn rotated(&mut self, k: Finish, p: Vec3, size: Vec3, q: Quat) -> DemoResult<()> {
        let edge = (0.095 * size.min_element()).min(if k == Granite { 0.061 } else { 0.025 });
        let mesh = geometry::beveled_box(size, if edge < 0.007 { 0.0 } else { edge })?;
        // Give every face metre-scaled grain. Use the longest axis lying in the face for U.
        let mut attr = mesh.attributes().clone();
        let normals = attr.normals.as_ref().unwrap();
        attr.tex_coords_0 = Some(
            mesh.positions()
                .iter()
                .zip(normals)
                .map(|(&pos, &n)| {
                    let dims = size * (Vec3::ONE - n.abs());
                    let axis = if dims.x >= dims.y && dims.x >= dims.z {
                        Vec3::X
                    } else if dims.y >= dims.z {
                        Vec3::Y
                    } else {
                        Vec3::Z
                    };
                    let b = n.cross(axis).normalize_or(Vec3::Y);
                    Vec2::new(pos.dot(b.cross(n)), pos.dot(b))
                        / if k == Granite { 1.75 } else { 1.28 }
                        + Vec2::splat(p.dot(Vec3::new(0.57, 0.23, 0.38)).fract())
                })
                .collect(),
        );
        attr.tangents = None;
        let wood = MeshAsset::new(
            mesh.positions().to_vec(),
            mesh.indices().iter().collect(),
            attr,
        )?;
        self.add(k, &wood, p, q, Vec3::ONE)
    }
    pub fn beam(&mut self, k: Finish, a: Vec3, b: Vec3, width: f32, depth: f32) -> DemoResult<()> {
        let delta = b - a;
        self.rotated(
            k,
            (a + b) * 0.5,
            Vec3::new(width, delta.length(), depth),
            Quat::from_rotation_arc(Vec3::Y, delta.normalize()),
        )
    }
    pub fn rod(&mut self, k: Finish, a: Vec3, b: Vec3, r: f32) -> DemoResult<()> {
        let delta = b - a;
        let mesh = geometry::cylinder(r, delta.length(), if r < 0.05 { 8 } else { 16 })?;
        self.add(
            k,
            &mesh,
            (a + b) * 0.5,
            Quat::from_rotation_arc(Vec3::Y, delta.normalize()),
            Vec3::ONE,
        )
    }
    pub fn turned(&mut self, k: Finish, p: Vec3, profile: &[(f32, f32)]) -> DemoResult<()> {
        let shape: Vec<_> = profile.iter().map(|&(r, y)| Vec2::new(r, y)).collect();
        let mesh = geometry::lathe(&shape, 20)?;
        self.add(k, &mesh, p, Quat::IDENTITY, Vec3::ONE)
    }
    pub fn panel(
        &mut self,
        k: Finish,
        steps: [usize; 2],
        uv: Vec2,
        f: impl Fn(f32, f32) -> Vec3,
    ) -> DemoResult<()> {
        let [nx, ny] = steps;
        let mut positions = Vec::new();
        let mut coords = Vec::new();
        let mut triangles = Vec::new();
        let stride = nx as u32 + 1;
        for j in 0..=ny {
            for i in 0..=nx {
                let (s, t) = (i as f32 / nx as f32, j as f32 / ny as f32);
                let a = positions.len() as u32;
                positions.push(f(s, t));
                coords.push(Vec2::new(s, t) * uv);
                if i < nx && j < ny {
                    triangles.extend([a, a + 1, a + stride, a + stride, a + 1, a + stride + 1]);
                }
            }
        }
        let panel = MeshAsset::new(
            positions,
            triangles,
            MeshAttributes {
                tex_coords_0: Some(coords),
                ..Default::default()
            },
        )?;
        self.add(k, &panel, Vec3::ZERO, Quat::IDENTITY, Vec3::ONE)
    }
    pub fn finish(self, world: &mut World, parent: Option<Entity>) -> DemoResult<()> {
        for (k, builder) in self.0 {
            let mesh = builder.build()?;
            let mut attr = mesh.attributes().clone();
            let normals = attr.normals.as_ref().unwrap();
            let mut colors = Vec::new();
            let mut coords = Vec::new();
            let mut aux = AuxVertexStream3d::default();
            for (i, (&p, &n)) in mesh.positions().iter().zip(normals).enumerate() {
                let uv = attr.tex_coords_0.as_ref().unwrap()[i];
                let freedom = match k {
                    Sheet => 1.0,
                    Lantern => 0.08,
                    _ => 0.0,
                };
                let porch =
                    (p.x - MILL_XZ.x).abs() < 6.3 && (p.z - MILL_XZ.y).abs() < 5.45 && p.y < 7.6;
                let shed = (p.x - DRYING_SHED_XZ.x).abs() < 4.6
                    && (p.z - DRYING_SHED_XZ.y).abs() < 2.7
                    && p.y < 4.9;
                let exposure = if parent.is_none() && (porch || shed) && k != Tile {
                    0.09
                } else {
                    1.0
                };
                let ao = 0.84 + 0.12 * n.y + 0.04 * (p.x * 1.9 + p.z).cos();
                colors.push(Vec4::new(
                    if matches!(k, Sheet | Lantern | Shoji) {
                        freedom
                    } else {
                        ao
                    },
                    exposure,
                    f32::from(parent.is_some()),
                    1.0,
                ));
                coords.push(Vec2::new(p.x + p.y * 0.23, p.z) * 0.125);
                // Keep underside vertices stationary so the tile's lip thickens under snow.
                aux.push(MeshAuxVertex {
                    geo_normal: n.to_array(),
                    thickness: 0.52,
                    wind_bend_weight: freedom * uv.y.clamp(0.0, 1.0),
                    accumulation_weight: if k == Eave {
                        1.0 - uv.y
                    } else {
                        exposure * smoothstep(0.0, 0.52, n.y)
                    },
                    ..Default::default()
                });
            }
            attr.tex_coords_1 = Some(coords);
            attr.colors = Some(colors);
            let mesh = MeshAsset::new(
                mesh.positions().to_vec(),
                mesh.indices().iter().collect(),
                attr,
            )?
            .with_aux(Some(aux))?;
            let mut e = world.spawn(Mesh3d::from(Arc::new(mesh)));
            if let Some(parent) = parent {
                e.insert(ChildOf(parent));
            }
            let id = e.id();
            dress(world, id, k);
        }
        Ok(())
    }
}
