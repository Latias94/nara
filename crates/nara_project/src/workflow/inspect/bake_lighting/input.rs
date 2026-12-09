use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use nara_asset::{
    AssetProductRef, NpakEntryKind,
    cooked::NpakArchive,
    model::{
        Material3dAsset, Material3dDescriptor, MeshAsset, MeshTopology, ModelAsset, ModelLightKind,
    },
};
#[cfg(feature = "baozi-importer")]
use nara_asset::{ImportedBundle, MODEL_IMPORTER};
#[cfg(feature = "baozi-importer")]
use nara_core::AssetId;
use nara_core::{Affine3A, Color, EntityUuid, Vec2, Vec3};
use nara_render_data::{IrradianceProbe3d, Lightmap3dSource, LightmapUvSet, ProceduralSky};
use nara_scene::{
    authoring::SceneDocument,
    components::{
        AmbientLight, DirectionalLight, Mesh3dSource, ModelScene3dSource, PointLight,
        RigidBody3dSource, SpotLight, StandardMaterialSource,
    },
    spatial::Transform3d,
};

use super::{
    BakeError, Inspection,
    atlas::UvTriangle,
    invalid,
    trace::{Environment, Light, Triangle},
};

pub(super) struct Products<'a> {
    pub(super) index: &'a Inspection,
    archive_path: PathBuf,
    archive: Option<NpakArchive>,
    #[cfg(feature = "baozi-importer")]
    bundles: BTreeMap<AssetId, ImportedBundle>,
    meshes: BTreeMap<AssetProductRef, Arc<MeshAsset>>,
    materials: BTreeMap<AssetProductRef, Arc<Material3dAsset>>,
}

impl<'a> Products<'a> {
    pub(super) fn new(index: &'a Inspection, project: &Path) -> Self {
        Self {
            index,
            archive_path: project.join(".nara/game.npak"),
            archive: None,
            #[cfg(feature = "baozi-importer")]
            bundles: BTreeMap::new(),
            meshes: BTreeMap::new(),
            materials: BTreeMap::new(),
        }
    }

    fn product<T>(
        &mut self,
        reference: AssetProductRef,
        kind: NpakEntryKind,
        decode: impl FnOnce(&[u8]) -> Result<T, BakeError>,
    ) -> Result<T, BakeError> {
        #[cfg(feature = "baozi-importer")]
        {
            let id = reference.source_id();
            if let Some(asset) = self
                .index
                .record_for_id(id)
                .and_then(|row| self.index.indexed_asset(row))
                .filter(|asset| asset.meta.importer() == MODEL_IMPORTER)
            {
                let bundle = match self.bundles.entry(id) {
                    std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::btree_map::Entry::Vacant(entry) => entry.insert(
                        super::super::model::import(
                            &self.index.source(),
                            &self.index.asset_root,
                            asset,
                            |_| {},
                        )?
                        .bundle,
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
                return decode(&product.bytes);
            }
        }
        if self.archive.is_none() {
            if !self.archive_path.try_exists().map_err(invalid)? {
                return Err(invalid(format!(
                    "{kind} product {reference} requires a cooked .nara/game.npak or source import with baozi-importer"
                )));
            }
            self.archive = Some(NpakArchive::open(&self.archive_path).map_err(invalid)?);
        }
        let bytes = self
            .archive
            .as_ref()
            .ok_or_else(|| invalid("missing cooked archive"))?
            .read_product_kind(reference, kind)
            .map_err(invalid)?;
        decode(&bytes)
    }

    fn mesh(&mut self, reference: AssetProductRef) -> Result<Arc<MeshAsset>, BakeError> {
        if let Some(mesh) = self.meshes.get(&reference) {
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
}

pub(super) type Page = (EntityUuid, u32);

#[derive(Default)]
pub(super) struct LightingInput {
    pub(super) triangles: Vec<Triangle>,
    pub(super) lights: Vec<Light>,
    pub(super) environment: Environment,
    pub(super) pages: BTreeMap<Page, Vec<UvTriangle>>,
    pub(super) bindings: BTreeMap<Page, Vec<(usize, Lightmap3dSource)>>,
    pub(super) probes: Vec<(usize, Vec3, IrradianceProbe3d)>,
}

impl LightingInput {
    pub(super) fn gather(
        document: &SceneDocument,
        products: &mut Products<'_>,
        stop: &impl Fn() -> bool,
    ) -> Result<Self, BakeError> {
        let frames = frames(document)?;
        let mut input = Self::default();
        let material_default = Material3dDescriptor::default();
        let mut sky = None;
        for (&id, &(index, frame, moving)) in &frames {
            if stop() {
                return Err(BakeError::Interrupted);
            }
            let row = &document.entities[index];
            let position = frame.translation.into();
            let forward = frame.transform_vector3(-Vec3::Z).normalize_or_zero();
            if let Some(probe) = row.typed::<IrradianceProbe3d>()? {
                input.probes.push((index, position, probe));
            }
            if let Some(ambient) = row.typed::<AmbientLight>()? {
                input.environment.ambient += rgb(ambient.color) * ambient.intensity;
            }
            sky = sky.or(row.typed::<ProceduralSky>()?);
            if let Some(light) = row.typed::<DirectionalLight>()? {
                input.lights.push(Light::directional(
                    forward,
                    rgb(light.color) * light.intensity,
                ));
            }
            if let Some(light) = row.typed::<PointLight>()? {
                input.lights.push(Light::local(
                    position,
                    light.range,
                    rgb(light.color) * light.intensity,
                    None,
                ));
            }
            if let Some(light) = row.typed::<SpotLight>()? {
                input.lights.push(Light::local(
                    position,
                    light.range,
                    rgb(light.color) * light.intensity,
                    Some((forward, light.inner_angle, light.outer_angle)),
                ));
            }
            if moving {
                continue;
            }
            let source = row.typed::<Lightmap3dSource>()?;
            let binding = (index, id, source);
            if let Some(mesh) = row.typed::<Mesh3dSource>()? {
                let mesh = products.mesh(mesh.mesh)?;
                let material = row
                    .typed::<StandardMaterialSource>()?
                    .map(|source| products.material(source.material))
                    .transpose()?;
                let material = material
                    .as_deref()
                    .map_or(&material_default, Material3dAsset::descriptor);
                input.mesh(&mesh, material, frame, binding)?;
            }
            if let Some(source) = row.typed::<ModelScene3dSource>()? {
                let model = products.product(source.model, NpakEntryKind::Model, |bytes| {
                    ModelAsset::from_cooked(bytes).map_err(invalid)
                })?;
                let mut frames = vec![None; model.nodes().len()];
                for (i, node) in model.nodes().iter().enumerate() {
                    let frame = model_frame(&model, &mut frames, i, frame);
                    if let Some(light) = &node.light {
                        let forward = frame
                            .transform_vector3(light.local_axes.forward)
                            .normalize_or_zero();
                        let position = frame.translation.into();
                        let rgb = light.color * light.intensity;
                        let light = match light.kind {
                            ModelLightKind::Directional => Light::directional(forward, rgb),
                            ModelLightKind::Point { range } => {
                                Light::local(position, range.unwrap_or(f32::INFINITY), rgb, None)
                            }
                            ModelLightKind::Spot {
                                range,
                                inner_angle,
                                outer_angle,
                            } => Light::local(
                                position,
                                range.unwrap_or(f32::INFINITY),
                                rgb,
                                Some((forward, inner_angle, outer_angle)),
                            ),
                        };
                        input.lights.push(light);
                    }
                    if node.skin.is_some() {
                        continue;
                    }
                    for primitive in &node.primitives {
                        let mesh = products.mesh(primitive.mesh)?;
                        let material = source
                            .material
                            .or(primitive.material)
                            .map(|reference| products.material(reference))
                            .transpose()?;
                        let material = material
                            .as_deref()
                            .map_or(&material_default, Material3dAsset::descriptor);
                        input.mesh(&mesh, material, frame, binding)?;
                    }
                }
            }
        }
        if let Some(sky) = sky {
            input.environment.sky = [rgb(sky.ground), rgb(sky.horizon), rgb(sky.zenith)];
        }
        Ok(input)
    }

    fn mesh(
        &mut self,
        mesh: &MeshAsset,
        material: &Material3dDescriptor,
        frame: Affine3A,
        (row, id, source): (usize, EntityUuid, Option<Lightmap3dSource>),
    ) -> Result<(), BakeError> {
        let attrs = mesh.attributes();
        if mesh.topology() != MeshTopology::TriangleList
            || attrs.skin.is_some()
            || !mesh.morph_targets().is_empty()
        {
            return Ok(());
        }
        let binding = source.or_else(|| {
            attrs
                .tex_coords_1
                .as_ref()
                .map(|_| Lightmap3dSource::default())
        });
        let uvs = binding
            .map(|source| {
                match source.uv_set {
                    LightmapUvSet::Uv0 => &attrs.tex_coords_0,
                    LightmapUvSet::Uv1 => &attrs.tex_coords_1,
                }
                .as_deref()
                .ok_or_else(|| {
                    invalid(format!(
                        "lightmap receiver {id} has no {:?} UVs",
                        source.uv_set
                    ))
                })
            })
            .transpose()?;
        let normal_matrix = frame.matrix3.inverse().transpose();
        let mirror = frame.matrix3.determinant() < 0.0;
        let diffuse = rgb(material.base_color).clamp(Vec3::ZERO, Vec3::ONE)
            * ((1.0 - material.metallic) * (1.0 - material.transmission_factor));
        let mut projected = Vec::new();
        let mut edges = HashMap::<[u32; 2], usize>::new();
        let mut charts = Vec::new();
        let mut indices = mesh.indices().iter();
        while let (Some(a), Some(b), Some(c)) = (indices.next(), indices.next(), indices.next()) {
            let vertices = if mirror { [a, c, b] } else { [a, b, c] };
            let positions = vertices.map(|i| frame.transform_point3(mesh.positions()[i as usize]));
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
            let albedo = vertices.map(|i| {
                if material.use_vertex_colors {
                    diffuse
                        * attrs.colors.as_ref().map_or(Vec3::ONE, |values| {
                            values[i as usize].truncate().clamp(Vec3::ZERO, Vec3::ONE)
                        })
                } else {
                    diffuse
                }
            });
            let triangle = self.triangles.len();
            self.triangles.push(Triangle {
                positions,
                normals,
                normal,
                albedo,
                emissive: material.emissive,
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
                let face = projected.len();
                charts.push(face);
                for mut edge in [
                    [vertices[0], vertices[1]],
                    [vertices[1], vertices[2]],
                    [vertices[2], vertices[0]],
                ] {
                    edge.sort_unstable();
                    if let Some(&other) = edges.get(&edge) {
                        let (a, b) = (root(&mut charts, face), root(&mut charts, other));
                        charts[a.max(b)] = a.min(b);
                    } else {
                        edges.insert(edge, face);
                    }
                }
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
            if entries.last().is_none_or(|(bound, _)| *bound != row) {
                entries.push((row, binding));
            }
        }
        Ok(())
    }
}

fn root(charts: &mut [usize], mut i: usize) -> usize {
    while charts[i] != i {
        charts[i] = charts[charts[i]];
        i = charts[i];
    }
    i
}

type Frames = BTreeMap<EntityUuid, (usize, Affine3A, bool)>;

fn frames(document: &SceneDocument) -> Result<Frames, BakeError> {
    let rows: BTreeMap<_, _> = document
        .entities
        .iter()
        .enumerate()
        .map(|(index, row)| (row.id, index))
        .collect();
    let mut resolved = BTreeMap::new();
    for &id in rows.keys() {
        let (mut next, mut frame, mut moving) = (Some(id), Affine3A::IDENTITY, false);
        let (mut path, mut visited) = (Vec::new(), BTreeSet::new());
        while let Some(id) = next {
            if let Some(&(_, known, dynamic)) = resolved.get(&id) {
                frame = known;
                moving = dynamic;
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
                .typed::<Transform3d>()?
                .map_or(Affine3A::IDENTITY, |transform| transform.affine());
            if !frame.is_finite() {
                return Err(invalid(format!("invalid world transform on {}", row.id)));
            }
            moving |= row
                .typed::<RigidBody3dSource>()?
                .is_some_and(|body| body.mode != "static");
            resolved.insert(row.id, (index, frame, moving));
        }
    }
    Ok(resolved)
}

fn model_frame(
    model: &ModelAsset,
    frames: &mut [Option<Affine3A>],
    index: usize,
    root: Affine3A,
) -> Affine3A {
    let (mut next, mut frame) = (Some(index), root);
    let mut path = Vec::new();
    while let Some(i) = next {
        if let Some(known) = frames[i] {
            frame = known;
            break;
        }
        path.push(i);
        next = model.nodes()[i].parent.map(|parent| parent as usize);
    }
    for i in path.into_iter().rev() {
        frame *= model.nodes()[i].local_transform;
        frames[i] = Some(frame);
    }
    frame
}

fn rgb(color: Color) -> Vec3 {
    Vec3::new(color.r, color.g, color.b)
}
