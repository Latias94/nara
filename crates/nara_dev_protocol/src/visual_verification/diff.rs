use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct VisualTolerance {
    pub min_ssim: f64,
    pub max_mae: f64,
    pub max_mismatch_ratio: f64,
    /// A pixel is a mismatch if any absolute RGBA delta exceeds this value.
    pub channel_tolerance: u8,
}

impl VisualTolerance {
    pub fn is_valid(self) -> bool {
        (-1.0..=1.0).contains(&self.min_ssim)
            && (0.0..=1.0).contains(&self.max_mae)
            && (0.0..=1.0).contains(&self.max_mismatch_ratio)
    }

    pub const fn strict() -> Self {
        Self {
            min_ssim: 1.0,
            max_mae: 0.0,
            max_mismatch_ratio: 0.0,
            channel_tolerance: 0,
        }
    }

    /// Allow rounding even on black blocks, where a uniform 1-LSB shift scores
    /// only 0.867 SSIM. Keep the independent RGBA error budget tight.
    pub const fn gpu_cross_vendor() -> Self {
        Self {
            min_ssim: 0.86,
            max_mae: 0.005,
            max_mismatch_ratio: 0.01,
            channel_tolerance: 4,
        }
    }
}

/// Normalized straight RGBA8 errors. MAE, RMSE and PSNR include alpha equally.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VisualDiffReport {
    pub width: u32,
    pub height: u32,
    pub tolerance: VisualTolerance,
    pub channel_mae: [f64; 4],
    pub luma_mae: f64,
    pub mae: f64,
    pub rmse: f64,
    /// A perfect match has infinite PSNR, encoded as JSON null.
    #[serde(with = "psnr")]
    pub psnr_db: f64,
    pub ssim: f64,
    pub max_channel_delta: u8,
    pub mismatch_pixels: u64,
    pub mismatch_ratio: f64,
    pub passed: bool,
    pub failure_reasons: Vec<String>,
    pub diff_image_path: Option<PathBuf>,
}

mod psnr {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(db: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        if db.is_infinite() {
            serializer.serialize_none()
        } else {
            serializer.serialize_some(db)
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
        Ok(Option::<f64>::deserialize(deserializer)?.unwrap_or(f64::INFINITY))
    }
}
