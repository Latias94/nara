use super::*;

#[derive(Clone)]
pub(in crate::gpu) struct Draw {
    pub(in crate::gpu) entity: Entity,
    pub(in crate::gpu) material_id: MaterialId,
    pub(in crate::gpu) teleport_generation: u64,
    pub(super) variant: Variant,
    pub(in crate::gpu) lod_group: bool,
    pub(in crate::gpu) dithered: bool,
    pub(in crate::gpu) order: usize,
    pub(in crate::gpu) mesh: MeshKey,
    pub(in crate::gpu) material: usize,
    pub(in crate::gpu) bounds: Option<Aabb3d>,
    pub(in crate::gpu) center: Vec3,
    pub(in crate::gpu) reflected: bool,
    pub(in crate::gpu) double_sided: bool,
    pub(in crate::gpu) route: MaterialRoute,
    pub(in crate::gpu) layers: RenderLayers,
    pub(in crate::gpu) no_shadow_caster: bool,
    pub(in crate::gpu) shadow_mobility: Option<ShadowMobility3d>,
    pub(in crate::gpu) no_decal_receiver: bool,
    pub(in crate::gpu) transform: Affine3A,
    pub(in crate::gpu) lightmap: Option<DrawLightmap>,
    pub(in crate::gpu) unresolved_lightmap: bool,
    pub(in crate::gpu) multi: Option<MultiDraw>,
    pub(super) uncertain_winding: bool,
}

impl Draw {
    pub(in crate::gpu) fn winding_variant(&self) -> u8 {
        u8::from(self.reflected) + 2 * u8::from(self.double_sided)
    }
    pub(super) fn key(&self) -> InstanceKey {
        InstanceKey(self.entity, self.variant, self.instance_ordinal())
    }

    pub(in crate::gpu) fn instance_ordinal(&self) -> Option<usize> {
        self.multi.map(|multi| multi.ordinal)
    }

    pub(in crate::gpu) fn has_lightmap_request(&self) -> bool {
        self.lightmap.is_some() || self.unresolved_lightmap
    }

    pub(in crate::gpu) fn effective_bounds(
        &self,
        cull: &crate::gpu::batch::RelativeViewCull,
        forward: Vec3,
    ) -> Option<Aabb3d> {
        screen_outline_bounds(
            cull.relative(self.bounds?)?,
            cull.clip,
            forward,
            self.route.screen_outline_width,
        )
    }

    /// Preserve outward rounding when a consumer needs absolute bounds.
    pub(in crate::gpu) fn world_bounds(
        &self,
        cull: &crate::gpu::batch::RelativeViewCull,
        forward: Vec3,
    ) -> Option<Aabb3d> {
        let bounds = self.bounds?;
        if self.route.screen_outline_width <= 0. {
            return Some(bounds);
        }
        let padding = screen_outline_padding(
            cull.relative(bounds)?,
            cull.clip,
            forward,
            self.route.screen_outline_width,
        )?;
        pad_vertex_bounds(bounds, padding)
    }
}

pub(in crate::gpu) fn screen_outline_bounds(
    bounds: Aabb3d,
    clip: Mat4,
    camera_forward: Vec3,
    screen_width: f32,
) -> Option<Aabb3d> {
    let padding = screen_outline_padding(bounds, clip, camera_forward, screen_width)?;
    pad_vertex_bounds(bounds, padding)
}

fn screen_outline_padding(
    bounds: Aabb3d,
    clip: Mat4,
    camera_forward: Vec3,
    screen_width: f32,
) -> Option<f32> {
    if !(screen_width.is_finite() && screen_width > 0.) {
        return Some(0.);
    }
    let cam_fwd = camera_forward.normalize_or(Vec3::NEG_Z);
    let raw_up = Vec3::new(clip.x_axis.y, clip.y_axis.y, clip.z_axis.y);
    let proj_up = raw_up - cam_fwd * raw_up.dot(cam_fwd);
    let view_y_scale = proj_up.length().max(1e-4);
    let r3 = clip.row(3);
    let center = bounds.center();
    let half = bounds.half_extents();
    let max_w = (r3.x * center.x
        + r3.y * center.y
        + r3.z * center.z
        + r3.w
        + r3.x.abs() * half.x
        + r3.y.abs() * half.y
        + r3.z.abs() * half.z)
        .max(1e-4);
    // Match `shaders/mtoon/mesh.wesl`: NDC extrusion is `2.0 * width` vertically and
    // `2.0 * width / aspect` horizontally (equal world displacement), plus a small safety margin.
    let padding = (2.0 * screen_width * max_w / view_y_scale) * 1.05;
    padding.is_finite().then_some(padding)
}

pub(in crate::gpu) fn pad_vertex_bounds(bounds: Aabb3d, padding: f32) -> Option<Aabb3d> {
    if padding == 0.0 {
        return Some(bounds);
    }
    let padding = f64::from(padding);
    let min = bounds.min().to_array().map(|value| {
        let expanded = f64::from(value) - padding;
        let rounded = expanded as f32;
        if f64::from(rounded) > expanded || rounded == value {
            rounded.next_down()
        } else {
            rounded
        }
    });
    let max = bounds.max().to_array().map(|value| {
        let expanded = f64::from(value) + padding;
        let rounded = expanded as f32;
        if f64::from(rounded) < expanded || rounded == value {
            rounded.next_up()
        } else {
            rounded
        }
    });
    Aabb3d::new(Vec3::from_array(min), Vec3::from_array(max))
}

pub(super) fn world_bounds(
    local_bounds: Option<Aabb3d>,
    transform: Affine3A,
    translation_low: Vec3,
) -> (Option<Aabb3d>, Vec3) {
    let bounds = local_bounds.and_then(|bounds| {
        let bounds = bounds.transformed(transform)?;
        if translation_low == Vec3::ZERO {
            Some(bounds)
        } else {
            bounds.transformed(Affine3A::from_translation(translation_low))
        }
    });
    let center = bounds.map_or_else(|| transform.translation.into(), Aabb3d::center);
    (bounds, center)
}

pub(in crate::gpu) fn coverage_alpha(
    alpha: PsoAlphaMode,
    stock_transmission: bool,
) -> PsoAlphaMode {
    if alpha == PsoAlphaMode::Opaque && stock_transmission {
        PsoAlphaMode::Mask
    } else {
        alpha
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::gpu) enum ShadowMobilityClass {
    Dynamic,
    Static,
    Anchored(f32),
}

struct StaticCaster<'a> {
    mobility: Option<ShadowMobility3d>,
    disabled: bool,
    mesh: &'a MeshAsset,
    dithered: bool,
    lod_group: bool,
    skinned_multi: bool,
}

fn static_shadow_eligibility(
    flags: StaticCaster<'_>,
    alpha: PsoAlphaMode,
    has_custom: bool,
    live_targets: bool,
    animated_mtoon_uv: bool,
) -> bool {
    if flags.disabled
        || flags.mesh.topology() != MeshTopology::TriangleList
        || flags.dithered
        || flags.lod_group
        || flags.skinned_multi
        || flags.mesh.attributes().skin.is_some()
        || !flags.mesh.morph_targets().is_empty()
        || alpha.blend().is_some()
        || live_targets
        || animated_mtoon_uv
    {
        return false;
    }
    match flags.mobility {
        Some(ShadowMobility3d::Dynamic) => false,
        Some(ShadowMobility3d::Static | ShadowMobility3d::AnchoredDisplacement { .. }) => true,
        None => !has_custom && alpha == PsoAlphaMode::Opaque,
    }
}

pub(in crate::gpu) fn caster_geometry(draw: &Draw) -> bool {
    !draw.no_shadow_caster && draw.mesh.0.topology() == MeshTopology::TriangleList
}

impl InstanceTable {
    /// Shared eligibility for shadow submission and per-view fade invalidation.
    pub(in crate::gpu) fn casts_shadow(&self, draw: &Draw) -> bool {
        caster_geometry(draw) && self.materials.get(draw.material).alpha.blend().is_none()
    }

    pub(in crate::gpu) fn shadow_mobility_class(&self, draw: &Draw) -> ShadowMobilityClass {
        if !self.is_static_shadow_caster(draw) {
            ShadowMobilityClass::Dynamic
        } else if let Some(ShadowMobility3d::AnchoredDisplacement { max_displacement }) =
            draw.shadow_mobility
        {
            ShadowMobilityClass::Anchored(max_displacement)
        } else {
            ShadowMobilityClass::Static
        }
    }

    /// Returns whether `draw` qualifies for cached static directional shadow cascade pages.
    pub(in crate::gpu) fn is_static_shadow_caster(&self, draw: &Draw) -> bool {
        let material = self.materials.get(draw.material);
        static_shadow_eligibility(
            StaticCaster {
                mobility: draw.shadow_mobility,
                disabled: draw.no_shadow_caster,
                mesh: &draw.mesh.0,
                dithered: draw.dithered,
                lod_group: draw.lod_group,
                skinned_multi: draw.multi.is_some_and(|m| m.skinned),
            },
            coverage_alpha(material.alpha, draw.route.stock_transmission),
            material.custom.is_some(),
            material.images.targets().next().is_some()
                || material
                    .custom
                    .as_ref()
                    .is_some_and(|shader| shader.textures().any(|image| image.target().is_some())),
            material.has_animated_mtoon_uv(),
        )
    }

    /// Pre-material-resolution static eligibility check for a MultiMesh host.
    pub(super) fn is_static_multi_host(
        &self,
        host: &Host,
        mesh: &MeshKey,
        base: Option<&Arc<Material3dAsset>>,
        skinned_multi: bool,
    ) -> bool {
        self.is_static_candidate(host, &mesh.0, base, false, false, skinned_multi)
    }

    pub(super) fn is_static_candidate(
        &self,
        host: &Host,
        mesh: &MeshAsset,
        base: Option<&Arc<Material3dAsset>>,
        dithered: bool,
        lod_group: bool,
        skinned_multi: bool,
    ) -> bool {
        let base_alpha = base.map_or(PsoAlphaMode::Opaque, |asset| {
            match asset.descriptor().alpha_mode {
                AlphaMode::Opaque => PsoAlphaMode::Opaque,
                AlphaMode::Mask { .. } => PsoAlphaMode::Mask,
                AlphaMode::Blend(mode) => PsoAlphaMode::Blend(mode),
            }
        });
        static_shadow_eligibility(
            StaticCaster {
                mobility: host.shadow_mobility,
                disabled: host.no_shadow_caster,
                mesh,
                dithered,
                lod_group,
                skinned_multi,
            },
            coverage_alpha(base_alpha, host.route.stock_transmission),
            host.has_custom_shader,
            host.live_targets,
            host.animated_mtoon_uv,
        )
    }
}
