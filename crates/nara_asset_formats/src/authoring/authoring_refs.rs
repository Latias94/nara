//! Authoring document references and structured RON extraction.
#[cfg(test)]
use crate::AssetId;
pub use nara_asset_core::authoring_refs::*;
use nara_core::vfs::VfsPath;

/// Decode a schema and select its asset fields in schema order. RON skips line and nested
/// block comments while preserving quoted literals. Resolve aliases in the author's scope
/// and project auxiliary products onto their owning source for file operations.
#[cfg(feature = "authoring")]
pub fn extract_structured_ron_refs<'de, T, I>(
    text: &'de str,
    scope: &crate::AssetPathScope,
    select: impl FnOnce(T) -> I,
) -> std::io::Result<Vec<AuthoringRefTarget>>
where
    T: serde::Deserialize<'de>,
    I: IntoIterator<Item = crate::AssetRef>,
{
    use crate::AssetRef;

    let document = crate::parse_authoring_ron(text)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    select(document)
        .into_iter()
        .map(|reference| match reference {
            AssetRef::Path(path) => {
                VfsPath::new(scope.resolve(&path).as_str()).map(AuthoringRefTarget::Path)
            }
            AssetRef::StableId(id) => Ok(AuthoringRefTarget::AssetId(id)),
            AssetRef::Product(product) => Ok(AuthoringRefTarget::AssetId(product.source_id())),
        })
        .collect()
}

#[cfg(test)]
#[path = "../../tests/unit/authoring_refs.rs"]
mod tests;
