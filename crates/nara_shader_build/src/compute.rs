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
pub struct ReflectedBinding {
    pub group: u32,
    pub binding: u32,
    pub kind: Resource,
}

#[derive(Debug)]
pub struct ReflectedComputeEntry<'a> {
    pub entry_point: &'a str,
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
    if entry.workgroup_size_overrides.is_some() {
        return Err(format!(
            "compute entry {name} needs a fixed @workgroup_size for reflection"
        ));
    }
    let usage = info.get_entry_point(index);
    let mut bindings = Vec::new();
    let mut workgroup_storage_bytes = 0_u32;
    for (handle, global) in module.global_variables.iter() {
        if usage[handle].is_empty() {
            continue;
        }
        let ty = &module.types[global.ty].inner;
        match global.space {
            AddressSpace::Immediate => return Err("compute immediates are unsupported".into()),
            AddressSpace::WorkGroup => {
                if matches!(
                    ty,
                    TypeInner::Array {
                        size: naga::ArraySize::Pending(_),
                        ..
                    }
                ) {
                    return Err("compute workgroup storage size must be fixed".into());
                }
                // WebGPU rounds each statically used workgroup variable independently.
                workgroup_storage_bytes = ty
                    .size(module.to_ctx())
                    .checked_next_multiple_of(16)
                    .and_then(|bytes| workgroup_storage_bytes.checked_add(bytes))
                    .ok_or("compute workgroup storage size overflow")?;
                continue;
            }
            AddressSpace::Private => continue,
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
        });
    }
    Ok(ReflectedComputeEntry {
        entry_point: &entry.name,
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
