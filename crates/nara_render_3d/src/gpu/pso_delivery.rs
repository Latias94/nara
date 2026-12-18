use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap, VecDeque},
};

#[cfg(feature = "shader-reflect")]
use nara_asset::{AssetLoadError, NpakEntryKind};
use nara_asset::{AssetProductRef, RuntimeAssetSource};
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
    #[cfg(feature = "shader-reflect")]
    source: Option<RuntimeAssetSource>,
    #[cfg(feature = "shader-reflect")]
    unresolved: BTreeSet<AssetProductRef>,
    shaders: HashMap<AssetProductRef, Material3dShaderAsset>,
    target: RefCell<Planned>,
    #[cfg(feature = "shader-reflect")]
    waiting: HashMap<AssetProductRef, Vec<(ViewDemand, PsoManifestEntry)>>,
    epoch: Option<GpuEpoch>,
    capacity: super::pipeline::WarmCapacity,
    queue: VecDeque<(
        super::pipeline::MaterialPipelineKey,
        super::pipeline::PassPipeline,
    )>,
    completed: usize,
    total: usize,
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

    #[cfg(all(test, not(target_family = "wasm"), feature = "shader-reflect"))]
    pub(super) fn shader_counts(&self) -> (usize, usize) {
        (self.shaders.len(), self.unresolved.len())
    }

    #[cfg(feature = "shader-reflect")]
    fn resolve_resident(&mut self) {
        let Some(source) = &self.source else {
            return;
        };
        let backend = source.backend();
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
    /// Queues stock pipelines for each GPU epoch. With `shader-reflect` it also queues custom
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
        #[cfg(not(feature = "shader-reflect"))]
        let _ = source;
        #[cfg(feature = "shader-reflect")]
        let mut unresolved: BTreeSet<_> = manifest
            .entries()
            .iter()
            .filter_map(|row| row.custom_shader)
            .collect();
        let mut inventory = HashMap::<_, Vec<_>>::new();
        let mut expected_digests = HashMap::new();
        for &row in manifest.entries() {
            #[cfg(not(feature = "shader-reflect"))]
            if let Some(reference) = row.custom_shader
                && preloaded
                    .get(&reference)
                    .is_none_or(|shader| Some(shader.compiled().digest()) != row.shader_digest)
            {
                continue;
            }
            if row.custom_shader.is_none() || row.shader_digest.is_some() {
                inventory
                    .entry(WarmMaterial::from(row))
                    .or_default()
                    .push(row);
            }
            if let (Some(reference), Some(digest)) = (row.custom_shader, row.shader_digest) {
                expected_digests.insert(reference, digest);
            }
        }
        let mut shaders = HashMap::new();
        for (reference, shader) in preloaded {
            if expected_digests.get(&reference) == Some(&shader.compiled().digest()) {
                #[cfg(feature = "shader-reflect")]
                unresolved.remove(&reference);
                shaders.insert(reference, shader);
            }
        }
        self.startup_prewarm = Some(StartupPrewarm {
            inventory,
            #[cfg(feature = "shader-reflect")]
            source,
            #[cfg(feature = "shader-reflect")]
            unresolved,
            shaders,
            target: RefCell::default(),
            #[cfg(feature = "shader-reflect")]
            waiting: HashMap::new(),
            epoch: None,
            capacity: Default::default(),
            queue: VecDeque::new(),
            completed: 0,
            total: 0,
            #[cfg(test)]
            runs: 0,
            #[cfg(test)]
            rows_processed: 0,
        });
    }

    pub(super) fn prewarm_startup(&mut self, gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        self.step_startup_prewarm(gpu, None).map(|_| ())
    }

    pub(super) fn step_startup_prewarm(
        &mut self,
        gpu: &GpuContext,
        budget: Option<usize>,
    ) -> Result<Option<(usize, usize)>, WgpuRenderError> {
        let Some(prewarm) = &mut self.startup_prewarm else {
            return Ok(None);
        };
        if gpu.is_lost() {
            return Err(WgpuRenderError::DeviceLost);
        }
        #[cfg(feature = "shader-reflect")]
        prewarm.resolve_resident();
        let target = prewarm.target.get_mut();
        if prewarm.epoch != Some(gpu.epoch()) {
            prewarm.epoch = Some(gpu.epoch());
            prewarm.capacity = Default::default();
            prewarm.queue.clear();
            prewarm.completed = 0;
            prewarm.total = 0;
            #[cfg(feature = "shader-reflect")]
            prewarm.waiting.clear();
            target.pending.clone_from(&target.seen);
        }
        if target.pending.is_empty() && prewarm.queue.is_empty() {
            if let Some(device) = self.gpu.as_mut() {
                device.pipelines.poll_groups(self.frame);
            }
            prewarm.completed = 0;
            prewarm.total = 0;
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
                    #[cfg(feature = "shader-reflect")]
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
                        &prewarm_target,
                        |reference| prewarm.shaders.get(&reference),
                        indirect,
                        Some(demand),
                    );
                }
                if budget.is_none() && prewarm.queue.is_empty() {
                    self.device_data(gpu).pipelines.submit_prewarm(
                        plan,
                        frame,
                        &mut prewarm.capacity,
                    );
                    target.pending.clear();
                    prewarm.completed = 0;
                    prewarm.total = 0;
                    return Ok(None);
                }
                prewarm.total += self.device_data(gpu).pipelines.enqueue_prewarm(
                    plan,
                    &mut prewarm.capacity,
                    &mut prewarm.queue,
                );
                target.pending.clear();
            }
            let pipelines = &mut self.device_data(gpu).pipelines;
            pipelines.poll_groups(frame);
            let limit = budget.map(|n| n.max(1));
            let mut compiled = 0;
            let mut stepped = false;
            while limit.is_none_or(|n| compiled < n)
                && let Some((key, pass)) = prewarm.queue.pop_front()
            {
                let shader = key.is_custom().then(|| {
                    prewarm
                        .shaders
                        .values()
                        .map(Material3dShaderAsset::compiled)
                        .find(|shader| key.matches_custom(shader))
                });
                let did_compile = pipelines.prewarm_one(key, shader.flatten(), pass, frame);
                prewarm.completed += 1;
                if did_compile {
                    compiled += 1;
                    stepped = true;
                }
            }
            if budget.is_none() || (prewarm.queue.is_empty() && !stepped) {
                prewarm.completed = 0;
                prewarm.total = 0;
                Ok(None)
            } else if !prewarm.queue.is_empty() {
                Ok(Some((prewarm.completed, prewarm.total)))
            } else {
                let done = prewarm.total;
                prewarm.completed = 0;
                prewarm.total = 0;
                Ok(Some((done, done)))
            }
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
