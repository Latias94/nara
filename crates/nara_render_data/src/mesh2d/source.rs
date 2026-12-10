use std::{fmt, marker::PhantomData};

use nara_asset::{
    AssetProductRef, ImportError, ImportedBundle, ImportedProduct, ImporterRegistry,
    MESH_2D_EXTENSIONS, MESH_2D_IMPORTER, NpakEntryKind,
};
use nara_core::Vec2;
use serde::{Deserialize, Deserializer, de};

use super::{
    MAX_MESH2D_INDICES, MAX_MESH2D_VERTICES, Mesh2dAsset, Mesh2dError, Mesh2dVertex, SkinWeight2d,
    cooked::{SKINNED_VERSION, VERSION},
};

pub const MAX_MESH2D_SOURCE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Deserialize)]
#[serde(rename = "Mesh2d", deny_unknown_fields)]
pub struct Mesh2dSourceDocument {
    pub version: u16,
    #[serde(deserialize_with = "bounded_list::<_, _, MAX_MESH2D_VERTICES>")]
    pub vertices: Vec<Mesh2dVertex>,
    #[serde(deserialize_with = "bounded_list::<_, _, MAX_MESH2D_INDICES>")]
    pub indices: Vec<u32>,
    #[serde(
        default,
        deserialize_with = "bounded_list::<_, _, MAX_MESH2D_VERTICES>"
    )]
    pub skin_weights: Vec<SkinWeight2d>,
}

impl Mesh2dSourceDocument {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, Mesh2dError> {
        if bytes.len() > MAX_MESH2D_SOURCE_BYTES {
            return Err(Mesh2dError::SourceTooLarge);
        }
        let document: Self = ron::from_str(std::str::from_utf8(bytes)?)?;
        document.validate_version()?;
        Ok(document)
    }

    pub fn into_asset(self) -> Result<Mesh2dAsset, Mesh2dError> {
        self.validate_version()?;
        if self.version == SKINNED_VERSION {
            Mesh2dAsset::new_skinned(self.vertices, self.indices, self.skin_weights)
        } else {
            Mesh2dAsset::new(self.vertices, self.indices)
        }
    }

    fn validate_version(&self) -> Result<(), Mesh2dError> {
        match self.version {
            VERSION if self.skin_weights.is_empty() => Ok(()),
            VERSION => Err(Mesh2dError::InvalidGeometry(
                "skin weights require mesh version 2",
            )),
            SKINNED_VERSION => Ok(()),
            version => Err(Mesh2dError::UnsupportedVersion(version)),
        }
    }
}

impl Mesh2dAsset {
    pub fn from_ron(source: &str) -> Result<Self, Mesh2dError> {
        Mesh2dSourceDocument::from_bytes(source.as_bytes())?.into_asset()
    }
}

pub fn register_mesh2d_importer(registry: &mut ImporterRegistry) -> Result<(), ImportError> {
    registry.register_limited_path_independent_adapter_with_extensions(
        MESH_2D_IMPORTER,
        "nara.mesh2d.nms2.v2",
        MAX_MESH2D_SOURCE_BYTES,
        MESH_2D_EXTENSIONS,
        |bytes, context| {
            let cooked = Mesh2dSourceDocument::from_bytes(bytes)
                .and_then(Mesh2dSourceDocument::into_asset)
                .and_then(|asset| asset.encode_cooked())
                .map_err(ImportError::adapter)?;
            let primary = ImportedProduct::new(
                AssetProductRef::primary(context.source_id()),
                NpakEntryKind::Mesh2d,
                cooked,
                Vec::new(),
            );
            ImportedBundle::new(primary, Vec::new())
        },
    )
}

pub(super) fn vector<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec2, D::Error> {
    <[f32; 2]>::deserialize(deserializer).map(Vec2::from_array)
}

fn bounded_list<'de, D: Deserializer<'de>, T: Deserialize<'de>, const LIMIT: usize>(
    deserializer: D,
) -> Result<Vec<T>, D::Error> {
    struct List<T, const LIMIT: usize>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const LIMIT: usize> de::Visitor<'de> for List<T, LIMIT> {
        type Value = Vec<T>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "a list of at most {LIMIT} entries")
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut sequence: A) -> Result<Vec<T>, A::Error> {
            let mut values = Vec::new();
            while let Some(value) = sequence.next_element()? {
                if values.len() == LIMIT {
                    return Err(de::Error::invalid_length(LIMIT + 1, &self));
                }
                values.try_reserve(1).map_err(de::Error::custom)?;
                values.push(value);
            }
            Ok(values)
        }
    }
    deserializer.deserialize_seq(List::<T, LIMIT>(PhantomData))
}
