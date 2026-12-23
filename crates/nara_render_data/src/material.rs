//! NSMT v1. Sorted fields and slots make the binary independent of RON map order.
use nara_asset::{AlphaMode, BlendMode};
use nara_core::AssetId;
use std::collections::BTreeMap;
use uuid::Uuid;

const HEADER: &[u8; 8] = b"NSMT\x01\0\0\0";

#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
pub enum Material2dParameter {
    F32(f32),
    I32(i32),
    U32(u32),
    Vec2([f32; 2]),
    Vec3([f32; 3]),
    /// Color is already linear RGBA.
    #[cfg_attr(feature = "authoring", serde(alias = "Color"))]
    Vec4([f32; 4]),
}

/// Per-declaration proof from Cook. Program order is flat, normal, forward.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Material2dProof {
    pub stock_base: [u8; 32],
    pub interface_digest: [u8; 32],
    pub programs: [[u8; 32]; 3],
    pub declaration_digest: [u8; 32],
}

impl Material2dProof {
    pub const ENCODED_LEN: usize = 6 * 32;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Material2dData {
    shader: AssetId,
    alpha_mode: AlphaMode,
    parameters: BTreeMap<String, Material2dParameter>,
    textures: BTreeMap<String, AssetId>,
}

#[derive(Debug, thiserror::Error)]
pub enum Material2dCodecError {
    #[error("invalid NSMT v1 material or asset ID")]
    Format,
    #[error("invalid or duplicate material field {0:?}")]
    Field(String),
    #[error("material exceeds 32 parameters or 8 textures")]
    Layout,
    #[error("non-finite material parameter {0:?}")]
    NonFinite(String),
    #[cfg(feature = "authoring")]
    #[error("material exceeds 64 KiB")]
    SourceTooLarge,
    #[cfg(feature = "authoring")]
    #[error("invalid material source: {0}")]
    Ron(#[from] ron::error::SpannedError),
}
use Material2dCodecError as Error;
use Material2dParameter as Value;

fn check_name(name: &str) -> Result<(), Error> {
    // WGSL keyword and reserved-word tables (W3C WGSL, keyword summary).
    const RESERVED: &str = "alias break case const const_assert continue continuing default diagnostic discard else enable
        false fn for if let loop override requires return struct switch true var while NULL Self
        abstract active alignas alignof as asm asm_fragment async attribute auto await become
        cast catch class co_await co_return co_yield coherent column_major common compile
        compile_fragment concept const_cast consteval constexpr constinit crate debugger
        decltype delete demote demote_to_helper do dynamic_cast enum explicit export extends
        extern external fallthrough filter final finally friend from fxgroup get goto
        groupshared highp impl implements import inline instanceof interface layout lowp macro
        macro_rules match mediump meta mod module move mut mutable namespace new nil noexcept
        noinline nointerpolation non_coherent noncoherent noperspective null nullptr of operator
        package packoffset partition pass patch pixelfragment precise precision premerge priv
        protected pub public readonly ref regardless register reinterpret_cast require resource
        restrict self set shared sizeof smooth snorm static static_assert static_cast std
        subroutine super target template this thread_local throw trait try type typedef typeid
        typename typeof union unless unorm unsafe unsized use using varying virtual volatile
        wgsl where with writeonly yield";
    if name.len() > 128
        || !name.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || RESERVED.split_ascii_whitespace().any(|word| name == word)
    {
        return Err(Error::Field(name.into()));
    }
    Ok(())
}

impl Material2dData {
    pub fn new(
        shader: AssetId,
        alpha_mode: AlphaMode,
        parameters: BTreeMap<String, Value>,
        textures: BTreeMap<String, AssetId>,
    ) -> Result<Self, Error> {
        if matches!(alpha_mode, AlphaMode::Mask { .. }) {
            return Err(Error::Format);
        }
        // A naturally aligned scalar/vector field occupies at most 16 bytes, so even
        // the largest 32-field layout is below the uniform limit of 65,536 bytes.
        if parameters.len() > 32 || textures.len() > 8 {
            return Err(Error::Layout);
        }
        for (name, value) in &parameters {
            check_name(name)?;
            if textures.contains_key(name) {
                return Err(Error::Field(name.clone()));
            }
            let floats: &[f32] = match value {
                Value::F32(v) => std::slice::from_ref(v),
                Value::Vec2(v) => v,
                Value::Vec3(v) => v,
                Value::Vec4(v) => v,
                _ => &[],
            };
            if !floats.iter().all(|v| v.is_finite()) {
                return Err(Error::NonFinite(name.clone()));
            }
        }
        for name in textures.keys() {
            check_name(name)?;
        }
        Ok(Self {
            shader,
            alpha_mode,
            parameters,
            textures,
        })
    }
    pub const fn shader(&self) -> AssetId {
        self.shader
    }
    pub const fn alpha_mode(&self) -> AlphaMode {
        self.alpha_mode
    }
    pub fn parameters(&self) -> &BTreeMap<String, Value> {
        &self.parameters
    }
    pub fn textures(&self) -> &BTreeMap<String, AssetId> {
        &self.textures
    }

    /// NIC1 stores only this descriptor. Cook appends a proof after linking the shader.
    pub fn encode_descriptor(&self) -> Vec<u8> {
        let mut out = HEADER.to_vec();
        out.extend(self.shader.as_uuid().as_bytes());
        out.push(match self.alpha_mode {
            AlphaMode::Opaque => 0,
            AlphaMode::Blend(BlendMode::Straight) => 1,
            AlphaMode::Blend(BlendMode::Premultiplied) => 2,
            AlphaMode::Blend(BlendMode::Additive) => 3,
            AlphaMode::Mask { .. } => unreachable!(),
        });
        out.extend([self.parameters.len() as u8, self.textures.len() as u8]);
        for (name, value) in &self.parameters {
            out.push(name.len() as u8);
            out.extend(name.as_bytes());
            let (tag, floats): (u8, &[f32]) = match value {
                Value::F32(v) => (0, std::slice::from_ref(v)),
                Value::I32(v) => {
                    out.push(1);
                    out.extend(v.to_le_bytes());
                    continue;
                }
                Value::U32(v) => {
                    out.push(2);
                    out.extend(v.to_le_bytes());
                    continue;
                }
                Value::Vec2(v) => (3, v),
                Value::Vec3(v) => (4, v),
                Value::Vec4(v) => (5, v),
            };
            out.push(tag);
            for v in floats {
                out.extend(v.to_le_bytes());
            }
        }
        for (name, id) in &self.textures {
            out.push(name.len() as u8);
            out.extend(name.as_bytes());
            out.extend(id.as_uuid().as_bytes());
        }
        out
    }
    pub fn to_cooked(&self, proof: &Material2dProof) -> Vec<u8> {
        let mut out = self.encode_descriptor();
        out.extend(proof.stock_base);
        out.extend(proof.interface_digest);
        for digest in proof.programs {
            out.extend(digest);
        }
        out.extend(proof.declaration_digest);
        out
    }
    pub fn from_cooked(bytes: &[u8]) -> Result<(Self, Material2dProof), Error> {
        let (descriptor, proof) = bytes.split_at(
            bytes
                .len()
                .checked_sub(Material2dProof::ENCODED_LEN)
                .ok_or(Error::Format)?,
        );
        let mut proof = Reader(proof);
        Ok((
            Self::decode_descriptor(descriptor)?,
            Material2dProof {
                stock_base: proof.take()?,
                interface_digest: proof.take()?,
                programs: [proof.take()?, proof.take()?, proof.take()?],
                declaration_digest: proof.take()?,
            },
        ))
    }
    pub fn decode_descriptor(bytes: &[u8]) -> Result<Self, Error> {
        let mut r = Reader(bytes.strip_prefix(HEADER).ok_or(Error::Format)?);
        let shader = r.id()?;
        let alpha = match r.byte()? {
            0 => AlphaMode::Opaque,
            1 => AlphaMode::Blend(BlendMode::Straight),
            2 => AlphaMode::Blend(BlendMode::Premultiplied),
            3 => AlphaMode::Blend(BlendMode::Additive),
            _ => return Err(Error::Format),
        };
        let [n, t] = r.take()?;
        if n > 32 || t > 8 {
            return Err(Error::Layout);
        }
        let mut parameters = BTreeMap::new();
        let mut textures = BTreeMap::new();
        for _ in 0..n {
            let name = r.name()?;
            let value = match r.byte()? {
                0 => Value::F32(r.float()?),
                1 => Value::I32(i32::from_le_bytes(r.take()?)),
                2 => Value::U32(u32::from_le_bytes(r.take()?)),
                3 => Value::Vec2([r.float()?, r.float()?]),
                4 => Value::Vec3([r.float()?, r.float()?, r.float()?]),
                5 => Value::Vec4([r.float()?, r.float()?, r.float()?, r.float()?]),
                _ => return Err(Error::Format),
            };
            if parameters.insert(name, value).is_some() {
                return Err(Error::Format);
            }
        }
        for _ in 0..t {
            if textures.insert(r.name()?, r.id()?).is_some() {
                return Err(Error::Format);
            }
        }
        if !r.0.is_empty() {
            return Err(Error::Format);
        }
        Self::new(shader, alpha, parameters, textures)
    }
}
struct Reader<'a>(&'a [u8]);
impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Error> {
        let (head, tail) = self.0.split_first_chunk::<N>().ok_or(Error::Format)?;
        self.0 = tail;
        Ok(*head)
    }
    fn byte(&mut self) -> Result<u8, Error> {
        Ok(self.take::<1>()?[0])
    }
    fn float(&mut self) -> Result<f32, Error> {
        Ok(f32::from_le_bytes(self.take()?))
    }
    fn id(&mut self) -> Result<AssetId, Error> {
        AssetId::try_from_uuid(Uuid::from_bytes(self.take()?)).map_err(|_| Error::Format)
    }
    fn name(&mut self) -> Result<String, Error> {
        let len = self.byte()? as usize;
        std::str::from_utf8(self.0.split_off(..len).ok_or(Error::Format)?)
            .map(str::to_owned)
            .map_err(|_| Error::Format)
    }
}

#[cfg(feature = "authoring")]
mod source {
    use super::*;
    use serde::{
        Deserialize, Deserializer,
        de::{MapAccess, Visitor},
    };
    #[derive(Deserialize)]
    #[serde(rename = "Material2d", deny_unknown_fields)]
    struct Source {
        shader: String,
        #[serde(default)]
        alpha_mode: SourceAlpha,
        #[serde(default, deserialize_with = "unique")]
        parameters: BTreeMap<String, Value>,
        #[serde(default, deserialize_with = "unique")]
        textures: BTreeMap<String, String>,
    }
    #[derive(Deserialize)]
    enum SourceAlpha {
        Opaque,
        Blend(Blend),
        Additive,
    }
    #[derive(Deserialize)]
    enum Blend {
        Straight,
        Premultiplied,
    }
    impl Default for SourceAlpha {
        fn default() -> Self {
            Self::Blend(Blend::Straight)
        }
    }
    fn unique<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
        d: D,
    ) -> Result<BTreeMap<String, V>, D::Error> {
        struct Fields<V>(std::marker::PhantomData<V>);
        impl<'de, V: Deserialize<'de>> Visitor<'de> for Fields<V> {
            type Value = BTreeMap<String, V>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("unique material fields")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut fields = BTreeMap::new();
                while let Some((key, value)) = map.next_entry()? {
                    if fields.insert(key, value).is_some() {
                        return Err(serde::de::Error::custom("duplicate material field"));
                    }
                }
                Ok(fields)
            }
        }
        d.deserialize_map(Fields(std::marker::PhantomData))
    }
    impl Material2dData {
        pub fn from_ron(text: &str) -> Result<Self, Error> {
            if text.len() > 65536 {
                return Err(Error::SourceTooLarge);
            }
            let source: Source = ron::from_str(text)?;
            let alpha = match source.alpha_mode {
                SourceAlpha::Opaque => AlphaMode::Opaque,
                SourceAlpha::Additive => AlphaMode::Blend(BlendMode::Additive),
                SourceAlpha::Blend(Blend::Straight) => AlphaMode::Blend(BlendMode::Straight),
                SourceAlpha::Blend(Blend::Premultiplied) => {
                    AlphaMode::Blend(BlendMode::Premultiplied)
                }
            };
            let textures = source
                .textures
                .into_iter()
                .map(|(name, id)| Ok((name, id.parse().map_err(|_| Error::Format)?)))
                .collect::<Result<_, Error>>()?;
            Self::new(
                source.shader.parse().map_err(|_| Error::Format)?,
                alpha,
                source.parameters,
                textures,
            )
        }
    }
}

#[cfg(all(test, feature = "authoring"))]
mod tests {
    use super::*;
    const ID: &str = "0193a100-1111-7000-8000-000000000001";
    fn source(fields: &str) -> Result<Material2dData, Error> {
        Material2dData::from_ron(&format!(r#"Material2d(shader: "{ID}", {fields})"#))
    }
    #[test]
    fn typed_roundtrip_and_strict_binary_framing() {
        let proof = Material2dProof {
            stock_base: [1; 32],
            interface_digest: [2; 32],
            programs: [[3; 32]; 3],
            declaration_digest: [4; 32],
        };
        for mode in [
            "Opaque",
            "Blend(Straight)",
            "Blend(Premultiplied)",
            "Additive",
        ] {
            let data = source(&format!(
                r#"
                alpha_mode: {mode},
                parameters: {{
                    "z": F32(0.45), "rgb": Vec3((0.2, 0.3, 0.4)), "uv": Vec2((1.0, 2.0)),
                    "level": I32(-5), "index": U32(6), "edge": Color((1.0, 0.0, 0.0, 1.0)),
                }},
                textures: {{"noise": "{ID}"}}
            "#
            ))
            .unwrap();
            let mut bytes = data.to_cooked(&proof);
            assert_eq!(&bytes[..8], b"NSMT\x01\0\0\0");
            assert_eq!(
                Material2dData::from_cooked(&bytes).unwrap(),
                (data, proof.clone())
            );
            for n in 0..bytes.len() {
                assert!(Material2dData::from_cooked(&bytes[..n]).is_err());
            }
            bytes.push(0);
            assert!(Material2dData::from_cooked(&bytes).is_err());
            bytes.pop();
            bytes[4] = 2;
            assert!(Material2dData::from_cooked(&bytes).is_err());
            bytes[4] = 1;
            bytes[8..24].fill(0);
            assert!(Material2dData::from_cooked(&bytes).is_err());
        }
        let empty = source("").unwrap();
        assert!(empty.parameters().is_empty());
        assert_eq!(empty.alpha_mode(), AlphaMode::Blend(BlendMode::Straight));
    }
    #[test]
    fn invalid_declarations_fail_before_cook() {
        for fields in [
            r#"parameters:{"x": F32(NaN)}"#,
            r#"parameters:{"a": F32(0.0),"a": U32(4)}"#,
            r#"parameters:{"fn": I32(1)}"#,
            r#"parameters:{"bad-name": U32(1)}"#,
            r#"textures:{"a":"00000000-0000-0000-0000-000000000000"}"#,
        ] {
            assert!(source(fields).is_err(), "{fields}");
        }
        for (name, count, value) in [
            ("parameters", 32, "F32(1.0)".to_owned()),
            ("textures", 8, format!(r#""{ID}""#)),
        ] {
            let mut values = (0..count)
                .map(|i| format!(r#""a{i}":{value}"#))
                .collect::<Vec<_>>();
            let parse = |v: &[String]| source(&format!("{name}:{{{}}}", v.join(",")));
            assert!(parse(&values).is_ok());
            values.push(format!(r#""more":{value}"#));
            assert!(parse(&values).is_err());
            values[0] = values[count].clone();
            values.pop();
            values[1] = values[0].clone();
            assert!(parse(&values).is_err());
        }
        assert!(source(&" ".repeat(65536)).is_err());
    }
}
