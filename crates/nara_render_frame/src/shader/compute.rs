//! Portable compute shader products. Only authoring builds parse shader source.

use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputeShaderStorageAccess {
    ReadOnly,
    WriteOnly,
    ReadWrite,
}

// The public associated constants also let callers name these values through
// the binding kind when importing just the portable shader API.
macro_rules! tags {
    ($name:ident { $($variant:ident => $constant:ident = $tag:literal),+ $(,)? }) => {
        #[repr(u8)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum $name { $($variant = $tag),+ }
        impl $name {
            fn decode(tag: u8) -> Result<Self, ComputeShaderError> {
                match tag { $($tag => Ok(Self::$variant),)+ _ => Err(ComputeShaderError::Cooked("invalid compute resource tag")) }
            }
        }
        impl ComputeShaderBindingKind { $(pub const $constant: $name = $name::$variant;)+ }
    }
}
tags!(View {
    D1 => D1 = 1, D2 => D2 = 2, D2Array => D2_ARRAY = 3, D3 => D3 = 4, Cube => CUBE = 5, CubeArray => CUBE_ARRAY = 6,
});
tags!(Sample {
    Float => FLOAT = 1, FilterableFloat => FILTERABLE_FLOAT = 2, Uint => UINT = 3, Sint => SINT = 4, Depth => DEPTH = 5,
});
macro_rules! storage_formats {
    ($($variant:ident => $constant:ident = $tag:literal),+ $(,)?) => {
        tags!(Format { $($variant => $constant = $tag),+ });
        #[cfg(feature="shader-reflect")]
        impl From<naga::StorageFormat> for Format {
            fn from(format:naga::StorageFormat) -> Self {
                match format { $(naga::StorageFormat::$variant => Self::$variant,)+ }
            }
        }
    }
}
storage_formats! {
    R8Unorm => R8UNORM = 1,
    R8Snorm => R8SNORM = 2,
    R8Uint => R8UINT = 3,
    R8Sint => R8SINT = 4,
    R16Uint => R16UINT = 5,
    R16Sint => R16SINT = 6,
    R16Float => R16FLOAT = 7,
    Rg8Unorm => RG8UNORM = 8,
    Rg8Snorm => RG8SNORM = 9,
    Rg8Uint => RG8UINT = 10,
    Rg8Sint => RG8SINT = 11,
    R32Uint => R32UINT = 12,
    R32Sint => R32SINT = 13,
    R32Float => R32FLOAT = 14,
    Rg16Uint => RG16UINT = 15,
    Rg16Sint => RG16SINT = 16,
    Rg16Float => RG16FLOAT = 17,
    Rgba8Unorm => RGBA8UNORM = 18,
    Rgba8Snorm => RGBA8SNORM = 19,
    Rgba8Uint => RGBA8UINT = 20,
    Rgba8Sint => RGBA8SINT = 21,
    Bgra8Unorm => BGRA8UNORM = 22,
    Rgb10a2Uint => RGB10A2UINT = 23,
    Rgb10a2Unorm => RGB10A2UNORM = 24,
    Rg11b10Ufloat => RG11B10UFLOAT = 25,
    R64Uint => R64UINT = 26,
    Rg32Uint => RG32UINT = 27,
    Rg32Sint => RG32SINT = 28,
    Rg32Float => RG32FLOAT = 29,
    Rgba16Uint => RGBA16UINT = 30,
    Rgba16Sint => RGBA16SINT = 31,
    Rgba16Float => RGBA16FLOAT = 32,
    Rgba32Uint => RGBA32UINT = 33,
    Rgba32Sint => RGBA32SINT = 34,
    Rgba32Float => RGBA32FLOAT = 35,
    R16Unorm => R16UNORM = 36,
    R16Snorm => R16SNORM = 37,
    Rg16Unorm => RG16UNORM = 38,
    Rg16Snorm => RG16SNORM = 39,
    Rgba16Unorm => RGBA16UNORM = 40,
    Rgba16Snorm => RGBA16SNORM = 41,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComputeShaderBindingKind {
    UniformBuffer {
        min_size: u32,
    },
    StorageBuffer {
        read_only: bool,
        min_size: u32,
    },
    SampledTexture {
        view: View,
        sample: Sample,
        multisampled: bool,
    },
    StorageTexture {
        view: View,
        format: Format,
        access: ComputeShaderStorageAccess,
    },
    Sampler {
        comparison: bool,
    },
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
        wire::validate(&wgsl, &entries)?;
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
        let (wgsl, entries) = wire::decode(bytes)?;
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
            > wire::MAX_ENTRIES
        {
            return Err(ComputeShaderError::Reflection(
                "too many compute entry points".into(),
            ));
        }
        let entries = reflect_all(module, info)
            .map_err(ComputeShaderError::Reflection)?
            .into_iter()
            .map(|entry| {
                Ok(ComputeShaderEntry {
                    entry_point: entry.entry_point.to_owned(),
                    workgroup_size: entry.workgroup_size,
                    workgroup_storage_bytes: entry.workgroup_storage_bytes,
                    bindings: entry
                        .bindings
                        .into_iter()
                        .map(ComputeShaderBinding::try_from)
                        .collect::<Result<Vec<_>, _>>()?,
                })
            })
            .collect::<Result<Vec<_>, ComputeShaderError>>()?;
        Self::new(wgsl, entries)
    }

    #[cfg(feature = "shader-reflect")]
    pub fn cook_wgsl(wgsl: &str) -> Result<Vec<u8>, ComputeShaderError> {
        Self::from_wgsl(wgsl)?.encode()
    }

    #[cfg(feature = "shader-reflect")]
    pub(super) fn encode(&self) -> Result<Vec<u8>, ComputeShaderError> {
        wire::encode(self.wgsl(), self.entries())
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
impl TryFrom<nara_shader_build::compute::ReflectedBinding> for ComputeShaderBinding {
    type Error = ComputeShaderError;
    fn try_from(b: nara_shader_build::compute::ReflectedBinding) -> Result<Self, Self::Error> {
        use ComputeShaderBindingKind as K;
        use naga::{ImageClass, ImageDimension as D, ScalarKind};
        use nara_shader_build::compute::{Resource, ResourceAbi, StorageTextureAccess as Access};
        let invalid = || ComputeShaderError::Reflection("unsupported compute resource ABI".into());
        let kind = match (b.kind, b.abi) {
            (Resource::UniformBuffer { min_size }, ResourceAbi::Buffer) => {
                K::UniformBuffer { min_size }
            }
            (
                Resource::StorageBuffer {
                    read_only,
                    min_size,
                },
                ResourceAbi::Buffer,
            ) => K::StorageBuffer {
                read_only,
                min_size,
            },
            (Resource::Sampler, ResourceAbi::Sampler { comparison }) => K::Sampler { comparison },
            (
                kind,
                ResourceAbi::Texture {
                    dim,
                    arrayed,
                    class,
                    filterable,
                },
            ) => {
                let view = match (dim, arrayed) {
                    (D::D1, false) => View::D1,
                    (D::D2, false) => View::D2,
                    (D::D2, true) => View::D2Array,
                    (D::D3, false) => View::D3,
                    (D::Cube, false) => View::Cube,
                    (D::Cube, true) => View::CubeArray,
                    _ => return Err(invalid()),
                };
                match (kind, class) {
                    (Resource::SampledTexture, ImageClass::Depth { multi }) => K::SampledTexture {
                        view,
                        sample: Sample::Depth,
                        multisampled: multi,
                    },
                    (Resource::SampledTexture, ImageClass::Sampled { kind, multi }) => {
                        K::SampledTexture {
                            view,
                            multisampled: multi,
                            sample: match kind {
                                ScalarKind::Float if filterable => Sample::FilterableFloat,
                                ScalarKind::Float => Sample::Float,
                                ScalarKind::Uint => Sample::Uint,
                                ScalarKind::Sint => Sample::Sint,
                                _ => return Err(invalid()),
                            },
                        }
                    }
                    (Resource::StorageTexture(access), ImageClass::Storage { format, .. }) => {
                        K::StorageTexture {
                            view,
                            format: Format::from(format),
                            access: match access {
                                Access::ReadOnly => ComputeShaderStorageAccess::ReadOnly,
                                Access::WriteOnly => ComputeShaderStorageAccess::WriteOnly,
                                Access::ReadWrite => ComputeShaderStorageAccess::ReadWrite,
                            },
                        }
                    }
                    _ => return Err(invalid()),
                }
            }
            _ => return Err(invalid()),
        };
        Ok(Self {
            group: b.group,
            binding: b.binding,
            kind,
        })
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

// NCSP keeps the bounded base directory and adds a checked, slot-ordered
// resource stream for modules with handles. Buffer-only directories are complete.
#[path = "compute"]
mod wire {
    use super::{
        ComputeShaderBindingKind as Abi, ComputeShaderError, ComputeShaderStorageAccess, Format,
        Sample, View,
    };
    use ComputeShaderError::Cooked;
    use nara_core::wire::ByteReader;
    mod cooked;
    #[cfg(feature = "shader-reflect")]
    pub(super) const MAX_ENTRIES: usize = cooked::MAX_ENTRIES;
    const MAX: usize = 4 * crate::shader::MAX_SHADER_SOURCE_BYTES;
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

    fn directory(entries: &[super::ComputeShaderEntry]) -> Vec<ComputeShaderEntry> {
        use ComputeShaderBindingKind as K;
        entries
            .iter()
            .map(|e| ComputeShaderEntry {
                entry_point: e.entry_point.clone(),
                workgroup_size: e.workgroup_size,
                workgroup_storage_bytes: e.workgroup_storage_bytes,
                bindings: e
                    .bindings
                    .iter()
                    .map(|b| ComputeShaderBinding {
                        group: b.group,
                        binding: b.binding,
                        kind: match b.kind {
                            Abi::UniformBuffer { min_size } => K::UniformBuffer { min_size },
                            Abi::StorageBuffer {
                                min_size,
                                read_only,
                            } => K::StorageBuffer {
                                min_size,
                                read_only,
                            },
                            Abi::SampledTexture { .. } => K::SampledTexture,
                            Abi::StorageTexture { access, .. } => K::StorageTexture(access),
                            Abi::Sampler { .. } => K::Sampler,
                        },
                    })
                    .collect(),
            })
            .collect()
    }
    pub(super) fn validate(
        source: &str,
        entries: &[super::ComputeShaderEntry],
    ) -> Result<(), ComputeShaderError> {
        cooked::validate(source, &directory(entries))
    }
    #[cfg(feature = "shader-reflect")]
    pub(super) fn encode(
        source: &str,
        entries: &[super::ComputeShaderEntry],
    ) -> Result<Vec<u8>, ComputeShaderError> {
        let base = cooked::encode(source, &directory(entries))?;
        let mut handles = entries
            .iter()
            .flat_map(|e| &e.bindings)
            .filter(|b| {
                !matches!(
                    b.kind,
                    Abi::UniformBuffer { .. } | Abi::StorageBuffer { .. }
                )
            })
            .peekable();
        if handles.peek().is_none() {
            return Ok(base);
        }
        let mut out = nara_core::wire::BoundedByteWriter::new(MAX);
        out.put_bytes(b"NCSP")?;
        out.put_u16(2)?;
        out.put_bytes_u32(&base, MAX)?;
        for b in handles {
            out.put_u32(b.group)?;
            out.put_u32(b.binding)?;
            match b.kind {
                Abi::SampledTexture {
                    view,
                    sample,
                    multisampled,
                } => {
                    out.put_u8(view as u8)?;
                    out.put_u8(sample as u8)?;
                    out.put_bool(multisampled)?;
                }
                Abi::StorageTexture { view, format, .. } => {
                    out.put_u8(view as u8)?;
                    out.put_u8(format as u8)?;
                }
                Abi::Sampler { comparison } => out.put_bool(comparison)?,
                _ => unreachable!(),
            }
        }
        let digest = blake3::hash(out.as_slice());
        out.put_bytes(digest.as_bytes())?;
        Ok(out.into_bytes())
    }
    pub(super) fn decode(
        bytes: &[u8],
    ) -> Result<(&str, Vec<super::ComputeShaderEntry>), ComputeShaderError> {
        use ComputeShaderBindingKind as K;
        if bytes.len() > MAX {
            return Err(Cooked("oversized envelope"));
        }
        let typed = bytes.starts_with(b"NCSP\x02\x00");
        let (base, mut fields) = if typed {
            let (body, digest) = bytes
                .split_last_chunk::<32>()
                .ok_or(Cooked("missing ABI digest"))?;
            if blake3::hash(body).as_bytes() != digest {
                return Err(Cooked("ABI digest mismatch"));
            }
            let mut r = ByteReader::new(body);
            r.expect_header(b"NCSP", 2)?;
            (r.bytes_u32(MAX)?, r)
        } else {
            (bytes, ByteReader::new(&[]))
        };
        let (source, entries) = cooked::decode(base)?;
        let mut result = Vec::with_capacity(entries.len());
        let mut has_handles = false;
        for entry in entries {
            let mut bindings = Vec::with_capacity(entry.bindings.len());
            for b in entry.bindings {
                if !matches!(b.kind, K::UniformBuffer { .. } | K::StorageBuffer { .. }) {
                    has_handles = true;
                    if (fields.u32()?, fields.u32()?) != (b.group, b.binding) {
                        return Err(Cooked("resource slot mismatch"));
                    }
                }
                let kind = match b.kind {
                    K::UniformBuffer { min_size } => Abi::UniformBuffer { min_size },
                    K::StorageBuffer {
                        min_size,
                        read_only,
                    } => Abi::StorageBuffer {
                        min_size,
                        read_only,
                    },
                    K::SampledTexture => Abi::SampledTexture {
                        view: View::decode(fields.u8()?)?,
                        sample: Sample::decode(fields.u8()?)?,
                        multisampled: fields.bool()?,
                    },
                    K::StorageTexture(access) => Abi::StorageTexture {
                        view: View::decode(fields.u8()?)?,
                        format: Format::decode(fields.u8()?)?,
                        access,
                    },
                    K::Sampler => Abi::Sampler {
                        comparison: fields.bool()?,
                    },
                };
                bindings.push(super::ComputeShaderBinding {
                    group: b.group,
                    binding: b.binding,
                    kind,
                });
            }
            result.push(super::ComputeShaderEntry {
                entry_point: entry.entry_point,
                workgroup_size: entry.workgroup_size,
                workgroup_storage_bytes: entry.workgroup_storage_bytes,
                bindings,
            });
        }
        fields.finish()?;
        if typed != has_handles {
            return Err(Cooked("unexpected resource stream"));
        }
        Ok((source, result))
    }
}
