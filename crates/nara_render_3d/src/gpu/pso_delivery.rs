use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, HashSet},
};

use nara_asset::{AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetSource};
use nara_pbr_shader::{Material3dShaderAsset, PsoAlphaMode, PsoManifest, PsoManifestEntry};
use nara_render_core::gpu::{
    GpuContext, GpuEpoch, PsoPrewarmQueue, RenderPassRegistry, WgpuRenderError,
};

use super::pipeline::{MaterialPipelineKey, PassPipeline, WarmCapacity};
use super::{
    Gpu3dPass, MsaaSamples, PsoPrewarmDemand, PsoPrewarmOutcome as Outcome, PsoPrewarmReport,
    PsoPrewarmTarget,
};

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

type WarmKey = (MaterialPipelineKey, PassPipeline);

#[derive(Default)]
pub(super) struct StartupPrewarm {
    inventory: HashMap<WarmMaterial, Vec<PsoManifestEntry>>,
    source: Option<RuntimeAssetSource>,
    unresolved: HashSet<(AssetProductRef, [u8; 32])>,
    failed: HashSet<(AssetProductRef, [u8; 32])>,
    shaders: HashMap<[u8; 32], Material3dShaderAsset>,
    target: RefCell<Planned>,
    epoch: Option<GpuEpoch>,
    capacity: WarmCapacity,
    queue: PsoPrewarmQueue<WarmKey>,
    report: PsoPrewarmReport,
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

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn shader_counts(&self) -> (usize, usize) {
        (self.shaders.len(), self.unresolved.len())
    }

    fn resolve_resident(&mut self) {
        let Some(source) = &self.source else {
            return;
        };
        let backend = source.backend();
        let mut changed = HashSet::new();
        self.unresolved.retain(|&(reference, digest)| {
            if self.shaders.contains_key(&digest) {
                return false;
            }
            let shader =
                match backend.read_resident(reference, Some(NpakEntryKind::Material3dShader)) {
                    Ok(payload) => Material3dShaderAsset::from_cooked(&payload.bytes).ok(),
                    Err(AssetLoadError::NotResident { .. }) => return true,
                    Err(_) => None,
                };
            if let Some(shader) = shader.filter(|s| s.compiled().digest() == digest) {
                self.shaders.insert(digest, shader);
            } else {
                self.failed.insert((reference, digest));
            }
            changed.insert(digest);
            false
        });
        if changed.is_empty() {
            return;
        }
        self.unresolved
            .retain(|(_, digest)| !self.shaders.contains_key(digest));
        // One verified product can supply all aliases, including rows from earlier views.
        let target = self.target.get_mut();
        for (&view, rows) in &target.seen {
            for &row in rows {
                if row.custom_shader.is_some()
                    && row.shader_digest.is_some_and(|id| changed.contains(&id))
                {
                    target.pending.entry(view).or_default().insert(row);
                }
            }
        }
    }
}

impl Gpu3dPass {
    /// Queues stock pipelines for each GPU epoch. Also queues custom
    /// pipelines as their validated shaders become resident.
    pub fn set_pso_manifest(&mut self, manifest: PsoManifest, source: &RuntimeAssetSource) {
        self.install_pso_manifest(manifest, Some(source.clone()), HashMap::new());
    }

    /// Queues a manifest backed by already-validated custom shaders without re-encoding or
    /// re-validating them through a [`RuntimeAssetSource`].
    pub fn set_pso_manifest_with_shaders(
        &mut self,
        manifest: PsoManifest,
        shaders: impl IntoIterator<Item = (AssetProductRef, Material3dShaderAsset)>,
    ) {
        self.install_pso_manifest(manifest, None, shaders.into_iter().collect());
    }

    fn install_pso_manifest(
        &mut self,
        manifest: PsoManifest,
        source: Option<RuntimeAssetSource>,
        preloaded: HashMap<AssetProductRef, Material3dShaderAsset>,
    ) {
        self.clear_prewarming();
        let mut warm = StartupPrewarm {
            source,
            ..Default::default()
        };
        for &row in manifest.entries() {
            if let (Some(reference), Some(digest)) = (row.custom_shader, row.shader_digest) {
                match preloaded.get(&reference) {
                    Some(shader) if shader.compiled().digest() == digest => {
                        warm.shaders.insert(digest, shader.clone());
                    }
                    Some(_) => {
                        warm.failed.insert((reference, digest));
                    }
                    None if warm.source.is_some() => {
                        warm.unresolved.insert((reference, digest));
                    }
                    None => {}
                }
            }
            warm.inventory.entry(row.into()).or_default().push(row);
        }
        self.startup_prewarm = Some(warm);
    }

    /// Latest inventory for the active GPU epoch, including keys awaiting validation.
    pub fn startup_prewarm_report(&self) -> Option<PsoPrewarmReport> {
        self.startup_prewarm.as_ref().map(|warm| warm.report)
    }

    pub(super) fn prewarm_incremental(&mut self, gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        self.step_startup_prewarm(gpu, None).map(|_| ())
    }

    pub(super) fn step_startup_prewarm(
        &mut self,
        gpu: &GpuContext,
        budget: Option<usize>,
    ) -> Result<Option<PsoPrewarmReport>, WgpuRenderError> {
        let Some(prewarm) = &mut self.startup_prewarm else {
            return Ok(None);
        };
        if gpu.is_lost() {
            return Err(WgpuRenderError::DeviceLost);
        }
        prewarm.resolve_resident();
        let target = prewarm.target.get_mut();
        if prewarm.epoch != Some(gpu.epoch()) {
            prewarm.epoch = Some(gpu.epoch());
            prewarm.capacity = Default::default();
            prewarm.queue = Default::default();
            prewarm.report = PsoPrewarmReport::default();
            target.pending.clone_from(&target.seen);
        }
        if target.pending.is_empty() && prewarm.queue.is_idle() {
            if let Some(device) = self.gpu.as_mut() {
                device.pipelines.poll_groups(self.frame);
            }
            return Ok(None);
        }

        let mut prewarm = self
            .startup_prewarm
            .take()
            .expect("startup prewarm configured");
        let frame = self.frame;
        let result = (|| {
            let target = prewarm.target.get_mut();
            if !target.pending.is_empty() {
                #[cfg(test)]
                {
                    prewarm.runs += 1;
                }
                let queue = prewarm.queue.begin();
                let mut plan = super::pipeline::WarmPlan::default();
                for (&view, rows) in &target.pending {
                    let (format, samples, demand) = view;
                    let prewarm_target = PsoPrewarmTarget {
                        color_formats: vec![format],
                        sample_counts: vec![samples],
                    };
                    let entries: Vec<_> = rows.iter().copied().collect();
                    #[cfg(test)]
                    {
                        prewarm.rows_processed += entries.len();
                    }
                    let indirect =
                        self.prepare_prewarm(gpu, &entries, &prewarm_target, Some(demand))?;
                    plan.collect(
                        &entries,
                        &prewarm_target,
                        |reference, digest| {
                            prewarm.shaders.get(&digest).ok_or_else(|| {
                                if prewarm.failed.contains(&(reference, digest)) {
                                    Outcome::Failed
                                } else if prewarm.unresolved.contains(&(reference, digest)) {
                                    Outcome::Pending
                                } else {
                                    Outcome::Unsupported
                                }
                            })
                        },
                        indirect,
                        Some(demand),
                    );
                }
                self.device_data(gpu)
                    .pipelines
                    .enqueue_prewarm(plan, &mut prewarm.capacity, queue);
                target.pending.clear();
            }
            let pipelines = &mut self.device_data(gpu).pipelines;
            pipelines.poll_groups(frame);
            let mut report = prewarm.queue.step(budget, |(key, pass)| {
                let shader = key
                    .digest()
                    .and_then(|id| prewarm.shaders.get(&id))
                    .map(Material3dShaderAsset::compiled)
                    .filter(|shader| key.matches_custom(shader));
                pipelines.prewarm_one(key.clone(), shader, *pass, frame, budget.is_some())
            });
            prewarm.capacity.add_unavailable(&mut report);
            prewarm.report = report;
            Ok((budget.is_some() && report.planned > 0).then_some(report))
        })();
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

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/material_shader_delivery.rs"]
mod tests;
