use crate::{
    BakeError,
    atlas::UvTriangle,
    environment::Views,
    invalid,
    light::{Light, scaled_radiance},
    texture::rgb,
    trace::{TextureSample, Triangle},
};
use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshTopology, ShadingModel3d,
    TextureBinding3d,
};
use nara_core::{EntityUuid, Vec2, Vec3, Vec4};
use nara_reflect::Schema;
use nara_render_data::RenderLayers;
use nara_render_data_3d::{
    AmbientCubeGrid3d, AreaLight3d, IrradianceProbe3d, LightCookie3d, Lightmap3dSource,
    LightmapUvSet, LodGroup3d, MultiMesh3d, NotShadowCaster, NotShadowReceiver,
};
use nara_scene::{
    authoring::{SceneDocument, SceneEntity},
    components::{AmbientLight, DirectionalLight, Mesh3d, PointLight, SpotLight, StandardMaterial},
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

mod frames;
mod plan;
mod products;
#[cfg(test)]
mod tests;
pub(super) use frames::{Frame, Frames, frames};
use plan::BakePlan;
pub(super) use products::Products;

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
            self.ambient.push((
                frame.layers,
                scaled_radiance(rgb(light.color), light.intensity),
            ));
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
                    scaled_radiance(rgb(light.color), light.intensity),
                    frame.layers,
                    light.shadows_enabled,
                )
                .with_cookie(cookie.clone()),
                DirectionalLight::COMPONENT_ID,
            );
        }
        if let Some(light) = point
            && let Some(local) = Light::local(
                position,
                light.range,
                scaled_radiance(rgb(light.color), light.intensity),
                None,
                frame.layers,
                light.shadows_enabled,
            )
        {
            add(local.with_cookie(cookie.clone()), PointLight::COMPONENT_ID);
        }
        if let Some((light, forward)) = spot
            && let Some(local) = Light::local(
                position,
                light.range,
                scaled_radiance(rgb(light.color), light.intensity),
                Some((forward, light.inner_angle, light.outer_angle)),
                frame.layers,
                light.shadows_enabled,
            )
        {
            add(local.with_cookie(cookie), SpotLight::COMPONENT_ID);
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
