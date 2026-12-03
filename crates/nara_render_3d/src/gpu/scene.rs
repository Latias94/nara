use std::{
    cell::OnceCell,
    collections::{HashMap, HashSet},
    f32::consts::FRAC_PI_4,
    ops::Range,
    sync::Arc,
};

use bytemuck::{Pod, Zeroable};
use nara_asset::{
    image::ImageAsset,
    model::{Material3dAsset, MeshTopology, VertexSkin},
};
use nara_core::{Aabb3d, Affine3A, Color, Mat3, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, World};
use nara_render_core::{ExtractedView, RenderFramePacket, RenderViewId, ViewLoadOp, ViewMapping3d};
use nara_scene::{
    components::EnvironmentMapSource,
    spatial::{Children, Frustum, GlobalTransform3d, InheritedVisibility, MorphWeights3d},
};

use crate::{
    AmbientLight, BaseColorRenderImage, Camera3d, CameraShading3d, DirectionalLight,
    EnvironmentMap, Fog3d, GtaoSettings, Mesh3d, MeshSkin3d, ModelNode3d, ModelScene3d,
    MsaaSamples, Outline3d, PointLight, ProceduralSky, SkinnedMesh, Skybox, SpotLight,
    StandardMaterial, model_scene::ModelMorphWeights, resolve_image_product,
};

use super::{
    batch::ViewDraws,
    clusters::ClusterView,
    fog::ViewFog,
    ibl::IblSource,
    local_shadows::{LocalShadowLight, POINT_FACE_COUNT, can_project},
    material::{Alpha, MaterialImages, SurfaceData},
    mesh::MeshKey,
    morph::MorphFrame,
    reflections::{Environments, Probe},
    shadows::CASCADE_COUNT,
};

type Matrix = [[f32; 4]; 4];

// Keep in sync with pbr/bindings.wesl.
const REFLECTED_TRANSFORM: u32 = 1 << 1;
const REFLECTED_SKIN: u32 = 1 << 3;

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct DrawData {
    pub(super) world_from_local: Matrix,
    pub(super) normal_from_local: Matrix,
    pub(super) skin_offset: u32,
    pub(super) skin_count: u32,
    pub(super) surface_index: u32,
    pub(super) flags: u32,
    morph: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct LightData {
    position_range: [f32; 4],
    pub(super) direction_outer: [f32; 4],
    radiance: [f32; 3],
    kind: u32,
    inner: f32,
    // One-based atlas tile index. Point lights use six consecutive tiles.
    shadow_base: u32,
    shadow_outer_angle: f32,
    padding: u32,
}

impl LightData {
    const DIRECTIONAL: u32 = 0;
    const POINT: u32 = 1;
    const SPOT: u32 = 2;

    pub(super) fn sphere(&self) -> (Vec3, f32) {
        let sphere = Vec4::from_array(self.position_range);
        let position = sphere.truncate();
        let range = sphere.w;
        if self.kind != Self::SPOT {
            return (position, range);
        }

        // A spherical sector's smallest enclosing sphere either touches its tip and rim
        // or is centered on the rim plane. At a hemisphere the center is the light itself.
        let direction = Vec4::from_array(self.direction_outer);
        let cosine = direction.w.max(0.0);
        let angle = self.shadow_outer_angle;
        let (offset, radius) = if angle <= FRAC_PI_4 {
            let radius = range / (2.0 * cosine);
            (radius, radius)
        } else {
            (range * cosine, range * angle.sin())
        };
        let center = position + direction.truncate() * offset;
        if center.is_finite() {
            (center, radius)
        } else {
            (position, range)
        }
    }

    pub(super) fn local_shadow(&self) -> Option<LocalShadowLight> {
        (self.shadow_base != 0).then(|| {
            let [x, y, z, range] = self.position_range;
            let [dx, dy, dz, _] = self.direction_outer;
            LocalShadowLight {
                position: Vec3::new(x, y, z),
                range,
                spot: (self.kind == Self::SPOT)
                    .then(|| (Vec3::new(dx, dy, dz), self.shadow_outer_angle)),
            }
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ViewData {
    pub(super) world_to_clip: Matrix,
    pub(super) clip_to_world: Matrix,
    pub(super) eye: [f32; 4],
    pub(super) forward: [f32; 4],
    pub(super) ambient: [f32; 4],
    pub(super) sky_color: [f32; 4],
    pub(super) counts: [u32; 4],
    pub(super) shadow_matrices: [Matrix; CASCADE_COUNT],
    pub(super) shadow_splits: [f32; 4],
    pub(super) shadow_depth_axis: [f32; 4],
    pub(super) shadow_texel_sizes: [f32; 4],
    pub(super) shadow_inverse_depth_spans: [f32; 4],
    sky_zenith: [f32; 4],
    sky_ground: [f32; 4],
    fog: ViewFog,
    pub(super) cluster: ClusterView,
    // Camera reflection slot index, probe cluster word offset, camera shading mode, reserved.
    pub(super) reflection_view: [u32; 4],
}

pub(super) struct Draw {
    pub(super) mesh: MeshKey,
    pub(super) material: usize,
    pub(super) bounds: Option<Aabb3d>,
    pub(super) center: Vec3,
    pub(super) reflected: bool,
    pub(super) double_sided: bool,
    pub(super) outline: Option<bool>,
}

pub(super) struct Material {
    pub(super) images: MaterialImages,
    pub(super) alpha: Alpha,
    pub(super) custom: Option<crate::Material3d>,
}

#[derive(Default)]
pub(super) struct Scene {
    pub(super) draws: Vec<Draw>,
    pub(super) has_outlines: bool,
    pub(super) first_outline_view: usize,
    pub(super) draw_data: Vec<DrawData>,
    pub(super) joints: Vec<Matrix>,
    pub(super) materials: Vec<Material>,
    pub(super) surface_data: Vec<SurfaceData>,
    pub(super) morph: MorphFrame,
    pub(super) views: HashMap<RenderViewId, ViewSettings>,
    pub(super) view_order: Vec<RenderViewId>,
    environments: OnceCell<Environments>,
    pub(super) probes: Vec<Probe>,
    pub(super) lights: Vec<LightData>,
    pub(super) directional_count: usize,
    pub(super) ambient: Vec3,
    pub(super) shadow_light: Option<usize>,
    pub(super) local_shadow_tile_count: u32,
    skin_palette: Vec<Mat4>,
    skin_joint_ranges: HashMap<MeshKey, Range<usize>>,
}

pub(super) struct ViewSettings {
    pub(super) samples: MsaaSamples,
    pub(super) shading: CameraShading3d,
    pub(super) background: Option<Background>,
    pub(super) camera_position: Option<Vec3>,
    pub(super) gtao: Option<GtaoSettings>,
    fog: Option<Fog3d>,
}

pub(super) struct Background {
    color: Color,
    pub(super) image: Option<ImageAsset>,
    procedural: Option<ProceduralSky>,
    hdr: Option<EnvironmentMap>,
}

impl Background {
    pub(super) fn is_opaque(&self) -> bool {
        // Image skies sample RGB and supply full coverage in the sky shader.
        if self.hdr.is_some() || self.image.is_some() {
            return true;
        }
        self.procedural.map_or_else(
            || sky_color(self.color)[3] == 1.0,
            |sky| {
                [sky.horizon, sky.zenith, sky.ground]
                    .iter()
                    .all(|&color| sky_color(color)[3] == 1.0)
            },
        )
    }

    pub(super) fn ibl_source(&self) -> Option<IblSource<'_>> {
        self.hdr
            .as_ref()
            .map(IblSource::Hdr)
            .or_else(|| self.image.as_ref().map(IblSource::Ldr))
    }
}

impl Scene {
    pub(super) fn clear(&mut self) {
        self.draws.clear();
        self.has_outlines = false;
        self.skin_joint_ranges
            .retain(|mesh, _| Arc::strong_count(&mesh.0) > 1);
        self.draw_data.clear();
        self.joints.clear();
        self.materials.clear();
        self.surface_data.clear();
        self.morph.clear();
        self.views.clear();
        self.view_order.clear();
        self.environments.take();
        self.probes.clear();
        self.lights.clear();
        self.directional_count = 0;
        self.ambient = Vec3::ZERO;
        self.shadow_light = None;
        self.local_shadow_tile_count = 0;
    }

    pub(super) fn capture(
        &mut self,
        world: &World,
        frame: &RenderFramePacket,
        outlines: bool,
        feature_cameras: bool,
    ) {
        self.clear();
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            let camera = world.get::<Camera3d>(view.camera_entity);
            let samples = camera.map_or(MsaaSamples::Off, |camera| camera.msaa);
            let shading = camera.map_or(CameraShading3d::Lit, |camera| camera.shading);
            let hdr = world.get::<EnvironmentMap>(view.camera_entity).cloned();
            let sky = world.get::<Skybox>(view.camera_entity).copied();
            let environment = world.get::<EnvironmentMapSource>(view.camera_entity);
            let background = (sky.is_some() || hdr.is_some() || environment.is_some()).then(|| {
                let sky = sky.unwrap_or_default();
                let image = if hdr.is_none() {
                    environment
                        .and_then(|source| resolve_image_product(world, source.image))
                        .or_else(|| {
                            sky.image
                                .and_then(|image| resolve_image_product(world, image))
                        })
                        .cloned()
                } else {
                    None
                };
                Background {
                    color: sky.color,
                    image,
                    procedural: sky.procedural,
                    hdr,
                }
            });
            self.view_order.push(view.id);
            self.views.insert(
                view.id,
                ViewSettings {
                    samples,
                    shading,
                    background,
                    camera_position: feature_cameras
                        .then(|| {
                            world
                                .get::<GlobalTransform3d>(view.camera_entity)
                                .map(GlobalTransform3d::translation)
                        })
                        .flatten(),
                    gtao: world
                        .get::<GtaoSettings>(view.camera_entity)
                        .copied()
                        .filter(|settings| shading.uses_gtao() && settings.is_active()),
                    fog: world.get::<Fog3d>(view.camera_entity).copied(),
                },
            );
        }
        if self.views.is_empty() {
            return;
        }
        let outlined = if outlines {
            // A later scene clear replaces the entire attachment, including earlier view color.
            self.first_outline_view = frame
                .views()
                .iter()
                .rposition(|view| matches!(view.load, ViewLoadOp::Clear(_)))
                .unwrap_or(0);
            capture_outlines(world)
        } else {
            HashMap::new()
        };
        self.capture_draws(world, &outlined);
        self.capture_lights(world);
    }

    pub(super) fn capture_probes(&mut self, world: &World, draws: &ViewDraws) {
        if self.draws.is_empty() {
            return;
        }
        let frusta: Vec<_> = self
            .view_order
            .iter()
            .filter_map(|&id| {
                let view = draws.view(id).ok()?;
                if !view.needs_lighting() {
                    return None;
                }
                Frustum::from_clip_matrix(view.camera.mapping.world_to_clip_matrix())
            })
            .collect();
        if !frusta.is_empty() {
            Probe::capture(world, &frusta, &mut self.probes);
        }
    }

    pub(super) fn camera_environment(&self, id: RenderViewId) -> Option<IblSource<'_>> {
        self.views
            .get(&id)
            .and_then(|view| view.background.as_ref())
            .and_then(Background::ibl_source)
    }

    pub(super) fn environments(&self, device: &wgpu::Device) -> &Environments {
        self.environments
            .get_or_init(|| Environments::new(self, device))
    }

    fn capture_draws(&mut self, world: &World, outlined: &HashMap<Entity, bool>) {
        let Some(mut query) =
            world.try_query::<(Entity, &Mesh3d, &GlobalTransform3d, &InheritedVisibility)>()
        else {
            return;
        };
        let default = Material3dAsset::default();
        let mut material_indices = HashMap::new();
        for (entity, mesh, transform, visibility) in query.iter(world) {
            let model = transform.matrix();
            let determinant = model.determinant();
            if !visibility.get() || !determinant.is_finite() || determinant == 0.0 {
                continue;
            }
            let model_inverse = model.inverse();
            let normal = model_inverse.transpose();
            if !normal.is_finite() {
                continue;
            }
            let material = world
                .get::<StandardMaterial>(entity)
                .map_or(&default, |material| &*material.0);
            let custom = world.get::<crate::Material3d>(entity);
            let descriptor = material.descriptor();
            let render_image = world
                .get::<BaseColorRenderImage>(entity)
                .map(|image| image.0);
            let material_key = (
                std::ptr::from_ref(material),
                render_image,
                custom.map(|shader| (shader.digest(), shader.uniform_data())),
            );
            let material = *material_indices.entry(material_key).or_insert_with(|| {
                let index = self.materials.len();
                let images = MaterialImages::capture(world, descriptor, render_image);
                self.surface_data.push(images.surface_data(descriptor));
                self.materials.push(Material {
                    images,
                    alpha: descriptor.alpha_mode.into(),
                    custom: custom.cloned(),
                });
                index
            });

            let skin = mesh.0.attributes().skin.as_deref();
            let palette: &[Mat4] = if skin.is_none() {
                &[]
            } else if let Some(binding) = world.get::<MeshSkin3d>(entity) {
                binding.write_palette(world, model_inverse, &mut self.skin_palette);
                self.skin_palette.as_slice()
            } else {
                world
                    .get::<SkinnedMesh>(entity)
                    .map(SkinnedMesh::joint_matrices)
                    .unwrap_or_default()
            };
            let mesh = MeshKey(Arc::clone(&mesh.0));
            let weights = world.get::<MorphWeights3d>(entity).or_else(|| {
                let source = world.get::<ModelMorphWeights>(entity)?;
                world.get::<MorphWeights3d>(source.0)
            });
            let (morph, local_bounds) = self.morph.append(
                &mesh,
                weights.map_or(&[], |weights| weights.weights.as_slice()),
            );
            let winding = match skin {
                Some(skin) if mesh.0.topology() == MeshTopology::TriangleList => {
                    SkinWinding::from_palette(palette, || {
                        self.skin_joint_ranges
                            .entry(mesh.clone())
                            .or_insert_with(|| skin_joint_range(skin))
                            .clone()
                    })
                }
                _ => SkinWinding::Positive,
            };
            let world_reflected = determinant < 0.0;
            let skin_reflected = matches!(winding, SkinWinding::UniformReflection(_));
            let palette = match winding {
                SkinWinding::UniformReflection(joint) => std::slice::from_ref(&palette[joint]),
                _ => palette,
            };
            let skin_offset = self.joints.len() as u32;
            let skin_count = palette.len() as u32;
            self.joints
                .extend(palette.iter().map(Mat4::to_cols_array_2d));
            let bounds = local_bounds.and_then(|local_bounds| {
                if palette.is_empty() {
                    local_bounds.transformed(transform.affine())
                } else {
                    skinned_bounds(local_bounds, transform.affine(), palette)
                }
            });
            let outline = outlined.get(&entity).copied();
            self.has_outlines |= outline.is_some();
            self.draws.push(Draw {
                mesh,
                material,
                bounds,
                center: bounds.map_or_else(|| transform.translation(), Aabb3d::center),
                reflected: world_reflected ^ skin_reflected,
                double_sided: descriptor.double_sided || winding == SkinWinding::Uncertain,
                outline,
            });
            self.draw_data.push(DrawData {
                world_from_local: model.to_cols_array_2d(),
                normal_from_local: normal.to_cols_array_2d(),
                skin_offset,
                skin_count,
                surface_index: material as u32,
                flags: (u32::from(world_reflected) * REFLECTED_TRANSFORM)
                    | (u32::from(skin_reflected) * REFLECTED_SKIN),
                morph,
            });
        }
    }

    fn capture_lights(&mut self, world: &World) {
        if let Some(mut query) = world.try_query::<(&AmbientLight, Option<&InheritedVisibility>)>()
        {
            for (light, visibility) in query.iter(world) {
                if visible(visibility)
                    && let Some(radiance) = radiance(light.color, light.intensity)
                {
                    self.ambient = (self.ambient + radiance).min(Vec3::splat(f32::MAX));
                }
            }
        }
        if let Some(mut query) = world.try_query::<(
            Entity,
            &DirectionalLight,
            &GlobalTransform3d,
            Option<&InheritedVisibility>,
        )>() {
            let mut directional: Vec<_> = query.iter(world).collect();
            directional.sort_unstable_by_key(|(entity, ..)| entity.to_bits());
            for (_, light, transform, visibility) in directional {
                if visible(visibility)
                    && let Some(radiance) = radiance(light.color, light.intensity)
                    && let Some(direction) = direction(transform)
                {
                    if light.shadows_enabled {
                        self.shadow_light.get_or_insert(self.lights.len());
                    }
                    self.lights.push(LightData {
                        direction_outer: direction.extend(0.0).to_array(),
                        radiance: radiance.to_array(),
                        ..LightData::zeroed()
                    });
                }
            }
        }
        self.directional_count = self.lights.len();
        if let Some(mut query) = world.try_query::<(
            &PointLight,
            &GlobalTransform3d,
            Option<&InheritedVisibility>,
        )>() {
            for (light, transform, visibility) in query.iter(world) {
                let position = transform.translation();
                if visible(visibility)
                    && position.is_finite()
                    && valid_range(light.range)
                    && let Some(radiance) = radiance(light.color, light.intensity)
                {
                    self.lights.push(LightData {
                        position_range: position.extend(light.range).to_array(),
                        radiance: radiance.to_array(),
                        kind: LightData::POINT,
                        shadow_base: reserve_shadow_tiles(
                            &mut self.local_shadow_tile_count,
                            light.shadows_enabled && can_project(position, light.range, None),
                            POINT_FACE_COUNT,
                        ),
                        ..LightData::zeroed()
                    });
                }
            }
        }
        if let Some(mut query) =
            world.try_query::<(&SpotLight, &GlobalTransform3d, Option<&InheritedVisibility>)>()
        {
            for (light, transform, visibility) in query.iter(world) {
                let position = transform.translation();
                if visible(visibility)
                    && position.is_finite()
                    && valid_range(light.range)
                    && (0.0..=light.outer_angle).contains(&light.inner_angle)
                    && (0.0..=std::f32::consts::FRAC_PI_2).contains(&light.outer_angle)
                    && let Some(radiance) = radiance(light.color, light.intensity)
                    && let Some(direction) = direction(transform)
                {
                    self.lights.push(LightData {
                        position_range: position.extend(light.range).to_array(),
                        direction_outer: direction.extend(light.outer_angle.cos()).to_array(),
                        radiance: radiance.to_array(),
                        kind: LightData::SPOT,
                        inner: light.inner_angle.cos(),
                        shadow_base: reserve_shadow_tiles(
                            &mut self.local_shadow_tile_count,
                            light.shadows_enabled
                                && can_project(
                                    position,
                                    light.range,
                                    Some((direction, light.outer_angle)),
                                ),
                            1,
                        ),
                        shadow_outer_angle: light.outer_angle,
                        padding: 0,
                    });
                }
            }
        }
    }

    pub(super) fn view_fog(&self, id: RenderViewId, camera: Camera) -> ViewFog {
        let Some(fog) = self
            .views
            .get(&id)
            .filter(|settings| settings.shading == CameraShading3d::Lit)
            .and_then(|settings| settings.fog)
        else {
            return ViewFog::default();
        };
        let toward_sun = self
            .lights
            .first()
            .filter(|light| light.kind == LightData::DIRECTIONAL)
            .map_or(Vec3::ZERO, |light| {
                -Vec4::from_array(light.direction_outer).truncate()
            });
        ViewFog::new(fog, camera.near_center, toward_sun)
    }

    pub(super) fn view_data(&self, view: &ExtractedView, camera: Camera) -> ViewData {
        let settings = self.views.get(&view.id);
        let mut data = ViewData {
            world_to_clip: camera.mapping.world_to_clip_matrix().to_cols_array_2d(),
            clip_to_world: camera.mapping.clip_to_world_matrix().to_cols_array_2d(),
            eye: camera.eye.to_array(),
            forward: camera.forward.extend(0.0).to_array(),
            ambient: self.ambient.extend(0.0).to_array(),
            counts: [
                self.lights.len() as u32,
                0,
                0,
                self.directional_count as u32,
            ],
            fog: self.view_fog(view.id, camera),
            reflection_view: [
                0,
                0,
                settings.map_or(CameraShading3d::Lit, |view| view.shading) as u32,
                0,
            ],
            ..ViewData::zeroed()
        };
        if let Some(sky) = settings.and_then(|view| view.background.as_ref()) {
            data.sky_color = sky_color(sky.color);
            if sky.hdr.is_some() {
                data.counts[1] = 3;
            } else if sky.image.is_some() {
                data.counts[1] = 1;
            } else if let Some(procedural) = sky.procedural {
                data.counts[1] = 2;
                data.sky_color = sky_color(procedural.horizon);
                data.sky_zenith = sky_color(procedural.zenith);
                data.sky_ground = sky_color(procedural.ground);
            }
        }
        data
    }
}

fn capture_outlines(world: &World) -> HashMap<Entity, bool> {
    let mut outlined = HashMap::new();
    let Some(mut markers) = world.try_query::<(Entity, &Outline3d)>() else {
        return outlined;
    };
    let mut scopes = HashMap::new();
    for (entity, marker) in markers.iter(world) {
        outlined.insert(entity, marker.occluded);
        if world.get::<ModelScene3d>(entity).is_some() || world.get::<ModelNode3d>(entity).is_some()
        {
            scopes.insert(entity, marker.occluded);
        }
    }
    let mut pending = Vec::new();
    let mut visited = HashSet::new();
    for (&root, &occluded) in &scopes {
        if let Some(children) = world.get::<Children>(root) {
            pending.extend(children.iter().copied());
        }
        while let Some(entity) = pending.pop() {
            if !scopes.contains_key(&entity) && visited.insert(entity) {
                outlined.entry(entity).or_insert(occluded);
                if let Some(children) = world.get::<Children>(entity) {
                    pending.extend(children.iter().copied());
                }
            }
        }
    }
    outlined
}

fn reserve_shadow_tiles(count: &mut u32, enabled: bool, tiles: u32) -> u32 {
    if !enabled {
        return 0;
    }
    let base = count.saturating_add(1);
    *count = count.saturating_add(tiles);
    base
}

fn visible(visibility: Option<&InheritedVisibility>) -> bool {
    visibility.is_none_or(|visibility| visibility.get())
}

fn color_array(color: Color) -> [f32; 4] {
    [color.r, color.g, color.b, color.a]
}

fn sky_color(color: Color) -> [f32; 4] {
    let [r, g, b, a] = color_array(color).map(|value| {
        if value.is_finite() {
            value.max(0.0)
        } else {
            0.0
        }
    });
    [r, g, b, a.min(1.0)]
}

fn direction(transform: &GlobalTransform3d) -> Option<Vec3> {
    transform
        .affine()
        .transform_vector3(Vec3::NEG_Z)
        .try_normalize()
}

fn valid_range(range: f32) -> bool {
    range.is_finite() && range > 0.0
}

fn radiance(color: Color, intensity: f32) -> Option<Vec3> {
    if !intensity.is_finite() || intensity <= 0.0 {
        return None;
    }
    let radiance = Vec3::new(color.r, color.g, color.b).max(Vec3::ZERO) * intensity;
    (radiance.is_finite() && radiance.max_element() > 0.0).then_some(radiance)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkinWinding {
    Positive,
    UniformReflection(usize),
    Uncertain,
}

impl SkinWinding {
    fn from_palette(palette: &[Mat4], joint_range: impl FnOnce() -> Range<usize>) -> Self {
        let determinant = |pose: Mat4| Mat3::from_mat4(pose).as_dmat3().determinant();
        if palette.iter().all(|&pose| determinant(pose) > 0.0) {
            return Self::Positive;
        }
        let joints = joint_range();
        let first_joint = joints.start;
        if joints.is_empty() || first_joint >= palette.len() {
            return Self::Positive;
        }
        // Reflected joints can blend into a positive determinant. Different translations can
        // also change triangle edges, so require one affine transform for the entire draw.
        if let Some([first, rest @ ..]) = palette.get(joints)
            && determinant(*first) < 0.0
            && rest.iter().all(|pose| pose == first)
        {
            return Self::UniformReflection(first_joint);
        }
        Self::Uncertain
    }
}

fn skin_joint_range(skin: &[VertexSkin]) -> Range<usize> {
    let mut first = usize::MAX;
    let mut end = 0;
    for vertex in skin {
        for (joint, weight) in vertex.joints.into_iter().zip(vertex.weights) {
            if weight > 0.0 {
                let joint = usize::from(joint);
                first = first.min(joint);
                end = end.max(joint + 1);
            }
        }
    }
    first.min(end)..end
}

fn skinned_bounds(bounds: Aabb3d, model: Affine3A, palette: &[Mat4]) -> Option<Aabb3d> {
    // Normalized nonnegative skin weights keep each vertex inside the union of the joint
    // bounds. Include the bind pose for vertices whose palette entries are unavailable.
    let bind_pose = bounds.transformed(model)?;
    let mut min = bind_pose.min();
    let mut max = bind_pose.max();
    for joint in palette {
        let posed = bounds.transformed(model * Affine3A::from_mat4(*joint))?;
        min = min.min(posed.min());
        max = max.max(posed.max());
    }
    Aabb3d::new(min, max)
}

#[derive(Clone, Copy)]
pub(super) struct Camera {
    pub(super) mapping: ViewMapping3d,
    pub(super) eye: Vec4,
    pub(super) forward: Vec3,
    pub(super) near_center: Vec3,
    pub(super) depth_axis: Vec3,
}

impl Camera {
    pub(super) fn new(mapping: ViewMapping3d) -> Option<Self> {
        let clip_to_world = mapping.clip_to_world_matrix();
        // At eye depth a perspective camera has clip W=0, whereas an orthographic
        // camera has constant clip W and maps this homogeneous point to a direction.
        let origin = clip_to_world.z_axis;
        let direction = mapping.ray(Vec2::ZERO)?;
        let clip = mapping.world_to_clip_matrix();
        let depth_axis = (clip.row(3) - clip.row(2)).truncate().try_normalize()?;
        let eye = if origin.w == 0.0 {
            Vec4::ZERO
        } else {
            origin / origin.w
        };
        eye.is_finite().then_some(Self {
            mapping,
            eye,
            forward: direction.direction(),
            near_center: direction.origin(),
            depth_axis,
        })
    }

    pub(super) fn distance(self, world: Vec3) -> f32 {
        (world - self.near_center).dot(self.depth_axis)
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::{FRAC_1_SQRT_2, FRAC_PI_2, FRAC_PI_3, FRAC_PI_6};

    use super::*;

    #[test]
    fn local_lights_with_unrepresentable_shadows_keep_their_radiance() {
        let mut world = World::new();
        for outer_angle in [0.0, FRAC_PI_2] {
            world.spawn((
                SpotLight {
                    inner_angle: 0.0,
                    outer_angle,
                    shadows_enabled: true,
                    ..SpotLight::default()
                },
                GlobalTransform3d::IDENTITY,
            ));
        }
        for range in [f32::MIN_POSITIVE, 10.0] {
            world.spawn((
                PointLight {
                    range,
                    shadows_enabled: true,
                    ..PointLight::default()
                },
                GlobalTransform3d::IDENTITY,
            ));
        }
        let mut scene = Scene::default();
        scene.capture_lights(&world);

        assert_eq!(scene.lights.len(), 4);
        assert_eq!(scene.local_shadow_tile_count, POINT_FACE_COUNT);
        for light in &scene.lights {
            assert_eq!(light.radiance, [1.0; 3]);
            let valid = light.kind == LightData::POINT && light.position_range[3] == 10.0;
            assert_eq!(light.shadow_base, u32::from(valid));
        }
    }

    #[test]
    fn spot_cluster_bounds_enclose_the_spherical_sector_tightly() {
        let position = Vec3::new(3.0, -4.0, 2.0);
        let direction = Vec3::new(0.6, 0.8, 0.0);
        let range = 10.0;
        let sqrt_3 = 3.0_f32.sqrt();
        for (angle, offset, radius) in [
            (0.0, 0.5, 0.5),
            (FRAC_PI_6, 1.0 / sqrt_3, 1.0 / sqrt_3),
            (FRAC_PI_4, FRAC_1_SQRT_2, FRAC_1_SQRT_2),
            (FRAC_PI_3, 0.5, sqrt_3 * 0.5),
            (FRAC_PI_2, 0.0, 1.0),
        ] {
            let light = LightData {
                position_range: position.extend(range).to_array(),
                direction_outer: direction.extend(angle.cos()).to_array(),
                kind: LightData::SPOT,
                shadow_outer_angle: angle,
                ..LightData::zeroed()
            };
            let (center, actual_radius) = light.sphere();
            assert!(center.abs_diff_eq(position + direction * (range * offset), 1.0e-5));
            assert!((actual_radius - range * radius).abs() < 1.0e-5);
            let rim = position + (direction * angle.cos() + Vec3::Z * angle.sin()) * range;
            for point in [position, position + direction * range, rim] {
                assert!(point.distance(center) <= actual_radius + 1.0e-5);
            }
            let point = LightData {
                kind: LightData::POINT,
                ..light
            };
            assert_eq!(point.sphere(), (position, range));
        }
    }

    #[test]
    fn skin_winding_accounts_for_mixed_and_missing_influences() {
        let reflected = Mat4::from_scale(Vec3::new(-1.0, 1.0, 1.0));
        let singular = Mat4::from_scale(Vec3::new(0.0, 1.0, 1.0));
        let vertex = |joint| VertexSkin {
            joints: [joint, u16::MAX, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        };
        let classify = |palette: &[Mat4], skin: &[VertexSkin]| {
            SkinWinding::from_palette(palette, || skin_joint_range(skin))
        };
        let skin = [vertex(0), vertex(1)];
        assert_eq!(classify(&[], &skin), SkinWinding::Positive);
        assert_eq!(
            SkinWinding::from_palette(&[Mat4::IDENTITY, Mat4::IDENTITY], || {
                panic!("positive palettes do not need mesh skin metadata")
            }),
            SkinWinding::Positive
        );
        assert_eq!(
            classify(&[reflected], &[vertex(0)]),
            SkinWinding::UniformReflection(0)
        );
        assert_eq!(
            classify(&[Mat4::IDENTITY, reflected], &[vertex(1)]),
            SkinWinding::UniformReflection(1)
        );
        assert_eq!(
            classify(&[reflected, reflected], &skin),
            SkinWinding::UniformReflection(0)
        );
        for palette in [
            &[reflected, Mat4::IDENTITY][..],
            &[reflected, singular],
            &[reflected, Mat4::from_translation(Vec3::X) * reflected],
            &[reflected],
        ] {
            assert_eq!(classify(palette, &skin), SkinWinding::Uncertain);
        }
        assert_eq!(classify(&[reflected], &[vertex(1)]), SkinWinding::Positive);
    }

    #[test]
    fn negative_joints_can_blend_into_positive_winding() {
        use nara_asset::model::{MeshAsset, MeshAttributes};

        let a = Mat4::from_scale(Vec3::new(-2.0, 1.0, 1.0));
        let b = Mat4::from_scale(Vec3::new(1.0, -2.0, 1.0));
        let blend = (a + b) * 0.5;
        assert!(a.determinant() < 0.0 && b.determinant() < 0.0);
        assert!(blend.determinant() > 0.0);
        let triangle_normal = blend
            .transform_vector3(Vec3::X)
            .cross(blend.transform_vector3(Vec3::Y));
        assert!(triangle_normal.z > 0.0);

        let mesh = MeshAsset::new(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            vec![0, 1, 2],
            MeshAttributes {
                skin: Some(vec![
                    VertexSkin {
                        joints: [0, 1, 0, 0],
                        weights: [0.5, 0.5, 0.0, 0.0],
                    };
                    3
                ]),
                ..Default::default()
            },
        )
        .unwrap();
        let mut world = World::new();
        world.spawn((
            Mesh3d(Arc::new(mesh)),
            SkinnedMesh::new(vec![a, b]).unwrap(),
            GlobalTransform3d::IDENTITY,
            InheritedVisibility::VISIBLE,
        ));
        let mut scene = Scene::default();
        scene.capture_draws(&world, &HashMap::new());

        assert!(scene.draws[0].double_sided);
        assert!(!scene.draws[0].reflected);
        assert_eq!(scene.draw_data[0].flags & REFLECTED_SKIN, 0);
        assert_eq!(scene.draw_data[0].skin_count, 2);
    }
}
