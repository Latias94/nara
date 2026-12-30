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

pub(super) struct Products<'a> {
    pub(super) index: &'a Inspection,
    project: PathBuf,
    asset_root: PathBuf,
    stop: &'a dyn Fn() -> bool,
    archive: Option<BakeArchive>,
    #[cfg(feature = "baozi-importer")]
    bundles: BTreeMap<AssetId, (ImportedBundle, BakeDependencies)>,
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
                    std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                        nara_cook::delivery::import_bake_model(self.index, asset)
                            .map_err(BakeError::Archive)?,
                    ),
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
        decode(&bytes)
    }

    pub(super) fn mesh(&mut self, reference: AssetProductRef) -> Result<Arc<MeshAsset>, BakeError> {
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
        self.images.insert(reference, Arc::clone(&image));
        Ok(image)
    }

    /// Loads an environment panorama for CPU lighting bake, preserving linear `Rgba16Float`
    /// radiance directly while expanding block-compressed LDR formats to `Rgba8`.
    pub(super) fn environment_image(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ImageAsset>, BakeError> {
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
        self.environment_images
            .insert(reference, Arc::clone(&image));
        Ok(image)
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

impl LightingInput {
    pub(super) fn gather(
        document: &SceneDocument,
        frames: &Frames,
        products: &mut Products<'_>,
        stop: &impl Fn() -> bool,
    ) -> Result<Self, BakeError> {
        let mut input = Self::default();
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
                let material = material
                    .as_deref()
                    .map_or(&material_default, Material3dAsset::descriptor);
                let binding = if accepts_lightmap_receiver(material)
                    && row.typed::<LodGroup3d>()?.is_none()
                {
                    row.typed::<Lightmap3dSource>()?
                } else {
                    None
                };
                input.mesh(
                    &mesh,
                    material,
                    MeshPlacement {
                        frame: *frame,
                        id: row.id,
                        binding,
                        casts_shadows,
                        receives_shadows,
                        color: Vec4::ONE,
                    },
                    products,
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
                let material = material
                    .as_deref()
                    .map_or(&material_default, Material3dAsset::descriptor);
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
                    input.mesh(
                        &mesh,
                        material,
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
                        products,
                    )?;
                }
            }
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
        for [a, b, c] in mesh.draw_triangles() {
            let vertices = if mirror { [a, c, b] } else { [a, b, c] };
            let positions =
                vertices.map(|i| frame.world.transform_point3(mesh.positions()[i as usize]));
            if !positions.iter().all(|point| point.is_finite()) {
                return Err(invalid(format!("invalid world position on {id}")));
            }
            let normal = (positions[1] - positions[0])
                .cross(positions[2] - positions[0])
                .normalize_or_zero();
            if normal == Vec3::ZERO {
                continue;
            }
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
            let triangle = self.triangles.len();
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
                connect_chart(&mut charts, &mut edges, vertices);
                projected.push(UvTriangle {
                    triangle,
                    uv: uv.map(|uv| uv * binding.uv_rect.scale + binding.uv_rect.offset),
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
