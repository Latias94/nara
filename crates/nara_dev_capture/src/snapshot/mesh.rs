use super::*;
use nara_animation::MeshSkin3d;
use nara_asset::{
    AssetResolver,
    model::{Material3dDescriptor, MeshAsset, MeshTopology, TextureUvSet},
};
use nara_render_3d::{Mesh3d, StandardMaterial};
use nara_render_data::MultiMesh3d;

impl Source<'_> {
    pub(super) fn meshes(&self, out: &mut Vec<Draw>, images: &mut Images) {
        let world = self.world;
        let material = world.get::<StandardMaterial>(self.entity).map(|m| &m.0);
        let mut palette = Vec::new();
        if let Some(skin) = world.get::<MeshSkin3d>(self.entity) {
            skin.write_palette(world, self.model.inverse(), &mut palette);
        }
        let single = world.get::<Mesh3d>(self.entity).map(|m| &m.0);
        let multi = world.get::<MultiMesh3d>(self.entity);
        for (slot, instances) in single
            .map(|m| (m, None))
            .into_iter()
            .chain(multi.map(|m| (&m.mesh, Some(m))))
        {
            let Some(mesh) = AssetResolver::resolve(world, Some(slot)).value else {
                continue;
            };
            if mesh.topology() != MeshTopology::TriangleList {
                continue;
            }
            let binding = instances.and_then(|m| m.material.as_ref()).or(material);
            let resolved = AssetResolver::resolve(world, binding);
            let default = Material3dDescriptor::default();
            let mat = resolved.value.map_or(&default, |m| m.descriptor());
            let texture = mat.base_color_texture.as_ref();
            let mut surface = images.surface(
                world,
                texture.map(|t| &t.texture),
                texture.map(|t| t.sampler).unwrap_or_default(),
                mat.alpha_mode,
                !mat.double_sided,
            );
            surface.missing |= binding.is_some() && resolved.value.is_none();
            let posed = pose(mesh, mat, &palette);
            let emit = |model: Mat4, color: Vec4, kind| {
                let mut vertices = Vec::new();
                let normal_matrix = model.inverse().transpose();
                for mut indices in mesh.draw_triangles() {
                    if model.determinant() < 0. {
                        indices.swap(1, 2)
                    }
                    let mut tri = indices.map(|i| {
                        let v = posed[i as usize];
                        Vertex {
                            point: model.transform_point3(v.point),
                            normal: normal_matrix
                                .transform_vector3(v.normal)
                                .normalize_or_zero(),
                            tint: v.tint * color,
                            ..v
                        }
                    });
                    let face = (tri[1].point - tri[0].point)
                        .cross(tri[2].point - tri[0].point)
                        .normalize_or_zero();
                    for v in &mut tri {
                        if v.normal == Vec3::ZERO {
                            v.normal = face
                        }
                    }
                    vertices.extend(tri);
                }
                self.draw(kind, vertices, surface.clone())
            };
            if let Some(m) = instances {
                for (index, instance) in m.visible_instances().iter().enumerate() {
                    let mut draw = emit(
                        self.model * Mat4::from(instance.transform),
                        instance.color,
                        SomDrawKind::MultiMesh3d,
                    );

                    if world.get::<RenderLayers>(self.entity).is_none() {
                        draw.layers = m.layers.bits()
                    }
                    if let Some(k) = &mut draw.key {
                        k.instance_index = index as u32;
                        k.instance_revision = m.instances.revision()
                    }
                    out.push(draw);
                }
            } else {
                let kind = if mesh.attributes().skin.is_some() && !palette.is_empty() {
                    SomDrawKind::Mesh3dSkinned
                } else if matches!(mat.alpha_mode, AlphaMode::Mask { .. }) {
                    SomDrawKind::Mesh3dCutout
                } else {
                    SomDrawKind::Mesh3dOpaque
                };
                out.push(emit(self.model, Vec4::ONE, kind));
            }
        }
    }
}

fn pose(mesh: &MeshAsset, mat: &Material3dDescriptor, palette: &[Mat4]) -> Vec<Vertex> {
    let attr = mesh.attributes();
    let texture = mat.base_color_texture.as_ref();
    let coords = if texture.is_some_and(|t| t.uv_set == TextureUvSet::Uv1) {
        &attr.tex_coords_1
    } else {
        &attr.tex_coords_0
    };
    mesh.positions()
        .iter()
        .enumerate()
        .map(|(i, &position)| {
            let mut point = position;
            let mut normal = attr.normals.as_ref().map_or(Vec3::ZERO, |n| n[i]);
            if let Some(skin) = &attr.skin
                && !palette.is_empty()
            {
                let mut blend = Mat4::ZERO;
                for (joint, weight) in skin[i].joints.into_iter().zip(skin[i].weights) {
                    if let Some(matrix) = palette.get(joint as usize) {
                        blend += *matrix * weight;
                    }
                }
                point = blend.transform_point3(position);
                normal = blend.transform_vector3(normal);
            }
            let uv = coords.as_ref().map_or(Vec2::ZERO, |uv| uv[i]);
            let uv = texture.map_or(uv, |t| t.uv_transform.apply(uv));
            let mut tint = rgba(mat.base_color);
            if mat.use_vertex_colors
                && let Some(colors) = &attr.colors
            {
                tint *= colors[i];
            }
            Vertex {
                point,
                normal,
                uv,
                tint,
            }
        })
        .collect()
}
