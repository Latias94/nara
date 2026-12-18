//! Binary constants and fingerprints shared by the build and cook encoders.

pub(super) const MAGIC: &[u8; 4] = b"NS2S";
pub(super) const VERSION: u16 = 1;
pub(super) const HEADER_BYTES: usize = 4 + 2 + 2 + 4 + 5 * 32;
pub(super) const SPRITE_COLOR_FIELD: &str = "color";
/// The bind group reserved for a material's uniform and additional textures.
pub const MATERIAL_BIND_GROUP: u32 = 1;
/// The material parameter uniform's binding within [`MATERIAL_BIND_GROUP`].
pub const MATERIAL_UNIFORM_BINDING: u32 = 0;

pub(super) fn hash_string(hasher: &mut blake3::Hasher, value: &str) {
    hasher.update(&(value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

pub(super) fn stock_base_fingerprint(bases: [&str; 3]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"nara.sprite-shader.stock-base.v1\0");
    for base in bases {
        hash_string(&mut hasher, base);
    }
    *hasher.finalize().as_bytes()
}

pub(super) fn program_digests(programs: [&str; 3]) -> [[u8; 32]; 3] {
    programs.map(|program| *blake3::hash(program.as_bytes()).as_bytes())
}

// The build script also writes the loader fixture when the target has no reflection.
#[cfg_attr(not(feature = "shader-reflect"), allow(dead_code))]
pub(super) fn encode(
    source: &str,
    stock_base: &[u8; 32],
    interface: &[u8; 32],
    programs: &[[u8; 32]; 3],
) -> Option<Vec<u8>> {
    let source_bytes = u32::try_from(source.len()).ok()?;
    let mut bytes = Vec::with_capacity(HEADER_BYTES.checked_add(source.len())?);
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&VERSION.to_le_bytes());
    bytes.extend_from_slice(&0_u16.to_le_bytes());
    bytes.extend_from_slice(&source_bytes.to_le_bytes());
    bytes.extend_from_slice(stock_base);
    bytes.extend_from_slice(interface);
    for digest in programs {
        bytes.extend_from_slice(digest);
    }
    bytes.extend_from_slice(source.as_bytes());
    Some(bytes)
}
