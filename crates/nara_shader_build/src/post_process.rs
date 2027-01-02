//! Validation of the shared fullscreen post-process shader interface.

use naga::{
    AddressSpace, Binding, BuiltIn, EntryPoint, ImageClass, ImageDimension, Module, Scalar,
    ScalarKind, ShaderStage, Span, TypeInner, VectorSize, valid::ModuleInfo,
};

use crate::wgsl;

#[derive(Debug)]
pub struct ShaderInterface<P> {
    pub custom_vertex: bool,
    pub parameters: Option<P>,
    pub scene_inputs: PostProcessSceneInputs,
}

pub const POST_VIEW_BINDING: u32 = 6;
pub const POST_VIEW_SIZE: u32 = 128;
pub const POST_USER_TEXTURE_BINDINGS: [u32; 2] = [7, 8];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostProcessSceneTexture {
    Depth = 0,
    Normals = 1,
    Velocity = 2,
}

impl PostProcessSceneTexture {
    pub const ALL: [Self; 3] = [Self::Depth, Self::Normals, Self::Velocity];

    pub const fn binding(self) -> u32 {
        3 + self as u32
    }

    fn image_class(self) -> ImageClass {
        match self {
            Self::Depth => ImageClass::Depth { multi: false },
            Self::Normals | Self::Velocity => ImageClass::Sampled {
                kind: ScalarKind::Float,
                multi: false,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PostProcessSceneInputs {
    pub textures: [bool; 3],
    pub view_uniform: bool,
    pub user_textures: [bool; 2],
}

impl PostProcessSceneInputs {
    pub const USER_TEXTURE_BINDINGS: [u32; 2] = POST_USER_TEXTURE_BINDINGS;

    pub fn textures(self) -> impl Iterator<Item = PostProcessSceneTexture> {
        PostProcessSceneTexture::ALL
            .into_iter()
            .filter(move |texture| self.textures[*texture as usize])
    }

    pub fn user_texture_slots(self) -> impl Iterator<Item = (usize, u32)> {
        Self::USER_TEXTURE_BINDINGS
            .into_iter()
            .enumerate()
            .filter(move |&(slot, _)| self.user_textures[slot])
    }
}

pub struct AbiError {
    reason: String,
    span: Span,
}

impl AbiError {
    fn new(reason: impl Into<String>, span: Span) -> Self {
        Self {
            reason: reason.into(),
            span,
        }
    }

    pub fn diagnostic(self, source: &str, origin: impl FnOnce(usize) -> Option<String>) -> String {
        let diagnostic = match self.span.to_range() {
            Some(range) => {
                let location = origin(range.start).unwrap_or_else(|| {
                    let location = self.span.location(source);
                    format!("WGSL {}:{}", location.line_number, location.line_position)
                });
                format!("{location}: {}", self.reason)
            }
            None => self.reason,
        };
        wgsl::bounded_diagnostic(diagnostic)
    }
}

pub fn validate_abi<P>(
    module: &Module,
    info: &ModuleInfo,
    parameter_layout: impl Fn(&Module, &[naga::StructMember], u32) -> Result<P, String>,
) -> Result<ShaderInterface<P>, AbiError> {
    if let Some((handle, _)) = module.overrides.iter().next() {
        return Err(AbiError::new(
            "post-process shaders cannot declare overrides",
            module.overrides.get_span(handle),
        ));
    }

    let mut fragment = false;
    let mut vertex = None;
    for (index, entry) in module.entry_points.iter().enumerate() {
        let error = |reason| AbiError::new(reason, entry_span(entry));
        match (entry.stage, entry.name.as_str()) {
            (ShaderStage::Fragment, "fs_main") if !fragment => {
                if !fragment_signature(module, entry) {
                    return Err(error(
                        "fs_main must take @builtin(position) vec4<f32> and return @location(0) vec4<f32>",
                    ));
                }
                fragment = true;
            }
            (ShaderStage::Vertex, "vs_main") if vertex.is_none() => {
                if !vertex_signature(module, entry) {
                    return Err(error(
                        "vs_main must take @builtin(vertex_index) u32 and return @builtin(position) vec4<f32>",
                    ));
                }
                vertex = Some(info.get_entry_point(index));
            }
            _ => {
                return Err(error(
                    "only fragment fs_main and optional vertex vs_main are allowed",
                ));
            }
        }
    }
    if !fragment {
        return Err(AbiError::new(
            "post-process shaders require a fragment entry named fs_main",
            module
                .entry_points
                .first()
                .map_or(Span::UNDEFINED, entry_span),
        ));
    }

    let mut texture = false;
    let mut sampler = false;
    let mut parameters = None;
    let mut scene_inputs = PostProcessSceneInputs::default();
    for (handle, variable) in module.global_variables.iter() {
        let span = module.global_variables.get_span(handle);
        let Some(binding) = variable.binding else {
            if variable.space == AddressSpace::Private {
                continue;
            }
            return Err(AbiError::new(
                "only private variables and the fixed group 0 resources are allowed",
                span,
            ));
        };
        if vertex.is_some_and(|entry| !entry[handle].is_empty()) {
            return Err(AbiError::new(
                "vs_main cannot access fragment resources",
                span,
            ));
        }
        let ty = &module.types[variable.ty].inner;
        match (binding.group, binding.binding, variable.space, ty) {
            (
                0,
                0,
                AddressSpace::Handle,
                TypeInner::Image {
                    dim: ImageDimension::D2,
                    arrayed: false,
                    class:
                        ImageClass::Sampled {
                            kind: ScalarKind::Float,
                            multi: false,
                        },
                },
            ) if !texture => texture = true,
            (0, 1, AddressSpace::Handle, TypeInner::Sampler { comparison: false }) if !sampler => {
                sampler = true;
            }
            (
                0,
                2,
                AddressSpace::Uniform,
                TypeInner::Struct {
                    members,
                    span: byte_size,
                },
            ) if parameters.is_none() => {
                parameters = Some(
                    parameter_layout(module, members, *byte_size)
                        .map_err(|reason| AbiError::new(reason, span))?,
                );
            }
            (
                0,
                binding @ 3..=5,
                AddressSpace::Handle,
                TypeInner::Image {
                    dim: ImageDimension::D2,
                    arrayed: false,
                    class,
                },
            ) if !scene_inputs.textures[(binding - 3) as usize]
                && *class == PostProcessSceneTexture::ALL[(binding - 3) as usize].image_class() =>
            {
                scene_inputs.textures[(binding - 3) as usize] = true;
            }
            (
                0,
                POST_VIEW_BINDING,
                AddressSpace::Uniform,
                TypeInner::Struct {
                    members,
                    span: POST_VIEW_SIZE,
                },
            ) if !scene_inputs.view_uniform && view_uniform_matches(module, members) => {
                scene_inputs.view_uniform = true;
            }
            (
                0,
                binding @ 7..=8,
                AddressSpace::Handle,
                TypeInner::Image {
                    dim: ImageDimension::D2,
                    arrayed: false,
                    class:
                        ImageClass::Sampled {
                            kind: ScalarKind::Float,
                            multi: false,
                        },
                },
            ) if !scene_inputs.user_textures[(binding - 7) as usize] => {
                scene_inputs.user_textures[(binding - 7) as usize] = true;
            }
            _ => {
                let reason = match (binding.group, binding.binding) {
                    (0, 0) => "expected exactly one texture_2d<f32> at @group(0) @binding(0)",
                    (0, 1) => {
                        "expected exactly one non-comparison sampler at @group(0) @binding(1)"
                    }
                    (0, 2) => "expected at most one uniform struct at @group(0) @binding(2)",
                    (0, 3) => "expected at most one texture_depth_2d at @group(0) @binding(3)",
                    (0, 4) => {
                        "expected at most one normal texture_2d<f32> at @group(0) @binding(4)"
                    }
                    (0, 5) => {
                        "expected at most one velocity texture_2d<f32> at @group(0) @binding(5)"
                    }
                    (0, POST_VIEW_BINDING) => {
                        "expected the post-process view uniform at @group(0) @binding(6)"
                    }
                    (0, 7) => "expected at most one user texture_2d<f32> at @group(0) @binding(7)",
                    (0, 8) => "expected at most one user texture_2d<f32> at @group(0) @binding(8)",
                    _ => "only @group(0) bindings 0 through 8 are allowed",
                };
                return Err(AbiError::new(reason, span));
            }
        }
    }
    if !texture || !sampler {
        return Err(AbiError::new(
            "post-process shaders require a texture_2d<f32> at @group(0) @binding(0) and a sampler at @group(0) @binding(1)",
            Span::UNDEFINED,
        ));
    }
    Ok(ShaderInterface {
        custom_vertex: vertex.is_some(),
        parameters,
        scene_inputs,
    })
}

fn view_uniform_matches(module: &Module, members: &[naga::StructMember]) -> bool {
    let vec4 = TypeInner::Vector {
        size: VectorSize::Quad,
        scalar: Scalar::F32,
    };
    let vec3 = TypeInner::Vector {
        size: VectorSize::Tri,
        scalar: Scalar::F32,
    };
    let expected = [
        (
            "inv_view_proj",
            0,
            TypeInner::Matrix {
                columns: VectorSize::Quad,
                rows: VectorSize::Quad,
                scalar: Scalar::F32,
            },
        ),
        ("projection_params", 64, vec4),
        ("camera_position", 80, vec3.clone()),
        ("time_seconds", 92, TypeInner::Scalar(Scalar::F32)),
        ("sun_direction", 96, vec3),
        (
            "viewport_rect",
            112,
            TypeInner::Vector {
                size: VectorSize::Quad,
                scalar: Scalar::U32,
            },
        ),
    ];
    members.len() == expected.len()
        && members
            .iter()
            .zip(expected)
            .all(|(member, (name, offset, ty))| {
                member.binding.is_none()
                    && member.name.as_deref() == Some(name)
                    && member.offset == offset
                    && module.types[member.ty].inner == ty
            })
}

fn entry_span(entry: &EntryPoint) -> Span {
    entry
        .function
        .body
        .span_iter()
        .find_map(|(_, span)| span.is_defined().then_some(*span))
        .unwrap_or(Span::UNDEFINED)
}

fn fragment_signature(module: &Module, entry: &EntryPoint) -> bool {
    let [arg] = entry.function.arguments.as_slice() else {
        return false;
    };
    matches!(
        arg.binding,
        Some(Binding::BuiltIn(BuiltIn::Position { invariant: false }))
    ) && is_vec4f(&module.types[arg.ty].inner)
        && entry.function.result.as_ref().is_some_and(|result| {
            matches!(
                result.binding,
                Some(Binding::Location {
                    location: 0,
                    blend_src: None,
                    ..
                })
            ) && is_vec4f(&module.types[result.ty].inner)
        })
}

fn vertex_signature(module: &Module, entry: &EntryPoint) -> bool {
    let [arg] = entry.function.arguments.as_slice() else {
        return false;
    };
    arg.binding == Some(Binding::BuiltIn(BuiltIn::VertexIndex))
        && module.types[arg.ty].inner == TypeInner::Scalar(Scalar::U32)
        && entry.function.result.as_ref().is_some_and(|result| {
            matches!(
                result.binding,
                Some(Binding::BuiltIn(BuiltIn::Position { .. }))
            ) && is_vec4f(&module.types[result.ty].inner)
        })
}

fn is_vec4f(ty: &TypeInner) -> bool {
    matches!(
        ty,
        TypeInner::Vector {
            size: VectorSize::Quad,
            scalar: Scalar::F32,
        }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
";
    const FRAG: &str = "
@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    return textureLoad(scene, vec2i(pos.xy), 0);
}
";

    fn reflect(source: &str) -> Result<ShaderInterface<()>, String> {
        let module = wgsl::parse_wgsl(source)?;
        let info = wgsl::validate_authored(&module, source, |_| None)?;
        validate_abi(&module, &info, |_, _, _| Ok(()))
            .map_err(|err| err.diagnostic(source, |_| None))
    }

    #[test]
    fn reflects_optional_user_textures_at_bindings_7_and_8() {
        let none = reflect(&format!("{BASE}{FRAG}")).unwrap();
        assert_eq!(none.scene_inputs.user_textures, [false, false]);
        assert_eq!(none.scene_inputs.user_texture_slots().count(), 0);

        let slot0 = reflect(&format!(
            "{BASE}\n@group(0) @binding(7) var user_tex_0: texture_2d<f32>;\n{FRAG}"
        ))
        .unwrap();
        assert_eq!(slot0.scene_inputs.user_textures, [true, false]);
        assert_eq!(
            slot0.scene_inputs.user_texture_slots().collect::<Vec<_>>(),
            vec![(0, 7)]
        );

        let slot1 = reflect(&format!(
            "{BASE}\n@group(0) @binding(8) var user_tex_1: texture_2d<f32>;\n{FRAG}"
        ))
        .unwrap();
        assert_eq!(slot1.scene_inputs.user_textures, [false, true]);
        assert_eq!(
            slot1.scene_inputs.user_texture_slots().collect::<Vec<_>>(),
            vec![(1, 8)]
        );

        let both = reflect(&format!(
            "{BASE}
@group(0) @binding(7) var user_tex_0: texture_2d<f32>;
@group(0) @binding(8) var user_tex_1: texture_2d<f32>;
@fragment fn fs_main(@builtin(position) pos: vec4f) -> @location(0) vec4f {{
    let uv = pos.xy / vec2f(textureDimensions(scene));
    return textureSample(user_tex_0, linear_sampler, uv)
        * textureSample(user_tex_1, linear_sampler, uv);
}}"
        ))
        .unwrap();
        assert_eq!(both.scene_inputs.user_textures, [true, true]);
        assert_eq!(
            both.scene_inputs.user_texture_slots().collect::<Vec<_>>(),
            vec![(0, 7), (1, 8)]
        );
    }

    #[test]
    fn rejects_invalid_user_texture_types_duplicates_and_bindings_above_8() {
        let cases = [
            (
                format!("{BASE}\n@group(0) @binding(7) var t: texture_2d<u32>;\n{FRAG}"),
                "@binding(7)",
            ),
            (
                format!("{BASE}\n@group(0) @binding(7) var t: texture_depth_2d;\n{FRAG}"),
                "@binding(7)",
            ),
            (
                format!("{BASE}\n@group(0) @binding(7) var t: texture_3d<f32>;\n{FRAG}"),
                "@binding(7)",
            ),
            (
                format!("{BASE}\n@group(0) @binding(7) var t: texture_2d_array<f32>;\n{FRAG}"),
                "@binding(7)",
            ),
            (
                format!(
                    "{BASE}\n@group(0) @binding(8) var t: texture_multisampled_2d<f32>;\n{FRAG}"
                ),
                "@binding(8)",
            ),
            (
                format!("{BASE}\n@group(0) @binding(8) var s: sampler;\n{FRAG}"),
                "@binding(8)",
            ),
            (
                format!(
                    "{BASE}
@group(0) @binding(7) var a: texture_2d<f32>;
@group(0) @binding(7) var b: texture_2d<f32>;
{FRAG}"
                ),
                "@binding(7)",
            ),
            (
                format!("{BASE}\n@group(0) @binding(9) var extra: texture_2d<f32>;\n{FRAG}"),
                "bindings 0 through 8",
            ),
            (
                format!("{BASE}\n@group(1) @binding(7) var wrong_group: texture_2d<f32>;\n{FRAG}"),
                "only @group(0)",
            ),
            (
                format!(
                    "{BASE}
@group(0) @binding(7) var user_tex_0: texture_2d<f32>;
@vertex fn vs_main(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4f {{
    let w = f32(textureDimensions(user_tex_0).x);
    return vec4f(w, f32(idx), 0.0, 1.0);
}}
{FRAG}"
                ),
                "vs_main cannot access fragment resources",
            ),
        ];
        for (source, expected) in cases {
            let err = reflect(&source).unwrap_err();
            assert!(
                err.contains(expected),
                "expected '{expected}' in diagnostic: {err}"
            );
        }
    }
}
