use std::{
    cell::RefCell,
    collections::{BTreeSet, HashMap},
};

use nara_asset::{AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetSource};
use nara_render_core::{
    ViewDimension,
    gpu::{GpuContext, GpuEpoch, RenderPassRegistry, WgpuRenderError},
    material::{Material3dShaderAsset, PsoManifest},
};

use super::{Gpu3dPass, MsaaSamples, PsoPrewarmTarget};

#[derive(Clone, Default, PartialEq, Eq)]
struct WarmedTarget {
    formats: Vec<wgpu::TextureFormat>,
    samples: Vec<MsaaSamples>,
}

pub(super) struct StartupPrewarm {
    manifest: PsoManifest,
    source: RuntimeAssetSource,
    unresolved: BTreeSet<AssetProductRef>,
    shaders: HashMap<AssetProductRef, Material3dShaderAsset>,
    target: RefCell<WarmedTarget>,
    warmed: Option<(GpuEpoch, WarmedTarget, usize)>,
    #[cfg(test)]
    pub(super) runs: usize,
}

impl StartupPrewarm {
    pub(super) fn plan(&self, format: wgpu::TextureFormat, samples: MsaaSamples) {
        let mut target = self.target.borrow_mut();
        if !target.formats.contains(&format) {
            target.formats.push(format);
        }
        if !target.samples.contains(&samples) {
            target.samples.push(samples);
        }
    }

    fn resolve_resident(&mut self) {
        let backend = self.source.backend();
        self.unresolved.retain(|&reference| {
            match backend.read_resident(reference, Some(NpakEntryKind::Material3dShader)) {
                Ok(payload) => {
                    if let Ok(shader) = Material3dShaderAsset::from_cooked(&payload.bytes) {
                        self.shaders.insert(reference, shader);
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
        self.startup_prewarm = Some(StartupPrewarm {
            manifest,
            source: source.clone(),
            unresolved,
            shaders: HashMap::new(),
            target: RefCell::default(),
            warmed: None,
            #[cfg(test)]
            runs: 0,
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
        if prewarm
            .warmed
            .as_ref()
            .is_some_and(|(epoch, warmed, resolved)| {
                *epoch == gpu.epoch() && warmed == target && *resolved == prewarm.shaders.len()
            })
        {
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
        let result = self.prewarm_pso_manifest(
            gpu,
            &prewarm.manifest,
            &PsoPrewarmTarget {
                color_formats: target.formats.clone(),
                sample_counts: target.samples.clone(),
            },
            |reference| prewarm.shaders.get(&reference),
        );
        if result.is_ok() {
            prewarm.warmed = Some((gpu.epoch(), target.clone(), prewarm.shaders.len()));
        }
        self.startup_prewarm = Some(prewarm);
        result.map(|_| ())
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
                    .view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD)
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
        sync::Arc,
    };

    use nara_asset::cooked::NpakArchive;
    use nara_render_core::material::{MAX_PSO_MANIFEST_COOKED_BYTES, PSO_MANIFEST_COOKED};

    use super::{PsoManifest, RuntimeAssetSource};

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

    /// Opens a game archive and its optional pipeline inventory from one Cook generation.
    /// Cook state requires its reader lock even on the first publication. Published exports
    /// without a Cook writer require no lock.
    pub fn open_archive_with_pso(
        path: &Path,
    ) -> io::Result<(RuntimeAssetSource, Option<PsoManifest>)> {
        let directory = path.parent().unwrap_or_else(|| Path::new(""));
        let cook_state = directory
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(".nara"));
        let _lock = match File::open(directory.join("cook.lock")) {
            Ok(lock) => {
                lock.lock_shared()?;
                if directory.join("cook-pending").try_exists()? {
                    return Err(io::Error::other("an interrupted Cook needs recovery"));
                }
                Some(lock)
            }
            Err(error) if !cook_state && error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        let archive = NpakArchive::open(path).map_err(io::Error::other)?;
        let manifest = read_pso_manifest(directory)?;
        Ok((
            RuntimeAssetSource::from_npak_archive(Arc::new(archive)),
            manifest,
        ))
    }
}

#[cfg(any(unix, windows))]
pub use native::{open_archive_with_pso, read_pso_manifest};
