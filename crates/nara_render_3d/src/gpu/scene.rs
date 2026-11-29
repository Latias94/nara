use std::{collections::HashMap, ops::Range, sync::Arc};

use bytemuck::{Pod, Zeroable};
use nara_asset::{
    image::ImageAsset,
    model::{Material3dAsset, MaterialAlphaMode},
};
use nara_core::{Aabb3d, Affine3A, Color, Mat4, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, World};
use nara_render_core::{ExtractedView, RenderFramePacket, RenderViewId, ViewMapping3d};
use nara_scene::spatial::{GlobalTransform3d, InheritedVisibility};

use crate::{
    AmbientLight, Camera3d, DirectionalLight, EnvironmentMap, Mesh3d, MeshSkin3d, MsaaSamples,
    PointLight, ProceduralSky, SkinnedMesh, Skybox, SpotLight, StandardMaterial,
    resolve_image_product,
};

use super::{
    ibl::IblSource,
    local_shadows::{LocalShadowLight, POINT_FACE_COUNT},
    material::{Alpha, MaterialImages},
    mesh::MeshKey,
    shadows::CASCADE_COUNT,
};

type Matrix = [[f32; 4]; 4];

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct DrawData {
    pub(super) world_from_local: Matrix,
    pub(super) normal_from_local: Matrix,
    pub(super) base_color: [f32; 4],
    pub(super) emissive_cutoff: [f32; 4],
    pub(super) surface: [f32; 4],
    pub(super) skin_offset: u32,
    pub(super) skin_count: u32,
    pub(super) uv_mask: u32,
    pub(super) flags: u32,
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
    const POINT: u32 = 1;
    const SPOT: u32 = 2;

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
}

pub(super) struct Draw {
    pub(super) mesh: MeshKey,
    pub(super) material: usize,
    pub(super) bounds: Option<Aabb3d>,
    pub(super) center: Vec3,
    pub(super) reflected: bool,
}

pub(super) struct Material {
    pub(super) images: MaterialImages,
    pub(super) alpha: Alpha,
    pub(super) double_sided: bool,
    pub(super) custom: Option<crate::Material3d>,
}

#[derive(Default)]
pub(super) struct Scene {
    pub(super) draws: Vec<Draw>,
    pub(super) draw_data: Vec<DrawData>,
    pub(super) joints: Vec<Matrix>,
    pub(super) materials: Vec<Material>,
    pub(super) views: HashMap<RenderViewId, ViewSettings>,
    pub(super) lights: Vec<LightData>,
    pub(super) ambient: Vec3,
    pub(super) shadow_light: Option<usize>,
    pub(super) local_shadow_tile_count: u32,
    skin_palette: Vec<Mat4>,
}

pub(super) struct ViewSettings {
    pub(super) samples: MsaaSamples,
    pub(super) background: Option<Background>,
}

pub(super) struct Background {
    color: Color,
    pub(super) image: Option<ImageAsset>,
    procedural: Option<ProceduralSky>,
    hdr: Option<EnvironmentMap>,
}

impl Background {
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
        self.draw_data.clear();
        self.joints.clear();
        self.materials.clear();
        self.views.clear();
        self.lights.clear();
        self.ambient = Vec3::ZERO;
        self.shadow_light = None;
        self.local_shadow_tile_count = 0;
    }

    pub(super) fn capture(&mut self, world: &World, frame: &RenderFramePacket) {
        self.clear();
        for view in frame
            .views()
            .iter()
            .filter(|view| view.mapping_3d().is_some())
        {
            let samples = world
                .get::<Camera3d>(view.camera_entity)
                .map_or(MsaaSamples::Off, |camera| camera.msaa);
            let hdr = world.get::<EnvironmentMap>(view.camera_entity).cloned();
            let sky = world.get::<Skybox>(view.camera_entity).copied();
            let background = (sky.is_some() || hdr.is_some()).then(|| {
                let sky = sky.unwrap_or_default();
                let image = if hdr.is_none() {
                    sky.image
                        .and_then(|image| resolve_image_product(world, image))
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
            self.views.insert(
                view.id,
                ViewSettings {
                    samples,
                    background,
                },
            );
        }
        if self.views.is_empty() {
            return;
        }
        self.capture_draws(world);
        self.capture_lights(world);
    }

    fn capture_draws(&mut self, world: &World) {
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
            let material_key = (
                std::ptr::from_ref(material),
                custom.map(|shader| (shader.digest(), shader.uniform_data())),
            );
            let material = *material_indices.entry(material_key).or_insert_with(|| {
                let index = self.materials.len();
                self.materials.push(Material {
                    images: MaterialImages::capture(world, descriptor),
                    alpha: descriptor.alpha_mode.into(),
                    double_sided: descriptor.double_sided,
                    custom: custom.cloned(),
                });
                index
            });

            let local_bounds = mesh.0.bounds();
            let palette: &[Mat4] = if mesh.0.attributes().skin.is_none() {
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
            let skin_offset = self.joints.len() as u32;
            let skin_count = palette.len() as u32;
            self.joints
                .extend(palette.iter().map(Mat4::to_cols_array_2d));
            let bounds = if palette.is_empty() {
                local_bounds.transformed(transform.affine())
            } else {
                skinned_bounds(local_bounds, transform.affine(), palette)
            };

            self.draws.push(Draw {
                mesh: MeshKey(Arc::clone(&mesh.0)),
                material,
                bounds,
                center: bounds.map_or_else(|| transform.translation(), Aabb3d::center),
                reflected: determinant < 0.0,
            });
            let cutoff = match descriptor.alpha_mode {
                MaterialAlphaMode::Mask { cutoff } => cutoff,
                _ => 0.0,
            };
            let images = &self.materials[material].images;
            self.draw_data.push(DrawData {
                world_from_local: model.to_cols_array_2d(),
                normal_from_local: normal.to_cols_array_2d(),
                base_color: color_array(descriptor.base_color),
                emissive_cutoff: descriptor.emissive.extend(cutoff).to_array(),
                surface: [
                    descriptor.metallic,
                    descriptor.roughness,
                    descriptor.normal_scale,
                    descriptor.occlusion_strength,
                ],
                skin_offset,
                skin_count,
                uv_mask: images.uv_mask(),
                flags: u32::from(images.has_normal_map()) | (u32::from(determinant < 0.0) << 1),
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
                            light.shadows_enabled,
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
                            light.shadows_enabled,
                            1,
                        ),
                        shadow_outer_angle: light.outer_angle,
                        padding: 0,
                    });
                }
            }
        }
    }

    pub(super) fn view_data(&self, view: &ExtractedView, camera: Camera) -> ViewData {
        let background = self
            .views
            .get(&view.id)
            .and_then(|settings| settings.background.as_ref());
        let mut data = ViewData {
            world_to_clip: camera.mapping.world_to_clip_matrix().to_cols_array_2d(),
            clip_to_world: camera.mapping.clip_to_world_matrix().to_cols_array_2d(),
            eye: camera.eye.to_array(),
            forward: camera.forward.extend(0.0).to_array(),
            ambient: self.ambient.extend(0.0).to_array(),
            counts: [self.lights.len() as u32, 0, 0, 0],
            ..ViewData::zeroed()
        };
        if let Some(sky) = background {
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

pub(super) fn index_ranges(
    mesh: &nara_asset::model::MeshAsset,
) -> impl Iterator<Item = Range<u32>> + '_ {
    mesh.submeshes()
        .is_empty()
        .then(|| 0..mesh.indices().len() as u32)
        .into_iter()
        .chain(
            mesh.submeshes()
                .iter()
                .map(|range| range.first_index..range.first_index + range.index_count),
        )
}
