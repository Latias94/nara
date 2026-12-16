use std::{collections::BTreeMap, error::Error};

use nara::{
    asset::{
        AssetProductRef, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        model::MeshTopology,
        source::{MemoryAssetSource, asset_product_path},
    },
    pbr_shader::{
        Material3dShaderAsset, MaterialLayoutTier, PsoAlphaMode, PsoManifest, PsoManifestEntry,
        PsoPassMask,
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
    shaders: BTreeMap<AssetProductRef, Material3dShaderAsset>,
}

impl FoundryPrewarm {
    pub fn new(
        shaders: impl IntoIterator<
            Item = (
                &'static str,
                Material3dShaderAsset,
                PsoAlphaMode,
                bool,
                PsoPassMask,
            ),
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

    /// The window runner owns the device. Supply the same inventory through its startup seam.
    pub fn queue_for_window(self, pass: &mut Gpu3dPass) -> Result<(), Box<dyn Error>> {
        let mut memory = MemoryAssetSource::new();
        for (&reference, shader) in &self.shaders {
            memory.insert(&asset_product_path(reference), shader.encode_cooked()?)?;
        }
        let source = RuntimeAssetSource::from_memory_products(
            RuntimeAssetMode::Cooked,
            memory,
            self.shaders
                .keys()
                .map(|&reference| (reference, NpakEntryKind::Material3dShader)),
        );
        pass.set_pso_manifest(self.manifest, &source);
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn prewarm(
        &self,
        gpu: &GpuContext,
        pass: &mut Gpu3dPass,
    ) -> Result<PsoCounts, Box<dyn Error>> {
        let target = PsoPrewarmTarget {
            color_formats: vec![wgpu::TextureFormat::Rgba16Float],
            sample_counts: vec![MsaaSamples::X4, MsaaSamples::Off],
        };
        let resolve = |reference| self.shaders.get(&reference);
        let cold = pass.prewarm_pso_manifest(gpu, &self.manifest, &target, resolve)?;
        let warm = pass.prewarm_pso_manifest(gpu, &self.manifest, &target, resolve)?;
        println!(
            "PSO startup ({} manifest rows): compiled={} cache_hits={} skipped={} failed={}",
            self.manifest.entries().len(),
            cold.compiled,
            cold.cache_hits,
            cold.skipped,
            cold.failed
        );
        println!(
            "PSO cache recheck: compiled={} cache_hits={} skipped={} failed={}",
            warm.compiled, warm.cache_hits, warm.skipped, warm.failed
        );
        if cold.failed != 0
            || cold.skipped != 0
            || cold.compiled == 0
            || warm.failed != 0
            || warm.skipped != 0
            || warm.compiled != 0
            || warm.cache_hits != cold.compiled + cold.cache_hits
        {
            return Err("Foundry startup PSO inventory did not become fully resident".into());
        }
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
