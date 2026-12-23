use std::{collections::BTreeMap, error::Error};

use nara::{
    asset::{AssetProductRef, model::MeshTopology},
    pbr_shader::{
        MaterialLayoutTier, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask, Shader3dAsset,
    },
    render3d::Gpu3dPass,
};
#[cfg(not(target_arch = "wasm32"))]
use nara::{
    render_wgpu::{GpuContext, wgpu},
    render3d::{MsaaSamples, PsoPrewarmTarget},
};

pub struct FoundryPrewarm {
    manifest: PsoManifest,
    shaders: BTreeMap<AssetProductRef, Shader3dAsset>,
}

impl FoundryPrewarm {
    pub fn new(
        shaders: impl IntoIterator<
            Item = (&'static str, Shader3dAsset, PsoAlphaMode, bool, PsoPassMask),
        >,
    ) -> Result<Self, Box<dyn Error>> {
        let source = "ca6d2c60-9337-4da3-9fec-e65bb7c43824".parse()?;
        let mesh = PsoPassMask::MESH | PsoPassMask::WIREFRAME;
        let stock = PsoManifestEntry {
            tier: MaterialLayoutTier::FullPbr,
            alpha: PsoAlphaMode::Opaque,
            topology: MeshTopology::TriangleList,
            double_sided: false,
            uses_scene_color: false,
            custom_shader: None,
            shader_digest: None,
            passes: mesh | PsoPassMask::DEPTH | PsoPassMask::SHADOW,
        };
        let mut entries = vec![
            stock,
            PsoManifestEntry {
                uses_scene_color: true,
                ..stock
            },
            PsoManifestEntry {
                alpha: PsoAlphaMode::Blend(nara::asset::BlendMode::Premultiplied),
                double_sided: true,
                passes: mesh,
                ..stock
            },
        ];
        let mut products = BTreeMap::new();
        for (name, shader, alpha, double_sided, passes) in shaders {
            let reference =
                AssetProductRef::named(source, name).ok_or("empty shader product name")?;
            let options = shader.compiled().options();
            entries.push(PsoManifestEntry {
                tier: options.tier,
                alpha,
                double_sided,
                uses_scene_color: options.uses_scene_color,
                custom_shader: Some(reference),
                shader_digest: Some(shader.compiled().digest()),
                passes,
                ..stock
            });
            products.insert(reference, shader);
        }
        Ok(Self {
            manifest: PsoManifest::new(entries)?,
            shaders: products,
        })
    }

    /// The window runner owns the device. Supply the already-validated shaders directly so
    /// startup prewarm does not re-encode or re-validate them through a cooked asset source.
    pub fn queue_for_window(self, pass: &mut Gpu3dPass) {
        pass.set_pso_manifest_with_shaders(self.manifest, self.shaders);
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn prewarm(
        &self,
        gpu: &GpuContext,
        pass: &mut Gpu3dPass,
    ) -> Result<PsoCounts, Box<dyn Error>> {
        // The same opaque stock row covers plain surfaces and the coated,
        // brushed and fabric specimens. Only those specimens need Tier 2.
        let layered = PsoManifest::new(self.manifest.entries().iter().copied().filter(|row| {
            row.custom_shader.is_none()
                && !row.uses_scene_color
                && row.alpha == PsoAlphaMode::Opaque
        }))?;
        let mut prewarm_views = || -> Result<_, Box<dyn Error>> {
            let mut views = Vec::new();
            // The main camera uses fog and 4x MSAA. The security feed is single-sample.
            for samples in [MsaaSamples::X4, MsaaSamples::Off] {
                let target = PsoPrewarmTarget {
                    color_formats: vec![wgpu::TextureFormat::Rgba16Float],
                    sample_counts: vec![samples],
                };
                let view = target
                    .view()
                    .area_lights(true)
                    .cookies(true)
                    .local_shadows(true)
                    .directional_shadow(true)
                    .probes(true)
                    .fog(samples == MsaaSamples::X4);
                // Only indexed opaque stock meshes use pooled indirect submission.
                let mut indirect = view;
                indirect.indirect = true;
                for (manifest, demand) in [
                    (&self.manifest, view),
                    (&layered, view.tier2(true)),
                    (&layered, indirect),
                    (&layered, indirect.tier2(true)),
                ] {
                    views.push((manifest, target.clone(), Some(demand)));
                }
            }
            Ok(pass.prewarm_pso_views(gpu, views, |reference| self.shaders.get(&reference))?)
        };
        let cold = prewarm_views()?;
        let warm = prewarm_views()?;
        for (stage, report) in [("cold", cold), ("warm", warm)] {
            println!(
                "PSO {stage} planned={} resident={} pending={} failed={} unsupported={} cache_hits={} compiled={} elapsed_ms={}",
                report.planned,
                report.resident,
                report.pending,
                report.failed,
                report.unsupported,
                report.cache_hits,
                report.compiled,
                report.elapsed_ms
            );
        }
        if cold.failed != 0
            || cold.resident != cold.planned
            || cold.compiled == 0
            || warm.failed != 0
            || warm.resident != warm.planned
            || warm.compiled != 0
            || warm.cache_hits != cold.compiled + cold.cache_hits
        {
            return Err("Foundry startup PSO inventory did not become fully resident".into());
        }
        // The offline rows do not encode graph-dependent replays or capture views.
        pass.set_pso_manifest_with_shaders(self.manifest.clone(), self.shaders.clone());
        Ok(PsoCounts {
            compiled: cold.compiled,
            cache_hits: warm.cache_hits,
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub struct PsoCounts {
    pub compiled: usize,
    pub cache_hits: usize,
}
