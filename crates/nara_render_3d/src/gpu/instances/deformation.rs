//! Resolve skin palettes, morph weights and deformed bounds during extraction.

use super::*;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Deformation {
    pub(super) skin_offset: u32,
    pub(super) skin_count: u32,
    pub(super) winding: SkinWinding,
    pub(super) morph: [u32; 4],
    pub(super) bounds: Option<Aabb3d>,
}

pub(super) fn has_deformation(mesh: &MeshAsset) -> bool {
    mesh.attributes().skin.is_some() || !mesh.default_morph_weights().is_empty()
}

impl InstanceTable {
    pub(super) fn prepare_deformation(
        &mut self,
        world: &World,
        entity: EntityRef<'_>,
        mesh: &MeshKey,
        world_from_host: Affine3A,
    ) -> Result<Deformation, &'static str> {
        const CAPACITY: &str = "3D skin palette";
        if !self.deformed_meshes.contains(mesh) {
            self.deformed_meshes.insert(mesh.clone());
        }
        let skin = mesh.0.attributes().skin.as_deref();
        let palette = if skin.is_none() {
            &[][..]
        } else if let Some(binding) = entity.get::<MeshSkin3d>() {
            if let Some(host_from_world) = Mat4::from(world_from_host).try_inverse() {
                nara_render_data_3d::skinning::write_presentation_palette(
                    binding,
                    world,
                    host_from_world,
                    &mut self.skin_palette,
                );
                self.skin_palette.as_slice()
            } else {
                &[]
            }
        } else {
            entity
                .get::<SkinnedMesh>()
                .map(SkinnedMesh::joint_matrices)
                .unwrap_or_default()
        };
        let weights = entity.get::<MorphWeights3d>().or_else(|| {
            let source = entity.get::<ModelMorphWeights>()?;
            world.get::<MorphWeights3d>(source.0)
        });
        let (morph, local_bounds) = self.morph.append(
            mesh,
            weights.map_or(&[], |weights| weights.weights.as_slice()),
        );
        let winding = match skin {
            Some(skin) if mesh.0.topology() == MeshTopology::TriangleList => {
                SkinWinding::from_palette(palette, || {
                    self.skin_joint_ranges
                        .entry(mesh.clone())
                        .or_insert_with(|| skin_joint_range(skin))
                        .clone()
                })
            }
            _ => SkinWinding::Positive,
        };
        let palette = match winding {
            SkinWinding::UniformReflection(joint) => std::slice::from_ref(&palette[joint]),
            _ => palette,
        };
        let skin_offset = if palette.is_empty() {
            0
        } else {
            u32::try_from(self.joints.len()).map_err(|_| CAPACITY)?
        };
        let skin_count = u32::try_from(palette.len()).map_err(|_| CAPACITY)?;
        skin_offset.checked_add(skin_count).ok_or(CAPACITY)?;
        self.joints
            .try_reserve(palette.len())
            .map_err(|_| CAPACITY)?;
        self.joints
            .extend(palette.iter().map(Mat4::to_cols_array_2d));
        let bounds = if palette.is_empty() {
            local_bounds
        } else {
            local_bounds.and_then(|bounds| skinned_bounds(bounds, Affine3A::IDENTITY, palette))
        };
        Ok(Deformation {
            skin_offset,
            skin_count,
            winding,
            morph,
            bounds,
        })
    }
}
