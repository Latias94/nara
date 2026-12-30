use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use nara_animation::BoneSocket;
use nara_asset::{
    AssetProductRef, NpakEntryKind,
    image::{ImageAsset, ImageFlags, ImageFormat},
    model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshTopology, ShadingModel3d,
        TextureBinding3d,
    },
};
#[cfg(feature = "baozi-importer")]
use nara_asset::{ImportedBundle, MODEL_IMPORTER};
use nara_cook::{baked_scene::BakeDependencies, delivery::BakeArchive, schema::RigidBody2d};
use nara_core::{Affine3A, AssetId, EntityUuid, Vec2, Vec3, Vec4};
use nara_reflect::Schema;
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    AmbientCubeGrid3d, AreaLight3d, IrradianceProbe3d, LightCookie3d, Lightmap3dSource,
    LightmapUvSet, LodGroup3d, MultiMesh3d, NotShadowCaster, NotShadowReceiver,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{
        AmbientLight, AnimationSource, DirectionalLight, Mesh3d, PointLight, RigidBody3d,
        SpotLight, StandardMaterial,
    },
    spatial::{MorphWeights3d, Transform, Visibility},
};

use super::{
    BakeError, Inspection,
    atlas::UvTriangle,
    environment::Views,
    invalid,
    light::{Cookie, Light},
    texture::rgb,
    trace::{TextureSample, Triangle},
};

pub(super) fn geometry(points: [Vec3; 3]) -> Option<(f64, Vec3)> {
    let [a, b, c] = points.map(Vec3::as_dvec3);
    let cross = (b - a).cross(c - a);
    let area = cross.length();
    (area.is_finite() && area > 0.).then(|| (area, (cross / area).as_vec3()))
}
pub(super) fn uv_area(uv: [Vec2; 3]) -> Option<f64> {
    let [a, b, c] = uv.map(|v| v.as_dvec2());
    let area = (b - a).perp_dot(c - a);
    (area != 0. && area.is_finite()).then_some(area)
}
pub(super) struct Products<'a> {
    pub(super) index: &'a Inspection,
    project: PathBuf,
    asset_root: PathBuf,
    stop: &'a dyn Fn() -> bool,
    archive: Option<BakeArchive>,
    #[cfg(feature = "baozi-importer")]
    bundles: BTreeMap<AssetId, (ImportedBundle, BakeDependencies)>,
    cached_bytes: usize,
    used_sources: BTreeSet<AssetId>,
    meshes: BTreeMap<AssetProductRef, Arc<MeshAsset>>,
    materials: BTreeMap<AssetProductRef, Arc<Material3dAsset>>,
    images: BTreeMap<AssetProductRef, Arc<ImageAsset>>,
    environment_images: BTreeMap<AssetProductRef, Arc<ImageAsset>>,
    cookie_images: BTreeMap<AssetProductRef, Option<Arc<ImageAsset>>>,
}

impl<'a> Products<'a> {
    pub(super) fn new(index: &'a Inspection, project: &Path, stop: &'a dyn Fn() -> bool) -> Self {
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

    pub(super) fn begin_scene(&mut self) {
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
    pub(super) fn record_dependencies(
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

    pub(super) fn product<T>(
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

    pub(super) fn mesh(&mut self, reference: AssetProductRef) -> Result<Arc<MeshAsset>, BakeError> {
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

    fn material(&mut self, reference: AssetProductRef) -> Result<Arc<Material3dAsset>, BakeError> {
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

    pub(super) fn image(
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
    pub(super) fn environment_image(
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
    fn cookie(
        &mut self,
        component: &LightCookie3d,
        world: Affine3A,
    ) -> Result<Option<Cookie>, BakeError> {
        let Some(reference) = component
            .texture
            .as_ref()
            .and_then(nara_asset::AssetSlot::product_ref)
            .filter(|_| component.intensity > 0.0)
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

pub(super) type Page = (EntityUuid, u32);

pub(super) struct Probe {
    pub(super) row: usize,
    pub(super) position: Vec3,
    pub(super) layers: RenderLayers,
    pub(super) component: IrradianceProbe3d,
}

pub(super) struct AmbientGrid {
    pub(super) row: usize,
    pub(super) layers: RenderLayers,
    pub(super) component: AmbientCubeGrid3d,
}

#[derive(Default)]
pub(super) struct LightingInput {
    pub(super) triangles: Vec<Triangle>,
    pub(super) lights: Vec<Light>,
    pub(super) page_layouts: Vec<nara_render_data_3d::LightmapPageLayout>,
    pub(super) pages: BTreeMap<Page, Vec<UvTriangle>>,
    pub(super) bindings: BTreeMap<Page, Vec<(usize, Lightmap3dSource)>>,
    pub(super) probes: Vec<Probe>,
    pub(super) ambient_grids: Vec<AmbientGrid>,
    pub(super) views: Views,
    pub(super) ambient: Vec<(RenderLayers, Vec3)>,
    pub(super) light_rows: Vec<(usize, RenderLayers, &'static str)>,
}

struct MeshPlacement {
    frame: Frame,
    id: EntityUuid,
    binding: Option<Lightmap3dSource>,
    casts_shadows: bool,
    receives_shadows: bool,
    color: Vec4,
}

const WORKING_LIMIT: usize = 1024 * 1024 * 1024;
#[derive(Default)]
struct BakePlan {
    counts: HashMap<*const MeshAsset, usize>,
    placements: Vec<(Arc<MeshAsset>, Arc<Material3dDescriptor>, MeshPlacement)>,
    layers: BTreeMap<Page, RenderLayers>,
    bytes: usize,
}
impl BakePlan {
    fn charge(&mut self, count: usize, stride: usize) -> Result<(), BakeError> {
        self.bytes = count
            .checked_mul(stride)
            .and_then(|n| self.bytes.checked_add(n))
            .filter(|n| *n <= WORKING_LIMIT)
            .ok_or_else(|| invalid("bake working memory budget exceeded"))?;
        Ok(())
    }
    fn stage(
        &mut self,
        mesh: &Arc<MeshAsset>,
        material: &Arc<Material3dDescriptor>,
        placement: MeshPlacement,
        dry: bool,
        stop: &dyn Fn() -> bool,
    ) -> Result<(), BakeError> {
        if !static_triangles(mesh)
            || material.alpha_mode.is_blended()
            || placement.binding.is_none() && dry
        {
            return Ok(());
        }
        let count = match self.counts.entry(Arc::as_ptr(mesh)) {
            std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
            std::collections::hash_map::Entry::Vacant(entry) => *entry.insert(
                mesh.draw_index_ranges()
                    .try_fold(0usize, |n, r| n.checked_add(r.len() / 3))
                    .ok_or_else(|| invalid("triangle count overflow"))?,
            ),
        };
        self.charge(1, size_of::<MeshPlacement>() * 2)?;
        if !dry {
            self.charge(
                count,
                2 * size_of::<Triangle>() + super::trace::BVH_BYTES_PER_FACE,
            )?;
        }
        if let Some(binding) = placement.binding {
            self.charge(count, 2 * size_of::<UvTriangle>() + 256)?;
            // Keep the raw expansion charge even when no face survives world-space projection.
            let mut valid = false;
            for (i, vertices) in mesh.draw_triangles().enumerate() {
                if i % 256 == 0 && stop() {
                    return Err(BakeError::Interrupted);
                }
                let points = vertices.map(|v| {
                    placement
                        .frame
                        .world
                        .transform_point3(mesh.positions()[v as usize])
                });
                if points.iter().any(|p| !p.is_finite()) {
                    return Err(invalid(format!(
                        "invalid world position on {}",
                        placement.id
                    )));
                }
                if geometry(points).is_some() {
                    valid = true;
                    break;
                }
            }
            if !valid {
                return Ok(());
            }
            let layers = self
                .layers
                .entry((binding.atlas.unwrap_or(placement.id), binding.layer))
                .or_insert(RenderLayers::NONE);
            *layers = layers.union(placement.frame.layers);
        }
        self.placements
            .push((mesh.clone(), material.clone(), placement));
        Ok(())
    }
    fn admit_atlas(
        &mut self,
        report: &super::BakeLightingReport,
        lights: &[Light],
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<nara_render_data_3d::LightmapPageLayout>, BakeError> {
        let size = report.effective_atlas_size;
        let mut layouts = Vec::new();
        let mut pages = 0usize;
        let mut peak = 0;
        // Reject a provably oversized set before indexing even a single light.
        super::atlas::check_budget(size, self.layers.len())?;
        let index =
            if !self.layers.is_empty() && report.mode == super::BakeLightingMode::MixedShadowmask {
                super::light::ShadowIndex::build(lights, stop)?
            } else {
                Default::default()
            };
        for &layers in self.layers.values() {
            if stop() {
                return Err(BakeError::Interrupted);
            }
            let layout = nara_render_data_3d::LightmapPageLayout {
                directional: report.directional_lightmaps,
                shadowmask_lights: index.select(layers),
            };
            let count = layout.pages_per_set() as usize;
            pages = pages
                .checked_add(count)
                .ok_or_else(|| invalid("page count overflow"))?;
            super::atlas::check_budget(size, pages)?;
            peak = peak.max(count);
            layouts.push(layout);
        }
        if pages != 0 {
            let cells = (size as usize)
                .checked_pow(2)
                .ok_or_else(|| invalid("atlas size overflow"))?;
            self.charge(cells, 32)?;
            if !report.dry_run {
                let stride = pages
                    .checked_mul(8)
                    .and_then(|archive| peak.checked_add(4)?.checked_mul(16)?.checked_add(archive))
                    .ok_or_else(|| invalid("atlas working memory overflow"))?;
                self.charge(cells, stride)?;
            }
        }
        Ok(layouts)
    }
}
impl LightingInput {
    pub(super) fn gather(
        document: &SceneDocument,
        frames: &Frames,
        report: &super::BakeLightingReport,
        products: &mut Products<'_>,
        stop: &impl Fn() -> bool,
    ) -> Result<Self, BakeError> {
        let mut input = Self::default();
        let mut plan = BakePlan::default();
        let material_default = Material3dDescriptor::default();
        for frame in frames.values() {
            if stop() {
                return Err(BakeError::Interrupted);
            }
            if !frame.visible {
                continue;
            }
            let row = &document.entities[frame.row];
            input.views.add(row, frame.layers)?;
            if frame.layers.is_empty() || frame.moving {
                continue;
            }
            let position = frame.world.translation.into();
            if let Some(probe) = row
                .typed::<IrradianceProbe3d>()?
                .filter(|probe| probe.enabled)
            {
                input.probes.push(Probe {
                    row: frame.row,
                    position,
                    layers: frame.layers,
                    component: probe,
                });
            }
            if let Some(component) = row
                .typed::<AmbientCubeGrid3d>()?
                .filter(|grid| grid.enabled)
            {
                input.ambient_grids.push(AmbientGrid {
                    row: frame.row,
                    layers: frame.layers,
                    component,
                });
            }
            input.lights(row, *frame, products)?;
            let mesh = row.typed::<Mesh3d>()?;
            let multi = row.typed::<MultiMesh3d>()?;
            let multi = multi
                .as_ref()
                .filter(|multi| !multi.visible_instances().is_empty())
                .and_then(|multi| multi.mesh.product_ref().map(|source| (source, multi)));
            if mesh.is_none() && multi.is_none() {
                continue;
            }
            let material_source = row
                .typed::<StandardMaterial>()?
                .and_then(|source| source.0.product_ref());
            let casts_shadows = row.typed::<NotShadowCaster>()?.is_none();
            let receives_shadows = row.typed::<NotShadowReceiver>()?.is_none();
            if let Some(source) = mesh.and_then(|mesh| mesh.0.product_ref()) {
                let mesh = products.mesh(source)?;
                let material = material_source
                    .map(|source| products.material(source))
                    .transpose()?;
                let material = Arc::new(
                    material
                        .as_deref()
                        .map_or(&material_default, Material3dAsset::descriptor)
                        .clone(),
                );
                let binding = if accepts_lightmap_receiver(&material)
                    && row.typed::<LodGroup3d>()?.is_none()
                {
                    row.typed::<Lightmap3dSource>()?
                } else {
                    None
                };
                plan.stage(
                    &mesh,
                    &material,
                    MeshPlacement {
                        frame: *frame,
                        id: row.id,
                        binding,
                        casts_shadows,
                        receives_shadows,
                        color: Vec4::ONE,
                    },
                    report.dry_run,
                    stop,
                )?;
            }
            if let Some((source, multi)) = multi {
                let layers = row
                    .typed::<RenderLayers>()?
                    .unwrap_or(RenderLayers(multi.layers));
                if layers.is_empty() {
                    continue;
                }
                let mesh = products.mesh(source)?;
                let material = multi
                    .material
                    .as_ref()
                    .and_then(nara_asset::AssetSlot::product_ref)
                    .or(material_source)
                    .map(|source| products.material(source))
                    .transpose()?;
                let material = Arc::new(
                    material
                        .as_deref()
                        .map_or(&material_default, Material3dAsset::descriptor)
                        .clone(),
                );
                if !static_triangles(&mesh) || material.alpha_mode.is_blended() {
                    continue;
                }
                for instance in multi.visible_instances() {
                    if stop() {
                        return Err(BakeError::Interrupted);
                    }
                    let world = frame.world * instance.transform;
                    if !world.is_finite() || !world.inverse().is_finite() {
                        continue;
                    }
                    plan.stage(
                        &mesh,
                        &material,
                        MeshPlacement {
                            frame: Frame {
                                world,
                                layers,
                                ..*frame
                            },
                            id: row.id,
                            // Dense instances share the mesh UVs, so they cannot share a baked page.
                            binding: None,
                            casts_shadows: casts_shadows && multi.cast_shadows,
                            receives_shadows: receives_shadows && multi.receive_shadows,
                            color: instance.color,
                        },
                        report.dry_run,
                        stop,
                    )?;
                }
            }
        }
        input.page_layouts = plan.admit_atlas(report, &input.lights, stop)?;
        for (mesh, material, placement) in plan.placements {
            if stop() {
                return Err(BakeError::Interrupted);
            }
            input.mesh(&mesh, &material, placement, products, report.dry_run)?;
        }
        Ok(input)
    }

    fn lights(
        &mut self,
        row: &SceneEntity,
        frame: Frame,
        products: &mut Products<'_>,
    ) -> Result<(), BakeError> {
        let position = frame.world.translation.into();
        let forward = frame.world.transform_vector3(Vec3::NEG_Z).try_normalize();
        if let Some(light) = row.typed::<AmbientLight>()? {
            self.ambient
                .push((frame.layers, rgb(light.color) * light.intensity));
            self.light_rows
                .push((frame.row, frame.layers, AmbientLight::COMPONENT_ID));
        }
        let directional = row.typed::<DirectionalLight>()?.zip(forward);
        let point = row.typed::<PointLight>()?;
        let spot = row.typed::<SpotLight>()?.zip(forward);
        let cookie = if (directional.is_some() || point.is_some() || spot.is_some())
            && let Some(component) = row.typed::<LightCookie3d>()?
        {
            products.cookie(&component, frame.world)?
        } else {
            None
        };
        let mut add = |mut light: Light, component| {
            self.light_rows.push((frame.row, light.layers, component));
            light.uuid = Some(row.id);
            self.lights.push(light);
        };
        if let Some((light, forward)) = directional {
            add(
                Light::directional(
                    forward,
                    rgb(light.color) * light.intensity,
                    frame.layers,
                    light.shadows_enabled,
                )
                .with_cookie(cookie.clone()),
                DirectionalLight::COMPONENT_ID,
            );
        }
        if let Some(light) = point {
            add(
                Light::local(
                    position,
                    light.range,
                    rgb(light.color) * light.intensity,
                    None,
                    frame.layers,
                    light.shadows_enabled,
                )
                .with_cookie(cookie.clone()),
                PointLight::COMPONENT_ID,
            );
        }
        if let Some((light, forward)) = spot {
            add(
                Light::local(
                    position,
                    light.range,
                    rgb(light.color) * light.intensity,
                    Some((forward, light.inner_angle, light.outer_angle)),
                    frame.layers,
                    light.shadows_enabled,
                )
                .with_cookie(cookie),
                SpotLight::COMPONENT_ID,
            );
        }
        if let Some(area) = row.typed::<AreaLight3d>()?.filter(|light| light.visible) {
            let layers = row.typed::<RenderLayers>()?.unwrap_or(area.layers);
            if !layers.is_empty()
                && let Some(light) = Light::area(area, frame.world, layers)
            {
                add(light, AreaLight3d::COMPONENT_ID);
            }
        }
        Ok(())
    }

    fn mesh(
        &mut self,
        mesh: &MeshAsset,
        material: &Material3dDescriptor,
        placement: MeshPlacement,
        products: &mut Products<'_>,
        dry: bool,
    ) -> Result<(), BakeError> {
        let attrs = mesh.attributes();
        if !static_triangles(mesh) || material.alpha_mode.is_blended() {
            return Ok(());
        }
        let MeshPlacement {
            frame,
            id,
            binding,
            casts_shadows,
            receives_shadows,
            color,
        } = placement;
        let uvs = binding
            .map(|source| {
                receiver_uvs(mesh, source).ok_or_else(|| {
                    invalid(format!(
                        "lightmap receiver {id} has no {:?} UVs",
                        source.uv_set
                    ))
                })
            })
            .transpose()?;
        let normal_matrix = frame.world.matrix3.inverse().transpose();
        let mirror = frame.world.matrix3.determinant() < 0.0;
        let diffuse = rgb(material.base_color).clamp(Vec3::ZERO, Vec3::ONE)
            * color.truncate()
            * material_diffuse_scale(material);
        let mut projected = Vec::new();
        let mut edges = HashMap::<[u32; 2], usize>::new();
        let mut charts = Vec::new();
        let base_texture = material
            .base_color_texture
            .as_ref()
            .map(|texture| load_texture(products, texture))
            .transpose()?;
        let emissive_texture = material
            .emissive_texture
            .as_ref()
            .map(|texture| load_texture(products, texture))
            .transpose()?;
        for (face, [a, b, c]) in mesh.draw_triangles().enumerate() {
            if face % 256 == 0 && (products.stop)() {
                return Err(BakeError::Interrupted);
            }
            let vertices = if mirror { [a, c, b] } else { [a, b, c] };
            let positions =
                vertices.map(|i| frame.world.transform_point3(mesh.positions()[i as usize]));
            if !positions.iter().all(|point| point.is_finite()) {
                return Err(invalid(format!("invalid world position on {id}")));
            }
            let Some((_, normal)) = geometry(positions) else {
                continue;
            };
            let triangle = self.triangles.len();
            if !dry {
                let normals = vertices.map(|i| {
                    attrs.normals.as_ref().map_or(normal, |values| {
                        (normal_matrix * values[i as usize])
                            .try_normalize()
                            .filter(|n| n.dot(normal) > 0.0)
                            .unwrap_or(normal)
                    })
                });
                let colors = vertices.map(|i| {
                    attrs
                        .colors
                        .as_ref()
                        .map_or(Vec4::ONE, |colors| colors[i as usize])
                });

                self.triangles.push(Triangle {
                    positions,
                    normals,
                    normal,
                    albedo: diffuse,
                    emissive: material.emissive.to_vec3(),
                    alpha_mode: material.alpha_mode,
                    double_sided: material.double_sided,
                    layers: frame.layers,
                    casts_shadows,
                    receives_shadows,
                    use_vertex_colors: material.use_vertex_colors,
                    colors: colors.map(|color| color.truncate()),
                    color_alpha: if material.vertex_alpha_as_ao {
                        [1.0; 3]
                    } else {
                        colors.map(|color| color.w)
                    },
                    base_alpha: material.base_color.a * color.w,
                    uv0: attrs
                        .tex_coords_0
                        .as_ref()
                        .map(|uvs| vertices.map(|i| uvs[i as usize])),
                    uv1: attrs
                        .tex_coords_1
                        .as_ref()
                        .map(|uvs| vertices.map(|i| uvs[i as usize])),
                    base_texture: base_texture.clone(),
                    emissive_texture: emissive_texture.clone(),
                });
            }
            if let Some((uvs, binding)) = uvs.zip(binding) {
                let uv = vertices.map(|i| uvs[i as usize]);
                if !uv
                    .iter()
                    .all(|uv| uv.cmpge(Vec2::ZERO).all() && uv.cmple(Vec2::ONE).all())
                {
                    return Err(invalid(format!(
                        "lightmap receiver {id} has UVs outside [0, 1]"
                    )));
                }
                let uv = uv.map(|uv| uv * binding.uv_rect.scale + binding.uv_rect.offset);
                if uv_area(uv).is_none() {
                    return Err(invalid(format!(
                        "lightmap receiver {id} has degenerate UVs"
                    )));
                }
                connect_chart(&mut charts, &mut edges, vertices);
                projected.push(UvTriangle {
                    triangle,
                    uv,
                    chart: 0,
                });
            }
        }
        if let Some(binding) = binding.filter(|_| !projected.is_empty()) {
            let key = (binding.atlas.unwrap_or(id), binding.layer);
            let target = self.pages.entry(key).or_default();
            for (face, uv) in projected.iter_mut().enumerate() {
                uv.chart = target.len() + root(&mut charts, face);
            }
            target.extend(projected);
            let entries = self.bindings.entry(key).or_default();
            entries.push((frame.row, binding));
        }
        Ok(())
    }
}

pub(super) fn static_triangles(mesh: &MeshAsset) -> bool {
    mesh.topology() == MeshTopology::TriangleList
        && mesh.attributes().skin.is_none()
        && mesh.morph_targets().is_empty()
}

fn accepts_lightmap_receiver(material: &Material3dDescriptor) -> bool {
    matches!(
        material.shading_model,
        ShadingModel3d::Pbr | ShadingModel3d::MToon
    )
}

fn material_diffuse_scale(material: &Material3dDescriptor) -> f32 {
    if material.shading_model == ShadingModel3d::MToon {
        1.0
    } else {
        (1.0 - material.metallic) * (1.0 - material.transmission_factor)
    }
}

pub(super) fn receiver_uvs(mesh: &MeshAsset, source: Lightmap3dSource) -> Option<&[Vec2]> {
    match source.uv_set {
        LightmapUvSet::Uv0 => mesh.attributes().tex_coords_0.as_deref(),
        LightmapUvSet::Uv1 => mesh.attributes().tex_coords_1.as_deref(),
    }
}

fn load_texture(
    products: &mut Products<'_>,
    texture: &TextureBinding3d,
) -> Result<TextureSample, BakeError> {
    Ok(TextureSample {
        image: products.image(
            texture
                .texture
                .product_ref()
                .ok_or_else(|| invalid("baked materials require a texture product"))?,
        )?,
        sampler: texture.sampler,
        uv_set: texture.uv_set,
        transform: texture.uv_transform,
    })
}

pub(super) fn connect_chart(
    charts: &mut Vec<usize>,
    edges: &mut HashMap<[u32; 2], usize>,
    vertices: [u32; 3],
) {
    let face = charts.len();
    charts.push(face);
    for mut edge in [
        [vertices[0], vertices[1]],
        [vertices[1], vertices[2]],
        [vertices[2], vertices[0]],
    ] {
        edge.sort_unstable();
        if let Some(&other) = edges.get(&edge) {
            let (a, b) = (root(charts, face), root(charts, other));
            charts[a.max(b)] = a.min(b);
        } else {
            edges.insert(edge, face);
        }
    }
}

pub(super) fn root(charts: &mut [usize], mut i: usize) -> usize {
    while charts[i] != i {
        charts[i] = charts[charts[i]];
        i = charts[i];
    }
    i
}

#[derive(Clone, Copy)]
pub(super) struct Frame {
    pub(super) row: usize,
    pub(super) world: Affine3A,
    pub(super) moving: bool,
    pub(super) visible: bool,
    pub(super) layers: RenderLayers,
}

pub(super) type Frames = BTreeMap<EntityUuid, Frame>;

pub(super) fn frames(document: &SceneDocument) -> Result<Frames, BakeError> {
    let rows: BTreeMap<_, _> = document
        .entities
        .iter()
        .enumerate()
        .map(|(index, row)| (row.id, index))
        .collect();
    if rows.len() != document.entities.len() {
        return Err(invalid("duplicate entity UUID in lighting bake"));
    }
    let mut resolved = Frames::new();
    for &id in rows.keys() {
        let (mut next, mut frame, mut moving, mut visible) =
            (Some(id), Affine3A::IDENTITY, false, true);
        let (mut path, mut visited) = (Vec::new(), BTreeSet::new());
        while let Some(id) = next {
            if let Some(known) = resolved.get(&id) {
                frame = known.world;
                moving = known.moving;
                visible = known.visible;
                break;
            }
            if !visited.insert(id) {
                return Err(invalid(format!("scene hierarchy cycle at {id}")));
            }
            let index = *rows
                .get(&id)
                .ok_or_else(|| invalid(format!("unknown parent {id}")))?;
            path.push(index);
            next = document.entities[index].parent;
        }
        for index in path.into_iter().rev() {
            let row = &document.entities[index];
            frame *= row
                .typed::<Transform>()?
                .map_or(Affine3A::IDENTITY, |transform| transform.affine());
            if !frame.is_finite() {
                return Err(invalid(format!("invalid world transform on {}", row.id)));
            }
            moving |= row
                .typed::<RigidBody3d>()?
                .is_some_and(|body| body != RigidBody3d::Static)
                || row
                    .typed::<RigidBody2d>()?
                    .is_some_and(|body| body != RigidBody2d::Static)
                || row.typed::<AnimationSource>()?.is_some()
                || row.typed::<BoneSocket>()?.is_some()
                || row.typed::<MorphWeights3d>()?.is_some();
            visible = match row.typed::<Visibility>()?.unwrap_or_default() {
                Visibility::Inherited => visible,
                Visibility::Visible => true,
                Visibility::Hidden => false,
            };
            resolved.insert(
                row.id,
                Frame {
                    row: index,
                    world: frame,
                    moving,
                    visible,
                    layers: row.typed()?.unwrap_or_default(),
                },
            );
        }
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use nara_asset::model::MToonDescriptor;

    use super::*;

    #[test]
    fn mtoon_materials_accept_lightmaps_and_use_unit_diffuse_scale() {
        let mtoon = Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            metallic: 0.9,
            transmission_factor: 0.6,
            mtoon: Some(Box::new(MToonDescriptor::default())),
            ..Default::default()
        };
        assert!(accepts_lightmap_receiver(&mtoon));
        assert_eq!(material_diffuse_scale(&mtoon), 1.0);

        let pbr = Material3dDescriptor {
            shading_model: ShadingModel3d::Pbr,
            metallic: 0.9,
            transmission_factor: 0.6,
            ..Default::default()
        };
        assert!(accepts_lightmap_receiver(&pbr));
        assert!((material_diffuse_scale(&pbr) - 0.04).abs() < 1e-6);

        let unlit = Material3dDescriptor {
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        };
        assert!(!accepts_lightmap_receiver(&unlit));
    }
}

#[test]
fn repeated_placements_rejected_before_expansion() {
    let mesh = Arc::new(
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            [0, 1, 2].repeat(4096),
            Default::default(),
        )
        .unwrap(),
    );
    let material = Arc::new(Material3dDescriptor::default());
    let placement = || MeshPlacement {
        frame: Frame {
            row: 0,
            world: Affine3A::IDENTITY,
            moving: false,
            visible: true,
            layers: RenderLayers::DEFAULT,
        },
        id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
        binding: None,
        casts_shadows: true,
        receives_shadows: true,
        color: Vec4::ONE,
    };
    let mut plan = BakePlan::default();
    plan.stage(&mesh, &material, placement(), true, &|| false)
        .unwrap();
    assert!(plan.placements.is_empty());
    let result =
        (0..4096).try_for_each(|_| plan.stage(&mesh, &material, placement(), false, &|| false));
    assert!(result.is_err());
    assert!(plan.placements.len() > 1);
    assert!(plan.bytes <= WORKING_LIMIT);
    assert!(plan.charge(usize::MAX, 2).is_err());
}
#[test]
fn finite_large_triangle_retains_unit_normal() {
    let (_, normal) = geometry([Vec3::ZERO, Vec3::X * 1e30, Vec3::Y * 1e30]).unwrap();
    assert_eq!(normal, Vec3::Z);
    assert!(uv_area([Vec2::ZERO, Vec2::splat(0.5), Vec2::ONE]).is_none());
}

#[test]
fn degenerate_receivers_do_not_consume_pages_and_planning_stops_early() {
    let mut plan = BakePlan::default();
    let material = Arc::new(Material3dDescriptor::default());
    let good = Arc::new(
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            Default::default(),
        )
        .unwrap(),
    );
    let bad = Arc::new(
        MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::X * 2.],
            vec![0, 1, 2],
            Default::default(),
        )
        .unwrap(),
    );
    for row in 0..8 {
        let placement = MeshPlacement {
            frame: Frame {
                row,
                world: Affine3A::IDENTITY,
                moving: false,
                visible: true,
                layers: RenderLayers::DEFAULT,
            },
            id: format!("00000000-0000-4000-8000-{row:012}")
                .parse()
                .unwrap(),
            binding: Some(Default::default()),
            casts_shadows: true,
            receives_shadows: true,
            color: Vec4::ONE,
        };
        plan.stage(
            if row == 0 { &good } else { &bad },
            &material,
            placement,
            true,
            &|| false,
        )
        .unwrap();
    }
    let mut report = super::BakeLightingReport {
        schema_version: 1,
        ok: false,
        interrupted: false,
        dry_run: true,
        mode: super::BakeLightingMode::MixedShadowmask,
        directional_lightmaps: false,
        include_direct: false,
        samples: 1,
        bounces: 1,
        atlas_size: 2048,
        effective_atlas_size: 2048,
        elapsed_ms: 0,
        probe_count: 0,
        atlas_texel_coverage: 0,
        scenes: vec![],
        diagnostics: vec![],
    };
    assert_eq!(plan.admit_atlas(&report, &[], &|| false).unwrap().len(), 1);
    assert!(matches!(
        plan.admit_atlas(&report, &[], &|| true),
        Err(BakeError::Interrupted)
    ));
    let id = plan.layers.keys().next().unwrap().0;
    for i in 1..10 {
        plan.layers.insert((id, i), RenderLayers::DEFAULT);
    }
    assert!(
        plan.admit_atlas(&report, &[], &|| panic!(
            "oversized set reached light planning"
        ))
        .is_err()
    );
    report.directional_lightmaps = true;
    report.effective_atlas_size = 1024;
    let polls = std::cell::Cell::new(0);
    assert!(
        plan.admit_atlas(&report, &[], &|| {
            polls.set(polls.get() + 1);
            false
        })
        .is_err()
    );
    assert_eq!(polls.get(), 8);
}

#[cfg(all(test, feature = "baozi-importer"))]
#[test]
fn next_scene_revalidates_companion_before_decoded_mesh_hit() {
    use std::fs;
    const ALBEDO_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0xb8,
        0x1d, 0xa7, 0xfd, 0x1f, 0x00, 0x05, 0xe0, 0x02, 0x64, 0x73, 0x39, 0x52, 0xcf, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    const EDITED_ALBEDO_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f,
        0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x50,
        0x9e, 0x72, 0xef, 0x3f, 0x00, 0x05, 0x08, 0x02, 0x95, 0xdc, 0x8f, 0x90, 0xfb, 0x00, 0x00,
        0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
    ];
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Example'\nversion='0.1.0'\n",
    )
    .unwrap();
    for (i,(file,importer,bytes)) in [("panel.obj","nara.baozi",b"mtllib panel.mtl\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nusemtl Paint\nf 1/1 2/2 3/3\n".as_slice()),("panel.mtl","nara.raw",b"newmtl Paint\nKd 1 1 1\nmap_Kd color.png\n"),("color.png","nara.image",ALBEDO_PNG)].into_iter().enumerate(){
 fs::write(assets.join(file),bytes).unwrap();fs::write(assets.join(format!("{file}.meta")),format!(r#"(id:"a3f0ba10-0100-7000-8000-{i:012}",importer:"{importer}",settings:())"#)).unwrap();
 }
    let index = Inspection::open(root).unwrap();
    let mut products = Products::new(&index, root, &|| false);
    let id = "a3f0ba10-0100-7000-8000-000000000000".parse().unwrap();
    products.begin_scene();
    products
        .product(AssetProductRef::primary(id), NpakEntryKind::Model, |_| {
            Ok(())
        })
        .unwrap();
    let [mesh, image] = [NpakEntryKind::Mesh, NpakEntryKind::Image].map(|kind| {
        products.bundles[&id]
            .0
            .products()
            .find(|p| p.kind == kind)
            .unwrap()
            .reference
    });
    let original = products.mesh(mesh).unwrap();
    let pixels = products.image(image).unwrap();
    fs::write(assets.join("color.png"), EDITED_ALBEDO_PNG).unwrap();
    products.begin_scene();
    assert!(!Arc::ptr_eq(&original, &products.mesh(mesh).unwrap()));
    assert_ne!(pixels.pixels(), products.image(image).unwrap().pixels());
}
