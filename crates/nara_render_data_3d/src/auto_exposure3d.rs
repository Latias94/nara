use nara_ecs::Component;
use nara_reflect::Schema;

/// GPU histogram metering and eye adaptation for a 3D camera.
/// Attach this component to a camera to enable automatic exposure.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.AutoExposure3d",
    version = 1,
    group = "Camera",
    default,
    authoring_initial, validate = Self::validate
)]
#[require(nara_render_data::HdrSettings)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct AutoExposure3d {
    pub enabled: bool,
    /// Minimum metered EV before exposure compensation.
    pub min_ev: f32,
    /// Maximum metered EV before exposure compensation.
    pub max_ev: f32,
    /// Brightening of the scene, in EV per virtual second.
    pub adaptation_speed_up: f32,
    /// Darkening of the scene, in EV per virtual second.
    pub adaptation_speed_down: f32,
    pub exposure_compensation_ev: f32,
    /// Metered EV below which the low-light bias ramps in toward `min_ev`.
    /// A threshold at or below `min_ev` disables the curve.
    #[schema(range(min_inclusive = -20.0, max_inclusive = 20.0))]
    pub low_light_threshold_ev: f32,
    /// Additional darkening compensation in stops, applied in full at and below `min_ev`.
    /// Runtime values are clamped to `[-20, 0]`, with zero disabling the bias.
    #[schema(range(min_inclusive = -20.0, max_inclusive = 0.0))]
    pub low_light_bias_ev: f32,
    pub low_percentile: f32,
    pub high_percentile: f32,
}

impl AutoExposure3d {
    pub fn validate(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        use crate::validation::{positive, require, unit};
        require(
            "max_ev",
            self.min_ev.is_finite() && self.max_ev.is_finite() && self.min_ev <= self.max_ev,
            "ordered finite exposure limits",
        )?;
        require(
            "exposure_compensation_ev",
            self.exposure_compensation_ev.is_finite(),
            "finite exposure compensation",
        )?;
        positive("adaptation_speed_up", self.adaptation_speed_up)?;
        positive("adaptation_speed_down", self.adaptation_speed_down)?;
        unit("low_percentile", self.low_percentile)?;
        unit("high_percentile", self.high_percentile)?;
        require(
            "high_percentile",
            self.low_percentile <= self.high_percentile,
            "a percentile at or above low_percentile",
        )
    }
}

impl Default for AutoExposure3d {
    fn default() -> Self {
        Self {
            enabled: true,
            min_ev: -6.0,
            max_ev: 14.0,
            adaptation_speed_up: 3.0,
            adaptation_speed_down: 1.2,
            exposure_compensation_ev: 0.0,
            low_light_threshold_ev: -1.0,
            low_light_bias_ev: -1.5,
            low_percentile: 0.15,
            high_percentile: 0.90,
        }
    }
}

#[cfg(test)]
mod tests {
    use nara_reflect::ComponentValue;

    use super::*;

    #[test]
    fn low_light_bias_is_authored_and_defaulted_by_the_schema() {
        let defaults = AutoExposure3d::default();
        assert_eq!(defaults.low_light_threshold_ev, -1.0);
        assert_eq!(defaults.low_light_bias_ev, -1.5);

        let schema = AutoExposure3d::type_schema().unwrap();
        assert_eq!(
            schema.authoring_initial_value(),
            Some(&defaults.encode_component().unwrap())
        );
        let sparse = ComponentValue::map([("enabled", ComponentValue::Bool(false))]);
        let expected = AutoExposure3d {
            enabled: false,
            ..defaults
        };
        assert_eq!(
            schema.with_defaults(sparse.clone()).unwrap(),
            expected.encode_component().unwrap()
        );
        assert_eq!(
            AutoExposure3d::decode_component((&sparse).into()).unwrap(),
            expected
        );

        let edited = AutoExposure3d {
            low_light_threshold_ev: -2.5,
            low_light_bias_ev: -0.75,
            ..defaults
        };
        let encoded = edited.encode_component().unwrap();
        assert_eq!(
            AutoExposure3d::decode_component((&encoded).into()).unwrap(),
            edited
        );
        let positive_bias =
            ComponentValue::map([("low_light_bias_ev", ComponentValue::f64(0.5).unwrap())]);
        assert!(AutoExposure3d::decode_component((&positive_bias).into()).is_err());

        for threshold in [-20.01, 20.01] {
            let value = ComponentValue::map([(
                "low_light_threshold_ev",
                ComponentValue::f64(threshold).unwrap(),
            )]);
            assert!(AutoExposure3d::decode_component((&value).into()).is_err());
        }
    }
}
