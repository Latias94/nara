#[cfg(feature = "shader-reflect")]
use std::collections::BTreeMap;

#[cfg(feature = "shader-reflect")]
use naga::{
    AddressSpace, GlobalVariable, ImageClass, ImageDimension, Module, ScalarKind, StorageAccess,
    TypeInner,
};

use super::{Material3dOptions, MaterialLayoutTier, ShaderCompileError};
#[cfg(feature = "shader-reflect")]
use nara_render_frame::material::{
    MAX_MATERIAL_PARAMETERS, MaterialParameterLayout, MaterialUniformField,
    shader::{parameter_kind, validate_parameter_uniform},
};

use nara_render_frame::material::MAX_MATERIAL_UNIFORM_BYTES;

// WebGPU default limits. Group 3 is shared by the mesh vertex and fragment stages.
const MAX_SAMPLED_TEXTURES: usize = 16;
const MAX_SAMPLERS: usize = 16;
pub(super) const MAX_CUSTOM_BINDINGS: usize = 2 + MAX_SAMPLED_TEXTURES + MAX_SAMPLERS;
const MAX_BINDINGS_PER_GROUP: u32 = 1000;
const MAX_STORAGE_BINDING_SIZE: u64 = 128 << 20;

/// The shader-side type of a group 3 binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Material3dBindingKind {
    Uniform { min_size: u64 },
    Storage { min_size: u64 },
    SceneColorImage,
    SceneColorSampler,
    Texture2d,
    Texture2dArray,
    Sampler,
}

/// A reflected group 3 slot. Scene color is fragment-only. Other slots are shared by both stages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Material3dBinding {
    pub binding: u32,
    pub kind: Material3dBindingKind,
}

/// The discrete group 3 layout, ordered by binding index for deterministic identity.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Material3dResourceLayout {
    bindings: Vec<Material3dBinding>,
}

impl Material3dResourceLayout {
    pub(super) fn from_cooked(
        bindings: Vec<Material3dBinding>,
        options: Material3dOptions,
    ) -> Result<Self, ShaderCompileError> {
        use Material3dBindingKind::*;
        let mut previous = None;
        let mut scene = 0;
        for &Material3dBinding { binding, kind } in &bindings {
            if binding >= MAX_BINDINGS_PER_GROUP || previous.is_some_and(|last| last >= binding) {
                return Err(invalid_binding(
                    binding,
                    "expected strictly increasing WebGPU binding indices",
                ));
            }
            previous = Some(binding);
            match (binding, kind) {
                (0, Uniform { min_size })
                    if min_size <= u64::from(MAX_MATERIAL_UNIFORM_BYTES)
                        && min_size.is_multiple_of(4) => {}
                (1, Storage { min_size }) if min_size <= MAX_STORAGE_BINDING_SIZE => (),
                (2, SceneColorImage) | (3, SceneColorSampler) if options.uses_scene_color => {
                    scene += 1
                }
                (4.., Texture2d | Texture2dArray | Sampler) => (),
                _ => {
                    return Err(invalid_binding(
                        binding,
                        "invalid cooked slot, type or buffer size",
                    ));
                }
            }
        }
        if options.uses_scene_color && scene != 2 {
            return Err(invalid_binding(2, "missing scene color pair"));
        }
        check_texture_sampler_budgets(options.tier, bindings.iter().map(|b| b.kind))?;
        Ok(Self { bindings })
    }

    pub(super) fn previous_slot(&self) -> u32 {
        let mut free = 4;
        for entry in self.bindings.iter().filter(|entry| entry.binding >= 4) {
            if entry.binding != free {
                break;
            }
            free += 1;
        }
        free
    }

    pub(super) fn cloud_slot_occupied(
        &self,
        tier: MaterialLayoutTier,
        cloud_shadow: bool,
    ) -> Result<bool, ShaderCompileError> {
        use Material3dBindingKind::*;
        let occupied = tier == MaterialLayoutTier::LeanPbr
            && self
                .bindings
                .iter()
                .filter(|b| matches!(b.kind, Texture2d | Texture2dArray | SceneColorImage))
                .count()
                == 6;
        if occupied && cloud_shadow {
            return Err(ShaderCompileError::BindingBudget {
                tier,
                resource: "sampled textures",
                max: 5,
                count: 6,
            });
        }
        Ok(occupied)
    }

    pub(super) fn from_builtin(bindings: &[Material3dBinding]) -> Self {
        Self {
            bindings: bindings.to_vec(),
        }
    }

    #[must_use]
    pub fn bindings(&self) -> &[Material3dBinding] {
        &self.bindings
    }

    #[must_use]
    pub fn uniform_size(&self) -> Option<u64> {
        self.bindings.first().and_then(|entry| match entry.kind {
            Material3dBindingKind::Uniform { min_size } => Some(min_size),
            _ => None,
        })
    }
}

#[cfg(feature = "shader-reflect")]
pub(super) fn reflect(
    module: &Module,
    base_len: usize,
    options: Material3dOptions,
    layout: Option<&MaterialParameterLayout>,
) -> Result<(Material3dResourceLayout, Option<MaterialParameterLayout>), ShaderCompileError> {
    let mut bindings = BTreeMap::new();
    let mut parameters = None;
    for (handle, global) in module.global_variables.iter() {
        let stock_scene_color = options.supports_transmission()
            && global
                .binding
                .as_ref()
                .is_some_and(|binding| binding.group == 3 && matches!(binding.binding, 2 | 3));
        if !stock_scene_color
            && module
                .global_variables
                .get_span(handle)
                .to_range()
                .is_some_and(|range| range.end <= base_len)
        {
            continue;
        }
        let Some(binding) = &global.binding else {
            if global.space == AddressSpace::Private {
                continue;
            }
            return Err(ShaderCompileError::Interface);
        };
        if binding.group != 3 {
            return Err(ShaderCompileError::BindingGroup {
                group: binding.group,
                binding: binding.binding,
            });
        }
        let slot = binding.binding;
        if slot >= MAX_BINDINGS_PER_GROUP {
            return Err(invalid_binding(
                slot,
                "binding index exceeds the WebGPU default group limit",
            ));
        }
        let kind = binding_kind(module, global, slot, options.uses_scene_color)?;
        if bindings.insert(slot, kind).is_some() {
            return Err(invalid_binding(
                slot,
                "binding index is declared more than once",
            ));
        }
        if slot == 0 {
            if let Some(layout) = layout {
                validate_parameter_uniform(layout, module, global.ty)
                    .map_err(ShaderCompileError::Invalid)?;
                parameters = Some(layout.clone());
            } else {
                parameters = reflect_parameters(module, global);
            }
        }
    }
    if layout.is_some() && !bindings.contains_key(&0) {
        return Err(invalid_binding(
            0,
            "the generated material_parameters declaration is missing",
        ));
    }
    if options.uses_scene_color && !(bindings.contains_key(&2) && bindings.contains_key(&3)) {
        return Err(invalid_binding(
            2,
            "the generated scene color declarations are missing",
        ));
    }

    check_texture_sampler_budgets(options.tier, bindings.values().copied())?;
    let resources = Material3dResourceLayout {
        bindings: bindings
            .into_iter()
            .map(|(binding, kind)| Material3dBinding { binding, kind })
            .collect(),
    };
    Ok((resources, parameters))
}

#[cfg(feature = "shader-reflect")]
fn reflect_parameters(module: &Module, global: &GlobalVariable) -> Option<MaterialParameterLayout> {
    let TypeInner::Struct { members, span } = &module.types[global.ty].inner else {
        return None;
    };
    if members.len() > MAX_MATERIAL_PARAMETERS {
        return None;
    }
    let fields = members
        .iter()
        .enumerate()
        .map(|(index, member)| {
            let name = member.name.as_deref()?;
            let kind = parameter_kind(&module.types[member.ty].inner)?;
            MaterialUniformField::new(format!("field.{index}"), name, kind, member.offset).ok()
        })
        .collect::<Option<Vec<_>>>()?;
    MaterialParameterLayout::new(fields, *span).ok()
}

#[cfg(feature = "shader-reflect")]
fn binding_kind(
    module: &Module,
    global: &GlobalVariable,
    binding: u32,
    scene_color: bool,
) -> Result<Material3dBindingKind, ShaderCompileError> {
    use Material3dBindingKind as Kind;

    let name = global.name.as_deref();
    let ty = &module.types[global.ty];
    let size_if_bounded = |max| {
        ty.inner
            .try_size(module.to_ctx())
            .map(u64::from)
            .filter(|&size| size > 0 && size <= max)
    };
    let texture = match ty.inner {
        TypeInner::Image {
            dim: ImageDimension::D2,
            arrayed,
            class:
                ImageClass::Sampled {
                    kind: ScalarKind::Float,
                    multi: false,
                },
        } if global.space == AddressSpace::Handle => Some(if arrayed {
            Kind::Texture2dArray
        } else {
            Kind::Texture2d
        }),
        _ => None,
    };
    let sampler = global.space == AddressSpace::Handle
        && matches!(ty.inner, TypeInner::Sampler { comparison: false });

    match binding {
        // Buffer slots define the ABI. WESL imports may change both the variable and type names.
        0 => {
            if global.space == AddressSpace::Uniform
                && matches!(ty.inner, TypeInner::Struct { .. })
                && let Some(min_size) = size_if_bounded(u64::from(MAX_MATERIAL_UNIFORM_BYTES))
            {
                return Ok(Kind::Uniform { min_size });
            }
            Err(invalid_binding(
                binding,
                "expected a uniform struct within the 64 KiB uniform limit",
            ))
        }
        1 => {
            if global.space
                == (AddressSpace::Storage {
                    access: StorageAccess::LOAD,
                })
                && matches!(ty.inner, TypeInner::Array { .. })
                && let Some(min_size) = size_if_bounded(MAX_STORAGE_BINDING_SIZE)
            {
                return Ok(Kind::Storage { min_size });
            }
            Err(invalid_binding(
                binding,
                "expected a read-only storage array within the 128 MiB storage limit",
            ))
        }
        2 if scene_color
            && name == Some("scene_color_image")
            && texture == Some(Kind::Texture2d) =>
        {
            Ok(Kind::SceneColorImage)
        }
        3 if scene_color && name == Some("scene_color_sampler") && sampler => {
            Ok(Kind::SceneColorSampler)
        }
        2 | 3 => Err(invalid_binding(
            binding,
            "reserved for the scene color bindings emitted when uses_scene_color is enabled",
        )),
        _ if sampler => Ok(Kind::Sampler),
        _ => texture.ok_or_else(|| {
            invalid_binding(
                binding,
                "expected texture_2d<f32>, texture_2d_array<f32>, or a non-comparison sampler",
            )
        }),
    }
}

fn check_texture_sampler_budgets(
    tier: MaterialLayoutTier,
    bindings: impl Iterator<Item = Material3dBindingKind>,
) -> Result<(), ShaderCompileError> {
    let (stock_textures, stock_samplers) = match tier {
        MaterialLayoutTier::FullPbr => (14, 9),
        MaterialLayoutTier::LeanPbr => (10, 7),
        MaterialLayoutTier::UnlitCustom => (1, 1),
        MaterialLayoutTier::MToon => (14, 10),
    };
    // The wind texture and sampler in group 1 are vertex-only. Every tier already
    // reserves at least one texture and sampler in the fragment budget, so even
    // UnlitCustom's maximum group 3 layout fits the vertex limits (1 + 15).
    let mut textures = 0;
    let mut samplers = 0;
    for binding in bindings {
        match binding {
            Material3dBindingKind::Texture2d
            | Material3dBindingKind::Texture2dArray
            | Material3dBindingKind::SceneColorImage => textures += 1,
            Material3dBindingKind::Sampler | Material3dBindingKind::SceneColorSampler => {
                samplers += 1
            }
            // The reserved buffer slots already enforce one of each kind. PBR uses at most
            // seven storage and two uniform buffers per stage in groups 0–2.
            Material3dBindingKind::Uniform { .. } | Material3dBindingKind::Storage { .. } => {}
        }
    }
    for (resource, max, count) in [
        (
            "sampled textures",
            MAX_SAMPLED_TEXTURES - stock_textures,
            textures,
        ),
        ("samplers", MAX_SAMPLERS - stock_samplers, samplers),
    ] {
        if count > max {
            return Err(ShaderCompileError::BindingBudget {
                tier,
                resource,
                max,
                count,
            });
        }
    }
    Ok(())
}

fn invalid_binding(binding: u32, reason: &'static str) -> ShaderCompileError {
    ShaderCompileError::InvalidBinding { binding, reason }
}
