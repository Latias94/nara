#![cfg(all(feature = "serde", feature = "postcard"))]

use nara_asset::image::{AnisotropyClamp, SamplerDescriptor};

#[test]
fn sampler_anisotropy_round_trips_in_postcard() {
    for clamp in [
        AnisotropyClamp::default(),
        AnisotropyClamp::new(8).unwrap(),
        AnisotropyClamp::MAX,
    ] {
        let sampler = SamplerDescriptor {
            anisotropy_clamp: clamp,
            ..SamplerDescriptor::LINEAR_CLAMP
        };
        let payload = (sampler, true);
        let bytes = postcard::to_stdvec(&payload).unwrap();
        assert_eq!(bytes, [1, 1, 1, 0, 0, clamp.get(), 1]);
        assert_eq!(
            postcard::from_bytes::<(SamplerDescriptor, bool)>(&bytes).unwrap(),
            payload
        );
    }
    for invalid in [0, 17] {
        assert!(postcard::from_bytes::<SamplerDescriptor>(&[1, 1, 1, 0, 0, invalid]).is_err());
    }
}
