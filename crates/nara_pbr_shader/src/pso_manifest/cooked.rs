//! NPSO v1 stores a little-endian version and count, fixed-width rows, and a trailing BLAKE3.
//! Row flags identify two booleans and the presence of each optional 32-byte field.

use super::{
    AssetProductRef, BlendMode, MAX_ENTRIES, MaterialLayoutTier, MeshTopology, PsoAlphaMode,
    PsoManifest, PsoManifestEntry, PsoManifestError, PsoPassMask, VERSION,
};

const HEADER_BYTES: usize = 12;
const ROW_BYTES: usize = 69;
const DIGEST_BYTES: usize = 32;
const DOUBLE_SIDED: u8 = 1 << 0;
const SCENE_COLOR: u8 = 1 << 1;
const CUSTOM_SHADER: u8 = 1 << 2;
const SHADER_DIGEST: u8 = 1 << 3;
const KNOWN_FLAGS: u8 = DOUBLE_SIDED | SCENE_COLOR | CUSTOM_SHADER | SHADER_DIGEST;

pub const MAX_PSO_MANIFEST_COOKED_BYTES: usize =
    HEADER_BYTES + MAX_ENTRIES * ROW_BYTES + DIGEST_BYTES;

impl PsoManifest {
    /// Encodes the canonical manifest for runtime prewarming.
    #[must_use]
    pub fn encode_cooked(&self) -> Vec<u8> {
        let entries = self.entries();
        let mut bytes = Vec::with_capacity(HEADER_BYTES + entries.len() * ROW_BYTES + DIGEST_BYTES);
        bytes.extend_from_slice(b"NPSO");
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for entry in entries {
            let flags = (u8::from(entry.double_sided) * DOUBLE_SIDED)
                | (u8::from(entry.uses_scene_color) * SCENE_COLOR)
                | (u8::from(entry.custom_shader.is_some()) * CUSTOM_SHADER)
                | (u8::from(entry.shader_digest.is_some()) * SHADER_DIGEST);
            bytes.extend_from_slice(&[
                entry.tier as u8,
                match entry.alpha {
                    PsoAlphaMode::Opaque => 0,
                    PsoAlphaMode::Mask => 1,
                    PsoAlphaMode::Blend(BlendMode::Premultiplied) => 2,
                    PsoAlphaMode::Blend(BlendMode::Straight) => 3,
                    PsoAlphaMode::Blend(BlendMode::Additive) => 4,
                },
                entry.topology as u8,
                flags,
                entry.passes.0,
            ]);
            bytes.extend_from_slice(
                &entry
                    .custom_shader
                    .map_or([0; 32], AssetProductRef::to_bytes),
            );
            bytes.extend_from_slice(&entry.shader_digest.unwrap_or([0; 32]));
        }
        let digest = blake3::hash(&bytes);
        bytes.extend_from_slice(digest.as_bytes());
        bytes
    }

    /// Verifies a bounded NPSO record and requires canonical order and unique variants.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, PsoManifestError> {
        use PsoManifestError as Error;

        if bytes.len() > MAX_PSO_MANIFEST_COOKED_BYTES {
            return Err(Error::Limit);
        }
        let (body, digest) = bytes
            .split_last_chunk::<DIGEST_BYTES>()
            .ok_or(Error::Format("length"))?;
        let (header, rows) = body
            .split_first_chunk::<HEADER_BYTES>()
            .ok_or(Error::Format("header"))?;
        let [magic, version, count] = header.as_chunks::<4>().0 else {
            return Err(Error::Format("header"));
        };
        if magic != b"NPSO" {
            return Err(Error::Format("magic"));
        }
        let version = u32::from_le_bytes(*version);
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let count = u32::from_le_bytes(*count) as usize;
        if count > MAX_ENTRIES {
            return Err(Error::Limit);
        }
        if rows.len() != count * ROW_BYTES {
            return Err(Error::Format("entry count"));
        }
        if blake3::hash(body).as_bytes() != digest {
            return Err(Error::Digest);
        }
        let entries = rows
            .as_chunks::<ROW_BYTES>()
            .0
            .iter()
            .map(read_entry)
            .collect::<Result<_, _>>()?;
        Self::from_ordered(entries)
    }
}

fn read_entry(row: &[u8; ROW_BYTES]) -> Result<PsoManifestEntry, PsoManifestError> {
    use PsoManifestError::Format;

    let [tier, alpha, topology, flags, passes, values @ ..] = *row;
    let [reference, digest] = values.as_chunks::<32>().0 else {
        return Err(Format("entry length"));
    };
    let tier = match tier {
        0 => MaterialLayoutTier::FullPbr,
        1 => MaterialLayoutTier::LeanPbr,
        2 => MaterialLayoutTier::UnlitCustom,
        3 => MaterialLayoutTier::MToon,
        _ => return Err(Format("layout tier")),
    };
    let alpha = match alpha {
        0 => PsoAlphaMode::Opaque,
        1 => PsoAlphaMode::Mask,
        2 => PsoAlphaMode::Blend(BlendMode::Premultiplied),
        3 => PsoAlphaMode::Blend(BlendMode::Straight),
        4 => PsoAlphaMode::Blend(BlendMode::Additive),
        _ => return Err(Format("alpha mode")),
    };
    let topology = match topology {
        0 => MeshTopology::TriangleList,
        1 => MeshTopology::LineList,
        2 => MeshTopology::PointList,
        _ => return Err(Format("mesh topology")),
    };
    if flags & !KNOWN_FLAGS != 0
        || (flags & CUSTOM_SHADER == 0 && *reference != [0; 32])
        || (flags & SHADER_DIGEST == 0 && *digest != [0; 32])
    {
        return Err(Format("entry flags"));
    }
    let custom_shader = (flags & CUSTOM_SHADER != 0)
        .then(|| AssetProductRef::from_bytes(*reference))
        .transpose()
        .map_err(|_| Format("custom shader reference"))?;
    Ok(PsoManifestEntry {
        tier,
        alpha,
        topology,
        double_sided: flags & DOUBLE_SIDED != 0,
        uses_scene_color: flags & SCENE_COLOR != 0,
        custom_shader,
        shader_digest: (flags & SHADER_DIGEST != 0).then_some(*digest),
        passes: PsoPassMask::from_bits(passes).ok_or(Format("pass mask"))?,
    })
}
