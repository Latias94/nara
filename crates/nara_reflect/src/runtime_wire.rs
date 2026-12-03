//! Wire codecs reused by the scene bridge. Each codec follows its own feature flag.

#[cfg(feature = "postcard")]
pub use postcard::{
    take_from_bytes as decode_postcard_prefix, to_io as encode_postcard_to_writer,
    to_stdvec as encode_postcard,
};
#[cfg(feature = "serde")]
pub use serde_json::{
    from_slice as decode_json, to_vec as encode_json, to_writer as encode_json_to_writer,
};

#[cfg(feature = "serde")]
pub fn decode_json_seed<'de, S: serde::de::DeserializeSeed<'de>>(
    bytes: &'de [u8],
    seed: S,
) -> serde_json::Result<S::Value> {
    let mut input = serde_json::Deserializer::from_slice(bytes);
    let result = seed.deserialize(&mut input)?;
    input.end()?;
    Ok(result)
}

#[cfg(feature = "postcard")]
pub fn decode_postcard_seed<'de, S: serde::de::DeserializeSeed<'de>>(
    bytes: &'de [u8],
    seed: S,
) -> postcard::Result<(S::Value, &'de [u8])> {
    let mut input = postcard::Deserializer::from_bytes(bytes);
    let result = seed.deserialize(&mut input)?;
    Ok((result, input.finalize()?))
}
