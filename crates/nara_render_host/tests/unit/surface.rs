use super::*;

#[test]
fn selects_supported_presentation_and_uses_an_srgb_render_view() {
    let caps = wgpu::SurfaceCapabilities {
        formats: vec![
            wgpu::TextureFormat::Bgra8Unorm,
            wgpu::TextureFormat::Bgra8UnormSrgb,
        ],
        present_modes: vec![wgpu::PresentMode::Immediate, wgpu::PresentMode::Fifo],
        ..Default::default()
    };
    let extent = Extent2d::new(320, 180).unwrap();
    for (requested, expected) in [
        (PresentMode::Immediate, wgpu::PresentMode::Immediate),
        (PresentMode::Mailbox, wgpu::PresentMode::Fifo),
        (PresentMode::AutoNoVsync, wgpu::PresentMode::AutoNoVsync),
    ] {
        let config = configuration(
            &caps,
            extent,
            requested,
            320,
            false,
            wgpu::DownlevelFlags::empty(),
        )
        .unwrap();
        assert_eq!(config.present_mode, expected);
        assert_eq!(config.format, wgpu::TextureFormat::Bgra8UnormSrgb);
        assert!(config.view_formats.is_empty());
        assert_eq!(surface_view_format(&config), config.format);
        assert_eq!(config.usage, wgpu::TextureUsages::RENDER_ATTACHMENT);
    }
}

#[test]
fn browser_uses_fifo_and_omits_duplicate_srgb_view_format() {
    let extent = Extent2d::new(320, 180).unwrap();
    for (format, view_formats) in [
        (
            wgpu::TextureFormat::Rgba8Unorm,
            vec![wgpu::TextureFormat::Rgba8UnormSrgb],
        ),
        (wgpu::TextureFormat::Rgba8UnormSrgb, vec![]),
    ] {
        let caps = wgpu::SurfaceCapabilities {
            formats: vec![format],
            present_modes: vec![wgpu::PresentMode::Fifo],
            ..Default::default()
        };
        let config = configuration(
            &caps,
            extent,
            PresentMode::AutoNoVsync,
            320,
            true,
            wgpu::DownlevelFlags::SURFACE_VIEW_FORMATS,
        )
        .unwrap();
        assert_eq!(config.format, format);
        assert_eq!(config.view_formats, view_formats);
        assert_eq!(surface_view_format(&config), format.add_srgb_suffix());
        assert_eq!(config.present_mode, wgpu::PresentMode::Fifo);
    }
}

#[test]
fn zero_oversized_and_unsupported_targets_cannot_configure() {
    let caps = wgpu::SurfaceCapabilities {
        formats: vec![wgpu::TextureFormat::Bgra8UnormSrgb],
        present_modes: vec![wgpu::PresentMode::Fifo],
        ..Default::default()
    };
    for extent in [
        Extent2d {
            width: 0,
            height: 1,
        },
        Extent2d {
            width: 1,
            height: 0,
        },
        Extent2d {
            width: 320,
            height: 321,
        },
    ] {
        assert!(
            configuration(
                &caps,
                extent,
                PresentMode::Fifo,
                320,
                false,
                wgpu::DownlevelFlags::empty()
            )
            .is_none()
        );
    }
    let extent = Extent2d::new(320, 180).unwrap();
    assert!(
        configuration(
            &Default::default(),
            extent,
            PresentMode::Fifo,
            320,
            false,
            wgpu::DownlevelFlags::empty()
        )
        .is_none()
    );
}

#[test]
fn immutable_unorm_surface_uses_the_base_format() {
    let caps = wgpu::SurfaceCapabilities {
        formats: vec![wgpu::TextureFormat::Rgba8Unorm],
        present_modes: vec![wgpu::PresentMode::Fifo],
        ..Default::default()
    };
    let config = configuration(
        &caps,
        Extent2d::new(320, 180).unwrap(),
        PresentMode::Fifo,
        320,
        false,
        wgpu::DownlevelFlags::empty(),
    )
    .unwrap();
    assert!(config.view_formats.is_empty());
    assert_eq!(
        surface_view_format(&config),
        wgpu::TextureFormat::Rgba8Unorm
    );
}

#[test]
fn host_customization_refreshes_defaults_and_preserves_live_overrides() {
    use nara_render_settings::{RenderMemoryBudget, RenderQualityTier};
    let mut world = nara_ecs::World::new();
    let mut facts = integrated_adapter();
    world.insert_resource(crate::RenderConfigCustomizer(std::sync::Arc::new(
        |facts, config| {
            config.memory.max_active_texture_bytes = Some(facts.limits.max_buffer_size);
            config.quality = RenderQualityTier::Medium;
        },
    )));
    crate::apply_render_config(&mut world, &facts);
    assert_eq!(
        world
            .resource::<RenderMemoryBudget>()
            .max_active_texture_bytes,
        Some(facts.limits.max_buffer_size)
    );
    assert_eq!(
        *world.resource::<RenderQualityTier>(),
        RenderQualityTier::Medium
    );
    world.insert_resource(RenderQualityTier::Low);
    facts.limits.max_buffer_size /= 2;
    crate::apply_render_config(&mut world, &facts);
    assert_eq!(
        world
            .resource::<RenderMemoryBudget>()
            .max_active_texture_bytes,
        Some(facts.limits.max_buffer_size)
    );
    assert_eq!(
        *world.resource::<RenderQualityTier>(),
        RenderQualityTier::Low
    );
}

#[test]
fn explicit_game_policy_wins_before_host_install() {
    use nara_render_settings::{RenderMemoryBudget, RenderQualityTier};
    let mut world = nara_ecs::World::new();
    let budget = RenderMemoryBudget {
        max_active_texture_bytes: Some(123456),
        ..Default::default()
    };
    world.insert_resource(budget);
    world.insert_resource(RenderQualityTier::Low);
    crate::apply_render_config(&mut world, &integrated_adapter());
    let snapshot = world.resource::<crate::ResolvedRenderConfig>();
    assert_eq!(snapshot.memory, budget);
    assert_eq!(snapshot.quality, RenderQualityTier::Low);
    assert_eq!(snapshot.memory, *world.resource::<RenderMemoryBudget>());
}

fn integrated_adapter() -> crate::AdapterFacts {
    use nara_render_settings::GpuShaderContract;
    crate::AdapterFacts {
        info: wgpu::AdapterInfo {
            name: String::new(),
            vendor: 0,
            device: 0,
            device_type: wgpu::DeviceType::IntegratedGpu,
            device_pci_bus_id: String::new(),
            driver: String::new(),
            driver_info: String::new(),
            backend: wgpu::Backend::Vulkan,
            subgroup_min_size: 0,
            subgroup_max_size: 0,
            transient_saves_memory: None,
            limit_bucket: None,
        },
        limits: Default::default(),
        features: Default::default(),
        downlevel: Default::default(),
        transient_saves_memory: false,
        contract: GpuShaderContract::PortableWebGpu,
    }
}

#[test]
fn recovery_preserves_explicit_equal_values_and_refreshes_only_host_defaults() {
    use nara_render_settings::{RenderMemoryBudget, RenderQualityTier};
    let mut facts = integrated_adapter();
    for override_quality in [true, false] {
        let mut world = nara_ecs::World::new();
        facts.info.device_type = wgpu::DeviceType::IntegratedGpu;
        crate::apply_render_config(&mut world, &facts);
        let old = *world.resource::<RenderMemoryBudget>();
        assert_eq!(
            *world.resource::<RenderQualityTier>(),
            RenderQualityTier::Medium
        );
        if override_quality {
            world.insert_resource(RenderQualityTier::Medium);
        } else {
            *world.resource_mut::<RenderMemoryBudget>() = old;
        }
        facts.info.device_type = wgpu::DeviceType::DiscreteGpu;
        for _ in 0..2 {
            crate::apply_render_config(&mut world, &facts);
            let desktop = facts.resolve_config(None);
            assert_eq!(desktop.quality, RenderQualityTier::High);
            assert_ne!(old, desktop.memory);
            assert_eq!(
                *world.resource::<RenderQualityTier>(),
                if override_quality {
                    RenderQualityTier::Medium
                } else {
                    desktop.quality
                }
            );
            assert_eq!(
                *world.resource::<RenderMemoryBudget>(),
                if override_quality {
                    desktop.memory
                } else {
                    old
                }
            );
        }
    }
}
