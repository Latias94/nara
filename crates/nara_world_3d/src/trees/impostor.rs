use super::*;
use nara_render_data_3d::impostor::{
    ImpostorBakeError, ImpostorSubMesh, OctahedralImpostorAtlas, OctahedralImpostorBakeConfig,
    bake_octahedral_impostor,
};

impl GeneratedTreeLods {
    /// Bake the middle meshes together so the last canopy level replaces the whole tree.
    pub fn bake_impostor(
        &self,
        config: OctahedralImpostorBakeConfig,
    ) -> Result<OctahedralImpostorAtlas, ImpostorBakeError> {
        let mut bark = ImpostorSubMesh::new(&self.bark[1]);
        bark.base_color_map = Some(&self.bark_albedo);
        bark.normal_map = self.bark[1]
            .attributes()
            .tangents
            .as_ref()
            .map(|_| self.bark_normal.as_ref());
        bark.roughness = self.bark_material.descriptor().roughness;
        let mut canopy = ImpostorSubMesh::new(&self.canopy[1]);
        canopy.base_color_map = Some(&self.canopy_albedo);
        canopy.alpha_mode = self.canopy_material.descriptor().alpha_mode;
        canopy.roughness = self.canopy_material.descriptor().roughness;
        bake_octahedral_impostor(config, &[bark, canopy])
    }
}

#[cfg(feature = "render")]
pub(super) mod runtime {
    use super::*;
    use nara_asset::model::{CustomShaderBinding3d, CustomShaderTexture3d};
    use nara_pbr_shader::{OctahedralImpostorParameters, builtin_octahedral_impostor_material};
    use nara_render_3d::{MultiMeshDistanceLink, MultiMeshLodBounds};
    use nara_render_data_3d::{OctahedralImpostorFrameMode, build_impostor_billboard_mesh};

    fn seasonal_material(
        source: AssetId,
        shader: AssetProductRef,
        parameters: OctahedralImpostorParameters,
        curve: PhenologyCurve,
    ) -> Result<(AssetProductRef, Material3dAsset), TreeSpawnError> {
        let product =
            |name: &str| AssetProductRef::named(source, name).expect("named tree product");
        let seasons = curve.seasons;
        let leaves = seasons.map(|s| s.leaf_tint.extend(s.leaf_density));
        let blossoms = seasons.map(|s| s.blossom_tint.extend(s.blossom_density));
        let snow = Vec4::from_array(seasons.map(|s| s.snow_cap_weight));
        // A single atlas may be shared by trees with different climate curves.
        let curve = leaves
            .into_iter()
            .chain(blossoms)
            .chain([snow])
            .flat_map(|v| v.to_array())
            .map(tree_product_bits)
            .collect::<Vec<_>>();
        let material_key = product(&format!("material/{curve:x?}"));
        let binding = CustomShaderBinding3d {
            shader,
            parameters: parameters.parameters_with_foliage(leaves, blossoms, snow),
            textures: ["albedo", "normal-depth"]
                .into_iter()
                .enumerate()
                .map(|(slot, name)| CustomShaderTexture3d {
                    slot: slot as u32,
                    texture: nara_asset::TextureRef::Image(product(name).into()),
                    sampler: SamplerDescriptor::LINEAR_CLAMP,
                })
                .collect(),
            interface_digest: None,
        };
        let material = Material3dAsset::new(Material3dDescriptor {
            alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
            double_sided: true,
            custom_shader: Some(Box::new(binding)),
            ..Default::default()
        })
        .map_err(TreeGenerationError::from)?;
        Ok((material_key, material))
    }

    pub(in crate::trees) fn set_phenology(
        world: &mut World,
        entity: Entity,
        curve: PhenologyCurve,
    ) -> Result<(), TreeSpawnError> {
        use nara_render_3d::MultiMeshImpostorRevision;
        let Some(revision) = world.get::<MultiMeshImpostorRevision>(entity) else {
            return Ok(());
        };
        let invalid = TreeSpawnError::MissingDrawMaterial;
        let source = world
            .get::<MultiMesh3d>(entity)
            .and_then(|batch| batch.lods.get(2))
            .and_then(|lod| lod.mesh.product_ref())
            .ok_or_else(|| invalid(entity))?
            .source_id();
        let binding = revision
            .material
            .descriptor()
            .custom_shader
            .as_deref()
            .ok_or_else(|| invalid(entity))?;
        let layout =
            OctahedralImpostorParameters::from_binding(binding).ok_or_else(|| invalid(entity))?;
        let (key, material) = seasonal_material(source, binding.shader, layout, curve)?;
        let updated = MultiMeshImpostorRevision {
            material: Arc::new(material.clone()),
            ..revision.clone()
        };
        // Publish first. No component is changed if staging or validation fails.
        let mut products = TreeProductBatch::new(world)?;
        products.stage_missing(world, key, || material)?;
        products.commit(world)?;
        let mut draw = world.entity_mut(entity);
        draw.get_mut::<MultiMesh3d>().expect("validated grove").lods[2].material = Some(key.into());
        draw.insert(updated);
        Ok(())
    }

    impl PreparedTreeAssets<'_> {
        /// Bake once per prepared tree and reuse the same products across groves.
        pub fn spawn_grove_with_impostor(
            &self,
            world: &mut World,
            instances: MultiMesh3dInstances,
            distances: [f32; 3],
        ) -> Result<ProceduralTreeInstance3d, TreeSpawnError> {
            self.validate_impostor_grove(world, distances)?;
            if self.impostor.get().is_none() {
                let atlas = self.lods.bake_impostor(Default::default())?;
                self.impostor.get_or_init(|| atlas);
            }
            self.spawn_grove_with_atlas(
                world,
                instances,
                distances,
                self.impostor.get().expect("initialized tree atlas"),
            )
        }
        fn validate_impostor_grove(
            &self,
            world: &World,
            [a, b, c]: [f32; 3],
        ) -> Result<(), TreeSpawnError> {
            if world.id() != self.world {
                return Err(TreeSpawnError::WrongWorld);
            }
            if !(a > 0. && b > a && c > b && c.is_finite()) {
                return Err(TreeSpawnError::InvalidGroveLodDistances);
            }
            Ok(())
        }
        /// Use an explicitly baked atlas, including custom grids and full-sphere bakes.
        pub fn spawn_grove_with_atlas(
            &self,
            world: &mut World,
            instances: MultiMesh3dInstances,
            distances: [f32; 3],
            atlas: &OctahedralImpostorAtlas,
        ) -> Result<ProceduralTreeInstance3d, TreeSpawnError> {
            self.validate_impostor_grove(world, distances)?;
            let [middle, far, terminal] = distances;
            let quad = build_impostor_billboard_mesh(&atlas.manifest)?;
            let mesh = quad
                .0
                .inline_asset()
                .ok_or(ImpostorBakeError::InvalidSource)?;
            let config = atlas.manifest.config;
            let side = config.cell_size * config.grid_size;
            let width = atlas.base_color_alpha.extent().width;
            if width != side && width != 2 * side {
                return Err(ImpostorBakeError::InvalidTexture.into());
            }
            for (image, space, height) in [
                (
                    &atlas.base_color_alpha,
                    nara_asset::image::ImageColorSpace::Srgb,
                    side,
                ),
                (
                    &atlas.normal_depth_roughness,
                    nara_asset::image::ImageColorSpace::Linear,
                    2 * side,
                ),
            ] {
                if image.extent() != nara_asset::image::ImageExtent::new(width, height)
                    || image.mip_level_count() != config.mip_count()
                    || image.color_space() != space
                    || image.format() != ImageFormat::Rgba8
                {
                    return Err(ImpostorBakeError::InvalidTexture.into());
                }
            }
            let bounds = self
                .lods
                .bark
                .iter()
                .chain(&self.lods.canopy)
                .fold(mesh.bounds(), |all, m| all.union(m.bounds()));
            let source = tree_product_source(&format!("impostor/v3/{:x?}", atlas.content_digest()));
            let product =
                |name: &str| AssetProductRef::named(source, name).expect("named tree product");
            let shader = AssetProductRef::primary(tree_product_source("shader/octahedral/v3"));
            let parameters = OctahedralImpostorParameters {
                grid_size: config.grid_size,
                cell_size: config.cell_size,
                gutter_px: config.gutter_px,
                full_sphere: config.mode == OctahedralImpostorFrameMode::FullOctahedron,
            };
            let (material_key, material) =
                seasonal_material(source, shader, parameters, *self.lods.phenology())?;
            let compiled = builtin_octahedral_impostor_material()?;
            let revision = nara_render_3d::MultiMeshImpostorRevision {
                mesh: Arc::clone(mesh),
                material: Arc::new(material.clone()),
                shader_digest: compiled.compiled().digest(),
                images: [
                    atlas.base_color_alpha.content_hash(),
                    atlas.normal_depth_roughness.content_hash(),
                ],
            };
            let mut products = TreeProductBatch::new(world)?;
            products.stage_missing(world, shader, || compiled)?;
            products.stage_missing(world, product("albedo"), || atlas.base_color_alpha.clone())?;
            products.stage_missing(world, product("normal-depth"), || {
                atlas.normal_depth_roughness.clone()
            })?;
            products.stage_missing(world, product("mesh"), || mesh.as_ref().clone())?;
            products.stage_missing(world, material_key, || material)?;
            products.commit(world)?;
            let grove = self.spawn_grove(world, instances, [middle, far])?;
            world.entity_mut(grove.canopy).insert(revision);
            for entity in [grove.bark, grove.canopy] {
                world.entity_mut(entity).insert(MultiMeshLodBounds(bounds));
                let mut batch = world
                    .get_mut::<MultiMesh3d>(entity)
                    .ok_or(TreeSpawnError::MissingDrawEntity(entity))?;
                // The regular proxies represent each part separately. The billboard replaces both.
                batch.shadow_proxy = None;
                batch.lod_transition_width = batch.lod_transition_width.min(terminal - far);
                if entity == grove.bark {
                    batch.max_distance = Some(terminal);
                } else {
                    batch.lods.push(MultiMeshLod3d {
                        mesh: product("mesh").into(),
                        material: Some(material_key.into()),
                        min_distance: terminal,
                        max_screen_fraction: None,
                    });
                }
            }
            world
                .entity_mut(grove.bark)
                .insert(MultiMeshDistanceLink(grove.canopy));
            Ok(grove)
        }
    }
}
