use super::*;

/// One product table for the entire preview. A product is retired only when the
/// last path from an entity, a primitive or a material disappears.
#[derive(Clone, Default)]
pub(crate) struct Surfaces {
    pub shaders: HashMap<AssetProductRef, nara_render_3d::Shader3dAsset>,
    pub materials: HashMap<AssetProductRef, Material3dAsset>,
    pub images: HashMap<AssetProductRef, ImageAsset>,
    hashes: HashMap<AssetProductRef, [u8; 32]>,
    image_sources: HashMap<AssetId, AssetSourcePath>,
}

impl Surfaces {
    pub fn same_content(&self, other: &Self) -> bool {
        self.hashes == other.hashes && self.materials.len() == other.materials.len()
    }

    pub fn unchanged(&self, other: &Self, key: &AssetProductRef) -> bool {
        self.hashes
            .get(key)
            .is_some_and(|v| other.hashes.get(key) == Some(v))
    }
}

struct SurfaceSources<'a> {
    products: ProductCache,
    project: ProjectAssetSource<'a>,
    database: &'a ProjectAssetDatabase,
    scope: &'a AssetPathScope,
    models: &'a HashMap<AssetProductRef, Arc<PreparedModel>>,
    bundles: HashMap<AssetId, nara_asset::ImportedBundle>,
}

#[derive(Debug, thiserror::Error)]
#[error("the source no longer produces this image")]
struct RemovedImageProduct;

impl SurfaceSources<'_> {
    fn read(&self, id: AssetId, limit: usize) -> Result<Vec<u8>> {
        Ok(nara_core::vfs::read_bounded(
            &mut self.project.open_verified_asset(id)?,
            limit,
        )?)
    }

    fn meta(&self, key: AssetProductRef, importer: &str) -> Result<&nara_asset::AssetMeta> {
        let meta = self
            .database
            .record_for_stable_id(key.source_id())
            .and_then(AssetRecord::meta)
            .context("override source or sidecar is missing")?;
        ensure!(
            meta.importer() == importer,
            "expected {importer} override, found {}",
            meta.importer()
        );
        Ok(meta)
    }

    fn subproduct(&mut self, key: AssetProductRef, expected: NpakEntryKind) -> Result<&[u8]> {
        let id = key.source_id();
        use nara_asset::ResolveProduct;
        if self
            .database
            .record_for_stable_id(id)
            .and_then(AssetRecord::meta)
            .is_some_and(|m| m.importer() == nara_asset::ASEPRITE_IMPORTER)
        {
            let bundle = self
                .products
                .get(&self.project, self.database, self.scope, id)?;
            return Ok(&bundle
                .resolve_product(key, expected)
                .map_err(|_| RemovedImageProduct)?
                .bytes);
        }
        if !self.bundles.contains_key(&id) {
            let meta = self.meta(key, nara_asset::MODEL_IMPORTER)?;
            let data = self.read(id, ImportDependencyIo::MAX_FILE_BYTES)?;
            let target = nara_asset::cook::host_import_target();
            let context = ImportContext::new(meta, &target)
                .with_project_source(&self.project, self.scope.clone());
            let mut registry = ImporterRegistry::new();
            nara_import_baozi::register(&mut registry)?;
            let bundle = registry.import(&data, &context)?;
            self.bundles.insert(id, bundle);
        }
        let product = match self.bundles[&id].resolve_product(key, expected) {
            Ok(product) => product,
            Err(_) if expected == NpakEntryKind::Image => return Err(RemovedImageProduct.into()),
            Err(error) => return Err(error.into()),
        };
        Ok(&product.bytes)
    }

    fn material(&mut self, key: AssetProductRef) -> Result<Material3dAsset> {
        if let Some(model) = self.models.get(&AssetProductRef::primary(key.source_id())) {
            return model
                .materials
                .get(&key)
                .cloned()
                .context("missing material product");
        }
        if key.is_primary() {
            self.meta(key, nara_asset::MATERIAL_3D_IMPORTER)?;
            let bytes = self.read(key.source_id(), MAX_MATERIAL_BYTES as usize)?;
            let descriptor = nara_asset::parse_authoring_ron(std::str::from_utf8(&bytes)?)?;
            return Ok(Material3dAsset::new(descriptor)?);
        }
        Ok(Material3dAsset::from_cooked(
            self.subproduct(key, NpakEntryKind::Material3d)?,
        )?)
    }

    fn shader(&self, key: AssetProductRef) -> Result<(nara_render_3d::Shader3dAsset, [u8; 32])> {
        let meta = self
            .database
            .record_for_stable_id(key.source_id())
            .and_then(AssetRecord::meta)
            .context("missing shader source or sidecar")?;
        ensure!(
            matches!(
                meta.importer(),
                nara_asset::SHADER_3D_IMPORTER | nara_asset::SHADER_GRAPH_IMPORTER
            ),
            "expected a material shader or ShaderGraph"
        );
        let registry = nara_cook::preview_shader_importers(meta.importer())?;
        let bytes = self.read(key.source_id(), registry.resolve(meta)?.source_limit())?;
        let target = nara_asset::cook::host_import_target();
        let context = ImportContext::new(meta, &target)
            .with_project_source(&self.project, self.scope.clone());
        let bundle = registry.import(&bytes, &context)?;
        let product = bundle.get(key).context("missing shader product")?;
        ensure!(
            product.kind == NpakEntryKind::Shader3d,
            "expected a Shader3d product"
        );
        Ok((
            nara_render_3d::Shader3dAsset::from_cooked(&product.bytes)?,
            *blake3::hash(&product.bytes).as_bytes(),
        ))
    }

    fn image(&mut self, key: AssetProductRef) -> Result<ImageAsset> {
        if self
            .database
            .record_for_stable_id(key.source_id())
            .is_none()
        {
            anyhow::bail!("image source is missing from the index");
        }
        if let Some(model) = self.models.get(&AssetProductRef::primary(key.source_id())) {
            return model
                .images
                .get(&key)
                .cloned()
                .ok_or_else(|| RemovedImageProduct.into());
        }
        if key.is_primary() {
            let meta = self.meta(key, nara_asset::IMAGE_IMPORTER)?;
            let record = self
                .database
                .record_for_stable_id(key.source_id())
                .context("image source is missing")?;
            let bytes = self.read(key.source_id(), image_byte_limit(record.path().as_str()))?;
            return Ok(decode_primary_image_bytes(
                record.path().as_str(),
                &bytes,
                meta,
            )?);
        }
        Ok(ImageAsset::from_cooked(
            self.subproduct(key, NpakEntryKind::Image)?,
        )?)
    }
}

impl PreviewAssets {
    pub(in crate::assets) fn resolve_surfaces(
        &mut self,
        directory: &DirAssetSource,
        database: &ProjectAssetDatabase,
        scope: &AssetPathScope,
        previous: Option<&Self>,
        overrides: Vec<AssetProductRef>,
        images_and_products: (Vec<AssetProductRef>, ProductCache),
    ) {
        let (image_products, products) = images_and_products;
        let mut sources = SurfaceSources {
            products,
            project: ProjectAssetSource::new(directory, database),
            database,
            scope,
            models: &self.models,
            bundles: HashMap::new(),
        };
        let materials = self
            .models
            .values()
            .flat_map(|model| model.model.dependencies())
            .filter_map(|(key, kind)| (kind == NpakEntryKind::Material3d).then_some(key))
            .chain(overrides)
            .collect::<std::collections::BTreeSet<_>>();
        let mut images = image_products
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        let mut shaders = std::collections::BTreeSet::new();
        for key in materials {
            let result = sources.material(key).and_then(|value| {
                let hash = *blake3::hash(&value.encode_cooked()?).as_bytes();
                Ok((value, hash))
            });
            let (value, hash) = match result {
                Ok(pair) => pair,
                Err(source) => {
                    self.errors.insert(
                        key,
                        Arc::new(PreviewError::Model {
                            model: key,
                            source: source.context("material override"),
                        }),
                    );
                    let Some(old) = previous
                        .map(|old| &old.surfaces)
                        .filter(|s| s.materials.contains_key(&key))
                    else {
                        continue;
                    };
                    (old.materials[&key].clone(), old.hashes[&key])
                }
            };
            shaders.extend(value.custom_shader());
            images.extend(value.image_dependencies());
            self.surfaces.hashes.insert(key, hash);
            self.surfaces.materials.insert(key, value);
        }
        for key in shaders {
            let (shader, hash) = match sources.shader(key) {
                Ok(pair) => pair,
                Err(source) => {
                    self.errors.insert(
                        key,
                        Arc::new(PreviewError::Model {
                            model: key,
                            source: source.context("custom material shader"),
                        }),
                    );
                    // Keep a working shader through a failed edit, but withdraw deleted products.
                    let Some(old) = previous.map(|old| &old.surfaces).filter(|s| {
                        s.shaders.contains_key(&key)
                            && database.record_for_stable_id(key.source_id()).is_some()
                    }) else {
                        continue;
                    };
                    (old.shaders[&key].clone(), old.hashes[&key])
                }
            };
            self.surfaces.hashes.insert(key, hash);
            self.surfaces.shaders.insert(key, shader);
        }
        for key in images {
            let id = key.source_id();
            let path = database
                .record_for_stable_id(id)
                .map(AssetRecord::path)
                .or_else(|| previous.and_then(|old| old.surfaces.image_sources.get(&id)));
            let existing = self
                .images
                .get(&id)
                .filter(|_| key.is_primary() && !self.errors.contains_key(&key));
            let image = match existing.cloned().map_or_else(|| sources.image(key), Ok) {
                Ok(image) => image,
                Err(source) => {
                    // A partial sidecar or import can temporarily lose its index entry. Check
                    // the last known source path before withdrawing the published image.
                    let removed = source.is::<RemovedImageProduct>()
                        || path.is_some_and(|path| {
                            let replaced = database.record_for_path(path).is_some_and(|record| {
                                record.meta().is_some() && record.stable_id() != id
                            });
                            replaced
                                || VfsPath::new(path.as_str()).is_ok_and(|path| {
                                    directory
                                        .open(&path)
                                        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
                                })
                        });
                    self.errors.insert(
                        key,
                        Arc::new(PreviewError::Model {
                            model: key,
                            source: source.context("texture override"),
                        }),
                    );
                    if removed {
                        continue;
                    }
                    let Some(old) = previous.and_then(|old| old.surfaces.images.get(&key)) else {
                        continue;
                    };
                    old.clone()
                }
            };
            if let Some(path) = path {
                self.surfaces.image_sources.insert(id, path.clone());
            }
            self.surfaces
                .hashes
                .insert(key, image.content_hash().as_bytes());
            self.surfaces.images.insert(key, image);
        }
    }
}
