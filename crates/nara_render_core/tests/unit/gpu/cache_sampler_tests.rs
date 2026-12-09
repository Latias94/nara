
use nara_asset::image::AnisotropyClamp;

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn sampler_cache_uses_only_effective_anisotropy() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut cache = SamplerCache::new(gpu.device());
    let linear = SamplerDescriptor::LINEAR_CLAMP;
    let anisotropic = SamplerDescriptor {
        anisotropy_clamp: AnisotropyClamp::MAX,
        ..linear
    };
    let sampler = cache.get_or_create(anisotropic).clone();
    assert_ne!(cache.get_or_create(linear), &sampler);
    assert_eq!(cache.get_or_create(anisotropic), &sampler);

    for mixed in [
        SamplerDescriptor {
            min_filter: FilterMode::Nearest,
            ..linear
        },
        SamplerDescriptor {
            mag_filter: FilterMode::Nearest,
            ..linear
        },
        SamplerDescriptor {
            mipmap_filter: MipmapFilterMode::Nearest,
            ..linear
        },
    ] {
        let baseline = cache.get_or_create(mixed).clone();
        assert_eq!(
            cache.get_or_create(SamplerDescriptor {
                anisotropy_clamp: AnisotropyClamp::MAX,
                ..mixed
            }),
            &baseline,
        );
    }
    gpu.check_signal(&mut 0).unwrap();
}
