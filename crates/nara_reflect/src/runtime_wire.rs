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
