//! Portable compute shader products. Only authoring builds parse shader source.

mod cooked;

use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputeShaderStorageAccess {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputeShaderBindingKind {
    UniformBuffer { min_size: u32 },
    StorageBuffer { read_only: bool, min_size: u32 },
    SampledTexture,
    StorageTexture(ComputeShaderStorageAccess),
    Sampler,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComputeShaderBinding {
    pub group: u32,
    pub binding: u32,
    pub kind: ComputeShaderBindingKind,
}

/// Resources statically used by this entry, sorted by group and binding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeShaderEntry {
    pub entry_point: String,
    pub workgroup_size: [u32; 3],
    pub workgroup_storage_bytes: u32,
    pub bindings: Vec<ComputeShaderBinding>,
}

#[derive(Debug, Clone)]
pub struct ComputeShaderAsset(Arc<ComputeShaderData>);

#[derive(Debug)]
struct ComputeShaderData {
    wgsl: String,
    entries: Vec<ComputeShaderEntry>,
    hash: [u8; 32],
}

impl ComputeShaderAsset {
    fn new(wgsl: String, entries: Vec<ComputeShaderEntry>) -> Result<Self, ComputeShaderError> {
        cooked::validate(&wgsl, &entries)?;
        let hash = *blake3::hash(wgsl.as_bytes()).as_bytes();
        Ok(Self(Arc::new(ComputeShaderData {
            wgsl,
            entries,
            hash,
        })))
    }

    pub fn wgsl(&self) -> &str {
        &self.0.wgsl
    }

    /// All compute entries in ascending name order.
    pub fn entries(&self) -> &[ComputeShaderEntry] {
        &self.0.entries
    }

    pub fn entry(&self, name: &str) -> Option<&ComputeShaderEntry> {
        let entries = self.entries();
        entries
            .binary_search_by_key(&name, |e| e.entry_point.as_str())
            .ok()
            .map(|i| &entries[i])
    }

    /// The lexicographically first compute entry. Empty modules are rejected at admission.
    pub fn primary_entry(&self) -> &ComputeShaderEntry {
        &self.entries()[0]
    }

    /// BLAKE3 of the validated WGSL. Pair with an entry name for pipeline caching.
    pub fn content_hash(&self) -> [u8; 32] {
        self.0.hash
    }

    /// Loads a trusted NCSP product without invoking a shader compiler in any profile.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, ComputeShaderError> {
        let (wgsl, entries) = cooked::decode(bytes)?;
        Self::new(wgsl.to_owned(), entries)
    }

    #[cfg(feature = "shader-reflect")]
    pub fn from_wgsl(wgsl: impl Into<String>) -> Result<Self, ComputeShaderError> {
        use super::wgsl::{parse_wgsl, validate_wgsl};
        let wgsl = wgsl.into();
        if wgsl.len() > super::MAX_SHADER_SOURCE_BYTES {
            return Err(ComputeShaderError::SourceLimit);
        }
        let module = parse_wgsl(&wgsl).map_err(ComputeShaderError::Wgsl)?;
        let info = validate_wgsl(&module, &wgsl).map_err(ComputeShaderError::Wgsl)?;
        Self::from_module(wgsl, &module, &info)
    }

    #[cfg(feature = "shader-reflect")]
    pub(super) fn from_module(
        wgsl: String,
        module: &naga::Module,
        info: &naga::valid::ModuleInfo,
    ) -> Result<Self, ComputeShaderError> {
        use nara_shader_build::compute::reflect_all;
        if module
            .entry_points
            .iter()
            .filter(|e| e.stage == naga::ShaderStage::Compute)
            .count()
            > cooked::MAX_ENTRIES
        {
            return Err(ComputeShaderError::Reflection(
                "too many compute entry points".into(),
            ));
        }
        let entries = reflect_all(module, info)
            .map_err(ComputeShaderError::Reflection)?
            .into_iter()
            .map(|entry| ComputeShaderEntry {
                entry_point: entry.entry_point.to_owned(),
                workgroup_size: entry.workgroup_size,
                workgroup_storage_bytes: entry.workgroup_storage_bytes,
                bindings: entry
                    .bindings
                    .into_iter()
                    .map(|b| ComputeShaderBinding {
                        group: b.group,
                        binding: b.binding,
                        kind: b.kind.into(),
                    })
                    .collect(),
            })
            .collect();
        Self::new(wgsl, entries)
    }

    #[cfg(feature = "shader-reflect")]
    pub fn cook_wgsl(wgsl: &str) -> Result<Vec<u8>, ComputeShaderError> {
        Self::from_wgsl(wgsl)?.encode()
    }

    #[cfg(feature = "shader-reflect")]
    pub(super) fn encode(&self) -> Result<Vec<u8>, ComputeShaderError> {
        cooked::encode(self.wgsl(), self.entries())
    }

    #[cfg(feature = "shader-wesl")]
    pub fn from_wesl(source: super::WeslSource<'_>) -> Result<Self, ComputeShaderError> {
        super::wesl::compute_asset(source, |stem, _| {
            Err(format!("no project module resolver for {stem}"))
        })
    }

    #[cfg(feature = "shader-wesl")]
    pub fn cook_wesl(source: super::WeslSource<'_>) -> Result<Vec<u8>, ComputeShaderError> {
        Self::from_wesl(source)?.encode()
    }
}

#[cfg(feature = "shader-reflect")]
impl From<nara_shader_build::compute::Resource> for ComputeShaderBindingKind {
    fn from(kind: nara_shader_build::compute::Resource) -> Self {
        use nara_shader_build::compute::{Resource, StorageTextureAccess as Access};
        match kind {
            Resource::UniformBuffer { min_size } => Self::UniformBuffer { min_size },
            Resource::StorageBuffer {
                read_only,
                min_size,
            } => Self::StorageBuffer {
                read_only,
                min_size,
            },
            Resource::SampledTexture => Self::SampledTexture,
            Resource::StorageTexture(access) => Self::StorageTexture(match access {
                Access::ReadOnly => ComputeShaderStorageAccess::ReadOnly,
                Access::WriteOnly => ComputeShaderStorageAccess::WriteOnly,
                Access::ReadWrite => ComputeShaderStorageAccess::ReadWrite,
            }),
            Resource::Sampler => Self::Sampler,
        }
    }
}

#[cfg(feature = "runtime")]
#[derive(Debug, Default, Clone, Copy)]
pub struct ComputeShaderLoader;

#[cfg(feature = "runtime")]
impl nara_asset::AssetLoader for ComputeShaderLoader {
    type Asset = ComputeShaderAsset;
    type Error = ComputeShaderError;

    fn cooked_kind(&self) -> Option<nara_asset_core::NpakEntryKind> {
        Some(nara_asset_core::NpakEntryKind::ComputeShader)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut nara_asset::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        if context.mode() != nara_asset::RuntimeAssetMode::Cooked {
            return Err(ComputeShaderError::SourceUnsupported);
        }
        ComputeShaderAsset::from_cooked(bytes)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ComputeShaderError {
    #[error("compute shader source exceeds the 1 MiB limit")]
    SourceLimit,
    #[error("compute shader WGSL validation failed\n{0}")]
    Wgsl(String),
    #[error("compute shader WESL compilation failed\n{0}")]
    Wesl(String),
    #[error("compute shader reflection failed\n{0}")]
    Reflection(String),
    #[error("invalid cooked compute shader: {0}")]
    Cooked(&'static str),
    #[error("load compute shaders from a cooked archive or a project import mount")]
    SourceUnsupported,
}
