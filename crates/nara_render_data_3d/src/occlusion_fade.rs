use std::collections::HashMap;

use nara_core::Vec3;
use nara_ecs::{Component, Entity, Resource};
use nara_reflect::{ComponentCodecError, Schema};
use nara_render_frame::RenderViewId;

use nara_render_data::RenderLayers;

/// Configures per-camera occlusion dither fading for geometry obstructing the view target.
///
/// The renderer consumes resolved opacity entries from [`ViewOcclusionFades3d`] without
/// depending on physics; upper-layer camera rigs or gameplay systems populate those entries.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.CameraOcclusionFade3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct CameraOcclusionFade3d {
    pub enabled: bool,
    /// Target dither opacity (`0.0..=1.0`) applied to obstructing geometry.
    pub fade_opacity: f32,
    /// Transition speed in opacity units per second (`> 0.0`).
    pub fade_speed: f32,
    /// Sphere/capsule probe radius in world units (`0.0` performs a thin ray query).
    pub probe_radius: f32,
    /// Whether occlusion dithering also cutouts directional and local shadow maps.
    pub affect_shadows: bool,
    /// Whether occlusion dithering also applies to planar reflection views.
    pub affect_planar_reflections: bool,
    /// Render layers eligible for occlusion fade probing.
    pub layer_mask: RenderLayers,
}

impl Default for CameraOcclusionFade3d {
    fn default() -> Self {
        Self {
            enabled: true,
            fade_opacity: 0.25,
            fade_speed: 8.0,
            probe_radius: 0.25,
            affect_shadows: false,
            affect_planar_reflections: false,
            layer_mask: RenderLayers::DEFAULT,
        }
    }
}

impl CameraOcclusionFade3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_fade_opacity(fade_opacity: f32),
        with_fade_speed(fade_speed: f32),
        with_probe_radius(probe_radius: f32),
        with_affect_shadows(affect_shadows: bool),
        with_affect_planar_reflections(affect_planar_reflections: bool),
        with_layer_mask(layer_mask: RenderLayers),
    );

    #[must_use]
    pub const fn view_policy(self) -> OcclusionFadeViewPolicy {
        OcclusionFadeViewPolicy {
            affect_shadows: self.affect_shadows,
            affect_planar_reflections: self.affect_planar_reflections,
        }
    }

    pub fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if !(0.0..=1.0).contains(&self.fade_opacity) {
            return Err(ComponentCodecError::invalid_field(
                "fade_opacity",
                "a finite opacity in 0.0..=1.0",
            ));
        }
        crate::validation::positive("fade_speed", self.fade_speed)?;
        if !self.probe_radius.is_finite() || self.probe_radius < 0.0 {
            return Err(ComponentCodecError::invalid_field(
                "probe_radius",
                "a finite nonnegative probe radius",
            ));
        }
        Ok(())
    }
}

/// Controls whether a view's occlusion fade table also affects secondary passes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OcclusionFadeViewPolicy {
    pub affect_shadows: bool,
    pub affect_planar_reflections: bool,
}

/// Per-view and per-camera opacity overrides for camera occlusion dither fading.
///
/// Opacities are clamped to `0.0..=1.0`; entries at `1.0` are omitted. Explicit
/// [`RenderViewId`] entries override camera-entity entries for the same target.
#[derive(Clone, Debug, Default, Resource)]
pub struct ViewOcclusionFades3d {
    camera_fades: HashMap<Entity, HashMap<Entity, f32>>,
    view_fades: HashMap<RenderViewId, HashMap<Entity, f32>>,
    camera_policies: HashMap<Entity, OcclusionFadeViewPolicy>,
    view_policies: HashMap<RenderViewId, OcclusionFadeViewPolicy>,
}

fn sanitize_opacity(opacity: f32) -> f32 {
    crate::sanitize::finite_or(opacity, 1.).clamp(0., 1.)
}

impl ViewOcclusionFades3d {
    pub fn clear(&mut self) {
        self.camera_fades.clear();
        self.view_fades.clear();
        self.camera_policies.clear();
        self.view_policies.clear();
    }

    pub fn set_camera_fade(&mut self, camera: Entity, target: Entity, opacity: f32) {
        let opacity = sanitize_opacity(opacity);
        if opacity >= 1.0 {
            self.remove_camera_fade(camera, target);
            return;
        }
        self.camera_fades
            .entry(camera)
            .or_default()
            .insert(target, opacity);
    }

    pub fn remove_camera_fade(&mut self, camera: Entity, target: Entity) {
        if let Some(entries) = self.camera_fades.get_mut(&camera) {
            entries.remove(&target);
            if entries.is_empty() {
                self.camera_fades.remove(&camera);
            }
        }
    }

    pub fn clear_camera(&mut self, camera: Entity) {
        self.camera_fades.remove(&camera);
        self.camera_policies.remove(&camera);
    }

    pub fn set_camera_policy(&mut self, camera: Entity, policy: OcclusionFadeViewPolicy) {
        self.camera_policies.insert(camera, policy);
    }

    pub fn set_view_fade(&mut self, view: RenderViewId, target: Entity, opacity: f32) {
        let opacity = sanitize_opacity(opacity);
        if opacity >= 1.0 {
            self.remove_view_fade(view, target);
            return;
        }
        self.view_fades
            .entry(view)
            .or_default()
            .insert(target, opacity);
    }

    pub fn remove_view_fade(&mut self, view: RenderViewId, target: Entity) {
        if let Some(entries) = self.view_fades.get_mut(&view) {
            entries.remove(&target);
            if entries.is_empty() {
                self.view_fades.remove(&view);
            }
        }
    }

    pub fn clear_view(&mut self, view: RenderViewId) {
        self.view_fades.remove(&view);
        self.view_policies.remove(&view);
    }

    pub fn set_view_policy(&mut self, view: RenderViewId, policy: OcclusionFadeViewPolicy) {
        self.view_policies.insert(view, policy);
    }

    #[must_use]
    pub fn resolve_opacity(&self, view: RenderViewId, camera: Entity, target: Entity) -> f32 {
        if let Some(&opacity) = self
            .view_fades
            .get(&view)
            .and_then(|entries| entries.get(&target))
        {
            return sanitize_opacity(opacity);
        }
        if let Some(&opacity) = self
            .camera_fades
            .get(&camera)
            .and_then(|entries| entries.get(&target))
        {
            return sanitize_opacity(opacity);
        }
        1.0
    }

    #[must_use]
    pub fn resolve_policy(
        &self,
        view: RenderViewId,
        camera: Entity,
        component: Option<&CameraOcclusionFade3d>,
    ) -> OcclusionFadeViewPolicy {
        if let Some(&policy) = self.view_policies.get(&view) {
            return policy;
        }
        if let Some(&policy) = self.camera_policies.get(&camera) {
            return policy;
        }
        component
            .copied()
            .map(CameraOcclusionFade3d::view_policy)
            .unwrap_or_default()
    }

    #[must_use]
    pub fn has_any_fades(&self) -> bool {
        !self.camera_fades.is_empty() || !self.view_fades.is_empty()
    }

    #[must_use]
    pub fn has_fades_for(&self, view: RenderViewId, camera: Entity) -> bool {
        self.view_fades
            .get(&view)
            .is_some_and(|entries| !entries.is_empty())
            || self
                .camera_fades
                .get(&camera)
                .is_some_and(|entries| !entries.is_empty())
    }

    #[must_use]
    pub fn camera_fades(&self, camera: Entity) -> Option<&HashMap<Entity, f32>> {
        self.camera_fades.get(&camera)
    }

    pub fn iter_fades_for(
        &self,
        view: RenderViewId,
        camera: Entity,
    ) -> impl Iterator<Item = (Entity, f32)> + '_ {
        let view_map = self.view_fades.get(&view);
        let camera_iter = self
            .camera_fades
            .get(&camera)
            .into_iter()
            .flat_map(move |entries| {
                entries.iter().filter_map(move |(&entity, &opacity)| {
                    if view_map.is_some_and(|override_map| override_map.contains_key(&entity)) {
                        None
                    } else {
                        Some((entity, sanitize_opacity(opacity)))
                    }
                })
            });
        let view_iter = view_map.into_iter().flat_map(|entries| {
            entries
                .iter()
                .map(|(&entity, &opacity)| (entity, sanitize_opacity(opacity)))
        });
        camera_iter.chain(view_iter)
    }
}

/// Per-camera tactical roof/floor height cutaway and screen-space sightline radial dither peeling.
///
/// Only entities opted in via [`TacticalCutawayReceiver3d`] are peeled; heroes, tactical units,
/// ground terrain, and other non-receiver meshes remain 100% solid. Both `floor_cutaway_y` and
/// `sightline_target_world` are expressed in logical world coordinates and automatically rebased
/// against `WorldOriginOffset3d`.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.TacticalCutawaySettings3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct TacticalCutawaySettings3d {
    pub enabled: bool,
    /// World-space Y height above which cutaway-eligible roofs and upper floors Bayer-dither away.
    pub floor_cutaway_y: Option<f32>,
    /// Vertical world-space transition band in meters (`>= 0.0`).
    pub cutaway_transition_band: f32,
    /// World-space focus position around which foreground walls peel open a radial peephole.
    pub sightline_target_world: Option<Vec3>,
    /// Inner screen-space radius in physical pixels (`>= 0.0`) of the sightline peephole.
    pub sightline_radius_px: f32,
    /// Feathered outer softness width in physical pixels (`>= 0.0`) around the sightline peephole.
    pub sightline_softness_px: f32,
    /// Minimum residual opacity (`0.0..=1.0`). Zero peels completely transparent.
    pub min_opacity: f32,
    /// View-axis depth margin in world units in front of `sightline_target_world` (`>= 0.0`).
    pub sightline_depth_margin: f32,
}

impl Default for TacticalCutawaySettings3d {
    fn default() -> Self {
        Self {
            enabled: true,
            floor_cutaway_y: None,
            cutaway_transition_band: 0.75,
            sightline_target_world: None,
            sightline_radius_px: 96.0,
            sightline_softness_px: 40.0,
            min_opacity: 0.0,
            sightline_depth_margin: 0.35,
        }
    }
}

impl TacticalCutawaySettings3d {
    render_setters!(
        with_enabled(enabled: bool),
        with_floor_cutaway_y(floor_cutaway_y: Option<f32>),
        with_cutaway_transition_band(cutaway_transition_band: f32),
        with_sightline_target_world(sightline_target_world: Option<Vec3>),
        with_sightline_radius_px(sightline_radius_px: f32),
        with_sightline_softness_px(sightline_softness_px: f32),
        with_min_opacity(min_opacity: f32),
        with_sightline_depth_margin(sightline_depth_margin: f32),
    );

    /// Configures world-Y roof/floor cutaway height and vertical transition band.
    #[must_use]
    pub const fn with_floor_cutaway(mut self, floor_y: f32, transition_band: f32) -> Self {
        self.floor_cutaway_y = Some(floor_y);
        self.cutaway_transition_band = transition_band;
        self
    }

    /// Configures screen-space radial sightline peeling toward `target_world`.
    #[must_use]
    pub const fn with_sightline_target(
        mut self,
        target_world: Vec3,
        radius_px: f32,
        softness_px: f32,
    ) -> Self {
        self.sightline_target_world = Some(target_world);
        self.sightline_radius_px = radius_px;
        self.sightline_softness_px = softness_px;
        self
    }

    /// Whether vertical roof/floor cutaway is currently active.
    #[must_use]
    pub fn floor_active(&self) -> bool {
        self.enabled
            && self.min_opacity < 1.0
            && self.floor_cutaway_y.is_some_and(f32::is_finite)
            && self.validate_schema().is_ok()
    }

    /// Whether radial screen-space sightline peeling is currently active.
    #[must_use]
    pub fn sightline_active(&self) -> bool {
        self.enabled
            && self.min_opacity < 1.0
            && self.sightline_target_world.is_some_and(Vec3::is_finite)
            && (self.sightline_radius_px > 0.0 || self.sightline_softness_px > 0.0)
            && self.validate_schema().is_ok()
    }

    /// Whether either floor cutaway or sightline peeling is active for this camera.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.floor_active() || self.sightline_active()
    }

    pub fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if self.floor_cutaway_y.is_some_and(|y| !y.is_finite()) {
            return Err(ComponentCodecError::invalid_field(
                "floor_cutaway_y",
                "a finite world Y height or None",
            ));
        }
        crate::validation::nonnegative_field(
            "cutaway_transition_band",
            self.cutaway_transition_band,
        )?;
        if self
            .sightline_target_world
            .is_some_and(|target| !target.is_finite())
        {
            return Err(ComponentCodecError::invalid_field(
                "sightline_target_world",
                "a finite world position or None",
            ));
        }
        crate::validation::nonnegative_field("sightline_radius_px", self.sightline_radius_px)?;
        crate::validation::nonnegative_field("sightline_softness_px", self.sightline_softness_px)?;
        if !(0.0..=1.0).contains(&self.min_opacity) {
            return Err(ComponentCodecError::invalid_field(
                "min_opacity",
                "a finite opacity in 0.0..=1.0",
            ));
        }
        crate::validation::nonnegative_field(
            "sightline_depth_margin",
            self.sightline_depth_margin,
        )?;
        Ok(())
    }
}

/// Opts a mesh or model subtree into camera [`TacticalCutawaySettings3d`] dither peeling.
///
/// Entities without this component (such as heroes, tactical units, and ground terrain) are
/// never clipped by floor cutaway or sightline peepholes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.TacticalCutawayReceiver3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct TacticalCutawayReceiver3d {
    /// Whether this mesh peels above `TacticalCutawaySettings3d::floor_cutaway_y`.
    pub floor_cutaway: bool,
    /// Whether this mesh peels inside the radial sightline peephole in front of the target.
    pub sightline_peel: bool,
}

impl Default for TacticalCutawayReceiver3d {
    fn default() -> Self {
        Self::ROOF_AND_WALLS
    }
}

impl TacticalCutawayReceiver3d {
    /// Eligible for both vertical floor cutaway and radial sightline peeling.
    pub const ROOF_AND_WALLS: Self = Self {
        floor_cutaway: true,
        sightline_peel: true,
    };
    /// Eligible only for vertical floor/roof height cutaway.
    pub const FLOOR_ONLY: Self = Self {
        floor_cutaway: true,
        sightline_peel: false,
    };
    /// Eligible only for radial sightline wall peeling.
    pub const SIGHTLINE_ONLY: Self = Self {
        floor_cutaway: false,
        sightline_peel: true,
    };
    /// Opted out of both cutaway modes.
    pub const NONE: Self = Self {
        floor_cutaway: false,
        sightline_peel: false,
    };

    render_setters!(
        with_floor_cutaway(floor_cutaway: bool),
        with_sightline_peel(sightline_peel: bool),
    );
}
