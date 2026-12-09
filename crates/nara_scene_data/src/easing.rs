use std::f64::consts::{FRAC_PI_2, PI};

/// Maps normalized segment progress to an interpolation factor.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(nara_reflect::SchemaValue))]
#[cfg_attr(feature = "authoring", derive(serde::Deserialize))]
#[repr(u8)]
pub enum Easing {
    #[cfg_attr(feature = "schema", schema(discriminant = 0))]
    Step = 0,
    #[default]
    #[cfg_attr(feature = "schema", schema(discriminant = 1))]
    Linear = 1,
    #[cfg_attr(feature = "schema", schema(discriminant = 2))]
    QuadIn = 2,
    #[cfg_attr(feature = "schema", schema(discriminant = 3))]
    QuadOut = 3,
    #[cfg_attr(feature = "schema", schema(discriminant = 4))]
    QuadInOut = 4,
    #[cfg_attr(feature = "schema", schema(discriminant = 5))]
    CubicIn = 5,
    #[cfg_attr(feature = "schema", schema(discriminant = 6))]
    CubicOut = 6,
    #[cfg_attr(feature = "schema", schema(discriminant = 7))]
    CubicInOut = 7,
    #[cfg_attr(feature = "schema", schema(discriminant = 8))]
    SineIn = 8,
    #[cfg_attr(feature = "schema", schema(discriminant = 9))]
    SineOut = 9,
    #[cfg_attr(feature = "schema", schema(discriminant = 10))]
    SineInOut = 10,
    #[cfg_attr(feature = "schema", schema(discriminant = 11))]
    ExpoIn = 11,
    #[cfg_attr(feature = "schema", schema(discriminant = 12))]
    ExpoOut = 12,
    #[cfg_attr(feature = "schema", schema(discriminant = 13))]
    ExpoInOut = 13,
    #[cfg_attr(feature = "schema", schema(discriminant = 14))]
    BackIn = 14,
    #[cfg_attr(feature = "schema", schema(discriminant = 15))]
    BackOut = 15,
    #[cfg_attr(feature = "schema", schema(discriminant = 16))]
    BackInOut = 16,
    #[cfg_attr(feature = "schema", schema(discriminant = 17))]
    ElasticIn = 17,
    #[cfg_attr(feature = "schema", schema(discriminant = 18))]
    ElasticOut = 18,
    #[cfg_attr(feature = "schema", schema(discriminant = 19))]
    ElasticInOut = 19,
    #[cfg_attr(feature = "schema", schema(discriminant = 20))]
    BounceIn = 20,
    #[cfg_attr(feature = "schema", schema(discriminant = 21))]
    BounceOut = 21,
    #[cfg_attr(feature = "schema", schema(discriminant = 22))]
    BounceInOut = 22,
}

impl Easing {
    /// Samples a curve over `0..=1`. Progress outside the interval is clamped and NaN maps to zero.
    /// Overshoot curves (`Back*`, `Elastic*`) may return values outside `0..=1` strictly inside
    /// `(0, 1)` while still matching `0.0` and `1.0` at the endpoints.
    #[must_use]
    pub fn sample(self, progress: f32) -> f32 {
        self.factor(f64::from(progress)) as f32
    }

    pub fn factor(self, progress: f64) -> f64 {
        const BACK_C1: f64 = 1.70158;
        const BACK_C2: f64 = BACK_C1 * 1.525;
        const BACK_C3: f64 = BACK_C1 + 1.0;
        const ELASTIC_C4: f64 = (2.0 * PI) / 3.0;
        const ELASTIC_C5: f64 = (2.0 * PI) / 4.5;

        fn bounce_out(mut x: f64) -> f64 {
            const N1: f64 = 7.5625;
            const D1: f64 = 2.75;
            if x < 1.0 / D1 {
                N1 * x * x
            } else if x < 2.0 / D1 {
                x -= 1.5 / D1;
                N1 * x * x + 0.75
            } else if x < 2.5 / D1 {
                x -= 2.25 / D1;
                N1 * x * x + 0.9375
            } else {
                x -= 2.625 / D1;
                N1 * x * x + 0.984375
            }
        }

        if progress <= 0.0 || progress.is_nan() {
            return 0.0;
        }
        if progress >= 1.0 {
            return 1.0;
        }
        match self {
            Self::Step => 0.0,
            Self::Linear => progress,
            Self::QuadIn => (progress * progress).min(1.0),
            Self::QuadOut => (progress * (2.0 - progress)).min(1.0),
            Self::QuadInOut if progress < 0.5 => (2.0 * progress * progress).min(1.0),
            Self::QuadInOut => (1.0 - 2.0 * (1.0 - progress).powi(2)).min(1.0),
            Self::CubicIn => progress.powi(3).min(1.0),
            Self::CubicOut => (progress * (progress * (progress - 3.0) + 3.0)).min(1.0),
            Self::CubicInOut if progress < 0.5 => (4.0 * progress.powi(3)).min(1.0),
            Self::CubicInOut => (1.0 - 4.0 * (1.0 - progress).powi(3)).min(1.0),
            Self::SineIn => (2.0 * (0.5 * FRAC_PI_2 * progress).sin().powi(2)).min(1.0),
            Self::SineOut => (FRAC_PI_2 * progress).sin().min(1.0),
            Self::SineInOut => (FRAC_PI_2 * progress).sin().powi(2).min(1.0),
            Self::ExpoIn => 2.0_f64.powf(10.0 * progress - 10.0).min(1.0),
            Self::ExpoOut => (1.0 - 2.0_f64.powf(-10.0 * progress)).min(1.0),
            Self::ExpoInOut if progress < 0.5 => {
                (0.5 * 2.0_f64.powf(20.0 * progress - 10.0)).min(1.0)
            }
            Self::ExpoInOut => (1.0 - 0.5 * 2.0_f64.powf(-20.0 * progress + 10.0)).min(1.0),
            Self::BackIn => BACK_C3 * progress.powi(3) - BACK_C1 * progress.powi(2),
            Self::BackOut => {
                let p = progress - 1.0;
                1.0 + BACK_C3 * p.powi(3) + BACK_C1 * p.powi(2)
            }
            Self::BackInOut if progress < 0.5 => {
                let p = 2.0 * progress;
                0.5 * (p * p * ((BACK_C2 + 1.0) * p - BACK_C2))
            }
            Self::BackInOut => {
                let p = 2.0 * progress - 2.0;
                0.5 * (p * p * ((BACK_C2 + 1.0) * p + BACK_C2) + 2.0)
            }
            Self::ElasticIn => {
                -2.0_f64.powf(10.0 * progress - 10.0)
                    * ((progress * 10.0 - 10.75) * ELASTIC_C4).sin()
            }
            Self::ElasticOut => {
                2.0_f64.powf(-10.0 * progress) * ((progress * 10.0 - 0.75) * ELASTIC_C4).sin() + 1.0
            }
            Self::ElasticInOut if progress < 0.5 => {
                -0.5 * 2.0_f64.powf(20.0 * progress - 10.0)
                    * ((20.0 * progress - 11.125) * ELASTIC_C5).sin()
            }
            Self::ElasticInOut => {
                0.5 * 2.0_f64.powf(-20.0 * progress + 10.0)
                    * ((20.0 * progress - 11.125) * ELASTIC_C5).sin()
                    + 1.0
            }
            Self::BounceIn => (1.0 - bounce_out(1.0 - progress)).clamp(0.0, 1.0),
            Self::BounceOut => bounce_out(progress).clamp(0.0, 1.0),
            Self::BounceInOut if progress < 0.5 => {
                (0.5 * (1.0 - bounce_out(1.0 - 2.0 * progress))).clamp(0.0, 1.0)
            }
            Self::BounceInOut => (0.5 * (1.0 + bounce_out(2.0 * progress - 1.0))).clamp(0.0, 1.0),
        }
    }
}
