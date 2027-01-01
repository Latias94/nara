use crate::{AssetSourcePath, ImportContext};

const CHECKSUM_DOMAIN: &[u8] = b"nara.import-cache.bundle.v1\0";
pub(super) const NIC1_CODEC_VERSION: &[u8] = b"nara.import-cache.codec.v2";
// Invalidate cached product bytes independently of the NIC1 envelope.
pub(super) const COOKED_PRODUCT_FORMAT_VERSION: &[u8] = b"nara.cooked-products.v1";

/// An import key scoped to the NIC1 codec and product formats, source bytes, sidecar bytes,
/// importer version, and target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImportCacheKey(pub(super) blake3::Hash);

impl ImportCacheKey {
    pub(super) fn source_prefix(source: &[u8]) -> blake3::Hasher {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.key.v1\0");
        for bytes in [NIC1_CODEC_VERSION, COOKED_PRODUCT_FORMAT_VERSION, source] {
            hash_field(&mut hash, bytes);
        }
        hash
    }

    #[must_use]
    pub fn new(source: &[u8], meta: &[u8], importer_version: &str, target: &str) -> Self {
        Self::from_prefix(Self::source_prefix(source), meta, importer_version, target)
    }
    pub(super) fn from_prefix(
        mut hash: blake3::Hasher,
        meta: &[u8],
        importer_version: &str,
        target: &str,
    ) -> Self {
        for bytes in [meta, importer_version.as_bytes(), target.as_bytes()] {
            hash_field(&mut hash, bytes);
        }
        Self(hash.finalize())
    }

    pub(super) fn contextual(
        self,
        identity: &crate::importer::ImportIdentity,
        context: &ImportContext<'_>,
    ) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(b"nara.import-cache.context-key.v1\0");
        hash.update(self.0.as_bytes());
        // The prefix already includes the complete sidecar (compression, explicit
        // cutoff and dilation). Keep the requested target and consumer inputs distinct
        // even when they currently resolve to the same effective format.
        if context.requested_texture_profile() != nara_asset_core::TextureProfile::Default {
            hash_field(&mut hash, b"texture-profile-v3");
            hash_field(
                &mut hash,
                context.requested_texture_profile().as_str().as_bytes(),
            );
        }
        if let Some(constraints) = context.texture_constraints() {
            for product in &constraints.rgba8 {
                hash_field(&mut hash, b"requires-rgba8");
                hash_field(&mut hash, &product.to_bytes());
            }
            for product in &constraints.masks {
                hash_field(&mut hash, b"material-mask");
                hash_field(&mut hash, &product.to_bytes());
            }
            for &cutoff in &constraints.alpha_cutoffs {
                hash_field(&mut hash, b"material-cutoff");
                hash_field(&mut hash, &[cutoff]);
            }
        }
        if identity.uses_source_path {
            let path = context.source_path().map_or("", AssetSourcePath::as_str);
            hash_field(&mut hash, path.as_bytes());
            if let Some(project) = context.dependency_io() {
                hash_field(&mut hash, project.scope_prefix().as_bytes());
                hash_field(&mut hash, project.entry_path().as_bytes());
            }
        }
        if let Some(fingerprint) = identity.settings {
            hash_field(&mut hash, b"importer-settings");
            hash_field(&mut hash, &fingerprint.to_le_bytes());
        }
        Self(hash.finalize())
    }

    pub(super) fn filename(self) -> String {
        format!("bundle-{}.bin", self.0.to_hex())
    }

    pub(super) fn checksum(self) -> blake3::Hasher {
        let mut hash = blake3::Hasher::new();
        hash.update(CHECKSUM_DOMAIN);
        hash.update(self.0.as_bytes());
        hash
    }
}

pub(super) fn hash_field(hash: &mut blake3::Hasher, bytes: &[u8]) {
    hash.update(&(bytes.len() as u64).to_le_bytes());
    crate::hash::update(hash, bytes);
}
