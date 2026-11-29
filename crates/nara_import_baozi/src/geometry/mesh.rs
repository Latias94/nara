use baozi::{
    AttributeDomain, AttributeElement, AttributeSemanticRef, InfluenceRowRef, PrimitiveRef,
    TangentEncodingRef, TextureRole, TopologyKind, ValidatedScene,
    postprocess::{
        GeometryNumericIssue, ListAttribute, ListVertices, PostProcessControl, PostProcessRunError,
        PreparationCause, TangentCause, TangentIssue, TangentOptions, TangentPolicy,
        TriangleLowering, TrianglePreparationOptions, list_vertices, prepare_triangles,
        triangle_vertices,
    },
};
use nara_asset::{
    ImportError,
    model::{Indices, MeshAsset, MeshAttributes, MeshTopology, SkeletonAsset, VertexSkin},
};
use nara_core::{Vec2, Vec3, Vec4};

use super::{invalid, narrow, postprocess_scene, primitives};

pub(super) fn prepare_tangents(mut scene: ValidatedScene) -> Result<ValidatedScene, ImportError> {
    use AttributeDomain::{Corner, Vertex};
    use AttributeSemanticRef::{Normal, Tangent, Texcoord};

    // Stored Nara tangents are for UV0. UV1 normal maps use the renderer's derivative basis.
    for normal_domain in [Corner, Vertex] {
        for uv_domain in [Corner, Vertex] {
            let (rows, targets): (Vec<_>, Vec<_>) = primitives(&scene)
                .enumerate()
                .filter(|&(_, primitive)| {
                    primitive.topology() == TopologyKind::TriangleList
                        && primitive.face_count() != 0
                        && preferred_domain(primitive, Tangent).is_none()
                        && preferred_domain(primitive, Normal) == Some(normal_domain)
                        && preferred_domain(primitive, Texcoord(0)) == Some(uv_domain)
                        && primitive.effective_material().is_some_and(|material| {
                            material.bindings().any(|binding| {
                                binding.role() == TextureRole::Normal && binding.uv_set() == 0
                            })
                        })
                })
                .map(|(row, primitive)| (row, primitive.id()))
                .unzip();
            if targets.is_empty() {
                continue;
            }
            let options = TrianglePreparationOptions {
                lowering: TriangleLowering::Preserve,
                tangents: TangentPolicy::Generate(TangentOptions::new(normal_domain, 0, uv_domain)),
                ..Default::default()
            };
            let failure =
                match prepare_triangles(scene, &targets, options, PostProcessControl::default()) {
                    Ok(outcome) => {
                        scene = outcome.into_parts().0;
                        continue;
                    }
                    Err(failure) => failure,
                };
            let (input, error) = failure.into_parts();
            if !recoverable_tangent_error(&error) {
                return Err(invalid(error.to_string()));
            }
            scene = input;
            if rows.len() == 1 {
                continue;
            }

            // Baozi returns the whole input on failure. Each successful retry renews the
            // primitive IDs, while tangent-only preparation preserves their order.
            for row in rows {
                let target = primitives(&scene)
                    .nth(row)
                    .ok_or_else(|| invalid("tangent preparation lost a primitive"))?
                    .id();
                let result =
                    prepare_triangles(scene, &[target], options, PostProcessControl::default());
                scene = match result {
                    Err(failure) if recoverable_tangent_error(failure.error()) => {
                        failure.into_parts().0
                    }
                    result => postprocess_scene(result)?,
                };
            }
        }
    }
    Ok(scene)
}

fn recoverable_tangent_error(error: &PostProcessRunError) -> bool {
    let PostProcessRunError::Preparation { failure } = error else {
        return false;
    };
    matches!(
        failure.cause(),
        PreparationCause::Tangent(TangentCause::Issue {
            issue: TangentIssue::DegenerateFace { .. }
                | TangentIssue::DegenerateUv { .. }
                | TangentIssue::DegenerateFrame { .. }
                | TangentIssue::MixedHandedness { .. }
                | TangentIssue::Numerical {
                    issue: GeometryNumericIssue::UncertainDirection
                        | GeometryNumericIssue::UncertainUvDeterminant
                        | GeometryNumericIssue::UncertainFrame,
                    ..
                },
        })
    )
}

pub(super) fn convert(
    primitive: PrimitiveRef<'_>,
    flip_v: bool,
    skeleton: Option<&SkeletonAsset>,
) -> Result<MeshAsset, ImportError> {
    use AttributeSemanticRef::{Color, Normal, Position, Tangent, Texcoord};

    let layout = if primitive.topology() == TopologyKind::TriangleList {
        triangle_vertices(primitive)
    } else {
        list_vertices(primitive)
    }
    .map_err(ImportError::adapter)?;
    if layout.is_empty() {
        return Err(invalid("mesh primitive has no draw corners"));
    }
    let topology = match layout.topology() {
        TopologyKind::TriangleList => MeshTopology::TriangleList,
        TopologyKind::LineList => MeshTopology::LineList,
        TopologyKind::Points => MeshTopology::PointList,
        kind => return Err(invalid(format!("unsupported Nara draw topology {kind:?}"))),
    };
    let positions = read_stream(bind(layout, Position), |element| {
        let [x, y, z] = scalars(element, "position")?;
        Ok(Vec3::new(
            narrow(x, "position")?,
            narrow(y, "position")?,
            narrow(z, "position")?,
        ))
    })?
    .ok_or_else(|| invalid("mesh primitive has no positions"))?;

    let tangent = bind(layout, Tangent);
    if let Some(stream) = tangent
        && stream
            .attribute()
            .tangent_conventions()
            .is_none_or(|conventions| conventions.encoding != TangentEncodingRef::SignInW)
    {
        return Err(invalid(
            "Nara requires tangent handedness encoded as SignInW",
        ));
    }
    let uv = |element| {
        let [u, v] = scalars(element, "texture coordinate")?;
        let v = if flip_v { 1.0 - v } else { v };
        Ok(Vec2::new(narrow(u, "texture U")?, narrow(v, "texture V")?))
    };
    let attributes = MeshAttributes {
        normals: read_stream(bind(layout, Normal), |element| {
            unit(scalars(element, "normal")?, "normal")
        })?,
        tangents: read_stream(tangent, |element| {
            let [x, y, z, w] = scalars(element, "tangent")?;
            if w != 1.0 && w != -1.0 {
                return Err(invalid("tangent handedness must be -1 or +1"));
            }
            // Reflecting V reverses the bitangent. The tangent direction still follows U.
            let sign = if flip_v { -w } else { w } as f32;
            Ok(unit([x, y, z], "tangent")?.extend(sign))
        })?,
        tex_coords_0: read_stream(bind(layout, Texcoord(0)), uv)?,
        tex_coords_1: read_stream(bind(layout, Texcoord(1)), uv)?,
        colors: read_stream(bind(layout, Color(0)), |element| match element {
            AttributeElement::F32([r, g, b]) => Ok(Vec4::new(*r, *g, *b, 1.0)),
            AttributeElement::F32([r, g, b, a]) => Ok(Vec4::new(*r, *g, *b, *a)),
            _ => Err(invalid("Nara requires RGB or RGBA f32 vertex colors")),
        })?,
        skin: skeleton
            .map(|_| {
                layout
                    .vertices()
                    .map(|vertex| {
                        let row = vertex
                            .influences()
                            .ok_or_else(|| invalid("skinned primitive has no vertex influences"))?;
                        weights(row).map_err(|error| {
                            invalid(format!(
                                "skin weights for source vertex {}: {error}",
                                row.vertex()
                            ))
                        })
                    })
                    .collect::<Result<_, _>>()
            })
            .transpose()?,
    };
    let indices = if layout.len() <= usize::from(u16::MAX) + 1 {
        Indices::U16(layout.indices().map(|index| index as u16).collect())
    } else {
        Indices::U32(layout.indices().collect())
    };
    let mesh = MeshAsset::from_streams(positions, indices, attributes, topology, Vec::new())
        .map_err(ImportError::adapter)?;
    if let Some(skeleton) = skeleton {
        mesh.validate_skin(skeleton).map_err(ImportError::adapter)?;
    }
    Ok(mesh)
}

fn preferred_domain(
    primitive: PrimitiveRef<'_>,
    semantic: AttributeSemanticRef<'_>,
) -> Option<AttributeDomain> {
    [
        AttributeDomain::Corner,
        AttributeDomain::Vertex,
        AttributeDomain::Face,
    ]
    .into_iter()
    .find(|&domain| primitive.attribute(semantic, domain).is_some())
}

fn bind<'a>(
    layout: ListVertices<'a>,
    semantic: AttributeSemanticRef<'_>,
) -> Option<ListAttribute<'a>> {
    let domain = preferred_domain(layout.primitive(), semantic)?;
    layout.attribute(semantic, domain)
}

fn read_stream<'a, T>(
    stream: Option<ListAttribute<'a>>,
    read: impl FnMut(AttributeElement<'a>) -> Result<T, ImportError>,
) -> Result<Option<Vec<T>>, ImportError> {
    stream
        .map(|stream| stream.elements().map(read).collect())
        .transpose()
}

fn scalars<const N: usize>(
    element: AttributeElement<'_>,
    field: &str,
) -> Result<[f64; N], ImportError> {
    match element {
        AttributeElement::F32(values) => <[f32; N]>::try_from(values)
            .ok()
            .map(|values| values.map(f64::from)),
        AttributeElement::F64(values) => <[f64; N]>::try_from(values).ok(),
        _ => None,
    }
    .ok_or_else(|| invalid(format!("{field} requires {N} floating-point components")))
}

fn unit(direction: [f64; 3], field: &str) -> Result<Vec3, ImportError> {
    let scale = direction.into_iter().map(f64::abs).fold(0.0, f64::max);
    if scale == 0.0 || !scale.is_finite() {
        return Err(invalid(format!(
            "{field} must have a nonzero finite direction"
        )));
    }
    let scaled = direction.map(|component| component / scale);
    let length = scaled
        .iter()
        .map(|component| component * component)
        .sum::<f64>()
        .sqrt();
    Ok(Vec3::from_array(
        scaled.map(|component| (component / length) as f32),
    ))
}

fn weights(row: InfluenceRowRef<'_>) -> Result<VertexSkin, ImportError> {
    let mut joints = [0; 4];
    let mut authored = [0.0; 4];
    let mut count = 0;
    for influence in row.iter().filter(|influence| influence.weight() > 0.0) {
        let Some(joint) = joints.get_mut(count) else {
            return Err(invalid(
                "more than four positive joint influences cannot be represented",
            ));
        };
        *joint = u16::try_from(influence.palette_joint()).map_err(ImportError::adapter)?;
        authored[count] = f64::from(influence.weight());
        count += 1;
    }
    if count == 0 {
        return Err(invalid("at least one positive joint influence is required"));
    }
    let sum = authored.iter().sum::<f64>();
    let mut weights = [0.0; 4];
    for (weight, authored) in weights.iter_mut().zip(authored) {
        *weight = narrow(authored / sum, "normalized skin weight")?;
    }
    Ok(VertexSkin { joints, weights })
}
