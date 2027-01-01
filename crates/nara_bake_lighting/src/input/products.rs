use crate::{BakeError, Inspection, invalid, light::Cookie};
use nara_asset::{
    AssetProductRef, NpakEntryKind,
    image::{ImageAsset, ImageFlags, ImageFormat},
    model::{Material3dAsset, MeshAsset},
};
#[cfg(feature = "baozi-importer")]
use nara_asset::{ImportedBundle, MODEL_IMPORTER};
use nara_cook::{baked_scene::BakeDependencies, delivery::BakeArchive};
use nara_core::{Affine3A, AssetId};
use nara_render_data_3d::LightCookie3d;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) struct Products<'a> {
    pub(crate) index: &'a Inspection,
    project: PathBuf,
    asset_root: PathBuf,
    pub(super) stop: &'a dyn Fn() -> bool,
    archive: Option<BakeArchive>,
    #[cfg(feature = "baozi-importer")]
    pub(super) bundles: BTreeMap<AssetId, (ImportedBundle, BakeDependencies)>,
    cached_bytes: usize,
    used_sources: BTreeSet<AssetId>,
    meshes: BTreeMap<AssetProductRef, Arc<MeshAsset>>,
    materials: BTreeMap<AssetProductRef, Arc<Material3dAsset>>,
    images: BTreeMap<AssetProductRef, Arc<ImageAsset>>,
    environment_images: BTreeMap<AssetProductRef, Arc<ImageAsset>>,
    cookie_images: BTreeMap<AssetProductRef, Option<Arc<ImageAsset>>>,
}

impl<'a> Products<'a> {
    pub(crate) fn new(index: &'a Inspection, project: &Path, stop: &'a dyn Fn() -> bool) -> Self {
        Self {
            index,
            project: project.to_path_buf(),
            asset_root: project.join(index.asset_root().as_str()),
            stop,
            archive: None,
            #[cfg(feature = "baozi-importer")]
            bundles: BTreeMap::new(),
            cached_bytes: 0,
            used_sources: BTreeSet::new(),
            meshes: BTreeMap::new(),
            materials: BTreeMap::new(),
            images: BTreeMap::new(),
            environment_images: BTreeMap::new(),
            cookie_images: BTreeMap::new(),
        }
    }

    pub(crate) fn begin_scene(&mut self) {
        self.used_sources.clear();
        // Evict whole generations at scene boundaries so bundle dependencies and
        // their decoded children always have identical lifetimes.
        if self.cached_bytes > 128 * 1024 * 1024 {
            self.meshes.clear();
            self.images.clear();
            self.materials.clear();
            self.environment_images.clear();
            self.cookie_images.clear();
            #[cfg(feature = "baozi-importer")]
            self.bundles.clear();
            self.cached_bytes = 0;
        }
    }

    /// Validate a source once on first use in each scene, including decoded cache hits.
    fn validate_source(&mut self, reference: AssetProductRef) -> Result<(), BakeError> {
        let id = reference.source_id();
        if self.used_sources.contains(&id) {
            return Ok(());
        }
        if (self.stop)() {
            return Err(BakeError::Interrupted);
        }
        #[cfg(feature = "baozi-importer")]
        if let Some((old, observations)) = self.bundles.get(&id) {
            let asset = self
                .index
                .record_for_id(id)
                .and_then(|row| self.index.indexed_asset(row))
                .ok_or_else(|| invalid("missing cached model"))?;
            // Cook keeps file digests opaque. Merge fresh observations to compare the
            // source and every companion, including edits with identical output bytes.
            let fresh = nara_cook::delivery::import_bake_model(self.index, asset)
                .map_err(BakeError::Archive)?;
            let mut verified = BakeDependencies::default();
            verified.extend(observations).map_err(invalid)?;
            if verified.extend(&fresh.1).is_err() || old != &fresh.0 {
                self.meshes.retain(|r, _| r.source_id() != id);
                self.materials.retain(|r, _| r.source_id() != id);
                self.images.retain(|r, _| r.source_id() != id);
                self.environment_images.retain(|r, _| r.source_id() != id);
                self.cookie_images.retain(|r, _| r.source_id() != id);
                for product in fresh.0.products() {
                    self.cached_bytes = self.cached_bytes.saturating_add(product.bytes.len());
                }
                self.bundles.insert(id, fresh);
            }
            self.used_sources.insert(id);
            return Ok(());
        }
        if let Some(archive) = &self.archive {
            #[cfg(feature = "baozi-importer")]
            if self
                .index
                .record_for_id(id)
                .and_then(|r| self.index.indexed_asset(r))
                .is_some_and(|a| a.meta().importer() == MODEL_IMPORTER)
            {
                return Ok(());
            }
            archive
                .record_dependencies(self.index, id, &mut BakeDependencies::default())
                .map_err(BakeError::Archive)?;
            self.used_sources.insert(id);
        }
        Ok(())
    }
    pub(crate) fn record_dependencies(
        &self,
        inputs: &mut BakeDependencies,
    ) -> Result<(), BakeError> {
        for &id in &self.used_sources {
            #[cfg(feature = "baozi-importer")]
            if let Some((_, dependencies)) = self.bundles.get(&id) {
                inputs.extend(dependencies).map_err(invalid)?;
                continue;
            }
            self.archive
                .as_ref()
                .ok_or_else(|| invalid("missing cooked archive"))?
                .record_dependencies(self.index, id, inputs)
                .map_err(BakeError::Archive)?;
        }
        Ok(())
    }

    pub(crate) fn product<T>(
        &mut self,
        reference: AssetProductRef,
        kind: NpakEntryKind,
        decode: impl FnOnce(&[u8]) -> Result<T, BakeError>,
    ) -> Result<T, BakeError> {
        if (self.stop)() {
            return Err(BakeError::Interrupted);
        }
        self.validate_source(reference)?;
        #[cfg(feature = "baozi-importer")]
        {
            let id = reference.source_id();
            if let Some(asset) = self
                .index
                .record_for_id(id)
                .and_then(|row| self.index.indexed_asset(row))
                .filter(|asset| asset.meta().importer() == MODEL_IMPORTER)
            {
                let (bundle, _) = match self.bundles.entry(id) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        let imported = nara_cook::delivery::import_bake_model(self.index, asset)
                            .map_err(BakeError::Archive)?;
                        for product in imported.0.products() {
                            self.cached_bytes =
                                self.cached_bytes.saturating_add(product.bytes.len());
                        }
                        entry.insert(imported)
                    }
                };
                let product = bundle
                    .get(reference)
                    .filter(|product| product.kind == kind)
                    .ok_or_else(|| {
                        invalid(format!(
                            "{} has no {kind} product {reference}",
                            asset.path()
                        ))
                    })?;
                self.used_sources.insert(id);
                self.cached_bytes = self.cached_bytes.saturating_add(product.bytes.len());
                return decode(&product.bytes);
            }
        }
        if self.archive.is_none() {
            let archive =
                nara_cook::delivery::open_bake_archive(&self.project, &self.asset_root, self.stop)
                    .map_err(|error| {
                        if error.is_interrupted() {
                            BakeError::Interrupted
                        } else {
                            BakeError::Archive(error)
                        }
                    })?;
            self.archive = Some(archive);
        }
        let bytes = self
            .archive
            .as_ref()
            .ok_or_else(|| invalid("missing cooked archive"))?
            .archive()
            .read_product_kind(reference, kind)
            .map_err(invalid)?;
        self.used_sources.insert(reference.source_id());
        self.cached_bytes = self.cached_bytes.saturating_add(bytes.len());
        decode(&bytes)
    }

    pub(crate) fn mesh(&mut self, reference: AssetProductRef) -> Result<Arc<MeshAsset>, BakeError> {
        self.validate_source(reference)?;
        if let Some(mesh) = self.meshes.get(&reference) {
            self.used_sources.insert(reference.source_id());
            return Ok(Arc::clone(mesh));
        }
        let mesh = self.product(reference, NpakEntryKind::Mesh, |bytes| {
            MeshAsset::from_cooked(bytes).map(Arc::new).map_err(invalid)
        })?;
        self.meshes.insert(reference, Arc::clone(&mesh));
        Ok(mesh)
    }

    pub(super) fn material(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<Material3dAsset>, BakeError> {
        self.validate_source(reference)?;
        if let Some(material) = self.materials.get(&reference) {
            self.used_sources.insert(reference.source_id());
            return Ok(Arc::clone(material));
        }
        let material = self.product(reference, NpakEntryKind::Material3d, |bytes| {
            Material3dAsset::from_cooked(bytes)
                .map(Arc::new)
                .map_err(invalid)
        })?;
        self.materials.insert(reference, Arc::clone(&material));
        Ok(material)
    }

    pub(crate) fn image(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ImageAsset>, BakeError> {
        self.validate_source(reference)?;
        if let Some(image) = self.images.get(&reference) {
            self.used_sources.insert(reference.source_id());
            return Ok(Arc::clone(image));
        }
        let image = self.product(reference, NpakEntryKind::Image, |bytes| {
            ImageAsset::from_cooked(bytes)
                .map_err(invalid)?
                .materialize_base_rgba8()
                .map(Arc::new)
                .map_err(invalid)
        })?;
        self.charge_image(&image);
        self.images.insert(reference, Arc::clone(&image));
        Ok(image)
    }

    /// Loads an environment panorama for CPU lighting bake, preserving linear `Rgba16Float`
    /// radiance directly while expanding block-compressed LDR formats to `Rgba8`.
    pub(crate) fn environment_image(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ImageAsset>, BakeError> {
        self.validate_source(reference)?;
        if let Some(image) = self.environment_images.get(&reference) {
            self.used_sources.insert(reference.source_id());
            return Ok(Arc::clone(image));
        }
        let image = self.product(reference, NpakEntryKind::Image, |bytes| {
            let image = ImageAsset::from_cooked(bytes).map_err(invalid)?;
            if image.format() == ImageFormat::Rgba16Float {
                Ok(Arc::new(image))
            } else {
                image
                    .materialize_base_rgba8()
                    .map(Arc::new)
                    .map_err(invalid)
            }
        })?;
        self.charge_image(&image);
        self.environment_images
            .insert(reference, Arc::clone(&image));
        Ok(image)
    }

    fn charge_image(&mut self, image: &ImageAsset) {
        let e = image.extent();
        self.cached_bytes = self.cached_bytes.saturating_add(
            (e.width as usize)
                .saturating_mul(e.height as usize)
                .saturating_mul(8),
        );
    }
    pub(super) fn cookie(
        &mut self,
        component: &LightCookie3d,
        world: Affine3A,
    ) -> Result<Option<Cookie>, BakeError> {
        let Some(reference) = component
            .texture
            .as_ref()
            .and_then(nara_asset::AssetSlot::product_ref)
            .filter(|_| component.intensity.is_finite() && component.intensity > 0.0)
        else {
            return Ok(None);
        };
        self.validate_source(reference)?;
        let image = if let Some(image) = self.cookie_images.get(&reference) {
            self.used_sources.insert(reference.source_id());
            image.clone()
        } else {
            let image = self.product(reference, NpakEntryKind::Image, |bytes| {
                let image = ImageAsset::from_cooked(bytes).map_err(invalid)?;
                Ok((image.format() == ImageFormat::Rgba8
                    && !image.flags().contains(ImageFlags::NORMAL_MAP)
                    && image.try_resident_base_pixels().is_some())
                .then(|| Arc::new(image)))
            })?;
            if let Some(image) = &image {
                self.charge_image(image);
            }
            self.cookie_images.insert(reference, image.clone());
            image
        };
        Ok(image.and_then(|image| Cookie::new(image, component, world)))
    }
}
