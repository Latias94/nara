use super::{GpuContext, GpuShaderContract, RuntimeRenderProfile};
use nara_render_settings::{RenderBudgetPreset, ResolvedRenderConfig};
use std::sync::Arc;

/// Facts for a live epoch. Limits and features reflect the opened device.
#[derive(Clone, Debug)]
pub struct AdapterFacts {
    pub info: wgpu::AdapterInfo,
    pub limits: wgpu::Limits,
    pub features: wgpu::Features,
    pub downlevel: wgpu::DownlevelCapabilities,
    pub transient_saves_memory: bool,
    pub contract: GpuShaderContract,
}

impl GpuContext {
    #[must_use]
    pub fn adapter_facts(&self) -> AdapterFacts {
        AdapterFacts {
            info: self.adapter().get_info(),
            limits: self.device().limits(),
            features: self.device().features(),
            downlevel: self.adapter().get_downlevel_capabilities(),
            transient_saves_memory: self.transient_saves_memory(),
            contract: self.capabilities().contract(),
        }
    }
}

#[must_use]
pub fn recommended_budget_preset(facts: &AdapterFacts) -> RenderBudgetPreset {
    use RenderBudgetPreset::*;
    if cfg!(any(target_os = "android", target_os = "ios")) {
        CompactTbdr
    } else if cfg!(target_family = "wasm") || facts.info.backend == wgpu::Backend::BrowserWebGpu {
        BalancedUma
    } else {
        match facts.info.device_type {
            wgpu::DeviceType::DiscreteGpu => Desktop,
            wgpu::DeviceType::Cpu => CompactTbdr,
            wgpu::DeviceType::Other if facts.transient_saves_memory => CompactTbdr,
            _ => BalancedUma,
        }
    }
}

type Customize = dyn Fn(&AdapterFacts, &mut ResolvedRenderConfig) + Send + Sync;

/// Insert as a world resource before opening a host. Runs once per installed device.
#[derive(Clone, nara_ecs::Resource)]
pub struct RenderConfigCustomizer(pub Arc<Customize>);

impl AdapterFacts {
    #[must_use]
    pub fn resolve_config(
        &self,
        customizer: Option<&RenderConfigCustomizer>,
    ) -> ResolvedRenderConfig {
        let mut config = RuntimeRenderProfile {
            contract: self.contract,
            budget: recommended_budget_preset(self),
        }
        .resolve();
        if let Some(customize) = customizer {
            (customize.0)(self, &mut config);
        }
        config
    }
}
