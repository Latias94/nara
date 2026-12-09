use super::*;

#[test]
fn sampler_default_is_linear_clamp() {
    assert_eq!(
        SamplerDescriptor::default(),
        SamplerDescriptor::LINEAR_CLAMP
    );
}
