use std::{borrow::Cow, mem};

use baozi::{
    ImportLimits, Scene,
    postprocess::{GenerateTangents, PassContext, PostProcessPass, UnifyAndJoinVertices},
    scene::{
        AttributeDomain, LogicalMesh, MorphDelta, Primitive, TangentBasis, TexcoordValues,
        TextureRole, TopologyKind,
    },
};
use nara_asset::{
    ImportError,
    model::{
        Indices, MeshAsset, MeshAttributes, MeshMorphTarget, MeshTopology, MorphDelta3d,
        SkeletonAsset, VertexSkin,
    },
};
use nara_core::{Vec2, Vec3, Vec4};

use crate::{GeometryRepairKind, ModelImportWarning};

use super::{invalid, narrow};

pub(super) fn prepare_tangents(
    scene: &mut Scene,
    split_mesh_ordinals: &std::collections::HashMap<baozi::scene::MeshId, u32>,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<(), ImportError> {
    let mut scratch = Scene {
        space: scene.space,
        ..Scene::default()
    };
    scratch.meshes.push(LogicalMesh::default());
    let generate = GenerateTangents::default();
    let primitives = scene
        .meshes
        .iter_mut()
        .enumerate()
        .flat_map(|(index, mesh)| {
            let mesh_id = baozi::scene::MeshId::new(index as u32);
            let ordinal = mesh
                .source_index
                .or_else(|| split_mesh_ordinals.get(&mesh_id).copied())
                .map_or(index, |source| source as usize);
            mesh.primitives
                .iter_mut()
                .enumerate()
                .map(move |(index, primitive)| (ordinal, index, primitive))
        });
    for (mesh_ordinal, index, primitive) in primitives {
        let uses_uv0_normal_map = primitive.material.is_some_and(|id| {
            scene.materials[id.index()].bindings.iter().any(|binding| {
                matches!(
                    binding.role,
                    TextureRole::Normal | TextureRole::ClearcoatNormal
                ) && binding.uv_set == 0
            })
        });
        if primitive.topology != TopologyKind::Triangles
            || primitive.tangents.is_some()
            || !uses_uv0_normal_map
        {
            continue;
        }
        // Apply the scene pass to one primitive so a synthesized fallback leaves just that
        // primitive to the renderer's derivative basis. Move the source streams into the pass.
        if !has_mixed_normal_orientation(primitive) {
            scratch.meshes[0].primitives.push(mem::take(primitive));
            let mut pass = PassContext::new();
            let result = generate.run(&mut scratch, &mut pass);
            *primitive = scratch.meshes[0]
                .primitives
                .pop()
                .expect("one tangent input");
            result.map_err(ImportError::adapter)?;
            if !pass.diagnostics().is_empty() {
                primitive.tangents = None;
            }
        }
        warnings.push(ModelImportWarning::GeometryRepair {
            mesh_ordinal,
            primitive: index,
            kind: if primitive.tangents.is_some() {
                GeometryRepairKind::GeneratedTangents
            } else {
                GeometryRepairKind::DerivativeTangentBasis
            },
        });
    }
    Ok(())
}

fn has_mixed_normal_orientation(primitive: &Primitive) -> bool {
    let Some(normals) = &primitive.normals else {
        return false;
    };
    (0..primitive.face_count()).any(|face| {
        let corners = [3 * face, 3 * face + 1, 3 * face + 2];
        let vertices = corners.map(|corner| primitive.vertex_index(corner));
        let rows = match normals.domain {
            AttributeDomain::Vertex => vertices,
            AttributeDomain::Corner => corners,
            _ => return false,
        };
        let [a, b, c] = vertices.map(|vertex| primitive.positions.get_f64(vertex));
        let edge = |p: [f64; 3]| std::array::from_fn(|axis| p[axis] - a[axis]);
        let ([ux, uy, uz], [vx, vy, vz]) = (edge(b), edge(c));
        let geometric = [uy * vz - uz * vy, uz * vx - ux * vz, ux * vy - uy * vx];
        let signs = rows.map(|row| {
            normals.values[row]
                .into_iter()
                .zip(geometric)
                .map(|(normal, area)| f64::from(normal) * area)
                .sum::<f64>()
        });
        signs.into_iter().any(|dot| dot < 0.0) && signs.into_iter().any(|dot| dot > 0.0)
    })
}

pub(super) fn convert(
    primitive: &Primitive,
    default_weights: &[f32],
    skeleton: Option<&SkeletonAsset>,
    format: &str,
) -> Result<MeshAsset, ImportError> {
    let limits = ImportLimits::default();
    let primitive = if primitive.is_vertex_domain() {
        Cow::Borrowed(primitive)
    } else {
        Cow::Owned(
            UnifyAndJoinVertices::unify_primitive(
                primitive,
                limits.max_vertices,
                limits.max_indices,
                &PassContext::new(),
            )
            .map_err(ImportError::adapter)?,
        )
    };
    if primitive.corner_count() == 0 {
        return Err(invalid("mesh primitive has no draw corners"));
    }
    let topology = match primitive.topology {
        TopologyKind::Triangles => MeshTopology::TriangleList,
        TopologyKind::Lines | TopologyKind::LineLoop | TopologyKind::LineStrip => {
            MeshTopology::LineList
        }
        TopologyKind::Points => MeshTopology::PointList,
        kind => return Err(invalid(format!("unsupported Nara draw topology {kind:?}"))),
    };
    let count = primitive.positions.len();
    let positions = (0..count)
        .map(|vertex| {
            let [x, y, z] = primitive.positions.get_f64(vertex);
            Ok(Vec3::new(
                narrow(x, "position")?,
                narrow(y, "position")?,
                narrow(z, "position")?,
            ))
        })
        .collect::<Result<Vec<_>, ImportError>>()?;
    let normals = primitive
        .normals
        .as_ref()
        .map(|attribute| {
            attribute
                .values
                .iter()
                .map(|value| unit(*value, "normal"))
                .collect::<Result<_, _>>()
        })
        .transpose()?;
    let tangents = primitive
        .tangents
        .as_ref()
        .map(|attribute| {
            if !matches!(
                attribute.basis,
                TangentBasis::SignInW | TangentBasis::MikkTSpace(0)
            ) {
                return Err(invalid("Nara requires signed tangents for UV set 0"));
            }
            // Baozi generates an image-up bitangent. Nara's generated basis follows
            // increasing V like the derivative fallback, while authored signs are preserved.
            let sign_scale = if matches!(attribute.basis, TangentBasis::MikkTSpace(0)) {
                -1.0
            } else {
                1.0
            };
            attribute
                .values
                .iter()
                .map(|&[x, y, z, sign]| {
                    if sign != 1.0 && sign != -1.0 {
                        return Err(invalid("tangent handedness must be -1 or +1"));
                    }
                    Ok(unit([x, y, z], "tangent")?.extend(sign * sign_scale))
                })
                .collect::<Result<_, _>>()
        })
        .transpose()?;
    let colors = crate::appearance::vertex_color(&primitive, format);
    let attributes = MeshAttributes {
        normals,
        tangents,
        tex_coords_0: texcoords(&primitive, 0)?,
        tex_coords_1: texcoords(&primitive, 1)?,
        colors: colors.map(|attribute| {
            attribute
                .values
                .iter()
                .copied()
                .map(Vec4::from_array)
                .collect()
        }),
        skin: skeleton
            .map(|_| {
                let influences = primitive
                    .influences
                    .as_ref()
                    .ok_or_else(|| invalid("skinned primitive has no vertex influences"))?;
                (0..count)
                    .map(|vertex| {
                        let (joints, authored) = influences.row(vertex).ok_or_else(|| {
                            invalid(format!("absent skin weights for vertex {vertex}"))
                        })?;
                        weights(joints, authored).map_err(|error| {
                            invalid(format!("skin weights for vertex {vertex}: {error}"))
                        })
                    })
                    .collect::<Result<_, _>>()
            })
            .transpose()?,
    };
    let indices = indices(&primitive, limits.max_indices)?;
    let targets = primitive
        .morph_deltas
        .iter()
        .map(|target| {
            Ok(MeshMorphTarget {
                positions: morph(target.positions.as_ref())?,
                normals: morph(target.normals.as_ref())?,
                tangents: morph(target.tangents.as_ref())?,
            })
        })
        .collect::<Result<Vec<_>, ImportError>>()?;
    let mesh = MeshAsset::from_streams(positions, indices, attributes, topology, Vec::new())
        .and_then(|mesh| mesh.with_morph_targets(targets, default_weights.to_vec()))
        .map_err(ImportError::adapter)?;
    if let Some(skeleton) = skeleton {
        mesh.validate_skin(skeleton).map_err(ImportError::adapter)?;
    }
    Ok(mesh)
}

fn texcoords(primitive: &Primitive, set: u32) -> Result<Option<Vec<Vec2>>, ImportError> {
    let Some(channel) = primitive.texcoord(set) else {
        return Ok(None);
    };
    match &channel.values {
        TexcoordValues::Vec2(values) => {
            Ok(Some(values.iter().copied().map(Vec2::from_array).collect()))
        }
        _ => Err(invalid("Nara requires two-component UV coordinates")),
    }
}

fn indices(primitive: &Primitive, limit: usize) -> Result<Indices, ImportError> {
    let count = primitive.corner_count();
    let vertex = |index| primitive.vertex_index(index) as u32;
    let indices = if matches!(
        primitive.topology,
        TopologyKind::LineLoop | TopologyKind::LineStrip
    ) {
        let mut segments = count.saturating_sub(1);
        if primitive.topology == TopologyKind::LineLoop && segments > 0 {
            segments += 1;
        }
        if segments > limit / 2 {
            return Err(invalid("line strip exceeds the import output index limit"));
        }
        (0..segments)
            .flat_map(|index| [vertex(index), vertex((index + 1) % count)])
            .collect::<Vec<_>>()
    } else {
        (0..count).map(vertex).collect()
    };
    Ok(if primitive.positions.len() <= usize::from(u16::MAX) + 1 {
        Indices::U16(indices.into_iter().map(|index| index as u16).collect())
    } else {
        Indices::U32(indices)
    })
}

fn morph(delta: Option<&MorphDelta>) -> Result<Option<MorphDelta3d>, ImportError> {
    let vectors = |values: &[[f32; 3]]| values.iter().copied().map(Vec3::from_array).collect();
    Ok(match delta {
        None => None,
        Some(MorphDelta::Dense(values)) => Some(MorphDelta3d::Dense(vectors(values))),
        Some(MorphDelta::Sparse { indices, values }) => Some(MorphDelta3d::Sparse {
            indices: indices.clone(),
            values: vectors(values),
        }),
        _ => return Err(invalid("unsupported morph delta encoding")),
    })
}

fn unit(direction: [f32; 3], field: &str) -> Result<Vec3, ImportError> {
    Vec3::from_array(direction)
        .as_dvec3()
        .try_normalize()
        .map(|value| value.as_vec3())
        .ok_or_else(|| invalid(format!("{field} must have a nonzero finite direction")))
}

pub(crate) fn weights(joints: &[u32], authored: &[f32]) -> Result<VertexSkin, ImportError> {
    let mut output = VertexSkin {
        joints: [0; 4],
        weights: [0.0; 4],
    };
    let mut weights = [0.0; 4];
    for (index, (&joint, &weight)) in joints
        .iter()
        .zip(authored)
        .filter(|&(_, &weight)| weight > 0.0)
        .enumerate()
    {
        let Some(output_joint) = output.joints.get_mut(index) else {
            return Err(invalid(
                "more than four positive joint influences cannot be represented",
            ));
        };
        *output_joint = u16::try_from(joint).map_err(ImportError::adapter)?;
        weights[index] = f64::from(weight);
    }
    let sum = weights.iter().sum::<f64>();
    if sum == 0.0 {
        return Err(invalid("at least one positive joint influence is required"));
    }
    output.weights = weights.map(|weight| (weight / sum) as f32);
    Ok(output)
}
