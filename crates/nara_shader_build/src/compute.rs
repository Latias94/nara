//! Entry-specific compute reflection shared by stock builds and dynamic WGSL pipelines.

use naga::{AddressSpace, ImageClass, StorageAccess, TypeInner, valid::ModuleInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageTextureAccess {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Resource {
    UniformBuffer { min_size: u32 },
    StorageBuffer { read_only: bool, min_size: u32 },
    SampledTexture,
    StorageTexture(StorageTextureAccess),
    Sampler,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceAbi {
    Buffer,
    Texture {
        dim: naga::ImageDimension,
        arrayed: bool,
        class: ImageClass,
        filterable: bool,
    },
    Sampler {
        comparison: bool,
    },
}

impl ResourceAbi {
    /// Canonical handle type for generated catalogs that do not link Naga.
    pub fn handle_type(self) -> Option<String> {
        use naga::common::wgsl::TypeContext;
        let ty = match self {
            Self::Buffer => return None,
            Self::Texture {
                dim,
                arrayed,
                class,
                ..
            } => TypeInner::Image {
                dim,
                arrayed,
                class,
            },
            Self::Sampler { comparison } => TypeInner::Sampler { comparison },
        };
        let mut name = String::new();
        naga::UniqueArena::default()
            .write_type_inner(&ty, &mut name)
            .expect("formatting into String");
        Some(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReflectedBinding {
    pub group: u32,
    pub binding: u32,
    /// Binding category and buffer layout used by renderer pipelines.
    pub kind: Resource,
    /// Handle layout, including all texture class and comparison properties.
    pub abi: ResourceAbi,
}

#[derive(Debug)]
pub struct ReflectedComputeEntry<'a> {
    pub entry_point: &'a str,
    /// Shader module creation checks every global, including unused bindings.
    pub module_bind_groups: u32,
    pub workgroup_size: [u32; 3],
    pub workgroup_storage_bytes: u32,
    pub bindings: Vec<ReflectedBinding>,
}

/// Reflects a validated module. `info` must come from validation of this exact module.
pub fn reflect<'a>(
    module: &'a naga::Module,
    info: &ModuleInfo,
    name: &str,
) -> Result<ReflectedComputeEntry<'a>, String> {
    let (index, entry) = module
        .entry_points
        .iter()
        .enumerate()
        .find(|(_, entry)| entry.stage == naga::ShaderStage::Compute && entry.name == name)
        .ok_or_else(|| format!("missing compute entry point {name:?}"))?;
    let workgroup_storage_bytes = crate::wgsl::core_workgroup_bytes(module, info, index)?;
    let usage = info.get_entry_point(index);
    let mut bindings = Vec::new();
    let mut module_bind_groups = 0;

    for (handle, global) in module.global_variables.iter() {
        if let Some(binding) = global.binding {
            module_bind_groups = module_bind_groups.max(
                binding
                    .group
                    .checked_add(1)
                    .ok_or("compute group index overflow")?,
            );
        }
        if usage[handle].is_empty() {
            continue;
        }
        let ty = &module.types[global.ty].inner;
        match global.space {
            AddressSpace::Immediate => return Err("compute immediates are unsupported".into()),
            AddressSpace::WorkGroup | AddressSpace::Private => continue,
            _ => {}
        }
        let binding = global.binding.ok_or("missing compute resource binding")?;
        let min_size = || ty.size(module.to_ctx());
        let kind = match (global.space, ty) {
            (_, TypeInner::BindingArray { .. }) => {
                return Err("unsupported compute binding array".into());
            }
            (AddressSpace::Storage { access }, _) => Resource::StorageBuffer {
                read_only: access == StorageAccess::LOAD,
                min_size: min_size(),
            },
            (AddressSpace::Uniform, _) => Resource::UniformBuffer {
                min_size: min_size(),
            },
            (AddressSpace::Handle, TypeInner::Image { class, .. }) => match class {
                ImageClass::Storage { access, .. } => {
                    let access = if *access == StorageAccess::LOAD {
                        StorageTextureAccess::ReadOnly
                    } else if *access == StorageAccess::STORE {
                        StorageTextureAccess::WriteOnly
                    } else if *access == (StorageAccess::LOAD | StorageAccess::STORE) {
                        StorageTextureAccess::ReadWrite
                    } else {
                        return Err("unsupported compute storage texture access".into());
                    };
                    Resource::StorageTexture(access)
                }
                ImageClass::Sampled { .. } | ImageClass::Depth { .. } => Resource::SampledTexture,
                _ => return Err("unsupported compute resource type".into()),
            },
            (AddressSpace::Handle, TypeInner::Sampler { .. }) => Resource::Sampler,
            _ => return Err("unsupported compute resource type".into()),
        };
        bindings.push(ReflectedBinding {
            group: binding.group,
            binding: binding.binding,
            kind,
            abi: match *ty {
                TypeInner::Image {
                    dim,
                    arrayed,
                    class,
                } => ResourceAbi::Texture {
                    dim,
                    arrayed,
                    class,
                    filterable: matches!(
                        class,
                        ImageClass::Sampled {
                            kind: naga::ScalarKind::Float,
                            ..
                        }
                    ) && usage.sampling_set.iter().any(|pair| pair.image == handle),
                },
                TypeInner::Sampler { comparison } => ResourceAbi::Sampler { comparison },
                _ => ResourceAbi::Buffer,
            },
        });
    }
    Ok(ReflectedComputeEntry {
        entry_point: &entry.name,
        module_bind_groups,
        workgroup_size: entry.workgroup_size,
        workgroup_storage_bytes,
        bindings,
    })
}

/// Reflects every compute entry in name order, with bindings ordered by (group, binding).
/// As for [`reflect`], the validation info must belong to this module.
pub fn reflect_all<'a>(
    module: &'a naga::Module,
    info: &ModuleInfo,
) -> Result<Vec<ReflectedComputeEntry<'a>>, String> {
    let mut entries = Vec::new();
    for entry in &module.entry_points {
        if entry.stage == naga::ShaderStage::Compute {
            let mut reflected = reflect(module, info, &entry.name)?;
            reflected
                .bindings
                .sort_unstable_by_key(|b| (b.group, b.binding));
            entries.push(reflected);
        }
    }
    if entries.is_empty() {
        return Err("a compute shader must declare at least one @compute entry point".into());
    }
    entries.sort_unstable_by_key(|entry| entry.entry_point);
    Ok(entries)
}

#[cfg(test)]
#[path = "../tests/unit/compute.rs"]
mod tests;
