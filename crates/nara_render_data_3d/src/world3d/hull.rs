use nara_core::{Affine3A, Quat, Vec3};
use nara_ecs::Component;
use nara_reflect::Schema;
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Transform, Visibility};

use super::{WaterExclusion3d, WaterExclusionShape3d};

/// Unified vessel hull profile driving both physically shaped 2D SWE wake forcing and
/// closed-form analytic interior water exclusion (via [`WaterExclusionShape3d::Hull`]).
///
/// In hull-local coordinates (after applying `local_offset` and `yaw_offset`), `+Z` is the bow,
/// `-Z` is the stern, `+X` is starboard/beam, and `+Y` is upward.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.HullProfile3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform, Visibility)]
pub struct HullProfile3d {
    /// Half-length along hull-local Z from midship to bow/stern (m).
    pub half_length: f32,
    /// Half-beam along hull-local X at midship deck (m).
    pub half_beam: f32,
    /// Keel bottom elevation in hull-local Y (m).
    pub keel_y: f32,
    /// Gunwale / deck top elevation in hull-local Y (m).
    pub deck_y: f32,
    /// Bow planform taper exponent (`1 - u^bow_power`, default 2.0).
    pub bow_power: f32,
    /// Stern planform taper exponent (`transom + (1 - transom) * (1 - |u|^stern_power)`).
    pub stern_power: f32,
    /// Transom width ratio at `u = -1` in `[0.0, 1.0]` (0 = double-ended canoe, 0.7 = square stern).
    pub transom_ratio: f32,
    /// Hull shell thickness inset from outer skin to dry cockpit interior (m).
    pub wall_inset: f32,
    /// Local offset from the owning entity's origin to the hull's midship origin.
    pub local_offset: Vec3,
    /// Yaw rotation around entity-local Y (radians) mapping hull `+Z` bow onto mesh forward.
    pub yaw_offset: f32,
    /// Dimensionless wake forcing multiplier for 2D SWE displacement & momentum injection.
    pub wake_strength: f32,
    /// Propeller-wash stern jet & aerated foam strength.
    pub propeller_wash: f32,
    /// Whether this hull keeps water excluded from its open cockpit interior.
    pub exclude_interior: bool,
    pub enabled: bool,
    pub render_layers: RenderLayers,
}

impl Default for HullProfile3d {
    fn default() -> Self {
        Self {
            half_length: 3.0,
            half_beam: 1.2,
            keel_y: -0.6,
            deck_y: 0.9,
            bow_power: 2.0,
            stern_power: 2.0,
            transom_ratio: 0.65,
            wall_inset: 0.12,
            local_offset: Vec3::ZERO,
            yaw_offset: 0.0,
            wake_strength: 1.0,
            propeller_wash: 0.5,
            exclude_interior: true,
            enabled: true,
            render_layers: RenderLayers::ALL,
        }
    }
}

impl HullProfile3d {
    render_setters!(
        with_half_length(half_length: f32),
        with_half_beam(half_beam: f32),
        with_keel_y(keel_y: f32),
        with_deck_y(deck_y: f32),
        with_bow_power(bow_power: f32),
        with_stern_power(stern_power: f32),
        with_transom_ratio(transom_ratio: f32),
        with_wall_inset(wall_inset: f32),
        with_local_offset(local_offset: Vec3),
        with_yaw_offset(yaw_offset: f32),
        with_wake_strength(wake_strength: f32),
        with_propeller_wash(propeller_wash: f32),
        with_exclude_interior(exclude_interior: bool),
        with_enabled(enabled: bool),
        with_render_layers(render_layers: RenderLayers),
    );

    /// Local transform from hull-canonical frame (`+Z` bow) into entity-local frame.
    #[must_use]
    pub fn local_transform(&self) -> Affine3A {
        let offset = if self.local_offset.is_finite() {
            self.local_offset
        } else {
            Vec3::ZERO
        };
        let yaw = if self.yaw_offset.is_finite() {
            self.yaw_offset
        } else {
            0.0
        };
        Affine3A::from_rotation_translation(Quat::from_rotation_y(yaw), offset)
    }

    /// World-from-hull affine transform given the owning entity's world transform.
    #[must_use]
    pub fn world_transform(&self, entity_world: Affine3A) -> Affine3A {
        entity_world * self.local_transform()
    }

    /// Converts this profile into the unified [`WaterExclusion3d`] (`WaterExclusionShape3d::Hull`).
    #[must_use]
    pub fn as_exclusion(&self) -> WaterExclusion3d {
        WaterExclusion3d {
            shape: WaterExclusionShape3d::Hull {
                half_length: self.half_length,
                half_beam: self.half_beam,
                keel_y: self.keel_y,
                deck_y: self.deck_y,
                bow_power: self.bow_power,
                stern_power: self.stern_power,
                transom_ratio: self.transom_ratio,
                wall_inset: self.wall_inset,
            },
            enabled: self.enabled && self.exclude_interior,
            render_layers: self.render_layers,
        }
    }

    /// Whether this hull has valid finite dimensions for wake generation.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.enabled
            && self.half_length.is_finite()
            && self.half_beam.is_finite()
            && self.keel_y.is_finite()
            && self.deck_y.is_finite()
            && self.half_length > 0.05
            && self.half_beam > 0.05
            && self.deck_y > self.keel_y
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hull_exclusion_sdf_is_symmetric_respects_wall_inset_and_tapers_bow_and_keel() {
        let hull = HullProfile3d {
            half_length: 4.0,
            half_beam: 1.5,
            keel_y: -0.8,
            deck_y: 1.0,
            bow_power: 2.0,
            stern_power: 2.0,
            transom_ratio: 0.6,
            wall_inset: 0.15,
            ..Default::default()
        };
        let exclusion = hull.as_exclusion();
        let shape = exclusion.shape;

        // Cockpit interior at midship waterline is strictly inside.
        let mid_sdf = shape.hull_sdf_local(Vec3::new(0.0, 0.2, 0.0)).unwrap();
        assert!(mid_sdf < -0.5, "midship interior must be dry: {mid_sdf}");
        assert!(exclusion.contains_world_point(Vec3::new(0.0, 0.2, 0.0), Affine3A::IDENTITY));

        // Exact port/starboard symmetry across +/-X.
        for &(x, y, z) in &[
            (0.4_f32, 0.1_f32, 1.2_f32),
            (1.1, 0.6, -2.5),
            (0.2, -0.5, 3.0),
            (0.9, 0.9, -3.5),
        ] {
            let left = shape.hull_sdf_local(Vec3::new(-x, y, z)).unwrap();
            let right = shape.hull_sdf_local(Vec3::new(x, y, z)).unwrap();
            assert!((left - right).abs() < 1.0e-6, "port/starboard asymmetry");
        }

        // Above gunwale deck_y is NOT excluded (waves can overtop).
        assert!(!exclusion.contains_world_point(Vec3::new(0.0, 1.05, 0.0), Affine3A::IDENTITY));
        // Below keel_y + wall_inset is NOT excluded (outer keel hull skin stays wet).
        assert!(!exclusion.contains_world_point(Vec3::new(0.0, -0.75, 0.0), Affine3A::IDENTITY));

        // Narrow bow tip excludes far less beam than wide midship, while transom keeps stern width.
        let bow_outer = Vec3::new(0.35, 0.5, 3.4);
        assert!(
            !exclusion.contains_world_point(bow_outer, Affine3A::IDENTITY),
            "pointed bow must taper inside beam"
        );
        let stern_transom = Vec3::new(0.55, 0.85, -3.6);
        assert!(
            exclusion.contains_world_point(stern_transom, Affine3A::IDENTITY),
            "transom stern must preserve cockpit width"
        );

        // Increasing wall_inset shrinks the excluded cockpit interior monotonically.
        let thin = HullProfile3d {
            wall_inset: 0.05,
            ..hull
        }
        .as_exclusion()
        .shape
        .hull_sdf_local(Vec3::new(1.15, 0.8, 0.0))
        .unwrap();
        let thick = HullProfile3d {
            wall_inset: 0.35,
            ..hull
        }
        .as_exclusion()
        .shape
        .hull_sdf_local(Vec3::new(1.15, 0.8, 0.0))
        .unwrap();
        assert!(thin < 0.0 && thick > 0.0, "wall_inset must shrink interior");

        // Rotated & translated world transform check via yaw_offset (+X bow).
        let ferry = HullProfile3d {
            yaw_offset: std::f32::consts::FRAC_PI_2,
            ..hull
        };
        let world_xform =
            ferry.world_transform(Affine3A::from_translation(Vec3::new(10.0, 0.0, 5.0)));
        let inv = world_xform.inverse();
        // Along +X (bow after +90deg yaw) at x = 10 + 3.4, z = 5 + 0.35 must be outside bow taper.
        assert!(
            !ferry
                .as_exclusion()
                .contains_world_point(Vec3::new(13.4, 0.5, 5.35), inv)
        );
        // Along -X (transom stern) at x = 10 - 3.6, z = 5 + 0.55 must be inside transom.
        assert!(
            ferry
                .as_exclusion()
                .contains_world_point(Vec3::new(6.4, 0.85, 5.55), inv)
        );
    }
}
