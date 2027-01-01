use super::*;
use crate::RenderQualityTier;
use nara_asset_formats::image::ImageContentHash;

#[test]
fn byte_budget_resize_preserves_outstanding_charges() {
    let mut budget = GpuByteBudget::new(8);
    let first = budget.reserve(8).unwrap();
    assert!(budget.reserve(1).is_none());
    budget.set_limit(12);
    let second = budget.reserve(4).unwrap();
    budget.set_limit(5);
    assert_eq!(budget.limit(), 5);
    assert_eq!(budget.used(), 12);
    assert!(budget.reserve(0).is_none());
    assert!(budget.reserve(u64::MAX).is_none());
    let submitted = first.clone();
    drop(first);
    assert!(budget.reserve(1).is_none());
    drop(submitted);
    assert_eq!(budget.used(), 4);
    assert!(budget.reserve(1).is_some());
    drop(second);
    assert_eq!(budget.used(), 0);
}

#[test]
fn render_memory_budget_tiers_and_mip_demand_merge() {
    let desktop = RenderMemoryBudget::desktop();
    let wasm_std = RenderMemoryBudget::wasm_standard();
    let wasm_low = RenderMemoryBudget::wasm_constrained();
    assert!(
        desktop.resolved_sampled_image_budget_bytes()
            > wasm_std.resolved_sampled_image_budget_bytes()
    );
    assert!(
        wasm_std.resolved_sampled_image_budget_bytes()
            > wasm_low.resolved_sampled_image_budget_bytes()
    );
    assert_eq!(desktop.mip_streaming.hysteresis_mips(), 0.5);

    let hash = ImageContentHash::for_streamable(
        nara_asset_formats::image::ImageExtent::new(512, 512),
        nara_asset_formats::image::ImageFormat::Rgba8,
        nara_asset_formats::image::ImageColorSpace::Srgb,
        nara_asset_formats::image::ImageFlags::empty(),
        10,
        [7u8; 32],
        b"asset-a",
    );
    let far = ImageMipDemand::new(hash, 4, 10);
    let near = ImageMipDemand::from_lod(hash, 1.5, 9, 25);
    assert_eq!(near.desired_mip(), 1);
    assert_eq!(near.desired_quarter_mips(), 6);
    assert_eq!(
        far.merge(near),
        ImageMipDemand::from_quarter_mips(hash, 6, 25)
    );
    let pinned = ImageMipDemand::pinned(hash);
    let merged = far.merge(pinned);
    assert!(merged.pinned);
    assert_eq!(merged.desired_mip(), 0);
    assert_eq!(merged.desired_quarter_mips(), 0);
}

#[test]
fn gpu_driven_config_quality_tiers_and_sanitization() {
    let default = GpuDrivenConfig::default();
    assert_eq!(default.mode, GpuDrivenMode::Auto);
    assert_eq!(default.resolved_min_screen_pixels(), 0.0);
    assert_eq!(default.resolved_shadow_min_texels(), 0.0);
    assert!(default.shadow_indirect);

    let tiers = [
        (RenderQualityTier::Low, 2.0, 3.0),
        (RenderQualityTier::Medium, 1.25, 2.0),
        (RenderQualityTier::High, 0.75, 1.25),
        (RenderQualityTier::Ultra, 0.0, 0.0),
    ];
    for (tier, screen_px, shadow_tex) in tiers {
        let cfg = GpuDrivenConfig::for_quality_tier(tier);
        assert_eq!(cfg.mode, GpuDrivenMode::Auto);
        assert_eq!(cfg.resolved_min_screen_pixels(), screen_px);
        assert_eq!(cfg.resolved_shadow_min_texels(), shadow_tex);
        assert!(cfg.shadow_indirect);
    }

    let sanitized = GpuDrivenConfig::new(GpuDrivenMode::Indirect)
        .with_min_screen_pixels(f32::NAN)
        .with_shadow_min_texels(-2.5)
        .with_shadow_indirect(false);
    assert_eq!(sanitized.resolved_min_screen_pixels(), 0.0);
    assert_eq!(sanitized.resolved_shadow_min_texels(), 0.0);
    assert!(!sanitized.shadow_indirect);
}

#[test]
fn render_threading_status_reports_defaults_and_fallbacks() {
    let cfg = RenderThreadingConfig::default();
    assert_eq!(cfg.mode, RenderThreadingMode::SingleThreaded);

    let default_status = RenderThreadingStatus::default();
    assert_eq!(
        default_status.requested,
        RenderThreadingMode::SingleThreaded
    );
    assert_eq!(
        default_status.effective,
        RenderThreadingMode::SingleThreaded
    );
    assert_eq!(default_status.fallback_reason, None);
    assert_eq!(default_status.parallel_encoders, 1);
    assert_eq!(default_status.pipelined_depth, 0);

    let downgraded = RenderThreadingStatus::single_threaded(
        RenderThreadingMode::Pipelined,
        Some(RenderThreadingFallback::SyncBarrierRequested),
    );
    assert_eq!(downgraded.requested, RenderThreadingMode::Pipelined);
    assert_eq!(downgraded.effective, RenderThreadingMode::SingleThreaded);
    assert_eq!(
        downgraded.fallback_reason,
        Some(RenderThreadingFallback::SyncBarrierRequested)
    );
}
