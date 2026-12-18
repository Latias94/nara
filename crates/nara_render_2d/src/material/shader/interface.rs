//! Canonical Naga-observed interface hashing for runtime reflection and build-time metadata.

use naga::{AddressSpace, ImageClass, ImageDimension, ScalarKind, ShaderStage, TypeInner};

use super::{MATERIAL_BIND_GROUP, MATERIAL_UNIFORM_BINDING, hash_string};

pub(super) const STOCK_ENTRY_POINTS: [(&str, ShaderStage); 3] = [
    ("vs_main", ShaderStage::Vertex),
    ("fs_main", ShaderStage::Fragment),
    ("fs_opaque", ShaderStage::Fragment),
];

pub(super) fn is_sampled_texture(inner: &TypeInner) -> bool {
    matches!(
        inner,
        TypeInner::Image {
            dim: ImageDimension::D2,
            arrayed: false,
            class: ImageClass::Sampled {
                kind: ScalarKind::Float,
                multi: false,
            },
        }
    )
}

pub(super) fn interface_digest<'a>(
    module: &naga::Module,
    mut field_ids: impl Iterator<Item = &'a str>,
    texture_id: impl Fn(u32) -> Option<&'a str>,
) -> Result<[u8; 32], &'static str> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.material.shader-interface.v1\0");
    let mut resources: Vec<_> = module
        .global_variables
        .iter()
        .filter_map(|(_, variable)| {
            variable
                .binding
                .as_ref()
                .map(|binding| (binding.group, binding.binding, variable))
        })
        .collect();
    resources.sort_unstable_by_key(|(group, binding, _)| (*group, *binding));
    hasher.update(&(resources.len() as u32).to_le_bytes());
    for (group, binding, variable) in resources {
        hasher.update(&group.to_le_bytes());
        hasher.update(&binding.to_le_bytes());
        hash_string(&mut hasher, variable.name.as_deref().unwrap_or_default());
        match variable.space {
            AddressSpace::Handle => hasher.update(&[0]),
            AddressSpace::Uniform => hasher.update(&[1]),
            _ => {
                return Err("unsupported resource address space");
            }
        };
        hash_type(&mut hasher, module, variable.ty)?;
        if group == MATERIAL_BIND_GROUP {
            if binding == MATERIAL_UNIFORM_BINDING {
                for id in field_ids.by_ref() {
                    hash_string(&mut hasher, id);
                }
            } else {
                let id = texture_id(binding).ok_or("missing declared texture mapping")?;
                hash_string(&mut hasher, id);
            }
        }
    }
    let fragment = module
        .functions
        .iter()
        .find_map(|(_, function)| {
            (function.name.as_deref() == Some("material_fragment")).then_some(function)
        })
        .ok_or("missing material_fragment interface")?;
    hash_string(&mut hasher, "material_fragment");
    hash_function(&mut hasher, module, fragment)?;
    for (name, stage) in STOCK_ENTRY_POINTS {
        let entry = module
            .entry_points
            .iter()
            .find(|entry| entry.name == name && entry.stage == stage)
            .ok_or("missing stock entry-point interface")?;
        hash_string(&mut hasher, name);
        hasher.update(&[if stage == ShaderStage::Vertex { 0 } else { 1 }]);
        hash_function(&mut hasher, module, &entry.function)?;
    }
    Ok(*hasher.finalize().as_bytes())
}

fn hash_function(
    hasher: &mut blake3::Hasher,
    module: &naga::Module,
    function: &naga::Function,
) -> Result<(), &'static str> {
    hasher.update(&(function.arguments.len() as u32).to_le_bytes());
    for argument in &function.arguments {
        hash_binding(hasher, argument.binding.as_ref())?;
        hash_type(hasher, module, argument.ty)?;
    }
    if let Some(result) = &function.result {
        hasher.update(&[1]);
        hash_binding(hasher, result.binding.as_ref())?;
        hash_type(hasher, module, result.ty)?;
    } else {
        hasher.update(&[0]);
    }
    Ok(())
}

fn parameter_wgsl_type(inner: &TypeInner) -> Option<&'static str> {
    use naga::{Scalar, VectorSize};

    match inner {
        TypeInner::Scalar(Scalar::F32) => Some("f32"),
        TypeInner::Scalar(Scalar::I32) => Some("i32"),
        TypeInner::Scalar(Scalar::U32) => Some("u32"),
        TypeInner::Vector {
            size,
            scalar: Scalar::F32,
        } => Some(match size {
            VectorSize::Bi => "vec2<f32>",
            VectorSize::Tri => "vec3<f32>",
            VectorSize::Quad => "vec4<f32>",
        }),
        _ => None,
    }
}

fn hash_type(
    hasher: &mut blake3::Hasher,
    module: &naga::Module,
    handle: naga::Handle<naga::Type>,
) -> Result<(), &'static str> {
    let ty = &module.types[handle];
    if let Some(spelling) = parameter_wgsl_type(&ty.inner) {
        hasher.update(&[0]);
        hash_string(hasher, spelling);
        return Ok(());
    }
    match &ty.inner {
        TypeInner::Struct { members, span } => {
            hasher.update(&[1]);
            hash_string(hasher, ty.name.as_deref().unwrap_or_default());
            hasher.update(&span.to_le_bytes());
            hasher.update(&(members.len() as u32).to_le_bytes());
            for member in members {
                hash_string(hasher, member.name.as_deref().unwrap_or_default());
                hasher.update(&member.offset.to_le_bytes());
                hash_binding(hasher, member.binding.as_ref())?;
                hash_type(hasher, module, member.ty)?;
            }
        }
        inner if is_sampled_texture(inner) => {
            hasher.update(&[2]);
            hash_string(hasher, "texture_2d<f32>");
        }
        TypeInner::Sampler { comparison: false } => {
            hasher.update(&[3]);
            hash_string(hasher, "sampler");
        }
        TypeInner::Matrix {
            columns,
            rows,
            scalar:
                naga::Scalar {
                    kind: ScalarKind::Float,
                    width: 4,
                },
        } => {
            hasher.update(&[4, u8::from(*columns), u8::from(*rows)]);
            hash_string(hasher, "f32");
        }
        TypeInner::Vector {
            size,
            scalar:
                naga::Scalar {
                    kind: ScalarKind::Uint,
                    width: 4,
                },
        } => {
            hasher.update(&[5, u8::from(*size)]);
            hash_string(hasher, "u32");
        }
        _ => {
            return Err("unsupported type in the stock shader interface");
        }
    }
    Ok(())
}

fn hash_binding(
    hasher: &mut blake3::Hasher,
    binding: Option<&naga::Binding>,
) -> Result<(), &'static str> {
    use naga::{Binding, BuiltIn, Interpolation, Sampling};

    match binding {
        None => {
            hasher.update(&[0]);
        }
        Some(Binding::BuiltIn(BuiltIn::VertexIndex)) => {
            hasher.update(&[1]);
        }
        Some(Binding::BuiltIn(BuiltIn::Position { invariant })) => {
            hasher.update(&[2, u8::from(*invariant)]);
        }
        Some(Binding::Location {
            location,
            interpolation,
            sampling,
            blend_src,
            per_primitive,
        }) => {
            hasher.update(&[3]);
            hasher.update(&location.to_le_bytes());
            hasher.update(&[match interpolation {
                None => 0,
                Some(Interpolation::Perspective) => 1,
                Some(Interpolation::Linear) => 2,
                Some(Interpolation::Flat) => 3,
                Some(Interpolation::PerVertex) => 4,
            }]);
            hasher.update(&[match sampling {
                None => 0,
                Some(Sampling::Center) => 1,
                Some(Sampling::Centroid) => 2,
                Some(Sampling::Sample) => 3,
                Some(Sampling::First) => 4,
                Some(Sampling::Either) => 5,
            }]);
            if let Some(blend_src) = blend_src {
                hasher.update(&[1]);
                hasher.update(&blend_src.to_le_bytes());
            } else {
                hasher.update(&[0]);
            }
            hasher.update(&[u8::from(*per_primitive)]);
        }
        Some(_) => {
            return Err("unsupported builtin in the stock shader interface");
        }
    }
    Ok(())
}
