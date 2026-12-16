use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
};

use nara_asset::{AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetSource};
use nara_pbr_shader::{Material3dShaderAsset, PsoAlphaMode, PsoManifest, PsoManifestEntry};
use nara_render_core::gpu::{GpuContext, GpuEpoch, RenderPassRegistry, WgpuRenderError};

use super::{Gpu3dPass, MsaaSamples, PsoPrewarmDemand, PsoPrewarmTarget};

// Keep view combinations intact. Two cameras must not warm each other's outputs.
type ViewDemand = (wgpu::TextureFormat, MsaaSamples, PsoPrewarmDemand);
type WarmedTarget = HashMap<ViewDemand, BTreeSet<PsoManifestEntry>>;

#[derive(Default)]
struct Planned {
    seen: WarmedTarget,
    pending: WarmedTarget,
}

// Both automatic tiers can share a cooked stock row. The actual draw selects
// its tier, while custom shaders retain the layout identified by their digest.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct WarmMaterial {
    pub(super) shader: Option<[u8; 32]>,
    pub(super) alpha: PsoAlphaMode,
    pub(super) topology: wgpu::PrimitiveTopology,
    pub(super) double_sided: bool,
    pub(super) scene_color: bool,
}

impl From<PsoManifestEntry> for WarmMaterial {
    fn from(row: PsoManifestEntry) -> Self {
        Self {
            shader: row.custom_shader.and(row.shader_digest),
            alpha: row.alpha,
            topology: nara_render_core::gpu::mesh_asset::primitive_topology(row.topology),
            double_sided: row.double_sided,
            scene_color: row.uses_scene_color,
        }
    }
}

pub(super) struct StartupPrewarm {
    inventory: HashMap<WarmMaterial, Vec<PsoManifestEntry>>,
    source: RuntimeAssetSource,
    unresolved: BTreeSet<AssetProductRef>,
    shaders: HashMap<AssetProductRef, Material3dShaderAsset>,
    target: RefCell<Planned>,
    waiting: HashMap<AssetProductRef, Vec<(ViewDemand, PsoManifestEntry)>>,
    epoch: Option<GpuEpoch>,
    capacity: super::pipeline::WarmCapacity,
    #[cfg(test)]
    pub(super) runs: usize,
    #[cfg(test)]
    pub(super) rows_processed: usize,
}

impl StartupPrewarm {
    pub(super) fn plan(
        &self,
        format: wgpu::TextureFormat,
        samples: MsaaSamples,
        demand: PsoPrewarmDemand,
        material: WarmMaterial,
    ) {
        if let Some(rows) = self.inventory.get(&material) {
            let view = (format, samples, demand);
            let mut planned = self.target.borrow_mut();
            for &row in rows {
                if planned.seen.entry(view).or_default().insert(row) {
                    planned.pending.entry(view).or_default().insert(row);
                }
            }
        }
    }

    fn resolve_resident(&mut self) {
        let backend = self.source.backend();
        self.unresolved.retain(|&reference| {
            match backend.read_resident(reference, Some(NpakEntryKind::Material3dShader)) {
                Ok(payload) => {
                    if let Ok(shader) = Material3dShaderAsset::from_cooked(&payload.bytes) {
                        self.shaders.insert(reference, shader);
                        for (view, row) in self.waiting.remove(&reference).unwrap_or_default() {
                            self.target
                                .get_mut()
                                .pending
                                .entry(view)
                                .or_default()
                                .insert(row);
                        }
                    }
                    false
                }
                Err(AssetLoadError::NotResident { .. }) => true,
                Err(_) => false,
            }
        });
    }
}

impl Gpu3dPass {
    /// Queues a delivered manifest for each GPU epoch and newly resident custom shaders.
    /// Only resident products are read so segmented builds keep their on-demand loading policy.
    pub fn set_pso_manifest(&mut self, manifest: PsoManifest, source: &RuntimeAssetSource) {
        self.clear_prewarming();
        let unresolved = manifest
            .entries()
            .iter()
            .filter_map(|row| row.custom_shader)
            .collect();
        let mut inventory = HashMap::<_, Vec<_>>::new();
        for &row in manifest.entries() {
            if row.custom_shader.is_none() || row.shader_digest.is_some() {
                inventory
                    .entry(WarmMaterial::from(row))
                    .or_default()
                    .push(row);
            }
        }
        self.startup_prewarm = Some(StartupPrewarm {
            inventory,
            source: source.clone(),
            unresolved,
            shaders: HashMap::new(),
            target: RefCell::default(),
            waiting: HashMap::new(),
            epoch: None,
            capacity: Default::default(),
            #[cfg(test)]
            runs: 0,
            #[cfg(test)]
            rows_processed: 0,
        });
    }

    pub(super) fn prewarm_startup(&mut self, gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        let Some(prewarm) = &mut self.startup_prewarm else {
            return Ok(());
        };
        if gpu.is_lost() {
            return Err(WgpuRenderError::DeviceLost);
        }
        prewarm.resolve_resident();
        let target = prewarm.target.get_mut();
        if prewarm.epoch != Some(gpu.epoch()) {
            prewarm.epoch = Some(gpu.epoch());
            prewarm.capacity = Default::default();
            prewarm.waiting.clear();
            target.pending.clone_from(&target.seen);
        }
        if target.pending.is_empty() {
            if let Some(device) = self.gpu.as_mut() {
                device.pipelines.poll_groups(self.frame);
            }
            return Ok(());
        }
        let mut prewarm = self
            .startup_prewarm
            .take()
            .expect("startup prewarm configured");
        let target = prewarm.target.get_mut();
        #[cfg(test)]
        {
            prewarm.runs += 1;
        }
        let mut plan = super::pipeline::WarmPlan::default();
        let result = target.pending.iter().try_for_each(|(&view, rows)| {
            let (format, samples, demand) = view;
            let target = PsoPrewarmTarget {
                color_formats: vec![format],
                sample_counts: vec![samples],
            };
            let entries: Vec<_> = rows.iter().copied().collect();
            #[cfg(test)]
            {
                prewarm.rows_processed += entries.len();
            }
            let indirect = self.prepare_prewarm(gpu, &entries, &target, Some(demand))?;
            for &row in &entries {
                if let Some(reference) = row.custom_shader
                    && prewarm.unresolved.contains(&reference)
                {
                    prewarm
                        .waiting
                        .entry(reference)
                        .or_default()
                        .push((view, row));
                }
            }
            plan.collect(
                &entries,
                &target,
                |reference| prewarm.shaders.get(&reference),
                indirect,
                Some(demand),
            );
            Ok(())
        });
        if result.is_ok() {
            let frame = self.frame;
            self.device_data(gpu)
                .pipelines
                .submit_prewarm(plan, frame, &mut prewarm.capacity);
            target.pending.clear();
        }
        self.startup_prewarm = Some(prewarm);
        result
    }
}

/// Installs an optional prewarm inventory after the application's 3D render plugin is added.
pub fn configure_pso_prewarm(
    world: &mut nara_ecs::World,
    manifest: Option<PsoManifest>,
    source: &RuntimeAssetSource,
) -> Result<(), WgpuRenderError> {
    if let Some(manifest) = manifest {
        world
            .get_non_send_mut::<RenderPassRegistry>()
            .and_then(|passes| {
                passes
                    .into_inner()
                    .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            })
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D startup prewarm requires the registered 3D pass",
            ))?
            .set_pso_manifest(manifest, source);
    }
    Ok(())
}

#[cfg(any(unix, windows))]
mod native {
    use std::{
        fs::File,
        io::{self, Read},
        path::Path,
    };

    use nara_pbr_shader::{MAX_PSO_MANIFEST_COOKED_BYTES, PSO_MANIFEST_COOKED};

    use super::PsoManifest;

    /// Loads the optional cooked pipeline inventory beside a native archive.
    pub fn read_pso_manifest(directory: &Path) -> io::Result<Option<PsoManifest>> {
        let file = match File::open(directory.join(PSO_MANIFEST_COOKED)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_PSO_MANIFEST_COOKED_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        PsoManifest::from_cooked(&bytes)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

#[cfg(any(unix, windows))]
pub use native::read_pso_manifest;
